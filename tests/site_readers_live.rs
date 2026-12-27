// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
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
//! For every broken reader a report `<reader>.md` is written, as soon as its
//! probe has run, to the report directory; the workflow turns each report
//! into one issue. A report
//! for a reader that comes back empty includes the warnings logged during
//! its probe (the router logs why a reader failed). The report directory
//! must start empty (without `NAB_READER_REPORT_DIR` the test makes a new
//! one under the system temp dir and deletes nothing), and the test writes
//! `complete` only after the last
//! probe, so a run that stopped early is never read as a full one.
//!
//! Readers that need a login are listed in `MANUAL_ONLY`. Readers whose host
//! challenges the runner's network but not a residential one are listed in
//! `RUNNER_LIMITED`; their named challenge is shown as `blocked`, not broken.
//!
//! Run: `cargo test --test site_readers_live -- --ignored --nocapture`

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use nab::AcceleratedClient;
use nab::site::{ReaderRefused, SiteContent, SiteRouter};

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
        min_chars: 20_000,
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
    // An entry's own author line: `**@handle** replied` for a reply, and a
    // `**@handle** · date` line starting a post. The heading is `## @…`, so
    // the markers are produced only by an extracted entry, and the line
    // anchors keep post text that merely contains them from passing.
    Check {
        reader: "bluesky",
        url: "https://bsky.app/profile/bsky.app",
        platform: "Bluesky",
        marker: Some("\n**@"),
        min_chars: 200,
        needs_title: false,
    },
    Check {
        reader: "bluesky-post",
        url: "https://bsky.app/profile/bsky.app/post/3l6oveex3ii2l",
        platform: "Bluesky",
        marker: Some("\n**@"),
        min_chars: 200,
        needs_title: false,
    },
    Check {
        reader: "yle",
        url: "https://areena.yle.fi/1-50552121",
        platform: "Yle Areena",
        marker: Some("## Episodes"),
        min_chars: 100,
        needs_title: true,
    },
    Check {
        reader: "svt",
        url: "https://www.svtplay.se/rapport",
        platform: "SVT Play",
        marker: Some("## Episodes"),
        min_chars: 100,
        needs_title: true,
    },
    Check {
        reader: "nrk",
        url: "https://tv.nrk.no/serie/dagsrevyen",
        platform: "NRK TV",
        marker: Some("## Episodes"),
        min_chars: 100,
        needs_title: true,
    },
    Check {
        reader: "nrk-seasons",
        url: "https://tv.nrk.no/serie/skam",
        platform: "NRK TV",
        marker: Some("## Episodes"),
        min_chars: 100,
        needs_title: true,
    },
    Check {
        reader: "yle-seasons",
        url: "https://areena.yle.fi/1-4254834",
        platform: "Yle Areena",
        marker: Some("## Episodes"),
        min_chars: 100,
        needs_title: true,
    },
    Check {
        reader: "yle-arenan",
        url: "https://arenan.yle.fi/1-50552121",
        platform: "Yle Areena",
        marker: Some("## Episodes"),
        min_chars: 100,
        needs_title: true,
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

/// Warnings logged while a probe runs. The router logs why a reader failed
/// and then returns no content, so this is where that cause shows up.
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Captured {
    fn take(&self) -> String {
        String::from_utf8_lossy(&std::mem::take(&mut *self.0.lock().unwrap())).into_owned()
    }
}

/// The router's result for `url`, and the warnings logged while it ran.
async fn route(
    router: &SiteRouter,
    url: &str,
    client: &AcceleratedClient,
    log: Option<&Captured>,
) -> (Routed, String) {
    let Some(log) = log else {
        let outcome = router.try_extract(url, client, None).await;
        let note = "(warnings not captured: another tracing subscriber was already installed)";
        return (outcome, note.to_string());
    };
    log.take();
    let outcome = router.try_extract(url, client, None).await;
    (outcome, log.take())
}

fn silent_empty(log: &str) -> String {
    let cause = if log.trim().is_empty() {
        "nothing was logged"
    } else {
        log.trim()
    };
    format!("no reader returned content (silent empty result). Logged:\n\n{cause}")
}

/// `body` without its fenced code blocks, where literal HTML is legitimate.
fn outside_code_fences(body: &str) -> String {
    let mut in_fence = false;
    let mut prose = String::new();
    for line in body.lines() {
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
        } else if !in_fence {
            prose.push_str(line);
            prose.push('\n');
        }
    }
    prose
}

/// Readers whose host challenges the GitHub runner's network but serves
/// residential ones (checked from a Mac and from Spark, 2026-12-12). On the
/// runner (`CI` set) the reader's own named Cloudflare-challenge error is the
/// expected state: it is printed as `blocked`, never as a pass, and files no
/// report. Any other failure of these readers is still broken, and off the
/// runner a challenge is a finding.
const RUNNER_LIMITED: &[&str] = &["substack"];

/// The Substack reader's error wording (src/site/substack.rs), matched whole.
const SUBSTACK_CHALLENGE: &str =
    "Substack served a Cloudflare browser challenge instead of the post";

/// Whether the router answered `check` with the reader's named challenge on
/// the runner: no content, and the reader's logged warning is its own error.
fn is_runner_challenge(check: &Check, (routed, log): &(Routed, String), on_runner: bool) -> bool {
    on_runner
        && RUNNER_LIMITED.contains(&check.reader)
        && matches!(routed, Ok(None))
        && log.contains(SUBSTACK_CHALLENGE)
}

/// `Some(observation)` when the reader is broken, `None` when it passes.
fn judge(check: &Check, (routed, log): (Routed, String)) -> Option<String> {
    let content = match routed {
        Err(e) => return Some(format!("extract failed: {e:#}")),
        Ok(None) => return Some(silent_empty(&log)),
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
    if check.reader == "github" {
        let prose = outside_code_fences(body);
        if prose.contains("<picture") || prose.contains("<source") {
            return Some(format!("raw HTML left in the markdown:\n\n{shown}"));
        }
    }
    if check.needs_title && title.is_empty() {
        return Some("no title was extracted".to_string());
    }
    None
}

/// A documentation page no site reader handles: it goes through the generic
/// HTML pipeline, and a code block there must keep its lines and spaces
/// (MIK-11333).
struct DocPage {
    name: &'static str,
    url: &'static str,
    /// Each must appear in the markdown, newlines and spaces exactly.
    present: &'static [&'static str],
    /// Heading texts, each the end of an `#` heading line (the Python page
    /// numbers its chapter titles, so the number is not part of the match).
    headings: &'static [&'static str],
    /// The collapsed forms the old converter produced.
    absent: &'static [&'static str],
}

const DOC_PAGES: &[DocPage] = &[
    DocPage {
        name: "html-python-docs",
        url: "https://docs.python.org/3/tutorial/controlflow.html",
        present: &[
            ">>> if x < 0:\n...     x = 0\n...     print('Negative changed to zero')\n",
            "```\n>>> x = int(input(\"Please enter an integer: \"))\n",
        ],
        headings: &["More Control Flow Tools"],
        absent: &["ifx<0", ">>> x=int(", "elifx==0"],
    },
    DocPage {
        name: "html-rust-blog",
        url: "https://blog.rust-lang.org/2024/11/28/Rust-1.83.0/",
        present: &[
            "static S: i32 = 25;\nconst C: &i32 = &S;",
            "\n### New const capabilities\n",
            "\n**References to statics.** So far, const contexts",
        ],
        headings: &["Announcing Rust 1.83.0"],
        absent: &["###New", "capabilities ###", "statics.**So far"],
    },
];

/// `Some(observation)` when the generic conversion of `page` lost its code.
fn judge_doc_page(page: &DocPage, markdown: &str) -> Option<String> {
    let body = format!("\n{}\n", markdown.trim());
    let shown: String = body.chars().take(1500).collect();
    for wanted in page.present {
        if !body.contains(wanted) {
            return Some(format!("{wanted:?} missing from the markdown:\n\n{shown}"));
        }
    }
    for wanted in page.headings {
        let found = body
            .lines()
            .any(|l| l.starts_with('#') && l.trim_end().ends_with(wanted));
        if !found {
            return Some(format!("no heading ends with {wanted:?}:\n\n{shown}"));
        }
    }
    for unwanted in page.absent {
        if body.contains(unwanted) {
            return Some(format!("{unwanted:?} found in the markdown:\n\n{shown}"));
        }
    }
    None
}

/// Whether `err` is the Reddit reader's named refusal (HTTP 401, 403 or 429).
fn is_named_refusal(err: &anyhow::Error) -> bool {
    err.downcast_ref::<ReaderRefused>()
        .is_some_and(|refused| refused.reader() == "reddit")
}

/// Reddit's state as `Ok(state)` when expected, `Err(observation)` when not.
fn judge_reddit((routed, log): (Routed, String)) -> Result<&'static str, String> {
    match routed {
        Err(e) if is_named_refusal(&e) => Ok("blocked, named refusal (expected)"),
        Err(e) => Err(format!("a generic error, not the named refusal: {e:#}")),
        Ok(None) => Err(silent_empty(&log)),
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
fn only_a_named_challenge_on_a_runner_limited_reader_is_expected() {
    let substack = CHECKS.iter().find(|c| c.reader == "substack").unwrap();
    let github = CHECKS.iter().find(|c| c.reader == "github").unwrap();
    let challenge =
        "WARN substack: Substack served a Cloudflare browser challenge instead of the post";
    let named = || (Ok(None), challenge.to_string());
    assert!(is_runner_challenge(substack, &named(), true));
    // Off the runner a challenge is a finding, not the expected state.
    assert!(!is_runner_challenge(substack, &named(), false));
    // Another reader's challenge is a broken reader.
    assert!(!is_runner_challenge(github, &named(), true));
    // A silent empty result, or any other failure, is still broken.
    assert!(!is_runner_challenge(
        substack,
        &(Ok(None), String::new()),
        true
    ));
    assert!(!is_runner_challenge(
        substack,
        &(Err(anyhow::anyhow!("boom")), challenge.to_string()),
        true
    ));
    // Another block (a CAPTCHA page, a login wall) is not the named challenge.
    let captcha = "WARN substack: Substack served a CAPTCHA instead of the post";
    assert!(!is_runner_challenge(
        substack,
        &(Ok(None), captcha.to_string()),
        true
    ));
}

/// The probe's expected-state wording is the production error, not a copy: an
/// interstitial goes through the real router (offline, as prefetched html) and
/// the probe judges what the router actually returned and logged.
#[tokio::test]
async fn the_probe_recognises_the_routers_own_substack_challenge_outcome() {
    let url = "https://astralcodexten.substack.com/p/still-alive";
    let interstitial = r#"<html><head><title>Just a moment...</title></head><body><noscript><div class="h2"><span id="challenge-error-text">Enable JavaScript and cookies to continue</span></div></noscript><script>window._cf_chl_opt={cvId:'3'};</script></body></html>"#;
    let client = AcceleratedClient::new().expect("client");

    // A scoped subscriber, so this does not depend on (or disturb) a global one.
    let log = Captured::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .with_max_level(tracing_subscriber::filter::LevelFilter::WARN)
        .with_ansi(false)
        .finish();
    let _scoped = tracing::subscriber::set_default(subscriber);
    let outcome = SiteRouter::new()
        .try_extract_with_html(url, &client, None, Some(interstitial.as_bytes()))
        .await;
    let logged = log.take();

    let substack = CHECKS.iter().find(|c| c.reader == "substack").unwrap();
    assert!(
        is_runner_challenge(substack, &(outcome, logged.clone()), true),
        "the router's logged warning must be the reader's own error: {logged}"
    );
    assert!(
        logged.contains("--render 'https://astralcodexten.substack.com/p/still-alive'"),
        "{logged}"
    );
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

/// The directory this run writes its reports to: `NAB_READER_REPORT_DIR`
/// (the workflow passes a fresh, job-owned one), or else a new directory
/// under the system temp dir. It must start empty, so no earlier run's files
/// can pass for this run's, and the test never deletes anything in it.
fn fresh_report_dir() -> PathBuf {
    let dir = std::env::var_os("NAB_READER_REPORT_DIR").map_or_else(
        || {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let dir = std::env::temp_dir()
                .join(format!("nab-reader-reports-{}-{nanos}", std::process::id()));
            std::fs::create_dir(&dir).expect("create a new report dir");
            dir
        },
        PathBuf::from,
    );
    std::fs::create_dir_all(&dir).expect("report dir");
    let is_empty = std::fs::read_dir(&dir)
        .expect("read report dir")
        .next()
        .is_none();
    assert!(
        is_empty,
        "report dir {} must be new and empty",
        dir.display()
    );
    println!("reports: {}", dir.display());
    dir
}

/// Write the report for one broken reader as soon as its probe has run.
fn write_report(dir: &Path, reader: &str, url: &str, observed: &str) {
    println!("BROKEN  {reader:<16} {url}");
    let report = format!("Reader: `{reader}`\n\nURL: {url}\n\nObserved:\n\n{observed}\n");
    std::fs::write(dir.join(format!("{reader}.md")), report).expect("write report");
}

#[tokio::test]
#[ignore = "live network: run with --ignored (weekly workflow)"]
async fn every_no_login_reader_reads_its_known_page() {
    let report_dir = fresh_report_dir();

    let log = Captured::default();
    let writer = log.clone();
    let captured = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .with_max_level(tracing_subscriber::filter::LevelFilter::WARN)
        .with_ansi(false)
        .try_init()
        .is_ok();
    // Without capture, reports say so instead of showing an empty log.
    let log = captured.then_some(&log);
    let client = AcceleratedClient::new().expect("client");
    let router = SiteRouter::new();

    let mut broken = Vec::new();
    for check in CHECKS {
        let probe = route(&router, check.url, &client, log).await;
        if is_runner_challenge(check, &probe, std::env::var_os("CI").is_some()) {
            println!(
                "blocked {:<16} {} (named Cloudflare challenge; expected from the runner)",
                check.reader, check.url
            );
            continue;
        }
        match judge(check, probe) {
            None => println!("ok      {:<16} {}", check.reader, check.url),
            Some(observed) => {
                write_report(&report_dir, check.reader, check.url, &observed);
                broken.push(check.reader);
            }
        }
    }
    match judge_reddit(route(&router, REDDIT_URL, &client, log).await) {
        Ok(state) => println!("ok      {:<16} {REDDIT_URL} ({state})", "reddit"),
        Err(observed) => {
            write_report(&report_dir, "reddit", REDDIT_URL, &observed);
            broken.push("reddit");
        }
    }

    for page in DOC_PAGES {
        let observed = match client.fetch_text(page.url).await {
            Ok(html) => {
                let markdown = nab::content::html::html_to_markdown_with_url(&html, Some(page.url));
                judge_doc_page(page, &markdown)
            }
            Err(e) => Some(format!("fetch failed: {e:#}")),
        };
        match observed {
            None => println!("ok      {:<16} {}", page.name, page.url),
            Some(observed) => {
                write_report(&report_dir, page.name, page.url, &observed);
                broken.push(page.name);
            }
        }
    }

    println!("manual checks (login required): {}", MANUAL_ONLY.join(", "));
    // Last: only a run that probed every reader writes this.
    std::fs::write(report_dir.join("complete"), "").expect("write completion record");
    assert!(broken.is_empty(), "broken readers: {}", broken.join(", "));
}
