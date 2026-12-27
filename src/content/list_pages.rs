// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Reads a list that is spread over several pages and gives it as one page.
//!
//! Nothing is requested here: the caller fetches and waits. The pages of an
//! HTML list are joined before they are converted, so a table stays one table
//! and the menus around the list come once.

mod answer;
mod html;
mod json;

pub(super) use html::marked_list;

use std::collections::HashSet;
use std::future::Future;
use std::sync::LazyLock;
use std::time::Duration;

use bytes::Bytes;
use regex::Regex;
use url::Url;

use super::more_pages;

/// The shortest wait before the next page of a site.
const PAUSE: Duration = Duration::from_secs(1);
/// A site that asks for more than this between two pages is not waited for.
const LONGEST_PAUSE: Duration = Duration::from_secs(60);
/// The most text of the following pages that is kept.
const MAX_ADDED: usize = crate::ssrf::DEFAULT_MAX_BODY_SIZE;
/// The most markup of the following pages that is kept, text included.
const MAX_MARKUP: usize = 4 * MAX_ADDED;

/// A page that was fetched.
#[derive(Debug, Clone)]
pub struct Page {
    /// Where it came from, after redirects.
    pub url: Url,
    pub content_type: String,
    /// The `Link` header.
    pub link: Option<String>,
    pub body: Bytes,
    /// What robots.txt asks to wait between two pages.
    pub crawl_delay: Option<Duration>,
    /// How old the page is, when it comes from disk and not from the site.
    pub age: Option<Duration>,
}

/// Why a page was not fetched.
#[derive(Debug, Clone)]
pub enum Miss {
    /// The site or its robots.txt said no.
    Refused(String),
    Failed(String),
}

/// Why no further page was read.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Stop {
    /// As many pages as were asked for.
    Limit,
    /// The page names no next page.
    End,
    /// The next page did not fit in what the reader asked for.
    Full,
    Refused(String),
    Failed(String),
    /// The next page held nothing new.
    Repeats,
    /// The list could not be told from the rest of the page.
    Unclear,
    /// The site asks for a longer wait than nab gives.
    Wait(Duration),
}

/// The pages as one, and how the reading went.
#[derive(Debug, Clone)]
pub struct Joined {
    /// Where the first page came from, after redirects.
    pub url: Url,
    pub body: Bytes,
    pub content_type: String,
    /// How many pages gave something.
    pub read: usize,
    /// How many of them came from disk, and how old they are.
    pub from_disk: Option<(usize, Duration)>,
    /// The first page of the list that is not in `body`.
    pub next: Option<Url>,
    stop: Stop,
    /// What the last page read says: whether it is the last, and the size.
    said: Option<(Option<bool>, String)>,
}

/// What a page says about the ones after it.
struct Look {
    next: Option<Url>,
    said: Option<(Option<bool>, String)>,
}

/// What came of joining a page.
#[derive(Debug, PartialEq, Eq)]
enum Added {
    Some,
    Nothing,
    Full,
    Unclear,
}

enum List {
    Html(html::List),
    Json(json::List),
    Other,
}

/// Reads up to `limit` pages of the list that starts with `first`, and at most
/// about `room` bytes of text.
pub async fn read<F, Fetching, S, Sleeping>(
    first: Page,
    limit: usize,
    room: Option<usize>,
    mut fetch: F,
    sleep: S,
) -> Joined
where
    F: FnMut(Url) -> Fetching,
    Fetching: Future<Output = Result<Page, Miss>>,
    S: Fn(Duration) -> Sleeping,
    Sleeping: Future<Output = ()>,
{
    let room = room.map_or(MAX_ADDED, |room| {
        room.saturating_sub(first.body.len().min(room / 2))
            .min(MAX_ADDED)
    });
    let mut list = List::new(&first);
    let mut look = look(&first);
    let mut wait = first.crawl_delay;
    let mut visited = HashSet::from([bare(&first.url)]);
    let mut read = 1;
    let mut from_disk = first.age.map(|age| (1, age));
    let mut asked_site = first.age.is_none();
    let (stop, next) = loop {
        let Some(next) = look.next.take().map(|next| bare(&next)) else {
            break (Stop::End, None);
        };
        if visited.contains(&next) {
            break (Stop::Repeats, None);
        }
        if read >= limit {
            break (Stop::Limit, Some(next));
        }
        if !same_site(&first.url, &next) {
            break (Stop::Failed("it is on another site".into()), Some(next));
        }
        let pause = wait.map_or(PAUSE, |wait| wait.max(PAUSE));
        if pause > LONGEST_PAUSE {
            break (Stop::Wait(pause), Some(next));
        }
        if asked_site {
            sleep(pause).await;
        }
        visited.insert(next.clone());
        let page = match fetch(next.clone()).await {
            Ok(page) => page,
            Err(Miss::Refused(why)) => break (Stop::Refused(why), Some(next)),
            Err(Miss::Failed(why)) => break (Stop::Failed(why), Some(next)),
        };
        let landed = bare(&page.url);
        if !same_site(&first.url, &landed) {
            break (Stop::Failed("it led to another site".into()), Some(next));
        }
        if landed != next && !visited.insert(landed) {
            break (Stop::Repeats, None);
        }
        match list.add(&page, room) {
            Added::Some => read += 1,
            Added::Nothing => break (Stop::Repeats, None),
            Added::Full => break (Stop::Full, Some(next)),
            Added::Unclear => break (Stop::Unclear, Some(next)),
        }
        asked_site = page.age.is_none();
        if let (Some((count, _)), false) = (&mut from_disk, asked_site) {
            *count += 1;
        }
        wait = wait.max(page.crawl_delay);
        look = self::look(&page);
    };
    let whole = (read > 1).then(|| list.into_page()).flatten();
    let (body, content_type) = whole.unwrap_or((first.body, first.content_type));
    Joined {
        url: first.url,
        body,
        content_type,
        read,
        from_disk,
        next,
        stop,
        said: look.said,
    }
}

impl Joined {
    /// Whether the list was read to its end; `None` when no page says so.
    #[must_use]
    pub fn complete(&self) -> Option<bool> {
        match self.stop {
            Stop::End | Stop::Repeats => self.said.as_ref().and_then(|(last, _)| *last),
            _ => Some(false),
        }
    }

    /// One word for why the reading stopped.
    #[must_use]
    pub const fn stopped(&self) -> &'static str {
        match self.stop {
            Stop::Limit => "limit",
            Stop::End => "end",
            Stop::Full => "size",
            Stop::Refused(_) => "refused",
            Stop::Failed(_) => "error",
            Stop::Repeats => "repeats",
            Stop::Unclear => "unclear",
            Stop::Wait(_) => "wait",
        }
    }

    /// The address of the first page that was not read, as it may be shown.
    #[must_use]
    pub fn shown_next(&self) -> Option<String> {
        self.next.clone().and_then(more_pages::shown_address)
    }

    /// The line for the reader: how many pages, why no more, what is left.
    #[must_use]
    pub fn note(&self) -> String {
        let read = match self.read {
            1 => "Read 1 page".to_owned(),
            read => format!("Read {read} pages"),
        };
        let read = match self.from_disk {
            Some((count, age)) => {
                let ago = match age.as_secs() / 60 {
                    0 => "less than a minute".to_owned(),
                    1 => "1 minute".to_owned(),
                    minutes => format!("{minutes} minutes"),
                };
                format!("{read} ({count} from the run {ago} ago)")
            }
            None => read,
        };
        let why = match &self.stop {
            Stop::Limit => "the limit",
            Stop::End if self.complete() == Some(true) => "to the end of the list",
            Stop::End if self.read == 1 => "which names no next page",
            Stop::End => "the last one names no next page",
            Stop::Full => "the next one does not fit in the size limit",
            Stop::Refused(why) => &format!("then the site refused the next one ({why})"),
            Stop::Failed(why) => &format!("the next one could not be read ({why})"),
            Stop::Repeats => "the next one holds nothing new",
            Stop::Unclear => "nab could not tell the list on the next one from the rest of it",
            Stop::Wait(wait) => &format!(
                "the site asks for {} s between two pages, which is longer than nab waits",
                wait.as_secs()
            ),
        };
        let mut note = format!("{read}, {why}.");
        if self.complete() == Some(false) {
            note.push_str(" The list is not complete");
            if let Some(next) = self.shown_next() {
                note.push_str("; it goes on at ");
                note.push_str(&next);
            }
            note.push('.');
            if let Some((_, size)) = &self.said {
                note.push_str(" The page says there are ");
                note.push_str(size);
                note.push('.');
            }
        }
        note
    }

    /// The notices of the joined page that still hold: not the one that names
    /// page 2, which was read.
    #[must_use]
    pub fn still_true(&self, mut notices: Vec<String>) -> Vec<String> {
        notices.retain(|notice| !notice.starts_with(more_pages::NOTE_START));
        notices
    }
}

impl List {
    fn new(first: &Page) -> Self {
        match kind(first) {
            Kind::Html => Self::Html(html::List::new(text(first), first.url.clone())),
            Kind::Json => json::List::new(&first.body).map_or(Self::Other, Self::Json),
            Kind::Other => Self::Other,
        }
    }

    fn add(&mut self, page: &Page, room: usize) -> Added {
        match (self, kind(page)) {
            (Self::Html(list), Kind::Html) => list.add(&text(page), &page.url, room),
            (Self::Json(list), Kind::Json) => list.add(&page.body, room),
            _ => Added::Unclear,
        }
    }

    fn into_page(self) -> Option<(Bytes, String)> {
        let (body, content_type) = match self {
            Self::Html(list) => (list.into_html()?, "text/html; charset=utf-8"),
            Self::Json(list) => (list.into_json()?, "application/json"),
            Self::Other => return None,
        };
        Some((body.into(), content_type.to_owned()))
    }
}

enum Kind {
    Html,
    Json,
    Other,
}

fn kind(page: &Page) -> Kind {
    let media = page.content_type.split(';').next().unwrap_or_default();
    let media = media.trim().to_ascii_lowercase();
    if media.ends_with("html") || media == "application/xhtml+xml" {
        Kind::Html
    } else if media.ends_with("/json") || media.ends_with("+json") {
        Kind::Json
    } else {
        Kind::Other
    }
}

fn text(page: &Page) -> String {
    super::charset::decode_body(&page.body, &page.content_type).into_owned()
}

fn look(page: &Page) -> Look {
    let linked = || linked_next(page.link.as_deref()?, &page.url);
    match kind(page) {
        Kind::Html => {
            let document = scraper::Html::parse_document(&text(page));
            Look {
                next: more_pages::next(&document, &page.url)
                    .map(|(next, _)| next)
                    .or_else(linked),
                said: more_pages::said(&document).map(|said| (said.is_last(), said.size())),
            }
        }
        Kind::Json => Look {
            next: linked().or_else(|| json::next(&page.body, &page.url)),
            said: None,
        },
        Kind::Other => Look {
            next: linked(),
            said: None,
        },
    }
}

/// The address that a `Link` header calls `rel="next"`.
fn linked_next(header: &str, own: &Url) -> Option<Url> {
    static LINK: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"<([^>]*)>([^<]*)").expect("static pattern"));
    static NEXT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?i);\s*rel\s*=\s*(?:next\b|"(?:[^"]*\s)?next(?:\s[^"]*)?")"#)
            .expect("static pattern")
    });
    let mut links = LINK.captures_iter(header);
    let next = links.find(|link| NEXT.is_match(&link[2]))?;
    web_address(&next[1], own)
}

fn web_address(address: &str, own: &Url) -> Option<Url> {
    let address = own.join(address).ok()?;
    matches!(address.scheme(), "http" | "https").then_some(address)
}

fn bare(url: &Url) -> Url {
    let mut url = url.clone();
    url.set_fragment(None);
    url
}

/// The same scheme, host and port, or the https side of the same host.
fn same_site(first: &Url, other: &Url) -> bool {
    first.origin() == other.origin()
        || (first.scheme() == "http"
            && other.scheme() == "https"
            && first.host_str() == other.host_str()
            && first.port().is_none()
            && other.port().is_none())
}

#[cfg(test)]
mod tests;
