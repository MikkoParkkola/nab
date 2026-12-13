// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0

//! `robots.txt` for nab's automated paths (batch fetch, watch): RFC 9309.
//!
//! A one-off fetch the user asks for is not governed by this module. The paths
//! that fetch in bulk or on a schedule ask [`RobotsCache::check`] before they
//! request a URL, and report a skip instead of making the request.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::Notify;

/// The most origins a cache holds.
const MAX_ORIGINS: usize = 4096;

/// The most of a robots.txt that is read (RFC 9309 2.5: at least 500 KiB).
pub const MAX_ROBOTS_BYTES: usize = 500 * 1024;

/// One `Allow` or `Disallow` line, its pattern already normalised.
#[derive(Debug, Clone)]
struct Rule {
    allow: bool,
    pattern: String,
}

/// The rules of the `User-agent` lines that precede them.
#[derive(Debug, Clone)]
struct Group {
    /// Lower-case product tokens, `*` for any.
    agents: Vec<String>,
    rules: Vec<Rule>,
}

/// A parsed robots.txt.
#[derive(Debug, Clone, Default)]
pub struct Robots {
    groups: Vec<Group>,
    /// `Disallow: /` for every agent (a server that could not be asked).
    blocked: bool,
}

impl Robots {
    /// Parse the text of a robots.txt.
    #[must_use]
    pub fn parse(text: &str) -> Self {
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        let mut groups: Vec<Group> = Vec::new();
        // True once the last group has a rule: the next `User-agent` starts a
        // new group instead of joining it.
        let mut has_rules = false;
        for line in text.lines() {
            let line = line.split('#').next().unwrap_or("").trim();
            let Some((key, value)) = line.split_once(':') else {
                continue;
            };
            let (key, value) = (key.trim().to_ascii_lowercase(), value.trim());
            match key.as_str() {
                "user-agent" => {
                    let agent = value.to_ascii_lowercase();
                    match groups.last_mut() {
                        Some(group) if !has_rules => group.agents.push(agent),
                        _ => groups.push(Group {
                            agents: vec![agent],
                            rules: Vec::new(),
                        }),
                    }
                    has_rules = false;
                }
                "allow" | "disallow" => {
                    let allow = key == "allow";
                    // An empty `Disallow` allows everything and an empty
                    // `Allow` says nothing, but either line still ends the
                    // group's `User-agent` list. Rules before any
                    // `User-agent` line are ignored.
                    if let Some(group) = groups.last_mut() {
                        has_rules = true;
                        if !value.is_empty() {
                            group.rules.push(Rule {
                                allow,
                                pattern: normalise_path(value),
                            });
                        }
                    }
                }
                _ => {}
            }
        }
        Self {
            groups,
            blocked: false,
        }
    }

    /// No rule at all: everything is allowed.
    #[must_use]
    pub fn allow_all() -> Self {
        Self::default()
    }

    /// `Disallow: /` for every agent.
    #[must_use]
    pub fn disallow_all() -> Self {
        Self {
            groups: Vec::new(),
            blocked: true,
        }
    }

    /// Whether `agent` (a product token such as `nab`) may fetch
    /// `path_and_query`.
    #[must_use]
    pub fn allows(&self, agent: &str, path_and_query: &str) -> bool {
        let path = normalise_path(path_and_query);
        // robots.txt itself is always fetchable.
        if path == "/robots.txt" || path.starts_with("/robots.txt?") {
            return true;
        }
        if self.blocked {
            return false;
        }
        let agent = agent.to_ascii_lowercase();
        let named = |token: &str| {
            self.groups
                .iter()
                .filter(|group| group.agents.iter().any(|a| a == token))
                .flat_map(|group| group.rules.iter())
                .collect::<Vec<_>>()
        };
        // The group for this agent; the `*` group only when it has none.
        let own_group = self
            .groups
            .iter()
            .any(|group| group.agents.contains(&agent));
        let rules = if own_group { named(&agent) } else { named("*") };
        // The longest matching pattern wins; a tie goes to `Allow`.
        let best = rules
            .into_iter()
            .filter(|rule| pattern_matches(&rule.pattern, &path))
            .max_by_key(|rule| (rule.pattern.len(), rule.allow));
        best.is_none_or(|rule| rule.allow)
    }
}

/// Whether `pattern` (`*` any run, a trailing `$` the end) matches the start
/// of `path`.
fn pattern_matches(pattern: &str, path: &str) -> bool {
    let (pattern, anchored) = pattern
        .strip_suffix('$')
        .map_or((pattern, false), |p| (p, true));
    let parts: Vec<&str> = pattern.split('*').collect();
    let first = parts[0];
    if !path.starts_with(first) {
        return false;
    }
    let mut at = first.len();
    if parts.len() == 1 {
        return !anchored || path.len() == at;
    }
    let last = parts.len() - 1;
    for (i, part) in parts.iter().enumerate().skip(1) {
        if i == last && anchored {
            return path.len() >= at + part.len() && path.ends_with(part);
        }
        match path[at..].find(part) {
            Some(found) => at += found + part.len(),
            None => return false,
        }
    }
    true
}

/// A path or rule pattern in the form both sides are compared in: non-ASCII
/// characters as percent-encoded UTF-8, `%xx` digits in upper case, `%xx` of
/// unreserved characters decoded, everything else (including `*` and `$`)
/// as written.
#[must_use]
pub fn normalise_path(path: &str) -> String {
    let bytes = path.as_bytes();
    let mut out = String::with_capacity(path.len());
    let mut i = 0;
    while i < bytes.len() {
        let byte = bytes[i];
        if byte == b'%'
            && let Some(decoded) = bytes
                .get(i + 1..i + 3)
                .and_then(|hex| std::str::from_utf8(hex).ok())
                .and_then(|hex| u8::from_str_radix(hex, 16).ok())
        {
            if decoded.is_ascii_alphanumeric() || b"-._~".contains(&decoded) {
                out.push(char::from(decoded));
            } else {
                let _ = write!(out, "%{decoded:02X}");
            }
            i += 3;
        } else if byte.is_ascii() {
            out.push(char::from(byte));
            i += 1;
        } else {
            let _ = write!(out, "%{byte:02X}");
            i += 1;
        }
    }
    out
}

/// The text of a robots.txt body read up to [`MAX_ROBOTS_BYTES`]: when the cap
/// cut the body (`truncated`), the partial final line is dropped.
// RED stub: `truncated` is not read yet.
#[must_use]
pub fn robots_text(body: &[u8], _truncated: bool) -> String {
    let kept = if body.len() > MAX_ROBOTS_BYTES {
        let head = &body[..MAX_ROBOTS_BYTES];
        head.iter()
            .rposition(|&b| b == b'\n')
            .map_or(&head[..0], |end| &head[..=end])
    } else {
        body
    };
    String::from_utf8_lossy(kept).into_owned()
}

/// What fetching `/robots.txt` came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fetched {
    /// The file.
    Body(String),
    /// Not available (a 4xx, or a redirect that could not be followed): no
    /// restrictions.
    Unavailable,
    /// The server could not be asked (5xx, network error, timeout): the paths
    /// that can wait skip this run.
    Unreachable,
}

/// How a robots.txt response status is handled (RFC 9309 2.3.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusClass {
    /// 2xx: read the body.
    Body,
    /// 3xx: follow, up to [`MAX_ROBOTS_REDIRECTS`].
    Redirect,
    /// 4xx: no restrictions.
    Unavailable,
    /// 5xx and anything else: unreachable.
    Unreachable,
}

/// The redirects followed when fetching a robots.txt (RFC 9309 2.3.1.2).
pub const MAX_ROBOTS_REDIRECTS: usize = 5;

/// Classify a robots.txt response status.
#[must_use]
pub fn classify_status(status: u16) -> StatusClass {
    match status {
        200..=299 => StatusClass::Body,
        300..=399 => StatusClass::Redirect,
        400..=499 => StatusClass::Unavailable,
        _ => StatusClass::Unreachable,
    }
}

/// Why a URL was skipped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    /// robots.txt disallows it.
    Disallowed,
    /// robots.txt could not be fetched, so this run does not fetch the URL.
    Unreachable,
}

impl Reason {
    /// The words reports use.
    #[must_use]
    pub fn describe(self) -> &'static str {
        match self {
            Self::Disallowed => "disallowed by robots.txt",
            Self::Unreachable => "robots.txt unreachable, skipped this run",
        }
    }
}

/// The answer for one URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Allowed,
    Skipped(Reason),
}

/// Split a URL into its origin (`scheme://host[:port]`) and `path?query`.
#[must_use]
pub fn origin_and_path(url: &str) -> Option<(String, String)> {
    let url = url::Url::parse(url).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    // `Url` lower-cases the host and drops a default port.
    let host = url.host_str()?;
    let origin = match url.port() {
        Some(port) => format!("{}://{host}:{port}", url.scheme()),
        None => format!("{}://{host}", url.scheme()),
    };
    let path = match url.query() {
        Some(query) => format!("{}?{query}", url.path()),
        None => url.path().to_string(),
    };
    Some((origin, path))
}

/// One origin's entry.
enum Slot {
    /// Someone is fetching it; wait for the notification, then look again.
    Loading(Arc<Notify>),
    /// `None`: the robots.txt could not be fetched.
    Ready {
        robots: Option<Arc<Robots>>,
        expires: Instant,
    },
}

/// robots.txt policies by origin, one fetch per origin.
pub struct RobotsCache {
    ttl: Duration,
    unreachable_ttl: Duration,
    slots: Mutex<HashMap<String, Slot>>,
}

impl std::fmt::Debug for RobotsCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RobotsCache").finish_non_exhaustive()
    }
}

/// Clears a `Loading` slot and wakes its waiters if the loader is dropped
/// before it stored an answer.
struct LoadGuard<'a> {
    cache: &'a RobotsCache,
    origin: &'a str,
    notify: Arc<Notify>,
}

impl Drop for LoadGuard<'_> {
    fn drop(&mut self) {
        let mut slots = self.cache.lock();
        if matches!(slots.get(self.origin), Some(Slot::Loading(_))) {
            slots.remove(self.origin);
        }
        drop(slots);
        self.notify.notify_waiters();
    }
}

impl RobotsCache {
    /// `ttl` keeps a fetched policy; `unreachable_ttl` keeps an unreachable
    /// answer (zero: ask again next time).
    #[must_use]
    pub fn new(ttl: Duration, unreachable_ttl: Duration) -> Self {
        Self::with_capacity(ttl, unreachable_ttl, MAX_ORIGINS)
    }

    /// [`Self::new`] holding at most `capacity` origins.
    // RED stub: the bound is not applied yet.
    #[must_use]
    pub(crate) fn with_capacity(
        ttl: Duration,
        unreachable_ttl: Duration,
        _capacity: usize,
    ) -> Self {
        Self {
            ttl,
            unreachable_ttl,
            slots: Mutex::new(HashMap::new()),
        }
    }

    /// How many origins the cache holds (loading ones included).
    #[cfg(test)]
    fn len(&self) -> usize {
        self.lock().len()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Slot>> {
        self.slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Whether `agent` may fetch `url`. `fetch` gets the robots.txt URL and
    /// runs at most once per origin while the answer is cached, through
    /// whatever client the caller fetches pages with.
    pub async fn check<F, Fut>(&self, url: &str, agent: &str, fetch: F) -> Verdict
    where
        F: FnOnce(String) -> Fut,
        Fut: Future<Output = Fetched>,
    {
        let Some((origin, path)) = origin_and_path(url) else {
            return Verdict::Allowed;
        };
        let notify = loop {
            let wait = {
                let mut slots = self.lock();
                match slots.get(&origin) {
                    Some(Slot::Ready { robots, expires }) if Instant::now() < *expires => {
                        return verdict(robots.as_deref(), agent, &path);
                    }
                    Some(Slot::Loading(notify)) => {
                        // Created under the lock, so the wake-up cannot be missed.
                        Some(Arc::clone(notify).notified_owned())
                    }
                    _ => {
                        let notify = Arc::new(Notify::new());
                        slots.insert(origin.clone(), Slot::Loading(Arc::clone(&notify)));
                        break notify;
                    }
                }
            };
            if let Some(woken) = wait {
                woken.await;
            }
        };
        let guard = LoadGuard {
            cache: self,
            origin: &origin,
            notify,
        };
        let robots = match fetch(format!("{origin}/robots.txt")).await {
            Fetched::Body(text) => Some(Arc::new(Robots::parse(&text))),
            Fetched::Unavailable => Some(Arc::new(Robots::allow_all())),
            Fetched::Unreachable => None,
        };
        let ttl = if robots.is_some() {
            self.ttl
        } else {
            self.unreachable_ttl
        };
        let answer = verdict(robots.as_deref(), agent, &path);
        self.lock().insert(
            origin.clone(),
            Slot::Ready {
                robots,
                expires: Instant::now() + ttl,
            },
        );
        drop(guard);
        answer
    }
}

fn verdict(robots: Option<&Robots>, agent: &str, path: &str) -> Verdict {
    match robots {
        None => Verdict::Skipped(Reason::Unreachable),
        Some(robots) if robots.allows(agent, path) => Verdict::Allowed,
        Some(_) => Verdict::Skipped(Reason::Disallowed),
    }
}

/// Fetch a robots.txt with a client that does not follow redirects: follow up
/// to [`MAX_ROBOTS_REDIRECTS`] hops here (each target vetted by `vet`; one it
/// refuses makes the file unreachable), read at most [`MAX_ROBOTS_BYTES`].
pub async fn fetch_robots(
    client: &reqwest::Client,
    url: &str,
    vet: &(dyn Fn(&str) -> anyhow::Result<()> + Sync),
) -> Fetched {
    let mut target = url.to_string();
    for _ in 0..=MAX_ROBOTS_REDIRECTS {
        let Ok(mut response) = client.get(&target).send().await else {
            return Fetched::Unreachable;
        };
        match classify_status(response.status().as_u16()) {
            StatusClass::Body => {
                let mut body = Vec::new();
                while body.len() <= MAX_ROBOTS_BYTES {
                    match response.chunk().await {
                        Ok(Some(chunk)) => body.extend_from_slice(&chunk),
                        Ok(None) => break,
                        Err(_) => return Fetched::Unreachable,
                    }
                }
                return Fetched::Body(robots_text(&body, false));
            }
            StatusClass::Redirect => {
                let next = response
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| response.url().join(v).ok());
                match next {
                    Some(next) if vet(next.as_str()).is_ok() => target = next.to_string(),
                    Some(_) => return Fetched::Unreachable,
                    None => return Fetched::Unavailable,
                }
            }
            StatusClass::Unavailable => return Fetched::Unavailable,
            StatusClass::Unreachable => return Fetched::Unreachable,
        }
    }
    Fetched::Unavailable // more than five redirects: as if there were none
}

/// Where a redirect hop stands, for the caller that builds its request.
#[derive(Debug, Clone, Copy)]
pub struct Hop {
    /// Same origin as the first request: credentials may travel.
    pub same_origin: bool,
    /// 307/308: the method and body stay; otherwise the hop is a plain GET.
    pub keep_method: bool,
}

/// What [`send_checked`] came to.
pub enum Sent {
    Response(reqwest::Response),
    /// Skipped before requesting `url` (the first URL or a redirect target).
    Skipped {
        url: String,
        reason: Reason,
    },
    /// The request failed, or `vet` refused a redirect target.
    Failed(anyhow::Error),
}

/// A `vet` that admits every URL, for paths with no SSRF guard of their own.
///
/// # Errors
/// Never.
pub fn admit_all(_url: &str) -> anyhow::Result<()> {
    Ok(())
}

/// What a caller of [`send_checked`] hooks in: `pace` runs before each request
/// (the per-domain rate limit), robots.txt requests included; `vet` is asked
/// about every redirect target first, robots.txt redirects included, and an
/// `Err` ends the request.
pub struct Hooks<P, V> {
    pub pace: P,
    pub vet: V,
}

/// Send a request on an automated path: robots.txt is checked for the first
/// URL and again for every redirect target, on the target's own origin, and a
/// disallowed target is not requested. `client` must not follow redirects;
/// `max_redirects` 0 returns a 3xx as is.
pub async fn send_checked<B, P, PF, V>(
    cache: &RobotsCache,
    agent: &str,
    client: &reqwest::Client,
    url: &str,
    max_redirects: usize,
    build: B,
    hooks: Hooks<P, V>,
) -> Sent
where
    B: Fn(&str, Hop) -> reqwest::RequestBuilder,
    P: Fn(String) -> PF,
    PF: Future<Output = ()>,
    V: Fn(&str) -> anyhow::Result<()> + Sync,
{
    let first = url.to_string();
    let mut target = first.clone();
    let mut hop = Hop {
        same_origin: true,
        keep_method: true,
    };
    let (pace, vet) = (&hooks.pace, &hooks.vet);
    for followed in 0..=max_redirects {
        let robots_fetch = |robots_url: String| async move {
            pace(robots_url.clone()).await;
            fetch_robots(client, &robots_url, vet).await
        };
        if let Verdict::Skipped(reason) = cache.check(&target, agent, robots_fetch).await {
            return Sent::Skipped {
                url: target,
                reason,
            };
        }
        pace(target.clone()).await;
        let response = match build(&target, hop).send().await {
            Ok(response) => response,
            Err(e) => return Sent::Failed(e.into()),
        };
        let status = response.status();
        if followed == max_redirects || !status.is_redirection() {
            return Sent::Response(response);
        }
        let Some(next) = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| response.url().join(v).ok())
        else {
            return Sent::Response(response);
        };
        if let Err(e) = vet(next.as_str()) {
            return Sent::Failed(e);
        }
        hop = Hop {
            same_origin: origin_and_path(first.as_str()).map(|o| o.0)
                == origin_and_path(next.as_str()).map(|o| o.0),
            keep_method: matches!(status.as_u16(), 307 | 308),
        };
        target = next.to_string();
    }
    unreachable!("the loop returns on its last pass")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn allowed(text: &str, agent: &str, path: &str) -> bool {
        Robots::parse(text).allows(agent, path)
    }

    #[test]
    fn no_rules_allows_everything() {
        assert!(allowed("", "nab", "/anything"));
        assert!(allowed("# only a comment\n", "nab", "/anything"));
        assert!(Robots::allow_all().allows("nab", "/x"));
    }

    #[test]
    fn disallow_all_blocks_every_path_but_robots_txt() {
        let robots = Robots::disallow_all();
        assert!(!robots.allows("nab", "/"));
        assert!(!robots.allows("nab-watch", "/a/b?c=d"));
        assert!(robots.allows("nab", "/robots.txt"));
    }

    #[test]
    fn a_disallow_blocks_its_prefix_for_a_named_agent() {
        let text = "User-agent: nab\nDisallow: /private\n";
        assert!(!allowed(text, "nab", "/private"));
        assert!(!allowed(text, "nab", "/private/x?y=1"));
        assert!(allowed(text, "nab", "/public"));
        assert!(allowed(text, "nab", "/priv"));
    }

    #[test]
    fn the_star_group_applies_when_the_agent_has_no_group() {
        let text = "User-agent: *\nDisallow: /a\n\nUser-agent: other\nDisallow: /b\n";
        assert!(!allowed(text, "nab", "/a"));
        assert!(allowed(text, "nab", "/b"));
    }

    #[test]
    fn a_named_group_replaces_the_star_group_it_does_not_add_to_it() {
        let text = "User-agent: *\nDisallow: /a\n\nUser-agent: nab\nDisallow: /b\n";
        assert!(allowed(text, "nab", "/a"));
        assert!(!allowed(text, "nab", "/b"));
    }

    #[test]
    fn each_client_uses_only_its_own_token() {
        // The watcher never falls back to the `nab` group.
        let text = "User-agent: nab\nDisallow: /\n\nUser-agent: *\nDisallow: /star\n";
        assert!(!allowed(text, "nab", "/page"));
        assert!(allowed(text, "nab-watch", "/page"));
        assert!(!allowed(text, "nab-watch", "/star"));
    }

    #[test]
    fn agent_and_directive_names_ignore_case_and_groups_with_one_token_merge() {
        let text = "USER-AGENT: NAB\ndisallow: /a\n\nuser-agent: nab\nDISALLOW: /b\n";
        assert!(!allowed(text, "nab", "/a"));
        assert!(!allowed(text, "nab", "/b"));
        assert!(!allowed(text, "NaB", "/a"));
    }

    #[test]
    fn consecutive_user_agent_lines_share_their_rules() {
        let text = "User-agent: a\nUser-agent: nab\nDisallow: /x\n";
        assert!(!allowed(text, "nab", "/x"));
        assert!(!allowed(text, "a", "/x"));
        assert!(allowed(text, "other", "/x"));
    }

    #[test]
    fn the_longest_matching_rule_wins_and_a_tie_allows() {
        let text = "User-agent: nab\nDisallow: /a\nAllow: /a/b\nDisallow: /a/b/c\n\
                    Disallow: /t\nAllow: /t\n";
        assert!(!allowed(text, "nab", "/a/x"));
        assert!(allowed(text, "nab", "/a/b/x"));
        assert!(!allowed(text, "nab", "/a/b/c/d"));
        assert!(allowed(text, "nab", "/t"), "a tie allows");
    }

    #[test]
    fn wildcards_and_the_end_anchor_follow_rfc_9309() {
        let text = "User-agent: nab\nDisallow: /*.pdf$\nDisallow: /tmp*/cache\n\
                    Allow: /tmp/ok/cache\n";
        assert!(!allowed(text, "nab", "/doc.pdf"));
        assert!(allowed(text, "nab", "/doc.pdf?x=1"), "the $ ends the match");
        assert!(allowed(text, "nab", "/doc.pdfx"));
        assert!(!allowed(text, "nab", "/tmp123/cache"));
        assert!(allowed(text, "nab", "/tmp/ok/cache"));
    }

    #[test]
    fn an_empty_disallow_allows_everything_and_a_slash_blocks_everything() {
        assert!(allowed("User-agent: nab\nDisallow:\n", "nab", "/x"));
        assert!(!allowed("User-agent: nab\nDisallow: /\n", "nab", "/x"));
    }

    #[test]
    fn robots_txt_itself_is_always_allowed() {
        let text = "User-agent: *\nDisallow: /\n";
        assert!(allowed(text, "nab", "/robots.txt"));
    }

    #[test]
    fn a_bom_comments_unknown_lines_and_crlf_are_tolerated() {
        let text = "\u{feff}# c\r\nSitemap: /s.xml\r\nUser-agent: nab # trailing\r\n\
                    Crawl-delay: 5\r\nDisallow: /x # why\r\n";
        assert!(!allowed(text, "nab", "/x"));
        assert!(allowed(text, "nab", "/y"));
    }

    #[test]
    fn rules_before_any_user_agent_line_are_ignored() {
        assert!(allowed(
            "Disallow: /x\nUser-agent: nab\nDisallow: /y\n",
            "nab",
            "/x"
        ));
    }

    #[test]
    fn the_query_string_is_part_of_the_matched_path() {
        let text = "User-agent: nab\nDisallow: /search?q=\n";
        assert!(!allowed(text, "nab", "/search?q=cats"));
        assert!(allowed(text, "nab", "/search"));
    }

    #[test]
    fn paths_are_compared_in_one_percent_encoding() {
        assert_eq!(normalise_path("/a%2fb"), "/a%2Fb", "hex digits upper-case");
        assert_eq!(normalise_path("/%7Euser"), "/~user", "unreserved decoded");
        assert_eq!(normalise_path("/%41%2D"), "/A-");
        assert_eq!(normalise_path("/caf\u{e9}"), "/caf%C3%A9", "UTF-8 encoded");
        assert_eq!(normalise_path("/caf%c3%a9"), "/caf%C3%A9");
        assert_eq!(normalise_path("/a*b$"), "/a*b$", "wildcard syntax kept");
        assert_eq!(
            normalise_path("/a%2"),
            "/a%2",
            "a broken escape is left alone"
        );
    }

    #[test]
    fn an_encoded_rule_and_a_raw_path_match_each_other() {
        let text = "User-agent: nab\nDisallow: /caf%c3%a9\nDisallow: /%7Ehome\n";
        assert!(!allowed(text, "nab", "/caf\u{e9}"));
        assert!(!allowed(text, "nab", "/caf%C3%A9/menu"));
        assert!(!allowed(text, "nab", "/~home"));
        assert!(allowed(text, "nab", "/cafe"));
    }

    #[test]
    fn a_body_over_the_cap_is_cut_and_loses_its_partial_last_line() {
        let line = "Disallow: /abcdefgh1\n"; // 21 bytes; the cap falls inside a line
        assert_eq!(line.len(), 21);
        let body = line.repeat(30_000);
        let text = robots_text(&body.as_bytes()[..MAX_ROBOTS_BYTES], true);
        assert!(text.len() <= MAX_ROBOTS_BYTES);
        assert!(text.ends_with('\n'));
        assert_eq!(text.len(), 21 * (MAX_ROBOTS_BYTES / 21));
        let small = "User-agent: nab\nDisallow: /x";
        assert_eq!(
            robots_text(small.as_bytes(), false),
            small,
            "not truncated: as is"
        );
    }

    #[test]
    fn a_truncated_body_of_exactly_the_cap_drops_its_partial_last_line() {
        // `request_safe` hands over at most the cap, flagged truncated: the
        // body is not longer than the cap, so its length alone says nothing.
        let whole = MAX_ROBOTS_BYTES / 21;
        let mut body = "Disallow: /abcdefgh1\n".repeat(whole);
        let rest = MAX_ROBOTS_BYTES - body.len();
        body.push_str(&"Disallow: /partial-line-x"[..rest]);
        assert_eq!(body.len(), MAX_ROBOTS_BYTES);
        let cut = robots_text(body.as_bytes(), true);
        assert_eq!(cut.len(), 21 * whole, "{} bytes kept", cut.len());
        assert_eq!(robots_text(body.as_bytes(), false).len(), MAX_ROBOTS_BYTES);
    }

    #[test]
    fn a_lone_carriage_return_ends_a_line() {
        let text = "User-agent: nab\rDisallow: /x\r";
        assert!(!allowed(text, "nab", "/x"));
        assert!(allowed(text, "nab", "/y"));
    }

    #[test]
    fn a_rule_value_follows_google_s_leading_slash_and_star_handling() {
        // `*` alone blocks everything; a value that starts with neither `/`
        // nor `*` is ignored.
        assert!(!allowed("User-agent: nab\nDisallow: *\n", "nab", "/x"));
        assert!(allowed(
            "User-agent: nab\nDisallow: private\n",
            "nab",
            "/private"
        ));
        assert!(!allowed(
            "User-agent: nab\nDisallow: /\nAllow: foo\n",
            "nab",
            "/foo"
        ));
        // A bare star keeps its own length for precedence: it ties `/`, and
        // an Allow wins the tie, whichever order the lines come in.
        assert!(allowed(
            "User-agent: nab\nDisallow: *\nAllow: /\n",
            "nab",
            "/x"
        ));
        assert!(allowed(
            "User-agent: nab\nAllow: /\nDisallow: *\n",
            "nab",
            "/x"
        ));
        assert!(allowed(
            "User-agent: nab\nAllow: *\nDisallow: /\n",
            "nab",
            "/x"
        ));
        // A longer Allow still wins over the bare star.
        let text = "User-agent: nab\nDisallow: *\nAllow: /ok\n";
        assert!(allowed(text, "nab", "/ok/page"));
        assert!(!allowed(text, "nab", "/other"));
    }

    #[test]
    fn an_escaped_star_or_dollar_in_a_rule_is_the_literal_character() {
        let text = "User-agent: nab\nDisallow: /a%2Ab\nDisallow: /p%24\n";
        assert!(!allowed(text, "nab", "/a*b"), "literal star");
        assert!(!allowed(text, "nab", "/a%2Ab"));
        assert!(allowed(text, "nab", "/aXb"), "not a wildcard");
        assert!(!allowed(text, "nab", "/p$"), "literal dollar");
        assert!(allowed(text, "nab", "/p"), "not an end anchor");
        // The unescaped characters keep their meaning.
        let wild = "User-agent: nab\nDisallow: /a*b\nDisallow: /q$\n";
        assert!(!allowed(wild, "nab", "/aXb"));
        assert!(!allowed(wild, "nab", "/q"));
        assert!(allowed(wild, "nab", "/q/more"));
    }

    #[test]
    fn a_percent_sign_needs_exactly_two_hex_digits() {
        assert_eq!(normalise_path("/a%+Ab"), "/a%+Ab", "a sign is not a digit");
        assert_eq!(normalise_path("/a%-1b"), "/a%-1b");
    }

    #[test]
    fn statuses_are_classified_the_way_rfc_9309_says() {
        for status in [200, 204, 206] {
            assert_eq!(classify_status(status), StatusClass::Body, "{status}");
        }
        for status in [301, 302, 303, 307, 308] {
            assert_eq!(classify_status(status), StatusClass::Redirect, "{status}");
        }
        for status in [400, 401, 403, 404, 410, 429] {
            assert_eq!(
                classify_status(status),
                StatusClass::Unavailable,
                "{status}"
            );
        }
        for status in [500, 502, 503, 599, 0, 100] {
            assert_eq!(
                classify_status(status),
                StatusClass::Unreachable,
                "{status}"
            );
        }
    }

    #[test]
    fn the_two_reasons_read_differently() {
        assert_eq!(Reason::Disallowed.describe(), "disallowed by robots.txt");
        assert_eq!(
            Reason::Unreachable.describe(),
            "robots.txt unreachable, skipped this run"
        );
    }

    #[test]
    fn a_url_splits_into_its_origin_and_its_path_with_query() {
        let split = |url: &str| origin_and_path(url);
        assert_eq!(
            split("https://Example.com/a/b?c=1#frag"),
            Some(("https://example.com".into(), "/a/b?c=1".into()))
        );
        assert_eq!(
            split("http://h:8080"),
            Some(("http://h:8080".into(), "/".into()))
        );
        assert_eq!(
            split("https://h:443/x"),
            Some(("https://h".into(), "/x".into()))
        );
        assert_ne!(
            split("http://h/x"),
            split("https://h/x"),
            "scheme is part of it"
        );
        assert_eq!(split("ftp://h/x"), None);
        assert_eq!(split("not a url"), None);
    }

    // ── Cache ────────────────────────────────────────────────────────────────

    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const DAY: Duration = Duration::from_hours(24);

    /// A fetcher that counts its calls, records the URL asked for and answers
    /// with `answer`.
    fn counting(
        answer: Fetched,
        calls: &Arc<AtomicUsize>,
        seen: &Arc<std::sync::Mutex<Vec<String>>>,
    ) -> impl FnOnce(String) -> std::future::Ready<Fetched> {
        let calls = Arc::clone(calls);
        let seen = Arc::clone(seen);
        move |url| {
            calls.fetch_add(1, Ordering::SeqCst);
            seen.lock().unwrap().push(url);
            std::future::ready(answer)
        }
    }

    fn probe() -> (Arc<AtomicUsize>, Arc<std::sync::Mutex<Vec<String>>>) {
        (Arc::new(AtomicUsize::new(0)), Arc::default())
    }

    #[tokio::test]
    async fn a_policy_is_fetched_once_per_origin_and_applied_to_every_url() {
        let cache = RobotsCache::new(DAY, DAY);
        let (calls, seen) = probe();
        let body = Fetched::Body("User-agent: nab\nDisallow: /private\n".into());
        let first = cache
            .check(
                "https://h.test/ok",
                "nab",
                counting(body.clone(), &calls, &seen),
            )
            .await;
        let second = cache
            .check(
                "https://h.test/private/x",
                "nab",
                counting(body, &calls, &seen),
            )
            .await;
        assert_eq!(first, Verdict::Allowed);
        assert_eq!(second, Verdict::Skipped(Reason::Disallowed));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(*seen.lock().unwrap(), vec!["https://h.test/robots.txt"]);
    }

    #[tokio::test]
    async fn concurrent_checks_for_one_origin_share_one_fetch() {
        let cache = Arc::new(RobotsCache::new(DAY, DAY));
        let calls = Arc::new(AtomicUsize::new(0));
        let tasks: Vec<_> = (0..8)
            .map(|i| {
                let cache = Arc::clone(&cache);
                let calls = Arc::clone(&calls);
                tokio::spawn(async move {
                    cache
                        .check(
                            &format!("https://h.test/p{i}"),
                            "nab",
                            move |_| async move {
                                calls.fetch_add(1, Ordering::SeqCst);
                                tokio::time::sleep(Duration::from_millis(30)).await;
                                Fetched::Body("User-agent: *\nDisallow: /p3\n".into())
                            },
                        )
                        .await
                })
            })
            .collect();
        let mut skipped = 0;
        for task in tasks {
            if task.await.unwrap() == Verdict::Skipped(Reason::Disallowed) {
                skipped += 1;
            }
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(skipped, 1);
    }

    #[tokio::test]
    async fn the_scheme_host_and_port_each_make_their_own_origin() {
        let cache = RobotsCache::new(DAY, DAY);
        let (calls, seen) = probe();
        for url in [
            "http://h.test/a",
            "https://h.test/a",
            "https://h.test:8443/a",
            "https://o.test/a",
        ] {
            let _ = cache
                .check(url, "nab", counting(Fetched::Unavailable, &calls, &seen))
                .await;
        }
        assert_eq!(calls.load(Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn an_unavailable_robots_txt_allows_everything() {
        let cache = RobotsCache::new(DAY, DAY);
        let (calls, seen) = probe();
        let verdict = cache
            .check(
                "https://h.test/x",
                "nab",
                counting(Fetched::Unavailable, &calls, &seen),
            )
            .await;
        assert_eq!(verdict, Verdict::Allowed);
    }

    #[tokio::test]
    async fn an_unreachable_robots_txt_skips_and_is_asked_again_when_not_cached() {
        let cache = RobotsCache::new(DAY, Duration::ZERO);
        let (calls, seen) = probe();
        for _ in 0..2 {
            let verdict = cache
                .check(
                    "https://h.test/x",
                    "nab",
                    counting(Fetched::Unreachable, &calls, &seen),
                )
                .await;
            assert_eq!(verdict, Verdict::Skipped(Reason::Unreachable));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 2, "retried, not remembered");
    }

    #[tokio::test]
    async fn an_unreachable_answer_is_remembered_for_its_ttl() {
        let cache = RobotsCache::new(DAY, DAY);
        let (calls, seen) = probe();
        for _ in 0..3 {
            let _ = cache
                .check(
                    "https://h.test/x",
                    "nab",
                    counting(Fetched::Unreachable, &calls, &seen),
                )
                .await;
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn an_expired_policy_is_fetched_again() {
        let cache = RobotsCache::new(Duration::ZERO, Duration::ZERO);
        let (calls, seen) = probe();
        for _ in 0..2 {
            let _ = cache
                .check(
                    "https://h.test/x",
                    "nab",
                    counting(Fetched::Unavailable, &calls, &seen),
                )
                .await;
        }
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn the_cache_holds_a_bounded_number_of_origins() {
        let cache = RobotsCache::with_capacity(DAY, DAY, 4);
        let (calls, seen) = probe();
        for n in 0..12 {
            let url = format!("https://o{n}.test/x");
            let _ = cache
                .check(&url, "nab", counting(Fetched::Unavailable, &calls, &seen))
                .await;
            assert!(cache.len() <= 4, "{} origins held", cache.len());
        }
        assert_eq!(calls.load(Ordering::SeqCst), 12);
    }

    #[tokio::test]
    async fn a_zero_ttl_answer_still_reaches_every_waiter_of_its_load() {
        let cache = Arc::new(RobotsCache::new(Duration::ZERO, Duration::ZERO));
        let calls = Arc::new(AtomicUsize::new(0));
        let tasks: Vec<_> = (0..8)
            .map(|_| {
                let (cache, calls) = (Arc::clone(&cache), Arc::clone(&calls));
                tokio::spawn(async move {
                    cache
                        .check("https://h.test/p", "nab", move |_| async move {
                            calls.fetch_add(1, Ordering::SeqCst);
                            tokio::time::sleep(Duration::from_millis(50)).await;
                            Fetched::Unreachable
                        })
                        .await
                })
            })
            .collect();
        for task in tasks {
            assert_eq!(task.await.unwrap(), Verdict::Skipped(Reason::Unreachable));
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "the waiters asked the server again one after another"
        );
    }

    #[tokio::test]
    async fn a_new_origin_waits_for_a_slot_when_every_slot_is_loading() {
        let cache = Arc::new(RobotsCache::with_capacity(DAY, DAY, 2));
        let finished = Arc::new(AtomicUsize::new(0));
        let slow = |origin: &'static str| {
            let (cache, finished) = (Arc::clone(&cache), Arc::clone(&finished));
            tokio::spawn(async move {
                cache
                    .check(origin, "nab", move |_| async move {
                        tokio::time::sleep(Duration::from_millis(150)).await;
                        finished.fetch_add(1, Ordering::SeqCst);
                        Fetched::Unavailable
                    })
                    .await
            })
        };
        let (a, b) = (slow("https://a.test/x"), slow("https://b.test/x"));
        tokio::time::sleep(Duration::from_millis(30)).await; // both are loading
        let done_when_c_started = Arc::new(AtomicUsize::new(usize::MAX));
        let c = {
            let (cache, finished, mark) = (
                Arc::clone(&cache),
                Arc::clone(&finished),
                Arc::clone(&done_when_c_started),
            );
            tokio::spawn(async move {
                cache
                    .check("https://c.test/x", "nab", move |_| async move {
                        mark.store(finished.load(Ordering::SeqCst), Ordering::SeqCst);
                        Fetched::Unavailable
                    })
                    .await
            })
        };
        for task in [a, b, c] {
            assert_eq!(task.await.unwrap(), Verdict::Allowed);
        }
        assert!(
            done_when_c_started.load(Ordering::SeqCst) >= 1,
            "the third origin started loading while both slots were still loading"
        );
        assert!(cache.len() <= 2);
    }

    #[tokio::test]
    async fn a_load_that_is_cancelled_hands_over_to_a_waiter() {
        let cache = Arc::new(RobotsCache::new(DAY, DAY));
        let calls = Arc::new(AtomicUsize::new(0));
        let first = {
            let (cache, calls) = (Arc::clone(&cache), Arc::clone(&calls));
            tokio::spawn(async move {
                cache
                    .check("https://h.test/p", "nab", move |_| async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_secs(30)).await;
                        Fetched::Unavailable
                    })
                    .await
            })
        };
        tokio::time::sleep(Duration::from_millis(30)).await;
        let waiter = {
            let (cache, calls) = (Arc::clone(&cache), Arc::clone(&calls));
            tokio::spawn(async move {
                cache
                    .check("https://h.test/p", "nab", move |_| async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        Fetched::Body("User-agent: nab\nDisallow: /p\n".into())
                    })
                    .await
            })
        };
        tokio::time::sleep(Duration::from_millis(30)).await;
        first.abort();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), waiter)
                .await
                .expect("the waiter was left waiting")
                .unwrap(),
            Verdict::Skipped(Reason::Disallowed)
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn urls_robots_txt_does_not_cover_are_allowed_without_a_fetch() {
        let cache = RobotsCache::new(DAY, DAY);
        let (calls, seen) = probe();
        for url in ["ftp://h.test/x", "not a url", "file:///etc/passwd"] {
            let verdict = cache
                .check(url, "nab", counting(Fetched::Unreachable, &calls, &seen))
                .await;
            assert_eq!(verdict, Verdict::Allowed, "{url}");
        }
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }
}
