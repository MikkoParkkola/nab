// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Content-type-aware response conversion.
//!
//! Routes HTTP response bytes to the appropriate handler based on
//! the `Content-Type` header. Each handler implements [`ContentHandler`]
//! to convert raw bytes into markdown for LLM consumption.
//!
//! # Supported Content Types
//!
//! | Type | Handler | Feature Flag |
//! |------|---------|-------------|
//! | `text/html`, `application/xhtml+xml` | [`HtmlHandler`] | always |
//! | `application/pdf` | [`PdfHandler`] | `pdf` |
//! | RSS 2.0 and Atom feeds | `feed` | always |
//! | Word, Excel and `PowerPoint` files | `office` | always |
//! | `text/plain`, `application/json`, etc. | [`PlainHandler`] | always |
//!
//! # Example
//!
//! ```rust
//! use nab::content::{ContentRouter, ConversionResult};
//!
//! let router = ContentRouter::new();
//! let html = b"<html><body><h1>Hello</h1></body></html>";
//! let result = router.convert(html, "text/html").unwrap();
//! assert!(result.markdown.contains("Hello"));
//! ```

pub mod budget;
// Public only for nab's own programs; not a supported library item.
#[doc(hidden)]
pub mod charset;
pub(crate) mod depth;
pub mod diff;
pub mod diff_format;
mod feed;
pub mod focus;
pub mod html;
pub mod image;
#[cfg(test)]
pub(crate) mod js_shell_fixtures;
pub mod link_extract;
pub mod list_pages;
mod md_blocks;
pub mod media;
mod more_pages;
pub mod ocr;
mod office;
mod page_reader;
#[cfg(feature = "pdf")]
pub mod pdf;
mod pdf_layout;
pub mod pdf_light;
mod pdf_scan;
pub mod plain;
pub mod quality;
pub mod readability;
pub mod response_classifier;
mod screen_text;
mod script_records;
mod script_text;
pub mod snapshot_store;
pub mod spa_extract;
pub mod structured;
#[cfg(feature = "pdf")]
pub mod table;
#[cfg(feature = "pdf")]
pub mod types;
pub mod video_list;

use anyhow::Result;

/// Metadata about a content conversion result.
#[derive(Debug, Clone)]
pub struct ConversionResult {
    /// The converted markdown content.
    pub markdown: String,
    /// Number of pages (for paginated formats like PDF).
    pub page_count: Option<usize>,
    /// Original content type.
    pub content_type: String,
    /// Conversion time in milliseconds.
    pub elapsed_ms: f64,
    /// Extraction quality score.
    ///
    /// Present for HTML content; `None` for plain-text passthrough and PDF,
    /// where a "quality" signal is not meaningful.
    pub quality: Option<quality::QualityScore>,
    /// Headings the HTML extraction kept with their whole section dropped
    /// (MIK-9504), so callers can say the page lost content. Empty for
    /// non-HTML content and when nothing was dropped.
    pub emptied_sections: Vec<String>,
    /// Notes about the page, for the caller to show beside the screen's own
    /// notices (for example links written to look like a well-known domain).
    /// Empty for plain content and when there is nothing to say. A PDF read by
    /// the built-in reader because the full reader could not (MIK-11447) says
    /// so here, and carries that reader's own warnings beside it.
    pub notices: Vec<String>,
}

/// Converts response bytes into markdown.
///
/// Implementations are stateless and synchronous. The router runs them
/// inside `tokio::task::spawn_blocking` when needed (e.g., for PDF
/// extraction via pdfium FFI).
pub trait ContentHandler: Send + Sync {
    /// MIME types this handler supports (e.g., `["text/html"]`).
    fn supported_types(&self) -> &[&str];

    /// Convert raw response bytes to markdown.
    ///
    /// `content_type` is the full `Content-Type` header value (may include
    /// charset parameters like `; charset=utf-8`).
    ///
    /// # Errors
    ///
    /// Returns an error if conversion fails (e.g., corrupted PDF, decoding error).
    fn to_markdown(&self, bytes: &[u8], content_type: &str) -> Result<ConversionResult>;
}

/// Routes response bytes to the appropriate [`ContentHandler`] based on
/// the `Content-Type` header.
///
/// Dispatch is O(n) over registered handlers. With 3-5 handlers this is
/// negligible (~nanoseconds). Falls back to [`PlainHandler`] for unknown types.
pub struct ContentRouter {
    handlers: Vec<Box<dyn ContentHandler>>,
    html_options: html::HtmlConversionOptions,
    /// Most characters of a PDF's text to give.
    pdf_chars: usize,
}

impl ContentRouter {
    /// Create a router with all available handlers.
    ///
    /// PDF handler is included only when the `pdf` feature flag is enabled.
    #[must_use]
    pub fn new() -> Self {
        #[cfg(feature = "pdf")]
        let handlers: Vec<Box<dyn ContentHandler>> = vec![
            Box::new(pdf::PdfHandler::new()),
            Box::new(html::HtmlHandler),
            Box::new(image::ImageHandler),
            Box::new(plain::PlainHandler),
        ];

        #[cfg(not(feature = "pdf"))]
        let handlers: Vec<Box<dyn ContentHandler>> = vec![
            Box::new(pdf_light::PdfLightHandler),
            Box::new(html::HtmlHandler),
            Box::new(image::ImageHandler),
            Box::new(plain::PlainHandler),
        ];

        Self {
            handlers,
            html_options: html::HtmlConversionOptions::default(),
            pdf_chars: pdf_light::MAX_OUTPUT_CHARS,
        }
    }

    /// Create a router with explicit HTML extraction controls.
    #[must_use]
    pub fn with_html_options(html_options: html::HtmlConversionOptions) -> Self {
        let mut router = Self::new();
        router.html_options = html_options;
        router
    }

    /// Give the whole text of a long PDF, for a file that no context window
    /// has to hold. The limits on scanned and unpacked bytes stay.
    #[doc(hidden)]
    #[must_use]
    pub fn whole_text(mut self) -> Self {
        self.pdf_chars = pdf_light::WHOLE_TEXT;
        self
    }

    /// Find a handler for the given content type and convert the bytes.
    ///
    /// Falls back to HTML if the bytes look like HTML (common for responses
    /// with missing or incorrect `Content-Type`). Ultimate fallback is
    /// [`PlainHandler`].
    ///
    /// # Errors
    ///
    /// Returns an error if the chosen handler fails (e.g., corrupted PDF data).
    pub fn convert(&self, bytes: &[u8], content_type: &str) -> Result<ConversionResult> {
        self.convert_with_url(bytes, content_type, None)
    }

    /// Convert bytes to markdown with the real fetch URL for improved extraction.
    ///
    /// Passing `url` enables URL-aware readability heuristics, which significantly
    /// improves extraction quality for complex sites (`LessWrong`, `Ghost CMS`, `Next.js`
    /// applications). For HTML content the URL is forwarded to [`HtmlHandler`].
    ///
    /// # Errors
    ///
    /// Returns an error if the chosen handler fails (e.g., corrupted PDF data).
    ///
    /// # Example
    ///
    /// ```rust
    /// use nab::content::ContentRouter;
    ///
    /// let router = ContentRouter::new();
    /// let html = b"<html><body><article><h1>Article</h1><p>Body text.</p></article></body></html>";
    /// let result = router.convert_with_url(html, "text/html", Some("https://example.com/article")).unwrap();
    /// assert!(result.markdown.contains("Article"));
    /// ```
    pub fn convert_with_url(
        &self,
        bytes: &[u8],
        content_type: &str,
        url: Option<&str>,
    ) -> Result<ConversionResult> {
        if bytes.starts_with(GZIP_MAGIC) {
            let Some(text) = gunzipped_text(bytes) else {
                // No reader for the declared type can read it: name the file.
                let mut named = plain::PlainHandler.to_markdown(&[], content_type)?;
                named.markdown = plain::file_line(bytes, content_type);
                return Ok(named);
            };
            // "application/gzip" names the packing, not the text inside.
            let mime = content_type.split(';').next().unwrap_or_default().trim();
            let packing = mime.to_ascii_lowercase().ends_with("gzip");
            let inner = if packing { "" } else { content_type };
            let mut read = self.convert_with_url(&text, inner, url)?;
            read.content_type = content_type.to_string();
            return Ok(read);
        }

        let mime = content_type
            .split(';')
            .next()
            .unwrap_or(content_type)
            .trim()
            .to_lowercase();

        let start = std::time::Instant::now();
        if let Some(markdown) = feed::to_markdown(bytes, content_type, url) {
            return Ok(ConversionResult {
                markdown,
                page_count: None,
                content_type: content_type.to_string(),
                elapsed_ms: start.elapsed().as_secs_f64() * 1000.0,
                quality: None,
                emptied_sections: Vec::new(),
                notices: Vec::new(),
            });
        }

        match self.route(bytes, &mime) {
            #[cfg(feature = "pdf")]
            Route::Pdf(_) => pdf::PdfHandler::read(bytes, "application/pdf", self.pdf_chars),
            #[cfg(not(feature = "pdf"))]
            Route::Pdf(_) => pdf_light::read(bytes, "application/pdf", self.pdf_chars),
            Route::Office(file) => {
                let start = std::time::Instant::now();
                Ok(ConversionResult {
                    markdown: office::to_markdown(bytes, file)?,
                    page_count: None,
                    content_type: file.media_type().to_string(),
                    elapsed_ms: start.elapsed().as_secs_f64() * 1000.0,
                    quality: None,
                    emptied_sections: Vec::new(),
                    notices: Vec::new(),
                })
            }
            Route::Html => html::HtmlHandler.to_markdown_with_url_and_options(
                bytes,
                content_type,
                url,
                self.html_options,
            ),
            Route::Handler(index) => self.handlers[index].to_markdown(bytes, content_type),
            Route::HtmlBySniff => html::HtmlHandler.to_markdown_with_url_and_options(
                bytes,
                &charset::html_type_keeping_charset(content_type),
                url,
                self.html_options,
            ),
            Route::Plain => plain::PlainHandler.to_markdown(bytes, content_type),
        }
    }

    /// Where a body goes, from its bytes and lower-cased media type alone:
    /// nothing is converted here, so the decision can be tested for a body of
    /// any size without paying for a conversion.
    fn route(&self, bytes: &[u8], mime: &str) -> Route {
        // A PDF is a PDF whatever the server called it (octet-stream and even
        // text/html are common), so the magic bytes decide before the header.
        if pdf_light::is_pdf(bytes)
            && let Some(index) = self
                .handlers
                .iter()
                .position(|h| h.supported_types().contains(&"application/pdf"))
        {
            return Route::Pdf(index);
        }

        // Office files too are recognised by their bytes first.
        if let Some(file) = office::sniff(bytes, mime) {
            return Route::Office(file);
        }

        // HTML goes through the URL-aware path, and is not subject to the PDF
        // size limit: that check lives in the PDF handler only.
        if mime == "text/html" || mime == "application/xhtml+xml" {
            return Route::Html;
        }

        if let Some(index) = self
            .handlers
            .iter()
            .position(|h| h.supported_types().contains(&mime))
        {
            return Route::Handler(index);
        }

        // Fallback: if bytes look like HTML (common for missing Content-Type)
        if starts_like_html(bytes) {
            return Route::HtmlBySniff;
        }

        // Ultimate fallback: plain text passthrough
        Route::Plain
    }
}

/// The most a packed text may unpack to, which is what a sitemap may hold:
/// <https://www.sitemaps.org/protocol.html>.
const MAX_UNPACKED_BYTES: usize = 52_428_800;

/// How a gzip file starts: its signature and the one compression method it has.
const GZIP_MAGIC: &[u8] = &[0x1f, 0x8b, 0x08];

/// The text in a gzip-packed body the server did not declare as packed, as
/// sites send `sitemap.xml.gz`. `None` for one with no readable text: a packed archive or
/// other binary file, a damaged one, or a text over the 50 MB that the sitemap
/// protocol allows. What it returns is never packed itself, so nothing unpacks twice.
fn gunzipped_text(bytes: &[u8]) -> Option<Vec<u8>> {
    use std::io::Read as _;

    let mut text = Vec::new();
    flate2::read::MultiGzDecoder::new(bytes)
        .take(MAX_UNPACKED_BYTES as u64 + 1)
        .read_to_end(&mut text)
        .ok()?;
    (text.len() <= MAX_UNPACKED_BYTES && !text.contains(&0) && !text.starts_with(GZIP_MAGIC))
        .then_some(text)
}

/// Whether a body, read as text, starts like an HTML document: `<html`, or `<!`
/// not followed by a document type other than HTML or a CDATA start (MIK-11491).
/// A byte-order mark
/// is not part of the signature: a UTF-8 mark is skipped and a UTF-16 body is
/// read as the text it encodes, so a page that starts with a mark is a page
/// (MIK-11473). Only a short prefix is read, kept an even length so a UTF-16 unit
/// is not cut; the original bytes go to the handler, which reads the mark itself.
fn starts_like_html(bytes: &[u8]) -> bool {
    let prefix = &bytes[..bytes.len().min(64)];
    let text = charset::decode_body(prefix, "");
    if text.starts_with("<html") || text.starts_with("<HTML") {
        return true;
    }
    let Some(rest) = text.strip_prefix("<!") else {
        return false;
    };
    // A document type names what the body is: only "html" is a page. A CDATA
    // start is XML source. Any other "<!" (a comment, say) stays a page start.
    if rest.starts_with("[CDATA[") {
        return false;
    }
    match rest.get(..7) {
        Some(word) if word.eq_ignore_ascii_case("doctype") => {
            let name = rest[7..].trim_start_matches(|c: char| c.is_ascii_whitespace());
            // The name ends at ASCII whitespace or ">". "<!DOCTYPE>" has no
            // name and stays a page, as before. A prefix cut so that "html" is
            // not yet ruled out leaves the name unknown, and unknown stays a
            // page too (a name padded past 64 bytes is the limit of that).
            if name.starts_with('>') {
                return true;
            }
            let lower = name.to_ascii_lowercase();
            if lower.len() < 4 {
                return "html".starts_with(&lower);
            }
            let ends = |c: char| c.is_ascii_whitespace() || c == '>';
            lower.starts_with("html") && lower[4..].chars().next().is_none_or(ends)
        }
        _ => true,
    }
}

/// The handler a body is sent to (see [`ContentRouter::route`]).
#[derive(Debug, PartialEq, Eq)]
enum Route {
    /// The PDF handler at this index, chosen by the body's magic bytes.
    Pdf(usize),
    /// The Word, Excel and `PowerPoint` reader, chosen by the body's contents.
    Office(office::OfficeFile),
    /// The HTML handler, chosen by the media type.
    Html,
    /// The handler at this index, chosen by the media type.
    Handler(usize),
    /// The HTML handler, chosen because the bytes look like HTML.
    HtmlBySniff,
    /// The plain-text passthrough.
    Plain,
}

impl Default for ContentRouter {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gzipped(data: &[u8]) -> Vec<u8> {
        use std::io::Write as _;
        let mut packer = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        packer.write_all(data).unwrap();
        packer.finish().unwrap()
    }

    /// MIK-12032 GZ.1: a packed text reads as the text, whatever type names it.
    #[test]
    fn a_packed_text_body_is_read_as_its_text() {
        let map = "<?xml version=\"1.0\"?><urlset><url><loc>/a</loc></url></urlset>";
        for kind in [
            "application/xml",
            "application/gzip",
            "Application/X-GZIP; q=1",
            "application/octet-stream",
            "",
        ] {
            let read = ContentRouter::new()
                .convert(&gzipped(map.as_bytes()), kind)
                .unwrap();
            assert_eq!(read.markdown, map, "{kind}");
            assert_eq!(read.content_type, kind);
        }
        let page = gzipped(b"<html><body><h1>Title</h1><p>Words of the page.</p></body></html>");
        let read = ContentRouter::new()
            .convert(&page, "application/gzip")
            .unwrap();
        assert!(read.markdown.contains("# Title"), "{}", read.markdown);
        assert!(!read.markdown.contains("<h1>"), "{}", read.markdown);
        // The charset the server names still decides the letters.
        let read = ContentRouter::new()
            .convert(&gzipped(b"caf\xe9"), "text/plain; charset=iso-8859-1")
            .unwrap();
        assert_eq!(read.markdown, "caf\u{e9}");
    }

    /// MIK-12032 GZ.2: a packed binary, a damaged body, a twice-packed one and
    /// one that unpacks past the size limit stay one line naming the file.
    #[test]
    fn a_packed_body_that_is_no_readable_text_stays_a_named_file() {
        let whole = gzipped(&b"some words ".repeat(400));
        let over = vec![b' '; MAX_UNPACKED_BYTES + 1];
        for (name, body) in [
            ("archive", gzipped(b"file.txt\0\0\0\0data")),
            ("damaged", whole[..whole.len() - 9].to_vec()),
            ("twice", gzipped(&gzipped(b"words"))),
            // Plain text by the no-zero-byte rule; its signature says otherwise.
            ("without a zero byte", b"\x1f\x8b\x08\x08 1:2 name".to_vec()),
            ("over the limit", gzipped(&over)),
        ] {
            for kind in [
                "application/gzip",
                "text/html",
                "application/pdf",
                "text/xml",
            ] {
                let read = ContentRouter::new().convert(&body, kind).unwrap();
                assert_eq!(
                    read.markdown,
                    format!("[Binary file: {} bytes]", body.len()),
                    "{name} as {kind}"
                );
            }
        }
        let read = ContentRouter::new()
            .convert(&gzipped(&over[1..]), "application/gzip")
            .unwrap();
        assert!(
            !read.markdown.starts_with("[Binary"),
            "a text at the limit is read"
        );
    }

    /// A small valid PDF (real xref offsets) whose one page says `text`.
    fn minimal_pdf(text: &str) -> Vec<u8> {
        use std::fmt::Write as _;

        let content = format!("BT /F1 12 Tf 10 100 Td ({text}) Tj ET");
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 4 0 R \
             /Resources << /Font << /F1 5 0 R >> >> >>"
                .to_string(),
            format!(
                "<< /Length {} >>\nstream\n{content}\nendstream",
                content.len()
            ),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
        ];
        let mut pdf = String::from("%PDF-1.4\n");
        let mut offsets = Vec::new();
        for (index, object) in objects.iter().enumerate() {
            offsets.push(pdf.len());
            let _ = write!(pdf, "{} 0 obj\n{object}\nendobj\n", index + 1);
        }
        let xref_at = pdf.len();
        let _ = write!(pdf, "xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1);
        for offset in offsets {
            let _ = writeln!(pdf, "{offset:010} 00000 n ");
        }
        let _ = write!(
            pdf,
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_at}\n%%EOF\n",
            objects.len() + 1
        );
        pdf.into_bytes()
    }

    #[test]
    // A skip notice on stderr is fine in a test (see clippy.toml).
    #[allow(clippy::disallowed_macros)]
    fn router_detects_pdf_by_magic_bytes_whatever_the_content_type_says() {
        // The CI row that installs pdfium sets NAB_REQUIRE_PDFIUM and builds
        // with the `pdf` feature; without the feature the light reader would
        // pass this test and the row would prove nothing about pdfium.
        #[cfg(not(feature = "pdf"))]
        assert!(
            std::env::var_os("NAB_REQUIRE_PDFIUM").is_none(),
            "NAB_REQUIRE_PDFIUM is set but the pdf feature is off"
        );
        let pdf = minimal_pdf("Magic byte text");
        let served_as = [
            "application/octet-stream",
            "text/plain",
            "",
            "text/html",
            "application/xhtml+xml; charset=utf-8",
        ];
        for ct in served_as {
            let md = match ContentRouter::new().convert(&pdf, ct) {
                Ok(converted) => {
                    // With the `pdf` feature a notice means the built-in
                    // reader answered because the library did not load; the
                    // row that installs the library must fail here, not skip.
                    if cfg!(feature = "pdf") && !converted.notices.is_empty() {
                        assert!(
                            std::env::var_os("NAB_REQUIRE_PDFIUM").is_none(),
                            "NAB_REQUIRE_PDFIUM is set but the built-in reader answered: {:?}",
                            converted.notices
                        );
                        eprintln!("SKIP: pdfium library not installed");
                        return;
                    }
                    converted.markdown
                }
                // With the `pdf` feature the router converts through pdfium. A
                // machine without the library skips, as tests/pdf_tests.rs
                // does; a CI row that installs it sets NAB_REQUIRE_PDFIUM and
                // so fails here instead.
                Err(error)
                    if cfg!(feature = "pdf")
                        && error.to_string().contains("pdfium library not found")
                        && std::env::var_os("NAB_REQUIRE_PDFIUM").is_none() =>
                {
                    eprintln!("SKIP: pdfium library not installed");
                    return;
                }
                Err(error) => panic!("{ct}: {error:#}"),
            };
            assert!(md.contains("Magic byte text"), "{ct}: {md}");
            assert!(
                !md.contains("%PDF-"),
                "{ct}: raw PDF bytes passed through: {md}"
            );
        }
    }

    /// MIK-11447: a cut-off PDF that the full reader cannot open is read by the
    /// built-in reader instead, and the result says so in exactly one notice
    /// (the built-in reader's own warnings are counted apart from it).
    #[cfg(feature = "pdf")]
    #[test]
    fn a_pdf_the_full_reader_cannot_open_is_read_by_the_built_in_reader_with_one_notice() {
        let mut cut = b"%PDF-1.4\n".to_vec();
        cut.resize(100, b'%');
        let result = ContentRouter::new()
            .convert(&cut, "application/pdf")
            .expect("the built-in reader gives a result");
        let fallback: Vec<_> = result
            .notices
            .iter()
            .filter(|n| n.starts_with("The full PDF reader could not read this file"))
            .collect();
        assert_eq!(fallback.len(), 1, "{:?}", result.notices);
        // The row that installs the library must exercise the library's own
        // refusal, not a missing library standing in for it.
        if std::env::var_os("NAB_REQUIRE_PDFIUM").is_some() {
            assert!(fallback[0].contains("Failed to parse PDF"), "{fallback:?}");
        }
    }

    /// MIK-11450 UPB.24: the PDF size limit (50 MiB, checked in the PDF handler)
    /// is the PDF handler's alone. An HTML body larger than that is routed to
    /// the HTML handler, which has no such limit; a body served as a PDF, or
    /// starting like one, goes to the PDF handler whatever its size. This pins
    /// the routing without converting 50 MiB (the HTML conversion alone took
    /// about 18 s per MiB in a debug build, which is why `tests/pdf_tests.rs`
    /// cannot keep a 50 MiB HTML input).
    #[test]
    fn a_body_over_the_pdf_limit_is_routed_by_its_type_not_refused_for_its_size() {
        let router = ContentRouter::new();
        let over_the_pdf_limit = 50 * 1024 * 1024 + 1;
        let mut body = vec![0u8; over_the_pdf_limit];
        assert_eq!(router.route(&body, "text/html"), Route::Html);
        assert_eq!(router.route(&body, "application/xhtml+xml"), Route::Html);

        let advertises_pdf = |index: usize| {
            router.handlers[index]
                .supported_types()
                .contains(&"application/pdf")
        };
        // Served as a PDF: the PDF handler, chosen by its media type.
        match router.route(&body, "application/pdf") {
            Route::Handler(index) => assert!(advertises_pdf(index)),
            other => panic!("served as a PDF, got {other:?}"),
        }
        // PDF magic bytes under another type (HTML included): the PDF handler,
        // chosen by the bytes, whatever the size.
        body[..5].copy_from_slice(b"%PDF-");
        match router.route(&body, "text/html") {
            Route::Pdf(index) => assert!(advertises_pdf(index)),
            other => panic!("PDF magic bytes under text/html, got {other:?}"),
        }
    }

    #[test]
    fn router_dispatches_html_to_html_handler() {
        let router = ContentRouter::new();
        let html = b"<html><body><h1>Title</h1><p>Body text</p></body></html>";
        let result = router.convert(html, "text/html").unwrap();
        assert!(result.markdown.contains("Title"));
        assert!(result.markdown.contains("Body text"));
        assert_eq!(result.content_type, "text/html");
        assert!(result.page_count.is_none());
    }

    #[test]
    fn router_dispatches_xhtml_to_html_handler() {
        let router = ContentRouter::new();
        let xhtml = b"<html><body><p>XHTML content</p></body></html>";
        let result = router.convert(xhtml, "application/xhtml+xml").unwrap();
        assert!(result.markdown.contains("XHTML content"));
    }

    #[test]
    fn router_dispatches_plain_text() {
        let router = ContentRouter::new();
        let text = b"Hello, plain world!";
        let result = router.convert(text, "text/plain").unwrap();
        assert_eq!(result.markdown, "Hello, plain world!");
    }

    #[test]
    fn router_dispatches_json() {
        let router = ContentRouter::new();
        let json = br#"{"key": "value"}"#;
        let result = router.convert(json, "application/json").unwrap();
        assert!(result.markdown.contains(r#""key""#));
    }

    #[test]
    fn router_handles_content_type_with_charset() {
        let router = ContentRouter::new();
        let html = b"<html><body>Charset test</body></html>";
        let result = router.convert(html, "text/html; charset=utf-8").unwrap();
        assert!(result.markdown.contains("Charset test"));
    }

    #[test]
    fn router_decodes_html_found_by_its_bytes_by_the_declared_charset() {
        let router = ContentRouter::new();
        let html = b"<!doctype html><html><body><p>caf\xE9 \x93quoted\x94 words</p></body></html>";
        let result = router
            .convert(html, "application/octet-stream; charset=latin1")
            .unwrap();
        assert!(
            result.markdown.contains("café \u{201c}quoted\u{201d}"),
            "{}",
            result.markdown
        );
        // Converted as HTML (extraction quality is scored), not passed through
        // as plain text.
        assert!(result.quality.is_some());
        assert_eq!(result.content_type, "text/html; charset=windows-1252");
    }

    #[test]
    fn router_falls_back_to_html_for_html_like_bytes() {
        let router = ContentRouter::new();
        let html = b"<!DOCTYPE html><html><body>Fallback</body></html>";
        let result = router.convert(html, "application/octet-stream").unwrap();
        assert!(result.markdown.contains("Fallback"));
    }

    #[test]
    fn router_dispatches_markdown_to_plain_handler() {
        let router = ContentRouter::new();
        let md = b"# Title\n\nParagraph with **bold**.";
        let result = router.convert(md, "text/markdown").unwrap();
        assert!(result.markdown.contains("# Title"));
        assert!(result.markdown.contains("**bold**"));
    }

    #[test]
    fn router_falls_back_to_plain_for_unknown() {
        let router = ContentRouter::new();
        let data = b"Some unknown binary-ish data";
        let result = router.convert(data, "application/octet-stream").unwrap();
        assert!(result.markdown.contains("unknown binary"));
    }

    /// `text` as UTF-16 with its byte-order mark, little- or big-endian.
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

    /// MIK-11473: a body with no Content-Type that is a page behind a byte-order
    /// mark is still a page. The signature is read after the mark (UTF-8) or in
    /// the decoded text (UTF-16, either order), so the page is rendered, not
    /// printed as source.
    #[test]
    fn a_headerless_page_behind_a_byte_order_mark_is_routed_as_html() {
        let router = ContentRouter::new();
        for page in [
            "<!doctype html><p>Saved</p>",
            "<html><body>Saved</body></html>",
        ] {
            let mut utf8 = b"\xEF\xBB\xBF".to_vec();
            utf8.extend_from_slice(page.as_bytes());
            assert_eq!(router.route(&utf8, ""), Route::HtmlBySniff, "UTF-8: {page}");
            assert_eq!(
                router.route(&utf16_with_mark(page, false), ""),
                Route::HtmlBySniff,
                "UTF-16LE: {page}"
            );
            assert_eq!(
                router.route(&utf16_with_mark(page, true), ""),
                Route::HtmlBySniff,
                "UTF-16BE: {page}"
            );
        }
    }

    /// Guard (passes before and after): behind a byte-order mark, text that is
    /// not a page stays plain text, and a page without a mark is still a page.
    #[test]
    fn a_byte_order_mark_does_not_make_plain_text_a_page() {
        let router = ContentRouter::new();
        let mut utf8 = b"\xEF\xBB\xBF".to_vec();
        utf8.extend_from_slice(b"just some words");
        assert_eq!(router.route(&utf8, ""), Route::Plain);
        assert_eq!(
            router.route(&utf16_with_mark("just some words", false), ""),
            Route::Plain
        );
        assert_eq!(
            router.route(b"<!doctype html><p>x</p>", ""),
            Route::HtmlBySniff
        );
    }

    /// The converted page, end to end: the UTF-16 page behind a mark is rendered.
    #[test]
    fn a_headerless_utf16_page_is_rendered() {
        let router = ContentRouter::new();
        let page = utf16_with_mark("<html><body><p>Saved page</p></body></html>", false);
        let result = router.convert(&page, "").unwrap();
        assert!(
            result.markdown.contains("Saved page"),
            "{}",
            result.markdown
        );
        assert!(!result.markdown.contains("<p>"), "{}", result.markdown);
    }

    /// The sniff reads a 64-byte prefix. A character cut at its end must not
    /// change the route: a UTF-8 letter that starts at byte 63 and a UTF-16
    /// surrogate pair cut after its first unit, each behind a page start.
    #[test]
    fn a_character_cut_at_the_end_of_the_sniffed_prefix_does_not_change_the_route() {
        let router = ContentRouter::new();

        let mut utf8 = b"\xEF\xBB\xBF<!doctype html>".to_vec(); // 3 + 15 bytes
        utf8.extend(std::iter::repeat_n(b'a', 64 - 1 - utf8.len()));
        utf8.extend_from_slice("é".as_bytes()); // bytes 63 and 64: cut after the first
        utf8.extend_from_slice(b"<p>x</p>");
        assert!(utf8.len() > 64);
        assert_eq!(router.route(&utf8, ""), Route::HtmlBySniff, "UTF-8");

        // UTF-16LE: mark (2) + 15 units = 32 bytes, then 15 letters = 62 bytes,
        // then a surrogate pair whose first unit ends at byte 64.
        let mut text = String::from("<!doctype html>");
        text.push_str(&"a".repeat(15));
        text.push('😀');
        text.push_str("<p>x</p>");
        let utf16 = utf16_with_mark(&text, false);
        assert_eq!(router.route(&utf16, ""), Route::HtmlBySniff, "UTF-16LE");
    }

    /// MIK-11491: a headerless body whose document type is not HTML (an XML
    /// one, say) is source text, with a mark or without, in any letter case and
    /// in either UTF-16 byte order. A CDATA start is source text too.
    #[test]
    fn a_headerless_document_with_another_document_type_is_plain_text() {
        let router = ContentRouter::new();
        for xml in [
            "<!DOCTYPE invoice><invoice/>",
            "<!doctype invoice><invoice/>",
            "<!DocType  invoice><invoice/>",
            "<!DOCTYPE htmlx><invoice/>",
            "<!DOCTYPE html-invoice><invoice/>",
            "<!DOCTYPE html.x><invoice/>",
            "<!DOCTYPE html\u{1680}x><invoice/>",
            "<![CDATA[<p>x</p>]]>",
        ] {
            assert_eq!(router.route(xml.as_bytes(), ""), Route::Plain, "{xml}");
            let mut marked = b"\xEF\xBB\xBF".to_vec();
            marked.extend_from_slice(xml.as_bytes());
            assert_eq!(router.route(&marked, ""), Route::Plain, "UTF-8 mark: {xml}");
            assert_eq!(
                router.route(&utf16_with_mark(xml, false), ""),
                Route::Plain,
                "UTF-16LE: {xml}"
            );
            assert_eq!(
                router.route(&utf16_with_mark(xml, true), ""),
                Route::Plain,
                "UTF-16BE: {xml}"
            );
        }
    }

    /// Guard (passes before and after): what is a page stays a page, however the
    /// start is spelled, with a mark or without one.
    #[test]
    fn a_headerless_page_start_stays_a_page() {
        let router = ContentRouter::new();
        for page in [
            "<!DOCTYPE html><p>x</p>",
            "<!doctype HTML><p>x</p>",
            "<!DOCTYPE\nhtml><p>x</p>",
            "<!DOCTYPE><p>x</p>",
            "<!DOCTYPE html PUBLIC \"-//W3C//DTD XHTML 1.0//EN\"><p>x</p>",
            "<html><p>x</p>",
            "<HTML><p>x</p>",
            "<!-- note --><html><p>x</p>",
            "<!-- note --><!DOCTYPE invoice><invoice/>",
        ] {
            assert_eq!(
                router.route(page.as_bytes(), ""),
                Route::HtmlBySniff,
                "{page}"
            );
            let mut marked = b"\xEF\xBB\xBF".to_vec();
            marked.extend_from_slice(page.as_bytes());
            assert_eq!(
                router.route(&marked, ""),
                Route::HtmlBySniff,
                "mark: {page}"
            );
        }
    }

    /// A sniffed prefix that ends before the document type's name is complete
    /// leaves the name unknown, and unknown stays a page (the old behaviour).
    #[test]
    fn a_document_type_cut_before_its_name_ends_stays_a_page() {
        let router = ContentRouter::new();
        let padded = format!("<!DOCTYPE{}html><p>x</p>", " ".repeat(60));
        assert_eq!(router.route(padded.as_bytes(), ""), Route::HtmlBySniff);
    }

    /// Pinned as it is today: an XML declaration in front is not a page start,
    /// whatever follows it, so the body is source text.
    #[test]
    fn an_xml_declaration_in_front_keeps_a_body_plain_text() {
        let router = ContentRouter::new();
        for body in [
            "<?xml version=\"1.0\"?><!DOCTYPE invoice><invoice/>",
            "<?xml version=\"1.0\"?><html><p>x</p></html>",
        ] {
            assert_eq!(router.route(body.as_bytes(), ""), Route::Plain, "{body}");
        }
    }
}
