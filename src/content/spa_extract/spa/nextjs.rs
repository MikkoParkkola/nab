// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Next.js SSR data extraction, JSX text extraction, and metadata detection.

use super::helpers::{
    complete_schema_org_body, find_all_by_key, first_rendered_with_origin, is_link_or_code,
    strings_longest_first,
};

// Re-export webpack chunk functions so callers can use `nextjs::discover_*`.
pub use super::webpack::{
    discover_nextjs_content_chunks, resolve_content_chunk_urls, resolve_content_chunk_urls_for_slug,
};

// ── Core extraction ─────────────────────────────────────────────────────────

/// Extract and convert content from a JSON-bearing `<script>` element, and
/// whether that text was read back out of a compiled script module.
pub(crate) fn try_extract_script_candidate(
    document: &scraper::Html,
    css_selector: &str,
) -> Option<(String, bool)> {
    let sel = scraper::Selector::parse(css_selector).ok()?;
    let script = document.select(&sel).next()?;
    let json_text = script.text().collect::<String>();
    let data: serde_json::Value = serde_json::from_str(&json_text).ok()?;
    extract_nextjs_candidate(&data)
}

/// Search a Next.js `pageProps` tree for the page's content.
///
/// Next.js stores page data under `props.pageProps`. Candidates are tried
/// longest first, each skipped when it renders empty (metadata-only JSON-LD,
/// a compiled script module with too little prose): named body fields first,
/// and only when none renders, any other long string (sites with proprietary
/// key names such as Stripe's `richContent`), and only then a summary field.
/// Prose recovered from a module in a named field is superseded only by a
/// complete named field or an explicit complete Schema.org article body.
pub fn extract_nextjs_content(data: &serde_json::Value) -> Option<String> {
    extract_nextjs_candidate(data).map(|(text, _)| text)
}

/// [`extract_nextjs_content`] plus whether the text came from a compiled script
/// module (see `first_rendered_with_origin`).
pub(super) fn extract_nextjs_candidate(data: &serde_json::Value) -> Option<(String, bool)> {
    const MIN_CONTENT_LEN: usize = 200;

    let page_props = data.get("props")?.get("pageProps")?;
    let candidates = content_candidates(page_props, MIN_CONTENT_LEN);
    let summaries = candidates.summaries.clone();

    // Page content first; a summary only when nothing else renders.
    best_body(candidates).or_else(|| first_rendered_with_origin(summaries))
}

/// Candidate strings of a `pageProps` tree, each list longest first. `body` is
/// every named body field occurrence; `others` is every other long string
/// (unknown CMS shapes, a compiled module's `compiledSource`). `summaries` are
/// the `excerpt`/`description`/`summary` values: shorter teasers that must
/// neither beat the body nor count as it.
struct Candidates {
    body: Vec<String>,
    others: Vec<String>,
    summaries: Vec<String>,
}

fn content_candidates(page_props: &serde_json::Value, min_len: usize) -> Candidates {
    const BODY_KEYS: &[&str] = &[
        "body",
        "bodyText",
        "bodyHtml",
        "body_html",
        "html",
        "content",
        "contentHtml",
        "content_html",
        "richContent",
        "richText",
        "articleBody",
        "article_body",
        "article",
        "post",
        "postBody",
        "postContent",
        "markdown",
        "source",
        "text",
        "fullText",
        "full_text",
    ];
    const SUMMARY_KEYS: &[&str] = &["excerpt", "description", "summary"];

    let by_keys = |keys: &[&str]| {
        let mut found = Vec::new();
        for key in keys {
            found.extend(find_all_by_key(page_props, key));
        }
        found.retain(|text| text.len() >= min_len && !is_link_or_code(text));
        found.sort_by_key(|text| std::cmp::Reverse(text.len()));
        found
    };
    let body = by_keys(BODY_KEYS);
    let summaries = by_keys(SUMMARY_KEYS);
    let others: Vec<String> = strings_longest_first(page_props, min_len)
        .into_iter()
        .filter(|text| !body.contains(text) && !summaries.contains(text))
        .collect();
    Candidates {
        body,
        others,
        summaries,
    }
}

/// The page's body content: a named body field, and only when none renders,
/// any other long string. Prose recovered from a compiled module in a named
/// field is not superseded by an unrecognised field (a long keyword list, say),
/// except by an explicit complete Schema.org article body, which is recognised
/// wherever it sits.
fn best_body(candidates: Candidates) -> Option<(String, bool)> {
    match first_rendered_with_origin(candidates.body) {
        Some((text, true)) => Some(
            candidates
                .others
                .iter()
                .find_map(|other| complete_schema_org_body(other))
                .map_or((text, true), |body| (body, false)),
        ),
        found @ Some(_) => found,
        None => first_rendered_with_origin(candidates.others),
    }
}

/// Whether `pageProps` holds page content that renders (summaries do not
/// count, and neither does prose recovered from a compiled script module: it
/// can be only part of the page, so chunk recovery is still worth trying).
/// Shared by [`is_nextjs_metadata_only`] and webpack chunk discovery so the two
/// cannot disagree.
pub(super) fn page_props_have_content(page_props: &serde_json::Value) -> bool {
    best_body(content_candidates(page_props, 200)).is_some_and(|(_, recovered)| !recovered)
}

// ── Metadata-only detection ─────────────────────────────────────────────────

/// Check if the page has `__NEXT_DATA__` with only metadata (no article body).
///
/// Returns `true` if this is a Next.js page where `__NEXT_DATA__` exists but
/// `pageProps` holds no content that renders: no long string, or only
/// summaries, metadata-only JSON-LD or a compiled script module. Used to decide
/// whether content chunk recovery is needed.
pub fn is_nextjs_metadata_only(html: &str) -> bool {
    let document = scraper::Html::parse_document(html);

    let sel = scraper::Selector::parse("script#__NEXT_DATA__").ok();
    let next_data = sel
        .and_then(|s| document.select(&s).next())
        .and_then(|script| {
            let json_text = script.text().collect::<String>();
            serde_json::from_str::<serde_json::Value>(&json_text).ok()
        });

    let Some(next_data) = next_data else {
        return false;
    };

    if let Some(page_props) = next_data.get("props").and_then(|p| p.get("pageProps")) {
        !page_props_have_content(page_props)
    } else {
        true
    }
}

// ── JSX text extraction ─────────────────────────────────────────────────────

/// Extract readable text content from a compiled JSX/MDX webpack chunk.
///
/// Next.js MDX blogs compile article content into webpack chunks containing
/// React JSX calls like:
/// ```text
/// (0,t.jsx)(s.p,{children:"Article text here."})
/// (0,t.jsxs)(s.h2,{id:"section",children:"Section Title"})
/// ```
///
/// Returns `Some(markdown)` if substantial content was extracted (>200 chars),
/// `None` otherwise.
pub fn extract_jsx_text_content(js_source: &str) -> Option<String> {
    const MIN_CONTENT_LEN: usize = 200;

    let mut paragraphs: Vec<String> = Vec::new();
    let mut search_from = 0;

    while search_from < js_source.len() {
        while search_from < js_source.len() && !js_source.is_char_boundary(search_from) {
            search_from += 1;
        }
        if search_from >= js_source.len() {
            break;
        }

        let Some((abs_idx, quote)) = next_children_literal(js_source, search_from) else {
            break;
        };

        if abs_idx >= js_source.len() || !js_source.is_char_boundary(abs_idx) {
            search_from = abs_idx.saturating_add(1);
            continue;
        }

        if let Some(text) = extract_js_string_until(&js_source[abs_idx..], quote) {
            if is_substantial_jsx_text(&text) {
                let mut context_start = abs_idx.saturating_sub(200);
                while context_start < abs_idx && !js_source.is_char_boundary(context_start) {
                    context_start += 1;
                }
                let context = &js_source[context_start..abs_idx];
                // Only the element this text belongs to: whatever precedes the
                // previous element's closing `})` is not its context.
                let context = context.rsplit_once("})").map_or(context, |(_, own)| own);
                paragraphs.push(format_jsx_text(text, context));
            }
            search_from = abs_idx + 1;
        } else {
            search_from = abs_idx + 1;
        }
    }

    if paragraphs.is_empty() {
        return None;
    }

    let content = paragraphs.join("\n\n");
    if content.len() >= MIN_CONTENT_LEN {
        Some(content)
    } else {
        None
    }
}

fn is_substantial_jsx_text(text: &str) -> bool {
    // An identifier that merely begins with "http" is not text either.
    let http_token =
        text.starts_with("http") && text.is_ascii() && !text.contains(char::is_whitespace);
    text.len() >= 15
        && !is_link_or_code(text)
        && !http_token
        && !text.starts_with("data:")
        && !text.starts_with("text-")
        && !text.contains("className")
        && !text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn format_jsx_text(text: String, context: &str) -> String {
    if is_heading_context(context) {
        let level = detect_heading_level(context);
        format!("{} {text}", "#".repeat(level))
    } else if is_list_context(context) {
        format!("- {text}")
    } else if is_blockquote_context(context) {
        format!("> {text}")
    } else if is_code_context(context) {
        if text.len() > 30 {
            format!("```\n{text}\n```")
        } else {
            format!("`{text}`")
        }
    } else {
        text
    }
}

/// Find the next `children: "..."` (or single-quoted) string prop at or after
/// `from`. Returns the byte index just past the opening quote and the quote.
fn next_children_literal(src: &str, from: usize) -> Option<(usize, char)> {
    const KEY: &str = "children:";
    let mut at = from;
    while let Some(found) = src[at..].find(KEY) {
        let after_key = at + found + KEY.len();
        let rest = &src[after_key..];
        let trimmed = rest.trim_start();
        if let Some(quote) = trimmed.chars().next().filter(|c| matches!(c, '"' | '\'')) {
            let value_start = after_key + (rest.len() - trimmed.len()) + 1;
            return Some((value_start, quote));
        }
        at = after_key;
    }
    None
}

#[cfg(test)]
fn extract_js_string_value(s: &str) -> Option<String> {
    extract_js_string_until(s, '"')
}

/// Decode a JS string literal body up to its closing `quote`.
fn extract_js_string_until(s: &str, quote: char) -> Option<String> {
    let mut result = String::new();
    let mut chars = s.chars().peekable();
    let mut escape_next = false;

    while let Some(c) = chars.next() {
        if escape_next {
            match c {
                '"' | '\'' => result.push(c),
                '\\' => result.push('\\'),
                'n' => result.push('\n'),
                't' => result.push('\t'),
                'r' => result.push('\r'),
                'u' => {
                    let mut code = read_hex4(&mut chars);
                    // A high surrogate pairs with the `\uXXXX` that follows it.
                    if let Some(high @ 0xD800..=0xDBFF) = code {
                        let mut ahead = chars.clone();
                        if ahead.next() == Some('\\')
                            && ahead.next() == Some('u')
                            && let Some(low @ 0xDC00..=0xDFFF) = read_hex4(&mut ahead)
                        {
                            chars = ahead;
                            code = Some(0x10000 + ((high - 0xD800) << 10) + (low - 0xDC00));
                        }
                    }
                    if let Some(ch) = code.and_then(char::from_u32) {
                        result.push(ch);
                    }
                }
                _ => {
                    result.push('\\');
                    result.push(c);
                }
            }
            escape_next = false;
        } else if c == quote {
            return Some(result);
        } else if c == '\\' {
            escape_next = true;
        } else {
            result.push(c);
        }
    }

    None
}

/// Read four hex digits from `chars`, or `None` if they are not four hex digits.
fn read_hex4(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> Option<u32> {
    let hex: String = chars.by_ref().take(4).collect();
    u32::from_str_radix(&hex, 16).ok()
}

fn context_tail(context: &str, n: usize) -> &str {
    if context.len() <= n {
        return context;
    }
    // Start on a char boundary: a multibyte char may straddle the cut.
    let mut start = context.len() - n;
    while !context.is_char_boundary(start) {
        start += 1;
    }
    &context[start..]
}

fn is_heading_context(context: &str) -> bool {
    let tail = context_tail(context, 100);
    (1..=6).any(|n| tail.contains(&format!("s.h{n}")))
}

fn detect_heading_level(context: &str) -> usize {
    let tail = context_tail(context, 100);
    (1..=6)
        .find(|&n| tail.contains(&format!("s.h{n}")))
        .unwrap_or(2)
}

fn is_list_context(context: &str) -> bool {
    context_tail(context, 100).contains("s.li")
}

fn is_blockquote_context(context: &str) -> bool {
    context_tail(context, 100).contains("s.blockquote")
}

fn is_code_context(context: &str) -> bool {
    let tail = context_tail(context, 100);
    tail.contains("s.pre") || tail.contains("s.code")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_jsx_text_content_extracts_paragraphs() {
        let jsx = r#"(0,t.jsx)(s.p,{children:"This is a paragraph with enough text to demonstrate that the JSX extraction works correctly for typical blog post content structures in compiled Next.js MDX pages. It needs to exceed the two hundred character minimum threshold set by the extraction function."}),(0,t.jsx)(s.p,{children:"Second paragraph with additional content that helps establish this is a real article and not just metadata or navigation text from the page structure."})"#;
        let result = extract_jsx_text_content(jsx);
        assert!(result.is_some(), "Should extract content from JSX");
        let content = result.unwrap();
        assert!(content.contains("paragraph with enough text"));
        assert!(content.contains("Second paragraph"));
    }

    #[test]
    fn extract_jsx_text_content_detects_headings() {
        let jsx = r#"(0,t.jsx)(s.h2,{id:"tldr",children:"TL;DR - This Heading Is Long Enough"}),(0,t.jsx)(s.p,{children:"This is article content that follows a heading element in the JSX tree. The extraction should format the heading with markdown heading syntax and treat the paragraph as regular text content."})"#;
        let result = extract_jsx_text_content(jsx);
        assert!(result.is_some());
        let content = result.unwrap();
        assert!(
            content.contains("## TL;DR"),
            "Should format h2 as ## heading, got: {content}"
        );
    }

    #[test]
    fn extract_jsx_text_content_handles_escaped_quotes() {
        let jsx = r#"(0,t.jsx)(s.p,{children:"This text has a \"quoted\" word inside it and needs to demonstrate that escaped quote handling works correctly in the JSX string value extraction. The parser must handle backslash-escaped double quotes without terminating the string prematurely, which would cause content truncation."})"#;
        let result = extract_jsx_text_content(jsx);
        assert!(result.is_some());
        assert!(result.unwrap().contains("\"quoted\""));
    }

    #[test]
    fn extract_jsx_text_content_skips_short_strings() {
        let jsx = r#"(0,t.jsx)(s.a,{children:"click"}),(0,t.jsx)(s.span,{children:"icon"})"#;
        assert!(extract_jsx_text_content(jsx).is_none());
    }

    #[test]
    fn extract_jsx_text_content_returns_none_for_no_content() {
        let js = r#"console.log("no jsx here")"#;
        assert!(extract_jsx_text_content(js).is_none());
    }

    #[test]
    fn extract_js_string_value_handles_unicode_escapes() {
        let result = extract_js_string_value(r#"caf\u00e9 au lait" rest"#);
        assert_eq!(result, Some("caf\u{00e9} au lait".to_string()));
    }

    #[test]
    fn extract_js_string_value_handles_simple_string() {
        assert_eq!(
            extract_js_string_value(r#"hello world" rest"#),
            Some("hello world".to_string())
        );
    }

    #[test]
    fn extract_js_string_value_handles_escaped_backslash() {
        assert_eq!(
            extract_js_string_value(r#"path\\to\\file" rest"#),
            Some("path\\to\\file".to_string())
        );
    }

    #[test]
    fn extract_jsx_text_content_survives_multibyte_text_before_the_call() {
        // The context window and its tail both start mid-way through a run of
        // two-byte chars: slicing at a raw byte offset would panic.
        let jsx = format!(
            "{}(0,t.jsx)(s.p,{{children:\"{}\"}})",
            "é".repeat(150),
            "A long paragraph of ordinary prose. ".repeat(8)
        );
        let content = extract_jsx_text_content(&jsx).expect("the paragraph");
        assert!(content.starts_with("A long paragraph"), "{content}");
    }

    #[test]
    fn extract_jsx_text_content_reads_spaced_and_single_quoted_children() {
        let jsx = format!(
            "(0,t.jsx)(s.p,{{children: 'Single quoted paragraph. {}'}})",
            "More prose follows here. ".repeat(10)
        );
        let content = extract_jsx_text_content(&jsx).expect("single-quoted children");
        assert!(content.starts_with("Single quoted paragraph."), "{content}");
    }

    #[test]
    fn extract_jsx_text_content_does_not_leak_a_heading_into_the_next_paragraph() {
        let jsx = format!(
            "(0,t.jsx)(s.h2,{{children:\"A Heading Long Enough\"}}),(0,t.jsx)(s.p,{{children:\"{}\"}})",
            "Body prose that follows the heading. ".repeat(8)
        );
        let content = extract_jsx_text_content(&jsx).expect("content");
        let mut parts = content.split("\n\n");
        assert_eq!(parts.next(), Some("## A Heading Long Enough"));
        assert!(parts.next().is_some_and(|p| p.starts_with("Body prose")));
    }

    #[test]
    fn extract_js_string_value_joins_surrogate_pairs() {
        assert_eq!(
            extract_js_string_value(r#"😀 smile" rest"#),
            Some("\u{1F600} smile".to_string())
        );
    }

    #[test]
    fn is_nextjs_metadata_only_true_for_metadata_only_page() {
        let html = r#"<html><body>
            <script id="__NEXT_DATA__" type="application/json">
            {"props":{"pageProps":{"slug":"test","meta":{"title":"Test","description":"Short desc"}}},"buildId":"abc123"}
            </script>
        </body></html>"#;
        assert!(is_nextjs_metadata_only(html));
    }

    #[test]
    fn is_nextjs_metadata_only_false_for_content_page() {
        let long_content = "word ".repeat(60);
        let html = format!(
            r#"<html><body>
            <script id="__NEXT_DATA__" type="application/json">
            {{"props":{{"pageProps":{{"body":"{long_content}"}}}},"buildId":"abc123"}}
            </script>
        </body></html>"#
        );
        assert!(!is_nextjs_metadata_only(&html));
    }

    #[test]
    fn is_nextjs_metadata_only_false_for_non_nextjs_page() {
        let html = r"<html><body><p>Regular page</p></body></html>";
        assert!(!is_nextjs_metadata_only(html));
    }

    /// MIK-11552: a front page whose only long string is an avatar address has
    /// no body; the address must not be read as the page's content.
    fn front_page_with_only_an_avatar_url() -> String {
        let avatar = format!("https://avatars.example.test/a-/{}", "A".repeat(240));
        format!(
            r#"<html><body><script id="__NEXT_DATA__" type="application/json">
            {{"props":{{"pageProps":{{"newArticles":[{{"title":"First article","user":{{"avatarSmallUrl":"{avatar}"}}}},{{"title":"Second article","user":{{"avatarSmallUrl":"{avatar}"}}}}]}}}}}}
            </script></body></html>"#
        )
    }

    #[test]
    fn a_lone_avatar_url_is_not_the_page_body() {
        let html = front_page_with_only_an_avatar_url();
        let doc = scraper::Html::parse_document(&html);
        let found = try_extract_script_candidate(&doc, "script#__NEXT_DATA__");
        assert!(found.is_none(), "an address was read as content: {found:?}");
    }

    #[test]
    fn a_page_with_only_an_avatar_url_counts_as_metadata_only() {
        assert!(is_nextjs_metadata_only(
            &front_page_with_only_an_avatar_url()
        ));
    }

    fn page_props_html(page_props: &str) -> String {
        format!(
            r#"<html><body><script id="__NEXT_DATA__" type="application/json">{{"props":{{"pageProps":{page_props}}}}}</script></body></html>"#
        )
    }

    #[test]
    fn a_named_body_field_holding_a_lone_url_does_not_beat_a_real_summary() {
        let url = format!("https://img.example.test/{}", "a".repeat(260));
        let summary = format!("A real summary of the page. {}", "More words. ".repeat(20));
        let html = page_props_html(&format!(r#"{{"body":"{url}","description":"{summary}"}}"#));
        let doc = scraper::Html::parse_document(&html);
        let (text, _) = try_extract_script_candidate(&doc, "script#__NEXT_DATA__")
            .expect("the summary should be read");
        assert!(text.contains("A real summary"), "{text}");
        assert!(!text.contains("https://"), "{text}");
    }

    #[test]
    fn a_named_body_field_holding_only_a_lone_url_is_not_the_page() {
        let url = format!("https://img.example.test/{}", "a".repeat(260));
        let html = page_props_html(&format!(r#"{{"body":"{url}"}}"#));
        let doc = scraper::Html::parse_document(&html);
        let found = try_extract_script_candidate(&doc, "script#__NEXT_DATA__");
        assert!(found.is_none(), "an address was read as content: {found:?}");
    }

    #[test]
    fn jsx_text_that_begins_with_an_address_but_is_prose_is_substantial() {
        assert!(is_substantial_jsx_text(
            "https://example.test/guide is where the full text lives"
        ));
        assert!(!is_substantial_jsx_text("https://example.test/guide/page"));
        // An identifier that merely begins with "http" is still not text.
        assert!(!is_substantial_jsx_text("httpClient.config.options"));
    }
}
