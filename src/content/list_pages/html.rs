// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Finds the list in the pages of an HTML list and joins its entries.

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::LazyLock;

use ego_tree::{NodeId, NodeRef};
use regex::Regex;
use scraper::{ElementRef, Html, Node};
use url::Url;

use super::{Added, MAX_MARKUP};
use crate::content::more_pages;

/// Fewer entries on the first page are not taken for a list.
const FEWEST_ENTRIES: usize = 3;
/// Elements nested deeper than this are not looked at.
const DEEPEST: usize = 64;
/// How many of the last entries are compared with the start of the next page.
const LONGEST_OVERLAP: usize = 200;
/// Shorter text without a link can be equal by chance.
const TELLING_TEXT: usize = 40;
/// Stands where the entries of the following pages go.
const MARK: &str = "nab-following-pages";

/// The entries read so far.
pub(super) struct List {
    first: String,
    url: Url,
    /// Where the list is on a page; known once two pages were compared.
    place: Option<Place>,
    /// The entries of the first page, and the last ones read.
    head: Vec<Entry>,
    tail: Vec<Entry>,
    added: String,
    /// Bytes of text in `added`.
    text: usize,
}

/// A page that [`List::into_html`] made, without its mark, and its list alone
/// under the page's main heading.
pub(in crate::content) fn marked_list(html: &str) -> Option<(String, String)> {
    let mark = format!("<!--{MARK}-->");
    if !html.contains(&mark) {
        return None;
    }
    let document = Html::parse_document(html);
    let mark_node = document
        .tree
        .nodes()
        .find(|node| matches!(node.value(), Node::Comment(comment) if &*comment.comment == MARK))?;
    let list = mark_node.parent().and_then(ElementRef::wrap)?;
    // Rows without their table would lose the names of the columns.
    let mut around = list.ancestors().filter_map(ElementRef::wrap);
    let list = around
        .find(|element| element.value().name() == "table")
        .unwrap_or(list);
    let heading = elements(&document).find(|element| element.value().name() == "h1");
    let heading = heading.filter(|heading| !heading.ancestors().any(|node| node.id() == list.id()));
    let heading = heading.map_or_else(String::new, |heading| heading.html());
    let alone = format!("{heading}{}", list.html()).replace(&mark, "");
    Some((html.replace(&mark, ""), alone))
}

/// Where an element is on a page.
#[derive(Clone, PartialEq, Eq, Hash)]
enum Place {
    /// The only one with this tag, id and classes.
    Named(String),
    /// From the top: the tag, and its number among its siblings of that tag.
    Path(Vec<(String, usize)>),
}

/// What an element holds, without its markup.
#[derive(Clone, Copy, Default)]
struct Sum {
    hash: u64,
    /// Bytes of text, and a little for each picture.
    size: usize,
    links: usize,
    /// How many of the links lead to pages of this very list.
    page_links: usize,
    /// Its number among the siblings with the same tag.
    nth: usize,
}

#[derive(Clone, Copy)]
struct Entry {
    id: NodeId,
    sum: Sum,
}

impl PartialEq for Entry {
    fn eq(&self, other: &Self) -> bool {
        self.sum.hash == other.sum.hash
    }
}

impl List {
    pub(super) const fn new(first: String, url: Url) -> Self {
        Self {
            first,
            url,
            place: None,
            head: Vec::new(),
            tail: Vec::new(),
            added: String::new(),
            text: 0,
        }
    }

    /// Adds the entries of the next page that are new.
    pub(super) fn add(&mut self, html: &str, url: &Url, room: usize) -> Added {
        let page = Parsed::new(html, url);
        let mut chosen = None;
        let place = if let Some(place) = &self.place {
            place
        } else {
            let first = Parsed::new(&self.first, &self.url);
            let Some((list, place)) = first.list_that_differs(&page) else {
                return Added::Unclear;
            };
            &chosen.insert((first.entries(list), place)).1
        };
        let Some(list) = page.find(place) else {
            return Added::Unclear;
        };
        if let Some((entries, place)) = chosen {
            self.place = Some(place);
            self.tail.clone_from(&entries);
            self.head = entries;
        }

        let entries = page.entries(list);
        // A table head or a pinned entry stands at the top of every page.
        let pinned = entries.iter().zip(&self.head).take_while(|(a, b)| a == b);
        let entries = &entries[pinned.count()..];
        let entries = &entries[overlap(&self.tail, entries)..];
        if entries.is_empty() {
            return Added::Nothing;
        }
        let text: usize = entries.iter().map(|entry| entry.sum.size).sum();
        if self.text + text > room {
            return Added::Full;
        }
        let before = self.added.len();
        for entry in entries {
            if let Some(element) = page.element(entry.id) {
                self.added.push_str(&element.html());
                self.added.push('\n');
            }
        }
        if self.added.len() > MAX_MARKUP {
            self.added.truncate(before);
            return Added::Full;
        }
        self.text += text;
        self.tail.extend_from_slice(entries);
        let old = self.tail.len().saturating_sub(LONGEST_OVERLAP);
        self.tail.drain(..old);
        Added::Some
    }

    /// The first page with every entry in its list.
    pub(super) fn into_html(self) -> Option<String> {
        let page = Parsed::new(&self.first, &self.url);
        let list = page.find(self.place.as_ref()?)?;
        let pagers: Vec<NodeId> = page
            .element(list)?
            .child_elements()
            .filter(|child| page.is_pager(child.id()))
            .map(|child| child.id())
            .collect();
        let mut document = page.document;
        for pager in pagers {
            document.tree.get_mut(pager)?.detach();
        }
        let mark = scraper::node::Comment {
            comment: MARK.into(),
        };
        document.tree.get_mut(list)?.append(Node::Comment(mark));
        let html = document.html();
        let at = html.rfind(&format!("<!--{MARK}-->"))?;
        Some(format!("{}{}{}", &html[..at], self.added, &html[at..]))
    }
}

/// How many of the first `new` entries are the last of the `old` ones: a list
/// that grew while it was read moves its entries to the next page.
fn overlap(old: &[Entry], new: &[Entry]) -> usize {
    let most = old.len().min(new.len());
    (1..=most)
        .rev()
        .find(|&count| {
            let run = &new[..count];
            let text: usize = run.iter().map(|entry| entry.sum.size).sum();
            let differ = run.iter().any(|entry| *entry != run[0]);
            old[old.len() - count..] == *run
                && (run.iter().any(|entry| entry.sum.links > 0)
                    || (differ || count == 1) && text >= TELLING_TEXT
                    || differ && count == new.len())
        })
        .unwrap_or(0)
}

struct Parsed {
    document: Html,
    sums: HashMap<NodeId, Sum>,
    /// The elements by tag, id and classes; `None` when there are several.
    named: HashMap<String, Option<NodeId>>,
}

/// Two parts of the page differ alike, so either could be the list.
struct CannotTell;

impl Parsed {
    /// Parses a page and makes its links whole, so that they still lead to the
    /// same place in another page.
    fn new(html: &str, url: &Url) -> Self {
        let mut document = Html::parse_document(html);
        let base = scraper::Selector::parse("base[href]").expect("static selector");
        let mut base = document
            .select(&base)
            .next()
            .and_then(|base| url.join(base.value().attr("href")?).ok())
            .unwrap_or_else(|| url.clone());
        // A login in the address must not reach the links.
        let _ = base.set_username("");
        let _ = base.set_password(None);
        for node in document.tree.values_mut() {
            let Node::Element(element) = node else {
                continue;
            };
            for (name, value) in &mut element.attrs {
                if matches!(&*name.local, "href" | "src" | "data-src" | "poster")
                    && !value.starts_with('#')
                    && let Ok(whole) = base.join(value)
                {
                    *value = String::from(whole).into();
                }
            }
        }
        let sums = sums(&document, url);
        let mut named = HashMap::new();
        for element in elements(&document) {
            if let Some(name) = name(element) {
                named
                    .entry(name)
                    .and_modify(|id| *id = None)
                    .or_insert(Some(element.id()));
            }
        }
        Self {
            document,
            sums,
            named,
        }
    }

    fn element(&self, id: NodeId) -> Option<ElementRef<'_>> {
        self.document.tree.get(id).and_then(ElementRef::wrap)
    }

    fn sum(&self, id: NodeId) -> Sum {
        self.sums.get(&id).copied().unwrap_or_default()
    }

    /// A child that only leads to other pages of the list.
    fn is_pager(&self, id: NodeId) -> bool {
        let sum = self.sum(id);
        sum.links > 0 && sum.links == sum.page_links
    }

    fn entries(&self, list: NodeId) -> Vec<Entry> {
        let Some(list) = self.element(list) else {
            return Vec::new();
        };
        list.child_elements()
            .map(|child| Entry {
                id: child.id(),
                sum: self.sum(child.id()),
            })
            .filter(|entry| entry.sum.size > 0 && !self.is_pager(entry.id))
            .collect()
    }

    /// The element whose entries differ between two pages of a list. `None`
    /// when there is none, or when two parts of the page differ alike.
    fn list_that_differs(&self, other: &Self) -> Option<(NodeId, Place)> {
        let main = scraper::Selector::parse("main, [role=main]").expect("static selector");
        let mains: Vec<ElementRef<'_>> = self.document.select(&main).take(2).collect();
        if let [main] = mains[..] {
            match self.differs_within(main, other) {
                Ok(None) => {}
                found => return found.ok()?,
            }
        }
        self.differs_within(self.document.root_element(), other)
            .ok()?
    }

    /// `None` when nothing differs within `part`.
    fn differs_within(
        &self,
        part: ElementRef<'_>,
        other: &Self,
    ) -> Result<Option<(NodeId, Place)>, CannotTell> {
        struct Candidate {
            id: NodeId,
            place: Place,
            changed: usize,
            weight: usize,
        }
        let elsewhere: HashSet<u64> = other.sums.values().map(|sum| sum.hash).collect();
        let elements = part.descendants().filter_map(ElementRef::wrap);
        let mut elements: Vec<ElementRef<'_>> = elements
            .filter(|element| element.child_elements().nth(FEWEST_ENTRIES - 1).is_some())
            .collect();
        elements.sort_by_key(|element| std::cmp::Reverse(self.sum(element.id()).size));
        let mut candidates: Vec<Candidate> = Vec::new();
        let mut heaviest = 0;
        for element in elements {
            // What is left is too small to be the list or its rival.
            if self.sum(element.id()).size * 4 < heaviest {
                break;
            }
            if beside(element) || self.in_an_entry(element, part, &elsewhere) {
                continue;
            }
            let Some((place, twin)) = self.twin(element, other) else {
                continue;
            };
            let mine = self.entries(element.id());
            let theirs = other.entries(twin);
            let hashes = |entries: &[Entry]| -> HashSet<u64> {
                entries.iter().map(|entry| entry.sum.hash).collect()
            };
            let (own, its) = (hashes(&mine), hashes(&theirs));
            if its.is_subset(&own) {
                continue;
            }
            let changed = mine.iter().filter(|entry| !its.contains(&entry.sum.hash));
            let (changed, weight) = changed.fold((0, 0), |(count, weight), entry| {
                (count + 1, weight + entry.sum.size)
            });
            heaviest = heaviest.max(weight);
            candidates.push(Candidate {
                id: element.id(),
                place,
                changed,
                weight,
            });
        }
        let Some(most) = candidates.iter().map(|one| one.weight).max() else {
            return Ok(None);
        };
        // The elements around the list weigh as much as the list and its entries
        // weigh little; the list has the most children that differ.
        let Some(best) = candidates
            .iter()
            .filter(|one| one.weight * 2 >= most)
            .max_by_key(|one| one.changed)
        else {
            return Ok(None);
        };
        let apart = |one: &Candidate| {
            let inside = |inner: NodeId, outer: NodeId| {
                self.element(inner)
                    .is_some_and(|inner| inner.ancestors().any(|around| around.id() == outer))
            };
            one.id != best.id && !inside(one.id, best.id) && !inside(best.id, one.id)
        };
        let rival = |one: &Candidate| one.weight * 2 >= best.weight && apart(one);
        if candidates.iter().any(rival) {
            return Err(CannotTell);
        }
        Ok(Some((best.id, best.place.clone())))
    }

    /// Whether an element is, or lies in, one of several entries that changed:
    /// a long first entry can hold more than all the others.
    fn in_an_entry(
        &self,
        element: ElementRef<'_>,
        part: ElementRef<'_>,
        elsewhere: &HashSet<u64>,
    ) -> bool {
        let weight = self.sum(element.id()).size;
        let around = std::iter::once(*element).chain(element.ancestors());
        let mut around = around
            .take_while(|node| node.id() != part.id())
            .filter_map(ElementRef::wrap);
        around.any(|one| {
            let beside = one
                .parent()
                .into_iter()
                .flat_map(|parent| parent.children());
            let entries = beside.filter_map(ElementRef::wrap).filter(|other| {
                let sum = self.sum(other.id());
                other.id() != one.id()
                    && alike(one, *other)
                    && (sum.size * 20 >= weight || sum.size > 0 && is_entry(*other))
                    && !elsewhere.contains(&sum.hash)
                    && !self.is_pager(other.id())
            });
            entries.take(FEWEST_ENTRIES - 1).count() == FEWEST_ENTRIES - 1
        })
    }

    /// The same element on another page.
    fn twin(&self, element: ElementRef<'_>, other: &Self) -> Option<(Place, NodeId)> {
        if let Some(name) = name(element)
            && self.named.get(&name) == Some(&Some(element.id()))
            && let Some(Some(twin)) = other.named.get(&name)
        {
            return Some((Place::Named(name), *twin));
        }
        let mut path = Vec::new();
        for around in std::iter::once(*element).chain(element.ancestors()) {
            if let Some(around) = ElementRef::wrap(around) {
                let nth = self.sum(around.id()).nth;
                path.push((around.value().name().to_owned(), nth));
            }
            if path.len() > DEEPEST {
                return None;
            }
        }
        path.reverse();
        let place = Place::Path(path);
        other.find(&place).map(|twin| (place, twin))
    }

    fn find(&self, place: &Place) -> Option<NodeId> {
        let path = match place {
            Place::Named(name) => return self.named.get(name).copied().flatten(),
            Place::Path(path) => path,
        };
        let mut here: NodeRef<'_, Node> = self.document.tree.root();
        for (tag, nth) in path {
            let mut children = here.children().filter_map(ElementRef::wrap);
            here = *children
                .find(|child| child.value().name() == tag && self.sum(child.id()).nth == *nth)?;
        }
        Some(here.id())
    }
}

fn elements(document: &Html) -> impl Iterator<Item = ElementRef<'_>> {
    document
        .tree
        .root()
        .descendants()
        .filter_map(ElementRef::wrap)
}

/// The tag, id and classes of an element that has an id or a class.
fn name(element: ElementRef<'_>) -> Option<String> {
    let value = element.value();
    let id = value.attr("id").unwrap_or_default();
    let classes = value.attr("class").unwrap_or_default();
    let classes: Vec<&str> = classes.split_ascii_whitespace().collect();
    (!id.is_empty() || !classes.is_empty())
        .then(|| format!("{}#{id}.{}", value.name(), classes.join(".")))
}

/// Whether an element is an entry by its tag alone.
fn is_entry(element: ElementRef<'_>) -> bool {
    matches!(element.value().name(), "li" | "tr" | "article")
}

/// Whether two neighbours look like entries of one list.
fn alike(one: ElementRef<'_>, other: ElementRef<'_>) -> bool {
    let entry = is_entry(one);
    let (one, other) = (one.value(), other.value());
    one.name() == other.name()
        && (entry
            || one.classes().next().is_none() && other.classes().next().is_none()
            || one
                .classes()
                .any(|class| other.classes().any(|its| its == class)))
}

/// Whether a link calls itself a way to other pages: `2`, `next` or an arrow,
/// and not the title of an entry.
fn leads_on(link: ElementRef<'_>) -> bool {
    static WORDS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?i)^(?:next|prev|previous|first|last|older|newer|load|show|view|continue|more|pages?|posts?|items|entries|results?|[\W\d_])*$",
        )
        .expect("static pattern")
    });
    WORDS.is_match(&more_pages::label(link))
}

/// Whether an element belongs to what stands around the content.
fn beside(element: ElementRef<'_>) -> bool {
    let around = element.ancestors().filter_map(ElementRef::wrap);
    std::iter::once(element).chain(around).any(|part| {
        matches!(
            part.value().name(),
            "nav" | "header" | "footer" | "aside" | "head" | "select"
        )
    })
}

/// What each element holds. Children come after their parent in the document,
/// so reading it backwards has them ready.
fn sums(document: &Html, url: &Url) -> HashMap<NodeId, Sum> {
    let nodes: Vec<NodeRef<'_, Node>> = document.tree.root().descendants().collect();
    let mut sums: HashMap<NodeId, Sum> = HashMap::with_capacity(nodes.len());
    for node in nodes.into_iter().rev() {
        let mut hasher = DefaultHasher::new();
        let mut sum = Sum::default();
        match node.value() {
            Node::Text(text) => {
                for word in text.split_whitespace() {
                    word.hash(&mut hasher);
                    sum.size += word.len() + 1;
                }
            }
            Node::Element(element) => {
                if matches!(element.name(), "script" | "style" | "template" | "noscript") {
                    sums.insert(node.id(), sum);
                    continue;
                }
                if let ("a", Some(to)) = (element.name(), element.attr("href")) {
                    to.hash(&mut hasher);
                    sum.links = 1;
                    let to = Url::parse(to).ok();
                    let own = to.is_some_and(|to| more_pages::same_list(url, &to))
                        && ElementRef::wrap(node).is_some_and(leads_on);
                    sum.page_links = usize::from(own);
                } else if let ("img", Some(from)) = (element.name(), element.attr("src")) {
                    from.hash(&mut hasher);
                    sum.size = 10;
                }
                let mut seen: HashMap<&str, usize> = HashMap::new();
                for child in node.children() {
                    let Some(its) = sums.get_mut(&child.id()) else {
                        continue;
                    };
                    if let Node::Element(element) = child.value() {
                        let nth = seen.entry(element.name()).or_default();
                        its.nth = *nth;
                        *nth += 1;
                    }
                    if its.size > 0 {
                        its.hash.hash(&mut hasher);
                    }
                    sum.size += its.size;
                    sum.links += its.links;
                    sum.page_links += its.page_links;
                }
            }
            _ => continue,
        }
        sum.hash = hasher.finish();
        sums.insert(node.id(), sum);
    }
    sums
}
