// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Page bytes to text, by the charset the page says it uses (MIK-11453).
//!
//! One function, [`decode_body`], is where a fetched response body becomes
//! text. The order of signals is the WHATWG one: a byte-order mark, then the
//! `charset` parameter of the `Content-Type` header, then (HTML only) a `meta`
//! declaration in the first bytes, then UTF-8. An unknown label is no signal. A body that is valid UTF-8 and resolves to UTF-8 comes
//! back borrowed and unchanged, apart from a UTF-8 byte-order mark, which is
//! removed; an invalid byte is replaced by U+FFFD exactly as before.
//!
//! Outside it, on purpose: the Jina Reader reply of the HTML fallback, which is
//! a service's own UTF-8 text. A submit POST reply does reach it, through the
//! content router (MIK-11473).
//!
//! Not read: a charset declared in an XML declaration (XML stays on the
//! byte-order mark, the header, then UTF-8) and a declaration after the first
//! 1024 bytes of a page. For an HTML page whose header names no charset, a
//! `meta` element in those first bytes is read (MIK-11453 part B): the order is
//! the byte-order mark, the header (UTF-8 included: an explicit UTF-8 header is
//! not overridden), the `meta` declaration, then UTF-8.
//! A partial (206) body that does not start at byte 0 is decoded like any
//! other (only a user-supplied `Range` header can ask for one): a fragment that
//! happens to begin with a UTF-8 byte-order mark loses it, and one that begins
//! with a UTF-16 mark is read as UTF-16 as a whole. The fragment already
//! carries the partial-content note.

use std::borrow::Cow;

use encoding_rs::{Encoding, REPLACEMENT, UTF_8};

/// The text of `bytes`, decoded by the byte-order mark, else the charset in
/// `content_type` (the raw header value, parameters included; empty when the
/// server sent none), else (an HTML page whose header names no usable charset
/// only) a `meta` declaration near the top of the page, else UTF-8; see the
/// module documentation for the precedence.
// Public only so nab's own programs (the CLI and the MCP server) can call it;
// hidden from the docs and not a supported library item (operator ruling,
// 2026-12-18).
#[doc(hidden)]
#[must_use]
pub fn decode_body<'a>(bytes: &'a [u8], content_type: &str) -> Cow<'a, str> {
    if let Some((encoding, bom_len)) = Encoding::for_bom(bytes) {
        let rest = &bytes[bom_len..];
        return if encoding == UTF_8 {
            String::from_utf8_lossy(rest)
        } else {
            encoding.decode_without_bom_handling(rest).0
        };
    }
    match header_encoding(content_type) {
        // The server named the charset (UTF-8 included): the page's own
        // declaration is not consulted.
        Some(encoding) if encoding == UTF_8 => String::from_utf8_lossy(bytes),
        Some(encoding) => encoding.decode_without_bom_handling(bytes).0,
        None => match meta_encoding_for(bytes, content_type) {
            Some(encoding) if encoding == UTF_8 => String::from_utf8_lossy(bytes),
            Some(encoding) => encoding.decode_without_bom_handling(bytes).0,
            None => String::from_utf8_lossy(bytes),
        },
    }
}

/// The charset an HTML page declares in its first bytes, when the header named
/// none; `None` for any other media type. The media type is read as its text
/// before the first semicolon, so parameters the strict parser rejects do not
/// turn the step off for a page that is plainly `text/html`. XHTML is XML: its
/// meta elements do not choose the encoding, so it is not read here.
fn meta_encoding_for(bytes: &[u8], content_type: &str) -> Option<&'static Encoding> {
    let essence = content_type.split(';').next().unwrap_or("").trim();
    essence
        .eq_ignore_ascii_case("text/html")
        .then(|| meta_encoding(bytes))
        .flatten()
}

/// The `Content-Type` of an HTML page found by looking at its bytes, with the
/// charset of the original header kept: a page served under an unknown media
/// type still decodes by the charset the server named. The charset is written
/// by its standard name, so what the decoder reads from this value is the very
/// encoding it found in the original header.
pub(crate) fn html_type_keeping_charset(content_type: &str) -> String {
    match header_encoding(content_type) {
        Some(encoding) => format!("text/html; charset={}", encoding.name()),
        None => "text/html".to_owned(),
    }
}

/// The `charset` parameter of `content_type`, read as the `mime` crate reads a
/// media type (the reading `reqwest` applies on the routes not converted yet).
/// A header that does not parse names no charset. A label in single quotes
/// loses them (they are ordinary characters to the parser).
fn charset_label(content_type: &str) -> Option<String> {
    let media_type: mime::Mime = content_type.parse().ok()?;
    let label = media_type.get_param(mime::CHARSET)?;
    Some(label.as_str().trim_matches('\'').trim().to_owned())
}

/// How many bytes of a page are read for a declaration (the WHATWG window).
const META_WINDOW: usize = 1024;

/// The encoding a page declares in a `meta` element within its first
/// [`META_WINDOW`] bytes: the WHATWG prescan, reduced. Comments are skipped;
/// the first `meta` whose declaration names a usable encoding decides; within
/// one tag the first occurrence of an attribute counts, and a `charset`
/// attribute beats the `http-equiv` pair. A UTF-16 label found here means
/// UTF-8 (a page read this way is ASCII-compatible, so the declaration is
/// wrong), `x-user-defined` means windows-1252, and an unrecognised label, or
/// the replacement encoding, is no declaration. A tag that is not finished
/// inside the window is not read.
fn meta_encoding(bytes: &[u8]) -> Option<&'static Encoding> {
    let window = &bytes[..bytes.len().min(META_WINDOW)];
    let mut at = 0;
    while at < window.len() {
        let rest = &window[at..];
        if rest.starts_with(b"<!--") {
            let end = find(&rest[4..], b"-->")?;
            at += 4 + end + 3;
        } else if is_meta_tag(rest) {
            let (tag, length) = read_tag(&rest[5..])?;
            at += 5 + length;
            if let Some(encoding) = declared_encoding(&tag) {
                return Some(encoding);
            }
        } else if rest.len() > 1 && rest[0] == b'<' && rest[1].is_ascii_alphabetic() {
            let (_, length) = read_tag(&rest[1..])?;
            at += 1 + length;
        } else if rest.len() > 2
            && rest[0] == b'<'
            && rest[1] == b'/'
            && rest[2].is_ascii_alphabetic()
        {
            // An end tag is read like a start tag: a `>` inside a quoted
            // attribute value does not end it.
            let (_, length) = read_tag(&rest[2..])?;
            at += 2 + length;
        } else if rest.len() > 1 && rest[0] == b'<' && matches!(rest[1], b'!' | b'/' | b'?') {
            at += 1 + find(&rest[1..], b">")? + 1;
        } else {
            at += 1;
        }
    }
    None
}

/// Whether `rest` starts with `<meta` followed by whitespace or a slash.
fn is_meta_tag(rest: &[u8]) -> bool {
    rest.len() > 5
        && rest[0] == b'<'
        && rest[1..5].eq_ignore_ascii_case(b"meta")
        && (rest[5].is_ascii_whitespace() || rest[5] == b'/')
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// The attributes of one tag, names lower-cased, first occurrence of a name
/// only, and the number of bytes read up to and including the closing `>`.
/// `None` when the tag is not finished inside the bytes given.
fn read_tag(bytes: &[u8]) -> Option<(Vec<(String, String)>, usize)> {
    let mut attributes: Vec<(String, String)> = Vec::new();
    let mut at = 0;
    loop {
        while at < bytes.len() && (bytes[at].is_ascii_whitespace() || bytes[at] == b'/') {
            at += 1;
        }
        if *bytes.get(at)? == b'>' {
            return Some((attributes, at + 1));
        }
        let name_start = at;
        while at < bytes.len()
            && !bytes[at].is_ascii_whitespace()
            && !matches!(bytes[at], b'=' | b'/' | b'>')
        {
            at += 1;
        }
        let name = String::from_utf8_lossy(&bytes[name_start..at]).to_ascii_lowercase();
        while at < bytes.len() && bytes[at].is_ascii_whitespace() {
            at += 1;
        }
        let mut value = String::new();
        if bytes.get(at) == Some(&b'=') {
            at += 1;
            while at < bytes.len() && bytes[at].is_ascii_whitespace() {
                at += 1;
            }
            let first = *bytes.get(at)?;
            if first == b'"' || first == b'\'' {
                let start = at + 1;
                let end = start + bytes[start..].iter().position(|&b| b == first)?;
                value = String::from_utf8_lossy(&bytes[start..end]).into_owned();
                at = end + 1;
            } else {
                let start = at;
                while at < bytes.len() && !bytes[at].is_ascii_whitespace() && bytes[at] != b'>' {
                    at += 1;
                }
                value = String::from_utf8_lossy(&bytes[start..at]).into_owned();
            }
        }
        if !name.is_empty() && !attributes.iter().any(|(seen, _)| *seen == name) {
            attributes.push((name, value));
        }
    }
}

/// What one `meta` tag declares, if it names an encoding nab can use.
fn declared_encoding(attributes: &[(String, String)]) -> Option<&'static Encoding> {
    let get = |name: &str| {
        attributes
            .iter()
            .find(|(seen, _)| seen == name)
            .map(|(_, value)| value.as_str())
    };
    let label = if let Some(label) = get("charset") {
        label.to_owned()
    } else {
        if !get("http-equiv")?.eq_ignore_ascii_case("content-type") {
            return None;
        }
        label_in_content(get("content")?)?
    };
    let encoding = Encoding::for_label(label.as_bytes())?;
    if encoding == encoding_rs::UTF_16LE || encoding == encoding_rs::UTF_16BE {
        Some(UTF_8)
    } else if encoding == encoding_rs::X_USER_DEFINED {
        Some(encoding_rs::WINDOWS_1252)
    } else if encoding == REPLACEMENT {
        None
    } else {
        Some(encoding)
    }
}

/// The value after `charset=` in the `content` of an `http-equiv` pragma
/// (ASCII spaces around the equals sign allowed, the value bare or quoted with
/// a closing quote). An occurrence of the word that is not followed by an equals
/// sign is skipped and the search goes on.
fn label_in_content(content: &str) -> Option<String> {
    let ascii_space = |c: char| c.is_ascii_whitespace();
    let lower = content.to_ascii_lowercase();
    let mut from = 0;
    while let Some(found) = lower[from..].find("charset") {
        let start = from + found + "charset".len();
        from = start;
        let Some(after) = content[start..]
            .trim_start_matches(ascii_space)
            .strip_prefix('=')
        else {
            continue;
        };
        let after = after.trim_start_matches(ascii_space);
        return match after.chars().next()? {
            quote @ ('"' | '\'') => {
                let inner = &after[1..];
                Some(inner[..inner.find(quote)?].to_owned())
            }
            _ => after
                .split(|c: char| ascii_space(c) || c == ';')
                .next()
                .map(str::to_owned),
        };
    }
    None
}

/// The encoding the `charset` parameter of `content_type` names, if it names
/// one nab can decode (UTF-8 included: an explicit UTF-8 header is a header, and
/// the page's own declaration does not override it). A label nobody knows is
/// no signal, and neither is the WHATWG "replacement" encoding some legacy
/// labels map to: it would turn the whole page into one replacement character.
fn header_encoding(content_type: &str) -> Option<&'static Encoding> {
    let value = charset_label(content_type)?;
    Encoding::for_label(value.as_bytes()).filter(|encoding| *encoding != REPLACEMENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_header_charset_decodes_the_body() {
        // 0xE9 is e-acute in windows-1252 and ISO-8859-1; 0x93 is a curly quote
        // in windows-1252 only.
        let bytes = b"caf\xE9 \x93x\x94";
        for label in [
            "text/html; charset=windows-1252",
            "text/html; charset=ISO-8859-1",
            "text/html;CHARSET=\"windows-1252\"",
            "text/html; charset='latin1'",
        ] {
            let text = decode_body(bytes, label);
            assert!(text.starts_with("café "), "{label}: {text}");
        }
        assert_eq!(
            decode_body(bytes, "text/html; charset=windows-1252"),
            "café \u{201c}x\u{201d}"
        );
        // The ISO-8859-1 label means windows-1252 (WHATWG), so the quotes too.
        assert_eq!(
            decode_body(bytes, "text/html; charset=iso-8859-1"),
            "café \u{201c}x\u{201d}"
        );
    }

    #[test]
    fn a_byte_order_mark_beats_the_header() {
        let mut utf16 = vec![0xFF, 0xFE];
        utf16.extend("hi é".encode_utf16().flat_map(u16::to_le_bytes));
        assert_eq!(
            decode_body(&utf16, "text/html; charset=windows-1252"),
            "hi é"
        );
        let mut utf8 = b"\xEF\xBB\xBF".to_vec();
        utf8.extend("hi é".as_bytes());
        assert_eq!(
            decode_body(&utf8, "text/html; charset=windows-1252"),
            "hi é",
            "a UTF-8 byte-order mark is stripped and wins over a legacy label"
        );
    }

    #[test]
    fn an_unknown_or_absent_label_means_utf8() {
        let bytes = "café".as_bytes();
        for label in [
            "",
            "text/html",
            "text/html; charset=",
            "text/html; charset=klingon",
            "text/html; charset=utf-8",
            "text/html; boundary=charset=latin1",
        ] {
            let text = decode_body(bytes, label);
            assert_eq!(text, "café", "{label}");
            assert!(matches!(text, Cow::Borrowed(_)), "{label}: copied");
        }
        // A legacy label that maps to the replacement encoding is no signal.
        assert_eq!(
            decode_body("café".as_bytes(), "text/html; charset=hz-gb-2312"),
            "café"
        );
    }

    #[test]
    fn a_semicolon_inside_a_quoted_parameter_hides_nothing() {
        let bytes = b"caf\xE9";
        // The charset after a quoted value that holds a semicolon still counts.
        assert_eq!(
            decode_body(bytes, "text/html; title=\"a;b\"; charset=windows-1252"),
            "café"
        );
        // A charset written inside another parameter's quoted value is not one.
        assert_eq!(
            decode_body("café".as_bytes(), "text/html; title=\"x; charset=latin1\""),
            "café"
        );
    }

    #[test]
    fn a_sniffed_html_page_keeps_the_declared_charset() {
        assert_eq!(
            html_type_keeping_charset("application/octet-stream; charset=\"Shift_JIS\""),
            "text/html; charset=Shift_JIS"
        );
        assert_eq!(
            html_type_keeping_charset("application/octet-stream"),
            "text/html"
        );
        // A quoted label that is no label stays none after the round trip: it
        // is not cut at its semicolon into the label before it.
        assert_eq!(
            html_type_keeping_charset("application/octet-stream; charset=\"latin1;x\""),
            "text/html"
        );
    }

    #[test]
    fn quoted_values_and_unfinished_quotes_are_read_as_the_mime_parser_reads_them() {
        let latin = b"caf\xE9";
        let utf8 = "café".as_bytes();
        // There is no quoted-pair in the parser: the backslash is part of the
        // label, which is then no label, so the body is read as UTF-8.
        assert_eq!(
            decode_body(latin, "text/html; charset=\"windows\\-1252\""),
            "caf\u{fffd}"
        );
        // An escaped quote ends the quoted value, and what follows is no
        // parameter: the header names no charset.
        assert_eq!(
            decode_body(latin, "text/html; t=\"a\\\";b\"; charset=windows-1252"),
            "caf\u{fffd}"
        );
        // An unfinished quote takes the rest as its value: no charset follows.
        assert_eq!(
            decode_body(utf8, "text/html; t=\"open; charset=latin1"),
            "café"
        );
        // A quoted value whose closing quote is escaped, or that ends in a
        // backslash, or is never closed, names no charset.
        for value in ["\"windows-1252\\\"", "\"windows-1252\\", "\"windows-1252"] {
            let header = format!("text/html; charset={value}");
            assert_eq!(decode_body(utf8, &header), "café", "{header}");
        }
        // An explicit UTF-8 label survives on the sniffed-HTML route.
        assert_eq!(
            html_type_keeping_charset("application/octet-stream; charset=utf-8"),
            "text/html; charset=UTF-8"
        );
    }

    #[test]
    fn a_header_the_mime_parser_rejects_names_no_charset() {
        let utf8 = "café".as_bytes();
        for header in [
            // Spaces around the equals sign.
            "text/html; charset = latin1",
            // A space before the semicolon.
            "text/html ; charset=latin1",
            // An empty parameter.
            "text/html;; charset=latin1",
            // No media type.
            "charset=latin1",
            "; charset=latin1",
        ] {
            assert_eq!(decode_body(utf8, header), "café", "{header}");
        }
        // A trailing semicolon and no space after the first one are fine.
        let latin = b"caf\xE9";
        for header in [
            "text/html; charset=windows-1252;",
            "text/html;charset=windows-1252",
            "TEXT/HTML; CHARSET=Windows-1252",
        ] {
            assert_eq!(decode_body(latin, header), "café", "{header}");
        }
    }

    #[test]
    fn utf8_with_an_invalid_byte_is_replaced_as_before() {
        let bytes = b"a\xFFb";
        for label in ["", "text/html; charset=utf-8"] {
            assert_eq!(decode_body(bytes, label), String::from_utf8_lossy(bytes));
        }
    }

    #[test]
    fn utf8_bytes_under_a_legacy_label_are_read_as_that_label() {
        // WHATWG: the label wins, whatever the bytes could also be.
        assert_eq!(
            decode_body("é".as_bytes(), "text/html; charset=windows-1252"),
            "Ã©"
        );
    }

    #[test]
    fn east_asian_labels_decode() {
        // "日本" in Shift_JIS.
        assert_eq!(
            decode_body(b"\x93\xFA\x96\x7B", "text/html; charset=Shift_JIS"),
            "日本"
        );
        // "中" in GBK.
        assert_eq!(decode_body(b"\xD6\xD0", "text/plain; charset=gbk"), "中");
    }

    // ── The meta step (MIK-11453 part B) ──────────────────────────────────

    /// An HTML page of the bytes of "café" in windows-1252 (the 0xE9 byte) with
    /// `head` in its head.
    fn page(head: &str) -> Vec<u8> {
        let mut bytes = format!("<html><head>{head}</head><body>caf").into_bytes();
        bytes.extend_from_slice(b"\xE9</body></html>");
        bytes
    }

    /// What the page reads as when the declaration is honoured, and what it
    /// reads as when it is not (UTF-8: the 0xE9 byte is replaced).
    const READ: &str = "<html><head>";
    fn body_text(text: &str) -> &str {
        text.split("<body>").nth(1).unwrap_or(text)
    }

    /// The page with `head` in its head, decoded as owned text (the page is a
    /// temporary, so the borrowed form cannot outlive the statement).
    fn decode(head: &str, content_type: &str) -> String {
        decode_body(&page(head), content_type).into_owned()
    }

    #[test]
    fn a_meta_charset_decodes_an_html_page_the_header_left_open() {
        for head in [
            r#"<meta charset="windows-1252">"#,
            "<meta charset=windows-1252>",
            "<meta charset='windows-1252'>",
            r#"<META CHARSET="WINDOWS-1252">"#,
            r#"<meta charset = "windows-1252">"#,
            r#"<meta http-equiv="Content-Type" content="text/html; charset=windows-1252">"#,
            r#"<meta content="text/html; charset=windows-1252" http-equiv="content-type">"#,
            r#"<meta http-equiv="content-type" content="text/html;charset = 'windows-1252'">"#,
        ] {
            let text = decode(head, "text/html");
            assert!(text.starts_with(READ), "{head}");
            assert_eq!(body_text(&text), "café</body></html>", "{head}");
        }
    }

    #[test]
    fn the_header_beats_a_meta_and_so_does_a_byte_order_mark() {
        let legacy = r#"<meta charset="windows-1252">"#;
        // An explicit UTF-8 header is a header: the meta does not override it.
        let mut utf8 = format!("<html><head>{legacy}</head><body>café").into_bytes();
        utf8.extend_from_slice(b"</body></html>");
        let text = decode_body(&utf8, "text/html; charset=utf-8");
        assert_eq!(body_text(&text), "café</body></html>");
        // A legacy header wins over a meta that says UTF-8.
        let text = decode(
            r#"<meta charset="utf-8">"#,
            "text/html; charset=windows-1252",
        );
        assert_eq!(body_text(&text), "café</body></html>");
        // A byte-order mark wins over both.
        let mut bom = b"\xEF\xBB\xBF".to_vec();
        bom.extend_from_slice(&utf8);
        let text = decode_body(&bom, "text/html");
        assert_eq!(body_text(&text), "café</body></html>");
    }

    #[test]
    fn an_unrecognised_label_falls_through_to_the_next_meta() {
        let head = r#"<meta charset="klingon"><meta charset="windows-1252">"#;
        let text = decode(head, "text/html");
        assert_eq!(body_text(&text), "café</body></html>");
        // Only an unrecognised label: UTF-8, the byte is replaced.
        let text = decode(r#"<meta charset="klingon">"#, "text/html");
        assert_eq!(body_text(&text), "caf\u{fffd}</body></html>");
    }

    #[test]
    fn a_utf16_meta_means_utf8_and_x_user_defined_means_windows_1252() {
        // A UTF-16 declaration in a page that is ASCII-compatible is wrong:
        // the page is read as UTF-8 (the 0xE9 byte is replaced).
        for label in ["utf-16", "utf-16le", "utf-16be"] {
            let head = format!(r#"<meta charset="{label}">"#);
            let text = decode(&head, "text/html");
            assert_eq!(body_text(&text), "caf\u{fffd}</body></html>", "{label}");
        }
        let text = decode(r#"<meta charset="x-user-defined">"#, "text/html");
        assert_eq!(body_text(&text), "café</body></html>");
    }

    #[test]
    fn the_first_attribute_wins_and_a_charset_attribute_beats_the_pragma() {
        for head in [
            r#"<meta charset="windows-1252" charset="utf-8">"#,
            r#"<meta http-equiv="content-type" content="text/html; charset=utf-8" charset="windows-1252">"#,
            r#"<meta charset="windows-1252" http-equiv="content-type" content="text/html; charset=utf-8">"#,
        ] {
            let text = decode(head, "text/html");
            assert_eq!(body_text(&text), "café</body></html>", "{head}");
        }
    }

    #[test]
    fn a_comment_hides_a_declaration_and_the_window_is_1024_bytes() {
        let text = decode(r#"<!-- <meta charset="windows-1252"> -->"#, "text/html");
        assert_eq!(body_text(&text), "caf\u{fffd}</body></html>");
        // A tag that ends inside the first 1024 bytes counts; one that ends
        // after them does not.
        let tag = r#"<meta charset="windows-1252">"#;
        let before = "<html><head>".len();
        let fill_to_edge = 1024 - before - tag.len();
        for (fill, honoured) in [(fill_to_edge, true), (fill_to_edge + 1, false)] {
            let head = format!("{}{tag}", " ".repeat(fill));
            let text = decode(&head, "text/html");
            let expected = if honoured { "café" } else { "caf\u{fffd}" };
            assert_eq!(
                body_text(&text),
                format!("{expected}</body></html>"),
                "{fill}"
            );
        }
    }

    #[test]
    fn only_an_html_page_reads_a_meta() {
        let legacy = page(r#"<meta charset="windows-1252">"#);
        for header in ["text/plain", "application/xml", "application/xhtml+xml", ""] {
            let text = decode_body(&legacy, header);
            assert_eq!(body_text(&text), "caf\u{fffd}</body></html>", "{header}");
        }
        // A header whose parameters the strict parser rejects is still HTML.
        // (Shift_JIS in the rejected header would garble the page: the meta,
        // windows-1252, is what reads it.)
        let text = decode_body(&legacy, "text/html; charset = shift_jis");
        assert_eq!(body_text(&text), "café</body></html>");
    }

    #[test]
    fn a_declaration_that_is_not_well_formed_is_not_read() {
        let replaced = "caf\u{fffd}</body></html>";
        for head in [
            // A quoted pragma value that is never closed.
            r#"<meta http-equiv="content-type" content="text/html; charset='windows-1252">"#,
            // A label made of non-breaking spaces around a real one.
            "<meta charset=\"\u{a0}windows-1252\u{a0}\">",
            // A meta inside a quoted attribute of an end tag.
            r#"</p title="<meta charset=windows-1252>">"#,
        ] {
            let text = decode(head, "text/html");
            assert_eq!(body_text(&text), replaced, "{head}");
        }
        // The word charset without an equals sign does not hide the real one.
        let text = decode(
            r#"<meta http-equiv="content-type" content="text/html; note=charset-hint; charset=windows-1252">"#,
            "text/html",
        );
        assert_eq!(body_text(&text), "café</body></html>");
        // A UTF-16 declaration decides (as UTF-8) before a later legacy one.
        let text = decode(
            r#"<meta charset="utf-16"><meta charset="windows-1252">"#,
            "text/html",
        );
        assert_eq!(body_text(&text), "caf\u{fffd}</body></html>");
    }

    #[test]
    fn no_prefix_of_a_page_panics_or_loops() {
        let page = page(
            r#"<!-- c --><meta http-equiv="content-type" content="text/html; charset='windows-1252'"><p title="a>b"></p><META CHARSET=utf-8 charset='x"#,
        );
        for end in 0..=page.len() {
            let _ = decode_body(&page[..end], "text/html");
        }
    }

    #[test]
    fn a_utf8_page_with_a_utf8_meta_is_returned_borrowed() {
        let utf8 = "<html><head><meta charset=\"utf-8\"></head><body>café</body></html>";
        let text = decode_body(utf8.as_bytes(), "text/html");
        assert_eq!(text, utf8);
        assert!(matches!(text, Cow::Borrowed(_)), "copied");
    }
}
