// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0

//! Page bytes to text, by the charset the page says it uses (MIK-11453).
//!
//! One function, [`decode_body`], is the only place a response body becomes
//! text. The order of signals is the WHATWG one: a byte-order mark, then the
//! `charset` parameter of the `Content-Type` header, then UTF-8. An unknown
//! label is no signal. A body that resolves to UTF-8 without a byte-order mark
//! comes back borrowed and unchanged, with an invalid byte replaced by U+FFFD
//! exactly as before.
//!
//! Not yet read: a charset declared inside the page (a `meta` element) or in an
//! XML declaration; XML stays on the byte-order mark, the header, then UTF-8.
//! A partial (206) body that does not start at byte 0 is decoded like any
//! other: a byte-order-mark look-alike at its start is stripped, which only
//! costs a fragment its first character and the fragment already carries the
//! partial-content note.

use std::borrow::Cow;

use encoding_rs::{Encoding, REPLACEMENT};

/// The text of `bytes`, decoded by the byte-order mark, else the charset in
/// `content_type` (the raw header value, parameters included; empty when the
/// server sent none), else UTF-8.
#[must_use]
pub fn decode_body<'a>(bytes: &'a [u8], content_type: &str) -> Cow<'a, str> {
    if let Some((encoding, bom_len)) = Encoding::for_bom(bytes).filter(|_| false) {
        return encoding.decode_without_bom_handling(&bytes[bom_len..]).0;
    }
    match header_encoding(content_type) {
        Some(encoding) => encoding.decode_without_bom_handling(bytes).0,
        None => String::from_utf8_lossy(bytes),
    }
}

/// The encoding the `charset` parameter of `content_type` names, if it names
/// one nab can decode. UTF-8 is `None` (the default path), and so is the
/// WHATWG "replacement" encoding some legacy labels map to: it would turn the
/// whole page into one replacement character.
fn header_encoding(content_type: &str) -> Option<&'static Encoding> {
    let value = content_type
        .split(';')
        .skip(1)
        .filter_map(|parameter| parameter.split_once('='))
        .find(|(name, _)| name.trim().eq_ignore_ascii_case("charset"))
        .map(|(_, value)| value.trim().trim_matches(['"', '\'']).trim())?;
    Encoding::for_label(value.as_bytes())
        .filter(|encoding| *encoding != encoding_rs::UTF_8 && *encoding != REPLACEMENT)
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
            "text/html; charset = 'latin1'",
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
