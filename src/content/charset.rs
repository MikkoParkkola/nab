// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0

//! Page bytes to text, by the charset the page says it uses (MIK-11453).
//!
//! One function, [`decode_body`], is where a fetched response body becomes
//! text. The order of signals is the WHATWG one: a byte-order mark, then the
//! `charset` parameter of the `Content-Type` header, then UTF-8. An unknown
//! label is no signal. A body that is valid UTF-8 and resolves to UTF-8 comes
//! back borrowed and unchanged, apart from a UTF-8 byte-order mark, which is
//! removed; an invalid byte is replaced by U+FFFD exactly as before.
//!
//! Outside it, on purpose: the Jina Reader reply of the HTML fallback (a
//! service's own UTF-8 text, read through reqwest) and, until MIK-11453 part C,
//! the reply to a submit POST.
//!
//! Not yet read: a charset declared inside the page (a `meta` element) or in an
//! XML declaration; XML stays on the byte-order mark, the header, then UTF-8.
//! A partial (206) body that does not start at byte 0 is decoded like any
//! other (only a user-supplied `Range` header can ask for one): a fragment that
//! happens to begin with a UTF-8 byte-order mark loses it, and one that begins
//! with a UTF-16 mark is read as UTF-16 as a whole. The fragment already
//! carries the partial-content note.

use std::borrow::Cow;

use encoding_rs::{Encoding, REPLACEMENT, UTF_8};

/// The text of `bytes`, decoded by the byte-order mark, else the charset in
/// `content_type` (the raw header value, parameters included; empty when the
/// server sent none), else UTF-8.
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
        Some(encoding) => encoding.decode_without_bom_handling(bytes).0,
        None => String::from_utf8_lossy(bytes),
    }
}

/// The `Content-Type` of an HTML page found by looking at its bytes, with the
/// charset of the original header kept: a page served under an unknown media
/// type still decodes by the charset the server named. The charset is written
/// by its standard name, so what the decoder reads from this value is the very
/// encoding it found in the original header.
pub(crate) fn html_type_keeping_charset(content_type: &str) -> String {
    let named = charset_label(content_type)
        .and_then(|label| Encoding::for_label(label.as_bytes()))
        .filter(|encoding| *encoding != REPLACEMENT);
    match named {
        Some(encoding) => format!("text/html; charset={}", encoding.name()),
        None => "text/html".to_owned(),
    }
}

/// The `charset` parameter of `content_type`, read as the `mime` crate reads a
/// media type (the reading `reqwest` applies on the routes not converted yet).
/// A header that does not parse names no charset. A label in single quotes
/// loses them (they are ordinary characters to the parser).
fn charset_label(content_type: &str) -> Option<String> {
    let Ok(media_type) = content_type.parse::<mime::Mime>() else {
        return content_type.split(';').skip(1).find_map(|parameter| {
            let (name, value) = parameter.split_once('=')?;
            name.trim()
                .eq_ignore_ascii_case("charset")
                .then(|| value.trim().to_owned())
        });
    };
    let label = media_type.get_param(mime::CHARSET)?;
    Some(label.as_str().trim_matches('\'').trim().to_owned())
}

/// The encoding the `charset` parameter of `content_type` names, if it names
/// one nab can decode. UTF-8 is `None` (the default path), and so is the
/// WHATWG "replacement" encoding some legacy labels map to: it would turn the
/// whole page into one replacement character.
fn header_encoding(content_type: &str) -> Option<&'static Encoding> {
    let value = charset_label(content_type)?;
    Encoding::for_label(value.as_bytes())
        .filter(|encoding| *encoding != UTF_8 && *encoding != REPLACEMENT)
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
}
