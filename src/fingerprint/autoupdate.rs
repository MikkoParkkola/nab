// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0

// Browser versions nab presents in its fingerprints.
//
// The list is bundled with the binary. The `bump-fingerprint` workflow opens a
// weekly change for the Chrome and Firefox lists, which a maintainer reviews
// and merges (nothing is merged automatically); Safari is maintained by hand.
// nab never contacts a browser vendor's version service on a user's behalf
// (MIK-11367): that request would ignore --proxy and --tor and expose the
// user's address.

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct BrowserVersions {
    /// Kept for compatibility, removed in the next major release: there is no
    /// refresh any more, so this is the time the list was built into the process.
    #[serde(with = "crate::util::utc_rfc3339")]
    pub last_updated: OffsetDateTime,
    /// Kept for compatibility, removed in the next major release: see
    /// [`Self::last_updated`].
    #[serde(with = "crate::util::utc_rfc3339")]
    pub safari_last_checked: OffsetDateTime,
    pub chrome: Vec<(String, String)>,
    pub firefox: Vec<String>,
    pub safari: Vec<(String, String)>,
}

impl BrowserVersions {
    /// The bundled versions. Earlier releases read a cache file and refreshed
    /// it from the vendors' version services; neither happens any more.
    #[deprecated(note = "versions are bundled; no runtime refresh. Use BrowserVersions::default()")]
    #[must_use]
    pub fn load_or_update() -> Self {
        Self::default()
    }
}

impl Default for BrowserVersions {
    fn default() -> Self {
        let now = OffsetDateTime::now_utc();
        BrowserVersions {
            last_updated: now,
            safari_last_checked: now,
            // Bundled versions: the only source. Kept fresh automatically by
            // the `bump-fingerprint` CI workflow (see .github/workflows/) so
            // the defaults never drift far from the live stable channel
            // between releases. Last refreshed: 2026-12-09.
            chrome: vec![
                ("159".into(), "159.0.8154.58".into()),
                ("158".into(), "158.0.8127.125".into()),
                ("157".into(), "157.0.8103.80".into()),
                ("156".into(), "156.0.8078.81".into()),
                ("155".into(), "155.0.8059.88".into()),
            ],
            firefox: vec![
                "162.0".into(),
                "161.0".into(),
                "160.0".into(),
                "159.0".into(),
            ],
            safari: vec![
                ("18.5".into(), "620.1.16".into()),
                ("18.4".into(), "620.1.16".into()),
                ("18.3".into(), "619.1.26".into()),
                ("18.2".into(), "619.1.15".into()),
            ],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Floor for the bundled Chrome major version.
    ///
    /// The bundled list is the only fingerprint source, so a major that lags the
    /// real stable channel by many releases is a detection signal. This floor
    /// guards against the defaults silently rotting between bumps.
    ///
    /// Keep this in lockstep with the `bump-fingerprint` CI workflow, which
    /// refreshes the defaults and is the mechanism that keeps this test passing
    /// without hand edits.
    const MIN_BUNDLED_CHROME_MAJOR: u32 = 140;
    const MIN_BUNDLED_FIREFOX_MAJOR: u32 = 140;

    #[test]
    fn a_cache_written_by_chrono_stays_readable() {
        // The version cache as chrono's serde wrote it (RFC 3339, `Z`).
        for stamp in ["2026-11-17T11:03:18Z", "2026-11-17T11:03:18.123456789Z"] {
            let saved = format!(
                r#"{{"last_updated":"{stamp}","safari_last_checked":"{stamp}","chrome":[["140","140.0.0.0"]],"firefox":["140.0"],"safari":[]}}"#
            );
            let versions: BrowserVersions = serde_json::from_str(&saved).expect(stamp);
            let written = serde_json::to_string(&versions).unwrap();
            let reread: BrowserVersions = serde_json::from_str(&written).unwrap();
            assert_eq!(reread.last_updated, versions.last_updated, "{stamp}");
            assert_eq!(reread.safari_last_checked, versions.safari_last_checked);
            assert!(
                written.contains("\"last_updated\":\"2026-11-17T11:03:18"),
                "{written}"
            );
        }
    }

    fn highest_major<'a>(versions: impl IntoIterator<Item = &'a str>) -> u32 {
        versions
            .into_iter()
            .filter_map(|v| v.split('.').next())
            .filter_map(|m| m.parse::<u32>().ok())
            .max()
            .unwrap_or(0)
    }

    #[test]
    fn bundled_chrome_default_is_not_stale() {
        let defaults = BrowserVersions::default();
        let newest = highest_major(defaults.chrome.iter().map(|(major, _)| major.as_str()));
        assert!(
            newest >= MIN_BUNDLED_CHROME_MAJOR,
            "bundled Chrome default major {newest} is below floor {MIN_BUNDLED_CHROME_MAJOR}; \
             refresh src/fingerprint/autoupdate.rs Default impl (the bump-fingerprint workflow does this automatically)"
        );
    }

    #[test]
    fn bundled_firefox_default_is_not_stale() {
        let defaults = BrowserVersions::default();
        let newest = highest_major(defaults.firefox.iter().map(String::as_str));
        assert!(
            newest >= MIN_BUNDLED_FIREFOX_MAJOR,
            "bundled Firefox default major {newest} is below floor {MIN_BUNDLED_FIREFOX_MAJOR}; \
             refresh src/fingerprint/autoupdate.rs Default impl"
        );
    }

    #[test]
    fn bundled_defaults_are_internally_consistent() {
        let defaults = BrowserVersions::default();
        // Chrome: every full version string starts with its declared major.
        for (major, full) in &defaults.chrome {
            assert!(
                full.starts_with(major),
                "Chrome full version {full} should start with major {major}"
            );
        }
        // Chrome majors are strictly descending (newest first, no duplicates).
        let majors: Vec<u32> = defaults
            .chrome
            .iter()
            .filter_map(|(m, _)| m.parse::<u32>().ok())
            .collect();
        assert_eq!(majors.len(), defaults.chrome.len(), "all majors parse");
        assert!(
            majors.windows(2).all(|w| w[0] > w[1]),
            "Chrome majors must be strictly descending and unique: {majors:?}"
        );
    }

    /// The `bump-fingerprint` workflow rewrites the `Default` block with these
    /// three regexes (copied from the workflow). Each must match exactly once in
    /// this file, or the workflow silently stops updating that field: a blank
    /// line inside the Firefox list, for one, breaks its pattern.
    #[test]
    fn the_default_block_keeps_the_shape_the_bump_workflow_patches() {
        let source = include_str!("autoupdate.rs");
        for (name, pattern) in [
            (
                "chrome",
                r"(            chrome: vec!\[)\n(?:[ \t]+[^\n]+\n)+(            \],)",
            ),
            (
                "firefox",
                r"(            firefox: vec!\[)\n(?:[ \t]+[^\n]+\n)+(            \],)",
            ),
            ("date", r"(Last refreshed: )\d{4}-\d{2}-\d{2}"),
        ] {
            let found = regex::Regex::new(pattern)
                .expect(name)
                .find_iter(source)
                .count();
            assert_eq!(found, 1, "the workflow's {name} pattern must match once");
        }
    }
}
