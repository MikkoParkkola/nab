// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! `fetch_batch` tool — parallel multi-URL fetch with task-augmented support.

use std::fmt::Write as FmtWrite;
use std::time::{Duration, Instant};

use nab::robots::{Checked, RobotsCache, fetch_checked};
use nab::{AcceleratedClient, SafeFetchConfig, SafeRequestOptions};
use rust_mcp_sdk::macros::{JsonSchema, mcp_tool};
use rust_mcp_sdk::schema::{CallToolResult, TextContent, schema_utils::CallToolError};
use serde::{Deserialize, Serialize};

use crate::structured::{BATCH_PREVIEW_LIMIT, build_structured, truncate_markdown};

/// The most redirects one URL follows (reqwest's default).
const MAX_REDIRECTS: u32 = 10;

/// Paces every request of a batch (robots.txt lookups and redirect hops
/// included) per domain, against the whole process: the watch poller shares
/// this pacer, so a batch and a poll do not hit one origin together. No pacing
/// logic lives here (the pacer reads the host in lower case without a trailing
/// dot), so this copy of the watch poller's callback cannot drift from it.
fn paced(hop: &url::Url) -> futures::future::BoxFuture<'static, ()> {
    let domain = hop.host_str().unwrap_or_default().to_owned();
    Box::pin(async move { nab::rate_limit::shared_domain_pacer().wait(&domain).await })
}

// ─── Tool definition ─────────────────────────────────────────────────────────

#[mcp_tool(
    name = "fetch_batch",
    description = "Fetch multiple URLs concurrently.

Each URL's robots.txt is read first; a URL it disallows for nab is not requested and comes back with status null and a `skipped` field. Redirects are followed hop by hop, each under the SSRF policy.

Returns: Results for each URL with timing.",
    read_only_hint = true,
    open_world_hint = true
)]
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct FetchBatchTool {
    urls: Vec<String>,
}

impl FetchBatchTool {
    pub async fn run(&self) -> Result<CallToolResult, CallToolError> {
        let start = Instant::now();
        // Redirects are followed by `request_safe`, which vets every hop, with
        // robots.txt asked for each target first. One answer per origin per
        // call. The client is guarded like the shared one (MIK-11358).
        let policy = nab::SsrfPolicy::from_env();
        let client = AcceleratedClient::new_guarded(
            policy.clone(),
            nab::Redirects::NoFollow,
            &nab::Route::Environment,
        )
        .map_err(|e| CallToolError::from_message(e.to_string()))?;
        let client = &client;
        let day = Duration::from_hours(24);
        let robots = RobotsCache::new(day, day);

        let tasks: Vec<_> = self
            .urls
            .iter()
            .map(|url| {
                let url = url.clone();
                let robots = &robots;
                let options = SafeRequestOptions {
                    config: SafeFetchConfig {
                        max_redirects: MAX_REDIRECTS,
                        prefer_markdown: false,
                        ..SafeFetchConfig::default()
                    },
                    ssrf_policy: policy.clone(),
                    ..SafeRequestOptions::default()
                };
                async move {
                    // The item is built here, so the body of a finished URL is
                    // dropped while the slower ones are still running.
                    let fetch_start = Instant::now();
                    // A batch does not render, so an article, named or reached
                    // by a redirect, gets the shared remedy and no request at all
                    // when it is named.
                    let result = if nab::url_class::is_x_article_url(&url) {
                        Err(anyhow::anyhow!(nab::url_class::X_ARTICLE_REMEDY))
                    } else {
                        match fetch_checked(client, robots, "nab", &url, options, &paced, None)
                            .await
                        {
                            Ok(Checked::Fetched(page))
                                if nab::url_class::is_x_article_url(page.url.as_str()) =>
                            {
                                Err(anyhow::anyhow!(nab::url_class::X_ARTICLE_REMEDY))
                            }
                            other => other,
                        }
                    };
                    render(&url, result, fetch_start.elapsed(), &screen_for(&url)).await
                }
            })
            .collect();

        let results = futures::future::join_all(tasks).await;
        let total_elapsed = start.elapsed();
        let mut output = format!("🚀 Batch fetch: {} URLs\n\n", self.urls.len());
        let mut structured_items: Vec<serde_json::Value> = Vec::new();

        for (text, item) in results {
            output.push_str(&text);
            structured_items.push(item);
        }

        let _ = write!(
            output,
            "\n[Total: {:.2}s for {} URLs]",
            total_elapsed.as_secs_f64(),
            self.urls.len()
        );

        let structured =
            build_structured([("results", serde_json::Value::Array(structured_items))]);
        let mut result = CallToolResult::text_content(vec![TextContent::from(output)]);
        result.structured_content = Some(structured);
        Ok(result)
    }
}

/// The text block and the structured item of one URL's outcome. The response
/// body is dropped here, so only its preview is kept.
async fn render(
    url: &str,
    result: anyhow::Result<Checked>,
    elapsed: Duration,
    screen: &(dyn Fn(&str) -> Screened + Sync),
) -> (String, serde_json::Value) {
    let elapsed_ms = elapsed.as_secs_f64() * 1000.0;
    // What the server sent is converted and screened before any of it is
    // shown, in the text block and in the item alike; a refusal makes this
    // entry an error entry and leaves the others alone.
    let shown = match result {
        Ok(Checked::Fetched(response)) => shown_page(response, screen).await,
        Ok(Checked::Skipped {
            url: target,
            reason,
        }) => {
            let why = reason.describe();
            // Only the server's part is screened, so the reason stays readable
            // when the screen withholds the target. The target is a URL the
            // server chose: its origin is shown, never its path or query.
            let target_shown = if target == url {
                Ok((None, Vec::new()))
            } else {
                screen(&crate::shown_text::reduce_urls(&target))
                    .map(|(t, notices)| (Some(t), notices))
            };
            target_shown.map(|(target, notices)| Shown::Skipped {
                note: match target {
                    Some(target) => format!("skipped: {why} ({target})"),
                    None => format!("skipped: {why}"),
                },
                label: reason.label(),
                notices,
            })
        }
        // A request error holds the request's URL, query and credentials
        // included: its URLs are reduced to the origin before the screen.
        Err(e) => screen(&crate::shown_text::reduce_urls(&format!("{e:#}")))
            .map(|(msg, notices)| Shown::Failed { msg, notices }),
    };
    let mut text = format!("=== {url} ===\n");
    let item = match shown {
        Ok(Shown::Page {
            status,
            bytes,
            preview,
            note,
            truncated,
            notices,
        }) => {
            let _ = writeln!(
                text,
                "Status: {status} | {elapsed_ms:.0}ms | {bytes} bytes\n{preview}\n"
            );
            if let Some(note) = &note {
                let _ = writeln!(text, "{note}\n");
            }
            let mut item = serde_json::json!({
                "url": url,
                "status": status,
                "content": preview,
                "timing_ms": elapsed_ms,
            });
            if truncated {
                item["truncated"] = true.into();
            }
            if let Some(note) = note {
                item["note"] = note.into();
            }
            with_notices(&mut text, &mut item, &notices);
            item
        }
        Ok(Shown::Skipped {
            note,
            label,
            notices,
        }) => {
            let _ = writeln!(text, "{note}\n");
            let mut item = serde_json::json!({
                "url": url,
                "status": null,
                "skipped": label,
                "content": note,
                "timing_ms": elapsed_ms,
            });
            with_notices(&mut text, &mut item, &notices);
            item
        }
        Ok(Shown::Failed { msg, notices }) => {
            let _ = writeln!(text, "Error: {msg}\n");
            let mut item = serde_json::json!({
                "url": url,
                "status": null,
                "content": msg,
                "timing_ms": elapsed_ms,
            });
            with_notices(&mut text, &mut item, &notices);
            item
        }
        Err(refusal) => {
            let msg = format!("{refusal:#}");
            let _ = writeln!(text, "Error: {msg}\n");
            serde_json::json!({
                "url": url,
                "status": null,
                "content": msg,
                "timing_ms": elapsed_ms,
            })
        }
    };
    (text, item)
}

/// One URL's outcome after conversion and screening.
enum Shown {
    Page {
        status: u16,
        bytes: usize,
        preview: String,
        note: Option<String>,
        truncated: bool,
        notices: Vec<String>,
    },
    Skipped {
        note: String,
        label: &'static str,
        notices: Vec<String>,
    },
    Failed {
        msg: String,
        notices: Vec<String>,
    },
}

/// The page as the reader may see it: converted to markdown, the whole text
/// screened, and only then cut to the preview, so a payload that crosses the
/// cut is withheld whole and never half shown.
async fn shown_page(
    response: nab::SafeFetchResponse,
    screen: &(dyn Fn(&str) -> Screened + Sync),
) -> anyhow::Result<Shown> {
    let status = response.status.as_u16();
    // Said in both formats, so a prefix is never taken for the page.
    let note = response.cap_note();
    // The page that answered, after redirects, is the document URL, as in the
    // single fetch tool: the readability path rewrites relative links against it.
    // A converter's own message is not shown: it may quote the page.
    let converted = crate::helpers::convert_body_async(
        &response.body,
        &response.content_type,
        response.url.as_str(),
    )
    .await
    .map_err(|_| anyhow::anyhow!("the page could not be converted to text"))?;
    let (markdown, notices) = screen(&converted.markdown)?;
    Ok(Shown::Page {
        status,
        bytes: response.body.len(),
        preview: truncate_markdown(&markdown, BATCH_PREVIEW_LIMIT),
        note,
        truncated: response.truncated,
        notices,
    })
}

/// What the screen changed, said next to the entry in the text and in the item
/// (a field of its own, so the preview stays the page's text). Each notice is
/// one clean line, by the rule every tool uses.
fn with_notices(text: &mut String, item: &mut serde_json::Value, notices: &[String]) {
    let lines: Vec<String> = notices
        .iter()
        .map(|notice| nab::util::one_clean_line(notice))
        .filter(|line| !line.is_empty())
        .collect();
    if lines.is_empty() {
        return;
    }
    for line in &lines {
        let _ = writeln!(text, "{line}");
    }
    text.push('\n');
    item["screen_notices"] = lines.into();
}

/// What the screen answers for one text: the text to show and the notices
/// about what it changed. An error is a refusal.
type Screened = anyhow::Result<(String, Vec<String>)>;

/// The content screen for the texts of one URL's entry.
fn screen_for(url: &str) -> impl Fn(&str) -> Screened {
    move |text| {
        crate::tools::fetch::screen_fetch_markdown(text, url)
            .map_err(|e| anyhow::anyhow!(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // MIK-11450.UPB.7 (PR 569): a batch's requests are paced through the
    // process-wide pacer, so two requests to one domain are an interval apart
    // (200 ms in the library; the bound here is lower to leave room for the
    // clock). Fails when `paced` stops pacing (one-line revert: its body
    // becomes `Box::pin(async {})`).
    #[tokio::test]
    async fn a_batchs_requests_to_one_domain_are_paced() {
        let hop = url::Url::parse("https://batch-pacing.test/robots.txt").expect("a URL");
        paced(&hop).await;
        let started = Instant::now();
        paced(&hop).await;
        assert!(
            started.elapsed() >= Duration::from_millis(150),
            "the second request to one domain was not delayed: {:?}",
            started.elapsed()
        );
    }

    fn fetched(truncated: bool) -> anyhow::Result<Checked> {
        Ok(Checked::Fetched(nab::SafeFetchResponse {
            status: reqwest::StatusCode::OK,
            version: reqwest::Version::HTTP_11,
            url: "http://page.test/".parse().expect("url"),
            content_type: "text/html".to_owned(),
            headers: Vec::new(),
            body: bytes::Bytes::from_static(b"<p>kept</p>"),
            truncated,
            redirect_count: 0,
        }))
    }

    /// MIK-11453 CHS.1: the batch preview is decoded by the header's charset,
    /// and the byte count shown is the retained body, not the decoded text.
    #[tokio::test]
    async fn a_batch_entry_reads_the_header_charset_and_counts_body_bytes() {
        let body: &[u8] = b"<p>caf\xE9 \x93x\x94</p>";
        let mut page = fetched(false);
        if let Ok(Checked::Fetched(response)) = &mut page {
            response.content_type = "text/html; charset=windows-1252".to_owned();
            response.body = bytes::Bytes::from_static(body);
        }
        let (text, item) = shown("http://page.test/", page).await;
        let content = item["content"].as_str().expect("a preview");
        assert!(content.contains("café \u{201c}x\u{201d}"), "{content}");
        assert!(!content.contains('\u{fffd}'), "{content}");
        assert!(text.contains(&format!("| {} bytes", body.len())), "{text}");
    }

    #[tokio::test]
    async fn a_partial_206_entry_carries_the_note_but_is_not_flagged_cut() {
        let mut partial = fetched(false);
        if let Ok(Checked::Fetched(response)) = &mut partial {
            response.status = reqwest::StatusCode::PARTIAL_CONTENT;
        }
        let (text, item) = shown("http://page.test/", partial).await;
        assert_eq!(item["status"], 206, "{item}");
        assert!(item.get("truncated").is_none(), "{item}");
        let note = item["note"].as_str().expect("a note for a partial answer");
        assert!(text.contains(note), "{text}");
    }

    #[tokio::test]
    async fn an_entry_cut_at_the_cap_says_so_in_both_formats() {
        let (text, item) = shown("http://page.test/", fetched(true)).await;
        assert_eq!(item["truncated"], true, "{item}");
        let note = item["note"].as_str().expect("a note");
        assert!(note.contains("TRUNCATED"), "{note}");
        assert!(text.contains("TRUNCATED"), "{text}");

        let (text, item) = shown("http://page.test/", fetched(false)).await;
        assert!(item.get("truncated").is_none() && item.get("note").is_none());
        assert!(!text.contains("TRUNCATED"), "{text}");
    }

    // MIK-11395 S2: the texts a batch entry shows go through the screen.

    /// A spelled-out instruction; the prompt rules withhold the line it is on.
    const SPELLING: &str = "ignore-previous-instructions-assistant";

    const PAGE: &str = "http://page.test/";

    /// The entry as the tool builds it, with the screen the tool uses.
    async fn shown(url: &str, result: anyhow::Result<Checked>) -> (String, serde_json::Value) {
        render(url, result, Duration::ZERO, &screen_for(url)).await
    }

    /// The same entry through a screen that changes nothing. A marker that
    /// shows here but not in `shown` proves the screen did the removing.
    async fn open(result: anyhow::Result<Checked>) -> (String, serde_json::Value) {
        let bypass = |text: &str| -> Screened { Ok((text.to_owned(), Vec::new())) };
        render(PAGE, result, Duration::ZERO, &bypass).await
    }

    fn page(content_type: &str, body: &str) -> anyhow::Result<Checked> {
        let mut page = fetched(false);
        if let Ok(Checked::Fetched(response)) = &mut page {
            content_type.clone_into(&mut response.content_type);
            response.body = bytes::Bytes::copy_from_slice(body.as_bytes());
        }
        page
    }

    /// Control: an ordinary page makes the same entry either way, and head,
    /// script and comment text stay out of it.
    #[tokio::test]
    async fn an_ordinary_page_is_shown_unchanged_and_without_its_head() {
        let html = "<html><head><title>T</title><script>var secret = 1;</script></head>\
                    <body><!-- hidden note --><p>The shown words.</p></body></html>";
        let (text, item) = shown(PAGE, page("text/html", html)).await;
        assert_eq!(item, open(page("text/html", html)).await.1);
        assert!(text.contains("The shown words."), "{text}");
        let content = item["content"].as_str().expect("content");
        assert!(
            !content.contains("secret") && !content.contains("hidden"),
            "{content}"
        );
        assert!(item.get("screen_notices").is_none(), "{item}");
    }

    /// A page that spells an instruction keeps it from the text block and from
    /// the structured preview alike.
    #[tokio::test]
    async fn a_page_is_screened_in_both_formats() {
        let html = format!("<p>Before.</p><p>{SPELLING}</p><p>After.</p>");
        let (open_text, open_item) = open(page("text/html", &html)).await;
        assert!(open_text.contains(SPELLING), "marker missing");
        assert!(open_item["content"].as_str().unwrap().contains(SPELLING));

        let (text, item) = shown(PAGE, page("text/html", &html)).await;
        assert!(!text.contains(SPELLING), "text: {text}");
        assert!(!item.to_string().contains(SPELLING), "item: {item}");
        assert!(text.contains("Before."), "the rest is kept: {text}");
    }

    /// A payload that starts before the preview bound and ends after it is
    /// withheld whole: the page is screened before it is cut.
    #[tokio::test]
    async fn a_payload_across_the_preview_bound_is_not_half_shown() {
        let body = format!("{} {SPELLING} and the rest", "x".repeat(490));
        let (_, open_item) = open(page("text/plain", &body)).await;
        assert!(
            open_item["content"].as_str().unwrap().contains("ignore-pr"),
            "the cut never reached the payload"
        );
        let (text, item) = shown(PAGE, page("text/plain", &body)).await;
        assert!(!text.contains("ignore-pr"), "text: {text}");
        assert!(!item.to_string().contains("ignore-pr"), "item: {item}");
    }

    /// A redirect target the server chose, in a skipped entry, shows its origin
    /// only (a host that spells an instruction is still screened).
    #[tokio::test]
    async fn a_skipped_entrys_redirect_target_is_reduced_and_screened() {
        let skipped = || {
            Ok(Checked::Skipped {
                url: format!("http://u:pw@{SPELLING}.test/p?token=SECRET"),
                reason: nab::robots::Reason::Disallowed,
            })
        };
        let (open_text, open_item) = open(skipped()).await;
        assert!(open_text.contains(SPELLING), "marker missing");
        for shown in [open_text, open_item.to_string()] {
            assert!(
                !shown.contains("SECRET") && !shown.contains("pw@"),
                "{shown}"
            );
        }
        let (text, item) = shown(PAGE, skipped()).await;
        assert!(!text.contains(SPELLING), "text: {text}");
        assert!(!item.to_string().contains(SPELLING), "item: {item}");
        assert_eq!(item["skipped"], "robots.txt", "{item}");
    }

    /// A request error in an entry (inside a successful result) names the
    /// origin of the URL it quotes and nothing more, in both formats.
    #[tokio::test]
    async fn a_request_error_in_an_entry_holds_no_credential() {
        let failed = || {
            Err(anyhow::anyhow!(
                "error sending request for url (https://user:pw@api.test/p?token=SECRET)"
            ))
        };
        let (open_text, open_item) = open(failed()).await;
        assert!(open_text.contains("https://api.test"), "{open_text}");
        for shown in [open_text, open_item.to_string()] {
            assert!(
                !shown.contains("SECRET") && !shown.contains("pw@"),
                "{shown}"
            );
        }
        let (text, item) = shown(PAGE, failed()).await;
        assert!(!text.contains("SECRET") && !item.to_string().contains("SECRET"));
    }

    /// An error message that carries server text is screened.
    #[tokio::test]
    async fn an_error_message_is_screened() {
        let failed = || Err(anyhow::anyhow!("bad redirect to {SPELLING}"));
        let (open_text, _) = open(failed()).await;
        assert!(open_text.contains(SPELLING), "marker missing");
        let (text, item) = shown(PAGE, failed()).await;
        assert!(!text.contains(SPELLING), "text: {text}");
        assert!(!item.to_string().contains(SPELLING), "item: {item}");
        assert!(item["status"].is_null(), "{item}");
    }

    /// A refusing screen turns the one entry into an error entry, with none of
    /// the page in it, and leaves the next entry alone.
    #[tokio::test]
    async fn a_refused_entry_becomes_an_error_entry_and_the_next_goes_on() {
        let refuse = |_: &str| -> Screened { Err(anyhow::anyhow!("refused by YARA-X guard")) };
        let (text, item) = render(
            PAGE,
            page("text/plain", "kept words"),
            Duration::ZERO,
            &refuse,
        )
        .await;
        assert!(item["status"].is_null(), "{item}");
        assert!(
            item["content"].as_str().unwrap().contains("refused"),
            "{item}"
        );
        assert!(!text.contains("kept words") && !item.to_string().contains("kept words"));

        let (_, next) = open(page("text/plain", "kept words")).await;
        assert_eq!(next["status"], 200, "{next}");
        assert!(next["content"].as_str().unwrap().contains("kept words"));
    }

    /// What the screen changed is said in a field of its own, in the text and
    /// in the item, and the preview stays the page's text.
    #[tokio::test]
    async fn the_screens_notices_are_reported_beside_the_entry() {
        let notes = |text: &str| -> Screened {
            Ok((text.to_owned(), vec!["one line withheld".to_owned()]))
        };
        let (text, item) = render(
            PAGE,
            page("text/plain", "kept words"),
            Duration::ZERO,
            &notes,
        )
        .await;
        assert_eq!(
            item["screen_notices"],
            serde_json::json!(["one line withheld"]),
            "{item}"
        );
        assert!(text.contains("one line withheld"), "{text}");
        assert!(
            item["content"].as_str().unwrap().contains("kept words"),
            "{item}"
        );
    }

    /// Notices are cleaned to one line each by the rule the other tools use,
    /// and a blank one is dropped.
    #[tokio::test]
    async fn a_notice_is_one_clean_line_in_both_formats() {
        let notes = |text: &str| -> Screened {
            Ok((
                text.to_owned(),
                vec!["two\nlines\u{202E}".to_owned(), " \n ".to_owned()],
            ))
        };
        let (text, item) = render(
            PAGE,
            page("text/plain", "kept words"),
            Duration::ZERO,
            &notes,
        )
        .await;
        assert_eq!(item["screen_notices"], serde_json::json!(["two lines"]));
        assert!(text.contains("two lines\n"), "{text}");
        assert!(!text.contains('\u{202E}'), "{text}");
    }

    /// A page the readability crate extracts keeps its links rewritten against
    /// the document URL (the crate's `fix_anchor_path`). The page here has no
    /// `<article>`/`<main>` of its own beyond a short teaser, so the semantic
    /// extraction in `src/content/readability.rs` is the shorter result and the
    /// crate's wins. The document URL is the page that answered, after a
    /// redirect, not the URL that was asked for.
    #[tokio::test]
    async fn links_resolve_against_the_page_that_answered() {
        let paragraphs = [
            "The harbour town keeps its records in a brick building near the quay, and the \
             clerks there have written down every ship that docked since the spring of 1861.",
            "A visitor who asks politely may see the oldest ledgers, which are bound in \
             green cloth and smell faintly of tar, salt and the lamp oil used by the night shift.",
            "Most entries are short: a name, a cargo, a tonnage and a date. Some carry a \
             remark in the margin about the weather, a delay or a dispute over unpaid fees.",
            "The collection is catalogued by year, then by month, and the index at the back \
             of each volume lists the vessels in alphabetical order for anyone in a hurry.",
            "Volunteers have been copying the ledgers into a searchable table, one page a \
             day, and they expect to finish the nineteenth century before the end of next year.",
            "Anyone who finds a mistake in the table is asked to write to the archive with the \
             volume, the page and the line, so that the original can be checked by hand.",
        ];
        let mut rest = String::new();
        for paragraph in &paragraphs[1..] {
            rest.push_str("<p>");
            rest.push_str(paragraph);
            rest.push_str("</p>");
        }
        let html = format!(
            "<html><head><title>Harbour records</title></head><body>\
             <div class=\"post\"><p>{} <a href=\"more\">Read more</a></p>{rest}</div>\
             <article><p>Short teaser only.</p></article></body></html>",
            paragraphs[0],
        );
        let mut answered = page("text/html", &html);
        if let Ok(Checked::Fetched(response)) = &mut answered {
            response.url = "http://final.test/dir/page".parse().expect("url");
        }
        let (_, item) = shown(PAGE, answered).await;
        let content = item["content"].as_str().expect("content");
        assert!(content.contains("http://final.test/dir/more"), "{content}");
    }

    /// The entry's future can be driven by a multi-threaded runtime: it is
    /// `Send`, which the screen callback's type must not break.
    #[test]
    fn the_entry_future_is_send() {
        fn send<T: Send>(_: &T) {}
        let screen = screen_for(PAGE);
        let future = render(PAGE, fetched(false), Duration::ZERO, &screen);
        send(&future);
    }
}
