// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0

//! Live check of every site reader that works without a login (ignored by
//! default; the weekly `site-readers-weekly` workflow runs it).
//!
//! Each reader gets one known public URL and an expected shape: a title where
//! the reader sets one, a body of at least `min_chars`, and no JSON error
//! document. A reader that fails, is blocked or is rate limited counts as
//! broken; nothing blocked is ever reported as a pass.
//!
//! For every broken reader a report `<reader>.md` is written to the directory
//! in `NAB_READER_REPORT_DIR` (default: the system temp dir), naming the URL
//! and what was observed; the workflow turns each report into one issue.
//!
//! Readers that need a login (`LinkedIn`, Google Workspace, Instagram's oEmbed
//! token) are not checked here; see `MANUAL_ONLY`.
//!
//! Run: `cargo test --test site_readers_live -- --ignored --nocapture`

use std::path::PathBuf;

use nab::AcceleratedClient;
use nab::site::SiteProvider;

/// Readers that cannot be checked without a login; verify by hand.
const MANUAL_ONLY: &[&str] = &["linkedin", "google-workspace", "instagram"];

struct Check {
    /// Reader name: a rule name, or a hard-coded provider's name.
    reader: &'static str,
    url: &'static str,
    min_chars: usize,
    /// Whether the reader is expected to set a title.
    needs_title: bool,
}

const CHECKS: &[Check] = &[
    Check {
        reader: "github",
        url: "https://github.com/rust-lang/rust",
        min_chars: 200,
        needs_title: false,
    },
    Check {
        reader: "github-issues",
        url: "https://github.com/rust-lang/rust/issues/1",
        min_chars: 50,
        needs_title: false,
    },
    Check {
        reader: "hackernews",
        url: "https://news.ycombinator.com/",
        min_chars: 200,
        needs_title: false,
    },
    Check {
        reader: "hackernews-item",
        url: "https://news.ycombinator.com/item?id=1",
        min_chars: 50,
        needs_title: false,
    },
    Check {
        reader: "substack",
        url: "https://astralcodexten.substack.com/p/still-alive",
        min_chars: 500,
        needs_title: true,
    },
    Check {
        reader: "lesswrong",
        url: "https://www.lesswrong.com/posts/9weLK2AJ9JEt2Tt8f/politics-is-the-mind-killer",
        min_chars: 500,
        needs_title: true,
    },
    Check {
        reader: "stackoverflow",
        url: "https://stackoverflow.com/questions/11227809",
        min_chars: 200,
        needs_title: false,
    },
    Check {
        reader: "wikipedia",
        url: "https://en.wikipedia.org/wiki/Rust_(programming_language)",
        min_chars: 200,
        needs_title: false,
    },
    Check {
        reader: "youtube",
        url: "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
        min_chars: 20,
        needs_title: false,
    },
    Check {
        reader: "mastodon",
        url: "https://mastodon.social/@Gargron/117759386030032696",
        min_chars: 20,
        needs_title: false,
    },
    Check {
        reader: "twitter",
        url: "https://x.com/jack/status/20",
        min_chars: 20,
        needs_title: false,
    },
    Check {
        reader: "reddit",
        url: "https://www.reddit.com/r/redditdev/comments/1wubcvf/moving_data_api_apps_to_the_developer_platform/",
        min_chars: 100,
        needs_title: false,
    },
];

fn provider_for(reader: &str) -> Option<Box<dyn SiteProvider>> {
    match reader {
        "github" => Some(Box::new(nab::site::github::GitHubProvider)),
        "hackernews" => Some(Box::new(nab::site::hackernews::HackerNewsProvider)),
        "substack" => Some(Box::new(nab::site::substack::SubstackProvider)),
        "lesswrong" => Some(Box::new(nab::site::lesswrong::LessWrongProvider)),
        _ => nab::site::rules::load_site_rules()
            .into_iter()
            .find(|p| p.name() == reader),
    }
}

/// `Some(observation)` when the reader is broken, `None` when it passes.
async fn run_check(check: &Check, client: &AcceleratedClient) -> Option<String> {
    let Some(provider) = provider_for(check.reader) else {
        return Some(format!("no reader named '{}' is registered", check.reader));
    };
    if !provider.matches(check.url) {
        return Some(format!(
            "the '{}' reader no longer claims {}",
            check.reader, check.url
        ));
    }
    match provider.extract(check.url, client, None, None).await {
        Err(e) => Some(format!("extract failed: {e:#}")),
        Ok(content) => {
            let body = content.markdown.trim();
            if body.chars().count() < check.min_chars {
                let shown: String = body.chars().take(1500).collect();
                return Some(format!(
                    "body too short ({} chars, expected at least {}):\n\n{shown}",
                    body.chars().count(),
                    check.min_chars
                ));
            }
            if body.starts_with('{') && body.contains("\"error\"") {
                let shown: String = body.chars().take(1500).collect();
                return Some(format!("the body is an error document:\n\n{shown}"));
            }
            if check.needs_title
                && content
                    .metadata
                    .title
                    .as_deref()
                    .is_none_or(|t| t.trim().is_empty())
            {
                return Some("no title was extracted".to_string());
            }
            None
        }
    }
}

#[tokio::test]
#[ignore = "live network: run with --ignored (weekly workflow)"]
async fn every_no_login_reader_reads_its_known_page() {
    let report_dir =
        std::env::var_os("NAB_READER_REPORT_DIR").map_or_else(std::env::temp_dir, PathBuf::from);
    std::fs::create_dir_all(&report_dir).expect("report dir");
    let client = AcceleratedClient::new().expect("client");

    let mut broken = Vec::new();
    for check in CHECKS {
        match run_check(check, &client).await {
            None => println!("ok      {:<16} {}", check.reader, check.url),
            Some(observed) => {
                println!("BROKEN  {:<16} {}", check.reader, check.url);
                let report = format!(
                    "Reader: `{}`\n\nURL: {}\n\nObserved:\n\n{}\n",
                    check.reader, check.url, observed
                );
                std::fs::write(report_dir.join(format!("{}.md", check.reader)), report)
                    .expect("write report");
                broken.push(check.reader);
            }
        }
    }
    println!("manual checks (login required): {}", MANUAL_ONLY.join(", "));
    assert!(broken.is_empty(), "broken readers: {}", broken.join(", "));
}
