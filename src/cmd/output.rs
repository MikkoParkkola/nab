use std::collections::HashSet;
use std::fmt;
use std::fs::File;
use std::io::{self, Write};
use std::path::Path;
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use scraper::{Html, Selector};

use crate::OutputFormat;

static LINK_SELECTOR: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("a[href]").expect("static link selector"));

/// The first failed write to stdout, kept for `run_cli` to report. Later output
/// is dropped: the command finishes its work, so nothing it does after a print
/// (saving a session, posting a form, writing files) is skipped.
static STDOUT_FAILURE: Mutex<Option<io::Error>> = Mutex::new(None);

fn stdout_failure() -> MutexGuard<'static, Option<io::Error>> {
    STDOUT_FAILURE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// Back end of `out!` and `outln!`. Never panics, unlike `print!`.
pub(crate) fn write_stdout_fmt(args: fmt::Arguments<'_>) {
    let mut failure = stdout_failure();
    if failure.is_some() {
        return;
    }
    if let Err(error) = io::stdout().lock().write_fmt(args) {
        *failure = Some(error);
    }
}

/// Flush stdout and take the recorded failure, if any. Called once, when the
/// command is done: a last write with no newline is still buffered until now.
pub(crate) fn finish_stdout() -> Option<io::Error> {
    let mut failure = stdout_failure();
    if failure.is_none()
        && let Err(error) = io::stdout().lock().flush()
    {
        *failure = Some(error);
    }
    failure.take()
}

pub(crate) fn write_stdout(content: &str) -> Result<()> {
    out!("{content}");
    Ok(())
}

/// Write requested output to stderr. Unlike `diag!`, a failed write is an error:
/// the caller asked for this text, so losing it must not look like success.
/// The error carries the cause as text, not as an `io::Error`: `run_cli` exits 0
/// quietly for a broken pipe, which is right for a closed stdout (`| head`) but
/// would report success for a diff nobody received.
pub(crate) fn write_stderr(content: &str) -> Result<()> {
    let mut stderr = io::stderr().lock();
    stderr
        .write_all(content.as_bytes())
        .and_then(|()| stderr.flush())
        .map_err(|error| anyhow::anyhow!("Failed to write to stderr: {error}"))
}

pub(crate) fn write_stdout_line(content: &str) -> Result<()> {
    outln!("{content}");
    Ok(())
}

/// Print a converted body, save it, or (with `links`) list its links.
///
/// `page_url` is the address the body came from, when the caller has it: with
/// `links` it is the base for the lookalike check of the page's links.
pub fn output_body(
    body: &str,
    output_file: Option<&Path>,
    links: bool,
    max_body: usize,
    page_url: Option<&str>,
) -> Result<()> {
    // Save to file if requested (always full, no truncation)
    if let Some(path) = output_file {
        let mut file = File::create(path)?;
        // Body is already converted (via ContentRouter) when markdown mode is active
        file.write_all(body.as_bytes())?;
        write_stdout_line(&format!(
            "💾 Saved {} bytes to {}",
            body.len(),
            path.display()
        ))?;
        return Ok(());
    }

    // Extract links if requested. The list is assembled here from the page's
    // anchors (a label joins the text nodes inside the link), so each line is
    // screened as it will be printed, not only as the page wrote it.
    if links {
        // A link the page writes to imitate a well-known domain is said so.
        // The library's HTML conversion (local: the default options never
        // reach the remote reader) names it in its notices; its markdown is
        // not used. A failure here leaves the list as it is.
        if let Ok(converted) = nab::content::html::HtmlHandler.to_markdown_with_url_and_options(
            body.as_bytes(),
            "text/html",
            page_url,
            nab::content::html::HtmlConversionOptions::default(),
        ) {
            for notice in &converted.notices {
                diag!("⚠️  {notice}");
            }
        } else {
            diag!("note: the check for look-alike links could not read this page");
        }
        let extracted = extract_links(body);
        for (text, href) in &extracted {
            let line = if text.is_empty() {
                href.clone()
            } else {
                format!("[{}]({href})", truncate_text(text, 50))
            };
            write_stdout_line(&nab::security::guard_server_url(&line, "cli_links")?)?;
        }
        write_stdout_line(&format!("\n({} links)", extracted.len()))?;
        return Ok(());
    }

    // Display with optional truncation (UTF-8 safe via floor_char_boundary)
    if max_body > 0 && body.len() > max_body {
        let at = body.floor_char_boundary(max_body);
        write_stdout("\n")?;
        write_stdout(&body[..at])?;
        write_stdout_line("")?;
        write_stdout_line(&format!("\n... [{} more bytes]", body.len() - at))?;
    } else {
        write_stdout("\n")?;
        write_stdout(body)?;
        write_stdout_line("")?;
    }

    Ok(())
}

/// The page's links for the `--links` list: label and destination, each
/// destination once, leaving out `#...` and `javascript:` hrefs. The lookalike
/// check of the same links (`lookalike_link_notices` in src/content/html.rs,
/// another crate) repeats this selection, kept in step by the test
/// `the_warning_names_only_what_the_list_prints`; the notice describes these
/// anchors before the per-link screen in `output_body`, which can still
/// withhold a line.
pub fn extract_links(html: &str) -> Vec<(String, String)> {
    let document = Html::parse_document(html);

    let mut links = Vec::new();
    let mut seen = HashSet::new();

    for element in document.select(&LINK_SELECTOR) {
        if let Some(href) = element.value().attr("href") {
            // Skip anchors, javascript, and duplicates
            if href.starts_with('#') || href.starts_with("javascript:") || seen.contains(href) {
                continue;
            }
            seen.insert(href.to_string());

            let text = element
                .text()
                .collect::<Vec<_>>()
                .join(" ")
                .trim()
                .to_string();

            links.push((text, href.to_string()));
        }
    }

    links
}

pub fn truncate_text(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        let truncated: String = text.chars().take(max.saturating_sub(3)).collect();
        format!("{truncated}...")
    }
}

/// The first line of `--format compact`: status, response bytes and elapsed
/// milliseconds (`200 1234B 57ms`). `nab fetch`, `nab browser` and `nab submit`
/// all print it through this one function.
pub(super) fn compact_line(status: u16, body_len: usize, elapsed: Duration) -> String {
    format!(
        "{status} {body_len}B {:.0}ms",
        elapsed.as_secs_f64() * 1000.0
    )
}

/// The document `--format json` prints: the keys `nab fetch --format json`
/// uses for a response, without its page metadata.
pub(super) fn json_document(
    url: &str,
    status: u16,
    content_type: &str,
    markdown: &str,
    elapsed: Duration,
) -> serde_json::Value {
    serde_json::json!({
        "url": url,
        "status": status,
        "content_type": content_type,
        "markdown": markdown,
        "elapsed_ms": (elapsed.as_secs_f64() * 1000.0 * 10.0).round() / 10.0,
    })
}

/// A line of requested output that is not the result (response headers):
/// stdout in `full`, stderr in `compact` and `json`, so stdout carries only
/// the result.
fn side_line(format: OutputFormat, line: &str) -> Result<()> {
    if matches!(format, OutputFormat::Full) {
        write_stdout_line(line)
    } else {
        write_stderr(&format!("{line}\n"))
    }
}

/// Print the response of a form submission in `format`, `started` being the
/// start of the command and `url` the form's action as screened (never the
/// request URL: a GET form's fields, hidden values included, are in that).
/// `full` prints the headers (when asked) and the markdown body; `compact` the
/// status line and then the body; `json` one object. The server chose every
/// header and the body, so each passes the content screen first (a refusing
/// policy ends the command). The size is the body's size as `nab fetch`
/// counts it, after the client undid any content encoding (gzip, brotli); the
/// page is decoded by the charset the server names, as before.
pub async fn output_response(
    response: reqwest::Response,
    url: &str,
    show_headers: bool,
    format: OutputFormat,
    started: Instant,
) -> Result<()> {
    let status = response.status().as_u16();
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    if show_headers {
        side_line(format, "\nResponse Headers:")?;
        for (key, value) in response.headers() {
            let line = format!("  {}: {}", key, value.to_str().unwrap_or("<binary>"));
            side_line(
                format,
                &nab::security::guard_server_url(&line, "cli_submit_header")?,
            )?;
        }
    }

    // The byte count is the downloaded one, as in `nab fetch`; the text is
    // decoded by the Content-Type charset, as `Response::text` always did, from
    // a response rebuilt from those bytes and the saved status and headers.
    let status_code = response.status();
    let headers = response.headers().clone();
    // A reqwest error carries the request URL, which for a GET form holds its
    // fields; both reads name the screened `url` instead.
    let read_failed = |e: reqwest::Error| {
        anyhow::anyhow!(
            "reading the response from {url} failed: {:#}",
            e.without_url()
        )
    };
    let body = response.bytes().await.map_err(read_failed)?;
    let body_len = body.len();
    let mut rebuilt = http::Response::new(body);
    *rebuilt.status_mut() = status_code;
    *rebuilt.headers_mut() = headers;
    let body_text = reqwest::Response::from(rebuilt)
        .text()
        .await
        .map_err(read_failed)?;
    let elapsed = started.elapsed();
    let router = nab::content::ContentRouter::new();
    let markdown = router.convert(body_text.as_bytes(), "text/html")?.markdown;
    let (markdown, notice) =
        nab::security::guard_fetch_output_with_notice(&markdown, "cli_submit", url)?;
    if let Some(notice) = notice {
        diag!("{notice}");
    }
    match format {
        OutputFormat::Full => output_body(&markdown, None, false, 0, None)?,
        OutputFormat::Compact => {
            write_stdout_line(&compact_line(status, body_len, elapsed))?;
            output_body(&markdown, None, false, 0, None)?;
        }
        OutputFormat::Json => {
            let content_type = nab::security::guard_server_url(&content_type, "cli_submit_header")?;
            let document = json_document(url, status, &content_type, &markdown, elapsed);
            write_stdout_line(&serde_json::to_string(&document)?)?;
        }
    }

    Ok(())
}

/// Write a response body to `path` unchanged.
///
/// Written to a temporary file in the same directory and renamed into place,
/// so a failed write never leaves a truncated file over an existing one.
pub(crate) fn write_file_bytes(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let mut temp = tempfile::NamedTempFile::new_in(dir)
        .with_context(|| format!("Failed to create a temporary file in {}", dir.display()))?;
    temp.write_all(bytes)
        .with_context(|| format!("Failed to write {}", path.display()))?;
    temp.persist(path)
        .with_context(|| format!("Failed to write {}", path.display()))?;
    Ok(())
}

/// Whether an `-o` path asks for text or for the file itself.
///
/// The final extension states the intent: `logo.png` wants the image. Only
/// extensions that clearly name binary content are file destinations; every
/// other name, `notes.md` and `script.py` alike, keeps the text behaviour nab
/// always had.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Destination {
    /// Converted (or raw) text, exactly as before.
    Text,
    /// The response body, byte for byte.
    File,
}

/// Classify an `-o` path by its final extension (ASCII case-insensitive).
pub(crate) fn destination_for(path: &Path) -> Destination {
    // Images, documents, archives, audio, video, fonts, programs and packages.
    const BINARY_EXTENSIONS: &[&str] = &[
        "png", "jpg", "jpeg", "gif", "webp", "avif", "bmp", "ico", "tif", "tiff", "heic", "svg",
        "pdf", "docx", "xlsx", "pptx", "odt", "ods", "odp", "epub", "zip", "gz", "tgz", "bz2",
        "xz", "zst", "7z", "rar", "tar", "mp3", "wav", "ogg", "oga", "flac", "m4a", "aac", "opus",
        "mp4", "m4v", "mov", "webm", "mkv", "avi", "woff", "woff2", "ttf", "otf", "wasm", "exe",
        "dmg", "pkg", "deb", "rpm", "apk", "iso", "bin",
    ];
    match path.extension().and_then(|ext| ext.to_str()) {
        Some(ext)
            if BINARY_EXTENSIONS
                .iter()
                .any(|b| ext.eq_ignore_ascii_case(b)) =>
        {
            Destination::File
        }
        _ => Destination::Text,
    }
}

/// Whether a response body is text or a binary file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BodyClass {
    /// HTML, plain text, JSON, XML, JavaScript and similar.
    Text,
    /// Everything that is not text: images (including SVG), PDF, audio, video, archives.
    Binary,
}

/// Classify a response body from its `Content-Type` and, when the type is
/// missing or generic, from the bytes themselves.
pub(crate) fn body_class(content_type: &str, body: &[u8]) -> BodyClass {
    let mime = content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let is_text_mime = mime.starts_with("text/")
        || matches!(
            mime.as_str(),
            "application/xhtml+xml"
                | "application/json"
                | "application/xml"
                | "application/javascript"
        )
        || ((mime.ends_with("+json") || mime.ends_with("+xml")) && mime != "image/svg+xml");
    let xml_or_generic = matches!(
        mime.as_str(),
        "text/xml" | "application/xml" | "application/octet-stream" | ""
    );
    // An SVG image served under an XML or generic type is still an image.
    if xml_or_generic && has_svg_root(body) {
        return BodyClass::Binary;
    }
    if is_text_mime {
        return BodyClass::Text;
    }
    if mime.is_empty() || mime == "application/octet-stream" {
        return if looks_like_text(body) {
            BodyClass::Text
        } else {
            BodyClass::Binary
        };
    }
    BodyClass::Binary
}

/// Whether the first element of an XML body, after any declaration, comments
/// and doctype, is `<svg`.
fn has_svg_root(body: &[u8]) -> bool {
    let head = String::from_utf8_lossy(&body[..body.len().min(1024)]).to_ascii_lowercase();
    let mut rest = head.trim_start_matches('\u{feff}').trim_start();
    while rest.starts_with("<?") || rest.starts_with("<!") {
        let end = if rest.starts_with("<!--") {
            rest.find("-->").map(|i| i + 3)
        } else {
            rest.find('>').map(|i| i + 1)
        };
        let Some(end) = end else { return false };
        rest = rest[end..].trim_start();
    }
    rest.starts_with("<svg")
}

/// Text when the body is valid UTF-8, or starts with `<` after an optional
/// UTF-8 byte-order mark and ASCII whitespace (HTML in another encoding).
fn looks_like_text(body: &[u8]) -> bool {
    let without_bom = body.strip_prefix(b"\xef\xbb\xbf").unwrap_or(body);
    let first = without_bom.iter().find(|byte| !byte.is_ascii_whitespace());
    first == Some(&b'<') || std::str::from_utf8(body).is_ok()
}

#[cfg(test)]
mod file_output_tests {
    use super::{BodyClass, Destination, body_class, destination_for};
    use std::path::Path;

    #[test]
    fn text_extensions_and_bare_names_are_text_destinations() {
        for name in [
            "notes.md",
            "NOTES.MD",
            "a.markdown",
            "a.txt",
            "page.html",
            "page.HTM",
            "data.json",
            "feed.xml",
            "rows.csv",
            "out",
            "dir/out",
        ] {
            assert_eq!(
                destination_for(Path::new(name)),
                Destination::Text,
                "{name}"
            );
        }
    }

    #[test]
    fn binary_extensions_are_file_destinations() {
        for name in [
            "logo.png",
            "paper.PDF",
            "clip.mp4",
            "archive.tar.gz",
            "x.svg",
            "font.woff2",
            "report.docx",
        ] {
            assert_eq!(
                destination_for(Path::new(name)),
                Destination::File,
                "{name}"
            );
        }
    }

    #[test]
    fn text_assets_and_unknown_extensions_keep_the_text_behaviour() {
        // Saving raw source and text assets worked before file destinations
        // existed; only names that clearly want binary bytes changed.
        for name in [
            "script.py",
            "style.css",
            "app.js",
            "rows.tsv",
            "config.yaml",
            "tool.cmd",
            "page.php",
            "notes.weird",
        ] {
            assert_eq!(
                destination_for(Path::new(name)),
                Destination::Text,
                "{name}"
            );
        }
    }

    #[test]
    fn svg_served_as_xml_or_untyped_is_binary() {
        let svg =
            b"<?xml version=\"1.0\"?>\n<!-- logo -->\n<svg xmlns=\"http://www.w3.org/2000/svg\"/>";
        for ct in [
            "text/xml",
            "application/xml",
            "application/octet-stream",
            "",
        ] {
            assert_eq!(body_class(ct, svg), BodyClass::Binary, "{ct}");
        }
        // Other XML stays text.
        assert_eq!(
            body_class("text/xml", b"<rss version=\"2.0\"/>"),
            BodyClass::Text
        );
    }

    #[test]
    fn textual_content_types_are_text() {
        for ct in [
            "text/html; charset=utf-8",
            "application/xhtml+xml",
            "text/plain",
            "application/json",
            "application/ld+json",
            "application/rss+xml",
            "text/xml",
            "application/javascript",
        ] {
            assert_eq!(body_class(ct, b"\x89\xff"), BodyClass::Text, "{ct}");
        }
    }

    #[test]
    fn file_content_types_are_binary() {
        for ct in [
            "image/png",
            "image/svg+xml",
            "application/pdf",
            "audio/mpeg",
            "video/mp4",
            "application/zip",
        ] {
            assert_eq!(body_class(ct, b"plain words"), BodyClass::Binary, "{ct}");
        }
    }

    #[test]
    fn generic_type_is_sniffed_from_the_bytes() {
        let generic = "application/octet-stream";
        assert_eq!(
            body_class(generic, b"\x89PNG\r\n\x1a\n\xff\x00"),
            BodyClass::Binary
        );
        assert_eq!(
            body_class(generic, b"\xef\xbb\xbf  <!doctype html>"),
            BodyClass::Text
        );
        assert_eq!(
            body_class(generic, b"just some utf-8 text"),
            BodyClass::Text
        );
        assert_eq!(body_class("", b"\x00\xff\xfe"), BodyClass::Binary);
    }
}

#[cfg(test)]
mod submit_format_tests {
    use std::time::Duration;

    use super::{compact_line, json_document};

    /// The text the compact line has always had (`nab fetch` printed it before
    /// the three commands shared this function).
    #[test]
    fn the_compact_line_is_the_text_fetch_always_printed() {
        assert_eq!(
            compact_line(200, 1234, Duration::from_millis(57)),
            "200 1234B 57ms"
        );
        assert_eq!(
            compact_line(404, 0, Duration::from_micros(1_400)),
            "404 0B 1ms"
        );
    }

    #[test]
    fn the_json_document_has_the_five_keys_and_rounds_the_time_to_a_tenth() {
        let document = json_document(
            "http://a.test/post",
            200,
            "text/html",
            "page",
            Duration::from_micros(12_345),
        );
        let object = document.as_object().expect("an object");
        let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            ["content_type", "elapsed_ms", "markdown", "status", "url"]
        );
        assert_eq!(document["elapsed_ms"], 12.3);
        assert_eq!(document["status"], 200);
    }
}
