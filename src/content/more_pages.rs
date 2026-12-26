//! Says when a page is one of several, such as the first page of a list.
//!
//! nab fetches the one address it was given. When that page links to the next
//! one, the reader is told, with the address and roughly how much there is.

use std::collections::HashMap;
use std::sync::LazyLock;

use regex::Regex;
use scraper::{ElementRef, Html, Selector};
use url::Url;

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

/// The size of the list, as far as the page shows it.
#[derive(Default)]
struct Size {
    pages: u64,
    entries: u64,
}

/// One line for the reader when `document`, fetched from `document_url`, links
/// to a next page. A "next" link alone is not enough: the chapters of a manual
/// have one too, so the address must also say which page it is.
pub(super) fn note(document: &Html, document_url: &str) -> Option<String> {
    static LINKS: LazyLock<Selector> =
        LazyLock::new(|| Selector::parse("a[href], link[rel][href]").expect("static selector"));
    static BASE: LazyLock<Selector> =
        LazyLock::new(|| Selector::parse("base[href]").expect("static selector"));

    let own = Url::parse(document_url).ok()?;
    let base = document
        .select(&BASE)
        .next()
        .and_then(|base| own.join(base.value().attr("href")?).ok())
        .unwrap_or_else(|| own.clone());
    let here = place(&own).map(|(here, _)| here);

    let mut named = None;
    let mut numbered = None;
    // Another list on the same page has a size of its own.
    let mut sizes: HashMap<String, Size> = HashMap::new();
    for link in document.select(&LINKS) {
        let Some(target) = link.value().attr("href").and_then(|to| base.join(to).ok()) else {
            continue;
        };
        if target.host_str() != own.host_str() {
            continue;
        }
        let Some((there, list)) = place(&target) else {
            continue;
        };
        let label = link.text().collect::<String>();
        let label = label.trim();
        let counted = count(label, there);
        let is_numbered = counted.is_some();
        if let Some(counted) = counted {
            sizes.entry(list.clone()).or_default().raise(&counted);
        }
        if !follows(here, there) {
            continue;
        }
        if says_next(link, label) {
            named.get_or_insert((target, list));
        } else if is_numbered && label != "1" {
            numbered.get_or_insert((target, list));
        }
    }
    let (next, list) = named.or(numbered)?;
    let next =
        shown_address(next).map_or_else(String::new, |next| format!(": the next one is {next}"));
    let size = sizes.remove(&list).unwrap_or_default().in_words(document);
    Some(format!("There are more pages after this one{next}.{size}"))
}

/// Which page an address stands for, if it says so, and of which list: the
/// address up to its page number.
fn place(url: &Url) -> Option<(Place, String)> {
    static SEGMENT: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)^page[-_]?(\d+)(?:\.\w+)?$").expect("static pattern"));

    for (key, value) in url.query_pairs() {
        let number = value.parse().ok();
        let found = match key.to_ascii_lowercase().as_str() {
            "page" | "pg" | "paged" => number.map(Place::Page),
            // Also the number of a post on many blogs, which grows past this.
            "p" => number.filter(|number| *number < 100).map(Place::Page),
            "skip" | "offset" | "start" => number.map(Place::Skipped),
            "after" | "cursor" if !value.is_empty() => Some(Place::Mark),
            _ => None,
        };
        if let Some(found) = found {
            return Some((found, url.path().to_owned()));
        }
    }
    let segments: Vec<&str> = url.path_segments()?.collect();
    segments.iter().enumerate().find_map(|(at, segment)| {
        let number = if segment.eq_ignore_ascii_case("page") {
            segments.get(at + 1)?.parse().ok()
        } else {
            SEGMENT.captures(segment)?[1].parse().ok()
        };
        number.map(|number| (Place::Page(number), segments[..at].join("/")))
    })
}

/// Whether `there` is the page after `here`. Without a number of its own, a
/// page is the first; some sites count from zero, so 1 can be the second.
fn follows(here: Option<Place>, there: Place) -> bool {
    match (here, there) {
        (Some(Place::Page(here)), Place::Page(there)) => here.checked_add(1) == Some(there),
        (_, Place::Page(there)) => matches!(there, 1 | 2),
        (Some(Place::Skipped(here)), Place::Skipped(there)) => there > here,
        (_, Place::Skipped(there)) => there > 0,
        (_, Place::Mark) => true,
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

/// What a link of a list's own row of pages counts: `7` or `Page 7` to page 7,
/// or `51-100` to the entries after the first 50. None for any other link.
fn count(label: &str, there: Place) -> Option<Size> {
    static LABEL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^(?:page\s+)?([\d,]+)(?:\s*[-–]\s*([\d,]+))?$").expect("static pattern")
    });
    let label = LABEL.captures(label)?;
    let first = whole(&label[1])?;
    let last = label.get(2).map(|last| whole(last.as_str()));
    match (there, last) {
        (Place::Page(at), None) if first == at || at.checked_add(1) == Some(first) => Some(Size {
            pages: first,
            entries: 0,
        }),
        (Place::Skipped(at), Some(last)) if at.checked_add(1) == Some(first) => Some(Size {
            pages: 0,
            entries: last?,
        }),
        _ => None,
    }
}

impl Size {
    fn raise(&mut self, other: &Self) {
        self.pages = self.pages.max(other.pages);
        self.entries = self.entries.max(other.entries);
    }

    /// The size as the page says it, else at least what its links reach.
    fn in_words(&self, document: &Html) -> String {
        static SAID: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(
                r"(?i)\bpage\s+\d[\d,]*\s+of\s+(\d[\d,]*)|\b\d[\d,]*\s*[-–]\s*\d[\d,]*\s+of\s+(?:about\s+|over\s+)?(\d[\d,]*)",
            )
            .expect("static pattern")
        });
        for block in super::html::body_blocks(document) {
            if let Some(said) = SAID.captures(&block) {
                let number = |at| said.get(at).and_then(|found| whole(found.as_str()));
                if let Some(pages) = number(1) {
                    return format!(" The page says there are {pages} pages.");
                }
                if let Some(entries) = number(2) {
                    return format!(" The page says there are {entries} entries.");
                }
            }
        }
        match self {
            Self { entries: 1.., .. } => format!(" There are at least {} entries.", self.entries),
            Self { pages: 2.., .. } => format!(" There are at least {} pages.", self.pages),
            Self { .. } => String::new(),
        }
    }
}

/// A whole number, with or without commas between the thousands.
fn whole(text: &str) -> Option<u64> {
    text.replace(',', "").parse().ok()
}

/// The address as it may be shown: without a login in it, and only when the
/// screen for text a server chose lets it through unchanged.
fn shown_address(mut url: Url) -> Option<String> {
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
