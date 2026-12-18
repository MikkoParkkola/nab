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

/// What a body handed to the `--links` list holds (MIK-11429). A caller that
/// lists no links passes no kind; a caller that does says which parser reads
/// the body, so Markdown is never read as HTML (it has no anchor elements).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BodyKind {
    Html,
    Markdown,
}

/// The one selection rule of the `--links` list, for both kinds. A destination
/// is listed in the form a browser follows (`followed_form`), and that form is
/// what is checked, printed and screened. It is left out when it still carries
/// a control or bidirectional-override character (it could forge a row or
/// reorder the text), when it starts with `#` or with `javascript:` in any
/// letter case, or when it was listed before; `seen` holds the forms listed.
/// The library's lookalike notice repeats this rule (`lookalike_link_notices`
/// in src/content/html.rs, another crate) and the test
/// `the_warning_names_only_what_the_list_prints` keeps them in step.
fn listed_destination(href: &str, seen: &mut HashSet<String>) -> Option<String> {
    let url = followed_form(href);
    if url.chars().any(is_unprintable) {
        return None;
    }
    let script = url
        .as_bytes()
        .get(.."javascript:".len())
        .is_some_and(|start| start.eq_ignore_ascii_case(b"javascript:"));
    if url.starts_with('#') || script || !seen.insert(url.clone()) {
        return None;
    }
    Some(url)
}

/// A destination as a browser's URL parser reads it: ASCII tab, LF and CR
/// dropped anywhere, leading and trailing controls and spaces trimmed.
fn followed_form(href: &str) -> String {
    let url: String = href
        .chars()
        .filter(|c| !matches!(c, '\t' | '\n' | '\r'))
        .collect();
    url.trim_matches(|c: char| c <= ' ').to_owned()
}

/// A character a list row must not carry: a control character (line breaks and
/// terminal escapes included), a Unicode line or paragraph separator, or a
/// bidirectional control (the Unicode `Bidi_Control` set: the Arabic letter
/// mark, the left-to-right and right-to-left marks, the embeddings, overrides
/// and isolates).
fn is_unprintable(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{2028}' | '\u{2029}'
        )
        || matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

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

/// The reader of a command's output went away: `nab ... | head`, or the player
/// that `nab stream --player` feeds was closed. It marks the `BrokenPipe` of
/// such a write ([`ReaderWriter`]); `run_cli` ends the command quietly for it
/// and for nothing else, so a `BrokenPipe` from a socket stays an error.
#[derive(Debug)]
struct ReaderClosed;

impl fmt::Display for ReaderClosed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the reader of the output closed the pipe")
    }
}

impl std::error::Error for ReaderClosed {}

fn mark_closed_reader(error: io::Error) -> io::Error {
    if error.kind() == io::ErrorKind::BrokenPipe {
        io::Error::new(io::ErrorKind::BrokenPipe, ReaderClosed)
    } else {
        error
    }
}

/// A sink for output the user asked for (stdout, a player's stdin): a
/// `BrokenPipe` from it is marked as a closed reader; every other error passes
/// through unchanged. Works as a blocking and as a tokio writer.
pub(crate) struct ReaderWriter<W>(pub(crate) W);

impl<W: Write> Write for ReaderWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf).map_err(mark_closed_reader)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush().map_err(mark_closed_reader)
    }
}

impl<W: tokio::io::AsyncWrite + Unpin> tokio::io::AsyncWrite for ReaderWriter<W> {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<io::Result<usize>> {
        std::pin::Pin::new(&mut self.0)
            .poll_write(cx, buf)
            .map_err(mark_closed_reader)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::pin::Pin::new(&mut self.0)
            .poll_flush(cx)
            .map_err(mark_closed_reader)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::pin::Pin::new(&mut self.0)
            .poll_shutdown(cx)
            .map_err(mark_closed_reader)
    }
}

/// Whether `error`, or a cause in its chain, is a write that a closed reader
/// refused ([`ReaderWriter`] marked it).
pub(crate) fn is_closed_reader(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<io::Error>()
            .and_then(io::Error::get_ref)
            .is_some_and(<dyn std::error::Error + Send + Sync>::is::<ReaderClosed>)
    })
}

/// Write requested output to stderr. Unlike `diag!`, a failed write is an error:
/// the caller asked for this text, so losing it must not look like success.
/// The error carries the cause as text, not as an `io::Error`, which keeps the
/// message short; a stderr `BrokenPipe` is an error either way, because only a
/// closed reader ([`ReaderWriter`]) ends a command quietly.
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

/// What `--links` lists: the kind of body to read the links from, and the
/// token budget of the printed rows (`None`: every row is printed).
#[derive(Clone, Copy)]
pub struct ListLinks {
    pub kind: BodyKind,
    pub budget: Option<usize>,
}

/// Print a converted body, save it, or (with `links`) list its links.
///
/// `links` is `None` to print the body, or what to list. `page_url` is the
/// address the body came from, when the caller has it: with `links` it is the
/// base for the lookalike check of the page's links.
pub fn output_body(
    body: &str,
    output_file: Option<&Path>,
    links: Option<ListLinks>,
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
    if let Some(ListLinks { kind, budget }) = links {
        // A link the page writes to imitate a well-known domain is said so.
        // An HTML body names it through the library's HTML conversion (local:
        // the default options never reach the remote reader), whose markdown
        // is not used; a failure here leaves the list as it is. A Markdown
        // body has no HTML to hand over: its notice is built below from the
        // lines that were printed.
        if kind == BodyKind::Html {
            lookalike_notices(body, page_url);
        }
        let extracted = extract_links(body, kind);
        // Every row is screened before any is written, so a refusal ends the
        // command with nothing printed. The budget then cuts the screened rows,
        // and the warning below can name only the rows that will be printed.
        let mut rows = Vec::with_capacity(extracted.len());
        let mut unchanged = Vec::with_capacity(extracted.len());
        for (text, href) in &extracted {
            let line = if text.is_empty() {
                href.clone()
            } else {
                format!("[{}]({href})", truncate_text(text, 50))
            };
            let screened = nab::security::guard_server_url(&line, "cli_links")?;
            unchanged.push((screened == line).then_some(href.as_str()));
            rows.push(screened);
        }
        let cut = cut_rows(&rows, budget);
        rows.truncate(cut.shown);
        if kind == BodyKind::Markdown {
            // One anchor per printed destination, escaped, so the library's
            // one rule sees exactly what the list shows and nothing the
            // screen withheld.
            use std::fmt::Write as _;
            let document = unchanged[..cut.shown].iter().flatten().fold(
                String::new(),
                |mut document, href| {
                    let _ = write!(document, "<a href=\"{}\"></a>", escape_attribute(href));
                    document
                },
            );
            lookalike_notices(&document, page_url);
        }
        for row in &rows {
            write_stdout_line(row)?;
        }
        if cut.shown < extracted.len() {
            super::report_cut(
                &nab::content::budget::BudgetResult {
                    markdown: String::new(),
                    truncated: true,
                    total_tokens: cut.total_tokens,
                    shown_tokens: cut.shown_tokens,
                },
                None,
            );
            write_stdout_line(&format!(
                "\n({} links, {} shown)",
                extracted.len(),
                cut.shown
            ))?;
        } else {
            write_stdout_line(&format!("\n({} links)", extracted.len()))?;
        }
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

/// How much of a screened `--links` list the token budget lets through.
#[derive(Debug, PartialEq, Eq)]
struct RowCut {
    /// Rows printed: a prefix of the list.
    shown: usize,
    /// Estimated tokens of the printed rows, newlines included.
    shown_tokens: usize,
    /// Estimated tokens of every row.
    total_tokens: usize,
}

/// Cut `rows` to `budget` tokens at a row boundary: rows are kept in order
/// until the first one that does not fit, and no later row is tried. `None`
/// keeps every row; `Some(0)` keeps none.
fn cut_rows(rows: &[String], budget: Option<usize>) -> RowCut {
    let costs: Vec<usize> = rows
        .iter()
        .map(|row| nab::content::budget::estimate_tokens(&format!("{row}\n")))
        .collect();
    let total_tokens = costs.iter().sum();
    let Some(limit) = budget else {
        return RowCut {
            shown: rows.len(),
            shown_tokens: total_tokens,
            total_tokens,
        };
    };
    let mut shown = 0;
    let mut shown_tokens = 0;
    for cost in &costs {
        if shown_tokens + cost > limit {
            break;
        }
        shown_tokens += cost;
        shown += 1;
    }
    RowCut {
        shown,
        shown_tokens,
        total_tokens,
    }
}

/// The page's links for the `--links` list: label and destination, each
/// destination once, leaving out `#...` and `javascript:` hrefs (see
/// `listed_destination`), read from a body of the given kind. The lookalike check of
/// the same links (`lookalike_link_notices` in src/content/html.rs, another
/// crate) repeats this selection, kept in step by the test
/// `the_warning_names_only_what_the_list_prints`. For an HTML body the notice
/// describes these anchors before the per-link screen in `output_body`, which
/// can still withhold a line; for a Markdown body it is built after the screen,
/// from the printed lines only.
pub fn extract_links(body: &str, kind: BodyKind) -> Vec<(String, String)> {
    match kind {
        BodyKind::Html => html_links(body),
        BodyKind::Markdown => markdown_links(body),
    }
}

/// The links of an HTML body: its `a[href]` anchors, labelled by their text.
fn html_links(html: &str) -> Vec<(String, String)> {
    let document = Html::parse_document(html);
    let mut links = Vec::new();
    let mut seen = HashSet::new();
    collect_anchors(&document, &mut seen, &mut links);
    links
}

/// Add the anchors of `document` that the selection rule lists, in order.
fn collect_anchors(document: &Html, seen: &mut HashSet<String>, links: &mut Vec<(String, String)>) {
    for element in document.select(&LINK_SELECTOR) {
        if let Some(href) = element.value().attr("href")
            && let Some(href) = listed_destination(href, seen)
        {
            let text = clean_label(&element.text().collect::<Vec<_>>().join(" "));
            links.push((text, href));
        }
    }
}

/// The links of a Markdown body, in document order: inline, reference and
/// `<url>` links (the parser resolves reference definitions), and the raw HTML
/// anchors the body carries, as the HTML list always found them. A link written
/// inside an image description is not clickable and is left out; a link that
/// wraps a whole image is listed with the image's alt text as its label. A link
/// is listed, and its destination counted as seen, when it closes, so a raw
/// anchor inside a Markdown link comes before that link.
fn markdown_links(markdown: &str) -> Vec<(String, String)> {
    use pulldown_cmark::{Event, LinkType, Options, Parser, Tag, TagEnd};

    let mut links = Vec::new();
    let mut seen = HashSet::new();
    let mut image_depth = 0usize;
    // Links met inside an image description: skipped, with their end events.
    let mut skipped_links = 0usize;
    // The open Markdown link: destination, label so far, and whether the
    // parser called it an autolink (its label then only repeats the URL).
    let mut open: Option<(String, String, bool)> = None;
    // The open inline raw anchor, kept apart from the Markdown link: both can
    // be open at once, and each closes on its own end.
    let mut raw: Option<(String, String)> = None;
    // Block-level raw HTML arrives line by line; it is read as one fragment.
    let mut block_html = String::new();

    for event in Parser::new_ext(markdown, Options::empty()) {
        if !matches!(event, Event::Html(_)) && !block_html.is_empty() {
            raw_html_anchors(&std::mem::take(&mut block_html), &mut seen, &mut links);
        }
        match event {
            Event::Start(Tag::Image { .. }) => image_depth += 1,
            Event::End(TagEnd::Image) => image_depth = image_depth.saturating_sub(1),
            Event::Start(Tag::Link {
                link_type,
                dest_url,
                ..
            }) => {
                if image_depth > 0 {
                    skipped_links += 1;
                } else {
                    let auto = matches!(link_type, LinkType::Autolink | LinkType::Email);
                    open = Some((dest_url.to_string(), String::new(), auto));
                }
            }
            Event::End(TagEnd::Link) => {
                if skipped_links > 0 {
                    skipped_links -= 1;
                } else if let Some((href, label, auto)) = open.take()
                    && let Some(href) = listed_destination(&href, &mut seen)
                {
                    let label = if auto {
                        String::new()
                    } else {
                        clean_label(&label)
                    };
                    links.push((label, href));
                }
            }
            Event::Text(text) | Event::Code(text) if skipped_links == 0 => {
                if let Some((_, label, _)) = open.as_mut() {
                    label.push_str(&text);
                }
                if let Some((_, label)) = raw.as_mut() {
                    label.push_str(&text);
                }
            }
            Event::SoftBreak | Event::HardBreak if skipped_links == 0 => {
                if let Some((_, label, _)) = open.as_mut() {
                    label.push(' ');
                }
                if let Some((_, label)) = raw.as_mut() {
                    label.push(' ');
                }
            }
            // An unclosed anchor ends with its block.
            Event::End(TagEnd::Paragraph | TagEnd::Heading(_) | TagEnd::Item) => {
                finish_raw_anchor(&mut raw, &mut seen, &mut links);
            }
            Event::Html(html) => block_html.push_str(&html),
            Event::InlineHtml(html) if image_depth == 0 => {
                inline_anchor(&html, &mut raw, &mut seen, &mut links);
            }
            _ => {}
        }
    }
    finish_raw_anchor(&mut raw, &mut seen, &mut links);
    if !block_html.is_empty() {
        raw_html_anchors(&block_html, &mut seen, &mut links);
    }
    links
}

/// The anchors of a raw HTML fragment inside a Markdown body.
fn raw_html_anchors(fragment: &str, seen: &mut HashSet<String>, links: &mut Vec<(String, String)>) {
    collect_anchors(&Html::parse_fragment(fragment), seen, links);
}

/// One inline raw HTML tag of a Markdown body: `<a href=...>` opens an anchor
/// whose label is the text up to its closing tag (a still open one ends there);
/// any other tag is ignored.
fn inline_anchor(
    tag: &str,
    raw: &mut Option<(String, String)>,
    seen: &mut HashSet<String>,
    links: &mut Vec<(String, String)>,
) {
    if is_anchor_end(tag) {
        finish_raw_anchor(raw, seen, links);
        return;
    }
    let is_anchor_start = tag.len() > 2
        && tag.as_bytes()[..2].eq_ignore_ascii_case(b"<a")
        && (tag.as_bytes()[2].is_ascii_whitespace() || matches!(tag.as_bytes()[2], b'>' | b'/'));
    if is_anchor_start {
        finish_raw_anchor(raw, seen, links);
        let fragment = format!("{tag}</a>");
        let document = Html::parse_fragment(&fragment);
        let href = document
            .select(&LINK_SELECTOR)
            .next()
            .and_then(|a| a.value().attr("href"));
        if let Some(href) = href {
            *raw = Some((href.to_owned(), String::new()));
        }
    }
}

/// Whether `tag` is `</a>`, in any letter case, with optional whitespace.
fn is_anchor_end(tag: &str) -> bool {
    let tag = tag.trim_end();
    tag.len() >= 4
        && tag.as_bytes()[..3].eq_ignore_ascii_case(b"</a")
        && tag.ends_with('>')
        && tag[3..tag.len() - 1].trim().is_empty()
}

/// List the open raw anchor, if there is one and the rule lists it.
fn finish_raw_anchor(
    raw: &mut Option<(String, String)>,
    seen: &mut HashSet<String>,
    links: &mut Vec<(String, String)>,
) {
    if let Some((href, label)) = raw.take()
        && let Some(href) = listed_destination(&href, seen)
    {
        links.push((clean_label(&label), href));
    }
}

/// A link label as one printable line: whitespace runs (newlines included)
/// become one space, and control and bidirectional-override characters are
/// dropped, so a label cannot forge a second line or reorder the text.
fn clean_label(label: &str) -> String {
    let mut line = String::with_capacity(label.len());
    for c in label.chars() {
        if c.is_whitespace() {
            line.push(' ');
        } else if !is_unprintable(c) {
            line.push(c);
        }
    }
    line.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Text safe inside a double-quoted HTML attribute.
fn escape_attribute(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Say on stderr which well-known domains the links of `html` imitate. The
/// library's HTML conversion (local: the default options never reach the
/// remote reader) names them in its notices; its markdown is not used. A
/// failure leaves the list as it is.
fn lookalike_notices(html: &str, page_url: Option<&str>) {
    if let Ok(converted) = nab::content::html::HtmlHandler.to_markdown_with_url_and_options(
        html.as_bytes(),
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
    // Read up to the download cap, as `nab fetch` does (MIK-11469); a reply
    // beyond it prints what was read, with the note on stderr, never in the page.
    let (body, truncated) =
        nab::http_client::read_body_capped(response, nab::DEFAULT_MAX_BODY_SIZE)
            .await
            .map_err(|e| match e.downcast::<reqwest::Error>() {
                Ok(e) => read_failed(e),
                // Only a reqwest error is expected from the chunked read; any
                // other error prints no chain, which could hold the request URL.
                Err(_) => anyhow::anyhow!("reading the response from {url} failed"),
            })?;
    let body_len = body.len();
    if truncated {
        diag!("{}", nab::http_client::truncation_note(body_len));
    }
    // The router reads the reply by the type the server declared, as `nab
    // fetch` does (MIK-11473). Text is first decoded by the charset the server
    // names; a binary reply, or any body that starts like a PDF whatever its
    // label, goes to the router as the bytes that were read, since a text
    // decode destroys them.
    let keep_raw = keeps_raw_bytes(&content_type, &body);
    let router = nab::content::ContentRouter::new();
    let conversion = if keep_raw {
        router.convert(&body, &content_type)
    } else {
        let mut rebuilt = http::Response::new(body);
        *rebuilt.status_mut() = status_code;
        *rebuilt.headers_mut() = headers;
        let body_text = reqwest::Response::from(rebuilt)
            .text()
            .await
            .map_err(read_failed)?;
        router.convert(body_text.as_bytes(), &content_type)
    };
    let elapsed = started.elapsed();
    // The server has answered: say so, so a failed reading is not taken for a
    // failed submission and repeated.
    let markdown = conversion
        .map_err(|e| unreadable_reply(status, &e))?
        .markdown;
    let (markdown, notice) =
        nab::security::guard_fetch_output_with_notice(&markdown, "cli_submit", url)?;
    if let Some(notice) = notice {
        diag!("{notice}");
    }
    match format {
        OutputFormat::Full => output_body(&markdown, None, None, 0, None)?,
        OutputFormat::Compact => {
            write_stdout_line(&compact_line(status, body_len, elapsed))?;
            output_body(&markdown, None, None, 0, None)?;
        }
        OutputFormat::Json => {
            let content_type = nab::security::guard_server_url(&content_type, "cli_submit_header")?;
            let document = json_document(url, status, &content_type, &markdown, elapsed);
            write_stdout_line(&serde_json::to_string(&document)?)?;
        }
    }

    Ok(())
}

/// The error for a reply the router could not read. The server has answered,
/// and a form submission may already have changed something there, so the
/// message says so: a failed reading must not be taken for a failed submission.
fn unreadable_reply(status: u16, error: &anyhow::Error) -> anyhow::Error {
    anyhow::anyhow!(
        "the server answered {status} (the submission reached it); its reply could not be read: {error:#}"
    )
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

/// The first bytes of every PDF. The library's own check is crate-private, and
/// the router puts these bytes before the declared type, so a reply that starts
/// with them must reach the router unchanged whatever its label says.
const PDF_MAGIC: &[u8] = b"%PDF-";

/// Whether a submit reply goes to the router as the bytes that were read, not
/// as text decoded by the server's charset: a binary reply, or any body that
/// starts like a PDF whatever its label. A body that starts with a byte-order
/// mark is text in UTF-8 or UTF-16 (UTF-16 holds zero bytes, which would read as
/// binary), and the decode step reads that mark.
fn keeps_raw_bytes(content_type: &str, body: &[u8]) -> bool {
    let has_bom = [&b"\xEF\xBB\xBF"[..], b"\xFF\xFE", b"\xFE\xFF"]
        .iter()
        .any(|mark| body.starts_with(mark));
    body.starts_with(PDF_MAGIC) || (!has_bom && body_class(content_type, body) == BodyClass::Binary)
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

/// MIK-11429: the `--links` list of a Markdown body, and the one selection rule.
#[cfg(test)]
mod links_list_tests {
    use super::{BodyKind, RowCut, clean_label, cut_rows, escape_attribute, extract_links};

    fn markdown(body: &str) -> Vec<(String, String)> {
        extract_links(body, BodyKind::Markdown)
    }

    fn pair(label: &str, href: &str) -> (String, String) {
        (label.to_owned(), href.to_owned())
    }

    #[test]
    fn inline_reference_and_auto_links_are_listed_in_order() {
        let body = "[a](https://x.test/a) [r][1] <https://x.test/auto>\n\n[1]: https://x.test/r\n";
        assert_eq!(
            markdown(body),
            [
                pair("a", "https://x.test/a"),
                pair("r", "https://x.test/r"),
                pair("", "https://x.test/auto"),
            ]
        );
    }

    #[test]
    fn the_list_skips_fragments_scripts_in_any_case_and_repeats() {
        let body = "[f](#top) [s](javascript:x) [S](JavaScript:y) [t]( JAVASCRIPT:z ) \
                    [a](https://x.test/a) [again](https://x.test/a)";
        assert_eq!(markdown(body), [pair("a", "https://x.test/a")]);
        // The same rule for an HTML body.
        let html = r##"<a href="#t">f</a><a href="JavaScript:x">s</a><a href="/a">a</a>"##;
        assert_eq!(
            extract_links(html, BodyKind::Html),
            [pair("a", "/a")],
            "one rule for both kinds"
        );
    }

    #[test]
    fn images_are_not_links_and_a_link_around_an_image_is_labelled_by_its_alt_text() {
        let body = "![p](https://x.test/p.png) ![a [in](https://x.test/in) b](https://x.test/q.png) \
                    [![wrapped](https://x.test/w.png)](https://x.test/wrap)";
        assert_eq!(markdown(body), [pair("wrapped", "https://x.test/wrap")]);
    }

    #[test]
    fn a_label_is_one_clean_line() {
        assert_eq!(clean_label("two\r\nlines\t here"), "two lines here");
        assert_eq!(clean_label("a\u{1b}[31mb\u{202E}c"), "a[31mbc");
        assert_eq!(
            markdown("[two\nlines](https://x.test/a)"),
            [pair("two lines", "https://x.test/a")]
        );
    }

    #[test]
    fn raw_html_anchors_in_a_markdown_body_stay_listed_in_document_order() {
        let body = concat!(
            "[first](https://x.test/1)\n\n",
            "text <a href=\"https://x.test/2\">inline <b>raw</b></a> more\n\n",
            "<div><a href=\"https://x.test/3\">block</a></div>\n\n",
            "[last](https://x.test/4)\n"
        );
        assert_eq!(
            markdown(body),
            [
                pair("first", "https://x.test/1"),
                pair("inline raw", "https://x.test/2"),
                pair("block", "https://x.test/3"),
                pair("last", "https://x.test/4"),
            ]
        );
    }

    #[test]
    fn code_in_a_label_counts_and_emphasis_does_not_break_it() {
        assert_eq!(
            markdown("[the `fn` *call*](https://x.test/a)"),
            [pair("the fn call", "https://x.test/a")]
        );
    }

    #[test]
    fn a_destination_is_escaped_for_the_notice_document() {
        assert_eq!(
            escape_attribute("https://x.test/?a=1&b=\"2\"<3>"),
            "https://x.test/?a=1&amp;b=&quot;2&quot;&lt;3&gt;"
        );
    }

    // ── PR 618 review ──────────────────────────────────────────────────────

    #[test]
    fn a_raw_anchor_does_not_take_over_an_open_markdown_link() {
        let body = r#"[outer <a href="https://x.test/in">in</a> tail](https://x.test/out)"#;
        assert_eq!(
            markdown(body),
            [
                pair("in", "https://x.test/in"),
                pair("outer in tail", "https://x.test/out"),
            ]
        );
    }

    #[test]
    fn an_inline_anchor_inside_an_image_description_is_not_listed() {
        let body = r#"![alt <a href="https://x.test/in">x</a>](https://x.test/p.png)"#;
        assert_eq!(markdown(body), Vec::<(String, String)>::new());
    }

    #[test]
    fn a_closing_tag_may_hold_whitespace_and_an_unclosed_anchor_is_kept() {
        let body = concat!(
            "<a href=\"https://x.test/1\">one</a > tail words\n\n",
            "<a href=\"https://x.test/2\">two\n"
        );
        assert_eq!(
            markdown(body),
            [
                pair("one", "https://x.test/1"),
                pair("two", "https://x.test/2")
            ]
        );
    }

    #[test]
    fn an_explicit_label_equal_to_the_destination_is_kept_and_an_autolink_label_is_not() {
        assert_eq!(
            markdown("[https://x.test/a](https://x.test/a) <https://x.test/b>"),
            [
                pair("https://x.test/a", "https://x.test/a"),
                pair("", "https://x.test/b"),
            ]
        );
    }

    #[test]
    fn the_rule_ignores_what_a_browser_ignores_in_a_url() {
        let anchors = concat!(
            "<a href=\"java&#9;script:x\">t</a>",
            "<a href=\"jav&#10;ascript:x\">n</a>",
            "<a href=\"&#1;javascript:x\">c</a>",
            "<a href=\" \t javascript:x\">w</a>",
            "<a href=\"&#1;#frag\">f</a>",
        );
        assert_eq!(
            extract_links(anchors, BodyKind::Html),
            Vec::<(String, String)>::new()
        );
        assert_eq!(markdown(anchors), Vec::<(String, String)>::new());
    }

    #[test]
    fn a_label_is_clean_and_a_destination_keeps_no_control_or_bidi_character_in_both_kinds() {
        let anchors = concat!(
            "<a href=\"/a\">two\nlines \u{202E}x</a>",
            "<a href=\"/b&#10;[forged](https://evil.invalid/)\">row</a>",
            "<a href=\"/c&#8238;d\">bidi</a>",
            "<a href=\"/e&#27;[31m\">escape</a>",
        );
        // A line break in a destination is dropped, as a browser drops it, so
        // the row stays one line; a bidi or escape character is not dropped,
        // and that link is not listed.
        let expected = [
            pair("two lines x", "/a"),
            pair("row", "/b[forged](https://evil.invalid/)"),
        ];
        assert_eq!(extract_links(anchors, BodyKind::Html), expected);
        assert_eq!(markdown(&format!("<div>{anchors}</div>")), expected);
    }

    /// A destination is listed in the form a browser follows: tab, LF and CR
    /// dropped anywhere, leading and trailing controls and spaces trimmed; two
    /// spellings of one URL are one link.
    #[test]
    fn a_destination_is_listed_in_the_form_a_browser_follows() {
        let anchors = concat!(
            "<a href=\"&#10;http://x.test/a&#9;b\">one</a>",
            "<a href=\"http://x.test/ab \">again</a>",
            "<a href=\"  http://x.test/c\">two</a>",
        );
        let expected = [
            pair("one", "http://x.test/ab"),
            pair("two", "http://x.test/c"),
        ];
        assert_eq!(extract_links(anchors, BodyKind::Html), expected);
        assert_eq!(markdown(anchors), expected);
    }

    /// PR 618 review: Unicode line and paragraph separators and the Arabic
    /// letter mark (a bidirectional control) can split or reorder a printed
    /// row, so a destination that carries one is not listed.
    #[test]
    fn a_destination_with_a_line_separator_or_an_arabic_letter_mark_is_not_listed() {
        let anchors = concat!(
            "<a href=\"/a&#8232;b\">line separator</a>",
            "<a href=\"/c&#8233;d\">paragraph separator</a>",
            "<a href=\"/e&#1564;f\">arabic letter mark</a>",
            "<a href=\"/g\">kept</a>",
        );
        let expected = [pair("kept", "/g")];
        assert_eq!(extract_links(anchors, BodyKind::Html), expected);
        assert_eq!(markdown(anchors), expected);
    }

    /// PR 618 review: a bare `<a>` start tag ends the open anchor, as HTML does,
    /// so the text after it is not the first anchor's label.
    #[test]
    fn a_bare_anchor_start_tag_ends_the_open_raw_anchor() {
        let body = r#"<a href="https://x.test/1">one <a>two</a>"#;
        assert_eq!(markdown(body), [pair("one", "https://x.test/1")]);
    }

    /// Rows of known cost: with the newline, a short row is 8 bytes (2 tokens)
    /// and a long row 40 bytes (10 tokens).
    fn short() -> String {
        "a".repeat(7)
    }

    fn long() -> String {
        "b".repeat(39)
    }

    #[test]
    fn a_budget_every_row_fits_keeps_every_row() {
        let cut = cut_rows(&[short(), short()], Some(4));
        assert_eq!(
            cut,
            RowCut {
                shown: 2,
                shown_tokens: 4,
                total_tokens: 4
            }
        );
    }

    #[test]
    fn a_first_row_that_alone_is_too_big_keeps_no_row() {
        let cut = cut_rows(&[long()], Some(5));
        assert_eq!(
            cut,
            RowCut {
                shown: 0,
                shown_tokens: 0,
                total_tokens: 10
            }
        );
    }

    /// The cut is a prefix: the short row behind the oversized one is not tried.
    #[test]
    fn the_cut_stops_at_the_first_row_that_does_not_fit() {
        let cut = cut_rows(&[short(), long(), short()], Some(5));
        assert_eq!(
            cut,
            RowCut {
                shown: 1,
                shown_tokens: 2,
                total_tokens: 14
            }
        );
    }

    #[test]
    fn a_zero_budget_keeps_no_row_and_no_budget_keeps_all() {
        assert_eq!(cut_rows(&[short()], Some(0)).shown, 0);
        assert_eq!(cut_rows(&[short(), long()], None).shown, 2);
    }
}

/// MIK-11473: what decides whether a submit reply is decoded as text or kept as
/// the bytes that were read.
#[cfg(test)]
mod reply_type_tests {
    use super::*;

    #[test]
    fn a_declared_type_is_classified_with_its_parameters_and_case() {
        for (declared, body) in [
            ("application/json; charset=iso-8859-1", &b"{}"[..]),
            ("TEXT/PLAIN", b"a"),
            ("Text/HTML; Charset=UTF-8", b"<p>a</p>"),
        ] {
            assert_eq!(body_class(declared, body), BodyClass::Text, "{declared}");
        }
        for declared in ["application/pdf", "IMAGE/PNG; q=1", "application/zip"] {
            assert_eq!(
                body_class(declared, b"\x00\x01"),
                BodyClass::Binary,
                "{declared}"
            );
        }
    }

    #[test]
    fn a_missing_type_is_read_from_the_bytes() {
        assert_eq!(body_class("", b"<p>Saved</p>"), BodyClass::Text);
        assert_eq!(body_class("", b"\x00\x01\x02\xff"), BodyClass::Binary);
    }

    /// A PDF served under a text label, or with no label, is still a PDF and is
    /// kept raw; a reply with a byte-order mark is text and is decoded; a text
    /// reply under a text label is decoded; an image is kept raw.
    #[test]
    fn a_reply_is_kept_raw_when_binary_or_a_pdf_whatever_its_label() {
        let pdf = b"%PDF-1.5\n1 0 obj\n";
        assert!(keeps_raw_bytes("text/plain", pdf));
        assert!(keeps_raw_bytes("", pdf));
        assert!(keeps_raw_bytes("application/pdf", pdf));
        assert!(keeps_raw_bytes("image/png", b"\x89PNG\r\n"));
        assert!(!keeps_raw_bytes("text/html", b"<p>a</p>"));
        assert!(!keeps_raw_bytes("", b"\xFF\xFE<\0h\0t\0m\0l\0>\0"));
        assert!(!keeps_raw_bytes("", b"\xEF\xBB\xBF<html></html>"));
        assert!(!b"<html>%PDF-".starts_with(PDF_MAGIC));
    }

    #[test]
    fn an_unreadable_reply_says_the_server_answered() {
        let error = anyhow::anyhow!("handler failed");
        let said = format!("{:#}", unreadable_reply(200, &error));
        assert!(
            said.contains("200") && said.contains("reached") && said.contains("handler failed"),
            "{said}"
        );
    }
}
