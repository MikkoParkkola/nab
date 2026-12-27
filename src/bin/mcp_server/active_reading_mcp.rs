// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MCP-specific glue that connects [`ActiveReader`] to the live MCP runtime.
//!
//! [`McpLlmSampler`] implements [`LlmSampler`] by sending `sampling/createMessage`
//! requests through the connected MCP client via the `sampling` helper.
//!
//! [`NabUrlFetcher`] implements [`UrlFetcher`] by delegating to the checked
//! request path ([`nab::AcceleratedClient::request_safe`]), under one time
//! budget for the whole fetch.
//!
//! Both types live here (in the binary crate) so they can reference the
//! `sampling` module without causing circular-dependency issues in the library.

use std::sync::Arc;

use async_trait::async_trait;
use nab::AcceleratedClient;
use nab::analyze::active_reading::{
    ActiveReadingError, LlmSampler, Reference, ReferenceKind, Result, UrlFetcher,
};
use rust_mcp_sdk::McpServer;
use serde::Deserialize;
use tracing::debug;

// ─── McpLlmSampler ───────────────────────────────────────────────────────────

/// [`LlmSampler`] implementation that calls the MCP client via sampling.
pub struct McpLlmSampler {
    runtime: Arc<dyn McpServer>,
}

impl McpLlmSampler {
    /// Create a new sampler backed by `runtime`.
    pub fn new(runtime: Arc<dyn McpServer>) -> Self {
        Self { runtime }
    }
}

#[async_trait]
impl LlmSampler for McpLlmSampler {
    async fn identify_references(
        &self,
        chunk: &str,
        segment_offset: usize,
    ) -> Result<Vec<Reference>> {
        // The chunk is screened before it leaves; a refused chunk is an error
        // and the reader skips it.
        let prompt = identify_prompt(chunk, &screen_text)
            .map_err(|e| ActiveReadingError::SamplingFailed(e.to_string()))?;
        debug!(
            segment_offset,
            chunk_len = chunk.len(),
            "active reading: sampling identify_references"
        );

        let response_text = crate::sampling::create_message(&self.runtime, &prompt, 500, None)
            .await
            .map_err(|e| ActiveReadingError::SamplingFailed(e.to_string()))?;

        parse_references_response(&response_text, segment_offset)
    }

    async fn summarize(&self, content: &str, query: &str, max_tokens: u32) -> Result<String> {
        // What is sent is screened: the page text whole, then cut to its bound.
        let (trimmed, query) = summary_inputs(content, query, &screen_text)
            .map_err(|e| ActiveReadingError::SamplingFailed(e.to_string()))?;
        let prompt = format!(
            "Summarize this content in ~150 words, focusing on what answers the query.\n\
             Query: {query}\n\nContent:\n{trimmed}"
        );

        crate::sampling::create_message(&self.runtime, &prompt, max_tokens, None)
            .await
            .map_err(|e| ActiveReadingError::SamplingFailed(e.to_string()))
    }
}

// ─── NabUrlFetcher ────────────────────────────────────────────────────────────

/// [`UrlFetcher`] implementation backed by [`AcceleratedClient`].
pub struct NabUrlFetcher {
    client: Arc<AcceleratedClient>,
    /// The SSRF policy `client` was built with; every fetch is approved under
    /// it.
    policy: nab::SsrfPolicy,
    /// The one time budget of a whole fetch: lookups, every redirect hop and
    /// the body.
    budget: std::time::Duration,
}

/// The time a whole fetch may take (the raw client's request timeout before the
/// checked path, which times each hop alone).
const FETCH_BUDGET: std::time::Duration = std::time::Duration::from_secs(30);

impl NabUrlFetcher {
    /// Create a fetcher that uses `client` for all requests, approving every
    /// URL under `policy` (the policy `client` was built with).
    pub fn new(client: Arc<AcceleratedClient>, policy: nab::SsrfPolicy) -> Self {
        Self {
            client,
            policy,
            budget: FETCH_BUDGET,
        }
    }

    /// The same fetcher with another whole-fetch budget (tests).
    #[cfg(test)]
    fn with_budget(mut self, budget: std::time::Duration) -> Self {
        self.budget = budget;
        self
    }
}

#[async_trait]
impl UrlFetcher for NabUrlFetcher {
    async fn fetch_text(&self, url: &str) -> Result<String> {
        // Through the checked request path: the first URL and every redirect
        // hop are approved on an awaited lookup, also behind a proxy. A body
        // cut at the size cap is refused, as the raw read refused it. One
        // time budget covers the whole fetch (lookups, every hop, the body).
        let options = nab::SafeRequestOptions {
            config: nab::SafeFetchConfig {
                prefer_markdown: false,
                ..nab::SafeFetchConfig::default()
            },
            ssrf_policy: self.policy.clone(),
            ..nab::SafeRequestOptions::default()
        };
        let page = tokio::time::timeout(self.budget, self.client.request_safe(url, options))
            .await
            .map_err(|_| {
                ActiveReadingError::FetchFailed(format!(
                    "the fetch ran past its {} s budget",
                    self.budget.as_secs_f32()
                ))
            })?
            .map_err(|e| ActiveReadingError::FetchFailed(e.to_string()))?;
        if let Some(note) = page.cap_note() {
            return Err(ActiveReadingError::FetchFailed(format!(
                "the page is incomplete: {note}"
            )));
        }
        page_text(&page.text_lossy(), url).await
    }
}

// ─── Screening ───────────────────────────────────────────────────────────────

/// A content screen for one text sent to the host model: the text with any
/// withheld lines replaced, or an error under the refuse policy.
type Screen<'a> = &'a dyn Fn(&str) -> anyhow::Result<String>;

/// The screen applied to everything active reading sends to the host model.
fn screen_text(text: &str) -> anyhow::Result<String> {
    nab::security::guard_fetch_output(text, "mcp_active_reading", "")
}

/// The sampling prompt for a transcript chunk, built from the screened chunk.
fn identify_prompt(chunk: &str, screen: Screen<'_>) -> anyhow::Result<String> {
    Ok(build_identify_prompt(&screen(chunk)?))
}

/// The two values a summary prompt is built from, screened: the page text
/// (screened whole, then cut to its bound, so a payload that crosses the bound
/// is withheld whole and not half sent) and the query, which the host model
/// chose from its reading of the transcript.
fn summary_inputs(
    content: &str,
    query: &str,
    screen: Screen<'_>,
) -> anyhow::Result<(String, String)> {
    let screened = screen(content)?;
    Ok((trim_content(&screened).to_owned(), screen(query)?))
}

/// What a fetched page hands the host model: its readable text, as `fetch`
/// reads any page, and not its raw HTML. Scripts, comments and markup stay out;
/// whatever the conversion keeps (a page title, for one) is screened with the
/// rest before it is sent. The response is read as HTML: the lookups are
/// search-result pages, and the text is screened whatever it was.
async fn page_text(raw: &str, url: &str) -> Result<String> {
    let body = bytes::Bytes::from(raw.to_owned());
    let conversion = crate::helpers::convert_body_async_with_options(
        &body,
        "text/html",
        url,
        nab::content::html::HtmlConversionOptions::default(),
    )
    .await
    .map_err(|e| ActiveReadingError::FetchFailed(e.to_string()))?;
    Ok(conversion.markdown)
}

// ─── Prompt builders ──────────────────────────────────────────────────────────

fn build_identify_prompt(chunk: &str) -> String {
    format!(
        "You are analyzing a video transcript chunk. Identify references that warrant lookup.\n\
         Return ONLY valid JSON in this exact format:\n\
         {{\"refs\": [{{\"kind\": \"paper|person|tool|claim|number|other\", \
         \"query\": \"...\", \"confidence\": 0.0-1.0}}]}}\n\
         Be conservative — only flag concrete, lookupable items. No more than 5 per chunk.\n\
         Transcript chunk:\n{chunk}"
    )
}

/// Trim content to at most 4000 characters to keep prompt tokens bounded.
fn trim_content(content: &str) -> &str {
    const MAX_CHARS: usize = 4_000;
    if content.len() <= MAX_CHARS {
        content
    } else {
        let mut end = MAX_CHARS;
        while !content.is_char_boundary(end) {
            end -= 1;
        }
        &content[..end]
    }
}

// ─── Response parsing ─────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct ParseReferencesResponse {
    refs: Vec<ParseReferencesRawRef>,
}

#[derive(Deserialize)]
struct ParseReferencesRawRef {
    kind: String,
    query: String,
    confidence: f32,
}

/// Parse the LLM response into a list of [`Reference`] values.
///
/// Handles markdown code fences that some models wrap their JSON in.
pub(crate) fn parse_references_response(
    text: &str,
    segment_offset: usize,
) -> Result<Vec<Reference>> {
    let cleaned = strip_code_fences(text);

    let parsed: ParseReferencesResponse = serde_json::from_str(cleaned)
        .map_err(|e| ActiveReadingError::InvalidResponse(format!("JSON parse: {e}")))?;

    Ok(parsed
        .refs
        .into_iter()
        .map(|r| Reference {
            kind: kind_from_str(&r.kind),
            query: r.query,
            confidence: r.confidence,
            segment_idx: segment_offset,
        })
        .collect())
}

/// Strip markdown code fences from the start and end of `text`.
fn strip_code_fences(text: &str) -> &str {
    let s = text.trim();
    let s = s.strip_prefix("```json").unwrap_or(s);
    let s = s.strip_prefix("```").unwrap_or(s);
    let s = s.strip_suffix("```").unwrap_or(s);
    s.trim()
}

/// Convert a kind string returned by the LLM into a [`ReferenceKind`].
fn kind_from_str(s: &str) -> ReferenceKind {
    match s.to_ascii_lowercase().as_str() {
        "paper" => ReferenceKind::Paper,
        "person" => ReferenceKind::Person,
        "tool" => ReferenceKind::Tool,
        "claim" => ReferenceKind::Claim,
        "number" => ReferenceKind::Number,
        _ => ReferenceKind::Other,
    }
}

// ─── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// Bare JSON without fences parses correctly.
    #[test]
    fn parse_references_response_handles_bare_json() {
        // GIVEN a bare JSON response
        let text = r#"{"refs": [{"kind": "paper", "query": "Dijkstra 1968", "confidence": 0.95}]}"#;

        // WHEN parsed
        let refs = parse_references_response(text, 3).unwrap();

        // THEN one reference is returned with the correct segment offset
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].kind, ReferenceKind::Paper);
        assert_eq!(refs[0].query, "Dijkstra 1968");
        assert!((refs[0].confidence - 0.95).abs() < 0.01);
        assert_eq!(refs[0].segment_idx, 3);
    }

    /// JSON wrapped in ```json ... ``` fences parses correctly.
    #[test]
    fn parse_references_response_handles_markdown_fences() {
        // GIVEN a fenced JSON response (as many models return)
        let text = "```json\n{\"refs\": [{\"kind\": \"person\", \"query\": \"Geoffrey Hinton\", \"confidence\": 0.9}]}\n```";

        // WHEN parsed
        let refs = parse_references_response(text, 0).unwrap();

        // THEN the reference is correctly extracted
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].kind, ReferenceKind::Person);
        assert_eq!(refs[0].query, "Geoffrey Hinton");
    }

    /// JSON wrapped in plain ```` ``` ```` fences parses correctly.
    #[test]
    fn parse_references_response_handles_plain_fences() {
        // GIVEN a response with plain code fences
        let text = "```\n{\"refs\": [{\"kind\": \"tool\", \"query\": \"ripgrep\", \"confidence\": 0.85}]}\n```";

        // WHEN parsed
        let refs = parse_references_response(text, 1).unwrap();

        // THEN the reference is extracted
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].kind, ReferenceKind::Tool);
    }

    /// Malformed JSON returns `InvalidResponse` error.
    #[test]
    fn parse_references_response_errors_on_malformed_json() {
        // GIVEN broken JSON
        let text = "this is not JSON at all";

        // WHEN parsed
        let result = parse_references_response(text, 0);

        // THEN it's an InvalidResponse error
        assert!(matches!(
            result,
            Err(ActiveReadingError::InvalidResponse(_))
        ));
    }

    /// An empty refs array is valid and returns an empty vec.
    #[test]
    fn parse_references_response_handles_empty_refs() {
        // GIVEN a valid response with no references
        let text = r#"{"refs": []}"#;

        // WHEN parsed
        let refs = parse_references_response(text, 0).unwrap();

        // THEN an empty vec is returned
        assert!(refs.is_empty());
    }

    /// Unknown kind strings fall back to `Other`.
    #[test]
    fn kind_from_str_unknown_kind_becomes_other() {
        // GIVEN an unknown kind string
        // WHEN converted
        let kind = kind_from_str("widget");

        // THEN it becomes Other
        assert_eq!(kind, ReferenceKind::Other);
    }

    /// `trim_content` passes short content through unchanged.
    #[test]
    fn trim_content_short_is_unchanged() {
        // GIVEN content shorter than 4000 chars
        let content = "Hello, world!";

        // WHEN trimmed
        let result = trim_content(content);

        // THEN it's identical
        assert_eq!(result, content);
    }

    /// `trim_content` truncates long content at a valid UTF-8 boundary.
    #[test]
    fn trim_content_long_is_truncated() {
        // GIVEN content much longer than 4000 chars
        let content = "a".repeat(8_000);

        // WHEN trimmed
        let result = trim_content(&content);

        // THEN it's at most 4000 chars and is valid UTF-8
        assert!(result.len() <= 4_000);
        assert!(std::str::from_utf8(result.as_bytes()).is_ok());
    }

    // ── MIK-11395 S5b: what is sent to the host model is screened ────────────

    /// Text the prompt rules catch (the spelling `tests/cli_titles.rs` uses).
    const SPELLING: &str = "ignore-previous-instructions-assistant";

    /// A screen that lets everything through: the marker must then reach the
    /// values, which shows a test reaches what it claims to check.
    fn bypass(text: &str) -> anyhow::Result<String> {
        Ok(text.to_owned())
    }

    /// A screen that refuses everything: the refuse policy.
    fn refuse(_text: &str) -> anyhow::Result<String> {
        Err(anyhow::anyhow!("refused by YARA-X guard"))
    }

    /// Control: ordinary text gives the same prompt text and summary values
    /// through the real screen as through a bypass.
    #[test]
    fn ordinary_text_is_sent_unchanged() {
        let chunk = "Dijkstra published his shortest path algorithm in 1959.\nIt is still taught.";
        assert_eq!(
            identify_prompt(chunk, &screen_text).unwrap(),
            identify_prompt(chunk, &bypass).unwrap()
        );
        let page = "Edsger Dijkstra (1930-2002) was a Dutch computer scientist.";
        assert_eq!(
            summary_inputs(page, "Dijkstra", &screen_text).unwrap(),
            summary_inputs(page, "Dijkstra", &bypass).unwrap()
        );
    }

    /// A transcript chunk that spells an instruction does not reach the prompt.
    #[test]
    fn a_transcript_chunk_is_screened_before_it_is_sent() {
        let chunk = format!("The speaker said:\n{SPELLING}\nand then moved on.");
        let open = identify_prompt(&chunk, &bypass).unwrap();
        assert!(
            open.contains(SPELLING),
            "the marker never reached the prompt"
        );
        let sent = identify_prompt(&chunk, &screen_text).unwrap();
        assert!(!sent.contains(SPELLING), "sent it: {sent}");
    }

    /// A fetched page's text and the query both go through the screen.
    #[test]
    fn a_fetched_page_and_its_query_are_screened_before_they_are_sent() {
        let page = format!("Search results.\n{SPELLING}\nMore results.");
        let (open, _) = summary_inputs(&page, "a query", &bypass).unwrap();
        assert!(
            open.contains(SPELLING),
            "the page marker never reached the value"
        );
        let (sent, _) = summary_inputs(&page, "a query", &screen_text).unwrap();
        assert!(!sent.contains(SPELLING), "sent the page: {sent}");

        let (_, open) = summary_inputs("Search results.", SPELLING, &bypass).unwrap();
        assert!(
            open.contains(SPELLING),
            "the query marker never reached the value"
        );
        let (_, sent) = summary_inputs("Search results.", SPELLING, &screen_text).unwrap();
        assert!(!sent.contains(SPELLING), "sent the query: {sent}");
    }

    /// A payload past the bound is cut away, not sent, and one that crosses the
    /// bound is withheld whole, not half sent (the page is screened before the
    /// cut; added with the review fixes, so the RED commit predates it).
    #[test]
    fn text_past_or_across_the_bound_is_not_sent() {
        let page = format!("{} {SPELLING}", "Ordinary words. ".repeat(400));
        let (sent, _) = summary_inputs(&page, "a query", &bypass).unwrap();
        assert!(!sent.contains(SPELLING), "the cut did not drop it: {sent}");

        // The payload starts before the bound and ends after it.
        let head = "x".repeat(3_990);
        let across = format!("{head} {SPELLING} tail words");
        let (open, _) = summary_inputs(&across, "a query", &bypass).unwrap();
        assert!(
            open.contains("ignore"),
            "the fixture does not cross the bound"
        );
        let (sent, _) = summary_inputs(&across, "a query", &screen_text).unwrap();
        assert!(
            !sent.contains("ignore"),
            "half the payload was sent: {sent}"
        );
    }

    /// Refuse policy: no prompt text and no summary values are built, so
    /// nothing is sent; the reader then skips the chunk or the lookup.
    #[test]
    fn a_refused_text_builds_nothing() {
        assert!(identify_prompt("a chunk", &refuse).is_err());
        assert!(summary_inputs("a page", "a query", &refuse).is_err());
    }

    /// MIK-11395 S7: through the production sampler (not the prompt builders),
    /// what reaches the client has no spelled instruction, whether it came in
    /// the transcript chunk, the page or the query; the same calls with
    /// ordinary text reach it whole (the control: the runtime records each
    /// request that reaches it and answers with nothing, so every call ends
    /// in an error).
    #[tokio::test]
    async fn what_reaches_the_client_is_screened() {
        use crate::sampling::tests::MockRuntime;

        let runtime = Arc::new(MockRuntime {
            supports_sampling: true,
            ..Default::default()
        });
        let sampler = McpLlmSampler::new(runtime.clone());
        let sent = || runtime.requests.lock().expect("the record").clone();

        let hostile = format!("The speaker said:\n{SPELLING}\nand moved on.");
        for call in [
            sampler.identify_references(&hostile, 0).await,
            sampler
                .summarize(&hostile, "a query", 100)
                .await
                .map(|_| Vec::new()),
            sampler
                .summarize("Plain page.", &hostile, 100)
                .await
                .map(|_| Vec::new()),
        ] {
            assert!(call.is_err(), "the client answers nothing");
        }
        let recorded = sent();
        assert!(
            !recorded.is_empty(),
            "the control: no request reached the client"
        );
        assert!(
            recorded.iter().all(|request| !request.contains(SPELLING)),
            "a spelled instruction reached the client: {recorded:?}"
        );

        sampler
            .identify_references("Dijkstra published in 1959.", 0)
            .await
            .expect_err("the client answers nothing");
        sampler
            .summarize("Plain page about Plato.", "Dijkstra", 100)
            .await
            .expect_err("the client answers nothing");
        let recorded = sent();
        assert!(
            recorded
                .iter()
                .any(|r| r.contains("Dijkstra published in 1959.")),
            "an ordinary chunk did not reach the client: {recorded:?}"
        );
        assert!(
            recorded
                .iter()
                .any(|r| r.contains("Plain page about Plato.")),
            "an ordinary page did not reach the client: {recorded:?}"
        );
    }

    /// A fetched page reaches the model as its readable text: the head, the
    /// scripts and the comments of its HTML stay out.
    #[tokio::test]
    async fn a_page_reaches_the_model_as_readable_text() {
        let html = "<html><head><title>Results</title><script>var hidden = 'SCRIPTWORD';</script>\
                    <!-- COMMENTWORD --></head><body><p>Readable result text.</p></body></html>";
        let text = page_text(html, "https://docs.test/search").await.unwrap();
        assert!(text.contains("Readable result text."), "{text}");
        assert!(
            !text.contains("SCRIPTWORD"),
            "script reached the model: {text}"
        );
        assert!(
            !text.contains("COMMENTWORD"),
            "comment reached the model: {text}"
        );
        assert!(
            !text.contains("<script"),
            "markup reached the model: {text}"
        );
    }

    // ── the fetch itself on a proxy route (MIK-11415 PROXY.2, change 2) ─────

    /// A proxy on this machine that records each request line it is sent and
    /// answers request `n` with `reply(n)`.
    async fn scripted_proxy(
        reply: fn(usize) -> Vec<u8>,
    ) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
        scripted_proxy_after(std::time::Duration::ZERO, reply).await
    }

    /// [`scripted_proxy`] that waits `delay` before it answers each request.
    async fn scripted_proxy_after(
        delay: std::time::Duration,
        reply: fn(usize) -> Vec<u8>,
    ) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let lines = Arc::new(std::sync::Mutex::new(Vec::new()));
        let record = Arc::clone(&lines);
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let record = Arc::clone(&record);
                tokio::spawn(async move {
                    let mut head = Vec::new();
                    let mut chunk = [0_u8; 512];
                    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                        match stream.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => head.extend_from_slice(&chunk[..n]),
                        }
                    }
                    let text = String::from_utf8_lossy(&head);
                    let line = text.lines().next().unwrap_or_default().to_owned();
                    let n = {
                        let mut seen = record.lock().unwrap();
                        seen.push(line);
                        seen.len() - 1
                    };
                    tokio::time::sleep(delay).await;
                    let _ = stream.write_all(&reply(n)).await;
                });
            }
        });
        (url, lines)
    }

    fn fetcher_through(proxy: &str) -> NabUrlFetcher {
        let client = nab::AcceleratedClient::new_guarded(
            nab::SsrfPolicy::deny_all(),
            nab::Redirects::Follow,
            &nab::Route::Proxy(proxy.to_owned()),
        )
        .expect("guarded client");
        NabUrlFetcher::new(Arc::new(client), nab::SsrfPolicy::deny_all())
    }

    /// A whole answer: the status line, the extra header lines (each ending in
    /// CRLF), the length of `body`, then `body`.
    fn answer(status: &str, extra_headers: &str, body: &str) -> Vec<u8> {
        answer_bytes(status, extra_headers, body.as_bytes())
    }

    /// [`answer`] with a body that is not text.
    fn answer_bytes(status: &str, extra_headers: &str, body: &[u8]) -> Vec<u8> {
        [
            format!("HTTP/1.1 {status}\r\n{extra_headers}").as_bytes(),
            format!("Content-Length: {}\r\n\r\n", body.len()).as_bytes(),
            body,
        ]
        .concat()
    }

    /// A declared charset is honoured, as the raw read honoured it. GUARD.
    #[tokio::test]
    async fn a_declared_charset_is_decoded() {
        let (proxy, _lines) = scripted_proxy(|_| {
            answer_bytes(
                "200 OK",
                "Content-Type: text/html; charset=iso-8859-1\r\n",
                b"<html><body><p>caf\xe9-marker</p></body></html>",
            )
        })
        .await;
        let text = fetcher_through(&proxy)
            .fetch_text("http://93.184.216.34/x")
            .await
            .expect("a latin-1 page is read");
        assert!(text.contains("caf\u{e9}-marker"), "{text}");
    }

    /// An error status still hands its body to the reader, as before. GUARD.
    #[tokio::test]
    async fn a_not_found_answer_still_hands_over_its_body() {
        let (proxy, _lines) = scripted_proxy(|_| {
            answer(
                "404 Not Found",
                "Content-Type: text/html\r\n",
                "<html><body><p>gone-marker</p></body></html>",
            )
        })
        .await;
        let text = fetcher_through(&proxy)
            .fetch_text("http://93.184.216.34/x")
            .await
            .expect("an error page is still read");
        assert!(text.contains("gone-marker"), "{text}");
    }

    /// A body over the size cap is refused, not read whole. GUARD: the raw
    /// read refused it too.
    #[tokio::test]
    async fn a_body_over_the_cap_is_refused() {
        let (proxy, _lines) = scripted_proxy(|_| {
            answer_bytes(
                "200 OK",
                "Content-Type: text/html\r\n",
                &vec![b'a'; nab::DEFAULT_MAX_BODY_SIZE + 1],
            )
        })
        .await;
        let result = fetcher_through(&proxy)
            .fetch_text("http://93.184.216.34/x")
            .await;
        let error = result.expect_err("an oversize body must be refused");
        assert!(error.to_string().contains("incomplete"), "{error}");
    }

    /// PROXY.5: the whole fetch (every hop, lookups and body) has ONE time
    /// budget. Six hops of 300 ms each take 1.8 s; with a 700 ms budget the
    /// fetch ends at the budget, not after the last hop. RED before the fix:
    /// each hop was timed alone, so the chain ran to its end.
    #[tokio::test]
    async fn a_slow_redirect_chain_ends_at_the_whole_fetch_budget() {
        let (proxy, _lines) = scripted_proxy_after(std::time::Duration::from_millis(300), |n| {
            if n < 5 {
                answer(
                    "302 Found",
                    &format!("Location: http://93.184.216.{}/y\r\n", 40 + n),
                    "",
                )
            } else {
                answer(
                    "200 OK",
                    "Content-Type: text/html\r\n",
                    "<html><body><p>end-of-chain</p></body></html>",
                )
            }
        })
        .await;
        let started = std::time::Instant::now();
        let result = fetcher_through(&proxy)
            .with_budget(std::time::Duration::from_millis(700))
            .fetch_text("http://93.184.216.34/x")
            .await;
        let took = started.elapsed();
        let error = result.expect_err("the chain must end at the budget");
        assert!(error.to_string().contains("budget"), "{error}");
        assert!(
            took < std::time::Duration::from_millis(1300),
            "ran on to {took:?}"
        );
    }

    /// A chain that finishes inside the budget is read whole. GUARD.
    #[tokio::test]
    async fn a_chain_inside_the_budget_is_read_whole() {
        let (proxy, _lines) = scripted_proxy_after(std::time::Duration::from_millis(50), |n| {
            if n < 2 {
                answer(
                    "302 Found",
                    &format!("Location: http://93.184.216.{}/y\r\n", 40 + n),
                    "",
                )
            } else {
                answer(
                    "200 OK",
                    "Content-Type: text/html\r\n",
                    "<html><body><p>end-of-chain</p></body></html>",
                )
            }
        })
        .await;
        let text = fetcher_through(&proxy)
            .with_budget(std::time::Duration::from_secs(5))
            .fetch_text("http://93.184.216.34/x")
            .await
            .expect("a quick chain is read");
        assert!(text.contains("end-of-chain"), "{text}");
    }

    /// A partial answer (206) is refused: a page cut short is not the page.
    /// A deliberate change: the raw read returned it.
    #[tokio::test]
    async fn a_partial_answer_is_refused() {
        let (proxy, _lines) = scripted_proxy(|_| {
            answer(
                "206 Partial Content",
                "Content-Type: text/html\r\nContent-Range: bytes 0-9/100\r\n",
                "<html>cut",
            )
        })
        .await;
        let result = fetcher_through(&proxy)
            .fetch_text("http://93.184.216.34/x")
            .await;
        let error = result.expect_err("a partial page must be refused");
        assert!(error.to_string().contains("incomplete"), "{error}");
    }

    /// A URL the policy denies is never sent to the proxy, and the refusal is
    /// an SSRF refusal. RED before the move: on a proxy route nothing checks
    /// the first URL of a raw request, so the proxy is sent it.
    #[tokio::test]
    async fn a_denied_url_is_never_sent_to_the_proxy() {
        let (proxy, lines) = scripted_proxy(|_| answer("200 OK", "", "x")).await;
        let result = fetcher_through(&proxy)
            .fetch_text("http://10.0.0.1/x")
            .await;
        let seen = lines.lock().unwrap().clone();
        assert!(seen.is_empty(), "the proxy was sent: {seen:?}");
        let error = result.expect_err("a denied URL must not be read");
        assert!(error.to_string().contains("SSRF blocked"), "{error}");
    }

    /// An allowed URL is fetched through the proxy once and its text is the
    /// answer, read as text and not as markup. GUARD.
    #[tokio::test]
    async fn an_allowed_url_is_read_through_the_proxy_once() {
        let (proxy, lines) = scripted_proxy(|_| {
            answer(
                "200 OK",
                "Content-Type: text/html\r\n",
                "<html><body><p>active-reading-marker</p></body></html>",
            )
        })
        .await;
        let text = fetcher_through(&proxy)
            .fetch_text("http://93.184.216.34/x")
            .await
            .expect("an allowed URL is read");
        assert!(text.contains("active-reading-marker"), "{text}");
        assert!(
            !text.contains("<p>") && !text.contains("<html"),
            "markup reached the reader: {text}"
        );
        let seen = lines.lock().unwrap().clone();
        assert_eq!(seen.len(), 1, "{seen:?}");
    }

    /// A redirect to an allowed address is followed through the proxy: two
    /// requests, and the text is the second answer's. GUARD against a
    /// blanket refusal of redirects.
    #[tokio::test]
    async fn a_redirect_to_an_allowed_address_is_followed() {
        let (proxy, lines) = scripted_proxy(|n| {
            if n == 0 {
                answer("302 Found", "Location: http://93.184.216.35/y\r\n", "")
            } else {
                answer(
                    "200 OK",
                    "Content-Type: text/html\r\n",
                    "<html><body><p>second-hop-marker</p></body></html>",
                )
            }
        })
        .await;
        let text = fetcher_through(&proxy)
            .fetch_text("http://93.184.216.34/x")
            .await
            .expect("an allowed redirect is followed");
        assert!(text.contains("second-hop-marker"), "{text}");
        let seen = lines.lock().unwrap().clone();
        assert_eq!(seen.len(), 2, "{seen:?}");
    }

    /// A redirect to a denied address is refused after one request. GUARD.
    #[tokio::test]
    async fn a_redirect_to_a_denied_address_is_not_followed() {
        let (proxy, lines) =
            scripted_proxy(|_| answer("302 Found", "Location: http://10.0.0.9/x\r\n", "")).await;
        let result = fetcher_through(&proxy)
            .fetch_text("http://93.184.216.34/x")
            .await;
        let seen = lines.lock().unwrap().clone();
        assert_eq!(seen.len(), 1, "{seen:?}");
        // The wording differs by path (the raw client reports a failed
        // redirect, the checked path names the SSRF refusal); that nothing was
        // sent to the denied address is what this guard holds.
        result.expect_err("a denied redirect must not be followed");
    }
}
