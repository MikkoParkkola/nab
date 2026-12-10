// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0

//! Live check of every site reader that works without a login (ignored by
//! default; the weekly `site-readers-weekly` workflow runs it).
//!
//! Each probe goes through the production [`SiteRouter`], so it also checks
//! that the router hands the URL to the expected reader (by the platform the
//! content names, plus a title or text only that reader produces). A reader
//! that fails, is blocked or is rate limited counts as broken; nothing
//! blocked is ever reported as a pass.
//!
//! Reddit is the exception: anonymous Reddit is blocked on every route, so
//! its expected state is the named refusal. Anything else (an empty result, a
//! generic error) is broken; if Reddit answers again, the thread title must
//! be there.
//!
//! For every broken reader a report `<reader>.md` is written to the directory
//! in `NAB_READER_REPORT_DIR` (default: the system temp dir); the workflow
//! turns each report into one issue. After the last probe the test writes
//! `complete` there, so a run that stopped early is never read as a clean one.
//!
//! Readers that need a login are listed in `MANUAL_ONLY`.
//!
//! Run: `cargo test --test site_readers_live -- --ignored --nocapture`

use std::path::PathBuf;

use nab::AcceleratedClient;
use nab::site::{SiteContent, SiteRouter};

/// Readers that cannot be checked without a login; verify by hand.
const MANUAL_ONLY: &[&str] = &["linkedin", "google-workspace", "instagram"];

struct Check {
    /// Reader name, for the report.
    reader: &'static str,
    url: &'static str,
    /// `SiteMetadata::platform` of the expected reader.
    platform: &'static str,
    /// Text only the expected reader produces (in the title or the body),
    /// where the platform alone does not tell two readers apart.
    marker: Option<&'static str>,
    min_chars: usize,
    /// Whether the reader is expected to set a title.
    needs_title: bool,
}

const CHECKS: &[Check] = &[
    Check {
        reader: "github",
        url: "https://github.com/rust-lang/rust",
        platform: "GitHub",
        marker: None,
        min_chars: 200,
        needs_title: true,
    },
    Check {
        reader: "github-issues",
        url: "https://github.com/rust-lang/rust/issues/1",
        platform: "GitHub",
        marker: Some("[View on GitHub]"),
        min_chars: 50,
        needs_title: false,
    },
    Check {
        reader: "hackernews",
        url: "https://news.ycombinator.com/",
        platform: "Hacker News",
        marker: Some("Hacker News: Top Stories"),
        min_chars: 200,
        needs_title: false,
    },
    Check {
        reader: "hackernews-item",
        url: "https://news.ycombinator.com/item?id=1",
        platform: "Hacker News",
        marker: Some("[View on Hacker News]"),
        min_chars: 50,
        needs_title: false,
    },
    Check {
        reader: "substack",
        url: "https://astralcodexten.substack.com/p/still-alive",
        platform: "Substack",
        marker: None,
        min_chars: 500,
        needs_title: true,
    },
    Check {
        reader: "lesswrong",
        url: "https://www.lesswrong.com/posts/9weLK2AJ9JEt2Tt8f/politics-is-the-mind-killer",
        platform: "lesswrong",
        marker: None,
        min_chars: 500,
        needs_title: true,
    },
    Check {
        reader: "stackoverflow",
        url: "https://stackoverflow.com/questions/11227809",
        platform: "Stack Overflow",
        marker: None,
        min_chars: 200,
        needs_title: false,
    },
    Check {
        reader: "wikipedia",
        url: "https://en.wikipedia.org/wiki/Rust_(programming_language)",
        platform: "Wikipedia",
        marker: None,
        min_chars: 200,
        needs_title: false,
    },
    Check {
        reader: "youtube",
        url: "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
        platform: "YouTube",
        marker: None,
        min_chars: 20,
        needs_title: false,
    },
    Check {
        reader: "mastodon",
        url: "https://mastodon.social/@Gargron/117759386030032696",
        platform: "Mastodon",
        marker: None,
        min_chars: 20,
        needs_title: false,
    },
    Check {
        reader: "twitter",
        url: "https://x.com/jack/status/20",
        platform: "Twitter/X",
        marker: None,
        min_chars: 20,
        needs_title: false,
    },
];

/// A self post whose text is known (verified from an archived capture), on
/// the old-Reddit route the reader falls back to.
const REDDIT_URL: &str =
    "https://old.reddit.com/r/rust/comments/1001jiy/compressing_strings_for_random_access/";
const REDDIT_TITLE: &str = "Compressing strings for random access";
/// From the post body (the post's own spelling).
const REDDIT_EXCERPT: &str = "highly compressable English sentences";

/// What the router produced for one URL.
type Routed = anyhow::Result<Option<SiteContent>>;

async fn route(router: &SiteRouter, url: &str, client: &AcceleratedClient) -> Routed {
    Ok(router.try_extract(url, client, None).await)
}

/// `Some(observation)` when the reader is broken, `None` when it passes.
fn judge(check: &Check, routed: Routed) -> Option<String> {
    let content = match routed {
        Err(e) => return Some(format!("extract failed: {e:#}")),
        Ok(None) => return Some("no reader returned content (silent empty result)".into()),
        Ok(Some(content)) => content,
    };
    if content.metadata.platform != check.platform {
        return Some(format!(
            "routed to the wrong reader: platform '{}', expected '{}'",
            content.metadata.platform, check.platform
        ));
    }
    let title = content.metadata.title.as_deref().unwrap_or("").trim();
    let body = content.markdown.trim();
    let shown: String = body.chars().take(1500).collect();
    if let Some(marker) = check.marker
        && !title.contains(marker)
        && !body.contains(marker)
    {
        return Some(format!(
            "routed to the wrong reader: '{marker}' missing:\n\n{shown}"
        ));
    }
    if body.chars().count() < check.min_chars {
        return Some(format!(
            "body too short ({} chars, expected at least {}):\n\n{shown}",
            body.chars().count(),
            check.min_chars
        ));
    }
    if body.starts_with('{') && body.contains("\"error\"") {
        return Some(format!("the body is an error document:\n\n{shown}"));
    }
    if check.needs_title && title.is_empty() {
        return Some("no title was extracted".to_string());
    }
    None
}

/// Whether `err` is the reader's named refusal (HTTP 401, 403 or 429).
fn is_named_refusal(err: &anyhow::Error) -> bool {
    let msg = err.to_string();
    ["401", "403", "429"]
        .iter()
        .any(|status| msg.contains(&format!("'reddit' answered HTTP {status}")))
}

/// Reddit's state as `Ok(state)` when expected, `Err(observation)` when not.
fn judge_reddit(routed: Routed) -> Result<&'static str, String> {
    match routed {
        Err(e) if is_named_refusal(&e) => Ok("blocked, named refusal (expected)"),
        Err(e) => Err(format!("a generic error, not the named refusal: {e:#}")),
        Ok(None) => Err("no content and no refusal (silent empty result)".into()),
        Ok(Some(content)) => {
            let title = content.metadata.title.unwrap_or_default();
            if content.metadata.platform == "Reddit"
                && title.contains(REDDIT_TITLE)
                && content.markdown.contains(REDDIT_EXCERPT)
            {
                Ok("answering again: thread title and text read")
            } else {
                let shown: String = content.markdown.chars().take(1500).collect();
                Err(format!(
                    "content without the thread title and text (platform '{}', title '{title}'):\n\n{shown}",
                    content.metadata.platform
                ))
            }
        }
    }
}

#[test]
fn every_rule_reader_is_probed_or_manual() {
    for (name, _) in nab::site::rules::embedded_rules() {
        assert!(
            name == "reddit"
                || MANUAL_ONLY.contains(&name)
                || CHECKS.iter().any(|c| c.reader == name),
            "rule reader '{name}' has no live probe and is not listed as manual"
        );
    }
}

#[tokio::test]
#[ignore = "live network: run with --ignored (weekly workflow)"]
async fn every_no_login_reader_reads_its_known_page() {
    let report_dir =
        std::env::var_os("NAB_READER_REPORT_DIR").map_or_else(std::env::temp_dir, PathBuf::from);
    std::fs::create_dir_all(&report_dir).expect("report dir");
    let client = AcceleratedClient::new().expect("client");
    let router = SiteRouter::new();

    let mut results: Vec<(&str, &str, Option<String>)> = Vec::new();
    for check in CHECKS {
        let observed = judge(check, route(&router, check.url, &client).await);
        results.push((check.reader, check.url, observed));
    }
    match judge_reddit(route(&router, REDDIT_URL, &client).await) {
        Ok(state) => {
            println!("ok      {:<16} {REDDIT_URL} ({state})", "reddit");
        }
        Err(observed) => results.push(("reddit", REDDIT_URL, Some(observed))),
    }

    let mut broken = Vec::new();
    for (reader, url, observed) in results {
        let Some(observed) = observed else {
            println!("ok      {reader:<16} {url}");
            continue;
        };
        println!("BROKEN  {reader:<16} {url}");
        let report = format!("Reader: `{reader}`\n\nURL: {url}\n\nObserved:\n\n{observed}\n");
        std::fs::write(report_dir.join(format!("{reader}.md")), report).expect("write report");
        broken.push(reader);
    }
    println!("manual checks (login required): {}", MANUAL_ONLY.join(", "));
    std::fs::write(report_dir.join("complete"), "").expect("write completion record");
    assert!(broken.is_empty(), "broken readers: {}", broken.join(", "));
}
