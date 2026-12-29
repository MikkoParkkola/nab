// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Plain text passthrough handler.
//!
//! Handles `text/plain`, `application/json`, and any other text-like
//! content types by passing them through without transformation.

use anyhow::Result;

use super::{ContentHandler, ConversionResult};

/// Passes text content through without transformation.
///
/// Used for `text/plain`, `application/json`, `text/csv`, and as the
/// ultimate fallback for unknown content types.
pub struct PlainHandler;

/// The one line that stands for a body with no text to show.
pub(super) fn file_line(bytes: &[u8], content_type: &str) -> String {
    let kind = content_type.trim_start().to_ascii_lowercase();
    let name = if kind.starts_with("audio/") {
        "Audio"
    } else if kind.starts_with("video/") {
        "Video"
    } else {
        "Binary"
    };
    format!("[{name} file: {} bytes]", bytes.len())
}

impl ContentHandler for PlainHandler {
    fn supported_types(&self) -> &[&str] {
        &[
            "text/plain",
            "text/markdown",
            "application/json",
            "text/csv",
            "text/xml",
            "application/xml",
        ]
    }

    fn to_markdown(&self, bytes: &[u8], content_type: &str) -> Result<ConversionResult> {
        let start = std::time::Instant::now();
        let text = super::charset::decode_body(bytes, content_type);
        // Text holds no U+0000 once its charset is decoded; binary formats have
        // one within their first bytes. UTF-16 that neither a byte-order mark
        // nor the header declares is not decoded, so it counts as binary too.
        let markdown = if text.chars().take(8192).any(|c| c == '\0') {
            file_line(bytes, content_type)
        } else {
            text.into_owned()
        };

        Ok(ConversionResult {
            markdown,
            page_count: None,
            content_type: content_type.to_string(),
            elapsed_ms: start.elapsed().as_secs_f64() * 1000.0,
            quality: None,
            emptied_sections: Vec::new(),
            notices: Vec::new(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passes_plain_text_through() {
        let handler = PlainHandler;
        let text = b"Hello, world!";
        let result = handler.to_markdown(text, "text/plain").unwrap();
        assert_eq!(result.markdown, "Hello, world!");
        assert!(result.page_count.is_none());
    }

    /// MIK-11453 CHS.1: plain text in another charset is decoded by the header.
    #[test]
    fn plain_text_follows_the_header_charset() {
        let result = PlainHandler
            .to_markdown(b"caf\xE9 \x93x\x94", "text/plain; charset=windows-1252")
            .unwrap();
        assert_eq!(result.markdown, "café \u{201c}x\u{201d}");
    }

    #[test]
    fn passes_json_through() {
        let handler = PlainHandler;
        let json = br#"{"key": "value", "num": 42}"#;
        let result = handler.to_markdown(json, "application/json").unwrap();
        assert!(result.markdown.contains(r#""key""#));
        assert!(result.markdown.contains("42"));
    }

    #[test]
    fn handles_empty_input() {
        let handler = PlainHandler;
        let result = handler.to_markdown(b"", "text/plain").unwrap();
        assert_eq!(result.markdown, "");
    }

    #[test]
    fn passes_markdown_through() {
        let handler = PlainHandler;
        let md = b"# Heading\n\nSome **bold** text.";
        let result = handler.to_markdown(md, "text/markdown").unwrap();
        assert!(result.markdown.contains("# Heading"));
        assert!(result.markdown.contains("**bold**"));
    }

    #[test]
    fn handles_non_utf8() {
        let handler = PlainHandler;
        // 0xFF is no UTF-8 byte and no byte-order mark by itself (0xFF 0xFE would
        // be a UTF-16 mark, and then the rest is UTF-16 text).
        let bytes: &[u8] = &[0xff, 0x48, 0x65, 0x6c, 0x6c, 0x6f];
        let result = handler.to_markdown(bytes, "text/plain").unwrap();
        assert!(result.markdown.contains("Hello"));
    }

    /// MIK-11602 AC.3: a binary body is named, never printed as text.
    #[test]
    fn a_binary_body_is_described_not_printed() {
        let ogg = b"OggS\0\x02\0\0\0\0\0\0\0\0\xa6\x44\x92\x5evorbis";
        for (content_type, expected) in [
            ("audio/ogg", "[Audio file: 24 bytes]"),
            ("Video/MP4; codecs=avc1", "[Video file: 24 bytes]"),
            ("application/zip", "[Binary file: 24 bytes]"),
            // A wrong or missing type does not turn the bytes into text.
            ("text/plain", "[Binary file: 24 bytes]"),
            ("", "[Binary file: 24 bytes]"),
        ] {
            let result = PlainHandler.to_markdown(ogg, content_type).unwrap();
            assert_eq!(result.markdown, expected, "{content_type}");
        }
    }

    /// UTF-16 text is full of zero bytes and is still text.
    #[test]
    fn utf16_text_is_not_taken_for_a_binary_body() {
        let result = PlainHandler
            .to_markdown(b"\xff\xfeH\0i\0", "text/plain")
            .unwrap();
        assert_eq!(result.markdown, "Hi");
    }
}
