// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11473: `nab submit` reads the reply by the Content-Type it declares.
//! The form and the reply come from the hermetic bench proxy at a logical
//! public origin; nothing leaves the machine. Every case reads `--format json`
//! and compares the `markdown` field, since the other formats add framing.

#![allow(deprecated)] // cargo_bin deprecation — replacement not yet stable

mod common;

use std::io::Write as _;
use std::sync::Arc;
use std::time::Duration;

use common::bench::{Bench, ORIGIN_URL, PROXY_ENV_VARS, http_bytes_response};
use common::nab;

const FORM: &str = r#"<html><body><form method="get" action="/result"><input name="q" value="v"></form></body></html>"#;

/// A reply: the Content-Type it declares (`None`: no header) and its body.
fn reply(content_type: Option<&'static str>, body: Vec<u8>) -> Bench {
    Bench::with_handler(Arc::new(move |request: &str| {
        let line = request.lines().next().unwrap_or_default();
        if line.contains("/form ") {
            return http_bytes_response("200 OK", Some("text/html"), FORM.as_bytes());
        }
        if line.contains("/result?q=v ") {
            return http_bytes_response("200 OK", content_type, &body);
        }
        http_bytes_response("404 Not Found", Some("text/plain"), b"wrong request")
    }))
}

/// What one `nab submit --format json` run left behind.
struct Run {
    ok: bool,
    stdout: String,
    stderr: String,
}

impl Run {
    /// The `markdown` field of the one JSON document that is all of stdout.
    fn markdown(&self) -> String {
        assert!(
            self.ok,
            "nab submit failed: {}\n{}",
            self.stdout, self.stderr
        );
        let document: serde_json::Value = serde_json::from_str(self.stdout.trim())
            .unwrap_or_else(|e| panic!("stdout is not one JSON document ({e}): {}", self.stdout));
        document["markdown"]
            .as_str()
            .unwrap_or_else(|| panic!("no markdown field: {}", self.stdout))
            .to_owned()
    }
}

fn submit(bench: &Bench) -> Run {
    let mut command = nab();
    for name in PROXY_ENV_VARS {
        command.env_remove(name);
    }
    let output = command
        .env("HTTP_PROXY", bench.url())
        .args(["submit", "--cookies", "none", "--format", "json"])
        .arg(format!("{ORIGIN_URL}/form"))
        .timeout(Duration::from_secs(60))
        .output()
        .expect("nab runs");
    Run {
        ok: output.status.success(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

/// A JSON reply keeps its line breaks and its angle brackets.
#[test]
fn a_json_reply_is_shown_as_json() {
    let body = "{\"a\": 1,\n  \"b\": \"x <i>y</i> z\",\n  \"c\": [1, 2]\n}\n";
    let run = submit(&reply(Some("application/json"), body.as_bytes().to_vec()));
    let markdown = run.markdown();
    assert!(
        markdown.contains("\"a\": 1,\n  \"b\": \"x <i>y</i> z\",\n  \"c\": [1, 2]\n}"),
        "the JSON was reshaped: {markdown:?}\n{}",
        run.stderr
    );
}

/// A plain-text reply keeps its lines and its indentation; a tag-like word is
/// text, not markup.
#[test]
fn a_plain_text_reply_is_shown_as_text() {
    let body = "line one\n  indented two\nline <b>three</b>\n";
    let run = submit(&reply(Some("text/plain"), body.as_bytes().to_vec()));
    let markdown = run.markdown();
    assert!(
        markdown.contains("line one\n  indented two\nline <b>three</b>"),
        "the text was reshaped: {markdown:?}\n{}",
        run.stderr
    );
}

/// A one-page PDF whose content stream is Flate-compressed, so its bytes are
/// binary: a text decode of the body destroys the stream, a raw read keeps it.
/// Valid in form: a font resource, a cross-reference table and `startxref`.
fn compressed_pdf(text: &str) -> Vec<u8> {
    let content = format!("BT /F1 12 Tf 10 100 Td ({text}) Tj ET");
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(content.as_bytes()).expect("deflate");
    let packed = encoder.finish().expect("deflate");
    let mut stream = format!(
        "<< /Filter /FlateDecode /Length {} >>\nstream\n",
        packed.len()
    )
    .into_bytes();
    stream.extend_from_slice(&packed);
    stream.extend_from_slice(b"\nendstream");
    let objects: Vec<Vec<u8>> = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 4 0 R \
          /Resources << /Font << /F1 5 0 R >> >> >>"
            .to_vec(),
        stream,
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
    ];
    let mut pdf = b"%PDF-1.5\n".to_vec();
    let mut offsets = Vec::new();
    for (index, object) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        pdf.extend_from_slice(format!("{} 0 obj\n", index + 1).as_bytes());
        pdf.extend_from_slice(object);
        pdf.extend_from_slice(b"\nendobj\n");
    }
    let xref_at = pdf.len();
    pdf.extend_from_slice(
        format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
    );
    for offset in offsets {
        pdf.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    pdf.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_at}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );
    pdf
}

const PDF_TEXT: &str = "Quarterly receipt number 4711";

/// A PDF reply is read as a PDF, whichever label the server gave it.
#[test]
fn a_pdf_reply_is_read_as_a_pdf_whatever_its_label() {
    for label in [Some("application/pdf"), Some("text/plain"), None] {
        let run = submit(&reply(label, compressed_pdf(PDF_TEXT)));
        let markdown = run.markdown();
        assert!(
            markdown.contains(PDF_TEXT),
            "label {label:?}: the PDF text is missing: {markdown:?}\n{}",
            run.stderr
        );
    }
}

/// With a charset parameter and upper-case letters the type is still read.
#[test]
fn a_declared_type_is_read_with_its_parameters_and_case() {
    let body = "{\"k\":\n  \"v <u>w</u>\"}\n";
    let run = submit(&reply(
        Some("Application/JSON; charset=utf-8"),
        body.as_bytes().to_vec(),
    ));
    let markdown = run.markdown();
    assert!(
        markdown.contains("{\"k\":\n  \"v <u>w</u>\"}"),
        "the JSON was reshaped: {markdown:?}\n{}",
        run.stderr
    );
}

/// No Content-Type, a full document: converted as a page, as before.
#[test]
fn a_headerless_html_document_is_still_a_page() {
    let body = "<!doctype html><html><body><h1>Saved</h1><p>All done.</p></body></html>";
    let run = submit(&reply(None, body.as_bytes().to_vec()));
    let markdown = run.markdown();
    assert!(
        markdown.contains("All done") && !markdown.contains("<p>"),
        "the document was not converted: {markdown:?}\n{}",
        run.stderr
    );
}

/// No Content-Type, a fragment: sniffing finds no document start, so the tags
/// print, exactly as `nab fetch` shows such a body. Pinned so a change shows.
#[test]
fn a_headerless_html_fragment_prints_its_tags() {
    let run = submit(&reply(None, b"<p>Saved</p>".to_vec()));
    let markdown = run.markdown();
    assert!(
        markdown.contains("<p>Saved</p>"),
        "the fragment changed: {markdown:?}\n{}",
        run.stderr
    );
}

/// The same fragment under a declared HTML type, in capitals and with a
/// parameter, is a page: its tags are gone. Together with the headerless case
/// above, this fails if the declared type is dropped on the way to the router.
#[test]
fn a_declared_html_fragment_is_a_page() {
    let run = submit(&reply(
        Some("Text/HTML; charset=utf-8"),
        b"<p>Saved</p>".to_vec(),
    ));
    let markdown = run.markdown();
    assert!(
        markdown.contains("Saved") && !markdown.contains("<p>"),
        "the declared type was not read: {markdown:?}\n{}",
        run.stderr
    );
}

/// `text` as UTF-16 with its byte-order mark.
fn utf16_with_mark(text: &str, big_endian: bool) -> Vec<u8> {
    let mut bytes = if big_endian {
        vec![0xFE, 0xFF]
    } else {
        vec![0xFF, 0xFE]
    };
    for unit in text.encode_utf16() {
        let pair = if big_endian {
            unit.to_be_bytes()
        } else {
            unit.to_le_bytes()
        };
        bytes.extend_from_slice(&pair);
    }
    bytes
}

/// No Content-Type, a full document behind a byte-order mark (UTF-8, UTF-16
/// either way): still a page, rendered. The mark is not part of the signature.
/// The first code seat (11:31 UTC) raised this; a rewrite lost it unseen.
#[test]
fn a_headerless_page_behind_a_byte_order_mark_is_still_a_page() {
    let page = "<!doctype html><html><body><h1>Saved</h1><p>All done.</p></body></html>";
    let mut utf8 = b"\xEF\xBB\xBF".to_vec();
    utf8.extend_from_slice(page.as_bytes());
    for (name, body) in [
        ("UTF-8", utf8),
        ("UTF-16LE", utf16_with_mark(page, false)),
        ("UTF-16BE", utf16_with_mark(page, true)),
    ] {
        let run = submit(&reply(None, body));
        let markdown = run.markdown();
        assert!(
            markdown.contains("All done")
                && !markdown.contains("<p>")
                && !markdown.contains("<!doctype"),
            "{name}: the page behind the mark was not converted: {markdown:?}\n{}",
            run.stderr
        );
    }
}

/// A declared non-UTF-8 charset is honoured exactly once: the byte 0xE9 is an
/// accented e in ISO-8859-1. Dropping the header would print a replacement
/// character, and decoding twice would print "Ã©". Passes today by design; it is
/// here because its absence let a rewrite change behaviour unseen.
#[test]
fn a_declared_latin_charset_is_decoded_once() {
    let run = submit(&reply(
        Some("text/plain; charset=iso-8859-1"),
        b"caf\xE9 au lait\n".to_vec(),
    ));
    let markdown = run.markdown();
    assert!(
        markdown.contains("café au lait"),
        "the charset was lost or applied twice: {markdown:?}\n{}",
        run.stderr
    );
    assert!(
        !markdown.contains('\u{fffd}') && !markdown.contains("Ã"),
        "a replacement or double-decoded character: {markdown:?}"
    );
}

/// No Content-Type, a Latin-1 page that names its charset in a meta element:
/// the page's own declaration is read (MIK-11453 part B) on the submit path too,
/// and the page is decoded once. A guard: it passes on the merged head by
/// design; without the meta reading the accent would print as a replacement
/// character, and decoded twice as "Ã©".
#[test]
fn a_headerless_page_with_a_meta_charset_is_decoded_by_it() {
    let mut page = b"<!doctype html><html><head><meta charset=\"iso-8859-1\"></head><body><h1>Saved</h1><p>caf".to_vec();
    page.push(0xE9);
    page.extend_from_slice(b" au lait is on the way.</p></body></html>");
    let run = submit(&reply(None, page));
    let markdown = run.markdown();
    assert!(
        markdown.contains("café au lait"),
        "the page's own charset was not read: {markdown:?}\n{}",
        run.stderr
    );
    assert!(
        !markdown.contains('\u{fffd}') && !markdown.contains("Ã"),
        "a replacement or double-decoded character: {markdown:?}"
    );
}
