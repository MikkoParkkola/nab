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
    output_body_with_carried(body, output_file, links, max_body, page_url, &[])
}

/// [`output_body`] for a page whose conversion already noticed something about
/// its links (`carried`: the lookalike sentences it made, one for the whole
/// page). When the list is printed it says its own warning from the rows it
/// prints; the carried sentences then add only the domains the list did not
/// name, so a link the Markdown lost keeps its warning and no domain is said
/// twice. Nothing is carried when no list is printed: the caller says the
/// notices before the page.
pub fn output_body_with_carried(
    body: &str,
    output_file: Option<&Path>,
    links: Option<ListLinks>,
    max_body: usize,
    page_url: Option<&str>,
    carried: &[String],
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
        let mut said = Vec::new();
        if kind == BodyKind::Html {
            said.extend(lookalike_notices(body, page_url));
        }
        let extracted = extract_links(body, kind);
        // A relative destination is printed as the address it leads to (AC6):
        // resolved as a browser does, from the page's address and, in an HTML
        // body, its first `<base href>`. One that cannot be resolved, or has no
        // base to be resolved from, is printed as the page wrote it.
        let base = list_base(body, kind, page_url);
        let extracted = resolve_list(extracted, base.as_ref());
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
            said.extend(lookalike_notices(&document, page_url));
        }
        // What the page's conversion saw and the list did not.
        for line in super::notice_lines(&carried_remainder(carried, &said)) {
            diag!("{line}");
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

/// Whether a command prints a list of links: `--links` with a text format, not
/// saved to a file. `--format json` prints the page as JSON and `-o FILE` saves
/// the page, so for both the page keeps its own token budget. The one decision
/// of `nab fetch` and of the render route.
pub(crate) fn prints_link_list(
    links: bool,
    format: OutputFormat,
    output_file: Option<&Path>,
) -> bool {
    links && !matches!(format, OutputFormat::Json) && output_file.is_none()
}

/// Builds the `--links` list for a body of `kind`. `used` is what a diff on
/// the same stream already spent of the token budget. A list that is not
/// `printed` (see [`prints_link_list`]) gets no budget of its own, because the
/// page keeps the whole budget. Shared by `nab fetch` and the render route.
pub(crate) fn link_list(
    kind: Option<BodyKind>,
    printed: bool,
    max_output_tokens: Option<usize>,
    used: usize,
) -> Option<ListLinks> {
    let budget = if printed {
        super::remaining_budget(max_output_tokens, used)
    } else {
        None
    };
    kind.map(|kind| ListLinks { kind, budget })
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
            let text = nab::util::one_clean_line(&element.text().collect::<Vec<_>>().join(" "));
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
                        nab::util::one_clean_line(&label)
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
        links.push((nab::util::one_clean_line(&label), href));
    }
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
fn lookalike_notices(html: &str, page_url: Option<&str>) -> Vec<String> {
    if let Ok(converted) = nab::content::html::HtmlHandler.to_markdown_with_url_and_options(
        html.as_bytes(),
        "text/html",
        page_url,
        nab::content::html::HtmlConversionOptions::default(),
    ) {
        for line in super::notice_lines(&converted.notices) {
            diag!("{line}");
        }
        converted.notices
    } else {
        diag!("note: the check for look-alike links could not read this page");
        Vec::new()
    }
}

/// The address the relative destinations of a list are read from, chosen as the
/// library's lookalike check chooses it (`lookalike_link_notices` in
/// src/content/html.rs; the test
/// `the_list_and_the_warning_read_a_relative_link_from_the_same_base` keeps the
/// two in step): the page's address joined once with the first `<base href>` of
/// an HTML body when that gives an http or https address; the page's address
/// alone otherwise; with no page address (none, or a withheld final address),
/// an absolute http or https `<base href>` by itself; else no base.
fn list_base(body: &str, kind: BodyKind, page_url: Option<&str>) -> Option<url::Url> {
    let document = page_url.and_then(|url| url::Url::parse(url).ok());
    let element = if kind == BodyKind::Html {
        let selector = Selector::parse("base[href]").ok()?;
        Html::parse_document(body)
            .select(&selector)
            .next()
            .and_then(|base| base.value().attr("href").map(str::to_owned))
    } else {
        None
    };
    let web = |url: &url::Url| matches!(url.scheme(), "http" | "https");
    match (document, element) {
        (Some(document), Some(href)) => document.join(&href).ok().filter(web).or(Some(document)),
        (Some(document), None) => Some(document),
        (None, Some(href)) => explicit_web_address(&href).filter(web),
        (None, None) => None,
    }
}

/// A `<base href>` that stands on its own: it names its host with explicit
/// `http://` or `https://` syntax. `https:login` or a bare `//host` depend on a
/// page address to mean anything, and with none they name no base. The
/// library's warning applies the same rule (`lookalike_link_notices`).
fn explicit_web_address(href: &str) -> Option<url::Url> {
    let trimmed = href.trim();
    let lower = trimmed.to_ascii_lowercase();
    (lower.starts_with("http://") || lower.starts_with("https://"))
        .then(|| url::Url::parse(trimmed).ok())
        .flatten()
}

/// The list with every destination resolved ([`resolved_destination`]), each
/// destination once: a relative link and an absolute one that lead to the same
/// address take one row, the first, kept in its own spelling.
fn resolve_list(links: Vec<(String, String)>, base: Option<&url::Url>) -> Vec<(String, String)> {
    let mut seen = HashSet::new();
    links
        .into_iter()
        .map(|(text, href)| (text, resolved_destination(&href, base)))
        .filter(|(_, destination)| {
            // The parsed address is the key, so `https://docs.invalid` and
            // `/` on that origin are one destination.
            let key =
                url::Url::parse(destination).map_or_else(|_| destination.clone(), String::from);
            seen.insert(key)
        })
        .collect()
}

/// One listed destination as it is printed: a relative one becomes the address
/// it leads to (http or https only). One that already names its own address,
/// one with another scheme (`mailto:`), one with no base to be read from, and
/// one that cannot be resolved keep the spelling the page gave (after the
/// cleanup every listed destination gets). A destination that parses on its
/// own but means something else against the base (`https:login` on an https
/// page) is resolved.
fn resolved_destination(href: &str, base: Option<&url::Url>) -> String {
    let Some(base) = base else {
        return href.to_owned();
    };
    let Ok(resolved) = base.join(href) else {
        return href.to_owned();
    };
    if !matches!(resolved.scheme(), "http" | "https") {
        return href.to_owned();
    }
    // An absolute destination keeps its spelling when the base changes nothing.
    match url::Url::parse(href) {
        Ok(alone) if alone == resolved => href.to_owned(),
        _ => resolved.into(),
    }
}

/// The domains a lookalike sentence names, with the words before them: the
/// library's sentence ends `...: a.com, b.com.` (see `lookalike_link_notices`
/// in src/content/html.rs, which lives in the library crate; the test
/// `the_library_sentence_names_its_domains_the_way_the_cli_reads_them` keeps
/// the two in step).
fn lookalike_names(sentence: &str) -> Option<(&str, Vec<&str>)> {
    let (lead, names) = sentence.rsplit_once(": ")?;
    let names = names.strip_suffix('.')?;
    Some((lead, names.split(", ").collect()))
}

/// The carried sentences with the domains already `said` taken out: a sentence
/// left with no domain is dropped, one that is not a lookalike sentence is kept
/// unless it was said as it stands.
fn carried_remainder(carried: &[String], said: &[String]) -> Vec<String> {
    let said_names: HashSet<&str> = said
        .iter()
        .filter_map(|sentence| lookalike_names(sentence))
        .flat_map(|(_, names)| names)
        .collect();
    carried
        .iter()
        .filter_map(|sentence| match lookalike_names(sentence) {
            Some((lead, names)) => {
                let rest: Vec<&str> = names
                    .into_iter()
                    .filter(|name| !said_names.contains(name))
                    .collect();
                (!rest.is_empty()).then(|| format!("{lead}: {}.", rest.join(", ")))
            }
            None => (!said.contains(sentence)).then(|| sentence.clone()),
        })
        .collect()
}

/// The address a page's links are judged from when the page reached its output
/// through a browser: the address the browser ended on, after the content
/// screen. A final address the screen withheld is a placeholder, not an
/// address, so there is no base then; the address the caller asked for is never
/// put in its place.
pub(crate) fn page_base(final_url: &str) -> Option<&str> {
    url::Url::parse(final_url).ok().map(|_| final_url)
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
pub fn output_response(
    response: &nab::SafeFetchResponse,
    url: &str,
    show_headers: bool,
    format: OutputFormat,
    started: Instant,
) -> Result<()> {
    let status = response.status.as_u16();
    // The type the server declared, empty when it declared none (the chain's own
    // default is not the server's word).
    let content_type = response
        .headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
        .map(|(_, value)| value.clone())
        .filter(|value| value != "<binary>")
        .unwrap_or_default();
    if show_headers {
        side_line(format, "\nResponse Headers:")?;
        for (key, value) in &response.headers {
            let line = format!("  {key}: {value}");
            side_line(
                format,
                &nab::security::guard_server_url(&line, "cli_submit_header")?,
            )?;
        }
    }

    // The chain read the body up to the download cap, as `nab fetch` does
    // (MIK-11469); a reply beyond it prints what was read, with the note on
    // stderr, never in the page.
    let (body, truncated) = (&response.body[..], response.truncated);
    let body_len = body.len();
    if truncated {
        diag!("{}", nab::http_client::truncation_note(body_len));
    }
    // The router reads the bytes that were read by the type the server
    // declared, as `nab fetch` does (MIK-11473); it decodes text by the charset
    // the server names, so the bytes must not be decoded before.
    let router = nab::content::ContentRouter::new();
    let conversion = router.convert(body, &content_type);
    let elapsed = started.elapsed();
    // The server has answered: say so, so a failed reading is not taken for a
    // failed submission and repeated.
    let converted = conversion.map_err(|e| unreadable_reply(status, &e))?;
    let markdown = converted.markdown;
    let (markdown, notice) =
        nab::security::guard_fetch_output_with_notice(&markdown, "cli_submit", url)?;
    if let Some(notice) = notice {
        diag!("{notice}");
    }
    // The reply's own notes (a lookalike link) go to stderr, never into the
    // reply text (MIK-11459).
    for line in super::notice_lines(&converted.notices) {
        diag!("{line}");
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
    use super::{BodyKind, RowCut, cut_rows, escape_attribute, extract_links};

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

/// MIK-11473: the body classifier (used by `nab fetch` and the file output;
/// `nab submit` no longer asks it, it hands the router the bytes and the
/// declared type) and the message for a submit reply that cannot be read.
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

/// MIK-8749 AC10 and AC7.b: what a page's conversion noticed completes the
/// printed list's warning by domain, and a browser page's links are judged from
/// the address the browser ended on.
#[cfg(test)]
mod carried_notice_tests {
    use super::{
        BodyKind, carried_remainder, list_base, lookalike_names, page_base, resolve_list,
        resolved_destination,
    };

    /// MIK-8749 AC6: a relative destination is printed as the address it leads
    /// to; an absolute one, another scheme, and one with no base stay as written.
    #[test]
    fn a_relative_destination_is_resolved_and_the_rest_are_left_alone() {
        let html =
            r#"<html><head><base href="https://other.invalid/dir/"></head><body></body></html>"#;
        let base = list_base(html, BodyKind::Html, Some("https://docs.invalid/page"));
        let from = |href: &str| resolved_destination(href, base.as_ref());
        assert_eq!(from("login"), "https://other.invalid/dir/login");
        assert_eq!(from("/root"), "https://other.invalid/root");
        assert_eq!(from("//cdn.invalid/x"), "https://cdn.invalid/x");
        // As written: an absolute address (not normalised), another scheme.
        assert_eq!(from("https://docs.invalid"), "https://docs.invalid");
        assert_eq!(from("mailto:a@b.invalid"), "mailto:a@b.invalid");
        // As written: no base at all (no page address, none that is an address,
        // and no `<base href>` to stand alone).
        assert_eq!(resolved_destination("login", None), "login");
        let no_base_element = "<p>x</p>";
        assert!(list_base(no_base_element, BodyKind::Html, None).is_none());
        assert!(
            list_base(
                no_base_element,
                BodyKind::Html,
                Some("[withheld by the content screen]")
            )
            .is_none()
        );
    }

    /// A destination that parses on its own but means something else against
    /// the base (`https:login` on an https page leads to the page's own site) is
    /// resolved; one the base changes nothing about keeps its spelling.
    #[test]
    fn a_destination_that_means_something_else_against_the_base_is_resolved() {
        let base = list_base("", BodyKind::Markdown, Some("https://docs.invalid/a/b"));
        let from = |href: &str| resolved_destination(href, base.as_ref());
        assert_eq!(from("https:login"), "https://docs.invalid/a/login");
        assert_eq!(
            from("https://elsewhere.invalid"),
            "https://elsewhere.invalid"
        );
        assert_eq!(
            from("HTTPS://Elsewhere.invalid/A"),
            "HTTPS://Elsewhere.invalid/A"
        );
    }

    /// A relative link and an absolute one that lead to the same address take
    /// one row (the first), counted after resolution.
    #[test]
    fn a_destination_is_listed_once_after_resolution() {
        let base = list_base("", BodyKind::Markdown, Some("https://docs.invalid/a/b"));
        let links = vec![
            ("one".to_owned(), "x".to_owned()),
            ("two".to_owned(), "https://docs.invalid/a/x".to_owned()),
            ("three".to_owned(), "y".to_owned()),
        ];
        let listed = resolve_list(links, base.as_ref());
        assert_eq!(
            listed,
            vec![
                ("one".to_owned(), "https://docs.invalid/a/x".to_owned()),
                ("three".to_owned(), "https://docs.invalid/a/y".to_owned()),
            ]
        );
    }

    /// The key is the parsed address: `/` and `https://docs.invalid` on that
    /// origin are one destination, and the first row keeps its own spelling.
    #[test]
    fn two_spellings_of_one_origin_take_one_row() {
        let base = list_base("", BodyKind::Markdown, Some("https://docs.invalid/a/b"));
        let links = vec![
            ("root".to_owned(), "https://docs.invalid".to_owned()),
            ("slash".to_owned(), "/".to_owned()),
        ];
        assert_eq!(
            resolve_list(links, base.as_ref()),
            vec![("root".to_owned(), "https://docs.invalid".to_owned())]
        );
    }

    /// With no page address (none, or a withheld final address) a base element
    /// stands only in explicit `http://` or `https://` form: `https:login` and
    /// `//host` mean something only against a page address, and the library's
    /// warning reads them the same way.
    #[test]
    fn with_no_page_address_only_an_explicit_base_element_stands() {
        let with_base =
            |base: &str| format!(r#"<html><head><base href="{base}"></head><body></body></html>"#);
        let from = |base: &str| list_base(&with_base(base), BodyKind::Html, None);
        assert_eq!(
            from("https://other.invalid/dir/")
                .map(String::from)
                .as_deref(),
            Some("https://other.invalid/dir/")
        );
        assert!(from("https:other.invalid/dir/").is_none());
        assert!(from("//other.invalid/dir/").is_none());
    }

    /// Without a `<base href>`, and for a Markdown body (which has none), the
    /// page's own address is the base.
    #[test]
    fn the_page_address_is_the_base_without_a_base_element_and_for_markdown() {
        let page = Some("https://docs.invalid/a/b");
        let plain = list_base("<a href=\"x\">x</a>", BodyKind::Html, page);
        assert_eq!(
            resolved_destination("x", plain.as_ref()),
            "https://docs.invalid/a/x"
        );
        let with_base = r#"<base href="https://other.invalid/">"#;
        let markdown = list_base(with_base, BodyKind::Markdown, page);
        assert_eq!(
            resolved_destination("x", markdown.as_ref()),
            "https://docs.invalid/a/x"
        );
    }

    /// The list and the library's warning read a relative link from the same
    /// base: a `<base href>` on a lookalike host makes `login` lead there, the
    /// warning names the real domain, and the list prints that host.
    #[test]
    fn the_list_and_the_warning_read_a_relative_link_from_the_same_base() {
        let html = r#"<html><head><base href="http://xn--pple-43d.com/"></head><body><a href="login">Sign in</a></body></html>"#;
        let page = Some("https://docs.invalid/page");
        let base = list_base(html, BodyKind::Html, page);
        assert_eq!(
            resolved_destination("login", base.as_ref()),
            "http://xn--pple-43d.com/login"
        );
        let converted = nab::content::html::HtmlHandler
            .to_markdown_with_url_and_options(
                html.as_bytes(),
                "text/html",
                page,
                nab::content::html::HtmlConversionOptions::default(),
            )
            .unwrap();
        assert_eq!(converted.notices.len(), 1, "{:?}", converted.notices);
        assert!(converted.notices[0].contains("apple.com"));
    }

    /// The case the two rules once differed in: an absolute `<base href>` and no
    /// page address (none, or a withheld final address). The library resolves
    /// the link from the element alone and warns; the list now prints the same
    /// address, not the bare `login`.
    #[test]
    fn the_list_and_the_warning_agree_when_there_is_no_page_address() {
        let html = r#"<html><head><base href="http://xn--pple-43d.com/"></head><body><a href="login">Sign in</a></body></html>"#;
        for page in [None, Some("[withheld by the content screen]")] {
            let base = list_base(html, BodyKind::Html, page);
            assert_eq!(
                resolved_destination("login", base.as_ref()),
                "http://xn--pple-43d.com/login",
                "{page:?}"
            );
            let converted = nab::content::html::HtmlHandler
                .to_markdown_with_url_and_options(
                    html.as_bytes(),
                    "text/html",
                    page,
                    nab::content::html::HtmlConversionOptions::default(),
                )
                .unwrap();
            assert_eq!(converted.notices.len(), 1, "{:?}", converted.notices);
        }
        // A relative `<base href>` has nothing to stand on: no base in either.
        let relative =
            r#"<html><head><base href="/dir/"></head><body><a href="login">x</a></body></html>"#;
        assert!(list_base(relative, BodyKind::Html, None).is_none());
    }

    const LEAD: &str =
        "These links are written to look like a well-known domain but lead to a different site";

    fn sentence(names: &[&str]) -> String {
        format!("{LEAD}: {}.", names.join(", "))
    }

    /// The sentence the library writes for a page whose links imitate apple.com
    /// and paypal.com, read the way the list reads it. Fails if the library's
    /// wording moves away from what `lookalike_names` expects.
    #[test]
    fn the_library_sentence_names_its_domains_the_way_the_cli_reads_them() {
        let html = r#"<html><body><a href="http://xn--pple-43d.com/a">a</a><a href="http://xn--pypal-4ve.com/b">b</a></body></html>"#;
        let converted = nab::content::html::HtmlHandler
            .to_markdown_with_url_and_options(
                html.as_bytes(),
                "text/html",
                Some("https://docs.invalid/"),
                nab::content::html::HtmlConversionOptions::default(),
            )
            .unwrap();
        assert_eq!(converted.notices.len(), 1, "{:?}", converted.notices);
        let (lead, names) = lookalike_names(&converted.notices[0]).expect("a lookalike sentence");
        assert_eq!(lead, LEAD);
        assert_eq!(names, vec!["apple.com", "paypal.com"]);
    }

    /// RED before the fix: the stub says nothing the list did not say.
    #[test]
    fn a_domain_only_the_page_saw_is_still_said() {
        let said = vec![sentence(&["apple.com"])];
        let carried = vec![sentence(&["apple.com", "paypal.com"])];
        assert_eq!(
            carried_remainder(&carried, &said),
            vec![sentence(&["paypal.com"])]
        );
    }

    /// The same domains in the list and on the page are said once (by the list).
    #[test]
    fn the_same_domains_are_not_said_twice() {
        let said = vec![sentence(&["apple.com", "paypal.com"])];
        let carried = vec![sentence(&["apple.com", "paypal.com"])];
        assert_eq!(carried_remainder(&carried, &said), Vec::<String>::new());
    }

    /// The list said nothing (its rows held no lookalike): the page's sentence
    /// is said whole. RED before the fix.
    #[test]
    fn a_list_that_said_nothing_leaves_the_page_sentence_whole() {
        let carried = vec![sentence(&["apple.com"])];
        assert_eq!(carried_remainder(&carried, &[]), carried);
    }

    /// Disjoint sets: the list's domain is not repeated in the page's sentence.
    #[test]
    fn disjoint_domains_are_each_said_once() {
        let said = vec![sentence(&["apple.com"])];
        let carried = vec![sentence(&["paypal.com"])];
        assert_eq!(carried_remainder(&carried, &said), carried);
    }

    /// A notice that is not a lookalike sentence is kept unless it was said as
    /// it stands.
    #[test]
    fn a_notice_of_another_shape_is_kept_unless_already_said() {
        let other = vec!["something else".to_owned()];
        assert_eq!(carried_remainder(&other, &[]), other);
        assert_eq!(carried_remainder(&other, &other), Vec::<String>::new());
    }

    /// AC7.b: a browser page's links are judged from where the browser ended; a
    /// withheld final address is no base and the address asked for is never put
    /// in its place.
    #[test]
    fn a_browser_pages_base_is_where_the_browser_ended() {
        assert_eq!(
            page_base("https://moved.invalid/page"),
            Some("https://moved.invalid/page")
        );
        assert_eq!(page_base("[withheld by the content screen]"), None);
    }
}
