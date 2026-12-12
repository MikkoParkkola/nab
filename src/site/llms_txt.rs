// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0

//! A site's `/llms.txt`, used as the page when it is the site root, or when
//! it links a markdown copy of the requested page.
//!
//! Runs after every site reader (a matching reader always wins) and before
//! the generic fetch. Automatic: one extra request per host and process, the
//! verdict (found or not served) cached for [`CACHE_TTL`].

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::{SiteContent, SiteMetadata};

/// How long a host's verdict is kept.
pub(crate) const CACHE_TTL: Duration = Duration::from_secs(3600);

/// Hosts kept at once; the map is cleared when it fills.
pub(crate) const CACHE_HOSTS: usize = 256;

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
pub(crate) fn has_title(_body: &str) -> bool {
    false
}

/// Every link target in `body`, resolved against `base`, fragments dropped.
pub(crate) fn linked_urls(_body: &str, _base: &str) -> Vec<String> {
    Vec::new()
}

/// How `page_url` is served by the llms.txt at `llms_url` with `body`.
pub(crate) fn plan(_page_url: &str, _llms_url: &str, _body: &str) -> Use {
    Use::Skip
}

/// The body of `fetched` when it may stand for `requested`: same host after
/// redirects. `need_title` is set for the llms.txt itself.
pub(crate) fn accept(_requested: &str, _fetched: &Fetched, _need_title: bool) -> Option<String> {
    None
}

/// Whether a request may consult llms.txt at all: no cookies (the caller
/// wants the logged-in page, and cookies never go to another path) and no
/// page already fetched.
pub(crate) fn eligible(_cookies: Option<&str>, _prefetched: bool) -> bool {
    true
}

/// Per-host verdicts: the llms.txt body, or `None` for a host that serves none.
#[derive(Default)]
pub(crate) struct Cache {
    hosts: Mutex<HashMap<String, (Instant, Option<Arc<String>>)>>,
}

impl Cache {
    /// The verdict for `origin`, calling `fetch` once when there is none or
    /// it is older than [`CACHE_TTL`] at `now`.
    pub(crate) async fn get<F>(&self, _origin: &str, _now: Instant, fetch: F) -> Option<Arc<String>>
    where
        F: AsyncFnOnce() -> Option<String>,
    {
        let _ = &self.hosts;
        fetch().await.map(Arc::new)
    }
}

/// The site's llms.txt as the content of `page_url`, if it applies.
pub(crate) async fn extract<F>(
    _page_url: &str,
    _cache: &Cache,
    _now: Instant,
    _fetch: &F,
) -> Option<SiteContent>
where
    F: AsyncFn(&str) -> Option<Fetched>,
{
    let _ = SiteMetadata {
        author: None,
        title: None,
        published: None,
        platform: String::new(),
        canonical_url: String::new(),
        media_urls: Vec::new(),
        engagement: None,
    };
    None
}

#[cfg(test)]
#[path = "llms_txt_tests.rs"]
mod tests;
