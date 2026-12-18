//! Structured content builders and server icon constants for `nab-mcp`.
//!
//! Provides zero-allocation helpers for building `structuredContent` JSON maps
//! and the embedded SVG icons used in the MCP `InitializeResult`.

// ─── Constants ───────────────────────────────────────────────────────────────

/// Default character limit for single-URL tool responses (fetch, submit, login).
pub(crate) const TOOL_TRUNCATION_LIMIT: usize = 4000;

/// Character limit for batch preview snippets (`fetch_batch` per-URL).
pub(crate) const BATCH_PREVIEW_LIMIT: usize = 500;

// ─── Truncation helper ────────────────────────────────────────────────────────

/// Truncate markdown to `max_chars`, appending `\n\n... [truncated]` if needed.
pub(crate) fn truncate_markdown(text: &str, max_chars: usize) -> String {
    if text.len() > max_chars {
        let at = text.floor_char_boundary(max_chars);
        format!("{}\n\n... [truncated]", &text[..at])
    } else {
        text.to_string()
    }
}

// ─── structured_content helpers ───────────────────────────────────────────────

/// Build a `structuredContent` map from a fixed-size array of `(key, value)` pairs.
///
/// This is a zero-allocation helper for the common case of building a flat JSON
/// object with a known set of fields at compile time.
pub(crate) fn build_structured<const N: usize>(
    fields: [(&'static str, serde_json::Value); N],
) -> serde_json::Map<String, serde_json::Value> {
    fields
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect()
}

/// Parameters for building a `fetch` tool structured response.
pub(crate) struct FetchStructuredParams<'a> {
    pub url: &'a str,
    pub status: u16,
    pub content_type: &'a str,
    pub markdown: &'a str,
    pub timing_ms: f64,
    pub has_diff: bool,
    pub omitted_sections: usize,
    pub total_sections: usize,
    pub truncated: bool,
    pub full_tokens: usize,
    /// Estimated tokens of the markdown that was returned, reported with
    /// `full_tokens` when the output was cut.
    pub shown_tokens: usize,
    pub response_class: Option<&'a str>,
    pub response_confidence: Option<f32>,
    pub response_reason: Option<&'a str>,
    pub thin_content_detected: bool,
    pub emptied_sections: &'a [String],
    /// Warning text when the download cap cut the response body (not the
    /// token budget); `None` when the body arrived whole.
    pub download_note: Option<&'a str>,
    /// What the fetch screen changed, as one line each; empty when it changed
    /// nothing. Built from the screen's findings, never parsed from the markdown.
    pub screen_notices: &'a [String],
}

/// Build the `structuredContent` map for the `fetch` tool response.
///
/// Includes focus and budget metadata fields when applicable.
pub(crate) fn build_fetch_structured_v2(
    p: &FetchStructuredParams<'_>,
) -> serde_json::Map<String, serde_json::Value> {
    let mut map = build_structured([
        ("url", serde_json::Value::String(p.url.to_string())),
        ("status", serde_json::Value::Number(p.status.into())),
        (
            "content_type",
            serde_json::Value::String(p.content_type.to_string()),
        ),
        ("content", serde_json::Value::String(p.markdown.to_string())),
        (
            "timing_ms",
            serde_json::Value::Number(
                serde_json::Number::from_f64(p.timing_ms).unwrap_or(serde_json::Number::from(0)),
            ),
        ),
        ("has_diff", serde_json::Value::Bool(p.has_diff)),
    ]);

    // Focus metadata (only present when focus was used)
    if p.total_sections > 0 {
        map.insert(
            "omitted_sections".to_string(),
            serde_json::Value::Number(p.omitted_sections.into()),
        );
        map.insert(
            "total_sections".to_string(),
            serde_json::Value::Number(p.total_sections.into()),
        );
    }

    // Budget metadata (only present when truncation occurred)
    if p.truncated {
        map.insert("truncated".to_string(), serde_json::Value::Bool(true));
        map.insert(
            "full_tokens".to_string(),
            serde_json::Value::Number(p.full_tokens.into()),
        );
        map.insert(
            "shown_tokens".to_string(),
            serde_json::Value::Number(p.shown_tokens.into()),
        );
    }

    if let Some(response_class) = p.response_class {
        map.insert(
            "response_class".to_string(),
            serde_json::Value::String(response_class.to_string()),
        );
    }
    if let Some(response_confidence) = p.response_confidence
        && let Some(number) = serde_json::Number::from_f64(f64::from(response_confidence))
    {
        map.insert(
            "response_confidence".to_string(),
            serde_json::Value::Number(number),
        );
    }
    if let Some(response_reason) = p.response_reason {
        map.insert(
            "response_reason".to_string(),
            serde_json::Value::String(response_reason.to_string()),
        );
    }
    if p.thin_content_detected {
        map.insert(
            "thin_content_detected".to_string(),
            serde_json::Value::Bool(true),
        );
    }
    if !p.emptied_sections.is_empty() {
        map.insert(
            "emptied_sections".to_string(),
            serde_json::json!(p.emptied_sections),
        );
    }

    if let Some(note) = p.download_note {
        map.insert("download_note".to_string(), serde_json::json!(note));
    }
    insert_screen_notices(&mut map, p.screen_notices);

    map
}

/// Add the `screen_notices` entry to a structured result: one line each, and
/// only when there is something to say. Every tool that reports notices about
/// a page uses this one rule (MIK-11459). A notice is shown as one clean line:
/// whatever a producer wrote, no line break, control character or
/// bidirectional override reaches the client.
pub(crate) fn insert_screen_notices(
    map: &mut serde_json::Map<String, serde_json::Value>,
    notices: &[String],
) {
    let lines: Vec<String> = notices
        .iter()
        .map(|notice| clean_notice(notice))
        .filter(|line| !line.is_empty())
        .collect();
    if !lines.is_empty() {
        map.insert("screen_notices".to_string(), serde_json::json!(lines));
    }
}

/// A notice as one printable line: whitespace runs (line breaks included)
/// become one space; control characters and bidirectional controls are dropped.
///
/// KEEP IN SYNC BY HAND: the same rule is `one_clean_line` in `src/cmd/mod.rs`
/// (a separate binary crate that cannot reach this one). The two test modules
/// each hold their own copy of the case table; a change to one table or rule
/// has to be made in the other by hand.
pub(crate) fn clean_notice(notice: &str) -> String {
    let kept: String = notice
        .chars()
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .filter(|c| {
            !c.is_control()
                && !matches!(
                    c,
                    '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{2028}' | '\u{2029}'
                )
                && !matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
        })
        .collect();
    kept.split_whitespace().collect::<Vec<_>>().join(" ")
}

// ─── Server icon ─────────────────────────────────────────────────────────────

/// Inline SVG globe icon for light backgrounds (~200 bytes).
///
/// Embedded as a `data:` URI — no external URL required.
/// The SVG renders a simple wireframe globe (circle + meridian ellipse + equator).
pub(crate) const GLOBE_SVG_LIGHT: &str = concat!(
    "data:image/svg+xml;base64,",
    "PHN2ZyB4bWxucz0iaHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmciIHZpZXdCb3g9IjAgMCAzMiAzMiI+",
    "PGNpcmNsZSBjeD0iMTYiIGN5PSIxNiIgcj0iMTQiIGZpbGw9Im5vbmUiIHN0cm9rZT0iIzMzMyIgc3",
    "Ryb2tlLXdpZHRoPSIxLjUiLz48ZWxsaXBzZSBjeD0iMTYiIGN5PSIxNiIgcng9IjYiIHJ5PSIxNCIg",
    "ZmlsbD0ibm9uZSIgc3Ryb2tlPSIjMzMzIiBzdHJva2Utd2lkdGg9IjEuNSIvPjxsaW5lIHgxPSIyIiB",
    "5MT0iMTYiIHgyPSIzMCIgeTI9IjE2IiBzdHJva2U9IiMzMzMiIHN0cm9rZS13aWR0aD0iMS41Ii8+PC",
    "9zdmc+"
);

/// Inline SVG globe icon for dark backgrounds (~200 bytes).
pub(crate) const GLOBE_SVG_DARK: &str = concat!(
    "data:image/svg+xml;base64,",
    "PHN2ZyB4bWxucz0iaHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmciIHZpZXdCb3g9IjAgMCAzMiAzMiI+",
    "PGNpcmNsZSBjeD0iMTYiIGN5PSIxNiIgcj0iMTQiIGZpbGw9Im5vbmUiIHN0cm9rZT0iI2VlZSIgc3",
    "Ryb2tlLXdpZHRoPSIxLjUiLz48ZWxsaXBzZSBjeD0iMTYiIGN5PSIxNiIgcng9IjYiIHJ5PSIxNCIg",
    "ZmlsbD0ibm9uZSIgc3Ryb2tlPSIjZWVlIiBzdHJva2Utd2lkdGg9IjEuNSIvPjxsaW5lIHgxPSIyIiB",
    "5MT0iMTYiIHgyPSIzMCIgeTI9IjE2IiBzdHJva2U9IiNlZWUiIHN0cm9rZS13aWR0aD0iMS41Ii8+PC",
    "9zdmc+"
);

/// Build the server icon list: one light-theme and one dark-theme globe SVG.
///
/// Both icons use scalable SVG with `sizes: ["any"]` so clients can render them
/// at any resolution.  The data URIs embed the image inline — no external
/// requests are needed.
pub(crate) fn server_icons() -> Vec<rust_mcp_sdk::schema::Icon> {
    use rust_mcp_sdk::schema::{Icon, IconTheme};
    vec![
        Icon {
            src: GLOBE_SVG_LIGHT.to_string(),
            mime_type: Some("image/svg+xml".to_string()),
            sizes: vec!["any".to_string()],
            theme: Some(IconTheme::Light),
        },
        Icon {
            src: GLOBE_SVG_DARK.to_string(),
            mime_type: Some("image/svg+xml".to_string()),
            sizes: vec!["any".to_string()],
            theme: Some(IconTheme::Dark),
        },
    ]
}

#[cfg(test)]
mod notice_tests {
    use super::{clean_notice, insert_screen_notices};

    /// The same table is in `notice_line_tests` of `src/cmd/mod.rs`.
    const CASES: [(&str, &str); 6] = [
        ("a\nb", "a b"),
        ("x\u{1b}[31m", "x[31m"),
        ("\u{202E}\u{0007}", ""),
        ("  a \t b  ", "a b"),
        ("a\u{200E}b", "ab"),
        ("a\u{0085}b", "a b"),
    ];

    #[test]
    fn a_notice_is_one_clean_line_for_every_case_of_the_shared_table() {
        for (input, expected) in CASES {
            assert_eq!(clean_notice(input), expected, "input {input:?}");
        }
    }

    fn inserted(notices: &[&str]) -> serde_json::Map<String, serde_json::Value> {
        let owned: Vec<String> = notices.iter().map(|n| (*n).to_string()).collect();
        let mut map = serde_json::Map::new();
        insert_screen_notices(&mut map, &owned);
        map
    }

    #[test]
    fn notices_that_clean_to_nothing_leave_no_entry() {
        let map = inserted(&["", "  \n\t ", "\u{202E}\u{0007}"]);
        assert!(!map.contains_key("screen_notices"));
    }

    #[test]
    fn notices_keep_their_order_and_drop_only_the_empty_ones() {
        let map = inserted(&["first", "\u{0007}", "second\nline"]);
        assert_eq!(
            map["screen_notices"],
            serde_json::json!(["first", "second line"])
        );
    }

    #[test]
    fn an_ordinary_fetch_notice_passes_through_unchanged() {
        let map = inserted(&["Content screen: 1 link rewritten"]);
        assert_eq!(
            map["screen_notices"],
            serde_json::json!(["Content screen: 1 link rewritten"])
        );
    }
}
