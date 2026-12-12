// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0

//! A site's `/llms.txt`, used as the page when it is the site root, or when
//! it links a markdown copy of the requested page.
//!
//! Runs after every site reader (a matching reader always wins) and before
//! the generic fetch. Automatic: one extra request per host and process, the
//! verdict (found or not served) cached for [`CACHE_TTL`]. A page that is
//! only listed, with no markdown copy, is fetched the usual way: its llms.txt
//! entry is a one-line summary, not the page.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use url::Url;

use super::{SiteContent, SiteMetadata};
use crate::http_client::{AcceleratedClient, SafeFetchConfig};

/// How long a host's verdict is kept.
pub(crate) const CACHE_TTL: Duration = Duration::from_secs(3600);

/// Hosts kept at once; the map is cleared when it fills.
pub(crate) const CACHE_HOSTS: usize = 256;

/// Bound on one llms.txt or markdown-copy request, redirects included.
const FETCH_TIMEOUT: Duration = Duration::from_secs(2);

/// Largest body read from one of those requests.
const MAX_BODY: usize = 512 * 1024;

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

/// Every http(s) link target in `body`, resolved against `base`, fragments
/// dropped, in order. Links that only point inside the file (`#...`) and
/// other schemes are left out.
pub(crate) fn linked_urls(body: &str, base: &str) -> Vec<String> {
    let Ok(base) = Url::parse(base) else {
        return Vec::new();
    };
    let mut urls = Vec::new();
    for part in body.split("](").skip(1) {
        let Some(target) = part
            .split(')')
            .next()
            .and_then(|inside| inside.split_whitespace().next())
        else {
            continue;
        };
        if target.starts_with('#') {
            continue;
        }
        if let Ok(mut url) = base.join(target)
            && matches!(url.scheme(), "http" | "https")
        {
            url.set_fragment(None);
            urls.push(url.to_string());
        }
    }
    urls
}

/// Whether `url` names a markdown file (`.md`, any case).
fn is_markdown(url: &str) -> bool {
    Url::parse(url).is_ok_and(|url| {
        std::path::Path::new(url.path())
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
    })
}

/// How `page_url` is served by the llms.txt at `llms_url` with `body`.
pub(crate) fn plan(page_url: &str, llms_url: &str, body: &str) -> Use {
    let Ok(mut page) = Url::parse(page_url) else {
        return Use::Skip;
    };
    page.set_fragment(None);
    if page.path() == "/" && page.query().is_none() {
        return Use::Index;
    }
    let page = page.to_string();
    let with_md = format!("{page}.md");
    let copy = linked_urls(body, llms_url).into_iter().find(|link| {
        let same_site = Url::parse(link)
            .is_ok_and(|l| Url::parse(&page).is_ok_and(|p| l.origin() == p.origin()));
        same_site && is_markdown(link) && (*link == page || *link == with_md)
    });
    copy.map_or(Use::Skip, Use::Markdown)
}

/// The body of `fetched` when it may stand for `requested`: same host after
/// redirects. `need_title` is set for the llms.txt itself.
pub(crate) fn accept(requested: &str, fetched: &Fetched, need_title: bool) -> Option<String> {
    let host = |url: &str| Url::parse(url).ok()?.host_str().map(str::to_string);
    if host(requested)? != host(&fetched.url)? {
        return None;
    }
    if need_title && !has_title(&fetched.body) {
        return None;
    }
    Some(fetched.body.clone())
}

/// Whether a request may consult llms.txt at all: no cookies (the caller
/// wants the logged-in page, and cookies never go to another path) and no
/// page already fetched.
pub(crate) fn eligible(cookies: Option<&str>, prefetched: bool) -> bool {
    !prefetched && cookies.is_none_or(|c| c.trim().is_empty())
}

/// One host's verdict: when it was taken, and the llms.txt body, or `None`
/// for a host that serves none.
type Verdict = (Instant, Option<Arc<String>>);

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
    Served(Arc<String>),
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
    pub(crate) fn store(&self, origin: &str, now: Instant, verdict: Option<Arc<String>>) {
        let Ok(mut hosts) = self.hosts.lock() else {
            return;
        };
        if hosts.len() >= CACHE_HOSTS && !hosts.contains_key(origin) {
            hosts.clear();
        }
        hosts.insert(origin.to_string(), (now, verdict));
    }
}

/// The content for a page served from llms.txt, with its source named on the
/// first line so every caller shows where it came from.
fn content(source: &str, body: &str) -> SiteContent {
    let title = body
        .lines()
        .find(|line| !line.trim().is_empty())
        .and_then(|line| line.strip_prefix("# "))
        .map(|t| t.trim().to_string());
    SiteContent {
        markdown: format!("> Source: llms.txt ({source})\n\n{body}"),
        metadata: SiteMetadata {
            author: None,
            title,
            published: None,
            platform: "llms.txt".to_string(),
            canonical_url: source.to_string(),
            media_urls: Vec::new(),
            engagement: None,
        },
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
) -> Option<SiteContent>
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
        Cached::Served(body) => body,
        Cached::NotServed => return None,
        Cached::Unknown => {
            let fetched = fetch(llms_url.clone()).await;
            let verdict = fetched
                .and_then(|f| accept(&llms_url, &f, true))
                .map(Arc::new);
            cache.store(&origin, now, verdict.clone());
            verdict?
        }
    };
    match plan(page_url, &llms_url, &index) {
        Use::Index => Some(content(&llms_url, &index)),
        Use::Markdown(copy) => {
            let fetched = fetch(copy.clone()).await?;
            let body = accept(&copy, &fetched, false)?;
            Some(content(&copy, &body))
        }
        Use::Skip => None,
    }
}

/// The one cache for live requests, shared by the whole process.
static CACHE: OnceLock<Cache> = OnceLock::new();

/// [`extract`] for a live request, through the shared client: SSRF-checked
/// (always the default policy: a private-network site has no llms.txt step),
/// DNS-pinned and redirect-validated, text only, small and quick. Any failure
/// is `None`; this never changes how the page is fetched afterwards. Not
/// stable API: public only so the `nab fetch` command can reach it.
pub async fn from_site(
    page_url: &str,
    client: &AcceleratedClient,
    cookies: Option<&str>,
) -> Option<SiteContent> {
    if !eligible(cookies, false) {
        return None;
    }
    let config = SafeFetchConfig {
        max_body_size: MAX_BODY,
        prefer_markdown: true,
        ..SafeFetchConfig::default()
    };
    let config = &config;
    let fetch = |url: String| async move {
        let response = tokio::time::timeout(FETCH_TIMEOUT, client.fetch_safe(&url, config))
            .await
            .ok()?
            .ok()?;
        let text = !response.content_type.to_ascii_lowercase().contains("html");
        (response.status.is_success() && text).then(|| Fetched {
            url: response.url.to_string(),
            body: String::from_utf8_lossy(&response.body).into_owned(),
        })
    };
    extract(
        page_url,
        CACHE.get_or_init(Cache::default),
        Instant::now(),
        &fetch,
    )
    .await
}

/// RED stub: the real check rejects empty, blank and non-text bodies.
#[allow(dead_code)]
pub(crate) fn decode_text(bytes: &[u8]) -> Option<String> {
    Some(String::from_utf8_lossy(bytes).into_owned())
}

/// RED stub: the real check wants a complete 200 that is not HTML.
#[allow(dead_code)]
pub(crate) fn usable(_status: u16, _truncated: bool, _content_type: &str) -> bool {
    true
}

#[cfg(test)]
#[path = "llms_txt_tests.rs"]
mod tests;
