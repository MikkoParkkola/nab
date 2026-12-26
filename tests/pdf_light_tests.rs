// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Integration tests for the **default-build** light PDF path
//! (`nab::content::pdf_light`), exercised through the public
//! `ContentHandler` / `ContentRouter` API.
//!
//! These tests are the regression guard for issue #195: born-digital PDFs whose
//! text lives in `FlateDecode` (zlib-compressed) content streams were falsely
//! reported as "scanned" because the light extractor only scanned raw bytes.
//!
//! Gated on `not(feature = "pdf")` — when the pdfium feature is enabled a
//! different handler is wired in (`tests/pdf_tests.rs` covers that path), so
//! these assertions about the light handler's messages would not apply.

#![cfg(not(feature = "pdf"))]
// Test output: a skip notice on stderr is fine here.
#![allow(clippy::disallowed_macros)]

use flate2::Compression;
use flate2::write::ZlibEncoder;
use std::fmt::Write as _;
use std::io::Write;

use nab::content::pdf_light::PdfLightHandler;
use nab::content::{ContentHandler, ContentRouter};

// ── Fixture builders ────────────────────────────────────────────────────────

/// Zlib-compress a PDF content-stream body (what `FlateDecode` stores).
fn flate(body: &[u8]) -> Vec<u8> {
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
    enc.write_all(body).unwrap();
    enc.finish().unwrap()
}

/// Build a born-digital PDF whose only text lives in a `FlateDecode` stream.
/// Declares a `/Font` so it classifies as having a text layer.
fn born_digital_flate_pdf(content_stream: &[u8]) -> Vec<u8> {
    let compressed = flate(content_stream);
    let mut pdf = Vec::new();
    pdf.extend_from_slice(b"%PDF-1.5\n");
    pdf.extend_from_slice(b"1 0 obj\n<< /Type /Page >>\nendobj\n");
    pdf.extend_from_slice(
        b"2 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>\nendobj\n",
    );
    pdf.extend_from_slice(b"3 0 obj\n<< /Filter /FlateDecode /Length ");
    pdf.extend_from_slice(compressed.len().to_string().as_bytes());
    pdf.extend_from_slice(b" >>\nstream\n");
    pdf.extend_from_slice(&compressed);
    pdf.extend_from_slice(b"\nendstream\nendobj\n%%EOF");
    pdf
}

/// Build a genuinely image-only PDF: an image `XObject`, no fonts.
fn image_only_pdf() -> Vec<u8> {
    let mut pdf = Vec::new();
    pdf.extend_from_slice(b"%PDF-1.4\n");
    pdf.extend_from_slice(b"1 0 obj\n<< /Type /Page >>\nendobj\n");
    pdf.extend_from_slice(
        b"2 0 obj\n<< /Type /XObject /Subtype /Image /Width 100 /Height 100 /Filter /DCTDecode /Length 8 >>\nstream\n",
    );
    pdf.extend_from_slice(b"\xff\xd8\xff\xe0junk");
    pdf.extend_from_slice(b"\nendstream\nendobj\n%%EOF");
    pdf
}

// ── #195 regression: compressed born-digital extracts text ──────────────────

#[test]
fn flate_born_digital_extracts_text_via_handler() {
    let pdf = born_digital_flate_pdf(b"BT (Compressed body text) Tj ET");
    let md = PdfLightHandler
        .to_markdown(&pdf, "application/pdf")
        .unwrap()
        .markdown;
    assert!(md.contains("Compressed body text"), "got: {md}");
    assert!(
        !md.contains("scanned"),
        "must not mislabel born-digital: {md}"
    );
    assert!(md.contains("text extracted"), "got: {md}");
}

#[test]
fn flate_born_digital_routes_through_content_router() {
    // The default ContentRouter must dispatch application/pdf to the light handler
    // and extract compressed text end-to-end.
    let pdf = born_digital_flate_pdf(b"BT (Routed through ContentRouter) Tj ET");
    let md = ContentRouter::new()
        .convert(&pdf, "application/pdf")
        .unwrap()
        .markdown;
    assert!(md.contains("Routed through ContentRouter"), "got: {md}");
    assert!(!md.contains("scanned"), "got: {md}");
}

// ── Three distinct verdicts (AC #195) ───────────────────────────────────────

#[test]
fn image_only_pdf_reports_scanned_with_ocr_hint() {
    let md = PdfLightHandler
        .to_markdown(&image_only_pdf(), "application/pdf")
        .unwrap()
        .markdown;
    assert!(md.contains("scanned"), "image-only should be scanned: {md}");
    assert!(md.contains("OCR"), "should hint OCR: {md}");
}

#[test]
fn born_digital_without_decodable_text_is_not_scanned() {
    // Font present (text layer) but the stream carries no BT/ET we can decode:
    // must route to the "text layer present" message, never "scanned".
    let pdf = born_digital_flate_pdf(b"q 1 0 0 1 0 0 cm Q"); // graphics ops, no text
    let md = PdfLightHandler
        .to_markdown(&pdf, "application/pdf")
        .unwrap()
        .markdown;
    assert!(
        !md.contains("scanned"),
        "born-digital must not be scanned: {md}"
    );
    assert!(md.contains("text layer present"), "got: {md}");
}

#[test]
fn scanned_and_feature_messages_differ() {
    let image = PdfLightHandler
        .to_markdown(&image_only_pdf(), "application/pdf")
        .unwrap()
        .markdown;
    let born = PdfLightHandler
        .to_markdown(&born_digital_flate_pdf(b"q Q"), "application/pdf")
        .unwrap()
        .markdown;
    assert_ne!(
        image, born,
        "the two failure messages must be distinguishable"
    );
}

// ── Octal escape decoding through the full path (#195 mojibake) ──────────────

#[test]
fn octal_escapes_decode_in_compressed_text() {
    // \050 → '(', \051 → ')' — without decoding these leak as digits.
    let pdf = born_digital_flate_pdf(b"BT (RL\\050x\\051) Tj ET");
    let md = PdfLightHandler
        .to_markdown(&pdf, "application/pdf")
        .unwrap()
        .markdown;
    assert!(md.contains("RL(x)"), "octal escapes should decode: {md}");
    assert!(!md.contains("050"), "raw octal digits leaked: {md}");
}

// ── No regression: uncompressed PDFs still work ─────────────────────────────

#[test]
fn uncompressed_simple_pdf_still_extracts() {
    let pdf = b"%PDF-1.4\n/Type /Page\n/Font /F1\nBT (Plain uncompressed text) Tj ET\n%%EOF";
    let md = PdfLightHandler
        .to_markdown(pdf, "application/pdf")
        .unwrap()
        .markdown;
    assert!(md.contains("Plain uncompressed text"), "got: {md}");
}

// ── Arxiv-shaped synthetic PDF (redistributable) ────────────────────────────

/// Appends `N 0 obj ... endobj`, recording its byte offset for the xref.
fn push_obj(pdf: &mut Vec<u8>, offsets: &mut Vec<(u32, usize)>, num: u32, body: &[u8]) {
    offsets.push((num, pdf.len()));
    pdf.extend_from_slice(format!("{num} 0 obj\n").as_bytes());
    pdf.extend_from_slice(body);
    pdf.extend_from_slice(b"\nendobj\n");
}

/// A Flate stream object body: `<< dict /Filter /FlateDecode /Length n >>`.
fn stream_body(dict: &str, data: &[u8]) -> Vec<u8> {
    let packed = flate(data);
    let mut body = format!(
        "<< {dict} /Filter /FlateDecode /Length {} >>\nstream\n",
        packed.len()
    )
    .into_bytes();
    body.extend_from_slice(&packed);
    body.extend_from_slice(b"\nendstream");
    body
}

/// A valid PDF 1.5 shaped like a typical arXiv paper: the page tree (object 4)
/// and its three pages (5-7) live inside a compressed object stream (8), the
/// file ends in a cross-reference stream (9), and the text uses TJ positioning
/// gaps between words, with one word split across two strings. Returns the
/// bytes and the recorded offsets of every uncompressed object.
fn arxiv_shaped_pdf() -> (Vec<u8>, Vec<(u32, usize)>) {
    let page = "<< /Type /Page /Parent 4 0 R /MediaBox [0 0 612 792] \
                /Resources << /Font << /F1 2 0 R >> >> /Contents 3 0 R >>";
    let embedded = [
        "<< /Type /Pages /Kids [5 0 R 6 0 R 7 0 R] /Count 3 >>".to_string(),
        page.to_string(),
        page.to_string(),
        page.to_string(),
    ];
    let mut header = String::new();
    let mut objects = String::new();
    for (i, obj) in embedded.iter().enumerate() {
        write!(header, "{} {} ", 4 + i, objects.len()).unwrap();
        objects.push_str(obj);
        objects.push('\n');
    }
    let objstm_data = format!("{header}{objects}");

    let mut pdf = b"%PDF-1.5\n".to_vec();
    let mut offsets = Vec::new();
    push_obj(
        &mut pdf,
        &mut offsets,
        1,
        b"<< /Type /Catalog /Pages 4 0 R >>",
    );
    push_obj(
        &mut pdf,
        &mut offsets,
        2,
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Times-Roman >>",
    );
    // "Mem"+"ory" and "Manage"+"ment" are one word each; -333 separates words.
    let text = b"BT /F1 9 Tf 72 720 Td [(Mem) 0 (ory) -333 (Base) -333 (Manage)(ment)] TJ ET";
    push_obj(&mut pdf, &mut offsets, 3, &stream_body("", text));
    let dict = format!("/Type /ObjStm /N 4 /First {}", header.len());
    push_obj(
        &mut pdf,
        &mut offsets,
        8,
        &stream_body(&dict, objstm_data.as_bytes()),
    );

    // Cross-reference stream, /W [1 4 2]: type, offset or objstm number, gen or index.
    let offset32 = |off: usize| u32::try_from(off).expect("fixture offset fits u32");
    let xref_offset = pdf.len();
    let mut rows: Vec<(u8, u32, u16)> = vec![(0, 0, 0xFFFF)];
    for num in 1..=9u32 {
        rows.push(match num {
            4..=7 => (2, 8, u16::try_from(num - 4).unwrap()),
            9 => (1, offset32(xref_offset), 0),
            _ => {
                let off = offsets.iter().find(|(n, _)| *n == num).unwrap().1;
                (1, offset32(off), 0)
            }
        });
    }
    let mut table = Vec::new();
    for (kind, field2, field3) in rows {
        table.push(kind);
        table.extend_from_slice(&field2.to_be_bytes());
        table.extend_from_slice(&field3.to_be_bytes());
    }
    let xref_dict = "/Type /XRef /Size 10 /W [1 4 2] /Root 1 0 R";
    push_obj(&mut pdf, &mut offsets, 9, &stream_body(xref_dict, &table));
    pdf.extend_from_slice(format!("startxref\n{xref_offset}\n%%EOF\n").as_bytes());
    (pdf, offsets)
}

#[test]
fn arxiv_shaped_pdf_is_structurally_valid() {
    let (pdf, offsets) = arxiv_shaped_pdf();
    // Every recorded xref offset must land exactly on its "N 0 obj" header.
    for (num, off) in &offsets {
        let expect = format!("{num} 0 obj");
        assert!(
            pdf[*off..].starts_with(expect.as_bytes()),
            "xref offset {off} does not start object {num}"
        );
    }
    let tail = String::from_utf8_lossy(&pdf[pdf.len() - 32..]).to_string();
    let xref_at = offsets.iter().find(|(n, _)| *n == 9).unwrap().1;
    assert!(
        tail.contains(&format!("startxref\n{xref_at}\n")),
        "startxref: {tail}"
    );
}

#[test]
fn arxiv_shaped_pdf_is_extracted_counted_and_spaced() {
    let (pdf, _) = arxiv_shaped_pdf();
    let result = PdfLightHandler
        .to_markdown(&pdf, "application/pdf")
        .unwrap();
    let md = &result.markdown;
    assert!(
        !md.contains("scanned"),
        "text-layer PDF called scanned: {md}"
    );
    assert_eq!(result.page_count, Some(3), "pages in object stream: {md}");
    assert!(md.contains("3 pages"), "got: {md}");
    // Wide gaps become spaces; a zero gap or adjacent strings stay one word.
    assert!(md.contains("Memory Base Management"), "spacing wrong: {md}");
    assert!(!md.contains("Mem ory"), "split word broken apart: {md}");
    assert!(!md.contains("Manage ment"), "split word broken apart: {md}");
}

// ── Real-paper regression: two-column PDF 1.7 with object streams ───────────

/// Reads a downloaded copy of arXiv:2605.29640 (14 pages, born-digital) from
/// `NAB_PDF_TEXT_LAYER_FIXTURE`, default `/tmp/nab-arxiv-2605.29640.pdf`. The
/// paper is not redistributable, so it is not vendored and the test only runs
/// on request (`cargo test -- --ignored`).
#[test]
#[ignore = "needs a local copy of arXiv 2605.29640 at NAB_PDF_TEXT_LAYER_FIXTURE or /tmp/nab-arxiv-2605.29640.pdf"]
fn real_arxiv_paper_is_text_extracted_not_scanned() {
    let path = std::env::var("NAB_PDF_TEXT_LAYER_FIXTURE")
        .unwrap_or_else(|_| "/tmp/nab-arxiv-2605.29640.pdf".into());
    let pdf = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("SKIPPED: fixture {path} not found");
            return;
        }
        Err(e) => panic!("cannot read fixture {path}: {e}"),
    };
    let result = PdfLightHandler
        .to_markdown(&pdf, "application/pdf")
        .unwrap();
    let md = &result.markdown;
    eprintln!(
        "LOADED {path} ({} bytes) page_count={:?} head={:?}",
        pdf.len(),
        result.page_count,
        md.chars().take(160).collect::<String>()
    );
    assert!(!md.contains("scanned"), "text-layer paper called scanned");
    assert!(
        md.contains("text extracted"),
        "no text extracted: {md:.300}"
    );
    assert!(md.contains("VikingMem"), "title text missing");
    assert_eq!(result.page_count, Some(14), "page count");
}

#[test]
fn non_pdf_bytes_error() {
    assert!(
        PdfLightHandler
            .to_markdown(b"<html>nope</html>", "application/pdf")
            .is_err()
    );
}
