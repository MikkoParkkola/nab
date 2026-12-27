// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11415 PROXY.14: which URLs the compiled-in rule patterns accept.
//!
//! A compiled-in rule can send the URL it matched, so its patterns bound the
//! hosts a rule sends to. This test asks the question that matters directly:
//! for a URL each rule is meant to match, does the rule still refuse the same
//! URL with its host bent? It goes through the rule's own provider (`matches`,
//! the predicate every fetch uses) and reads no regex syntax. A new compiled-in
//! rule must add its sample URLs here (the first test fails until it does).

use regex::Regex;

use super::config::SiteRuleConfig;
use super::{embedded_rules, parse_and_build};

/// Sample URLs each compiled-in rule is meant to accept: one per pattern at
/// least, and one per host alias a pattern names (the `www.`, `old.`, `m.`
/// and `music.` forms), so every separator of a multi-label host is bent.
const GOOD: &[(&str, &[&str])] = &[
    ("twitter", &["https://x.com/someone/status/1234567890"]),
    (
        "youtube",
        &[
            "https://www.youtube.com/watch?v=q1w2e3",
            "https://music.youtube.com/watch?v=q1w2e3",
            "https://youtu.be/q1w2e3",
        ],
    ),
    (
        "mastodon",
        &[
            "https://mastodon.social/@a/1",
            "https://mastodon.online/@a/1",
            "https://hachyderm.io/@a/1",
            "https://fosstodon.org/@a/1",
            "https://infosec.exchange/@a/1",
            "https://techhub.social/@a/1",
            "https://mstdn.social/@a/1",
            "https://mas.to/@a/1",
            "https://mastodon.world/@a/1",
            "https://universeodon.com/@a/1",
            "https://mastodon.gamedev.place/@a/1",
            "https://ruby.social/@a/1",
            "https://mathstodon.xyz/@a/1",
            "https://social.vivaldi.net/@a/1",
            "https://toot.community/@a/1",
        ],
    ),
    (
        "reddit",
        &[
            "https://www.reddit.com/r/golang/comments/k9k9k9/a-title/",
            "https://old.reddit.com/r/golang/comments/k9k9k9",
            "https://m.reddit.com/r/golang/comments/k9k9k9/a-title/",
            "https://np.reddit.com/r/golang/comments/k9k9k9/a-title/",
            "https://new.reddit.com/r/golang/comments/k9k9k9/a-title/",
        ],
    ),
    (
        "stackoverflow",
        &["https://stackoverflow.com/questions/98765/a-title"],
    ),
    (
        "instagram",
        &[
            "https://www.instagram.com/p/Zx9Ab1/",
            "https://m.instagram.com/p/Zx9Ab1/",
            "https://m.instagram.com/reel/Zx9Ab1/",
        ],
    ),
    (
        "github-issues",
        &[
            "https://github.com/o/r/issues/1",
            "https://github.com/o/r/pull/2",
        ],
    ),
    (
        "hackernews-item",
        &["https://news.ycombinator.com/item?id=424242"],
    ),
    ("bluesky", &["https://bsky.app/profile/alice.bsky.social"]),
    (
        "bluesky-post",
        &["https://bsky.app/profile/alice.bsky.social/post/abc123"],
    ),
];

/// The toml of a compiled-in rule.
fn toml_of(name: &str) -> &'static str {
    embedded_rules()
        .into_iter()
        .find(|(rule, _)| *rule == name)
        .unwrap_or_else(|| panic!("no compiled-in rule {name}"))
        .1
}

/// A small API rule whose only interesting part is its pattern.
fn rule_with_pattern(pattern: &str) -> String {
    format!(
        "[site]\nname = \"planted\"\npatterns = ['{pattern}']\n\n\
         [rewrite]\nfrom = \".*\"\nto = \"https://api.example.test/x\"\n\n\
         [json]\ntitle = \".t\"\n\n[template]\nformat = \"{{title}}\"\n"
    )
}

/// `url` with its host bent: eight ways, and the dot swap once for each dot of
/// the host. Each result keeps the shape of a URL a careless pattern would
/// still accept.
fn bent(url: &str) -> Vec<(String, String)> {
    let parsed = url::Url::parse(url).expect("a sample URL parses");
    let host = parsed.host_str().expect("a host").to_owned();
    let scheme = parsed.scheme();
    let rest = &url[scheme.len() + 3 + host.len()..];
    let mut out = vec![
        (
            "a label added after the host".to_owned(),
            format!("{scheme}://{host}.evil.test{rest}"),
        ),
        (
            "letters added to the last label".to_owned(),
            format!("{scheme}://{host}evil{rest}"),
        ),
        (
            "a name glued on before it".to_owned(),
            format!("{scheme}://evil{host}{rest}"),
        ),
        (
            "the host as userinfo".to_owned(),
            format!("{scheme}://{host}@evil.test{rest}"),
        ),
        (
            "a port that is not a number".to_owned(),
            format!("{scheme}://{host}:evil{rest}"),
        ),
        (
            "another host, same path".to_owned(),
            format!("{scheme}://evil.test{rest}"),
        ),
        (
            "the URL inside a query".to_owned(),
            format!("{scheme}://evil.test/?u={url}"),
        ),
        (
            "the URL inside a path".to_owned(),
            format!("{scheme}://evil.test/{url}"),
        ),
    ];
    for (index, _) in host.match_indices('.') {
        let mut swapped = host.clone();
        swapped.replace_range(index..=index, "x");
        out.push((
            format!("a letter where the dot at {index} was"),
            format!("{scheme}://{swapped}{rest}"),
        ));
    }
    out
}

#[test]
fn every_compiled_in_rule_has_sample_urls_and_each_pattern_accepts_one() {
    for (name, toml) in embedded_rules() {
        let Some((_, urls)) = GOOD.iter().find(|(rule, _)| *rule == name) else {
            panic!("rule {name} has no sample URLs in GOOD");
        };
        let config = SiteRuleConfig::from_toml(toml).expect("a compiled-in rule parses");
        for pattern in &config.site.patterns {
            let compiled = Regex::new(pattern).expect("a rule pattern compiles");
            assert!(
                urls.iter().any(|url| compiled.is_match(url)),
                "{name}: no sample URL for the pattern {pattern}"
            );
        }
    }
    for (name, _) in GOOD {
        assert!(
            embedded_rules().iter().any(|(rule, _)| rule == name),
            "GOOD lists {name}, which is not a compiled-in rule"
        );
    }
}

#[test]
fn a_compiled_in_rule_accepts_its_sample_urls_and_refuses_them_with_the_host_bent() {
    for (name, urls) in GOOD {
        let provider = parse_and_build(toml_of(name)).expect("a compiled-in rule builds");
        for url in *urls {
            assert!(provider.matches(url), "{name}: refuses its own {url}");
            for (how, mutated) in bent(url) {
                assert!(
                    !provider.matches(&mutated),
                    "{name}: accepts {how}: {mutated}"
                );
            }
        }
    }
}

/// Rules that are open in a way a seat found: each accepts its good URL and
/// then gives itself away on a bent one.
#[test]
fn planted_open_rules_are_caught() {
    let good = "https://example.com/post/1";
    for (why, pattern) in [
        ("an open suffix", r"(?i)^https?://example\.com.*/post/"),
        (
            "a later alternative with an open host",
            r"(?i)^https?://example\.com/post/|^https?://[^/]+/post/",
        ),
        (
            "a class after the host",
            r"(?i)^https?://example\.com[a-z.]*/post/",
        ),
        ("no boundary after the host", r"(?i)^https?://example\.com"),
        ("an unescaped dot", r"(?i)^https?://example.com/post/"),
        ("not anchored", r"(?i)https?://example\.com/post/"),
        ("a longer host name", r"(?i)^https?://example\.com\w*/post/"),
    ] {
        let provider = parse_and_build(&rule_with_pattern(pattern)).expect("a planted rule builds");
        assert!(
            provider.matches(good),
            "{why}: the planted rule refuses its own URL"
        );
        assert!(
            bent(good)
                .iter()
                .any(|(_, mutated)| provider.matches(mutated)),
            "{why}: no bent URL got through: {pattern}"
        );
    }
}

/// And on rules that are closed, a bent URL never gets through.
#[test]
fn planted_closed_rules_pass() {
    let good = "https://example.com/post/1";
    for pattern in [
        r"(?i)^https?://example\.com/post/",
        r"(?i)^https?://(?:www\.)?example\.com(?::[0-9]+)?/post/",
        r"(?i)^https?://example\.com/post/[a-z0-9|(]+",
    ] {
        let provider = parse_and_build(&rule_with_pattern(pattern)).expect("a planted rule builds");
        assert!(provider.matches(good), "{pattern}");
        for (how, mutated) in bent(good) {
            assert!(
                !provider.matches(&mutated),
                "{pattern} accepts {how}: {mutated}"
            );
        }
    }
}
