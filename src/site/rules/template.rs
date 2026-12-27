// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Markdown template rendering for site rules.
//!
//! Supports three placeholder forms:
//! - `{field}` — replaced with the extracted field value.
//! - `{field|number}` — field value formatted with K/M suffixes.
//! - `{field|strip_html}` — field value with HTML tags stripped and entities decoded.
//!
//! Lines that still contain an unresolved `{…}` placeholder after substitution
//! are **omitted entirely** from the output.  This cleanly handles optional
//! fields (e.g., a thumbnail that may not exist).
//!
//! Leading/trailing blank lines in the final output are trimmed.
//!
//! # Example
//!
//! ```rust
//! use std::collections::HashMap;
//! use nab::site::rules::template::render;
//!
//! let mut fields = HashMap::new();
//! fields.insert("title".to_string(), "My Video".to_string());
//! fields.insert("author".to_string(), "Alice".to_string());
//!
//! let tmpl = "## {title}\n\nby {author}\n\n[missing field: {thumbnail}]\n";
//! let output = render(tmpl, &fields, "https://example.com");
//!
//! assert!(output.contains("## My Video"));
//! assert!(output.contains("by Alice"));
//! assert!(!output.contains("thumbnail")); // line omitted
//! ```

use std::collections::HashMap;
use std::hash::BuildHasher;

/// Render `template` by substituting extracted `fields`.
///
/// `original_url` is always available as the `{original_url}` placeholder.
pub fn render<S: BuildHasher>(
    template: &str,
    fields: &HashMap<String, String, S>,
    original_url: &str,
) -> String {
    let mut lines: Vec<String> = Vec::new();
    // Set when a line was dropped for a missing field since the last kept line.
    let mut dropped = false;
    for line in template.lines() {
        let Some(rendered) = render_line(line, fields, original_url) else {
            dropped = true;
            continue;
        };
        // A dropped line leaves its blank separators behind; keep one of them.
        // Blank lines in a template whose fields all resolved are untouched.
        let repeats_blank = dropped
            && rendered.trim().is_empty()
            && lines.last().is_some_and(|prev| prev.trim().is_empty());
        dropped = false;
        if !repeats_blank {
            lines.push(rendered);
        }
    }

    trim_blank_edges(&lines)
}

/// Render a single template line, returning `None` if any placeholder cannot
/// be resolved.
///
/// One pass over the template: each placeholder is resolved and its value
/// appended to the output, which is never scanned again, so a value (page
/// text) that contains `{...}` stays literal.
fn render_line<S: BuildHasher>(
    line: &str,
    fields: &HashMap<String, String, S>,
    original_url: &str,
) -> Option<String> {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;

    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        // `{` with no closing brace, or the empty `{}`, is literal text.
        let Some(close) = after.find('}').filter(|&c| c > 0) else {
            out.push('{');
            rest = after;
            continue;
        };
        out.push_str(&resolve_placeholder(&after[..close], fields, original_url)?);
        rest = &after[close + 1..];
    }
    out.push_str(rest);

    Some(out)
}

/// The text a placeholder (`field`, `field|filter`, `original_url`) stands
/// for, or `None` when its field is missing or the filter is unknown.
fn resolve_placeholder<S: BuildHasher>(
    inner: &str,
    fields: &HashMap<String, String, S>,
    original_url: &str,
) -> Option<String> {
    if inner == "original_url" {
        return Some(original_url.to_string());
    }
    if let Some(value) = fields.get(inner) {
        return Some(value.clone());
    }
    // {field|truncate:N} — truncate to N characters at a word boundary.
    if let Some((name, len)) = inner
        .rsplit_once("|truncate:")
        .and_then(|(r, l)| l.parse::<usize>().ok().map(|n| (r, n)))
    {
        return fields.get(name).map(|v| truncate_at_word(v, len));
    }
    let (name, filter) = inner.rsplit_once('|')?;
    let value = fields.get(name)?;
    match filter {
        "number" => Some(format_number(value)),
        "strip_html" => Some(strip_html(value)),
        "uppercase" => Some(value.to_uppercase()),
        "lowercase" => Some(value.to_lowercase()),
        _ => None,
    }
}

/// Strip HTML tags and decode entities the way a browser does (named, decimal
/// and hex references, decoded once: `&amp;lt;` becomes the text `&lt;`).
/// `scraper`'s HTML5 parser does both in linear time; no-break spaces become
/// plain spaces. Control characters other than tab and newline (an `&#27;`
/// ESC would reach the terminal as an escape sequence) become U+FFFD.
fn strip_html(html: &str) -> String {
    scraper::Html::parse_fragment(html)
        .root_element()
        .text()
        .flat_map(str::chars)
        .map(|c| match c {
            '\u{a0}' => ' ',
            '\t' | '\n' => c,
            _ if c.is_control() => '\u{fffd}',
            _ => c,
        })
        .collect()
}

/// Truncate a string to at most `max_chars` characters, cutting at a word
/// boundary.  Appends `…` if truncated.
fn truncate_at_word(value: &str, max_chars: usize) -> String {
    if value.len() <= max_chars {
        return value.to_string();
    }

    // UTF-8–safe boundary, then find last space before it for a clean word cut.
    let safe = value.floor_char_boundary(max_chars);
    let cut = value[..safe].rfind(' ').unwrap_or(safe);

    let mut out = value[..cut].to_string();
    out.push('…');
    out
}

/// Format a numeric string with K/M suffixes.
///
/// Parses the input as `f64` for flexibility (JSON numbers may be floats).
/// Falls back to the raw string on parse failure.
pub fn format_number(value: &str) -> String {
    let Ok(n) = value.parse::<f64>() else {
        return value.to_string();
    };

    if n >= 1_000_000.0 {
        format!("{:.1}M", n / 1_000_000.0)
    } else if n >= 1_000.0 {
        format!("{:.1}K", n / 1_000.0)
    } else if n.fract() == 0.0 && n >= 0.0 {
        // Safe: n is in [0, 1000), whole number — fits in u64 without truncation.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let i = n as u64;
        format!("{i}")
    } else {
        format!("{n:.1}")
    }
}

/// Return `true` if the string contains an unresolved `{…}` placeholder.
///
/// A placeholder is `{` followed by one or more non-`}` characters followed
/// by `}`.  This ignores literal `{}` (empty braces) and braces inside code
/// blocks because those don't appear in our templates.
#[cfg(test)]
fn has_unresolved_placeholder(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'{'
            && let Some(rel) = bytes[i + 1..].iter().position(|&b| b == b'}')
            && rel > 0
        {
            return true;
        }
        i += 1;
    }
    false
}

/// Remove leading and trailing blank lines from a rendered line list.
fn trim_blank_edges(lines: &[String]) -> String {
    let start = lines.iter().position(|l| !l.trim().is_empty()).unwrap_or(0);
    let end = lines
        .iter()
        .rposition(|l| !l.trim().is_empty())
        .map_or(0, |p| p + 1);

    if start >= end {
        return String::new();
    }

    lines[start..end].join("\n")
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn fields(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    // ── format_number ─────────────────────────────────────────────────────────

    #[test]
    fn strip_html_decodes_entities_once() {
        assert_eq!(
            strip_html("<p>&#34;a&#34; &#x27;b&#X2F; &amp;lt; &nbsp;&bogus; &#xZZ; AT&T</p>"),
            "\"a\" 'b/ &lt;  &bogus; &#xZZ; AT&T"
        );
    }

    #[test]
    fn strip_html_replaces_decoded_control_characters() {
        // HTML5 maps &#x9b; to U+203A (printable); a raw U+009B (CSI) is a control.
        assert_eq!(
            strip_html("a&#27;[31mb&#0;c&#x9b;d\u{9b}e\tf\u{1b}g\nh"),
            "a\u{fffd}[31mb\u{fffd}c\u{203a}d\u{fffd}e\tf\u{fffd}g\nh"
        );
    }

    #[test]
    fn strip_html_survives_hostile_ampersands() {
        let hostile = "&".repeat(200_000);
        assert_eq!(strip_html(&hostile).len(), hostile.len());
    }

    #[test]
    fn dropped_lines_leave_no_run_of_blank_lines() {
        let f = fields(&[("a", "one")]);
        let out = render("{a}\n\n### {b}\n\n{b}\n\n---\n\nend", &f, "u");
        assert_eq!(out, "one\n\n---\n\nend");
    }

    #[test]
    fn intentional_blank_lines_and_code_fences_are_unchanged() {
        let f = fields(&[("a", "one")]);
        let template = "{a}\n\n\n```\nx\n\n\ny\n```\n\n\nend";
        assert_eq!(
            render(template, &f, "u"),
            "one\n\n\n```\nx\n\n\ny\n```\n\n\nend"
        );
    }

    #[test]
    fn format_number_below_thousand() {
        assert_eq!(format_number("999"), "999");
        assert_eq!(format_number("0"), "0");
        assert_eq!(format_number("1"), "1");
    }

    #[test]
    fn format_number_thousands_suffix() {
        assert_eq!(format_number("1000"), "1.0K");
        assert_eq!(format_number("1500"), "1.5K");
        assert_eq!(format_number("8800"), "8.8K");
        assert_eq!(format_number("999999"), "1000.0K");
    }

    #[test]
    fn format_number_millions_suffix() {
        assert_eq!(format_number("1000000"), "1.0M");
        assert_eq!(format_number("3800000"), "3.8M");
        assert_eq!(format_number("10000000"), "10.0M");
    }

    #[test]
    fn format_number_non_numeric_passthrough() {
        assert_eq!(format_number("n/a"), "n/a");
        assert_eq!(format_number(""), "");
    }

    #[test]
    fn format_number_float_input() {
        // JSON numbers that come back as floats
        assert_eq!(format_number("8800.0"), "8.8K");
        assert_eq!(format_number("1000000.0"), "1.0M");
    }

    // ── has_unresolved_placeholder ─────────────────────────────────────────────

    #[test]
    fn unresolved_placeholder_detected() {
        assert!(has_unresolved_placeholder("{missing}"));
        assert!(has_unresolved_placeholder("text {field} text"));
        assert!(has_unresolved_placeholder("📊 {likes|number} likes"));
    }

    #[test]
    fn resolved_string_not_detected() {
        assert!(!has_unresolved_placeholder("all good here"));
        assert!(!has_unresolved_placeholder(""));
        assert!(!has_unresolved_placeholder("100 likes · 50 reposts"));
    }

    #[test]
    fn empty_braces_not_detected() {
        assert!(!has_unresolved_placeholder("{}"));
    }

    // ── render_line ────────────────────────────────────────────────────────────

    #[test]
    fn render_line_substitutes_field() {
        let f = fields(&[("author", "Alice")]);
        let result = render_line("by {author}", &f, "https://example.com").unwrap();
        assert_eq!(result, "by Alice");
    }

    #[test]
    fn render_line_omits_when_field_missing() {
        let f = fields(&[("title", "Test")]);
        assert!(render_line("![img]({thumbnail})", &f, "https://example.com").is_none());
    }

    #[test]
    fn render_line_substitutes_original_url() {
        let f = fields(&[]);
        let result = render_line(
            "[Watch]({original_url})",
            &f,
            "https://youtube.com/watch?v=abc",
        )
        .unwrap();
        assert_eq!(result, "[Watch](https://youtube.com/watch?v=abc)");
    }

    #[test]
    fn render_line_substitutes_number_format() {
        let f = fields(&[("likes", "8800")]);
        let result = render_line("📊 {likes|number} likes", &f, "https://x.com").unwrap();
        assert_eq!(result, "📊 8.8K likes");
    }

    #[test]
    fn render_line_omits_when_number_field_missing() {
        let f = fields(&[]);
        assert!(render_line("{views|number} views", &f, "https://x.com").is_none());
    }

    // ── render (full template) ─────────────────────────────────────────────────

    #[test]
    fn render_full_template_all_fields_present() {
        let f = fields(&[
            ("author_handle", "testuser"),
            ("author_name", "Test User"),
            ("text", "Hello World"),
            ("likes", "100"),
            ("retweets", "10"),
            ("replies", "5"),
            ("views", "1000"),
            ("date", "2025-01-01"),
            ("url", "https://x.com/testuser/status/123"),
        ]);
        let tmpl = "## @{author_handle} ({author_name})\n\n{text}\n\n📊 {likes|number} likes\n🕐 {date}\n\n[View on X]({url})\n";
        let output = render(tmpl, &f, "https://x.com/testuser/status/123");

        assert!(output.contains("## @testuser (Test User)"));
        assert!(output.contains("Hello World"));
        assert!(output.contains("📊 100 likes"));
        assert!(output.contains("🕐 2025-01-01"));
        assert!(output.contains("[View on X](https://x.com/testuser/status/123)"));
    }

    #[test]
    fn render_omits_lines_with_missing_optional_fields() {
        let f = fields(&[("title", "A Video"), ("author", "Bob")]);
        let tmpl =
            "## {title}\n\nby {author}\n\n![thumb]({thumbnail})\n\n[Watch]({original_url})\n";
        let output = render(tmpl, &f, "https://youtube.com/watch?v=xyz");

        assert!(output.contains("## A Video"));
        assert!(output.contains("by Bob"));
        assert!(!output.contains("thumbnail")); // line omitted
        assert!(output.contains("[Watch](https://youtube.com/watch?v=xyz)"));
    }

    #[test]
    fn render_trims_leading_and_trailing_blank_lines() {
        let f = fields(&[("title", "T")]);
        let tmpl = "\n\n## {title}\n\n";
        let output = render(tmpl, &f, "https://example.com");
        assert!(!output.starts_with('\n'));
        assert!(!output.ends_with('\n'));
        assert_eq!(output, "## T");
    }

    #[test]
    fn render_multiple_placeholders_on_one_line() {
        let f = fields(&[("first", "Foo"), ("second", "Bar")]);
        let output = render("{first} and {second}", &f, "https://example.com");
        assert_eq!(output, "Foo and Bar");
    }

    #[test]
    fn render_omits_line_when_one_of_two_placeholders_missing() {
        let f = fields(&[("first", "Foo")]);
        let output = render("{first} and {second}", &f, "https://example.com");
        assert_eq!(output, "");
    }

    #[test]
    fn render_number_format_million() {
        let f = fields(&[("views", "3800000")]);
        let output = render("{views|number} views", &f, "https://x.com");
        assert_eq!(output, "3.8M views");
    }

    #[test]
    fn render_empty_template_returns_empty() {
        let f = fields(&[]);
        let output = render("", &f, "https://example.com");
        assert_eq!(output, "");
    }

    // ── truncate filter ───────────────────────────────────────────────────────

    #[test]
    fn render_truncate_filter_shortens_long_text() {
        let f = fields(&[("body", "The quick brown fox jumps over the lazy dog")]);
        let output = render("{body|truncate:20}", &f, "https://example.com");
        assert_eq!(output, "The quick brown fox…");
    }

    #[test]
    fn render_truncate_filter_preserves_short_text() {
        let f = fields(&[("body", "Short")]);
        let output = render("{body|truncate:100}", &f, "https://example.com");
        assert_eq!(output, "Short");
    }

    #[test]
    fn render_truncate_filter_omits_line_when_field_missing() {
        let f = fields(&[]);
        let output = render("{body|truncate:50}", &f, "https://example.com");
        assert_eq!(output, "");
    }

    #[test]
    fn truncate_at_word_cuts_at_space_boundary() {
        assert_eq!(truncate_at_word("hello world foo", 12), "hello world…");
    }

    #[test]
    fn truncate_at_word_no_truncation_when_short() {
        assert_eq!(truncate_at_word("short", 100), "short");
    }

    // ── case filters ──────────────────────────────────────────────────────────

    #[test]
    fn render_uppercase_filter() {
        let f = fields(&[("state", "open")]);
        let output = render("[{state|uppercase}]", &f, "https://example.com");
        assert_eq!(output, "[OPEN]");
    }

    #[test]
    fn render_lowercase_filter() {
        let f = fields(&[("tag", "RUST")]);
        let output = render("#{tag|lowercase}", &f, "https://example.com");
        assert_eq!(output, "#rust");
    }

    // ── values are data, never template (MIK-11320) ───────────────────────────

    /// Render on a thread so an unbounded loop fails the test instead of
    /// hanging the suite.
    fn render_within_2s(template: &'static str, f: HashMap<String, String>) -> String {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(render(template, &f, "https://example.com"));
        });
        rx.recv_timeout(std::time::Duration::from_secs(2))
            .expect("render did not finish: a value was re-scanned as template")
    }

    #[test]
    fn self_referencing_value_terminates_and_stays_literal() {
        let f = fields(&[("text", "{text|strip_html}")]);
        assert_eq!(
            render_within_2s("{text|strip_html}", f),
            "{text|strip_html}"
        );
    }

    #[test]
    fn filter_placeholder_inside_a_value_is_not_expanded() {
        let f = fields(&[("text", "{secret|strip_html}"), ("secret", "S")]);
        assert_eq!(
            render_within_2s("{text|strip_html}", f),
            "{secret|strip_html}"
        );
    }

    #[test]
    fn plain_placeholder_inside_a_value_is_not_expanded() {
        let f = fields(&[("a", "{b}"), ("b", "S")]);
        assert_eq!(render_within_2s("{a}", f), "{b}");
    }

    #[test]
    fn value_naming_its_own_placeholder_does_not_drop_the_line() {
        let f = fields(&[("a", "{a}")]);
        assert_eq!(render_within_2s("{a}", f), "{a}");
    }
}
