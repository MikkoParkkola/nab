// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0

//! Config-driven site rule engine.
//!
//! Loads TOML rule files from two sources (in priority order):
//!
//! 1. **User overrides** from `~/.config/nab/sites/{name}.toml` (highest priority)
//! 2. **Embedded defaults** compiled into the binary via `include_str!()`
//!
//! When a user override exists for a rule name, the embedded default for that
//! same name is skipped.  This lets users customise any built-in rule without
//! recompiling.
//!
//! Rule-based providers are intended to be loaded **before** hardcoded Rust
//! providers in [`SiteRouter`] so that user overrides take full effect.
//!
//! # Example
//!
//! ```rust,no_run
//! use nab::site::rules::load_site_rules;
//!
//! let providers = load_site_rules();
//! println!("Loaded {} rule-based providers", providers.len());
//! ```
//!
//! [`SiteRouter`]: crate::site::SiteRouter

pub mod config;
mod helpers;
pub mod json_path;
pub mod provider;
pub mod template;

use std::collections::HashSet;
use std::path::PathBuf;

use provider::ApiRuleProvider;

use super::SiteProvider;
use crate::site::rules::config::{RuleEngine, SiteConfig, SiteRuleConfig};

// ─────────────────────────────────────────────────────────────────────────────
// Embedded defaults
// ─────────────────────────────────────────────────────────────────────────────

/// Returns all embedded default rule (name, `toml_content`) pairs.
pub fn embedded_rules() -> Vec<(&'static str, &'static str)> {
    vec![
        ("twitter", include_str!("defaults/twitter.toml")),
        ("youtube", include_str!("defaults/youtube.toml")),
        ("mastodon", include_str!("defaults/mastodon.toml")),
        ("reddit", include_str!("defaults/reddit.toml")),
        ("stackoverflow", include_str!("defaults/stackoverflow.toml")),
        ("instagram", include_str!("defaults/instagram.toml")),
        ("github-issues", include_str!("defaults/github-issues.toml")),
        ("hackernews-item", include_str!("defaults/hackernews.toml")),
        ("bluesky", include_str!("defaults/bluesky.toml")),
        ("bluesky-post", include_str!("defaults/bluesky-post.toml")),
    ]
}

// ─────────────────────────────────────────────────────────────────────────────
// Public API
// ─────────────────────────────────────────────────────────────────────────────

/// Load all rule-based providers, applying user overrides where present.
///
/// Processing order:
/// 1. Scan `~/.config/nab/sites/` for `*.toml` files — these become user
///    override providers.  The file stem (e.g., `twitter` for `twitter.toml`)
///    is treated as the rule name.
/// 2. Load embedded defaults for any name **not** already covered by a user
///    override.
///
/// Invalid rule files log a warning and are skipped; they never prevent valid
/// rules from loading.
///
/// Returns providers ordered: user overrides first, then embedded defaults.
pub fn load_site_rules() -> Vec<Box<dyn SiteProvider>> {
    let (overrides, overridden_names) = load_user_overrides();
    let defaults = load_embedded_defaults(&overridden_names);

    overrides.into_iter().chain(defaults).collect()
}

/// Return the configured engine for the first site rule that matches `url`.
///
/// User rules in `~/.config/nab/sites/*.toml` are checked before embedded
/// defaults. Browser-engine rules may contain only a `[site]` section; they
/// act as routing directives rather than API providers.
#[must_use]
pub fn engine_for_url(url: &str) -> Option<RuleEngine> {
    let (user_sites, overridden_names) = load_user_site_configs();

    if let Some(engine) = matching_engine(url, user_sites.iter()) {
        return Some(engine);
    }

    let embedded_sites = embedded_rules()
        .into_iter()
        .filter(|(name, _)| !overridden_names.contains(*name))
        .filter_map(|(name, toml)| match SiteRuleConfig::site_from_toml(toml) {
            Ok(site) => Some(site),
            Err(e) => {
                tracing::warn!("Skipping invalid embedded site rule '{name}': {e}");
                None
            }
        })
        .collect::<Vec<_>>();

    matching_engine(url, embedded_sites.iter())
}

/// Returns the set of rule names provided by embedded defaults.
///
/// Useful for [`SiteRouter`] to skip hardcoded Rust providers whose name
/// appears in this set (meaning the rule engine already handles them).
///
/// [`SiteRouter`]: crate::site::SiteRouter
pub fn rule_overridden_names() -> HashSet<String> {
    embedded_rules()
        .into_iter()
        .map(|(name, _)| name.to_string())
        .collect()
}

// ─────────────────────────────────────────────────────────────────────────────
// Internal helpers
// ─────────────────────────────────────────────────────────────────────────────

/// Load user-supplied TOML overrides from `~/.config/nab/sites/`.
///
/// Returns `(providers, overridden_names)`.
fn load_user_overrides() -> (Vec<Box<dyn SiteProvider>>, HashSet<String>) {
    let sites_dir = user_sites_dir();
    let mut providers: Vec<Box<dyn SiteProvider>> = Vec::new();
    let mut names: HashSet<String> = HashSet::new();

    let Ok(entries) = std::fs::read_dir(&sites_dir) else {
        // Directory doesn't exist — no overrides.
        return (providers, names);
    };

    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|e| e != "toml") {
            continue;
        }
        match parse_rule_file(&path) {
            Ok(ParsedRuleFile::Provider { name, provider }) => {
                tracing::debug!(
                    "Loaded user site rule override: {name} from {}",
                    path.display()
                );
                names.insert(name);
                providers.push(provider);
            }
            Ok(ParsedRuleFile::DirectiveOnly { name, engine }) => {
                tracing::debug!(
                    "Loaded user site rule directive: {name} engine={} from {}",
                    engine.as_str(),
                    path.display()
                );
                names.insert(name);
            }
            Err(e) => {
                tracing::warn!("Skipping invalid site rule '{}': {e}", path.display());
            }
        }
    }

    (providers, names)
}

/// Load embedded default rules, skipping names in `overridden_names`.
fn load_embedded_defaults(overridden_names: &HashSet<String>) -> Vec<Box<dyn SiteProvider>> {
    embedded_rules()
        .into_iter()
        .filter(|(name, _)| !overridden_names.contains(*name))
        .filter_map(|(name, toml)| match parse_and_build(toml) {
            Ok(p) => Some(p),
            Err(e) => {
                tracing::warn!("Failed to load embedded rule '{name}': {e}");
                None
            }
        })
        .collect()
}

enum ParsedRuleFile {
    Provider {
        name: String,
        provider: Box<dyn SiteProvider>,
    },
    DirectiveOnly {
        name: String,
        engine: RuleEngine,
    },
}

/// Read a TOML file at `path`, parse it, and return the provider or directive.
fn parse_rule_file(path: &std::path::Path) -> anyhow::Result<ParsedRuleFile> {
    let toml = std::fs::read_to_string(path).map_err(|e| anyhow::anyhow!("read error: {e}"))?;
    parse_rule_toml(&toml)
}

/// Parse TOML content and return the provider or directive.
fn parse_rule_toml(toml: &str) -> anyhow::Result<ParsedRuleFile> {
    let site = SiteRuleConfig::site_from_toml(toml)?;
    if site.engine.is_browser() {
        return Ok(ParsedRuleFile::DirectiveOnly {
            name: site.name,
            engine: site.engine,
        });
    }

    let config = SiteRuleConfig::from_toml(toml)?;
    let name = config.site.name.clone();
    let provider = ApiRuleProvider::new(config)?;
    Ok(ParsedRuleFile::Provider {
        name,
        provider: Box::new(provider),
    })
}

/// Parse TOML content and build a boxed [`SiteProvider`].
pub(crate) fn parse_and_build(toml: &str) -> anyhow::Result<Box<dyn SiteProvider>> {
    let config = SiteRuleConfig::from_toml(toml)?;
    let provider = ApiRuleProvider::new(config)?;
    Ok(Box::new(provider))
}

/// Load user-supplied `[site]` sections, including browser-only directives.
fn load_user_site_configs() -> (Vec<SiteConfig>, HashSet<String>) {
    let sites_dir = user_sites_dir();
    let mut sites = Vec::new();
    let mut names = HashSet::new();

    let Ok(entries) = std::fs::read_dir(&sites_dir) else {
        return (sites, names);
    };

    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|e| e != "toml") {
            continue;
        }
        let Ok(toml) = std::fs::read_to_string(&path) else {
            tracing::warn!("Skipping unreadable site rule '{}'", path.display());
            continue;
        };
        match SiteRuleConfig::site_from_toml(&toml) {
            Ok(site) => {
                names.insert(site.name.clone());
                sites.push(site);
            }
            Err(e) => tracing::warn!("Skipping invalid site rule '{}': {e}", path.display()),
        }
    }

    (sites, names)
}

fn matching_engine<'a>(
    url: &str,
    sites: impl IntoIterator<Item = &'a SiteConfig>,
) -> Option<RuleEngine> {
    for site in sites {
        for pattern in &site.patterns {
            if regex::Regex::new(pattern).is_ok_and(|re| re.is_match(url)) {
                return Some(site.engine);
            }
        }
    }
    None
}

/// Return `~/.config/nab/sites/`.
fn user_sites_dir() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("nab")
        .join("sites")
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_rules_returns_ten_entries() {
        let rules = embedded_rules();
        assert_eq!(rules.len(), 10);
        let names: Vec<&str> = rules.iter().map(|(n, _)| *n).collect();
        assert!(names.contains(&"twitter"));
        assert!(names.contains(&"youtube"));
        assert!(names.contains(&"mastodon"));
        assert!(names.contains(&"reddit"));
        assert!(names.contains(&"stackoverflow"));
        assert!(names.contains(&"instagram"));
        assert!(names.contains(&"github-issues"));
        assert!(names.contains(&"hackernews-item"));
    }

    #[test]
    fn embedded_rules_toml_content_is_non_empty() {
        for (name, toml) in embedded_rules() {
            assert!(!toml.is_empty(), "embedded rule '{name}' has empty content");
        }
    }

    #[test]
    fn embedded_rules_all_parse_successfully() {
        for (name, toml) in embedded_rules() {
            SiteRuleConfig::from_toml(toml)
                .unwrap_or_else(|e| panic!("embedded rule '{name}' failed to parse: {e}"));
        }
    }

    #[test]
    fn embedded_rule_patterns_are_anchored_to_scheme_and_host() {
        for (name, toml) in embedded_rules() {
            let config = SiteRuleConfig::from_toml(toml).unwrap();
            for pattern in &config.site.patterns {
                assert!(
                    pattern.starts_with("(?i)^https?://"),
                    "rule '{name}' pattern is not host-anchored: {pattern}"
                );
            }
        }
    }

    #[test]
    fn embedded_rules_do_not_match_lookalike_hosts() {
        let real_urls = [
            "https://github.com/owner/repo/issues/1",
            "https://github.com/owner/repo/pull/2",
            "https://www.reddit.com/r/rust/comments/abc123/t/",
            "https://old.reddit.com/r/rust/comments/abc123",
            "https://m.reddit.com/r/rust/comments/abc123/t/",
            "https://np.reddit.com/r/rust/comments/abc123/t/",
            "https://new.reddit.com/r/rust/comments/abc123/t/",
            "https://stackoverflow.com/questions/12345/title",
            "https://www.youtube.com/watch?v=abc",
            "https://music.youtube.com/watch?v=abc",
            "https://youtu.be/abc",
            "https://mastodon.social/@user/123456789",
            "https://www.instagram.com/p/ABC123/",
            "https://m.instagram.com/p/ABC123/",
            "https://m.instagram.com/reel/ABC123/",
            "https://news.ycombinator.com/item?id=12345",
            "https://x.com/user/status/123",
        ];
        let providers: Vec<_> = embedded_rules()
            .into_iter()
            .map(|(_, toml)| parse_and_build(toml).unwrap())
            .collect();
        for real in real_urls {
            assert!(
                providers.iter().any(|p| p.matches(real)),
                "no embedded rule matches {real}"
            );
            let rest = real.strip_prefix("https://").unwrap();
            let (host, path) = rest.split_once('/').unwrap();
            for lookalike in [
                format!("https://blog.{host}/{path}"),
                format!("https://not{host}/{path}"),
                format!("https://{host}.evil.example/{path}"),
                format!("https://evil.example/{rest}"),
                format!("https://evil.example/?u={real}"),
                format!("https://{host}@evil.example/{path}"),
            ] {
                for p in &providers {
                    assert!(
                        !p.matches(&lookalike),
                        "rule '{}' matches lookalike {lookalike}",
                        p.name()
                    );
                }
            }
        }
        // A sibling Stack Exchange site would be rewritten to the wrong API.
        assert!(
            !providers
                .iter()
                .any(|p| p.matches("https://ru.stackoverflow.com/questions/1"))
        );
        // Query text cannot stand in for a path segment.
        for url in [
            "https://github.com/a?x=/b/issues/1",
            "https://reddit.com/r/x?y=/comments/1",
            "https://mastodon.social/@a?b=/1",
            "https://reddit.com/r/rust/comments/",
        ] {
            assert!(!providers.iter().any(|p| p.matches(url)), "{url}");
        }
    }

    #[test]
    fn reddit_rewrite_maps_every_host_to_the_same_json_url_with_old_reddit_fallback() {
        let config = SiteRuleConfig::from_toml(include_str!("defaults/reddit.toml")).unwrap();
        let rewrite = regex::Regex::new(&config.rewrite.from).unwrap();
        let fallback = regex::Regex::new(&config.fallback[0].rewrite_from).unwrap();
        for host in [
            "reddit.com",
            "www.reddit.com",
            "old.reddit.com",
            "m.reddit.com",
            "np.reddit.com",
            "new.reddit.com",
        ] {
            let url = format!("https://{host}/r/rust/comments/abc/some_title/?utm_source=x");
            assert_eq!(
                rewrite.replace(&url, config.rewrite.to.as_str()),
                "https://www.reddit.com/r/rust/comments/abc/some_title.json",
                "{host}"
            );
            assert_eq!(
                fallback.replace(&url, config.fallback[0].rewrite_to.as_str()),
                "https://old.reddit.com/r/rust/comments/abc/some_title",
                "{host}"
            );
        }
    }

    #[test]
    fn reddit_comment_permalink_keeps_its_comment_id() {
        let config = SiteRuleConfig::from_toml(include_str!("defaults/reddit.toml")).unwrap();
        let rewrite = regex::Regex::new(&config.rewrite.from).unwrap();
        assert_eq!(
            rewrite.replace(
                "https://np.reddit.com/r/rust/comments/abc/some_title/def456/?context=3",
                config.rewrite.to.as_str()
            ),
            "https://www.reddit.com/r/rust/comments/abc/some_title/def456.json"
        );
    }

    #[test]
    fn new_hosts_are_claimed_by_the_expected_rule() {
        let providers: Vec<_> = embedded_rules()
            .into_iter()
            .map(|(_, toml)| parse_and_build(toml).unwrap())
            .collect();
        for (url, rule) in [
            ("https://m.reddit.com/r/rust/comments/abc/t/", "reddit"),
            ("https://np.reddit.com/r/rust/comments/abc/t/", "reddit"),
            ("https://new.reddit.com/r/rust/comments/abc/t/", "reddit"),
            ("https://music.youtube.com/watch?v=abc", "youtube"),
            ("https://m.instagram.com/p/ABC123/", "instagram"),
            ("https://m.instagram.com/reel/ABC123/", "instagram"),
            ("https://www.instagram.com/reels/ABC123/", "instagram"),
        ] {
            let claimed: Vec<&str> = providers
                .iter()
                .filter(|p| p.matches(url))
                .map(|p| p.name())
                .collect();
            assert_eq!(claimed, vec![rule], "{url}");
        }
    }

    #[test]
    fn load_site_rules_returns_all_providers_no_user_overrides() {
        // Without any user config files, we get all embedded rules.
        let providers = load_site_rules();
        // At minimum we get the 8 embedded defaults (user may have overrides, but
        // the test env should not have them).
        assert!(providers.len() >= 8);
    }

    #[test]
    fn load_site_rules_providers_match_correct_urls() {
        let providers = load_site_rules();

        let twitter = providers.iter().find(|p| p.name() == "twitter");
        let youtube = providers.iter().find(|p| p.name() == "youtube");

        assert!(twitter.is_some(), "twitter provider should be loaded");
        assert!(youtube.is_some(), "youtube provider should be loaded");

        assert!(twitter.unwrap().matches("https://x.com/user/status/123"));
        assert!(youtube.unwrap().matches("https://youtube.com/watch?v=abc"));

        let mastodon = providers.iter().find(|p| p.name() == "mastodon");
        assert!(mastodon.is_some(), "mastodon provider should be loaded");
        assert!(
            mastodon
                .unwrap()
                .matches("https://mastodon.social/@user/123456789")
        );

        let reddit = providers.iter().find(|p| p.name() == "reddit");
        assert!(reddit.is_some(), "reddit provider should be loaded");
        assert!(
            reddit
                .unwrap()
                .matches("https://www.reddit.com/r/rust/comments/abc123/some_title/")
        );

        let stackoverflow = providers.iter().find(|p| p.name() == "stackoverflow");
        assert!(
            stackoverflow.is_some(),
            "stackoverflow provider should be loaded"
        );
        assert!(
            stackoverflow
                .unwrap()
                .matches("https://stackoverflow.com/questions/12345/title")
        );

        let github_issues = providers.iter().find(|p| p.name() == "github-issues");
        assert!(
            github_issues.is_some(),
            "github-issues provider should be loaded"
        );
        assert!(
            github_issues
                .unwrap()
                .matches("https://github.com/rust-lang/rust/issues/12345")
        );

        let hackernews_item = providers.iter().find(|p| p.name() == "hackernews-item");
        assert!(
            hackernews_item.is_some(),
            "hackernews-item provider should be loaded"
        );
        assert!(
            hackernews_item
                .unwrap()
                .matches("https://news.ycombinator.com/item?id=12345")
        );
    }

    #[test]
    fn rule_overridden_names_contains_all_embedded_names() {
        let names = rule_overridden_names();
        assert!(names.contains("twitter"));
        assert!(names.contains("youtube"));
        assert!(names.contains("mastodon"));
        assert!(names.contains("reddit"));
        assert!(names.contains("stackoverflow"));
        assert!(names.contains("instagram"));
        assert!(names.contains("github-issues"));
        assert!(names.contains("hackernews-item"));
    }

    #[test]
    fn load_embedded_defaults_skips_overridden_name() {
        // Simulate "twitter" being overridden by user.
        let mut overridden = HashSet::new();
        overridden.insert("twitter".to_string());

        let defaults = load_embedded_defaults(&overridden);
        assert!(!defaults.iter().any(|p| p.name() == "twitter"));
        // Other seven still present.
        assert!(defaults.iter().any(|p| p.name() == "youtube"));
        assert!(defaults.iter().any(|p| p.name() == "mastodon"));
        assert!(defaults.iter().any(|p| p.name() == "reddit"));
        assert!(defaults.iter().any(|p| p.name() == "stackoverflow"));
        assert!(defaults.iter().any(|p| p.name() == "instagram"));
        assert!(defaults.iter().any(|p| p.name() == "github-issues"));
        assert!(defaults.iter().any(|p| p.name() == "hackernews-item"));
    }

    #[test]
    fn load_embedded_defaults_empty_overrides_loads_all() {
        let defaults = load_embedded_defaults(&HashSet::new());
        assert_eq!(defaults.len(), 10);
    }

    #[test]
    fn parse_and_build_succeeds_for_all_embedded_rules() {
        for (name, toml) in embedded_rules() {
            parse_and_build(toml)
                .unwrap_or_else(|e| panic!("embedded rule '{name}' failed to build: {e}"));
        }
    }

    #[test]
    fn parse_and_build_fails_for_invalid_toml() {
        let result = parse_and_build("not valid toml %%%");
        assert!(result.is_err());
    }

    #[test]
    fn browser_engine_rule_parses_as_directive_only() {
        let toml = r#"
[site]
name = "linkedin-browser"
engine = "browser"
patterns = ["(?i)linkedin\\.com/in/"]
"#;

        match parse_rule_toml(toml).expect("browser directive") {
            ParsedRuleFile::DirectiveOnly { name, engine } => {
                assert_eq!(name, "linkedin-browser");
                assert_eq!(engine, RuleEngine::Browser);
            }
            ParsedRuleFile::Provider { .. } => panic!("browser rule must not build API provider"),
        }
    }

    #[test]
    fn matching_engine_returns_browser_for_matching_pattern() {
        let site = SiteConfig {
            name: "linkedin-browser".to_string(),
            engine: RuleEngine::Browser,
            patterns: vec![r"(?i)linkedin\.com/in/".to_string()],
        };

        assert_eq!(
            matching_engine("https://www.linkedin.com/in/example", [&site]),
            Some(RuleEngine::Browser)
        );
        assert_eq!(matching_engine("https://example.com", [&site]), None);
    }

    #[test]
    fn parse_and_build_rejects_browser_engine_api_provider() {
        let toml = r#"
[site]
name = "browser-api"
engine = "browser"
patterns = ["example\\.com"]

[rewrite]
from = ".*"
to = "https://api.example.com"

[json]
title = ".title"

[template]
format = "{title}"
"#;

        match parse_and_build(toml) {
            Ok(_) => panic!("browser engine rule must not build an API provider"),
            Err(err) => assert!(err.to_string().contains("engine='browser'")),
        }
    }

    #[test]
    fn user_sites_dir_returns_path_under_config() {
        let dir = user_sites_dir();
        assert!(dir.ends_with("nab/sites"));
    }

    /// The host part of a rule pattern: what follows `^https?://` up to the
    /// first `/` outside a group.
    fn host_part(pattern: &str) -> &str {
        let rest = pattern
            .strip_prefix("(?i)^https?://")
            .or_else(|| pattern.strip_prefix("^https?://"))
            .unwrap_or_else(|| {
                panic!("a rule pattern is anchored and names its scheme: {pattern}")
            });
        let mut depth = 0_usize;
        for (index, ch) in rest.char_indices() {
            match ch {
                '(' => depth += 1,
                ')' => depth = depth.saturating_sub(1),
                '/' if depth == 0 => return &rest[..index],
                _ => {}
            }
        }
        rest
    }

    /// Whether `host` (a rule pattern's host part, the optional port already
    /// removed) is written out: letters, digits and hyphens, a dot only as
    /// `\.`, and non-capturing groups `(?:a|b)` with an optional `?` after the
    /// closing parenthesis. Anything else (an unescaped dot, a class, a
    /// repeat, an anchor, a capturing group) is an open host.
    fn literal_host(host: &str) -> bool {
        let mut chars = host.chars().peekable();
        let mut depth = 0_usize;
        while let Some(ch) = chars.next() {
            match ch {
                c if c.is_ascii_alphanumeric() || c == '-' => {}
                '\\' => {
                    if chars.next() != Some('.') {
                        return false;
                    }
                }
                '(' => {
                    if chars.next() != Some('?') || chars.next() != Some(':') {
                        return false;
                    }
                    depth += 1;
                }
                ')' => {
                    if depth == 0 {
                        return false;
                    }
                    depth -= 1;
                    if chars.peek() == Some(&'?') {
                        chars.next();
                    }
                }
                '|' if depth > 0 => {}
                _ => return false,
            }
        }
        depth == 0
    }

    /// MIK-11415: a compiled-in rule can send the URL it matched, so the
    /// patterns are what bounds the hosts a rule sends to. Each one writes its
    /// host out (see [`literal_host`]), so a rule cannot match a host the
    /// reader did not see in the file. A new rule with an open host fails here.
    #[test]
    fn every_compiled_in_rule_pattern_names_its_host_literally() {
        for (name, toml) in embedded_rules() {
            let config = SiteRuleConfig::from_toml(toml).expect("a compiled-in rule parses");
            assert!(!config.site.patterns.is_empty(), "{name}: has patterns");
            for pattern in &config.site.patterns {
                for host in pattern_hosts(pattern) {
                    let host = host.replace("(?::[0-9]+)?", "");
                    assert!(!host.is_empty(), "{name}: {pattern}: a host");
                    assert!(
                        literal_host(&host),
                        "{name}: {pattern}: the host part is {host}"
                    );
                }
            }
        }
    }

    /// The host parts of every top-level alternative of a rule pattern (a `|`
    /// outside any group and not escaped); each must be anchored and name its
    /// scheme, as [`host_part`] requires.
    fn pattern_hosts(pattern: &str) -> Vec<&str> {
        let mut alternatives = Vec::new();
        let (mut depth, mut start, mut escaped) = (0_usize, 0_usize, false);
        for (index, ch) in pattern.char_indices() {
            if escaped {
                escaped = false;
                continue;
            }
            match ch {
                '\\' => escaped = true,
                '(' => depth += 1,
                ')' => depth = depth.saturating_sub(1),
                '|' if depth == 0 => {
                    alternatives.push(&pattern[start..index]);
                    start = index + 1;
                }
                _ => {}
            }
        }
        alternatives.push(&pattern[start..]);
        alternatives.into_iter().map(host_part).collect()
    }

    /// A later top-level alternative with an open host is found, not hidden
    /// behind the literal host of the first one.
    #[test]
    fn a_later_alternative_with_an_open_host_is_found() {
        let planted = r"(?i)^https?://example\.com/|^https?://.*\.evil/";
        let open = pattern_hosts(planted)
            .into_iter()
            .filter(|host| !literal_host(&host.replace("(?::[0-9]+)?", "")))
            .count();
        assert_eq!(open, 1, "{:?}", pattern_hosts(planted));
    }

    /// The grammar above accepts what the shipped rules write and rejects an
    /// open host in each form.
    #[test]
    fn the_literal_host_grammar_rejects_open_hosts() {
        for ok in [
            r"example\.com",
            r"(?:www\.|mobile\.)?(?:x|twitter)\.com",
            r"(?:(?:www|old|m)\.)?reddit\.com",
            r"mas\.to",
        ] {
            assert!(literal_host(ok), "{ok} is a literal host");
        }
        for open in [
            "example.com",
            r"example\.com.*",
            r"[^/]+\.example\.com",
            r"(.+)\.example\.com",
            r".+\.example\.com",
            r"example\.(com|org)",
            r"\w+\.example\.com",
            r"example\.com+",
            r"(?:example\.com",
            r"example\.com)",
            r"example\.com$",
        ] {
            assert!(!literal_host(open), "{open} is an open host");
        }
    }
}
