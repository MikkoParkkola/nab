use std::collections::HashSet;
use std::fmt;
use std::fs::File;
use std::io::{self, Write};
use std::path::Path;
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};

use anyhow::{Context, Result};
use scraper::{Html, Selector};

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

/// Print response headers and markdown body for form-submission results. The
/// server chose every header and the body, so each passes the content screen
/// first (a refusing policy ends the command).
pub async fn output_response(response: reqwest::Response, show_headers: bool) -> Result<()> {
    let final_url = response.url().to_string();
    if show_headers {
        write_stdout_line("\nResponse Headers:")?;
        for (key, value) in response.headers() {
            let line = format!("  {}: {}", key, value.to_str().unwrap_or("<binary>"));
            write_stdout_line(&nab::security::guard_server_url(
                &line,
                "cli_submit_header",
            )?)?;
        }
    }

    let body_text = response.text().await?;
    let router = nab::content::ContentRouter::new();
    let markdown = router.convert(body_text.as_bytes(), "text/html")?.markdown;
    let (markdown, notice) =
        nab::security::guard_fetch_output_with_notice(&markdown, "cli_submit", &final_url)?;
    if let Some(notice) = notice {
        diag!("{notice}");
    }
    output_body(&markdown, None, false, 0, None)?;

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
