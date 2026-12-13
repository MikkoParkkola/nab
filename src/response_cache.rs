//! Opt-in response cache (MIK-9960): rules and storage, crate-private.
//!
//! Nothing here is wired to a flag, an MCP parameter or a public function yet;
//! that waits for the operator's answer on the public surface. The cache is
//! only ever consulted when a caller passes a maximum age, and only an
//! anonymous GET may be read from or written to it.

use std::path::PathBuf;

/// Largest page body kept in one entry (bytes of markdown).
pub(crate) const MAX_ENTRY_BYTES: usize = 2 * 1024 * 1024;
/// Total bytes the cache directory may hold before the oldest entries go.
pub(crate) const TOTAL_BUDGET_BYTES: u64 = 64 * 1024 * 1024;
/// No entry is served older than this, whatever the caller's maximum age.
pub(crate) const RETENTION_CEILING_SECS: u64 = 7 * 24 * 60 * 60;

/// What a request carries that makes a stored page unsafe to share.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct RequestContext<'a> {
    /// The cookie header the request would send (empty when none).
    pub cookie_header: &'a str,
    /// A named session, when the caller uses one.
    pub session: Option<&'a str>,
    /// Anything else that makes the request more than a plain GET.
    pub extra: Extra,
}

/// Extra reasons a request is not a plain GET. One is enough to rule out the
/// cache; a request with several names any of them.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Extra {
    #[default]
    Nothing,
    /// Userinfo in the URL, or an Authorization header.
    Credentials,
    /// A header the caller added.
    CustomHeaders,
    /// A request body.
    Body,
    /// A proxy or Tor.
    Proxied,
}

/// Whether the request is an anonymous plain GET, the only kind the cache may
/// serve or store.
pub(crate) fn is_anonymous_get(ctx: &RequestContext<'_>) -> bool {
    ctx.cookie_header.is_empty() && ctx.session.is_none() && ctx.extra == Extra::Nothing
}

/// The response facts the cache decides on.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ResponseFacts<'a> {
    pub status: u16,
    /// Response headers as (name, value).
    pub headers: &'a [(String, String)],
    /// The URL after redirects.
    pub final_url: &'a str,
}

/// The file-name-safe key of a request: a hash, never the URL itself. The
/// fragment is dropped (it never reaches the server); the readability flag is
/// part of the key because it changes the extraction.
pub(crate) fn cache_key(url: &str, force_readability: bool) -> String {
    use sha2::{Digest as _, Sha256};
    let url = url.split_once('#').map_or(url, |(before, _)| before);
    let mut hasher = Sha256::new();
    hasher.update(b"nab-response-cache-v1\0");
    hasher.update([u8::from(force_readability)]);
    hasher.update(b"\0");
    hasher.update(url.as_bytes());
    hex::encode(hasher.finalize())
}

/// The `Cache-Control` directives of a response, lower-cased and trimmed.
fn cache_control_directives(headers: &[(String, String)]) -> Vec<String> {
    headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("cache-control"))
        .flat_map(|(_, value)| value.split(','))
        .map(|directive| directive.trim().to_ascii_lowercase())
        .filter(|directive| !directive.is_empty())
        .collect()
}

/// Whether a fetched page may be stored: a final 2xx, non-blank, bounded page
/// the origin did not forbid keeping (no `no-store`, `private` or `no-cache`,
/// no `Set-Cookie`) and whose URL carries no credentials.
pub(crate) fn storable(response: &ResponseFacts<'_>, markdown: &str) -> bool {
    if !(200..300).contains(&response.status)
        || markdown.trim().is_empty()
        || markdown.len() > MAX_ENTRY_BYTES
    {
        return false;
    }
    let credentialed = url::Url::parse(response.final_url).map_or(true, |url| {
        !url.username().is_empty() || url.password().is_some()
    });
    if credentialed {
        return false;
    }
    if response
        .headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("set-cookie"))
    {
        return false;
    }
    !cache_control_directives(response.headers)
        .iter()
        .any(|d| matches!(d.as_str(), "no-store" | "private" | "no-cache"))
}

/// The `max-age` the origin sent in `Cache-Control`, if any.
pub(crate) fn origin_max_age(headers: &[(String, String)]) -> Option<u64> {
    cache_control_directives(headers)
        .iter()
        .find_map(|d| d.strip_prefix("max-age=")?.trim().parse().ok())
}

/// The age limit that applies: the caller's, capped by the origin's and by the
/// retention ceiling.
pub(crate) fn effective_limit(max_age: u64, origin_max_age: Option<u64>) -> u64 {
    max_age
        .min(origin_max_age.unwrap_or(u64::MAX))
        .min(RETENTION_CEILING_SECS)
}

/// A cache key is the 64-hex-digit hash [`cache_key`] makes; anything else could
/// name a path outside the cache directory.
fn is_valid_key(key: &str) -> bool {
    key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit())
}

/// A page as kept on disk.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct StoredPage {
    /// The URL after redirects.
    pub final_url: String,
    /// The extracted markdown, before any focus or budget is applied.
    pub markdown: String,
    /// Wall-clock seconds since the epoch when the page was stored.
    pub stored_at: u64,
    /// The `max-age` the origin sent, when it sent one.
    pub origin_max_age: Option<u64>,
}

/// A directory of stored pages, one file per key.
#[derive(Debug)]
pub(crate) struct DiskCache {
    dir: PathBuf,
    budget_bytes: u64,
}

impl DiskCache {
    pub(crate) fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            budget_bytes: TOTAL_BUDGET_BYTES,
        }
    }

    /// Override the byte budget (tests, and later a config knob if one is approved).
    #[must_use]
    pub(crate) fn with_budget(mut self, bytes: u64) -> Self {
        self.budget_bytes = bytes;
        self
    }

    /// The stored page for `key` when it is at most `max_age_secs` old at `now`.
    ///
    /// Any trouble with the entry (missing, corrupt, truncated, future-dated)
    /// is a miss. A `max_age_secs` of 0 never hits.
    pub(crate) fn lookup(&self, key: &str, max_age_secs: u64, now: u64) -> Option<StoredPage> {
        if !is_valid_key(key) {
            return None;
        }
        let bytes = std::fs::read(self.entry_path(key)).ok()?;
        let page: StoredPage = serde_json::from_slice(&bytes).ok()?;
        // A future-dated entry has no meaningful age: refetch.
        let age = now.checked_sub(page.stored_at)?;
        let limit = effective_limit(max_age_secs, page.origin_max_age);
        (limit > 0 && age <= limit).then_some(page)
    }

    fn entry_path(&self, key: &str) -> PathBuf {
        self.dir.join(format!("{key}.json"))
    }

    /// Store `page` under `key`, then trim the directory to its byte budget.
    ///
    /// The write is atomic (temp file, then rename), and the directory and the
    /// file are owner-only. An `Err` is for the caller to ignore: a cache that
    /// cannot write must never fail the fetch.
    pub(crate) fn store(&self, key: &str, page: &StoredPage) -> std::io::Result<()> {
        use std::io::{Error, ErrorKind, Write as _};
        if !is_valid_key(key) {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "cache key is not a hash",
            ));
        }
        if page.markdown.len() > MAX_ENTRY_BYTES {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "page too large to cache",
            ));
        }
        let bytes = serde_json::to_vec(page).map_err(|e| Error::new(ErrorKind::InvalidData, e))?;
        if bytes.len() as u64 > self.budget_bytes {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "page exceeds the cache budget",
            ));
        }
        std::fs::create_dir_all(&self.dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&self.dir, std::fs::Permissions::from_mode(0o700))?;
        }
        let tmp = self
            .dir
            .join(format!("{key}.json.tmp{}", std::process::id()));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let written = options.open(&tmp).and_then(|mut file| {
            file.write_all(&bytes)?;
            file.sync_all()
        });
        if let Err(e) = written.and_then(|()| std::fs::rename(&tmp, self.entry_path(key))) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        self.trim_to_budget();
        Ok(())
    }

    /// Delete the oldest entries until the directory fits the byte budget.
    // ponytail: a stale `.tmp<pid>` from a crashed process is not swept; they
    // are one entry each, so a sweep can wait until one is ever seen.
    fn trim_to_budget(&self) {
        let Ok(read) = std::fs::read_dir(&self.dir) else {
            return;
        };
        let mut entries: Vec<(std::time::SystemTime, u64, PathBuf)> = read
            .filter_map(Result::ok)
            .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
            .filter_map(|e| {
                let meta = e.metadata().ok()?;
                Some((meta.modified().ok()?, meta.len(), e.path()))
            })
            .collect();
        let mut total: u64 = entries.iter().map(|(_, len, _)| len).sum();
        entries.sort_by_key(|(modified, _, _)| *modified);
        for (_, len, path) in entries {
            if total <= self.budget_bytes {
                break;
            }
            if std::fs::remove_file(&path).is_ok() {
                total = total.saturating_sub(len);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    fn page<'a>(status: u16, h: &'a [(String, String)], url: &'a str) -> ResponseFacts<'a> {
        ResponseFacts {
            status,
            headers: h,
            final_url: url,
        }
    }

    #[test]
    fn only_an_anonymous_plain_get_is_eligible() {
        assert!(is_anonymous_get(&RequestContext::default()));
        let carrying = [
            RequestContext {
                cookie_header: "a=1",
                ..Default::default()
            },
            RequestContext {
                session: Some("work"),
                ..Default::default()
            },
            RequestContext {
                extra: Extra::Credentials,
                ..Default::default()
            },
            RequestContext {
                extra: Extra::CustomHeaders,
                ..Default::default()
            },
            RequestContext {
                extra: Extra::Body,
                ..Default::default()
            },
            RequestContext {
                extra: Extra::Proxied,
                ..Default::default()
            },
        ];
        for ctx in carrying {
            assert!(!is_anonymous_get(&ctx), "{ctx:?} must bypass the cache");
        }
    }

    #[test]
    fn the_key_is_a_hash_that_separates_url_and_readability() {
        let key = cache_key("https://x.test/p?a=1", false);
        assert_eq!(key.len(), 64, "{key}");
        assert!(key.chars().all(|c| c.is_ascii_hexdigit()), "{key}");
        assert!(!key.contains("x.test"), "no raw URL in a file name");
        assert_eq!(key, cache_key("https://x.test/p?a=1#section", false));
        assert_ne!(key, cache_key("https://x.test/p?a=1", true));
        assert_ne!(key, cache_key("https://x.test/p?a=2", false));
        assert_ne!(key, cache_key("https://y.test/p?a=1", false));
    }

    #[test]
    fn only_clean_final_2xx_pages_are_storable() {
        let none = headers(&[]);
        assert!(storable(
            &page(200, &none, "https://x.test/p"),
            "# Post\n\nBody."
        ));
        assert!(storable(&page(203, &none, "https://x.test/p"), "text"));
        for status in [100, 301, 304, 401, 403, 404, 429, 500] {
            assert!(
                !storable(&page(status, &none, "https://x.test/p"), "text"),
                "{status}"
            );
        }
        assert!(
            !storable(&page(200, &none, "https://x.test/p"), ""),
            "empty"
        );
        assert!(
            !storable(&page(200, &none, "https://x.test/p"), "  \n"),
            "blank"
        );
        let big = "x".repeat(MAX_ENTRY_BYTES + 1);
        assert!(
            !storable(&page(200, &none, "https://x.test/p"), &big),
            "too large"
        );
        assert!(
            !storable(&page(200, &none, "https://u:p@x.test/p"), "text"),
            "userinfo"
        );
    }

    #[test]
    fn origin_directives_block_storing() {
        let refusing = [
            headers(&[("Cache-Control", "no-store")]),
            headers(&[("cache-control", "public, No-Store")]),
            headers(&[("Cache-Control", "private, max-age=600")]),
            // No revalidation exists, so a response that demands it is not kept.
            headers(&[("Cache-Control", "max-age=60, no-cache")]),
            headers(&[("Set-Cookie", "sid=abc; Path=/")]),
            headers(&[("set-cookie", "a=b")]),
        ];
        for h in &refusing {
            assert!(
                !storable(&page(200, h, "https://x.test/p"), "text"),
                "{h:?}"
            );
        }
        let fine = headers(&[
            ("Cache-Control", "public, max-age=60"),
            ("Content-Type", "text/html"),
        ]);
        assert!(storable(&page(200, &fine, "https://x.test/p"), "text"));
    }

    #[test]
    fn the_origin_max_age_is_read_from_cache_control() {
        assert_eq!(
            origin_max_age(&headers(&[("Cache-Control", "max-age=120")])),
            Some(120)
        );
        assert_eq!(
            origin_max_age(&headers(&[(
                "cache-control",
                "public, MAX-AGE=30, must-revalidate"
            )])),
            Some(30)
        );
        assert_eq!(
            origin_max_age(&headers(&[("Cache-Control", "public")])),
            None
        );
        assert_eq!(
            origin_max_age(&headers(&[("Cache-Control", "max-age=soon")])),
            None
        );
        assert_eq!(origin_max_age(&headers(&[])), None);
    }

    #[test]
    fn the_effective_limit_is_capped_by_origin_and_retention() {
        assert_eq!(effective_limit(300, None), 300);
        assert_eq!(effective_limit(300, Some(60)), 60, "origin is stricter");
        assert_eq!(effective_limit(30, Some(600)), 30, "caller is stricter");
        assert_eq!(effective_limit(0, Some(600)), 0);
        let week = RETENTION_CEILING_SECS;
        assert_eq!(
            effective_limit(week * 10, None),
            week,
            "ceiling beats the caller"
        );
        assert_eq!(effective_limit(u64::MAX, Some(u64::MAX)), week);
    }

    // ── storage ───────────────────────────────────────────────────────────────

    const NOW: u64 = 1_800_000_000;

    fn entry(markdown: &str, stored_at: u64) -> StoredPage {
        StoredPage {
            final_url: "https://x.test/p".to_string(),
            markdown: markdown.to_string(),
            stored_at,
            origin_max_age: None,
        }
    }

    fn cache_in(dir: &tempfile::TempDir) -> DiskCache {
        DiskCache::new(dir.path().join("cache"))
    }

    #[test]
    fn a_stored_page_is_served_within_its_age_and_not_after() {
        let dir = tempfile::tempdir().unwrap();
        let cache = cache_in(&dir);
        let key = cache_key("https://x.test/p", false);
        cache
            .store(&key, &entry("# Post\n\nBody.", NOW - 100))
            .unwrap();
        let hit = cache.lookup(&key, 300, NOW).expect("100 s old, limit 300");
        assert_eq!(hit.markdown, "# Post\n\nBody.");
        assert!(
            cache.lookup(&key, 100, NOW).is_some(),
            "exactly at the limit"
        );
        assert!(cache.lookup(&key, 99, NOW).is_none(), "one second too old");
        assert!(
            cache.lookup(&key, 0, NOW).is_none(),
            "max_age 0 always refetches"
        );
    }

    #[test]
    fn the_origin_max_age_and_the_retention_ceiling_cap_a_hit() {
        let dir = tempfile::tempdir().unwrap();
        let cache = cache_in(&dir);
        let key = cache_key("https://x.test/p", false);
        let mut page = entry("text", NOW - 60);
        page.origin_max_age = Some(10);
        cache.store(&key, &page).unwrap();
        assert!(cache.lookup(&key, 300, NOW).is_none(), "origin said 10 s");
        let old = cache_key("https://x.test/old", false);
        let eight_days = 8 * 24 * 60 * 60;
        cache.store(&old, &entry("text", NOW - eight_days)).unwrap();
        assert!(
            cache.lookup(&old, u64::MAX, NOW).is_none(),
            "past the 7-day ceiling"
        );
    }

    #[test]
    fn a_future_dated_entry_is_a_miss() {
        let dir = tempfile::tempdir().unwrap();
        let cache = cache_in(&dir);
        let key = cache_key("https://x.test/p", false);
        cache.store(&key, &entry("text", NOW + 3600)).unwrap();
        assert!(cache.lookup(&key, 600, NOW).is_none());
    }

    #[test]
    fn corrupt_and_truncated_entries_are_misses_not_errors() {
        let dir = tempfile::tempdir().unwrap();
        let cache = cache_in(&dir);
        let key = cache_key("https://x.test/p", false);
        cache.store(&key, &entry("text", NOW - 5)).unwrap();
        let path = dir.path().join("cache").join(format!("{key}.json"));
        assert!(path.exists(), "the entry is stored as <key>.json");
        let whole = std::fs::read(&path).unwrap();
        std::fs::write(&path, &whole[..whole.len() / 2]).unwrap();
        assert!(cache.lookup(&key, 600, NOW).is_none(), "truncated");
        std::fs::write(&path, b"not json at all").unwrap();
        assert!(cache.lookup(&key, 600, NOW).is_none(), "garbage");
        std::fs::write(&path, b"").unwrap();
        assert!(cache.lookup(&key, 600, NOW).is_none(), "empty");
    }

    #[test]
    fn a_key_that_is_not_a_hash_never_touches_the_filesystem() {
        let dir = tempfile::tempdir().unwrap();
        let cache = cache_in(&dir);
        for bad in ["../escape", "short", "", &"g".repeat(64), "a/b"] {
            assert!(cache.store(bad, &entry("text", NOW)).is_err(), "{bad:?}");
            assert!(cache.lookup(bad, 600, NOW).is_none(), "{bad:?}");
        }
        assert!(!dir.path().join("escape.json").exists());
    }

    #[cfg(unix)]
    #[test]
    fn the_directory_is_owner_only_and_so_are_the_files() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let cache = cache_in(&dir);
        let key = cache_key("https://x.test/p", false);
        cache.store(&key, &entry("text", NOW)).unwrap();
        let root = dir.path().join("cache");
        let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&root), 0o700);
        assert_eq!(mode(&root.join(format!("{key}.json"))), 0o600);
    }

    #[test]
    fn a_store_leaves_only_the_entry_no_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let cache = cache_in(&dir);
        let key = cache_key("https://x.test/p", false);
        cache.store(&key, &entry("first", NOW)).unwrap();
        cache.store(&key, &entry("second", NOW)).unwrap();
        let names: Vec<String> = std::fs::read_dir(dir.path().join("cache"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            vec![format!("{key}.json")],
            "one file, replaced in place"
        );
        assert_eq!(cache.lookup(&key, 600, NOW).unwrap().markdown, "second");
    }

    #[test]
    fn the_oldest_entries_go_first_when_the_budget_is_exceeded() {
        let dir = tempfile::tempdir().unwrap();
        let body = "x".repeat(1000);
        let cache = cache_in(&dir).with_budget(2600);
        let keys: Vec<String> = ["a", "b", "c"]
            .iter()
            .map(|n| cache_key(&format!("https://x.test/{n}"), false))
            .collect();
        for (i, key) in keys.iter().enumerate() {
            cache.store(key, &entry(&body, NOW)).unwrap();
            // Make the order unambiguous whatever the file system's clock grain.
            let path = dir.path().join("cache").join(format!("{key}.json"));
            let when = std::time::SystemTime::UNIX_EPOCH
                + std::time::Duration::from_secs(1_700_000_000 + i as u64);
            std::fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(when)
                .unwrap();
        }
        let present = |k: &String| dir.path().join("cache").join(format!("{k}.json")).exists();
        assert!(!present(&keys[0]), "the oldest entry is evicted");
        assert!(present(&keys[1]) && present(&keys[2]), "the newer two stay");
    }

    #[test]
    fn an_oversize_page_is_not_stored_and_a_write_failure_is_an_error_not_a_panic() {
        let dir = tempfile::tempdir().unwrap();
        let cache = cache_in(&dir);
        let key = cache_key("https://x.test/big", false);
        let big = entry(&"x".repeat(MAX_ENTRY_BYTES + 1), NOW);
        assert!(cache.store(&key, &big).is_err() || cache.lookup(&key, 600, NOW).is_none());
        // The cache directory path is a file: creating it fails, and says so.
        let a_file = dir.path().join("blocked");
        std::fs::write(&a_file, b"a file").unwrap();
        let unwritable = DiskCache::new(a_file.join("cache"));
        assert!(
            unwritable
                .store(&cache_key("https://x.test/p", false), &entry("t", NOW))
                .is_err()
        );
    }
}
