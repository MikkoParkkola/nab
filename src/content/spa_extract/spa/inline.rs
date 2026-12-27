// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Generic inline `<script>` variable assignment extraction, hidden `<code>` JSON
//! extraction, and balanced-JSON parser.

use super::helpers::{
    Ranking, Rendered, collect_text_from_json, first_rendered_with_origin, strings_longest_first,
    strip_html_comment_wrapper,
};
use super::nextjs::extract_nextjs_candidate;
use crate::content::spa_extract::SpaSource;

/// Extract content from inline `<script>` variable assignments.
///
/// Some JS-rendered pages embed data via:
/// ```text
/// <script>window.__NEXT_DATA__ = {"props":{"pageProps":{...}}}</script>
/// ```
/// rather than using a `<script id="__NEXT_DATA__" type="application/json">` tag.
///
/// This function scans all inline scripts for known variable assignment patterns
/// and attempts to extract the JSON payload.
pub fn extract_inline_script_json(html: &str) -> Option<String> {
    extract_inline_script_json_with_source(html).map(|(text, _)| text)
}

/// Like [`extract_inline_script_json`], but also reports whether page data
/// ([`SpaSource::Framework`]) or an app-wide store, the catch-all scraper or
/// prose recovered from a compiled module ([`SpaSource::GenericAssignment`])
/// produced the text.
pub(crate) fn extract_inline_script_json_with_source(html: &str) -> Option<(String, SpaSource)> {
    Some(match extract_inline_script_hit(html)? {
        InlineHit::PageData(text) => (text, SpaSource::Framework),
        InlineHit::Recovered(text) | InlineHit::Store(text) => (text, SpaSource::GenericAssignment),
    })
}

/// What an inline assignment yielded, ranked by how far it can be trusted.
pub(crate) enum InlineHit {
    /// Complete page data: trusted to beat server-rendered HTML.
    PageData(String),
    /// Page data whose only text was recovered from a compiled module.
    Recovered(String),
    /// An app-wide store or the catch-all scraper.
    Store(String),
}

pub(crate) fn extract_inline_script_hit(html: &str) -> Option<InlineHit> {
    // The current page's own props: trusted to beat server-rendered HTML.
    const PAGE_DATA_PATTERNS: &[&str] = &[
        "window.__NEXT_DATA__",
        "self.__NEXT_DATA__",
        "__NEXT_DATA__",
    ];
    // App-wide stores hold every entity the app loaded, so their longest
    // string is arbitrary (a profile's keyword list on Flipboard, MIK-8684).
    // They only fill a thin result. `__NUXT__` carries the Vuex state beside
    // the page data; `___GATSBY` is the loader bootstrap, not the page envelope.
    const STORE_PATTERNS: &[&str] = &[
        "window.__NUXT__",
        "window.__INITIAL_STATE__",
        "window.__PRELOADED_STATE__",
        "window.__APOLLO_STATE__",
        "window.__APP_STATE__",
        "window.__STORE_STATE__",
        "window.__DATA__",
        "window.___GATSBY",
    ];

    const MIN_CONTENT_LEN: usize = 200;
    let document = scraper::Html::parse_document(html);
    let script_sel = scraper::Selector::parse("script").ok()?;

    let scripts: Vec<String> = document
        .select(&script_sel)
        .filter(|script| script.value().attr("src").is_none())
        .map(|script| script.text().collect::<String>())
        .filter(|text| !text.trim().is_empty())
        .collect();

    // Each tier searches every script before the next tier starts, so script
    // order cannot let a store outrank page data. Within the page-data tier
    // every assignment is ranked, so a complete one anywhere beats a recovered one.
    let mut ranking = Ranking::default();
    for found in named_hits(&scripts, PAGE_DATA_PATTERNS, Scope::PageDataOnly) {
        if let Some(text) = ranking.offer(found) {
            return Some(InlineHit::PageData(text));
        }
    }
    if let Some(text) = ranking.into_held() {
        return Some(InlineHit::Recovered(text));
    }
    // A store still outranks the catch-all scraper, and skipping the scraper
    // here keeps it from rescanning a multi-megabyte store at every `=`.
    if let Some((text, _)) = named_hits(&scripts, STORE_PATTERNS, Scope::Any)
        .flatten()
        .next()
    {
        return Some(InlineHit::Store(text));
    }

    // Only fills thin pages now, so take the longest hit on the page rather
    // than the first script's (often a short config object).
    scripts
        .iter()
        .filter_map(|script_text| {
            extract_content_from_generic_inline_assignments(
                script_text,
                MIN_CONTENT_LEN,
                PAGE_DATA_PATTERNS,
            )
        })
        .max_by_key(|(text, _)| text.len())
        .map(|(text, _)| InlineHit::Store(text))
}

/// Every `pattern = {...}` result, script by script and pattern by pattern, as
/// the iterator is consumed (a caller that stops early skips the rest).
fn named_hits<'a>(
    scripts: &'a [String],
    patterns: &'a [&'a str],
    scope: Scope,
) -> impl Iterator<Item = Option<Rendered>> + 'a {
    const MIN_CONTENT_LEN: usize = 200;
    scripts.iter().flat_map(move |script_text| {
        patterns.iter().map(move |pattern| {
            extract_content_from_named_inline_assignment(
                script_text,
                pattern,
                MIN_CONTENT_LEN,
                scope,
            )
        })
    })
}

/// The first assignment `pattern = {...}` in the script that yields content.
/// A mention that is not an assignment (a comment, a read, `==`) is skipped,
/// so it cannot borrow the next unrelated `= {...}` in the script.
fn extract_content_from_named_inline_assignment(
    script_text: &str,
    pattern: &str,
    min_content_len: usize,
    scope: Scope,
) -> Option<Rendered> {
    script_text
        .match_indices(pattern)
        .find_map(|(start_idx, _)| {
            let rest = script_text[start_idx + pattern.len()..].trim_start();
            let after_eq = rest
                .strip_prefix('=')
                .filter(|after| !after.starts_with('='))?;
            let json_offset = after_eq
                .char_indices()
                .find(|(_, c)| *c == '{' || *c == '[')
                .map(|(idx, _)| idx)?;
            extract_content_from_json_slice(&after_eq[json_offset..], min_content_len, scope).0
        })
}

fn extract_content_from_generic_inline_assignments(
    script_text: &str,
    min_content_len: usize,
    page_data_targets: &[&str],
) -> Option<Rendered> {
    let mut best: Option<Rendered> = None;
    let mut search_from = 0;

    while let Some(eq_offset) = script_text[search_from..].find('=') {
        let after_eq_idx = search_from + eq_offset + 1;
        let after_eq = &script_text[after_eq_idx..];
        let Some(json_offset) = after_eq
            .char_indices()
            .find(|(_, c)| *c == '{' || *c == '[')
            .map(|(idx, _)| idx)
        else {
            // No later `=` has one after it either.
            break;
        };

        let json_start_idx = after_eq_idx + json_offset;
        let (content, consumed) = extract_content_from_json_slice(
            &script_text[json_start_idx..],
            min_content_len,
            Scope::Any,
        );
        // A page-data assignment was already read (and possibly rejected) by
        // the named pass, whose only content is `props.pageProps`.
        let assigned_to = script_text[..after_eq_idx - 1].trim_end();
        let is_page_data = page_data_targets
            .iter()
            .any(|target| assigned_to.ends_with(target));
        if let Some(content) = content.filter(|_| !is_page_data) {
            let current_best_len = best.as_ref().map_or(0, |(text, _)| text.len());
            if content.0.len() > current_best_len {
                best = Some(content);
            }
        }

        // Past a whole JSON value: an `=` inside its strings is not an
        // assignment, and rescanning it would re-read a rejected page-data
        // assignment's store strings.
        search_from = json_start_idx + consumed.max(1);
    }

    best
}

/// What a JSON slice is allowed to yield.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Scope {
    /// Any assignment: a Next.js envelope is searched under `props.pageProps`
    /// only, other JSON falls back to its longest renderable string.
    Any,
    /// A named page-data assignment (`__NEXT_DATA__`): only `props.pageProps`
    /// is page content, whatever else the object holds.
    PageDataOnly,
}

/// Content of the JSON value at the start of `json_start`, and how many bytes
/// that value spans (0 when it is not valid JSON).
fn extract_content_from_json_slice(
    json_start: &str,
    min_content_len: usize,
    scope: Scope,
) -> (Option<Rendered>, usize) {
    // The parser stops at the first byte that is not JSON. Looking for the
    // closing bracket first would read the rest of the script for every `=`.
    let mut values =
        serde_json::Deserializer::from_str(json_start).into_iter::<serde_json::Value>();
    let Some(Ok(data)) = values.next() else {
        return (None, 0);
    };
    let consumed = values.byte_offset();

    // A Next.js envelope's page content is `props.pageProps`. Its other props
    // are app-wide state (a Redux or Apollo store), whose longest string is
    // arbitrary, so they are never searched (MIK-9717). A generic store that
    // merely has a `props` key is not a Next envelope and keeps the fallback.
    let is_next_envelope = data
        .get("props")
        .is_some_and(|props| props.get("pageProps").is_some());
    if is_next_envelope || scope == Scope::PageDataOnly {
        return (extract_nextjs_candidate(&data), consumed);
    }

    let content = extract_nextjs_candidate(&data)
        .or_else(|| first_rendered_with_origin(strings_longest_first(&data, min_content_len)));
    (content, consumed)
}

/// Extract a balanced JSON object or array from the beginning of a string.
///
/// Tracks brace/bracket depth and string escaping to find the end of the
/// outermost JSON structure. Returns the slice containing the full JSON,
/// or `None` if the structure is not balanced.
pub fn extract_balanced_json(s: &str) -> Option<&str> {
    let first_char = s.chars().next()?;
    let (open, close) = match first_char {
        '{' => ('{', '}'),
        '[' => ('[', ']'),
        _ => return None,
    };

    let mut depth: i32 = 0;
    let mut in_string = false;
    let mut escape_next = false;

    for (i, c) in s.char_indices() {
        if escape_next {
            escape_next = false;
            continue;
        }

        match c {
            '\\' if in_string => escape_next = true,
            '"' => in_string = !in_string,
            _ if in_string => {}
            c if c == open => depth += 1,
            c if c == close => {
                depth -= 1;
                if depth == 0 {
                    return Some(&s[..=i]);
                }
            }
            _ => {}
        }
    }

    None
}

/// Extract content from hidden `<code>` elements containing JSON.
///
/// Some SPAs (notably `LinkedIn`) embed server-fetched data in hidden `<code>`
/// elements rather than `<script>` tags:
///
/// ```text
/// <code style="display:none" id="bpr-guid-XXXX"><!--{"data":{...}}--></code>
/// ```
///
/// This function scans all `<code>` elements for JSON payloads, unwraps
/// HTML comment wrappers (`<!--` / `-->`), and searches recursively for
/// text content. Also handles pre-fetched API response envelopes where the
/// `body` field contains a nested JSON string.
pub(crate) fn extract_hidden_code_json(document: &scraper::Html) -> Option<Rendered> {
    const MIN_CONTENT_LEN: usize = 200;

    let selector = scraper::Selector::parse("code").ok()?;
    let mut all_text = Vec::new();

    for element in document.select(&selector) {
        let raw = element.inner_html();
        let json_str = strip_html_comment_wrapper(raw.trim());
        if json_str.is_empty() {
            continue;
        }

        let Ok(value) = serde_json::from_str::<serde_json::Value>(json_str) else {
            continue;
        };

        collect_text_from_json(&value, &mut all_text);
        unwrap_api_response_bodies(&value, &mut all_text);
    }

    if all_text.is_empty() {
        return None;
    }

    let mut candidates: Vec<String> = all_text
        .into_iter()
        .filter(|s| s.len() >= MIN_CONTENT_LEN)
        .collect();
    candidates.sort_by_key(|s| std::cmp::Reverse(s.len()));
    first_rendered_with_origin(candidates)
}

/// Unwrap pre-fetched API response envelopes from a JSON value.
///
/// SPAs often embed pre-fetched API responses as:
/// ```json
/// {"request": "/api/endpoint", "status": 200, "body": "{\"data\": ...}", "method": "GET"}
/// ```
///
/// The `body` field contains the full API response as a JSON string.
/// This function finds such envelopes, parses the `body` string as JSON,
/// and recursively collects text content from the parsed payload.
///
/// This pattern is used by `LinkedIn`, Instagram, and other Meta-family SPAs.
pub fn unwrap_api_response_bodies(value: &serde_json::Value, texts: &mut Vec<String>) {
    match value {
        serde_json::Value::Object(map) => {
            if let (Some(status), Some(body_str)) = (
                map.get("status").and_then(serde_json::Value::as_u64),
                map.get("body").and_then(|v| v.as_str()),
            ) && status == 200
                && !body_str.is_empty()
                && let Ok(body_json) = serde_json::from_str::<serde_json::Value>(body_str)
            {
                collect_text_from_json(&body_json, texts);
            }
            for v in map.values() {
                unwrap_api_response_bodies(v, texts);
            }
        }
        serde_json::Value::Array(arr) => {
            for v in arr {
                unwrap_api_response_bodies(v, texts);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::super::helpers::strip_html_comment_wrapper;
    use super::*;

    #[test]
    fn strip_html_comment_wrapper_removes_wrapper() {
        assert_eq!(strip_html_comment_wrapper("<!--{\"a\":1}-->"), "{\"a\":1}");
    }

    #[test]
    fn strip_html_comment_wrapper_passthrough_no_wrapper() {
        assert_eq!(strip_html_comment_wrapper("{\"a\":1}"), "{\"a\":1}");
    }

    #[test]
    fn strip_html_comment_wrapper_trims_whitespace() {
        assert_eq!(
            strip_html_comment_wrapper("<!-- {\"a\":1} -->"),
            "{\"a\":1}"
        );
    }

    #[test]
    fn unwrap_api_response_bodies_parses_body_string() {
        let envelope = serde_json::json!({
            "request": "/api/v2/data",
            "status": 200,
            "body": "{\"text\": \"This is a substantial piece of text content that should be extracted from the API response body for display.\"}",
            "method": "GET"
        });
        let mut texts = Vec::new();
        unwrap_api_response_bodies(&envelope, &mut texts);
        assert_eq!(texts.len(), 1);
        assert!(texts[0].contains("substantial piece of text"));
    }

    #[test]
    fn unwrap_api_response_bodies_skips_non_200() {
        let envelope = serde_json::json!({
            "request": "/api/v2/data",
            "status": 404,
            "body": "{\"error\": \"not found with a long enough message to pass the minimum length filter for text extraction\"}",
            "method": "GET"
        });
        let mut texts = Vec::new();
        unwrap_api_response_bodies(&envelope, &mut texts);
        assert_eq!(texts, [] as [std::string::String; 0]);
    }

    #[test]
    fn unwrap_api_response_bodies_handles_nested_envelopes() {
        let outer = serde_json::json!({
            "responses": [
                {
                    "status": 200,
                    "body": "{\"commentary\": \"This is a long post about technology and innovation that should definitely be extracted by the parser.\"}",
                    "request": "/api/feed"
                },
                {
                    "status": 200,
                    "body": "{\"title\": \"Another interesting article with enough content to meet the minimum length threshold for extraction.\"}",
                    "request": "/api/articles"
                }
            ]
        });
        let mut texts = Vec::new();
        unwrap_api_response_bodies(&outer, &mut texts);
        assert_eq!(texts.len(), 2);
    }

    #[test]
    fn unwrap_api_response_bodies_skips_empty_body() {
        let envelope = serde_json::json!({
            "status": 200,
            "body": "",
            "request": "/api/empty"
        });
        let mut texts = Vec::new();
        unwrap_api_response_bodies(&envelope, &mut texts);
        assert_eq!(texts, [] as [std::string::String; 0]);
    }

    #[test]
    fn collect_text_skips_urls_and_short_strings() {
        let data = serde_json::json!({
            "url": "https://example.com/path",
            "urn": "urn:li:member:12345",
            "id": "abc-def-123",
            "short": "too short",
            "content": "This is a long enough string that should be collected by the text extraction function because it passes all filters."
        });
        let mut texts = Vec::new();
        collect_text_from_json(&data, &mut texts);
        assert_eq!(texts.len(), 1);
        assert!(texts[0].contains("long enough string"));
    }

    #[test]
    fn extract_hidden_code_json_from_html() {
        let html = r#"<html><body>
            <code style="display:none"><!--{"data": {"elements": [{"commentary": "This is a substantial article body that contains enough text to meet the minimum content length threshold for extraction from hidden code elements in single-page application frameworks. We need this to be over two hundred characters in total length to pass the minimum content filter that ensures we only return meaningful text content and not short metadata strings or identifiers."}]}}--></code>
        </body></html>"#;
        let document = scraper::Html::parse_document(html);
        let result = extract_hidden_code_json(&document);
        assert!(result.is_some());
        let content = result.unwrap().0;
        assert!(
            content.contains("substantial article body"),
            "got: {content}"
        );
    }

    #[test]
    fn extract_hidden_code_json_with_api_envelope() {
        let body_json = serde_json::json!({
            "data": {
                "commentary": "This is a pre-fetched API response body containing a long post about marketplace fraud that should be extracted from the envelope format. The text must exceed two hundred characters in total length to pass the minimum content threshold applied by the extraction pipeline to filter out short metadata strings, identifiers, and other non-content values."
            }
        });
        let html = format!(
            r#"<html><body>
            <code style="display:none"><!--{{"request": "/voyager/api/graphql", "status": 200, "body": {}, "method": "GET"}}--></code>
        </body></html>"#,
            serde_json::to_string(&body_json.to_string()).unwrap()
        );
        let document = scraper::Html::parse_document(&html);
        let result = extract_hidden_code_json(&document);
        assert!(result.is_some());
        assert!(result.unwrap().0.contains("marketplace fraud"));
    }

    #[test]
    fn extract_hidden_code_json_returns_none_for_no_content() {
        let html = r#"<html><body>
            <code>just some code here</code>
            <code>{"id": "short"}</code>
        </body></html>"#;
        let document = scraper::Html::parse_document(html);
        assert!(extract_hidden_code_json(&document).is_none());
    }

    #[test]
    fn extract_inline_script_json_handles_multibyte_named_assignment_prefix() {
        let body = "This is a substantial article body extracted from a named inline assignment after multibyte banner text. It should remain long enough to cross the minimum-content threshold and prove UTF-8-safe scanning."
            .to_string();
        let html = format!(
            r#"<html><body>
                <script>
                    // ─── Banner ───────────────────────────────────────
                    window.__NEXT_DATA__ = {{"props":{{"pageProps":{{"body":"{body}"}}}}}};
                </script>
            </body></html>"#
        );

        let content = extract_inline_script_json(&html).expect("content from named assignment");
        assert!(content.contains("substantial article body"));
    }

    #[test]
    fn extract_inline_script_json_handles_multibyte_generic_assignment_prefix() {
        let commentary = "This is a substantial article body extracted from a generic inline JSON assignment after multibyte banner text. It should remain long enough to cross the minimum-content threshold and prove UTF-8-safe scanning."
            .to_string();
        let html = format!(
            r#"<html><body>
                <script>
                    window.addEventListener('DOMContentLoaded', function () {{
                        // ─── Rotating announcement items ───────────────────────────────────────
                        cfg = {{"commentary":"{commentary}"}};
                    }});
                </script>
            </body></html>"#
        );

        let content = extract_inline_script_json(&html).expect("content from generic assignment");
        assert!(content.contains("substantial article body"));
    }

    #[test]
    fn extract_inline_script_json_handles_window_app_state() {
        // GIVEN: a page with window.__APP_STATE__ inline assignment
        let article = "Generic SSR state via window.__APP_STATE__: this content must be substantial \
                       enough to pass the two hundred character minimum threshold applied to inline \
                       script JSON extraction so that the assignment pattern is recognised and returned.";
        let html = format!(
            r#"<html><body>
            <script>window.__APP_STATE__ = {{"content":"{article}"}};</script>
            </body></html>"#
        );

        let result = extract_inline_script_json(&html);
        assert!(result.is_some(), "expected content, got None");
        assert!(
            result
                .unwrap()
                .contains("Generic SSR state via window.__APP_STATE__")
        );
    }

    #[test]
    fn extract_inline_script_json_handles_window_store_state() {
        // GIVEN: window.__STORE_STATE__ inline assignment
        let article = "Generic SSR store state: this text is long enough to trigger extraction from \
                       window.__STORE_STATE__ inline assignments. The content deliberately exceeds \
                       the two hundred character minimum to ensure the pattern is picked up correctly.";
        let html = format!(
            r#"<html><body>
            <script>window.__STORE_STATE__ = {{"body":"{article}"}};</script>
            </body></html>"#
        );

        let result = extract_inline_script_json(&html);
        assert!(result.is_some());
        assert!(result.unwrap().contains("Generic SSR store state"));
    }

    #[test]
    fn extract_inline_script_json_handles_window_data() {
        // GIVEN: window.__DATA__ inline assignment
        let article = "Generic window.__DATA__ SSR pattern: this is long enough to exceed the \
                       minimum content threshold of two hundred characters used by the inline JSON \
                       extractor to filter out short metadata values and return only article bodies.";
        let html = format!(
            r#"<html><body>
            <script>window.__DATA__ = {{"text":"{article}"}};</script>
            </body></html>"#
        );

        let result = extract_inline_script_json(&html);
        assert!(result.is_some());
        assert!(
            result
                .unwrap()
                .contains("Generic window.__DATA__ SSR pattern")
        );
    }

    #[test]
    fn named_assignment_in_a_later_script_beats_an_earlier_generic_one() {
        // GIVEN: script 1 holds a generic settings object with a long bio,
        //        script 2 holds the article in window.__NEXT_DATA__
        let bio = "A long author biography that is not the article at all. ".repeat(8);
        let article = "The scheduler assigns each job to the least loaded worker. ".repeat(8);
        let html = format!(
            r#"<html><body>
            <script>var settings = {{"author":{{"bio":"{bio}"}}}};</script>
            <script>window.__NEXT_DATA__ = {{"props":{{"pageProps":{{"post":{{"content":"{article}"}}}}}}}};</script>
            </body></html>"#
        );

        // WHEN: extracted with its source
        let (text, source) = extract_inline_script_json_with_source(&html).expect("a candidate");

        // THEN: the named framework assignment wins
        assert_eq!(source, SpaSource::Framework);
        assert!(text.contains("least loaded worker"), "{text}");
    }

    #[test]
    fn a_script_full_of_code_is_read_once() {
        // Neither shape holds data; each `=` used to read to the script's end.
        for code in ["a={b;", "a=b;"] {
            let html = format!("<script>{}</script>", code.repeat(200_000 / code.len()));
            let started = std::time::Instant::now();
            assert_eq!(extract_inline_script_json(&html), None);
            let took = started.elapsed();
            assert!(took.as_secs() < 2, "{code:?} took {took:?}");
        }
    }

    #[test]
    fn generic_assignment_is_reported_as_generic() {
        let bio = "A long author biography that is not the article at all. ".repeat(8);
        let html = format!(
            r#"<html><body><script>var settings = {{"author":{{"bio":"{bio}"}}}};</script></body></html>"#
        );

        let (_, source) = extract_inline_script_json_with_source(&html).expect("a candidate");

        assert_eq!(source, SpaSource::GenericAssignment);
    }

    #[test]
    fn longest_generic_assignment_wins_regardless_of_script_order() {
        let short = "A short config description that is just long enough to count. ".repeat(4);
        let long = "The full article body that a client-rendered page keeps in state. ".repeat(12);
        for (first, second) in [(&short, &long), (&long, &short)] {
            let html = format!(
                r#"<html><body>
                <script>var config = {{"about":"{first}"}};</script>
                <script>var state = {{"post":"{second}"}};</script>
                </body></html>"#
            );

            let (text, source) =
                extract_inline_script_json_with_source(&html).expect("a candidate");

            assert_eq!(source, SpaSource::GenericAssignment);
            assert!(text.contains("full article body"), "{text}");
        }
    }

    // ── MIK-8684: app-wide stores rank below page data ────────────────────
    // Design: docs/design/2026-11-16-store-state-trust.md

    const PAGE_DATA_PATTERNS: [&str; 3] = [
        "window.__NEXT_DATA__",
        "self.__NEXT_DATA__",
        "__NEXT_DATA__",
    ];

    const STORE_PATTERNS: [&str; 8] = [
        "window.__NUXT__",
        "window.__INITIAL_STATE__",
        "window.__PRELOADED_STATE__",
        "window.__APOLLO_STATE__",
        "window.__APP_STATE__",
        "window.__STORE_STATE__",
        "window.__DATA__",
        "window.___GATSBY",
    ];

    fn long_text(seed: &str) -> String {
        format!("{seed} is the sentence this fixture repeats to pass the length floor. ").repeat(6)
    }

    #[test]
    fn only_next_data_is_labelled_page_data() {
        let body = long_text("Labelled body");
        for pattern in PAGE_DATA_PATTERNS {
            let html = format!(
                r#"<html><body><script>{pattern} = {{"props":{{"pageProps":{{"post":{{"content":"{body}"}}}}}}}};</script></body></html>"#
            );
            let (_, source) = extract_inline_script_json_with_source(&html).expect(pattern);
            assert_eq!(source, SpaSource::Framework, "{pattern}");
        }
        for pattern in STORE_PATTERNS {
            let html = format!(
                r#"<html><body><script>{pattern} = {{"entities":{{"e1":{{"body":"{body}"}}}}}};</script></body></html>"#
            );
            let (_, source) = extract_inline_script_json_with_source(&html).expect(pattern);
            assert_eq!(source, SpaSource::GenericAssignment, "{pattern}");
        }
    }

    #[test]
    fn next_data_in_a_later_script_beats_an_earlier_store() {
        let store = long_text("Store profile text");
        let page = long_text("Next page body");
        let html = format!(
            r#"<html><body>
            <script>window.__PRELOADED_STATE__ = {{"profiles":{{"p1":{{"bio":"{store}"}}}}}};</script>
            <script>window.__NEXT_DATA__ = {{"props":{{"pageProps":{{"post":{{"content":"{page}"}}}}}}}};</script>
            </body></html>"#
        );

        let (text, source) = extract_inline_script_json_with_source(&html).expect("a candidate");

        assert_eq!(source, SpaSource::Framework);
        assert!(text.contains("Next page body"), "{text}");
    }

    #[test]
    fn a_store_outranks_a_longer_generic_assignment() {
        let store = long_text("Store article body");
        let generic = long_text("Generic config string").repeat(3);
        for pattern in STORE_PATTERNS {
            let store_script = format!(r#"{pattern} = {{"post":{{"body":"{store}"}}}};"#);
            let generic_script = format!(r#"var cfg = {{"about":"{generic}"}};"#);
            for (first, second) in [
                (&store_script, &generic_script),
                (&generic_script, &store_script),
            ] {
                let html = format!(
                    "<html><body><script>{first}</script><script>{second}</script></body></html>"
                );

                let (text, source) = extract_inline_script_json_with_source(&html).expect(pattern);

                assert_eq!(source, SpaSource::GenericAssignment, "{pattern}");
                assert!(text.contains("Store article body"), "{pattern}: {text}");
            }
        }
    }

    #[test]
    fn a_store_that_yields_nothing_leaves_the_generic_scan_running() {
        let body = long_text("Generic shell body");
        let html = format!(
            r#"<html><body><div id="root"></div><script>window.__PRELOADED_STATE__ = {{"user":"short"}}; var cfg = {{"post":"{body}"}};</script></body></html>"#
        );

        let (text, source) = extract_inline_script_json_with_source(&html).expect("a candidate");

        assert_eq!(source, SpaSource::GenericAssignment);
        assert!(text.contains("Generic shell body"), "{text}");
    }

    #[test]
    fn two_stores_keep_todays_order() {
        let apollo = long_text("Apollo store body");
        let preloaded = long_text("Preloaded store body");
        let apollo_script = format!(r#"window.__APOLLO_STATE__ = {{"a":"{apollo}"}};"#);
        let preloaded_script = format!(r#"window.__PRELOADED_STATE__ = {{"p":"{preloaded}"}};"#);

        // Separate scripts: the first script's store wins.
        let html = format!(
            "<html><body><script>{apollo_script}</script><script>{preloaded_script}</script></body></html>"
        );
        let (text, _) = extract_inline_script_json_with_source(&html).expect("a candidate");
        assert!(text.contains("Apollo store body"), "{text}");

        // One script, written against the pattern list's order: the list decides.
        let html = format!(
            "<html><body><script>{apollo_script} {preloaded_script}</script></body></html>"
        );
        let (text, _) = extract_inline_script_json_with_source(&html).expect("a candidate");
        assert!(text.contains("Preloaded store body"), "{text}");
    }

    #[test]
    fn a_next_data_comparison_is_not_an_assignment() {
        // GIVEN: a `==` test of __NEXT_DATA__, then an unrelated parseable object
        let other = long_text("Unrelated config string");
        let html = format!(
            r#"<html><body><script>var ready = window.__NEXT_DATA__ == null; var cfg = {{"about":"{other}"}};</script></body></html>"#
        );

        let (_, source) = extract_inline_script_json_with_source(&html).expect("a candidate");

        // THEN: the object is a generic hit, not page data
        assert_eq!(source, SpaSource::GenericAssignment);
    }
}
