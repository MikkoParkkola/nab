// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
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

use futures::future::BoxFuture;
use reqwest::header::{HeaderMap, HeaderValue, USER_AGENT};
use tokio::sync::Notify;
use tokio::sync::futures::OwnedNotified;
use url::Url;

use crate::http_client::{
    AcceleratedClient, BadLocation, HopGate, ReadBody, SafeFetchConfig, SafeFetchResponse,
    SafeRequestOptions, TooManyRedirects,
};
use crate::ssrf::SsrfPolicy;

/// The most origins a cache holds.
const MAX_ORIGINS: usize = 4096;

/// The most bytes of fetched robots.txt text a cache keeps: 32 MiB, 64 files
/// of the 500 KiB cap, or thousands of ordinary ones. It is a budget on the
/// fetched text, not on heap use: a dense file parses into more than its text.
const MAX_CACHE_BYTES: usize = 32 * 1024 * 1024;

/// The most of a robots.txt that is read (RFC 9309 2.5: at least 500 KiB).
pub const MAX_ROBOTS_BYTES: usize = 500 * 1024;

/// One `Allow` or `Disallow` line, its pattern already normalised.
#[derive(Debug, Clone)]
struct Rule {
    allow: bool,
    /// What is matched against the path (always starts with `/`).
    pattern: String,
    /// What the rules are ranked by: the length of the value as written, so a
    /// value `*`, matched as `/*`, still ranks as one character.
    rank: usize,
}

/// The rules of the `User-agent` lines that precede them.
#[derive(Debug, Clone)]
struct Group {
    /// Lower-case product tokens, `*` for any.
    agents: Vec<String>,
    rules: Vec<Rule>,
    /// Seconds to wait between two requests (`Crawl-delay`), for the first of
    /// `agents`, in their order.
    delays: Vec<f64>,
}

/// A parsed robots.txt.
#[derive(Debug, Clone, Default)]
pub struct Robots {
    groups: Vec<Group>,
    /// `Disallow: /` for every agent (a server that could not be asked).
    blocked: bool,
}

impl Rule {
    /// The rule a value makes, read as Google's parser reads it (the de facto
    /// standard): a value starting with `/` as written, one starting with `*`
    /// as `/` + value but ranked by its own length, any other value (and an
    /// empty one) says nothing.
    fn from_value(allow: bool, value: &str) -> Option<Self> {
        let written = normalise_path(value);
        // Only a trailing `$` anchors; one inside the value is the character.
        let written = match written.strip_suffix('$') {
            Some(body) => format!("{}$", body.replace('$', "%24")),
            None => written.replace('$', "%24"),
        };
        // Rules rank by their length as written, after the escaping and
        // before a synthetic leading slash is added.
        let rank = written.len();
        let pattern = match value.chars().next()? {
            '/' => written,
            '*' => format!("/{written}"),
            _ => return None,
        };
        Some(Self {
            allow,
            pattern,
            rank,
        })
    }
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
        // A lone CR ends a line too (old Mac files).
        for line in text.split(['\n', '\r']) {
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
                            delays: Vec::new(),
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
                        if let Some(rule) = Rule::from_value(allow, value) {
                            group.rules.push(rule);
                        }
                    }
                }
                "crawl-delay" => {
                    // No rule: it does not end the `User-agent` list. It is
                    // for the agents named since the last one, so that `*`
                    // and an agent after it can each have their own.
                    let seconds = value.parse().ok();
                    let seconds = seconds.filter(|s: &f64| s.is_finite() && *s >= 0.0);
                    if let (Some(group), Some(seconds)) = (groups.last_mut(), seconds) {
                        group.delays.resize(group.agents.len(), seconds);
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

    /// How long `agent` is asked to wait between two requests, if at all. A
    /// value past an hour counts as an hour.
    #[must_use]
    pub fn crawl_delay(&self, agent: &str) -> Option<Duration> {
        let agent = agent.to_ascii_lowercase();
        let own_group = self
            .groups
            .iter()
            .any(|group| group.agents.contains(&agent));
        let token = if own_group { &agent } else { "*" };
        let groups = self.groups.iter();
        let seconds = groups
            .flat_map(|group| group.agents.iter().zip(&group.delays))
            .filter(|(named, _)| *named == token)
            .map(|(_, seconds)| *seconds)
            .reduce(f64::max)?;
        Some(Duration::from_secs_f64(seconds.min(3600.0)))
    }

    /// Whether `agent` (a product token such as `nab`) may fetch
    /// `path_and_query`.
    #[must_use]
    pub fn allows(&self, agent: &str, path_and_query: &str) -> bool {
        // robots.txt itself is always fetchable.
        if is_robots_txt(path_and_query) {
            return true;
        }
        let path = normalise_url_path(path_and_query);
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
            .max_by_key(|rule| (rule.rank, rule.allow));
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
                .filter(|hex| hex.iter().all(u8::is_ascii_hexdigit))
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

/// A URL's path and query in the form the rules are compared in: as
/// [`normalise_path`], and a literal `*` or `$` of the URL escaped, so that
/// only a rule's own `*` and trailing `$` act as syntax and a rule's `%2A` or
/// `%24` match the character itself.
#[must_use]
pub fn normalise_url_path(path: &str) -> String {
    normalise_path(path).replace('*', "%2A").replace('$', "%24")
}

/// The text of a robots.txt body (at most [`MAX_ROBOTS_BYTES`], as the caller
/// capped it): when the cap cut it (`truncated`), a partial final line is
/// dropped.
#[must_use]
pub fn robots_text(body: &[u8], truncated: bool) -> String {
    let line_end = |b: &u8| matches!(b, b'\n' | b'\r');
    let kept = if truncated && !body.last().is_some_and(line_end) {
        body.iter()
            .rposition(line_end)
            .map_or(&body[..0], |end| &body[..=end])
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
pub const MAX_ROBOTS_REDIRECTS: u32 = 5;

/// Classify a robots.txt response status.
#[must_use]
pub fn classify_status(status: u16) -> StatusClass {
    match status {
        // A partial answer is not the whole policy: parsing it could allow
        // what the rest of the file forbids.
        206 => StatusClass::Unreachable,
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
    /// The value of a skipped entry's `skipped` field in a report.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Disallowed => "robots.txt",
            Self::Unreachable => "robots.txt unreachable",
        }
    }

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
    let origin = crate::http_client::origin_label(&url);
    let path = match url.query() {
        Some(query) => format!("{}?{query}", url.path()),
        None => url.path().to_string(),
    };
    Some((origin, path))
}

/// One load of an origin's robots.txt, shared by the task doing it and every
/// task waiting for it. The answer is delivered through the cell, not through
/// the map, so it reaches the waiters whatever the TTL says.
struct LoadCell {
    done: Arc<Notify>,
    result: Mutex<LoadState>,
}

/// How far a load has come.
#[derive(Clone)]
enum LoadState {
    /// Running, or cancelled before it stored an answer.
    Open,
    /// Finished: the policy, or `None` when the robots.txt could not be
    /// fetched.
    Done(Option<Arc<Robots>>),
}

/// One origin's entry.
enum Slot {
    /// Someone is fetching it.
    Loading(Arc<LoadCell>),
    /// `None`: the robots.txt could not be fetched.
    Ready {
        robots: Option<Arc<Robots>>,
        expires: Instant,
        /// The length of the fetched text this answer was parsed from.
        bytes: usize,
        /// When it was stored: the oldest goes first when the byte budget is
        /// passed.
        stored: Instant,
    },
}

/// robots.txt policies by origin, one fetch per origin.
pub struct RobotsCache {
    /// The most bytes of fetched policy text the cache keeps.
    byte_budget: usize,
    ttl: Duration,
    unreachable_ttl: Duration,
    capacity: usize,
    slots: Mutex<HashMap<String, Slot>>,
    /// Woken when an entry becomes evictable or goes away, for a new origin
    /// that found every slot loading.
    freed: Arc<Notify>,
}

impl std::fmt::Debug for RobotsCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RobotsCache").finish_non_exhaustive()
    }
}

/// The task that loads an origin. It stores the answer with [`Self::finish`];
/// dropped without that (cancelled), it clears its own slot and wakes the
/// waiters, one of whom loads instead.
struct LoadGuard<'a> {
    cache: &'a RobotsCache,
    origin: String,
    cell: Arc<LoadCell>,
    finished: bool,
}

impl LoadGuard<'_> {
    /// Hand the answer to the waiters and keep it for `ttl`. `bytes` is the
    /// length of the text it came from, counted against the cache's budget.
    fn finish(mut self, robots: Option<Arc<Robots>>, ttl: Duration, bytes: usize) {
        self.finished = true;
        *self
            .cell
            .result
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = LoadState::Done(robots.clone());
        let mut slots = self.cache.lock();
        if self.owns(slots.get(&self.origin)) {
            slots.insert(
                self.origin.clone(),
                Slot::Ready {
                    robots,
                    expires: expiry(ttl),
                    bytes,
                    stored: Instant::now(),
                },
            );
            drop_oldest_over(&mut slots, self.cache.byte_budget);
        }
        drop(slots);
        self.cell.done.notify_waiters();
        self.cache.freed.notify_waiters();
    }

    /// Whether `slot` is this guard's own load, not a newer one.
    fn owns(&self, slot: Option<&Slot>) -> bool {
        matches!(slot, Some(Slot::Loading(cell)) if Arc::ptr_eq(cell, &self.cell))
    }
}

impl Drop for LoadGuard<'_> {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        let mut slots = self.cache.lock();
        if self.owns(slots.get(&self.origin)) {
            slots.remove(&self.origin);
        }
        drop(slots);
        self.cell.done.notify_waiters();
        self.cache.freed.notify_waiters();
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
    #[must_use]
    pub(crate) fn with_capacity(ttl: Duration, unreachable_ttl: Duration, capacity: usize) -> Self {
        Self::with_limits(ttl, unreachable_ttl, capacity, MAX_CACHE_BYTES)
    }

    /// [`Self::with_capacity`] also holding at most `byte_budget` bytes of
    /// fetched policy text.
    #[must_use]
    pub(crate) fn with_limits(
        ttl: Duration,
        unreachable_ttl: Duration,
        capacity: usize,
        byte_budget: usize,
    ) -> Self {
        Self {
            byte_budget,
            ttl,
            unreachable_ttl,
            capacity: capacity.max(1),
            slots: Mutex::new(HashMap::new()),
            freed: Arc::new(Notify::new()),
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

    /// The `Crawl-delay` of a policy this cache holds, for `agent` at `url`.
    #[must_use]
    pub fn crawl_delay(&self, url: &str, agent: &str) -> Option<Duration> {
        let (origin, _) = origin_and_path(url)?;
        match self.lock().get(&origin) {
            Some(Slot::Ready {
                robots: Some(robots),
                ..
            }) => robots.crawl_delay(agent),
            _ => None,
        }
    }

    /// Whether `agent` may fetch `url`. `fetch` gets the robots.txt URL and
    /// runs at most once per origin while the answer is cached, through
    /// whatever client the caller fetches pages with.
    pub async fn check<F, Fut>(&self, url: &str, agent: &str, fetch: F) -> Verdict
    where
        F: FnOnce(String) -> Fut,
        Fut: Future<Output = Fetched>,
    {
        enum Step {
            /// Someone else loads it: wait for their answer.
            Wait(Arc<LoadCell>, OwnedNotified),
            /// Every slot is loading: wait for one to free up.
            Full(OwnedNotified),
            /// This task loads it.
            Load(Arc<LoadCell>),
        }
        let Some((origin, path)) = origin_and_path(url) else {
            return Verdict::Allowed;
        };
        // The robots.txt itself needs no policy, so none is asked for.
        if is_robots_txt(&path) {
            return Verdict::Allowed;
        }
        let guard = loop {
            let step = {
                let mut slots = self.lock();
                match slots.get(&origin) {
                    Some(Slot::Ready {
                        robots, expires, ..
                    }) if Instant::now() < *expires => {
                        return verdict(robots.as_deref(), agent, &path);
                    }
                    Some(Slot::Loading(cell)) => {
                        // Created under the lock, so the wake-up cannot be missed.
                        Step::Wait(Arc::clone(cell), Arc::clone(&cell.done).notified_owned())
                    }
                    _ => {
                        if !slots.contains_key(&origin) && !make_room(&mut slots, self.capacity) {
                            Step::Full(Arc::clone(&self.freed).notified_owned())
                        } else {
                            let cell = Arc::new(LoadCell {
                                done: Arc::new(Notify::new()),
                                result: Mutex::new(LoadState::Open),
                            });
                            slots.insert(origin.clone(), Slot::Loading(Arc::clone(&cell)));
                            Step::Load(cell)
                        }
                    }
                }
            };
            match step {
                Step::Wait(cell, woken) => {
                    woken.await;
                    let state = cell
                        .result
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone();
                    if let LoadState::Done(robots) = state {
                        return verdict(robots.as_deref(), agent, &path);
                    }
                    // The load was cancelled: look again, and load it.
                }
                Step::Full(woken) => woken.await,
                Step::Load(cell) => {
                    break LoadGuard {
                        cache: self,
                        origin: origin.clone(),
                        cell,
                        finished: false,
                    };
                }
            }
        };
        let mut bytes = 0;
        let robots = match fetch(format!("{origin}/robots.txt")).await {
            Fetched::Body(text) => {
                bytes = text.len();
                Some(Arc::new(Robots::parse(&text)))
            }
            Fetched::Unavailable => Some(Arc::new(Robots::allow_all())),
            Fetched::Unreachable => None,
        };
        let ttl = if robots.is_some() {
            self.ttl
        } else {
            self.unreachable_ttl
        };
        let answer = verdict(robots.as_deref(), agent, &path);
        guard.finish(robots, ttl, bytes);
        answer
    }
}

/// Drop stored answers, oldest first, until the text they were parsed from
/// fits `budget` bytes. Loading entries hold no text and stay. The total is
/// summed over at most `MAX_ORIGINS` entries, once per finished load.
fn drop_oldest_over(slots: &mut HashMap<String, Slot>, budget: usize) {
    let held = |slots: &HashMap<String, Slot>| -> usize {
        slots
            .values()
            .map(|slot| match slot {
                Slot::Ready { bytes, .. } => *bytes,
                Slot::Loading(_) => 0,
            })
            .sum()
    };
    while held(slots) > budget {
        let oldest = slots
            .iter()
            .filter_map(|(origin, slot)| match slot {
                Slot::Ready { stored, bytes, .. } if *bytes > 0 => Some((*stored, origin.clone())),
                _ => None,
            })
            .min();
        let Some((_, origin)) = oldest else { break };
        slots.remove(&origin);
    }
}

/// When an answer kept for `ttl` expires. A TTL too long for the clock
/// saturates at a hundred years instead of overflowing.
fn expiry(ttl: Duration) -> Instant {
    let now = Instant::now();
    now.checked_add(ttl)
        .unwrap_or_else(|| now + Duration::from_hours(100 * 365 * 24))
}

/// Make room for one more origin: drop the expired ones, then the one that
/// expires first. Never a loading one. `false` when every slot is loading.
fn make_room(slots: &mut HashMap<String, Slot>, capacity: usize) -> bool {
    if slots.len() < capacity {
        return true;
    }
    let now = Instant::now();
    slots.retain(|_, slot| match slot {
        Slot::Ready { expires, .. } => *expires > now,
        Slot::Loading(_) => true,
    });
    if slots.len() < capacity {
        return true;
    }
    let first_to_expire = slots
        .iter()
        .filter_map(|(origin, slot)| match slot {
            Slot::Ready { expires, .. } => Some((*expires, origin.clone())),
            Slot::Loading(_) => None,
        })
        .min();
    match first_to_expire {
        Some((_, origin)) => slots.remove(&origin).is_some(),
        None => false,
    }
}

/// Whether `path_and_query` is exactly the robots.txt path, with no query,
/// which is always fetchable whatever the policy (compared in the normalised
/// form). A query makes it an ordinary URL.
fn is_robots_txt(path_and_query: &str) -> bool {
    normalise_url_path(path_and_query) == "/robots.txt"
}

fn verdict(robots: Option<&Robots>, agent: &str, path: &str) -> Verdict {
    match robots {
        None => Verdict::Skipped(Reason::Unreachable),
        Some(robots) if robots.allows(agent, path) => Verdict::Allowed,
        Some(_) => Verdict::Skipped(Reason::Disallowed),
    }
}

/// Whether the status of a robots.txt response alone decides its answer, so
/// its body is not read: every status but a 2xx (a 4xx has no file, a 3xx
/// that ended the redirect chain has no usable `Location`, a 5xx is
/// unreachable whatever it says).
fn status_decides(status: reqwest::StatusCode) -> bool {
    !matches!(classify_status(status.as_u16()), StatusClass::Body)
}

/// The most time one robots.txt lookup takes, redirects included. Shorter
/// than a watch's whole-request deadline, so a stalled server is an
/// unreachable policy (a skip) and never a failed poll.
const ROBOTS_TIMEOUT: Duration = Duration::from_secs(10);

/// What a caller does before each request it sends (the per-domain rate
/// limit): `fn(&Url) -> BoxFuture<'static, ()>`. The future owns what it
/// needs (clone an `Arc`); [`no_pace`] does nothing.
pub type Pace<'a> = &'a (dyn Fn(&Url) -> BoxFuture<'static, ()> + Send + Sync);

/// A [`Pace`] that does not wait.
pub fn no_pace(_url: &Url) -> BoxFuture<'static, ()> {
    Box::pin(std::future::ready(()))
}

/// What [`fetch_checked`] came to.
pub enum Checked {
    /// The response of the last hop.
    Fetched(SafeFetchResponse),
    /// robots.txt kept `url` (the first URL or a redirect target) from being
    /// requested.
    Skipped { url: String, reason: Reason },
}

/// The gate's refusal, carried as the error of the request it ended.
#[derive(Debug, thiserror::Error)]
#[error("{url}: {}", .reason.describe())]
struct RobotsSkip {
    url: String,
    reason: Reason,
}

/// Paces every hop and admits it: the gate of a robots.txt request.
struct PaceGate<'a>(Pace<'a>);

impl HopGate for PaceGate<'_> {
    fn admit<'a>(&'a self, url: &'a Url) -> BoxFuture<'a, anyhow::Result<()>> {
        Box::pin(async move {
            (self.0)(url).await;
            Ok(())
        })
    }
}

/// The gate of a page request: each hop's robots.txt is checked first (on
/// the hop's own origin), then the admitted hop is paced.
struct RobotsGate<'a> {
    cache: &'a RobotsCache,
    agent: &'a str,
    client: &'a AcceleratedClient,
    pace: Pace<'a>,
    /// The page request's User-Agent, which the robots.txt request carries
    /// too; nothing else of the page request does.
    user_agent: Option<HeaderValue>,
    policy: SsrfPolicy,
}

impl RobotsGate<'_> {
    /// Fetch one origin's robots.txt: through the same safe redirect loop as
    /// a page, paced on its own, with fresh options.
    async fn fetch_policy(&self, robots_url: String) -> Fetched {
        let mut headers = HeaderMap::new();
        if let Some(user_agent) = &self.user_agent {
            headers.insert(USER_AGENT, user_agent.clone());
        }
        let options = SafeRequestOptions {
            headers,
            config: SafeFetchConfig {
                max_redirects: MAX_ROBOTS_REDIRECTS,
                max_body_size: MAX_ROBOTS_BYTES,
                prefer_markdown: false,
            },
            ssrf_policy: self.policy.clone(),
            ..SafeRequestOptions::default()
        };
        let sent = tokio::time::timeout(
            ROBOTS_TIMEOUT,
            self.client.request_safe_with_gate(
                &robots_url,
                options,
                &PaceGate(self.pace),
                // A 4xx decides the answer; a stalled error body must not.
                ReadBody::UnlessStatus(status_decides),
            ),
        )
        .await;
        // A server that never answers is an unreachable policy, decided here
        // and not by a caller's deadline that would call it an error.
        let Ok(sent) = sent else {
            return Fetched::Unreachable;
        };
        match sent {
            Ok(response) => match classify_status(response.status.as_u16()) {
                StatusClass::Body => Fetched::Body(robots_text(&response.body, response.truncated)),
                // A terminal 3xx (304, no Location) is no file either.
                StatusClass::Redirect | StatusClass::Unavailable => Fetched::Unavailable,
                StatusClass::Unreachable => Fetched::Unreachable,
            },
            Err(error)
                if error.downcast_ref::<TooManyRedirects>().is_some()
                    || error.downcast_ref::<BadLocation>().is_some() =>
            {
                Fetched::Unavailable
            }
            Err(_) => Fetched::Unreachable,
        }
    }
}

impl HopGate for RobotsGate<'_> {
    fn admit<'a>(&'a self, url: &'a Url) -> BoxFuture<'a, anyhow::Result<()>> {
        Box::pin(async move {
            let verdict = self
                .cache
                .check(url.as_str(), self.agent, |robots_url| {
                    self.fetch_policy(robots_url)
                })
                .await;
            if let Verdict::Skipped(reason) = verdict {
                return Err(anyhow::Error::new(RobotsSkip {
                    url: url.to_string(),
                    reason,
                }));
            }
            (self.pace)(url).await;
            Ok(())
        })
    }
}

/// Whether robots.txt lets `url` be requested with `options`, for an answer
/// that is already at hand: only robots.txt itself is requested.
pub async fn permitted(
    client: &AcceleratedClient,
    cache: &RobotsCache,
    agent: &str,
    url: &str,
    options: &SafeRequestOptions,
) -> Verdict {
    let gate = RobotsGate {
        cache,
        agent,
        client,
        pace: &no_pace,
        user_agent: options.headers.get(USER_AGENT).cloned(),
        policy: options.ssrf_policy.clone(),
    };
    let fetch = |robots_url| gate.fetch_policy(robots_url);
    cache.check(url, agent, fetch).await
}

/// Send a request on an automated path through `request_safe`'s redirect
/// loop, with robots.txt checked for the first URL and for every redirect
/// target on its own origin: a disallowed or unreachable one is not requested
/// and comes back as [`Checked::Skipped`]. `options` carries everything else
/// (method, body, headers, hop limit, SSRF policy); `pace` runs before each
/// page hop. `skip_body_for` names the statuses whose answer needs no body
/// (a watch's 304, 429 and 503): their body is not read, so a stalled one
/// cannot change the result. `None` reads every body.
///
/// # Errors
///
/// The request's own errors: an SSRF refusal, a transport failure, too many
/// redirects.
pub async fn fetch_checked(
    client: &AcceleratedClient,
    cache: &RobotsCache,
    agent: &str,
    url: &str,
    options: SafeRequestOptions,
    pace: Pace<'_>,
    skip_body_for: Option<fn(reqwest::StatusCode) -> bool>,
) -> anyhow::Result<Checked> {
    let gate = RobotsGate {
        cache,
        agent,
        client,
        pace,
        user_agent: options.headers.get(USER_AGENT).cloned(),
        policy: options.ssrf_policy.clone(),
    };
    let read_body = skip_body_for.map_or(ReadBody::Always, ReadBody::UnlessStatus);
    match client
        .request_safe_with_gate(url, options, &gate, read_body)
        .await
    {
        Ok(response) => Ok(Checked::Fetched(response)),
        Err(error) => match error.downcast::<RobotsSkip>() {
            Ok(skip) => Ok(Checked::Skipped {
                url: skip.url,
                reason: skip.reason,
            }),
            Err(error) => Err(error),
        },
    }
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
    fn the_wait_a_policy_asks_for_is_read_for_the_agent_it_names() {
        let text = "User-agent: *\nCrawl-delay: 10\n\nUser-agent: nab\nCrawl-delay: 2.5\nDisallow: /x\n\nUser-agent: other\nDisallow: /\n";
        let robots = Robots::parse(text);
        let wait = |agent| robots.crawl_delay(agent).map(|wait| wait.as_secs_f64());
        assert_eq!(wait("nab"), Some(2.5));
        assert_eq!(wait("someone"), Some(10.0));
        assert_eq!(wait("other"), None);
        let both =
            Robots::parse("User-agent: a\nUser-agent: nab\nCrawl-delay: 3\nCrawl-delay: 9\n");
        assert_eq!(both.crawl_delay("nab"), Some(Duration::from_secs(3)));
        assert_eq!(both.crawl_delay("a"), Some(Duration::from_secs(3)));
        let odd = |value: &str| {
            Robots::parse(&format!("User-agent: *\nCrawl-delay: {value}\n")).crawl_delay("nab")
        };
        assert_eq!(odd("soon"), None);
        assert_eq!(odd("-1"), None);
        assert_eq!(odd("inf"), None);
        assert_eq!(odd("1e300"), Some(Duration::from_secs(3600)));
        let twice = "User-agent: *\nDisallow: /x\n\nUser-agent: *\nCrawl-delay: 7\n";
        let wait = Robots::parse(twice).crawl_delay("nab");
        assert_eq!(wait, Some(Duration::from_secs(7)));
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
    fn only_a_trailing_dollar_is_an_anchor() {
        let text = "User-agent: nab\nDisallow: /a$b\nDisallow: /p$\n";
        assert!(
            !allowed(text, "nab", "/a$b"),
            "an interior $ is the character"
        );
        assert!(allowed(text, "nab", "/ab"));
        assert!(!allowed(text, "nab", "/p"), "a trailing $ anchors");
        assert!(allowed(text, "nab", "/p/more"));
    }

    #[test]
    fn a_status_that_alone_decides_a_robots_txt_skips_its_body() {
        use reqwest::StatusCode;
        for code in [301, 302, 304, 307, 400, 403, 404, 410, 429, 500, 503, 206] {
            assert!(
                status_decides(StatusCode::from_u16(code).unwrap()),
                "{code}"
            );
        }
        for code in [200, 204] {
            assert!(
                !status_decides(StatusCode::from_u16(code).unwrap()),
                "{code}"
            );
        }
    }

    #[tokio::test]
    async fn the_robots_txt_url_itself_is_fetchable_even_when_the_policy_is_unreachable() {
        let cache = RobotsCache::new(DAY, DAY);
        let (calls, seen) = probe();
        let verdict = cache
            .check(
                "https://h.test/robots.txt",
                "nab",
                counting(Fetched::Unreachable, &calls, &seen),
            )
            .await;
        assert_eq!(verdict, Verdict::Allowed);
    }

    #[tokio::test]
    async fn the_robots_txt_url_needs_no_policy_in_any_spelling() {
        let cache = RobotsCache::new(DAY, DAY);
        let (calls, seen) = probe();
        for url in ["https://h.test/robots.txt", "https://h.test/%72obots.txt"] {
            let verdict = cache
                .check(url, "nab", counting(Fetched::Unreachable, &calls, &seen))
                .await;
            assert_eq!(verdict, Verdict::Allowed, "{url}");
        }
        assert_eq!(calls.load(Ordering::SeqCst), 0, "a policy was asked for");
    }

    #[tokio::test]
    async fn the_robots_txt_with_a_query_is_an_ordinary_url() {
        let cache = RobotsCache::new(DAY, DAY);
        let (calls, seen) = probe();
        let verdict = cache
            .check(
                "https://h.test/robots.txt?x=1",
                "nab",
                counting(Fetched::Unreachable, &calls, &seen),
            )
            .await;
        assert_eq!(verdict, Verdict::Skipped(Reason::Unreachable));
    }

    #[tokio::test]
    async fn policies_past_the_byte_budget_are_dropped_oldest_first() {
        // Each policy is 71 bytes; the budget holds one of them.
        let cache = RobotsCache::with_limits(DAY, DAY, 100, 100);
        let (calls, seen) = probe();
        let body = Fetched::Body(format!("User-agent: *\nDisallow: /{}\n", "a".repeat(45)));
        for origin in [
            "https://one.test/",
            "https://two.test/",
            "https://three.test/",
        ] {
            cache
                .check(origin, "nab", counting(body.clone(), &calls, &seen))
                .await;
        }
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        // The newest stays: asking again costs nothing. The oldest went.
        cache
            .check(
                "https://three.test/",
                "nab",
                counting(body.clone(), &calls, &seen),
            )
            .await;
        assert_eq!(calls.load(Ordering::SeqCst), 3, "the newest was dropped");
        cache
            .check("https://one.test/", "nab", counting(body, &calls, &seen))
            .await;
        assert_eq!(calls.load(Ordering::SeqCst), 4, "the oldest was kept");
    }

    #[test]
    fn the_two_reasons_have_their_report_labels() {
        assert_eq!(Reason::Disallowed.label(), "robots.txt");
        assert_eq!(Reason::Unreachable.label(), "robots.txt unreachable");
    }

    #[test]
    fn a_truncated_cr_only_file_keeps_its_complete_rules() {
        // Cut in the middle of the third line; the first two are whole.
        let body = "User-agent: nab\rDisallow: /secret\rDisallow: /par";
        let text = robots_text(body.as_bytes(), true);
        assert!(!allowed(&text, "nab", "/secret"), "{text:?}");
        assert!(
            allowed(&text, "nab", "/partial"),
            "the cut line was kept: {text:?}"
        );
    }

    #[tokio::test]
    async fn a_huge_ttl_does_not_panic_and_still_answers() {
        let cache = RobotsCache::new(Duration::MAX, Duration::MAX);
        let (calls, seen) = probe();
        let verdict = cache
            .check(
                "https://h.test/x",
                "nab",
                counting(Fetched::Unreachable, &calls, &seen),
            )
            .await;
        assert_eq!(verdict, Verdict::Skipped(Reason::Unreachable));
        // And it is remembered: the second check does not ask again.
        let _ = cache
            .check(
                "https://h.test/x",
                "nab",
                counting(Fetched::Unreachable, &calls, &seen),
            )
            .await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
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
        for status in [200, 204] {
            assert_eq!(classify_status(status), StatusClass::Body, "{status}");
        }
        // A partial answer is not the whole policy: parsing it could allow
        // what the rest of the file forbids.
        assert_eq!(classify_status(206), StatusClass::Unreachable, "206");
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

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn many_same_origin_waiters_and_a_loader_that_finishes_at_once_never_hang() {
        for round in 0..50 {
            let cache = Arc::new(RobotsCache::new(DAY, DAY));
            let tasks: Vec<_> = (0..16)
                .map(|_| {
                    let cache = Arc::clone(&cache);
                    tokio::spawn(async move {
                        cache
                            .check("https://h.test/p", "nab", |_| async {
                                tokio::task::yield_now().await;
                                Fetched::Unavailable
                            })
                            .await
                    })
                })
                .collect();
            for task in tasks {
                let verdict = tokio::time::timeout(Duration::from_secs(5), task)
                    .await
                    .unwrap_or_else(|_| panic!("a waiter hung in round {round}"))
                    .unwrap();
                assert_eq!(verdict, Verdict::Allowed);
            }
        }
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
