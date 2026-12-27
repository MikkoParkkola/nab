// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! A site's `/llms.txt`, used as the page when it is the site root, or when
//! it links a markdown copy of the requested page.
//!
//! Runs after every site reader (a matching reader always wins) and before
//! the generic fetch. Automatic: for lookups one after another, one extra
//! request per host and process, the verdict (found or not served) cached for
//! [`CACHE_TTL`]; two lookups for one host at the same moment may both ask. A
//! page that is only listed, with no markdown copy, is fetched the usual way:
//! its llms.txt entry is a one-line summary, not the page.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use url::Url;

use crate::http_client::{AcceleratedClient, SafeFetchConfig};

/// How long a host's verdict is kept.
pub(crate) const CACHE_TTL: Duration = Duration::from_secs(3600);

/// Hosts kept at once; the map is cleared when it fills.
pub(crate) const CACHE_HOSTS: usize = 256;

/// One bound for the whole optional lookup: the llms.txt and, if it applies,
/// the markdown copy, redirects included.
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(2);

/// Largest body read from one of those requests.
const MAX_BODY: usize = 512 * 1024;

/// A page served from llms.txt: where it was read, and the text for the
/// fetch pipeline, with the source named on its first line so every output
/// shows where it came from.
#[derive(Debug)]
pub struct Found {
    /// The URL the text was read from, after redirects.
    pub source: String,
    /// The markdown, starting with the `> Source: llms.txt (...)` line.
    pub markdown: String,
}

/// A site's llms.txt as read: the URL it really came from, which relative
/// links resolve against, and its text.
#[derive(Debug)]
pub(crate) struct Index {
    pub url: String,
    pub body: String,
}

/// What a fetch of one URL returned: the URL it ended on, after redirects,
/// and the decoded body. Status, size and time bounds are the fetcher's job.
#[derive(Clone, Debug)]
pub(crate) struct Fetched {
    pub url: String,
    pub body: String,
}

/// What to do with a page once the site's llms.txt is known.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Use {
    /// The page is the site root: the llms.txt body is the content.
    Index,
    /// The llms.txt links a markdown copy of the page: fetch and use that.
    Markdown(String),
    /// Neither: fetch the page the usual way.
    Skip,
}

/// Whether `body` opens with the title heading the llms.txt format requires.
pub(crate) fn has_title(body: &str) -> bool {
    body.lines()
        .find(|line| !line.trim().is_empty())
        .is_some_and(|line| line.starts_with("# "))
}

/// Every http(s) page link in `body`, resolved against `base` (the URL the
/// file was really read from), fragments dropped, in order. Left out: links
/// that only point inside the file (`#...`), other schemes, images
/// (`![alt](src)`), and anything in a code fence or an inline code span. A
/// destination may be wrapped in angle brackets, which allows spaces.
pub(crate) fn linked_urls(body: &str, base: &str) -> Vec<String> {
    let Ok(base) = Url::parse(base) else {
        return Vec::new();
    };
    let mut urls = Vec::new();
    let mut in_fence = false;
    for line in body.lines() {
        if line.trim_start().starts_with("```") || line.trim_start().starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence || line.len() > MAX_LINE {
            continue;
        }
        for destination in link_destinations(line) {
            if destination.starts_with('#') {
                continue;
            }
            if let Ok(mut url) = base.join(&destination)
                && matches!(url.scheme(), "http" | "https")
            {
                url.set_fragment(None);
                urls.push(url.to_string());
            }
        }
    }
    urls
}

/// Longest line scanned for links. A llms.txt line is a title or one link; a
/// longer one is not worth the work, and the cap bounds it. Checked before the
/// 2 s deadline could act, since this code does not yield.
const MAX_LINE: usize = 4096;

/// The index just after the next backtick run of exactly `run` backticks at or
/// after `from`, if there is one: the end of a code span (as in `CommonMark`, a
/// span closes only on a run of the same length).
fn closing_run(bytes: &[u8], from: usize, run: usize) -> Option<usize> {
    let mut at = from;
    while at < bytes.len() {
        if bytes[at] == b'`' {
            let len = bytes[at..].iter().take_while(|&&b| b == b'`').count();
            if len == run {
                return Some(at + len);
            }
            at += len;
        } else {
            at += 1;
        }
    }
    None
}

/// The destinations of the inline links `[text](destination "title")` in one
/// line, skipping code spans and images. One pass, left to right: a link is
/// found at the `]` of the nearest `[` before it, and scanning goes on after
/// its closing `)`, so the work is linear in the line.
fn link_destinations(line: &str) -> Vec<String> {
    let bytes = line.as_bytes();
    let mut found = Vec::new();
    // The last `[` seen and not yet used by a link.
    let mut open: Option<usize> = None;
    // Run lengths that already failed to find a closing run: no later run of
    // that length can find one either, so they are not searched again.
    let mut unmatched = [false; 64];
    let mut at = 0;
    while at < bytes.len() {
        match bytes[at] {
            b'`' => {
                let run = bytes[at..].iter().take_while(|&&b| b == b'`').count();
                let known = unmatched.get(run).copied().unwrap_or(false);
                if let Some(end) = (!known)
                    .then(|| closing_run(bytes, at + run, run))
                    .flatten()
                {
                    at = end;
                } else {
                    if let Some(slot) = unmatched.get_mut(run) {
                        *slot = true;
                    }
                    at += run;
                }
            }
            b'[' => {
                open = Some(at);
                at += 1;
            }
            b']' if bytes.get(at + 1) == Some(&b'(') => {
                let inside = at + 2;
                let Some(len) = line[inside..].find(')') else {
                    // No `)` left on the line: nothing further can close.
                    break;
                };
                // `![alt](src)` is an image.
                let image = open.is_some_and(|o| o > 0 && bytes[o - 1] == b'!');
                if open.is_some() && !image {
                    let raw = line[inside..inside + len].trim();
                    let target = match raw.strip_prefix('<') {
                        Some(angled) => angled.split('>').next().unwrap_or_default(),
                        None => raw.split_whitespace().next().unwrap_or_default(),
                    };
                    if !target.is_empty() {
                        found.push(target.to_string());
                    }
                }
                open = None;
                at = inside + len + 1;
            }
            _ => at += 1,
        }
    }
    found
}

/// The path of the markdown copy of the page at `path`: `.html` becomes `.md`,
/// a trailing slash is dropped, anything else gets `.md` appended. `None` for
/// the site root (it has no copy) and for a path that already is markdown.
fn markdown_path(path: &str) -> Option<String> {
    let extension = std::path::Path::new(path)
        .extension()
        .and_then(std::ffi::OsStr::to_str);
    let is = |wanted: &str| extension.is_some_and(|ext| ext.eq_ignore_ascii_case(wanted));
    if path == "/" || is("md") {
        return None;
    }
    if is("html") || is("htm") {
        // Drop the extension and its dot.
        let stem = path.len() - extension.map_or(0, str::len) - 1;
        return Some(format!("{}.md", &path[..stem]));
    }
    Some(format!("{}.md", path.trim_end_matches('/')))
}

/// How `page_url` is served by the llms.txt read from `index_url` with `body`.
/// Relative links in the file resolve against `index_url`, the address it was
/// really read from (after any redirect).
pub(crate) fn plan(page_url: &str, index_url: &str, body: &str) -> Use {
    let Ok(mut page) = Url::parse(page_url) else {
        return Use::Skip;
    };
    page.set_fragment(None);
    if page.path() == "/" && page.query().is_none() {
        return Use::Index;
    }
    // A page that is itself markdown, or the root with a query, is just
    // fetched. Otherwise its copy is the same URL with `.md` on the path.
    let Some(path) = markdown_path(page.path()) else {
        return Use::Skip;
    };
    let mut copy = page.clone();
    copy.set_path(&path);
    let copy = copy.to_string();
    if linked_urls(body, index_url).contains(&copy) {
        Use::Markdown(copy)
    } else {
        Use::Skip
    }
}

/// The body of `fetched` when it may stand for `requested`: same host after
/// redirects. `need_title` is set for the llms.txt itself.
pub(crate) fn accept(requested: &str, fetched: &Fetched, need_title: bool) -> Option<String> {
    let host = |url: &str| Url::parse(url).ok()?.host_str().map(str::to_string);
    if host(requested)? != host(&fetched.url)? {
        return None;
    }
    if fetched.body.trim().is_empty() || (need_title && !has_title(&fetched.body)) {
        return None;
    }
    Some(fetched.body.clone())
}

/// Whether a request may consult llms.txt at all: no cookies (the caller
/// wants the logged-in page, and cookies never go to another path).
pub(crate) fn eligible(cookies: Option<&str>) -> bool {
    cookies.is_none_or(|c| c.trim().is_empty())
}

/// One host's verdict: when it was taken, and the llms.txt as read, or `None`
/// for a host that serves none.
type Verdict = (Instant, Option<Arc<Index>>);

/// Per-host verdicts, keyed by origin.
type HostCache = Mutex<HashMap<String, Verdict>>;

/// Per-host verdicts. Its two calls are plain functions, so no lock is ever
/// held across the request in between.
#[derive(Default)]
pub(crate) struct Cache {
    hosts: HostCache,
}

/// What the cache knows about one host.
#[derive(Debug)]
pub(crate) enum Cached {
    /// No fresh verdict: ask the site.
    Unknown,
    /// The site was asked and serves no usable llms.txt.
    NotServed,
    /// The site's llms.txt.
    Served(Arc<Index>),
}

impl Cache {
    /// The fresh verdict for `origin`, if any (younger than [`CACHE_TTL`] at
    /// `now`).
    pub(crate) fn lookup(&self, origin: &str, now: Instant) -> Cached {
        let Ok(hosts) = self.hosts.lock() else {
            return Cached::Unknown;
        };
        match hosts.get(origin) {
            Some((stamp, verdict)) if now.saturating_duration_since(*stamp) < CACHE_TTL => {
                verdict.clone().map_or(Cached::NotServed, Cached::Served)
            }
            _ => Cached::Unknown,
        }
    }

    /// Records the verdict for `origin`; a full cache is cleared first.
    pub(crate) fn store(&self, origin: &str, now: Instant, verdict: Option<Arc<Index>>) {
        let Ok(mut hosts) = self.hosts.lock() else {
            return;
        };
        if hosts.len() >= CACHE_HOSTS && !hosts.contains_key(origin) {
            hosts.clear();
        }
        hosts.insert(origin.to_string(), (now, verdict));
    }
}

/// The page text with its source named on the first line.
fn found(source: &str, body: &str) -> Found {
    Found {
        source: source.to_string(),
        markdown: format!("> Source: llms.txt ({source})\n\n{body}"),
    }
}

/// The site's llms.txt as the content of `page_url`, if it applies. `fetch`
/// takes an owned URL, so the futures it returns hold no borrow across an
/// await and the whole call can be spawned.
pub(crate) async fn extract<F, Fut>(
    page_url: &str,
    cache: &Cache,
    now: Instant,
    fetch: &F,
) -> Option<Found>
where
    F: Fn(String) -> Fut,
    Fut: Future<Output = Option<Fetched>>,
{
    let page = Url::parse(page_url).ok()?;
    if !matches!(page.scheme(), "http" | "https") {
        return None;
    }
    let origin = page.origin().ascii_serialization();
    let llms_url = format!("{origin}/llms.txt");
    let index = match cache.lookup(&origin, now) {
        Cached::Served(index) => index,
        Cached::NotServed => return None,
        Cached::Unknown => {
            let verdict = fetch(llms_url.clone()).await.and_then(|fetched| {
                let body = accept(&llms_url, &fetched, true)?;
                Some(Arc::new(Index {
                    url: fetched.url,
                    body,
                }))
            });
            cache.store(&origin, now, verdict.clone());
            verdict?
        }
    };
    match plan(page_url, &index.url, &index.body) {
        Use::Index => Some(found(&index.url, &index.body)),
        Use::Markdown(copy) => {
            let fetched = fetch(copy.clone()).await?;
            let body = accept(&copy, &fetched, false)?;
            Some(found(&fetched.url, &body))
        }
        Use::Skip => None,
    }
}

/// The one cache for live requests, shared by the whole process.
static CACHE: OnceLock<Cache> = OnceLock::new();

/// [`extract`] for a live request, through the shared client: SSRF-checked
/// (always the default policy: a private-network site has no llms.txt step),
/// DNS-pinned and redirect-validated, text only, small, and bound by one
/// short deadline for the whole lookup. Any failure is `None`; this never
/// changes how the page is fetched afterwards. Not stable API: public only so
/// the `nab fetch` command can reach it.
pub async fn from_site(
    page_url: &str,
    client: &AcceleratedClient,
    cookies: Option<&str>,
) -> Option<Found> {
    if !eligible(cookies) {
        return None;
    }
    let config = SafeFetchConfig {
        max_body_size: MAX_BODY,
        prefer_markdown: true,
        ..SafeFetchConfig::default()
    };
    let config = &config;
    let fetch = |url: String| async move {
        let response = client.fetch_safe(&url, config).await.ok()?;
        let truncated = response.cap_note().is_some();
        if !usable(response.status.as_u16(), truncated, &response.content_type) {
            return None;
        }
        Some(Fetched {
            url: response.url.to_string(),
            body: decode_text(&response.body)?,
        })
    };
    extract_bounded(
        page_url,
        CACHE.get_or_init(Cache::default),
        Instant::now(),
        &fetch,
        LOOKUP_TIMEOUT,
    )
    .await
}

/// The text of a response body: valid UTF-8, not blank, no NUL byte (a binary
/// file), and not a web page: a server may send an HTML error page as
/// `text/plain`, so a body that starts like a document is refused too.
pub(crate) fn decode_text(bytes: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(bytes).ok()?;
    let start: String = text.trim_start().chars().take(14).collect();
    let start = start.to_ascii_lowercase();
    let is_page = start.starts_with("<!doctype html") || start.starts_with("<html");
    (!text.trim().is_empty() && !text.contains('\0') && !is_page).then(|| text.to_string())
}

/// Whether a response may stand for the page: a complete `200` (not a `206`
/// partial answer, not cut at the size cap) that is not a web page.
pub(crate) fn usable(status: u16, truncated: bool, content_type: &str) -> bool {
    status == 200 && !truncated && !content_type.to_ascii_lowercase().contains("html")
}

/// [`extract`] under one deadline for the whole lookup. When time runs out
/// before the site has been answered, the host is remembered as not served, so
/// nothing else in this process asks it again (a good verdict already cached is
/// never replaced).
pub(crate) async fn extract_bounded<F, Fut>(
    page_url: &str,
    cache: &Cache,
    now: Instant,
    fetch: &F,
    limit: Duration,
) -> Option<Found>
where
    F: Fn(String) -> Fut,
    Fut: Future<Output = Option<Fetched>>,
{
    if let Ok(found) = tokio::time::timeout(limit, extract(page_url, cache, now, fetch)).await {
        return found;
    }
    if let Ok(page) = Url::parse(page_url) {
        let origin = page.origin().ascii_serialization();
        if matches!(cache.lookup(&origin, now), Cached::Unknown) {
            cache.store(&origin, now, None);
        }
    }
    None
}

#[cfg(test)]
#[path = "llms_txt_tests.rs"]
mod tests;
