//! `nab context URL1 URL2 ...` — fetch multiple URLs in parallel and produce
//! a combined markdown document optimised for LLM context windows.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use nab::content::ContentRouter;
use nab::rate_limit::DomainRateLimiter;
use nab::site::SiteRouter;

use super::fetch::{build_client, non_empty};

/// Maximum concurrent in-flight requests.
const DEFAULT_CONCURRENCY: usize = 10;

/// Minimum delay between requests to the same domain (milliseconds).
const DOMAIN_DELAY_MS: u64 = 200;

/// Result of fetching a single source URL.
struct FetchedSource {
    /// The URL that was fetched.
    url: String,
    /// Human-readable title extracted from the page (falls back to URL).
    title: String,
    /// Converted markdown body, possibly truncated.
    body: String,
    /// Whether the fetch succeeded.
    ok: bool,
    /// The conversion's notes about the page (a lookalike link): printed on
    /// stderr beside the source's number, never in the document.
    notices: Vec<String>,
}

/// Fetch multiple URLs in parallel and print combined markdown to stdout.
///
/// Each URL is fetched concurrently (up to `DEFAULT_CONCURRENCY` at a time).
/// Results are emitted in the **original argument order** regardless of which
/// responses arrive first, so the output is stable and deterministic.
pub async fn cmd_context(urls: &[String], cookies: &str, max_tokens: usize) -> Result<()> {
    anyhow::ensure!(!urls.is_empty(), "at least one URL is required");

    let total_start = Instant::now();
    let n = urls.len();

    diag!("Fetching {n} URL(s) …");

    let semaphore = Arc::new(Semaphore::new(DEFAULT_CONCURRENCY));
    let limiter = Arc::new(DomainRateLimiter::new(Duration::from_millis(
        DOMAIN_DELAY_MS,
    )));
    let cookies_owned = cookies.to_owned();
    let char_budget = budget_per_source(max_tokens, n);

    // Spawn all tasks; collect results in order via indexed slots.
    let mut set: JoinSet<(usize, FetchedSource)> = JoinSet::new();

    for (idx, url) in urls.iter().enumerate() {
        let url = url.clone();
        let sem = semaphore.clone();
        let lim = limiter.clone();
        let cookies = cookies_owned.clone();

        set.spawn(async move {
            let _permit = sem.acquire().await.expect("semaphore closed");

            // Per-domain rate limiting.
            let domain = super::extract_domain(&url);
            lim.wait(&domain).await;

            let source = fetch_one(&url, &cookies, char_budget).await;
            (idx, source)
        });
    }

    // Collect into a fixed-size vec so we can re-sort by index.
    let mut ordered: Vec<Option<FetchedSource>> = (0..n).map(|_| None).collect();
    let mut completed = 0usize;
    while let Some(res) = set.join_next().await {
        completed += 1;
        match res {
            Ok((idx, source)) => {
                let status = if source.ok { "ok" } else { "err" };
                diag!("  [{completed}/{n}] {status}: {}", source.url);
                ordered[idx] = Some(source);
            }
            Err(e) => diag!(
                "  [{completed}/{n}] panic: {}",
                super::cli_error::shown_error_text(&e)
            ),
        }
    }

    let elapsed = total_start.elapsed();
    emit_combined_markdown(ordered, n, elapsed);

    diag!("Done in {:.2}s", elapsed.as_secs_f64());

    Ok(())
}

// ── helpers ──────────────────────────────────────────────────────────────────

/// Compute a per-source character budget from the total token budget.
///
/// A conservative LLM token ≈ 4 chars; we divide evenly across sources.
fn budget_per_source(max_tokens: usize, n_sources: usize) -> usize {
    let total_chars = max_tokens.saturating_mul(4);
    total_chars / n_sources.max(1)
}

/// A source's page text and title as they may be printed: both are the
/// server's, so both go through the content screen (a refusal fails the
/// source, which is then printed as an error).
fn screened_page(url: &str, title: &str, body: &str) -> Result<(String, String)> {
    let body = nab::security::guard_fetch_output(body, "cli_context", url)?;
    let title = if title == url {
        title.to_owned()
    } else {
        nab::security::guard_fetch_output(title, "cli_context_title", url)?
    };
    Ok((title, body))
}

/// The text that stands for a source that failed: the error, as the terminal
/// may show it (a failed request's error names the URL it went to).
fn failed_source_body(error: &anyhow::Error) -> String {
    let error = super::cli_error::shown_error_text(&format!("{error:#}"));
    format!("*Error fetching this source: {error}*")
}

/// Fetch a single URL, convert to markdown, and apply the character budget.
async fn fetch_one(url: &str, cookies: &str, char_budget: usize) -> FetchedSource {
    let fetched = fetch_one_inner(url, cookies)
        .await
        .and_then(|(title, body, notices)| {
            let (title, body) = screened_page(url, &title, &body)?;
            Ok((title, body, notices))
        });
    match fetched {
        Ok((title, body, notices)) => {
            let truncated = truncate_to_budget(body, char_budget);
            FetchedSource {
                url: url.to_owned(),
                title,
                body: truncated,
                ok: true,
                notices,
            }
        }
        Err(e) => FetchedSource {
            url: url.to_owned(),
            title: url.to_owned(),
            body: failed_source_body(&e),
            ok: false,
            notices: Vec::new(),
        },
    }
}

/// Refuses a first URL whose host is a denied IP literal, with the message the
/// checked send gives. A literal needs no name lookup, so this does not block.
fn refuse_denied_literal(url: &str, policy: &nab::SsrfPolicy) -> Result<()> {
    let parsed = url::Url::parse(url).map_err(|e| anyhow::anyhow!("Invalid URL: {e}"))?;
    let literal = match parsed.host() {
        Some(url::Host::Ipv4(ip)) => std::net::IpAddr::V4(ip),
        Some(url::Host::Ipv6(ip)) => std::net::IpAddr::V6(ip),
        _ => return Ok(()),
    };
    nab::validate_ip_with_policy(literal, policy)?;
    Ok(())
}

/// Inner fetch: try site rule providers first, then fall back to generic HTML.
///
/// Returns `(title, markdown_body, notices)`: the notices are the conversion's
/// notes about the page (none from a site rule provider).
async fn fetch_one_inner(url: &str, cookies: &str) -> Result<(String, String, Vec<String>)> {
    // An X Article is filled in by the logged-in page: fail with the remedy
    // rather than fold its thin logged-out shell into the context.
    super::refuse_article_landing(url, url)?;
    // Every connection and redirect hop of this client is guarded. A site rule
    // can send the URL it matched, and the guarded client does not vet an IP
    // literal that is the first URL, so a denied literal is refused here, before
    // any provider runs. A name is vetted when the client connects and by the
    // send on the generic path below. A literal needs no lookup, so this never
    // blocks (MIK-11415). The opt-out is the environment's, as for `nab fetch`.
    let policy = nab::SsrfPolicy::from_env();
    let client = build_client(false, None, false, &policy)?;
    refuse_denied_literal(url, &policy)?;

    let cookie_header = super::resolve_cookie_header(cookies, url);

    let cookie_opt = non_empty(&cookie_header);

    // Try site rule providers first (Wikipedia, YouTube, Twitter, etc.).
    // Browser-engine rules are routing directives, so they intentionally skip
    // API providers and fall through to the generic HTTP conversion path.
    let force_browser_engine = nab::site::rules::engine_for_url(url)
        .is_some_and(nab::site::rules::config::RuleEngine::is_browser);
    if !force_browser_engine {
        let site_router = SiteRouter::new();
        if let Some(content) = site_router.try_extract(url, &client, cookie_opt).await? {
            let title = content
                .metadata
                .title
                .clone()
                .or_else(|| extract_title_from_markdown(&content.markdown))
                .unwrap_or_else(|| url.to_owned());
            return Ok((title, content.markdown, Vec::new()));
        }
    }

    // No rule matched — fall back to generic HTTP fetch + content conversion,
    // through the checked request path (hop policy, redirect and size limits).
    let response = super::get_checked(
        &client,
        url,
        super::resolve_browser_name(cookies)
            .filter(|_| !cookie_header.is_empty())
            .as_deref(),
    )
    .await?;
    // A link that only redirects to an X Article is the empty shell too.
    super::refuse_article_landing(url, response.url.as_str())?;
    // The note is for the person at the terminal: stderr, never the markdown
    // that goes on to a model or a file.
    if let Some(note) = response.cap_note() {
        diag!("⚠️  {url}: {note}");
    }
    let content_type = if response.content_type.is_empty() {
        "text/html".to_owned()
    } else {
        response.content_type.clone()
    };

    let bytes = response.body;

    let content_router = ContentRouter::new();
    let fetch_url = url.to_owned();
    let ct = content_type.clone();

    let result = tokio::task::spawn_blocking(move || {
        content_router.convert_with_url(&bytes, &ct, Some(&fetch_url))
    })
    .await??;

    let title = extract_title_from_markdown(&result.markdown).unwrap_or_else(|| url.to_owned());

    Ok((title, result.markdown, result.notices))
}

/// Truncate markdown at the character budget, keeping whole lines.
fn truncate_to_budget(body: String, budget: usize) -> String {
    if budget == 0 || body.len() <= budget {
        return body;
    }

    // Walk backwards from `budget` to the previous newline for a clean cut.
    let safe_budget = body.floor_char_boundary(budget);
    let cut = body[..safe_budget]
        .rfind('\n')
        .map_or(safe_budget, |pos| pos + 1);

    let mut out = body[..cut].to_owned();
    out.push_str("\n\n*[content truncated for context budget]*");
    out
}

/// Extract the first heading or `<title>`-level line from markdown.
fn extract_title_from_markdown(md: &str) -> Option<String> {
    md.lines()
        .find(|l| l.starts_with("# "))
        .map(|l| l.trim_start_matches('#').trim().to_owned())
}

/// Write the combined markdown document to stdout.
fn emit_combined_markdown(
    sources: Vec<Option<FetchedSource>>,
    n: usize,
    elapsed: std::time::Duration,
) {
    outln!("# Context: {n} source{}", if n == 1 { "" } else { "s" });
    outln!();
    outln!(
        "*Assembled in {:.2}s from {n} URL{}*",
        elapsed.as_secs_f64(),
        if n == 1 { "" } else { "s" }
    );

    for (i, slot) in sources.into_iter().enumerate() {
        outln!("\n---\n");
        let source_num = i + 1;

        let Some(src) = slot else {
            outln!("## Source {source_num}: (unavailable)");
            outln!();
            outln!("*This source could not be retrieved.*");
            continue;
        };

        let status = if src.ok { "" } else { " [ERROR]" };
        let label = if src.title == src.url {
            src.url.clone()
        } else {
            format!("{} ({})", src.title, src.url)
        };

        outln!("## Source {source_num}{status}: {label}");
        outln!();
        outln!("{}", src.body);
        // The page's own notes go to stderr under the number the document
        // gives this source, never into the document (MIK-11459).
        for line in super::labelled_notice_lines(&format!("source {source_num}"), &src.notices) {
            diag!("{line}");
        }
    }
}

// ── tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_article_source_fails_with_the_remedy_before_any_request() {
        for url in [
            "https://x.com/i/article/1234567890",
            "https://twitter.com/i/article/1",
            "https://mobile.twitter.com/i/article/3",
        ] {
            let err = fetch_one_inner(url, "none").await.unwrap_err().to_string();
            assert_eq!(err, nab::url_class::X_ARTICLE_REMEDY, "{url}");
        }
    }

    #[tokio::test]
    async fn an_article_source_is_reported_as_failed_not_as_content() {
        let src = fetch_one("https://x.com/i/article/9", "none", 1000).await;
        assert!(!src.ok, "{}", src.body);
        assert!(
            src.body.contains("X Articles are filled in"),
            "{}",
            src.body
        );
    }

    // ── budget_per_source ────────────────────────────────────────────────────

    /// MIK-11395 S6b: a failed source's error shows a URL it names as its
    /// origin; the chain of the error stays.
    #[test]
    fn a_failed_source_body_shows_the_origin_of_a_url_in_its_error() {
        let error = anyhow::anyhow!(
            "error sending request for url (https://h.test/p/SECRET-S6B?token=SECRET-S6B)"
        )
        .context("fetch failed");
        let body = failed_source_body(&error);
        assert!(!body.contains("SECRET-S6B"), "{body}");
        assert!(body.contains("https://h.test"), "{body}");
        assert!(
            body.starts_with("*Error fetching this source: fetch failed: "),
            "{body}"
        );
    }

    #[test]
    fn budget_per_source_divides_evenly_across_sources() {
        // GIVEN: 8000 tokens, 4 sources
        // WHEN: compute per-source budget
        // THEN: each gets (8000 * 4) / 4 = 8000 chars
        assert_eq!(budget_per_source(8_000, 4), 8_000);
    }

    #[test]
    fn budget_per_source_single_source_gets_full_budget() {
        assert_eq!(budget_per_source(8_000, 1), 32_000);
    }

    #[test]
    fn budget_per_source_zero_sources_avoids_division_by_zero() {
        let result = budget_per_source(8_000, 0);
        assert_eq!(
            result, 32_000,
            "zero sources treated as 1 to avoid div-by-zero"
        );
    }

    #[test]
    fn budget_per_source_zero_max_tokens_returns_zero() {
        assert_eq!(budget_per_source(0, 4), 0);
    }

    // ── truncate_to_budget ───────────────────────────────────────────────────

    #[test]
    fn truncate_to_budget_short_body_unchanged() {
        // GIVEN: body shorter than budget
        let body = "short".to_owned();
        // WHEN: truncate with large budget
        let result = truncate_to_budget(body.clone(), 1_000);
        // THEN: body unchanged
        assert_eq!(result, body);
    }

    #[test]
    fn truncate_to_budget_zero_budget_passes_through() {
        let body = "x".repeat(100_000);
        let result = truncate_to_budget(body.clone(), 0);
        assert_eq!(result, body, "budget=0 means unlimited");
    }

    #[test]
    fn truncate_to_budget_appends_notice_when_truncated() {
        // GIVEN: body longer than budget
        let body = "line one\nline two\nline three\n".to_owned();
        // WHEN: truncate at 15 chars (after "line one\nline t")
        let result = truncate_to_budget(body, 15);
        // THEN: truncation notice appended
        assert!(
            result.contains("[content truncated"),
            "should contain truncation notice, got: {result}"
        );
    }

    #[test]
    fn truncate_to_budget_cuts_at_newline_boundary() {
        // GIVEN: body with clear line boundaries
        let body = "aaaa\nbbbb\ncccc\n".to_owned();
        // WHEN: budget is 8 (halfway through second word)
        let result = truncate_to_budget(body, 8);
        // THEN: cut happens at newline after "aaaa", not mid-word
        assert!(result.starts_with("aaaa\n"), "should cut at line boundary");
        assert!(!result.contains("bbbb"), "should not include next line");
    }

    // ── extract_title_from_markdown ──────────────────────────────────────────

    #[test]
    fn extract_title_finds_h1_heading() {
        let md = "# My Page Title\n\nSome paragraph text.";
        assert_eq!(
            extract_title_from_markdown(md),
            Some("My Page Title".to_owned())
        );
    }

    #[test]
    fn extract_title_ignores_h2_and_lower() {
        let md = "## Subtitle\n\nNo h1 here.";
        assert_eq!(extract_title_from_markdown(md), None);
    }

    #[test]
    fn extract_title_returns_none_for_empty_markdown() {
        assert_eq!(extract_title_from_markdown(""), None);
    }

    #[test]
    fn extract_title_strips_leading_hashes_and_whitespace() {
        let md = "#   Padded Title  \n\nBody.";
        // Note: trim() handles both leading (after #) and trailing spaces
        assert_eq!(
            extract_title_from_markdown(md),
            Some("Padded Title".to_owned())
        );
    }

    // ── cmd_context error handling ────────────────────────────────────────────

    #[tokio::test]
    async fn cmd_context_empty_urls_returns_error() {
        // GIVEN: no URLs provided
        // WHEN: cmd_context called with empty slice
        // THEN: returns an error immediately
        let result = cmd_context(&[], "none", 8_000).await;
        assert!(result.is_err(), "empty URL list should be an error");
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("at least one URL"),
            "error message should be descriptive, got: {msg}"
        );
    }

    // ── SSRF (MIK-11358) ─────────────────────────────────────────────────────

    async fn untouched(listener: &tokio::net::TcpListener) -> bool {
        tokio::time::timeout(std::time::Duration::from_millis(300), listener.accept())
            .await
            .is_err()
    }

    #[tokio::test]
    async fn a_context_source_on_loopback_is_refused_and_never_reached() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let source = fetch_one(&format!("http://{addr}/"), "none", 10_000).await;
        assert!(!source.ok, "{}", source.body);
        assert!(source.body.contains("denied range"), "{}", source.body);
        assert!(untouched(&listener).await, "the target was reached");
    }

    #[tokio::test]
    async fn a_context_source_on_the_metadata_address_is_refused() {
        let source = fetch_one("http://169.254.169.254/latest/meta-data/", "none", 10_000).await;
        assert!(!source.ok, "{}", source.body);
        assert!(source.body.contains("denied range"), "{}", source.body);
    }
}
