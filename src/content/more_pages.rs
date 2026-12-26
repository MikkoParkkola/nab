// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Says when a page is one of several, such as the first page of a list.
//!
//! nab fetches the one address it was given. When that page links to the next
//! one, the reader is told, with the address and roughly how much there is.

use std::sync::LazyLock;

use regex::Regex;
use scraper::{ElementRef, Html, Selector};
use url::Url;

/// No label that names a next page is longer.
const MAX_LABEL_CHARS: usize = 80;
/// Parts of a link, such as icons and pieces of text, that are looked at.
const MAX_LABEL_NODES: usize = 50;

/// How the note starts, so that a caller who read the next pages can drop it.
pub(super) const NOTE_START: &str = "There are more pages after this one";

/// How an address says which page of a list it is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Place {
    /// A page number, as in `?page=2` or `/page/2/`.
    Page(u64),
    /// How many entries come before, as in `?skip=50`.
    Skipped(u64),
    /// A mark only the site can read, as in `?after=Y3Vyc29y`.
    Mark,
}

/// One line for the reader when `document`, fetched from `document_url`, links
/// to a next page. A "next" link alone is not enough: the chapters of a manual
/// have one too, so the address must also say which page it is, of this list.
pub(super) fn note(document: &Html, document_url: &str) -> Option<String> {
    let (next, size) = next(document, &Url::parse(document_url).ok()?)?;
    let next = shown_address(next);
    let next = next.map_or_else(String::new, |next| format!(": the next one is {next}"));
    let size = size.in_words(document);
    Some(format!("{NOTE_START}{next}.{size}"))
}

/// The address of the next page, and the size of the list its links show.
pub(super) fn next(document: &Html, own: &Url) -> Option<(Url, Size)> {
    static LINKS: LazyLock<Selector> =
        LazyLock::new(|| Selector::parse("a[href], link[rel][href]").expect("static selector"));
    static BASE: LazyLock<Selector> =
        LazyLock::new(|| Selector::parse("base[href]").expect("static selector"));

    let mut own = own.clone();
    own.set_fragment(None);
    let base = document
        .select(&BASE)
        .next()
        .and_then(|base| own.join(base.value().attr("href")?).ok())
        .unwrap_or_else(|| own.clone());
    let (list, here) = place(&own);

    let mut named = None;
    let mut numbered = None;
    let mut size = Size::default();
    for link in document.select(&LINKS) {
        let Some(mut target) = link.value().attr("href").and_then(|to| base.join(to).ok()) else {
            continue;
        };
        target.set_fragment(None);
        if !matches!(target.scheme(), "http" | "https")
            || target.host_str() != own.host_str()
            || target == own
        {
            continue;
        }
        let (its_list, Some(there)) = place(&target) else {
            continue;
        };
        let label = label(link);
        let same_list = its_list == list;
        // The front page of a site can hold the first page of a list.
        let from_front = list.is_empty() && its_list.matches('/').count() == 1;
        if (same_list || from_front) && follows(here, there) && says_next(link, &label) {
            named.get_or_insert(target);
        } else if same_list
            && let Some(number) = size.add(&label, there)
            && number > 1
            && follows(here, there)
        {
            numbered.get_or_insert(target);
        }
    }
    // Some sites count from zero, and some point "next" at the first page by
    // mistake. The link called 2 is right on both.
    let first = |target: &Url| place(target).1 == Some(Place::Page(1));
    let next = if named.as_ref().is_some_and(first) {
        numbered.or(named)
    } else {
        named.or(numbered)
    };
    Some((next?, size))
}

/// Whether `target` is a page of the list that `own` is a page of.
pub(super) fn same_list(own: &Url, target: &Url) -> bool {
    let (list, here) = place(own);
    let (its_list, there) = place(target);
    let same = its_list == list;
    let from_front = list.is_empty() && its_list.matches('/').count() == 1;
    own.host_str() == target.host_str()
        && if there.is_some() {
            same || from_front
        } else {
            same && here.is_some()
        }
}

/// The start of a link's text. Links can lie inside each other, so reading the
/// whole text of each could take far longer than the page is long.
pub(super) fn label(link: ElementRef<'_>) -> String {
    let nodes = link.descendants().take(MAX_LABEL_NODES);
    let start = nodes.filter_map(|node| node.value().as_text());
    let start = start.flat_map(|text| text.chars());
    let start = start.skip_while(|c| c.is_whitespace());
    let start: String = start.take(MAX_LABEL_CHARS).collect();
    start.trim_end().to_owned()
}

/// The path of the list an address belongs to, and which page of it the
/// address says it is.
fn place(url: &Url) -> (&str, Option<Place>) {
    static FILE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)^page[-_]?(\d+)(?:\.\w+)?$").expect("static pattern"));

    let path = url.path().trim_end_matches('/');
    let (folder, ending) = path.rsplit_once('/').unwrap_or(("", path));
    let list = if ending.starts_with("index.") {
        folder
    } else {
        path
    };
    for (key, value) in url.query_pairs() {
        let number = value.parse().ok();
        let found = match key.to_ascii_lowercase().as_str() {
            "page" | "pg" | "paged" | "page_num" | "pagenum" | "page_no" | "pageno"
            | "page_number" | "pagenumber" => number.map(Place::Page),
            // Also the number of a post on some blogs, which grows past this. Two
            // neighbours below it look like two pages of a list.
            "p" => number.filter(|number| *number < 100).map(Place::Page),
            "skip" | "offset" | "start" => number.map(Place::Skipped),
            "after" | "cursor" if !value.is_empty() => Some(Place::Mark),
            _ => None,
        };
        if found.is_some() {
            return (list, found);
        }
    }
    if let Some(number) = FILE.captures(ending).and_then(|file| file[1].parse().ok()) {
        return (folder, Some(Place::Page(number)));
    }
    if let Some((list, "page")) = folder.rsplit_once('/')
        && let Ok(number) = ending.parse()
    {
        return (list, Some(Place::Page(number)));
    }
    (list, None)
}

/// Whether `there` is the page after `here`. Without a number of its own, a
/// page is the first; some sites count from zero, so 1 can be the second.
fn follows(here: Option<Place>, there: Place) -> bool {
    match (here, there) {
        (Some(Place::Page(here)), Place::Page(there)) => here.checked_add(1) == Some(there),
        (None, Place::Page(there)) => matches!(there, 1 | 2),
        (Some(Place::Skipped(here)), Place::Skipped(there)) => there > here,
        (None, Place::Skipped(there)) => there > 0,
        (None | Some(Place::Mark), Place::Mark) => true,
        _ => false,
    }
}

/// Whether a link calls itself the way to the next page.
fn says_next(link: ElementRef<'_>, label: &str) -> bool {
    static NEXT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^(?:next(?: page)?|older(?: posts| entries)?|(?:load |show )?more)\W*$")
            .expect("static pattern")
    });
    let attribute = |name| link.value().attr(name).unwrap_or_default();
    attribute("rel")
        .split_ascii_whitespace()
        .any(|rel| rel.eq_ignore_ascii_case("next"))
        || [label, attribute("aria-label"), attribute("title")]
            .iter()
            .any(|text| NEXT.is_match(text.trim()))
}

/// The size of the list, as far as the page shows it.
#[derive(Default)]
pub(super) struct Size {
    pages: u64,
    entries: u64,
}

impl Size {
    /// Counts a link of the list's own row of pages and gives its first number:
    /// `7` or `Page 7` to page 7, or `51-100` to the entries after the first
    /// 50. `None` for any other link.
    fn add(&mut self, label: &str, there: Place) -> Option<u64> {
        static LABEL: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?i)^(?:page\s+)?([\d,]+)(?:\s*[-–]\s*([\d,]+))?$")
                .expect("static pattern")
        });
        let label = LABEL.captures(label)?;
        let first = whole(&label[1])?;
        let last = label.get(2).map(|last| whole(last.as_str()));
        match (there, last) {
            (Place::Page(at), None) if first == at || at.checked_add(1) == Some(first) => {
                self.pages = self.pages.max(first);
            }
            // `3` to the entries after the first 50, with 25 on a page.
            (Place::Skipped(at), None) if at > 0 && first > 1 && at % (first - 1) == 0 => {
                self.pages = self.pages.max(first);
            }
            (Place::Skipped(at), Some(last)) if at.checked_add(1) == Some(first) => {
                self.entries = self.entries.max(last?);
            }
            _ => return None,
        }
        Some(first)
    }

    /// The size as the page says it, else at least what its links reach.
    fn in_words(&self, document: &Html) -> String {
        if let Some(said) = said(document) {
            let (total, unit) = (said.total, said.unit);
            return format!(" The page says there are {total} {unit}.");
        }
        match self {
            Self { entries: 1.., .. } => format!(" There are at least {} entries.", self.entries),
            Self { pages: 2.., .. } => format!(" There are at least {} pages.", self.pages),
            Self { .. } => String::new(),
        }
    }
}

/// What a page says of its place in the list: `Page 2 of 50`, or
/// `51-100 of 737`.
pub(super) struct Said {
    last: u64,
    total: u64,
    unit: &'static str,
    /// The page gives the total as `about 700` or `over 100`.
    rough: bool,
}

impl Said {
    /// Whether the page is the last one by its own words; `None` when it has
    /// reached a total that is only a rough one.
    pub(super) const fn is_last(&self) -> Option<bool> {
        let last = self.last >= self.total;
        if last && self.rough { None } else { Some(last) }
    }

    /// The size of the whole list, such as `50 pages`.
    pub(super) fn size(&self) -> String {
        format!("{} {}", self.total, self.unit)
    }
}

/// What the page says of its place. `None` when one text calls it the last page
/// and another does not: an entry can hold such words too.
pub(super) fn said(document: &Html) -> Option<Said> {
    static SAID: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?i)\b(?:page\s+(\d[\d,]*)\s+of\s+(\d[\d,]*)|\d[\d,]*\s*(?:[-–]|to)\s*(\d[\d,]*)\s+of\s+(about\s+|over\s+)?(\d[\d,]*))\b(\s*\+|\s+or\s+more|[^%]|$)",
        )
        .expect("static pattern")
    });
    let blocks = super::html::body_blocks(document);
    let mut all = blocks.iter().filter_map(|block| {
        let found = SAID.captures(block)?;
        let number = |at| whole(found.get(at)?.as_str());
        let (last, total, unit) = match (number(1), number(2)) {
            (Some(last), Some(total)) => (last, total, "pages"),
            _ => (number(3)?, number(5)?, "entries"),
        };
        let after = found.get(6)?.as_str().trim().to_ascii_lowercase();
        let rough = found.get(4).is_some() || after == "+" || after.ends_with("more");
        (total > 1).then_some(Said {
            last,
            total,
            unit,
            rough,
        })
    });
    let first = all.next()?;
    all.all(|other| other.is_last() == first.is_last())
        .then_some(first)
}

/// A whole number, with or without commas between the thousands.
fn whole(text: &str) -> Option<u64> {
    text.replace(',', "").parse().ok()
}

/// The address as it may be shown: without a login in it, and only when the
/// screen for text a server chose lets it through unchanged.
pub(super) fn shown_address(mut url: Url) -> Option<String> {
    let _ = url.set_username("");
    let _ = url.set_password(None);
    let url = String::from(url);
    crate::security::guard_server_url(&url, "next_page")
        .ok()
        .filter(|screened| *screened == url)
}

#[cfg(test)]
mod tests {
    use super::super::html::HtmlHandler;

    /// The line about more pages in what nab says of a page.
    fn note(url: &str, body: &str) -> Option<String> {
        let html = format!("<html><body><p>A list.</p>{body}</body></html>");
        let result = HtmlHandler
            .to_markdown_with_url(html.as_bytes(), "text/html", Some(url))
            .unwrap();
        let mut notices = result.notices.into_iter();
        notices.find(|notice| notice.contains("more pages"))
    }

    #[test]
    fn a_list_with_a_next_page_says_so_and_how_long_it_is() {
        for (url, body, expected) in [
            (
                "https://books.example.com/",
                "<ul><li>Page 1\n of 50</li><li><a href='catalogue/page-2.html'>next</a></li></ul>",
                "There are more pages after this one: the next one is \
                 https://books.example.com/catalogue/page-2.html. The page says there are 50 pages.",
            ),
            (
                "https://git.example.com/a/b/releases?page=2",
                "<a href='?page=1'>1</a> <a href='?page=3'>3</a> <a href='?page=8'>8</a> \
                 <a rel='next' href='?page=3'>Next</a>",
                "There are more pages after this one: the next one is \
                 https://git.example.com/a/b/releases?page=3. There are at least 8 pages.",
            ),
            (
                "https://papers.example.com/recent",
                "<div>Total of 737 entries: <span>1-50</span> \
                 <a href='/recent?skip=50&amp;show=50'>51-100</a> \
                 <a href='/recent?skip=700&amp;show=50'>701-737</a></div>\
                 <a href='/recent?skip=0&amp;show=100'>more</a>",
                "There are more pages after this one: the next one is \
                 https://papers.example.com/recent?skip=50&show=50. There are at least 737 entries.",
            ),
            (
                "https://news.example.com/",
                "<a href='?p=2' rel='next'>More</a>",
                "There are more pages after this one: the next one is https://news.example.com/?p=2.",
            ),
            (
                "https://shop.example.com/lamps",
                "<p>Showing 1-24 of 1,356 lamps</p><a href='/lamps?page=1'>2</a>",
                "There are more pages after this one: the next one is \
                 https://shop.example.com/lamps?page=1. The page says there are 1356 entries.",
            ),
            // The row of pages of another list says nothing about this one.
            (
                "https://forum.example.com/t/1",
                "<a href='/archive/page/900'>900</a> <a href='?page=2'>Page 2</a> \
                 <a href='?page=3'>Page 3</a>",
                "There are more pages after this one: the next one is \
                 https://forum.example.com/t/1?page=2. There are at least 3 pages.",
            ),
            // Numbered pages whose addresses count entries.
            (
                "https://forum.example.com/search?start=25",
                "<p>Sizes 6-12 of 100% cotton</p><a href='?start=0'>1</a> \
                 <a href='?start=50'>3</a> <a href='?start=75'>4</a>",
                "There are more pages after this one: the next one is \
                 https://forum.example.com/search?start=50. There are at least 4 pages.",
            ),
            // Counted from zero, with no numbers to go by.
            (
                "https://lamps.example.com/all",
                "<a href='?page=1' rel='next'>More</a>",
                "There are more pages after this one: the next one is \
                 https://lamps.example.com/all?page=1.",
            ),
            (
                "https://teams.example.com/list/",
                "<a href='?page_num=1'>1</a> <a href='?page_num=2'>2</a> \
                 <a href='?page_num=24'>24</a> <a href='?page_num=1' aria-label='Next'>&gt;</a>",
                "There are more pages after this one: the next one is \
                 https://teams.example.com/list/?page_num=2. There are at least 24 pages.",
            ),
            (
                "https://log.example.com/",
                "<a href='/?after=abc123' aria-label='Next page'>&gt;</a>",
                "There are more pages after this one: the next one is \
                 https://log.example.com/?after=abc123.",
            ),
        ] {
            assert_eq!(note(url, body).as_deref(), Some(expected), "{url}");
        }
    }

    #[test]
    fn a_page_that_is_no_list_says_nothing() {
        for (url, body) in [
            // The next chapter of a manual.
            (
                "https://docs.example.com/json.html",
                "<a rel='next' href='mailbox.html'>next</a>",
            ),
            // The next post of a blog that numbers its posts.
            (
                "https://blog.example.com/?p=812",
                "<a rel='next' href='/?p=815'>Next</a>",
            ),
            // Neighbouring posts of such a blog.
            (
                "https://blog.example.com/?p=812",
                "<a rel='next' href='/?p=813'>Next</a>",
            ),
            // An article beside the pages of a list it is not part of.
            (
                "https://news.example.com/posts/hello",
                "<a href='/tag/rust/page/2/'>More</a> <a href='/tag/rust/page/2/'>2</a>",
            ),
            // A button that stays on the page, and lists sorted another way.
            (
                "https://news.example.com/items?after=abc",
                "<a href='#details'>Show more</a> <a href='?page=2'>More</a>",
            ),
            // The last page of a list.
            (
                "https://news.example.com/?page=8",
                "<p>Page 8 of 8</p><a href='?page=1'>1</a> <a href='?page=7'>Previous</a>",
            ),
            // The pages of another site, and of another list on this one.
            (
                "https://news.example.com/",
                "<a href='https://other.example.com/?page=2'>Next</a> \
                 <a href='/tag/rust/page/1/'>rust</a> <a href='/tag/rust/page/2/'>older rust news</a>",
            ),
        ] {
            assert_eq!(note(url, body), None, "{url}");
        }
    }

    #[test]
    fn an_address_that_cannot_be_shown_is_left_out() {
        let said = note(
            "https://user:secret@news.example.com/",
            "<a href='?page=2'>Next</a>",
        );
        assert!(!said.unwrap().contains("secret"));
    }
}
