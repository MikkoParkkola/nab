// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Lightweight PDF text extraction — no external library required.
//!
//! This handler is active when the `pdf` feature flag is **not** enabled.
//! It uses a pure-Rust heuristic approach to extract readable text from PDFs:
//!
//! 1. Verify the `%PDF-` magic header
//! 2. Scan the raw byte stream for text between `BT`/`ET` operators
//! 3. Extract strings from `Tj`, `TJ`, `'`, and `"` PDF text operators
//! 4. Decode basic hex strings and escaped parentheses
//! 5. If no text operators are found, report as a scanned (image-only) PDF
//!
//! # Limitations
//!
//! - `FlateDecode` streams, including object streams that hold page dictionaries,
//!   are inflated. Predictor-encoded streams and LZW are not. When no page
//!   object can be read, the page count is reported as unavailable.
//! - Character encoding: PDFs may use custom font encoding (`WinAnsi`, `MacRoman`, custom `ToUnicode` `CMaps`).
//!   This extractor outputs raw bytes within the printable ASCII range and replaces
//!   non-ASCII bytes with `?`.
//! - For full Unicode extraction with proper encoding, build with `--features pdf`
//!   to use the pdfium-backed handler.
//!
//! # Output format
//!
//! ```text
//! [PDF: 12 pages, text extracted]
//! # Extracted text follows...
//! ```
//! or
//! ```text
//! [PDF: 3 pages, scanned — no text layer. Use OCR or rebuild with --features pdf]
//! ```

use std::io::Read as _;

use anyhow::Result;
use flate2::read::{DeflateDecoder, ZlibDecoder};

use super::{ContentHandler, ConversionResult};

/// Maximum bytes to scan for text extraction (2 MB).
///
/// Protects against extremely large PDFs consuming excessive memory.
const MAX_SCAN_BYTES: usize = 2 * 1024 * 1024;

/// Maximum total inflated bytes to retain from `FlateDecode` streams.
///
/// Bounds memory + protects against zip-bomb content streams. Decompression
/// stops appending once this ceiling is reached.
const MAX_DECOMPRESSED_BYTES: usize = 8 * 1024 * 1024;

/// Most characters of a PDF in an answer, to prevent flooding LLM context
/// windows. A saved file has [`WHOLE_TEXT`] instead.
pub(super) const MAX_OUTPUT_CHARS: usize = 50_000;

/// No character limit: the scan, unpacking and reader limits still hold.
pub(super) const WHOLE_TEXT: usize = usize::MAX;

/// TJ adjustment, in thousandths of an em, wide enough to be a word space.
///
/// The number is subtracted from the text cursor (PDF 32000-1:2008, 9.4.3),
/// so a negative value opens a gap. On a 14-page born-digital paper the
/// values were bimodal: kerning sat above -100 and word spaces sat below
/// -180, clustered near -250. -160 is the empty middle.
const WORD_GAP_THOUSANDTHS: f64 = -160.0;

/// Classification of *why* a PDF has no extractable text layer in the light path.
///
/// Born-digital PDFs (with embedded fonts) must never be reported as "scanned":
/// they have a text layer the lightweight extractor simply could not decode
/// (e.g. custom CMap/ToUnicode font encoding). That is a distinct failure from a
/// genuinely image-only scan, which needs OCR.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PdfKind {
    /// Embedded fonts present → there is a text layer (born-digital).
    HasTextLayer,
    /// Only image `XObjects`, no fonts → genuine scan, needs OCR.
    ImageOnly,
    /// No clear font or image markers were found.
    Indeterminate,
}

/// Lightweight PDF handler (no pdfium dependency).
pub struct PdfLightHandler;

impl ContentHandler for PdfLightHandler {
    fn supported_types(&self) -> &[&str] {
        &["application/pdf"]
    }

    fn to_markdown(&self, bytes: &[u8], content_type: &str) -> Result<ConversionResult> {
        read(bytes, content_type, MAX_OUTPUT_CHARS)
    }
}

/// The reader's answer with at most `limit` characters.
pub(super) fn read(bytes: &[u8], content_type: &str, limit: usize) -> Result<ConversionResult> {
    convert_pdf(
        bytes,
        content_type,
        std::ffi::OsStr::new("pdftotext"),
        limit,
    )
}

/// The reader's answer with its warnings in `notices` and none in the
/// markdown, for a caller that has a place of its own for them.
#[cfg(feature = "pdf")]
pub(super) fn read_with_notices(
    bytes: &[u8],
    content_type: &str,
    limit: usize,
) -> Result<ConversionResult> {
    convert_pdf_notes(
        bytes,
        content_type,
        std::ffi::OsStr::new("pdftotext"),
        limit,
    )
}

/// [`PdfLightHandler::to_markdown`] with the second-opinion reader's program
/// named, so tests can stand in for poppler's `pdftotext`. The warnings come
/// first in the markdown, as they always did.
fn convert_pdf(
    bytes: &[u8],
    content_type: &str,
    pdftotext: &std::ffi::OsStr,
    limit: usize,
) -> Result<ConversionResult> {
    let mut result = convert_pdf_notes(bytes, content_type, pdftotext, limit)?;
    for note in std::mem::take(&mut result.notices) {
        result.markdown = format!("[WARNING: {note}]\n{}", result.markdown);
    }
    Ok(result)
}

/// The conversion itself: warnings are returned apart, in `notices`.
fn convert_pdf_notes(
    bytes: &[u8],
    content_type: &str,
    pdftotext: &std::ffi::OsStr,
    limit: usize,
) -> Result<ConversionResult> {
    let start = std::time::Instant::now();

    if !is_pdf(bytes) {
        anyhow::bail!("Not a PDF: missing %PDF- header");
    }

    let found_pages = count_pages(bytes);
    let scan = &bytes[..bytes.len().min(MAX_SCAN_BYTES)];

    // Collect stream contents (inflating FlateDecode, skipping images).
    // Born-digital PDFs keep their text inside compressed content streams,
    // which a raw byte scan cannot see.
    let (decompressed, streams_partial) = collect_stream_contents(scan).unwrap_or_default();

    // Scan decompressed streams first; fall back to raw bytes for
    // old-style uncompressed PDFs.
    let text = extract_pdf_text(&decompressed, limit).or_else(|| extract_pdf_text(scan, limit));
    // One character limit for both readers.
    let (text, text_cut) = match text {
        Some(t) => {
            let (t, over) = cap_chars(t, limit);
            (Some(t), over)
        }
        None => (None, false),
    };

    // Classify on raw bytes plus decompressed content, so fonts hidden
    // inside compressed object streams still count as a text layer.
    let kind = classify_pdf(scan, &decompressed);

    let scan_cut = bytes.len() > MAX_SCAN_BYTES;
    let mut chars = text.as_deref().map_or(0, |t| t.trim().chars().count());
    let mut notes = limit_notes(bytes.len(), streams_partial, text_cut);
    let page_count_suspect = implausible_parse(chars, found_pages, bytes.len());
    if page_count_suspect {
        notes.push(format!(
            "the built-in reader's result looks implausible: {chars} characters for a {} byte document",
            bytes.len()
        ));
    }

    // The built-in scanner found nothing, found too little, or only saw part
    // of the file: ask a full PDF reader before reporting anything as fact.
    let needs_second_opinion = chars == 0 || page_count_suspect || scan_cut || streams_partial;
    let mut text = text;
    // Pages as counted by the second opinion, kept only when its form-feed
    // total agrees with the page tree: (pages, pages with text).
    let mut counted_pages: Option<(usize, usize)> = None;
    // For a scan: how many pages to read, and the text of those that have some.
    let mut scan_pages = found_pages;
    let mut layer: Vec<String> = Vec::new();
    if needs_second_opinion {
        match run_pdftotext(pdftotext, bytes) {
            // Count even when the output is only page separators.
            Ok((full, discarded)) => {
                // Count before the character cap trims the output.
                let separated = if discarded {
                    None
                } else {
                    form_feed_pages(&full)
                };
                let counted = separated.filter(|&(total, _)| total == found_pages);
                // The program that will draw the pages counts them the same way.
                scan_pages = separated.map_or(found_pages, |(total, _)| total);
                let (full, over) = cap_chars(full, limit);
                let full_chars = full.trim().chars().count();
                if separated.is_some()
                    && implausible_parse(full_chars.max(chars), scan_pages, bytes.len())
                {
                    layer = full.split('\u{c}').map(str::to_string).collect();
                }
                if full_chars > chars {
                    text = Some(full);
                    chars = full_chars;
                    counted_pages = counted;
                    // The full reader saw the whole file, so what limited the
                    // built-in scan no longer applies; its own cut still does.
                    notes.clear();
                    if over {
                        notes.push(cut_note());
                    } else if discarded {
                        notes.push(format!(
                            "pdftotext wrote more than {} MiB; text beyond this point may be missing",
                            PDFTOTEXT_MAX_OUTPUT / (1024 * 1024)
                        ));
                    }
                    // A replacement still too thin for the file, by the same
                    // test that raised the doubt, stays doubtful.
                    if implausible_parse(chars, found_pages, bytes.len()) {
                        notes.push(format!(
                            "still implausible after pdftotext: {chars} characters for a {} byte document",
                            bytes.len()
                        ));
                    } else {
                        notes.push("text recovered with the system pdftotext".to_string());
                    }
                } else {
                    // The agreeing page total still holds, but pdftotext's
                    // pages-with-text count describes text not shown, so it
                    // is dropped (with_text = total adds no page line).
                    counted_pages = counted.map(|(total, _)| (total, total));
                    notes.push(no_more_text_note(full_chars));
                }
            }
            Err(why) => notes.push(format!("pdftotext fallback unavailable: {why}")),
        }
    } else if let Ok((full, false)) = run_pdftotext(pdftotext, bytes)
        && letters(&full) * 10 >= text.as_deref().map_or(0, letters) * 9
    {
        // The built-in reader is sure of its words, but gives no headings and
        // no tables. A reader that finds fewer words does not replace it.
        let (full, over) = cap_chars(full, limit);
        notes = over.then(cut_note).into_iter().collect();
        text = Some(full);
    }

    let (mut pages, text_pages) = reported_pages(counted_pages, page_count_suspect, found_pages);
    // No text at all, or so little that the file must hold more: read the
    // pages without text as pictures. A text layer never gets here.
    let mut scanned = None;
    if chars == 0 || !layer.is_empty() {
        let scan = super::pdf_scan::read(bytes, scan_pages, &layer, &beside(pdftotext), limit);
        if scan.markdown.is_some() {
            // The doubts so far were about the text layer.
            notes.clear();
            pages = scan_pages;
        }
        notes.extend(scan.notices);
        scanned = scan.markdown;
    }
    let markdown = scanned.unwrap_or_else(|| build_markdown(text, pages, kind, text_pages));

    Ok(ConversionResult {
        markdown,
        page_count: (pages > 0).then_some(pages),
        content_type: content_type.to_string(),
        elapsed_ms: start.elapsed().as_secs_f64() * 1000.0,
        quality: None,
        emptied_sections: Vec::new(),
        notices: notes,
    })
}

/// `pdftoppm` is installed with `pdftotext`, under a name that differs only here.
fn beside(pdftotext: &std::ffi::OsStr) -> std::ffi::OsString {
    pdftotext
        .to_string_lossy()
        .replace("pdftotext", "pdftoppm")
        .into()
}

/// What the built-in reader's own limits kept it from seeing or showing.
fn limit_notes(input_len: usize, streams_partial: bool, text_cut: bool) -> Vec<String> {
    let mut notes = Vec::new();
    if input_len > MAX_SCAN_BYTES {
        notes.push(format!(
            "only the first {} MiB of the {} byte PDF was scanned; text after that may be missing",
            MAX_SCAN_BYTES / (1024 * 1024),
            input_len
        ));
    }
    if streams_partial {
        notes.push(format!(
            "the compressed streams were only partly decoded (the {} MiB decode limit was reached); text in the rest may be missing",
            MAX_DECOMPRESSED_BYTES / (1024 * 1024)
        ));
    }
    if text_cut {
        notes.push(cut_note());
    }
    notes
}

/// The page count to report (0 = unknown) and, when some pages lack text,
/// how many have it. A page count that triggered the "implausible" verdict
/// is not shown as fact, unless the second opinion counted the same number
/// of pages (`counted`: pages, pages with text).
fn reported_pages(
    counted: Option<(usize, usize)>,
    page_count_suspect: bool,
    found_pages: usize,
) -> (usize, Option<usize>) {
    let pages = match counted {
        Some((total, _)) => total,
        None if page_count_suspect => 0,
        None => found_pages,
    };
    let text_pages =
        counted.and_then(|(total, with_text)| (with_text < total).then_some(with_text));
    (pages, text_pages)
}

/// The size of a text without its spaces and its Markdown signs.
fn letters(text: &str) -> usize {
    text.chars().filter(|c| c.is_alphanumeric()).count()
}

/// Note for a `pdftotext` result that did not replace the built-in text.
fn no_more_text_note(pdftotext_chars: usize) -> String {
    if pdftotext_chars == 0 {
        "pdftotext found no text either".to_string()
    } else {
        "pdftotext found no more text than the built-in reader".to_string()
    }
}

pub(super) fn cut_note() -> String {
    format!(
        "text output was cut at {MAX_OUTPUT_CHARS} characters; text beyond this point may be missing; \
         `-o FILE` saves the text without this limit"
    )
}

/// Returns `true` if bytes start with the `%PDF-` magic header.
pub(crate) fn is_pdf(bytes: &[u8]) -> bool {
    bytes.starts_with(b"%PDF-")
}

/// A big file that parsed to one page with almost no text, or to almost no
/// text per page, was probably misread rather than empty. An unknown page
/// count (0) is not itself a reason to doubt the parse.
fn implausible_parse(chars: usize, pages: usize, input_len: usize) -> bool {
    const ONE_PAGE_BIG_FILE: usize = 1024 * 1024;
    const ONE_PAGE_MIN_CHARS: usize = 2_000;
    const SPARSE_FILE: usize = 256 * 1024;
    const MIN_CHARS_PER_PAGE: usize = 20;
    (pages == 1 && input_len >= ONE_PAGE_BIG_FILE && chars < ONE_PAGE_MIN_CHARS)
        || (chars < MIN_CHARS_PER_PAGE.saturating_mul(pages.max(1)) && input_len >= SPARSE_FILE)
}

/// Longest `pdftotext`, or `pdftoppm` for a page, may run before it is killed.
pub(super) const PDFTOTEXT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// Most bytes kept from `pdftotext`; the rest is read and thrown away so the
/// child never blocks on a full pipe. Far above [`MAX_OUTPUT_CHARS`], which
/// trims the text afterwards.
///
/// With the place of every word the output is some ten times the text. The
/// picture `pdftoppm` draws is at most 12 MB before it is compressed.
const PDFTOTEXT_MAX_OUTPUT: usize = 16 * 1024 * 1024;

/// Address-space ceiling for the `pdftotext` child on Linux: 1 GiB is ample
/// for poppler on ordinary PDFs, and a hostile file cannot make it swallow
/// the host's memory. Not enforced on macOS, where `RLIMIT_AS` is ignored;
/// there the deadline and the output cap are the only bounds.
#[cfg(target_os = "linux")]
const PDFTOTEXT_MAX_ADDRESS_SPACE: u64 = 1024 * 1024 * 1024;

/// What was read from the child's stdout.
pub(super) struct Captured {
    pub(super) kept: Vec<u8>,
    /// Output beyond [`PDFTOTEXT_MAX_OUTPUT`] was read and dropped.
    pub(super) discarded: bool,
}

/// Read `stdout` to its end, keeping a bounded prefix.
fn capture(mut stdout: impl std::io::Read) -> std::io::Result<Captured> {
    let mut kept = Vec::new();
    let mut discarded = false;
    let mut buf = vec![0_u8; 64 * 1024];
    loop {
        let n = match stdout.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        let take = n.min(PDFTOTEXT_MAX_OUTPUT.saturating_sub(kept.len()));
        kept.extend_from_slice(&buf[..take]);
        discarded |= take < n;
    }
    Ok(Captured { kept, discarded })
}

/// Extract text with the given `pdftotext` program (poppler's, when
/// installed), its headings and tables as Markdown. A version that cannot say
/// where the words stand gives plain text. The flag is `true` when output
/// beyond the keep limit was dropped.
fn run_pdftotext(program: &std::ffi::OsStr, bytes: &[u8]) -> Result<(String, bool), String> {
    match run_pdftotext_within(program, bytes, &["-tsv"], PDFTOTEXT_TIMEOUT) {
        Ok((output, discarded)) => {
            let text = super::pdf_layout::markdown(&output).unwrap_or(output);
            Ok((text, discarded))
        }
        Err(why) if why.ends_with(UNKNOWN_OPTION) => {
            run_pdftotext_within(program, bytes, &[], PDFTOTEXT_TIMEOUT)
        }
        Err(why) => Err(why),
    }
}

/// End of the message when `pdftotext` does not know an option, as poppler
/// before 22.05 does not know `-tsv`: it exits with 99.
const UNKNOWN_OPTION: &str = ": 99";

/// Child setup: its own process group (so a kill reaches descendants that
/// would otherwise hold the output pipe open) and, on Linux, an address-space
/// limit.
fn confine(command: &mut std::process::Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        command.process_group(0);
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt as _;
        // SAFETY: the closure runs in the forked child before exec and calls
        // only `setrlimit`, which is async-signal-safe; it allocates nothing.
        unsafe {
            command.pre_exec(|| {
                let limit = libc::rlimit {
                    rlim_cur: PDFTOTEXT_MAX_ADDRESS_SPACE as libc::rlim_t,
                    rlim_max: PDFTOTEXT_MAX_ADDRESS_SPACE as libc::rlim_t,
                };
                if libc::setrlimit(libc::RLIMIT_AS, &raw const limit) == 0 {
                    Ok(())
                } else {
                    Err(std::io::Error::last_os_error())
                }
            });
        }
    }
    #[cfg(not(unix))]
    let _ = command;
}

/// Kill the child and everything it started, then reap the child.
fn kill_and_reap(child: &mut std::process::Child) {
    #[cfg(unix)]
    if let Ok(group) = libc::pid_t::try_from(child.id()) {
        // SAFETY: `killpg` only sends a signal. The group id is the child's
        // pid, made a group leader by `confine`; the kernel does not reuse
        // that id while any member of the group is alive.
        unsafe {
            libc::killpg(group, libc::SIGKILL);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Wait for the child to exit and its stdout to reach end of file, both
/// inside `deadline`.
fn wait_for_output(
    child: &mut std::process::Child,
    name: &str,
    output: &std::sync::mpsc::Receiver<std::io::Result<Captured>>,
    deadline: std::time::Instant,
    timeout: std::time::Duration,
) -> Result<(std::process::ExitStatus, Captured), String> {
    let timed_out = || format!("{name} timed out after {}s", timeout.as_secs());
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Ok(None) => return Err(timed_out()),
            Err(e) => return Err(format!("waiting for {name} failed: {e}")),
        }
    };
    // The child is gone, but a process it started can still hold the pipe.
    let left = deadline.saturating_duration_since(std::time::Instant::now());
    match output.recv_timeout(left) {
        Ok(Ok(captured)) => Ok((status, captured)),
        Ok(Err(e)) => Err(format!("reading {name} output failed: {e}")),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err(timed_out()),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            Err(format!("the {name} output reader stopped unexpectedly"))
        }
    }
}

fn run_pdftotext_within(
    program: &std::ffi::OsStr,
    bytes: &[u8],
    options: &[&str],
    timeout: std::time::Duration,
) -> Result<(String, bool), String> {
    let file = pdf_file(bytes)?;
    let mut command = std::process::Command::new(program);
    command.args(options).arg(file.path()).arg("-");
    let captured = run_poppler(command, "pdftotext", timeout)?;
    Ok((
        String::from_utf8_lossy(&captured.kept).into_owned(),
        captured.discarded,
    ))
}

/// The PDF as a file for poppler's programs, removed when it is dropped.
pub(super) fn pdf_file(bytes: &[u8]) -> Result<tempfile::NamedTempFile, String> {
    use std::io::Write as _;

    let mut file = tempfile::NamedTempFile::new().map_err(|e| e.to_string())?;
    file.write_all(bytes).map_err(|e| e.to_string())?;
    Ok(file)
}

/// End of the message when a program is missing.
pub(super) const NOT_INSTALLED: &str = " is not installed";

/// Run one of poppler's programs, called `name` in messages, and return what
/// it writes to standard output: confined, bounded, and killed at `timeout`.
pub(super) fn run_poppler(
    mut command: std::process::Command,
    name: &str,
    timeout: std::time::Duration,
) -> Result<Captured, String> {
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    confine(&mut command);
    let mut child = command.spawn().map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => format!("{name}{NOT_INSTALLED}"),
        _ => e.to_string(),
    })?;
    let Some(stdout) = child.stdout.take() else {
        kill_and_reap(&mut child);
        return Err(format!("{name} gave no output pipe"));
    };
    let (sender, output) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        let _ = sender.send(capture(stdout));
    });

    let deadline = std::time::Instant::now() + timeout;
    let outcome = wait_for_output(&mut child, name, &output, deadline, timeout);
    if outcome.is_err() {
        kill_and_reap(&mut child);
        // The kill closes the pipe, so the reader ends; give it a moment
        // rather than risk waiting forever on a child that escaped the group.
        let grace = std::time::Instant::now() + std::time::Duration::from_secs(1);
        while !reader.is_finished() && std::time::Instant::now() < grace {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
    if reader.is_finished() {
        let _ = reader.join();
    }
    let (status, captured) = outcome?;
    if !status.success() {
        return Err(format!("{name} exited with {status}"));
    }
    Ok(captured)
}

/// Page count from the page-tree root's `/Count`, or 0 when it is not safely
/// readable.
///
/// Two lexical passes ([`PageScan::scan`]) over the bytes up to the last
/// `%%EOF` find the last top-level `/Type /Pages` dictionary without `/Parent`;
/// its `/Count` is the count. Dictionaries inside `FlateDecode` object streams
/// are read too.
/// A malformed token, a stream whose `/Length` does not land on `endstream`,
/// or an object stream this reader cannot decode gives 0 — callers must not
/// invent a page count. The result is a heuristic, not a PDF parser's answer.
fn count_pages(bytes: &[u8]) -> usize {
    count_pages_with_budget(bytes, MAX_DECOMPRESSED_BYTES)
}

fn count_pages_with_budget(bytes: &[u8], budget: usize) -> usize {
    PageScan::scan(bytes, budget)
        .and_then(|scan| scan.root_count)
        .unwrap_or(0)
}

/// The unsigned integer at `bytes[i..]`, when it is a whole token and not the
/// start of an indirect reference `n g R`.
fn whole_integer(bytes: &[u8], i: usize) -> Option<usize> {
    let digits = bytes[i..].iter().take_while(|b| b.is_ascii_digit()).count();
    if digits == 0 {
        return None;
    }
    let end = i + digits;
    // `3x` and `3.5` are not integers.
    if bytes
        .get(end)
        .is_some_and(|&b| !is_pdf_delimiter_or_ws(b) && b != b'%')
    {
        return None;
    }
    // `12 0 R`: a second number follows.
    if bytes
        .get(skip_ws_comments(bytes, end))
        .is_some_and(u8::is_ascii_digit)
    {
        return None;
    }
    std::str::from_utf8(&bytes[i..end]).ok()?.parse().ok()
}

/// One lexical token of the page-count pass. Strings and comments are
/// consumed whole; names keep their raw spelling (compare with [`name_is`]).
#[derive(Clone, Copy)]
enum Tok<'a> {
    DictOpen,
    DictClose,
    ArrOpen,
    ArrClose,
    Str,
    Name(&'a [u8]),
    Int(i64),
    /// A keyword or any other bare token (`obj`, `R`, `stream`, `1.5`).
    Word(&'a [u8]),
}

/// The next token at `*i`, skipping whitespace and comments. `Ok(None)` at the
/// end of `bytes`; `Err` for an unclosed string or a stray `)` / `>`.
fn next_token<'a>(bytes: &'a [u8], i: &mut usize) -> Result<Option<Tok<'a>>, ()> {
    step();
    *i = skip_ws_comments(bytes, *i);
    let rest = &bytes[*i..];
    let Some(&b) = rest.first() else {
        return Ok(None);
    };
    let two = rest.get(..2);
    let (tok, used) = match b {
        b'<' if two == Some(b"<<") => (Tok::DictOpen, 2),
        b'>' if two == Some(b">>") => (Tok::DictClose, 2),
        b'<' => (Tok::Str, skip_hex_string(rest).ok_or(())?),
        b'(' => (Tok::Str, skip_literal_string(rest).ok_or(())?),
        b'[' => (Tok::ArrOpen, 1),
        b']' => (Tok::ArrClose, 1),
        b'>' | b')' => return Err(()),
        b'/' => {
            let (name, n) = pdf_name_at(rest).ok_or(())?;
            (Tok::Name(name), n)
        }
        _ => {
            let n = 1 + rest[1..]
                .iter()
                .take_while(|&&c| !is_pdf_delimiter_or_ws(c) && c != b'%')
                .count();
            let word = &rest[..n];
            (int_token(word).map_or(Tok::Word(word), Tok::Int), n)
        }
    };
    *i += used;
    Ok(Some(tok))
}

/// A whole integer token with an optional sign (`12`, `+3`, `-1`).
fn int_token(word: &[u8]) -> Option<i64> {
    let digits = word
        .strip_prefix(b"+")
        .or_else(|| word.strip_prefix(b"-"))
        .unwrap_or(word);
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(word).ok()?.parse().ok()
}

/// What the page-count pass keeps of one top-level dictionary.
#[derive(Default)]
struct TopDict {
    /// The `/Type` value as spelled in the file (`#xx` escapes not decoded),
    /// with its `/`; compare it with [`name_is`] or [`TopDict::is_type`].
    ty: Option<Vec<u8>>,
    has_parent: bool,
    count: Option<usize>,
    length: Option<Len>,
    /// Byte range of the dictionary, `<<` through `>>`.
    start: usize,
    end: usize,
}

/// A stream dictionary's `/Length`: a number, or the object (number,
/// generation) that holds it.
enum Len {
    Direct(usize),
    Ref(ObjKey),
}

type ObjKey = (usize, usize);
/// The distinct values of the `n g obj <int> endobj` objects, per object.
type Ints = std::collections::HashMap<ObjKey, std::collections::BTreeSet<usize>>;

/// Containers nested deeper than this make the whole scan give up.
const MAX_DEPTH: usize = 1024;

enum Val {
    Int(i64),
    Name(Vec<u8>),
    /// The `R` of an indirect reference.
    R,
    Other,
}

/// An open dictionary: the key being read and the value tokens seen for it.
#[derive(Default)]
struct DictFrame {
    dict: TopDict,
    key: Option<Vec<u8>>,
    vals: Vec<Val>,
}

enum Cont {
    Arr,
    Dict(DictFrame),
}

/// One forward lexical pass over a PDF; see [`PageScan::scan`] for the two
/// passes and [`PageScan::feed`] for the token handling.
#[derive(Default)]
struct PageScan {
    /// The last top-level dictionary closed: the one a `stream` keyword follows.
    last: Option<TopDict>,
    /// `/Count` of the last top-level `/Type /Pages` dictionary without
    /// `/Parent`; `None` when there is no such root or it has no usable count.
    root_count: Option<usize>,
    stack: Vec<Cont>,
    /// Every revision's value of each `n g obj <int> endobj` outside a stream.
    ints: Ints,
    /// The last few top-level tokens, to spot `n g obj <int> endobj`.
    recent: Vec<Recent>,
    /// Decompressed bytes still allowed for object streams.
    budget: usize,
    /// Length candidates tried so far, bounded by the size of the input.
    probes: usize,
}

#[derive(Clone, Copy, PartialEq)]
enum Recent {
    Int(i64),
    Obj,
    Other,
}

impl TopDict {
    /// Whether `/Type` spells the name `want` (`#xx` escapes decoded).
    fn is_type(&self, want: &[u8]) -> bool {
        self.ty.as_deref().is_some_and(|v| name_is(v, want))
    }
}

impl DictFrame {
    /// A name is the value of the pending key only while that key has none;
    /// otherwise it starts the next key.
    fn name(&mut self, raw: &[u8]) {
        if self.key.is_some() && self.vals.is_empty() {
            self.vals.push(Val::Name(raw.to_vec()));
        } else {
            self.finish_key();
            self.key = Some(raw.to_vec());
        }
    }

    fn finish_key(&mut self) {
        let vals = std::mem::take(&mut self.vals);
        let Some(key) = self.key.take() else { return };
        let is = |want: &[u8]| name_is(&key, want);
        match vals.as_slice() {
            [Val::Name(v)] if is(b"/Type") => self.dict.ty = Some(v.clone()),
            _ if is(b"/Parent") => self.dict.has_parent = true,
            [Val::Int(n)] if is(b"/Count") => self.dict.count = usize::try_from(*n).ok(),
            [Val::Int(n)] if is(b"/Length") => {
                self.dict.length = usize::try_from(*n).ok().map(Len::Direct);
            }
            [Val::Int(n), Val::Int(g), Val::R] if is(b"/Length") => {
                self.dict.length = usize::try_from(*n)
                    .ok()
                    .zip(usize::try_from(*g).ok())
                    .map(Len::Ref);
            }
            _ => {}
        }
    }
}

impl PageScan {
    /// Take one token that ended at byte `pos`.
    fn feed(&mut self, tok: Tok, pos: usize) -> Result<(), ()> {
        if self.stack.is_empty() {
            self.note_top_level(&tok);
        }
        let value = match tok {
            Tok::Name(n) => {
                if let Some(Cont::Dict(f)) = self.stack.last_mut() {
                    f.name(n);
                }
                return Ok(());
            }
            Tok::DictClose => {
                let Some(Cont::Dict(mut f)) = self.stack.pop() else {
                    return Err(());
                };
                f.finish_key();
                f.dict.end = pos;
                if self.stack.is_empty() {
                    if f.dict.is_type(b"/Pages") && !f.dict.has_parent {
                        self.root_count = f.dict.count;
                    }
                    self.last = Some(f.dict);
                }
                return Ok(());
            }
            Tok::ArrClose => {
                return matches!(self.stack.pop(), Some(Cont::Arr))
                    .then_some(())
                    .ok_or(());
            }
            Tok::Int(n) => Val::Int(n),
            Tok::Word(b"R") => Val::R,
            Tok::DictOpen | Tok::ArrOpen | Tok::Str | Tok::Word(_) => Val::Other,
        };
        // A nested container is one opaque value of the dictionary around it.
        if matches!(tok, Tok::DictOpen | Tok::ArrOpen) && self.stack.len() >= MAX_DEPTH {
            return Err(());
        }
        if let Some(Cont::Dict(f)) = self.stack.last_mut() {
            f.vals.push(value);
        }
        match tok {
            Tok::DictOpen => {
                let mut frame = DictFrame::default();
                frame.dict.start = pos - 2;
                self.stack.push(Cont::Dict(frame));
            }
            Tok::ArrOpen => self.stack.push(Cont::Arr),
            _ => {}
        }
        Ok(())
    }

    /// Record `n g obj <int> endobj` when `endobj` closes it.
    fn note_top_level(&mut self, tok: &Tok) {
        let now = match tok {
            Tok::Int(n) => Recent::Int(*n),
            Tok::Word(b"obj") => Recent::Obj,
            Tok::Word(b"endobj") => {
                if let [Recent::Int(n), Recent::Int(g), Recent::Obj, Recent::Int(v)] =
                    self.recent[self.recent.len().saturating_sub(4)..]
                    && let (Ok(n), Ok(g), Ok(v)) =
                        (usize::try_from(n), usize::try_from(g), usize::try_from(v))
                {
                    self.ints.entry((n, g)).or_default().insert(v);
                }
                Recent::Other
            }
            _ => Recent::Other,
        };
        self.recent.push(now);
        if self.recent.len() > 4 {
            self.recent.remove(0);
        }
    }
}

/// Where `endstream` ends when it starts at `pos`, after an optional line
/// break, and is a whole token.
fn endstream_at(bytes: &[u8], pos: usize) -> Option<usize> {
    let mut p = pos;
    for eol in [&b"\r\n"[..], b"\n", b"\r"] {
        if bytes.get(p..)?.starts_with(eol) {
            p += eol.len();
            break;
        }
    }
    let end = p + b"endstream".len();
    let boundary = bytes
        .get(end)
        .is_none_or(|&b| is_pdf_delimiter_or_ws(b) || b == b'%');
    (bytes.get(p..end)? == b"endstream" && boundary).then_some(end)
}

/// End of the input that counts: just after the last `%%EOF` that starts a
/// line and ends one. Bytes after it are not read.
fn eof_end(bytes: &[u8]) -> usize {
    (0..=bytes.len().saturating_sub(5))
        .rev()
        .find(|&at| {
            bytes[at..].starts_with(b"%%EOF")
                && (at == 0 || matches!(bytes[at - 1], b'\r' | b'\n'))
                && bytes.get(at + 5).is_none_or(|b| matches!(b, b'\r' | b'\n'))
        })
        .map_or(bytes.len(), |at| at + 5)
}

impl PageScan {
    /// Two passes over `bytes` up to the last `%%EOF`. The first cuts streams
    /// provisionally and only collects the integer objects outside them; the
    /// second confirms every stream against that index, and must collect the
    /// very same integers. `None` when a token is malformed, a stream cannot
    /// be confirmed, or the two passes disagree.
    fn scan(bytes: &[u8], budget: usize) -> Option<PageScan> {
        let bytes = &bytes[..eof_end(bytes)];
        let index = PageScan::lex(bytes, 0, None)?.ints;
        let scan = PageScan::lex(bytes, budget, Some(&index))?;
        (scan.ints == index).then_some(scan)
    }

    /// One lexical pass. With `index`, streams are confirmed and object
    /// streams are read; without it, streams are cut provisionally.
    fn lex(bytes: &[u8], budget: usize, index: Option<&Ints>) -> Option<PageScan> {
        let mut scan = PageScan {
            budget,
            ..PageScan::default()
        };
        let (mut i, mut after_dict) = (0, false);
        while let Some(tok) = next_token(bytes, &mut i).ok()? {
            let closes_top = matches!(tok, Tok::DictClose) && scan.stack.len() == 1;
            if matches!(tok, Tok::Word(b"stream")) && after_dict && scan.stack.is_empty() {
                let (start, end, after) = scan.skip_stream(bytes, i, index)?;
                if index.is_some() {
                    let (ds, de) = scan.last.as_ref().map(|d| (d.start, d.end))?;
                    scan.read_objstm(&bytes[ds..de], &bytes[start..end])?;
                }
                i = after;
            } else {
                scan.feed(tok, i).ok()?;
            }
            after_dict = closes_top;
        }
        scan.stack.is_empty().then_some(scan)
    }

    /// When the stream just skipped is an object stream, lex its decoded
    /// objects and append their top-level dictionaries in order. `None` when
    /// it cannot be read in full (other filters, predictors, over budget).
    fn read_objstm(&mut self, stream_dict: &[u8], data: &[u8]) -> Option<()> {
        if !self.last.as_ref()?.is_type(b"/ObjStm") {
            return Some(());
        }
        // Decode parameters (a predictor, or a reference to one) are beyond
        // this reader. The lookup is lexical: a `/DecodeParms` in a comment, a
        // string or a nested dictionary is not the stream's, and an escaped
        // spelling of the key is found too.
        if dict_value(stream_dict, b"/DecodeParms").is_some() {
            return None;
        }
        let limit = self.budget;
        let payload = match object_stream_filter(stream_dict) {
            StreamFilter::None => data[..data.len().min(limit)].to_vec(),
            StreamFilter::Flate => inflate_strict(data, limit)?,
            StreamFilter::Other => return None,
        };
        // Reaching the cap means the stream may hold more than was read.
        (payload.len() < limit).then_some(())?;
        self.budget -= payload.len();
        let mut i = 0;
        while let Some(tok) = next_token(&payload, &mut i).ok()? {
            self.feed(tok, i).ok()?;
        }
        self.stack.is_empty().then_some(())
    }

    /// Skip the body of the stream whose `stream` keyword ended at `kw_end`;
    /// returns (data start, data end, end of `endstream`). With an `index`
    /// the stream is confirmed only when exactly one distinct candidate
    /// `/Length` lands on `endstream`; without one, the end is a direct
    /// `/Length` that lands, else the first `endstream` (a provisional cut).
    fn skip_stream(
        &mut self,
        bytes: &[u8],
        kw_end: usize,
        index: Option<&Ints>,
    ) -> Option<(usize, usize, usize)> {
        let rest = bytes.get(kw_end..)?;
        let eol = if rest.starts_with(b"\r\n") {
            2
        } else {
            usize::from(rest.starts_with(b"\n"))
        };
        (eol > 0).then_some(())?;
        let data_start = kw_end + eol;
        let len = self.last.as_ref()?.length.as_ref();
        let Some(index) = index else {
            if let Some(Len::Direct(n)) = len
                && let Some((data_end, end)) = length_end(bytes, data_start, *n)
            {
                return Some((data_start, data_end, end));
            }
            let at = data_start + find_subsequence(bytes.get(data_start..)?, b"endstream")?;
            return Some((data_start, at, endstream_at(bytes, at)?));
        };
        let values: Vec<usize> = match len? {
            Len::Direct(n) => vec![*n],
            Len::Ref(key) => index.get(key)?.iter().copied().collect(),
        };
        self.probes += values.len();
        (self.probes <= bytes.len().saturating_mul(4) + 4096).then_some(())?;
        let mut hits = values.into_iter().filter_map(|n| {
            step();
            length_end(bytes, data_start, n)
        });
        let (data_end, end) = hits.next()?;
        hits.next().is_none().then_some((data_start, data_end, end))
    }
}

struct StreamSpan {
    dict_start: usize,
    dict_end: usize,
    data_start: usize,
    data_end: usize,
    after: usize,
}

/// What [`walk_stream`] found.
enum Walk {
    Stream(StreamSpan),
    /// A stream keyword whose `endstream` was never found.
    Unterminated,
    End,
}

/// PDF whitespace: NUL, TAB, LF, FF, CR, space.
fn is_pdf_whitespace(b: u8) -> bool {
    matches!(b, 0x00 | b'\t' | b'\n' | 0x0c | b'\r' | b' ')
}

/// Next real `stream … endstream` span at or after `from`.
///
/// The keyword counts only at depth zero, immediately after a dictionary.
/// Whitespace and comments may sit between that dictionary and the keyword.
/// A `stream` inside a string, a comment, or a name is not a stream. The walk
/// ends when a stream has no `endstream`.
fn next_stream(bytes: &[u8], from: usize) -> Option<StreamSpan> {
    match walk_stream(bytes, from) {
        Walk::Stream(span) => Some(span),
        Walk::Unterminated | Walk::End => None,
    }
}

/// [`next_stream`], telling a stream without an end from no stream at all.
fn walk_stream(bytes: &[u8], from: usize) -> Walk {
    let mut i = from;
    let mut depth = 0i32;
    let mut dict_start = from;
    let mut pending: Option<(usize, usize)> = None;

    while i < bytes.len() {
        match bytes[i] {
            b if is_pdf_whitespace(b) => i += 1,
            b'%' => {
                i += 1;
                while i < bytes.len() && bytes[i] != b'\n' && bytes[i] != b'\r' {
                    i += 1;
                }
            }
            b'(' => {
                if depth == 0 {
                    pending = None;
                }
                match skip_literal_string(&bytes[i..]) {
                    Some(n) => i += n,
                    // The rest of the file is inside a string that never closes.
                    None => return Walk::Unterminated,
                }
            }
            b'<' if bytes.get(i + 1) == Some(&b'<') => {
                if depth == 0 {
                    dict_start = i;
                    pending = None;
                }
                depth += 1;
                i += 2;
            }
            b'>' if bytes.get(i + 1) == Some(&b'>') => {
                if depth > 0 {
                    depth -= 1;
                    i += 2;
                    if depth == 0 {
                        pending = Some((dict_start, i));
                    }
                } else {
                    i += 2;
                }
            }
            b'<' => {
                if depth == 0 {
                    pending = None;
                }
                match skip_hex_string(&bytes[i..]) {
                    Some(n) => i += n,
                    None => return Walk::Unterminated,
                }
            }
            b'/' => {
                if depth == 0 {
                    pending = None;
                }
                i += 1;
                while i < bytes.len()
                    && !is_pdf_delimiter_or_ws(bytes[i])
                    && bytes[i] != b'%'
                    && !is_pdf_whitespace(bytes[i])
                {
                    i += 1;
                }
            }
            _ => {
                if is_pdf_delimiter_or_ws(bytes[i]) {
                    if depth == 0 {
                        pending = None;
                    }
                    i += 1;
                    continue;
                }
                let token_start = i;
                while i < bytes.len()
                    && !is_pdf_delimiter_or_ws(bytes[i])
                    && bytes[i] != b'%'
                    && !is_pdf_whitespace(bytes[i])
                {
                    i += 1;
                }
                if depth != 0 {
                    continue;
                }
                if &bytes[token_start..i] == b"stream"
                    && let Some((start, end)) = pending
                {
                    return stream_span(bytes, token_start, start, end)
                        .map_or(Walk::Unterminated, Walk::Stream);
                }
                pending = None;
            }
        }
    }
    // A dictionary still open at the end of the file was cut off.
    if depth > 0 {
        Walk::Unterminated
    } else {
        Walk::End
    }
}

/// Body of a stream whose keyword starts at `keyword`.
///
/// The end is fixed by a validated direct `/Length` when `endstream` really
/// stands there. Otherwise the first `endstream` is taken as the end (what the
/// text extraction has always done), since that word may sit inside the data.
fn stream_span(
    bytes: &[u8],
    keyword: usize,
    dict_start: usize,
    dict_end: usize,
) -> Option<StreamSpan> {
    let mut data_start = keyword + b"stream".len();
    if bytes.get(data_start) == Some(&b'\r') {
        data_start += 1;
    }
    if bytes.get(data_start) == Some(&b'\n') {
        data_start += 1;
    }
    let dict = &bytes[dict_start..dict_end];
    let declared = direct_length(dict);
    let (data_end, after) =
        if let Some(found) = declared.and_then(|len| length_end(bytes, data_start, len)) {
            found
        } else {
            let end = data_start + find_subsequence(&bytes[data_start..], b"endstream")?;
            (end, end + b"endstream".len())
        };
    Some(StreamSpan {
        dict_start,
        dict_end,
        data_start,
        data_end,
        after,
    })
}

/// The dictionary's own `/Length` as a whole integer (not `/Length1`, not one
/// in a nested dictionary, string or comment; `12 0 R` and `3x` are not).
fn direct_length(dict: &[u8]) -> Option<usize> {
    let at = dict_value(dict, b"/Length")?;
    whole_integer(dict, skip_ws_comments(dict, at))
}

/// Where a stream of `len` bytes starting at `data_start` ends, and where the
/// walk resumes, when the keyword `endstream` follows (after an optional EOL).
/// Data that holds the word `endstream` does not cut the body short then.
fn length_end(bytes: &[u8], data_start: usize, len: usize) -> Option<(usize, usize)> {
    let end = data_start.checked_add(len)?;
    Some((end, endstream_at(bytes, end)?))
}

/// The `/Filter` of a stream dictionary, as far as the light reader can decode it.
enum StreamFilter {
    None,
    Flate,
    Other,
}

/// Read the `/Filter` value: absent, a single `/FlateDecode` (bare or as a
/// one-element array), or anything else.
fn object_stream_filter(dict: &[u8]) -> StreamFilter {
    // The dictionary's own `/Filter`; one in a comment or a nested dictionary
    // is not the stream's.
    let Some(at) = dict_value(dict, b"/Filter") else {
        return StreamFilter::None;
    };
    let rest = &dict[at..];
    let mut i = skip_ws_comments(rest, 0);
    let in_array = rest.get(i) == Some(&b'[');
    if in_array {
        i = skip_ws_comments(rest, i + 1);
    }
    let Some((name, n)) = pdf_name_at(&rest[i..]) else {
        return StreamFilter::Other;
    };
    i = skip_ws_comments(rest, i + n);
    let closed = !in_array || rest.get(i) == Some(&b']');
    if name == b"/FlateDecode" && closed {
        StreamFilter::Flate
    } else {
        StreamFilter::Other
    }
}

fn pdf_name_at(bytes: &[u8]) -> Option<(&[u8], usize)> {
    if bytes.first() != Some(&b'/') {
        return None;
    }
    let mut i = 1;
    while i < bytes.len()
        && !is_pdf_delimiter_or_ws(bytes[i])
        && bytes[i] != b'%'
        && !is_pdf_whitespace(bytes[i])
    {
        i += 1;
    }
    Some((&bytes[..i], i.max(1)))
}

fn skip_pdf_ws(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && is_pdf_whitespace(bytes[i]) {
        i += 1;
    }
    i
}

// Test hook: counts the scanning steps of the structure walks, so a test can
// assert that cost grows linearly with the input without timing anything.
#[cfg(test)]
thread_local! {
    static STEPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// One scanning step (a byte examined or skipped by a structure walk).
#[inline]
fn step() {
    #[cfg(test)]
    STEPS.with(|s| s.set(s.get() + 1));
}

/// Skip whitespace and `%` comments (a comment runs to the end of the line).
fn skip_ws_comments(bytes: &[u8], mut i: usize) -> usize {
    loop {
        i = skip_pdf_ws(bytes, i);
        if bytes.get(i) != Some(&b'%') {
            return i;
        }
        while i < bytes.len() && bytes[i] != b'\n' && bytes[i] != b'\r' {
            step();
            i += 1;
        }
    }
}

/// Length of the literal string `(...)` at the start of `bytes`, escapes and
/// nested parentheses included, without decoding it. `None` when it never
/// closes. The structure scans need only where a string ends.
fn skip_literal_string(bytes: &[u8]) -> Option<usize> {
    let mut depth = 0usize;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            // The escaped byte goes with the backslash; an escaped `)` or `(`
            // does not change the depth.
            b'\\' => i += 1,
            b'(' => depth += 1,
            b')' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(i + 1);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Length of the hex string `<...>` at the start of `bytes`; `None` when it
/// never closes.
fn skip_hex_string(bytes: &[u8]) -> Option<usize> {
    bytes[1..]
        .iter()
        .position(|&b| b == b'>')
        .map(|end| end + 2)
}

/// Where the value of the key `key` starts in the dictionary `dict` (the bytes
/// from `<<` on), counting only keys of that dictionary itself. Keys inside a
/// nested dictionary, a string, a hex string or a comment do not count, and
/// the name must match exactly (`/Length` is not `/Length1`). `None` when the
/// dictionary has no such key.
fn dict_value(dict: &[u8], key: &[u8]) -> Option<usize> {
    let mut depth = 0usize; // dictionary nesting
    let mut arrays = 0usize; // array nesting; a name inside one is never a key
    // The name just read was a key of this dictionary, so a name that follows
    // is its value, not another key (`/Subtype /Length`).
    let mut after_key = false;
    let mut i = 0;
    while i < dict.len() {
        match dict[i] {
            b if is_pdf_whitespace(b) => i += 1,
            b'%' => i = skip_ws_comments(dict, i),
            b'(' => {
                after_key = false;
                i += skip_literal_string(&dict[i..])?;
            }
            b'<' if dict.get(i + 1) == Some(&b'<') => {
                depth += 1;
                after_key = false;
                i += 2;
            }
            b'>' if dict.get(i + 1) == Some(&b'>') => {
                depth = depth.saturating_sub(1);
                after_key = false;
                i += 2;
            }
            b'<' => {
                after_key = false;
                i += skip_hex_string(&dict[i..])?;
            }
            b'[' => {
                arrays += 1;
                after_key = false;
                i += 1;
            }
            b']' => {
                arrays = arrays.saturating_sub(1);
                i += 1;
            }
            b'/' => {
                let (name, n) = pdf_name_at(&dict[i..])?;
                if depth == 1 && arrays == 0 && !after_key {
                    if name_is(name, key) {
                        return Some(i + n);
                    }
                    after_key = true;
                } else {
                    after_key = false;
                }
                i += n;
            }
            _ => {
                after_key = false;
                i += 1;
            }
        }
    }
    None
}

/// Whether the name `name` (with its `/`) spells `key` once `#xx` escapes are
/// decoded: `/Par#65nt` is `/Parent`.
fn name_is(name: &[u8], key: &[u8]) -> bool {
    let (mut i, mut k) = (0, 0);
    while i < name.len() {
        let escaped = match (name[i], name.get(i + 1), name.get(i + 2)) {
            (b'#', Some(h), Some(l)) if h.is_ascii_hexdigit() && l.is_ascii_hexdigit() => {
                u8::from_str_radix(std::str::from_utf8(&[*h, *l]).unwrap_or("zz"), 16).ok()
            }
            _ => None,
        };
        let (byte, used) = escaped.map_or((name[i], 1), |b| (b, 3));
        if key.get(k) != Some(&byte) {
            return false;
        }
        k += 1;
        i += used;
    }
    k == key.len()
}

/// Extract text from PDF byte stream using operator-based scanning.
///
/// Looks for `BT`/`ET` (Begin Text / End Text) blocks and extracts
/// strings from `Tj`, `TJ`, `'`, `"` operators within them. Scanning stops
/// once more than `limit` characters are in hand, so the caller
/// can tell a page that exactly fits from one with text left over
/// ([`cap_chars`] does the trimming and reports the difference).
fn extract_pdf_text(bytes: &[u8], limit: usize) -> Option<String> {
    let mut output = String::with_capacity(4096);
    let mut in_bt_block = false;
    let mut pending_strings: Vec<String> = Vec::new();
    let mut i = 0;

    while i < bytes.len() && !over_char_cap(&output, limit) {
        // Scan for BT marker (Begin Text)
        if !in_bt_block {
            if bytes[i..].starts_with(b"BT") && is_pdf_token_boundary(bytes, i, 2) {
                in_bt_block = true;
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }

        // Within BT block: scan for ET or string/operator tokens
        if bytes[i..].starts_with(b"ET") && is_pdf_token_boundary(bytes, i, 2) {
            // Flush pending strings
            flush_strings(&mut pending_strings, &mut output);
            in_bt_block = false;
            i += 2;
            continue;
        }

        // Parse a PDF literal string: (...)
        if bytes[i] == b'('
            && let Some((s, consumed)) = parse_literal_string(&bytes[i..])
        {
            pending_strings.push(s);
            i += consumed;
            continue;
        }

        // Parse a PDF hex string: <...>
        if bytes[i] == b'<'
            && bytes.get(i + 1).is_some_and(|&b| b != b'<')
            && let Some((s, consumed)) = parse_hex_string(&bytes[i..])
        {
            pending_strings.push(s);
            i += consumed;
            continue;
        }

        // Array operator TJ: [ (str1) spacing (str2) ... ] TJ
        if bytes[i] == b'['
            && let Some((strings, consumed)) = parse_array_strings(&bytes[i..])
        {
            pending_strings.extend(strings);
            i += consumed;
            continue;
        }

        // Operator after string(s): Tj, TJ, ', "
        if matches!(bytes[i], b'T' | b'\'' | b'"') {
            let op_end = scan_operator_end(bytes, i);
            let op = &bytes[i..op_end];
            match op {
                b"Tj" | b"TJ" | b"'" | b"\"" => {
                    flush_strings(&mut pending_strings, &mut output);
                }
                _ => {}
            }
            i = op_end;
            continue;
        }

        // Td / TD / T* — new line operators: add a newline
        if bytes[i] == b'T' && i + 1 < bytes.len() && matches!(bytes[i + 1], b'd' | b'D' | b'*') {
            if !output.is_empty() && !output.ends_with('\n') {
                output.push('\n');
            }
            i += 2;
            continue;
        }

        i += 1;
    }

    if output.trim().is_empty() {
        None
    } else {
        Some(output)
    }
}

/// `true` once `text` holds more than `limit` characters. Bytes
/// are at least characters, so the character count is taken only when the
/// byte length could already exceed the cap.
pub(super) fn over_char_cap(text: &str, limit: usize) -> bool {
    text.len() > limit && text.chars().count() > limit
}

/// Whether a page's extracted text counts as text: anything but whitespace.
/// The one predicate for counting pages with text, shared with the pdfium
/// reader so both count the same way.
pub(crate) fn page_has_text(page_text: &str) -> bool {
    !page_text.trim().is_empty()
}

/// The one-line statement for a PDF where some pages held no text, from an
/// exact count: `None` unless some, but not all, of the pages had text.
/// Only the pdfium reader (`pdf.rs`, behind the `pdf` feature) calls it.
#[cfg(any(feature = "pdf", test))]
pub(crate) fn text_pages_line(pages_with_text: usize, page_count: usize) -> Option<String> {
    (pages_with_text > 0 && pages_with_text < page_count).then(|| {
        format!(
            "[PDF: text found on {pages_with_text} of {page_count} pages \
             (counted in the PDF data received)]"
        )
    })
}

/// Pages in the output of a tool that ends every page with a form feed
/// (poppler's `pdftotext` does): `(pages, pages with text)`.
///
/// The separators are counted on the raw output, before blank pages are
/// dropped. `None` when the output has no form feed, or has text after the
/// last one (a final page with no separator means the format is not the one
/// this counts), so a wrong count is never reported.
fn form_feed_pages(output: &str) -> Option<(usize, usize)> {
    let mut pages: Vec<&str> = output.split('\u{c}').collect();
    let tail = pages.pop()?;
    if pages.is_empty() || page_has_text(tail) {
        return None;
    }
    let with_text = pages.iter().filter(|page| page_has_text(page)).count();
    Some((pages.len(), with_text))
}

/// Keep at most `limit` characters; `true` when text was dropped.
pub(super) fn cap_chars(text: String, limit: usize) -> (String, bool) {
    match text.char_indices().nth(limit) {
        Some((end, _)) => (text[..end].to_string(), true),
        None => (text, false),
    }
}

/// Flush pending string segments as a single line.
fn flush_strings(pending: &mut Vec<String>, output: &mut String) {
    if pending.is_empty() {
        return;
    }
    let line: String = pending.drain(..).collect();
    let trimmed = line.trim();
    if !trimmed.is_empty() {
        if !output.is_empty() && !output.ends_with('\n') {
            output.push(' ');
        }
        output.push_str(trimmed);
    }
}

/// Returns `true` if position `i + len` is a PDF token boundary
/// (whitespace, end of stream, or a PDF delimiter character).
fn is_pdf_token_boundary(bytes: &[u8], i: usize, len: usize) -> bool {
    // Also require that the character BEFORE i is a boundary (not inside a longer token)
    let before_ok = i == 0 || is_pdf_delimiter_or_ws(bytes[i - 1]);
    let after_ok = i + len >= bytes.len() || is_pdf_delimiter_or_ws(bytes[i + len]);
    before_ok && after_ok
}

fn is_pdf_delimiter_or_ws(b: u8) -> bool {
    is_pdf_whitespace(b)
        || matches!(
            b,
            b'(' | b')' | b'[' | b']' | b'{' | b'}' | b'/' | b'<' | b'>'
        )
}

/// Parse a PDF literal string `(text)`, handling escaped characters and nested parens.
///
/// Returns `(decoded_string, bytes_consumed)` or `None` if malformed.
fn parse_literal_string(bytes: &[u8]) -> Option<(String, usize)> {
    if bytes.first() != Some(&b'(') {
        return None;
    }
    // One boundary rule for every scan: `skip_literal_string`. What is decoded
    // is the text between the opening and the closing parenthesis.
    let end = skip_literal_string(bytes)?;
    let bytes = &bytes[..end - 1];
    let mut result = String::new();
    let mut i = 1;

    while i < bytes.len() {
        match bytes[i] {
            b'\\' if i + 1 < bytes.len() => {
                match bytes[i + 1] {
                    b'n' => {
                        result.push('\n');
                        i += 2;
                    }
                    b'r' => {
                        result.push('\r');
                        i += 2;
                    }
                    b't' => {
                        result.push('\t');
                        i += 2;
                    }
                    b'b' => {
                        result.push('\u{8}');
                        i += 2;
                    }
                    b'f' => {
                        result.push('\u{c}');
                        i += 2;
                    }
                    // Octal escape `\ddd` (1-3 octal digits) per PDF spec —
                    // e.g. \050 → '(', \051 → ')'. Without this the digits leak
                    // into the text as literal mojibake (#195).
                    d @ b'0'..=b'7' => {
                        let mut val = (d - b'0') as u32;
                        let mut consumed = 2;
                        for k in 0..2 {
                            match bytes.get(i + 2 + k) {
                                Some(&c @ b'0'..=b'7') => {
                                    val = val * 8 + (c - b'0') as u32;
                                    consumed += 1;
                                }
                                _ => break,
                            }
                        }
                        let byte = (val & 0xFF) as u8;
                        if byte.is_ascii_graphic() || byte == b' ' {
                            result.push(char::from(byte));
                        }
                        i += consumed;
                    }
                    // `\<newline>` is a line continuation: emit nothing.
                    b'\n' => i += 2,
                    b'\r' => {
                        i += 2;
                        if bytes.get(i) == Some(&b'\n') {
                            i += 1;
                        }
                    }
                    c => {
                        // `\(`, `\)`, `\\`, and any other escaped char → literal.
                        result.push(char::from(c));
                        i += 2;
                    }
                }
            }
            // Balanced inner parentheses are part of the text.
            b'(' | b')' => {
                result.push(char::from(bytes[i]));
                i += 1;
            }
            b => {
                // Keep printable ASCII, replace non-ASCII with '?'
                if b.is_ascii_graphic() || b == b' ' {
                    result.push(char::from(b));
                }
                i += 1;
            }
        }
    }
    Some((sanitize_pdf_string(&result), end))
}

/// Parse a PDF hex string `<4865 6C6C 6F>`, returning `(decoded_utf8, bytes_consumed)`.
fn parse_hex_string(bytes: &[u8]) -> Option<(String, usize)> {
    if bytes.first() != Some(&b'<') {
        return None;
    }
    let end = skip_hex_string(bytes)? - 2;
    let hex_slice = &bytes[1..=end];
    let decoded = decode_hex_string(hex_slice);
    Some((decoded, end + 2))
}

/// Decode a PDF hex string (ASCII hex pairs, spaces ignored).
fn decode_hex_string(hex: &[u8]) -> String {
    let digits: Vec<u8> = hex
        .iter()
        .filter(|&&b| !b.is_ascii_whitespace())
        .copied()
        .collect();
    let mut result = String::new();
    let mut j = 0;
    while j < digits.len() {
        let hi = hex_digit(digits[j]);
        let lo = if j + 1 < digits.len() {
            hex_digit(digits[j + 1])
        } else {
            Some(0)
        };
        match (hi, lo) {
            (Some(h), Some(l)) => {
                let byte: u8 = (h << 4) | l;
                if byte.is_ascii_graphic() || byte == b' ' {
                    result.push(char::from(byte));
                }
                j += 2;
            }
            _ => {
                j += 1;
            }
        }
    }
    result
}

fn hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Parse a PDF array `[ (str1) adj (str2) ... ]` used by the TJ operator.
///
/// Consecutive positioning numbers are summed. A total of
/// [`WORD_GAP_THOUSANDTHS`] or less becomes one space before the next
/// non-empty string. An empty string does not consume that total, and a
/// comment is not a number. The space is stored in the preceding string so
/// later joining cannot drop it.
fn parse_array_strings(bytes: &[u8]) -> Option<(Vec<String>, usize)> {
    if bytes.first() != Some(&b'[') {
        return None;
    }
    let mut strings = Vec::new();
    let mut i = 1;
    let mut adjust = 0.0;
    let mut saw_adjust = false;

    while i < bytes.len() {
        match bytes[i] {
            b']' => return Some((strings, i + 1)),
            b'%' => {
                i += 1;
                while i < bytes.len() && bytes[i] != b'\n' && bytes[i] != b'\r' {
                    i += 1;
                }
            }
            b'(' => {
                if let Some((s, consumed)) = parse_literal_string(&bytes[i..]) {
                    take_tj_piece(&mut strings, &s, &mut adjust, &mut saw_adjust);
                    i += consumed;
                } else {
                    i += 1;
                }
            }
            b'<' if bytes.get(i + 1).is_some_and(|&b| b != b'<') => {
                if let Some((s, consumed)) = parse_hex_string(&bytes[i..]) {
                    take_tj_piece(&mut strings, &s, &mut adjust, &mut saw_adjust);
                    i += consumed;
                } else {
                    i += 1;
                }
            }
            b'+' | b'-' | b'.' | b'0'..=b'9' => {
                if let Some((n, consumed)) = parse_pdf_number(&bytes[i..]) {
                    adjust += n;
                    saw_adjust = true;
                    i += consumed;
                } else {
                    i += 1;
                }
            }
            _ => {
                i += 1;
            }
        }
    }
    None // unclosed array
}

fn take_tj_piece(strings: &mut Vec<String>, piece: &str, adjust: &mut f64, saw_adjust: &mut bool) {
    let gap = *saw_adjust && *adjust <= WORD_GAP_THOUSANDTHS;
    if push_tj_piece(strings, piece, gap) {
        *adjust = 0.0;
        *saw_adjust = false;
    }
}

fn push_tj_piece(strings: &mut Vec<String>, piece: &str, gap: bool) -> bool {
    if piece.is_empty() {
        return false;
    }
    if gap && let Some(prev) = strings.last_mut() {
        if !prev.ends_with(' ') && !piece.starts_with(' ') {
            prev.push(' ');
        }
        prev.push_str(piece);
    } else {
        strings.push(piece.to_string());
    }
    true
}

/// Parse a PDF number (`-250`, `16.5`, `-.5`). Returns the value and the
/// number of bytes consumed.
fn parse_pdf_number(bytes: &[u8]) -> Option<(f64, usize)> {
    let mut i = 0;
    if matches!(bytes.first(), Some(b'+' | b'-')) {
        i = 1;
    }
    if i >= bytes.len() {
        return None;
    }
    let mut saw_digit = false;
    let mut saw_dot = false;
    while i < bytes.len() {
        match bytes[i] {
            b'0'..=b'9' => {
                saw_digit = true;
                i += 1;
            }
            b'.' if !saw_dot => {
                saw_dot = true;
                i += 1;
            }
            _ => break,
        }
    }
    if !saw_digit {
        return None;
    }
    let text = std::str::from_utf8(&bytes[..i]).ok()?;
    Some((text.parse().ok()?, i))
}

/// Find the end of a PDF operator token starting at `i`.
fn scan_operator_end(bytes: &[u8], i: usize) -> usize {
    let mut j = i;
    while j < bytes.len() && !is_pdf_delimiter_or_ws(bytes[j]) {
        j += 1;
    }
    j
}

/// Replace control characters and excessive whitespace in extracted PDF strings.
fn sanitize_pdf_string(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() && c != '\n' { ' ' } else { c })
        .collect()
}

/// Collect decoded `stream … endstream` payloads from a PDF for text scanning.
///
/// `FlateDecode` (zlib) streams are inflated; uncompressed content streams are
/// kept verbatim; image streams (`/DCTDecode`, `/CCITTFaxDecode`, `/JPXDecode`,
/// `/Subtype /Image`) are skipped — they carry no text. Returns `None` when no
/// streams are found so the caller can fall back to a raw byte scan.
///
/// ponytail: heuristic stream walker, not a full PDF parser. It does not apply
/// PNG/TIFF predictors (used by some object/xref streams) or LZW; such streams
/// simply yield no text rather than wrong text. Upgrade path: `--features pdf`
/// (pdfium) for full-fidelity decoding. The walk itself is [`next_stream`].
fn collect_stream_contents(bytes: &[u8]) -> Option<(Vec<u8>, bool)> {
    let mut out: Vec<u8> = Vec::new();
    let mut found_any = false;
    let mut partial = false;
    let mut cursor = 0usize;

    while let Some(span) = next_stream(bytes, cursor) {
        found_any = true;
        let dict = &bytes[span.dict_start..span.dict_end];
        let data = &bytes[span.data_start..span.data_end];
        cursor = span.after;

        if dict_is_image(dict) {
            continue;
        }

        if window_contains(dict, b"/FlateDecode") {
            if let Some(inflated) = inflate_flate(data) {
                // A body that filled the inflate limit may have more behind it.
                partial |= inflated.len() >= MAX_DECOMPRESSED_BYTES;
                partial |= !append_capped(&mut out, &inflated);
            }
        } else if !window_contains(dict, b"Decode") {
            // Uncompressed content stream — keep verbatim.
            partial |= !append_capped(&mut out, data);
        }

        if out.len() >= MAX_DECOMPRESSED_BYTES {
            // Streams still unread behind a full buffer are dropped text.
            partial |= next_stream(bytes, cursor).is_some();
            break;
        }
    }

    found_any.then_some((out, partial))
}

/// Append `src` to `dst` without exceeding [`MAX_DECOMPRESSED_BYTES`];
/// `false` when some of `src` did not fit.
fn append_capped(dst: &mut Vec<u8>, src: &[u8]) -> bool {
    let room = MAX_DECOMPRESSED_BYTES.saturating_sub(dst.len());
    dst.extend_from_slice(&src[..src.len().min(room)]);
    src.len() <= room
}

/// Returns `true` if a stream dictionary window denotes image data (no text).
fn dict_is_image(dict: &[u8]) -> bool {
    window_contains(dict, b"/DCTDecode")
        || window_contains(dict, b"/CCITTFaxDecode")
        || window_contains(dict, b"/JPXDecode")
        || window_contains(dict, b"/JBIG2Decode")
        || window_contains(dict, b"/Image")
}

/// Inflate a zlib (`FlateDecode`) stream, capped at [`MAX_DECOMPRESSED_BYTES`].
///
/// Tries zlib (with header) first, then raw DEFLATE for producers that omit it.
/// Partial output is accepted: a truncated/corrupt tail still yields the text
/// decoded so far.
fn inflate_flate(data: &[u8]) -> Option<Vec<u8>> {
    let buf = inflate_capped(data, MAX_DECOMPRESSED_BYTES);
    if buf.is_empty() { None } else { Some(buf) }
}

/// Inflate at most `limit` bytes. A short or failed decode keeps the bytes
/// already emitted, so a caller can charge them against a budget.
fn inflate_capped(data: &[u8], limit: usize) -> Vec<u8> {
    if limit == 0 || data.is_empty() {
        return Vec::new();
    }
    let mut buf = Vec::new();
    let mut z = ZlibDecoder::new(data).take(limit as u64);
    let _ = z.read_to_end(&mut buf);
    if buf.is_empty() {
        let mut raw = DeflateDecoder::new(data).take(limit as u64);
        let _ = raw.read_to_end(&mut buf);
    }
    if buf.len() > limit {
        buf.truncate(limit);
    }
    buf
}

/// Inflate a zlib or raw deflate stream that must reach its end marker.
///
/// Returns `None` for corrupt or truncated data, so a caller never mistakes a
/// partial body for a whole. Output stops once it reaches `limit` bytes; the
/// caller treats a body at the limit as incomplete.
fn inflate_strict(data: &[u8], limit: usize) -> Option<Vec<u8>> {
    use flate2::{Decompress, FlushDecompress, Status};
    'format: for zlib in [true, false] {
        let mut d = Decompress::new(zlib);
        let mut out = Vec::new();
        while out.len() < limit {
            out.reserve((limit - out.len()).min(64 * 1024));
            let (in_before, out_before) = (d.total_in(), d.total_out());
            let input = data.get(usize::try_from(in_before).ok()?..)?;
            match d.decompress_vec(input, &mut out, FlushDecompress::None) {
                Ok(Status::StreamEnd) => return Some(out),
                Ok(_) if (d.total_in(), d.total_out()) != (in_before, out_before) => {}
                // No progress and no end marker: the stream was cut short.
                _ => continue 'format,
            }
        }
        return Some(out);
    }
    None
}

/// Classify why a PDF has (or lacks) a text layer, for honest messaging (#195).
///
/// An embedded font anywhere (raw bytes or decompressed streams) means the
/// document has a real text layer — it must never be labelled "scanned".
fn classify_pdf(raw: &[u8], decompressed: &[u8]) -> PdfKind {
    let has_font = window_contains(raw, b"/Font")
        || window_contains(raw, b"/FontDescriptor")
        || window_contains(decompressed, b"/Font")
        || window_contains(decompressed, b"/FontDescriptor");
    if has_font {
        return PdfKind::HasTextLayer;
    }

    let has_image = dict_is_image(raw) || dict_is_image(decompressed);
    if has_image {
        return PdfKind::ImageOnly;
    }

    PdfKind::Indeterminate
}

/// Returns `true` if `haystack` contains `needle`.
fn window_contains(haystack: &[u8], needle: &[u8]) -> bool {
    find_subsequence(haystack, needle).is_some()
}

/// First index of `needle` in `haystack`, or `None`.
fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Build the final markdown output from extracted text and page count.
///
/// `text_pages` is the number of pages that held text when that is fewer than
/// `page_count` and a tool counted them exactly; the page count is then
/// stated as "found on P of N pages".
fn build_markdown(
    text: Option<String>,
    page_count: usize,
    kind: PdfKind,
    text_pages: Option<usize>,
) -> String {
    let pages_label = match (page_count, text_pages) {
        (0, _) => "page count unavailable".to_string(),
        (n, Some(found)) => {
            format!("text found on {found} of {n} pages (counted in the PDF data received)")
        }
        (1, None) => "1 page".to_string(),
        (n, None) => format!("{n} pages"),
    };

    match text {
        Some(extracted) if !extracted.trim().is_empty() => {
            format!(
                "[PDF: {pages_label}, text extracted{}]\n\n{}",
                pdfium_advice(" — for full fidelity rebuild with `--features pdf`"),
                extracted.trim()
            )
        }
        // No text extracted. Distinguish a born-digital PDF the light extractor
        // could not decode from a genuine image-only scan (#195) — never report
        // a PDF with an embedded font layer as "scanned".
        _ => match kind {
            PdfKind::HasTextLayer => format!(
                "[PDF: {pages_label}, text layer present but not decoded by the built-in extractor \
                 (likely custom font encoding).{}]",
                pdfium_advice(" Rebuild with `--features pdf` for pdfium extraction.")
            ),
            PdfKind::ImageOnly => format!(
                "[PDF: {pages_label}, scanned (image-only) — no text layer detected. Use OCR to extract text.]"
            ),
            PdfKind::Indeterminate => format!(
                "[PDF: {pages_label}, no extractable text. If this is a scan, use OCR{}.]",
                pdfium_advice("; otherwise rebuild with `--features pdf` for pdfium extraction")
            ),
        },
    }
}

/// `advice` in a build without pdfium, the one it applies to. A build with the
/// feature runs the built-in reader only as the fallback of the full reader,
/// so telling its user to build with the feature would be wrong (MIK-11447).
fn pdfium_advice(advice: &'static str) -> &'static str {
    if cfg!(feature = "pdf") { "" } else { advice }
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use super::*;

    /// Both readers with the limit of an answer.
    fn convert_pdf(
        bytes: &[u8],
        content_type: &str,
        pdftotext: &std::ffi::OsStr,
    ) -> Result<ConversionResult> {
        super::convert_pdf(bytes, content_type, pdftotext, MAX_OUTPUT_CHARS)
    }

    fn extract_pdf_text(bytes: &[u8]) -> Option<String> {
        super::extract_pdf_text(bytes, MAX_OUTPUT_CHARS)
    }

    // ─── PDF detection ────────────────────────────────────────────────────

    #[test]
    fn is_pdf_returns_true_for_valid_header() {
        assert!(is_pdf(b"%PDF-1.4\n"));
    }

    #[test]
    fn is_pdf_returns_false_for_non_pdf_bytes() {
        assert!(!is_pdf(b"<!DOCTYPE html>"));
    }

    #[test]
    fn is_pdf_returns_false_for_empty_bytes() {
        assert!(!is_pdf(b""));
    }

    // ─── Page counting ────────────────────────────────────────────────────

    #[test]
    fn count_pages_gives_0_for_a_single_page_fragment_without_a_root() {
        // Leaf entries alone are not a page count (MIK-10286): no root, no count.
        let bytes = b"%PDF-1.4\n/Type /Page\n";
        assert_eq!(count_pages(bytes), 0);
    }

    #[test]
    fn count_pages_gives_0_for_page_entries_without_a_root() {
        let bytes = b"%PDF-1.4\n/Type /Page\n/Type /Page\n/Type /Page\n";
        assert_eq!(count_pages(bytes), 0);
    }

    #[test]
    fn count_pages_handles_compact_nospace_variant() {
        // GIVEN: a root written without spaces between names
        let bytes = b"%PDF-1.4\n<< /Type/Pages/Count 2 >>\n";
        assert_eq!(count_pages(bytes), 2);
    }

    #[test]
    fn count_pages_does_not_count_the_pages_tree_node() {
        // The root's /Count is the answer; its own /Type /Pages and the
        // leaves below it are not added to it.
        let bytes = b"%PDF-1.4\n<< /Type /Pages /Count 2 >>\n<< /Type /Page /Parent 1 0 R >>\n<< /Type /Page /Parent 1 0 R >>\n";
        assert_eq!(count_pages(bytes), 2);
    }

    #[test]
    fn count_pages_reads_page_objects_inside_a_compressed_stream() {
        // arXiv-style PDF 1.5: the page dictionaries live in a FlateDecode
        // object stream, so a raw byte scan sees no /Type /Page at all.
        let payload = b"<< /Type /Pages /Count 2 >>\n<< /Type /Page >>\n<< /Type /Page >>\n";
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(payload).unwrap();
        let compressed = enc.finish().unwrap();

        let mut pdf = Vec::new();
        pdf.extend_from_slice(b"%PDF-1.5\n<< /Type /ObjStm /Filter /FlateDecode /Length ");
        pdf.extend_from_slice(compressed.len().to_string().as_bytes());
        pdf.extend_from_slice(b" >>\nstream\n");
        pdf.extend_from_slice(&compressed);
        pdf.extend_from_slice(b"\nendstream\n%%EOF");

        assert_eq!(count_pages(&pdf), 2);
    }

    #[test]
    fn count_pages_unknown_is_zero_not_a_fabricated_single_page() {
        // No page object and no inflated stand-in. Do not report 1.
        assert_eq!(count_pages(b"%PDF-1.4\n% no pages\n%%EOF"), 0);
    }

    #[test]
    fn tj_word_gap_becomes_a_space() {
        // Measured on a born-digital paper: word gaps cluster near -250
        // (thousandths of an em). The light extractor used to drop the number
        // and glue the two strings together.
        let (strings, _) = parse_array_strings(b"[(Hello) -250 (world)]").unwrap();
        let line: String = strings.concat();
        assert_eq!(line, "Hello world");
    }

    #[test]
    fn tj_kerning_does_not_become_a_space() {
        // The same paper's kerning adjustments sat above -100.
        let (strings, _) = parse_array_strings(b"[(A) -20 (V)]").unwrap();
        let line: String = strings.concat();
        assert_eq!(line, "AV");
    }

    #[test]
    fn tj_empty_piece_does_not_swallow_the_word_gap() {
        let (strings, _) = parse_array_strings(b"[(Hello) -250 () (world)]").unwrap();
        assert_eq!(strings.concat(), "Hello world");
    }

    #[test]
    fn tj_cancelling_adjustments_do_not_become_a_space() {
        let (strings, _) = parse_array_strings(b"[(A) -250 250 (V)]").unwrap();
        assert_eq!(strings.concat(), "AV");
    }

    #[test]
    fn tj_comment_is_not_a_positioning_number() {
        let (strings, _) = parse_array_strings(b"[(A) % -250\n (V)]").unwrap();
        assert_eq!(strings.concat(), "AV");
    }

    #[test]
    fn count_pages_ignores_a_stream_word_inside_a_string() {
        // The bytes `stream` in metadata are not a content stream. Page
        // dictionaries after them must still count.
        let pdf = b"%PDF-1.4\n<< /Title (stream) >>\n<< /Type /Pages /Count 2 >>\n<< /Length 5 >>\nstream\nhello\nendstream\n";
        assert_eq!(count_pages(pdf), 2);
    }

    #[test]
    fn count_pages_ignores_type_page_inside_strings_and_comments() {
        let bytes = b"%PDF-1.4\n% /Type /Pages /Count 9\n<< /Title (/Type /Pages /Count 8) /Type\n/Pages /Count 1 >>\n";
        assert_eq!(count_pages(bytes), 1);
    }

    #[test]
    fn count_pages_reads_object_stream_after_a_nearby_image_name() {
        let payload = b"<< /Type /Pages /Count 2 >>\n";
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(payload).unwrap();
        let compressed = enc.finish().unwrap();

        let mut pdf = Vec::new();
        pdf.extend_from_slice(b"%PDF-1.5\n<< /XObject << /Image1 9 0 R >> >>\n");
        pdf.extend_from_slice(b"<< /Type /ObjStm /Filter /FlateDecode /Length ");
        pdf.extend_from_slice(compressed.len().to_string().as_bytes());
        pdf.extend_from_slice(b" >>\nstream\n");
        pdf.extend_from_slice(&compressed);
        pdf.extend_from_slice(b"\nendstream\n%%EOF");

        assert_eq!(count_pages(&pdf), 2);
    }

    #[test]
    fn count_pages_reads_a_stream_whose_dictionary_ends_with_nested_closers() {
        // `>>>>` is two closers with no space. A one-byte backward scan
        // counts the overlapping pair and rejects the stream.
        let payload = b"<< /Type /Pages /Count 2 >>\n";
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(payload).unwrap();
        let compressed = enc.finish().unwrap();

        let mut pdf = Vec::new();
        pdf.extend_from_slice(b"%PDF-1.5\n<< /Type /ObjStm /Filter /FlateDecode /Length ");
        pdf.extend_from_slice(compressed.len().to_string().as_bytes());
        pdf.extend_from_slice(b"/X<< /A 1>>>>\nstream\n");
        pdf.extend_from_slice(&compressed);
        pdf.extend_from_slice(b"\nendstream\n");

        assert_eq!(count_pages(&pdf), 2);
    }

    #[test]
    fn count_pages_reads_a_stream_after_a_comment() {
        let payload = b"<< /Type /Pages /Count 1 >>\n";
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(payload).unwrap();
        let compressed = enc.finish().unwrap();

        let mut pdf = Vec::new();
        pdf.extend_from_slice(b"%PDF-1.5\n<< /Type /ObjStm /Filter /FlateDecode /Length ");
        pdf.extend_from_slice(compressed.len().to_string().as_bytes());
        pdf.extend_from_slice(b" >>\n% between the dictionary and the keyword\nstream\n");
        pdf.extend_from_slice(&compressed);
        pdf.extend_from_slice(b"\nendstream\n");

        assert_eq!(count_pages(&pdf), 1);
    }

    #[test]
    fn count_pages_ignores_a_fake_dictionary_inside_a_string() {
        let pdf = b"%PDF-1.4\n<< /Title (<< >> stream) >>\n<< /Type /Pages /Count 2 >>\n<< /Length 5 >>\nstream\nhello\nendstream\n";
        assert_eq!(count_pages(pdf), 2);
    }

    #[test]
    fn count_pages_accepts_form_feed_between_type_and_pages() {
        assert_eq!(
            count_pages(b"%PDF-1.4\n<< /Type\x0c/Pages /Count 1 >>\n"),
            1
        );
    }

    #[test]
    fn count_pages_stops_at_an_unclosed_string() {
        // The remainder of an unclosed literal string is string data.
        assert_eq!(
            count_pages(b"%PDF-1.4\n<< /Type /Pages /Count 2 >>\n(unclosed\n"),
            0
        );
    }

    #[test]
    fn handler_does_not_invent_a_page_count() {
        let pdf = b"%PDF-1.4\nBT\n(Hello) Tj\nET\n%%EOF";
        let result = PdfLightHandler.to_markdown(pdf, "application/pdf").unwrap();
        assert_eq!(result.page_count, None);
        assert!(
            result.markdown.contains("page count unavailable"),
            "got: {}",
            result.markdown
        );
        assert!(
            !result.markdown.contains("1 page"),
            "got: {}",
            result.markdown
        );
    }

    #[test]
    fn handler_keeps_the_word_gap_and_reports_one_real_page() {
        let pdf =
            b"%PDF-1.4\n<< /Type /Pages /Count 1 >>\nBT\n[(Hello) -298 (world)] TJ\nET\n%%EOF";
        let result = PdfLightHandler.to_markdown(pdf, "application/pdf").unwrap();
        assert_eq!(result.page_count, Some(1));
        assert!(
            result.markdown.contains("Hello world"),
            "got: {}",
            result.markdown
        );
        assert!(
            !result.markdown.contains("Helloworld"),
            "got: {}",
            result.markdown
        );
    }

    // ─── Literal string parsing ───────────────────────────────────────────

    #[test]
    fn parse_literal_string_decodes_simple_string() {
        // GIVEN: simple literal string
        let (s, consumed) = parse_literal_string(b"(Hello, World!)").unwrap();
        // THEN: content decoded correctly
        assert_eq!(s, "Hello, World!");
        assert_eq!(consumed, 15);
    }

    #[test]
    fn parse_literal_string_handles_escaped_parens() {
        // GIVEN: literal string with escaped parentheses
        let (s, consumed) = parse_literal_string(b"(foo\\(bar\\)baz)").unwrap();
        // THEN: escaped parens included
        assert_eq!(s, "foo(bar)baz");
        assert_eq!(consumed, 15);
    }

    #[test]
    fn parse_literal_string_decodes_octal_escapes() {
        // \050 → '(', \051 → ')' per PDF spec (#195 mojibake fix)
        let (s, _) = parse_literal_string(b"(RL\\050x\\051)").unwrap();
        assert_eq!(s, "RL(x)");
    }

    #[test]
    fn parse_literal_string_octal_line_continuation_is_dropped() {
        // A backslash before a newline is a line continuation, not a char.
        let (s, _) = parse_literal_string(b"(ab\\\ncd)").unwrap();
        assert_eq!(s, "abcd");
    }

    #[test]
    fn parse_literal_string_handles_nested_parens() {
        let (s, _) = parse_literal_string(b"(outer (inner) end)").unwrap();
        // THEN: nested parens preserved
        assert_eq!(s, "outer (inner) end");
    }

    #[test]
    fn parse_literal_string_returns_none_for_unclosed() {
        // GIVEN: unclosed literal string
        let result = parse_literal_string(b"(unclosed");
        // THEN: returns None
        assert!(result.is_none());
    }

    // ─── Hex string parsing ───────────────────────────────────────────────

    #[test]
    fn parse_hex_string_decodes_ascii_hex_pairs() {
        // GIVEN: hex-encoded "Hi"
        let (s, consumed) = parse_hex_string(b"<4869>").unwrap();
        // THEN: decoded to "Hi"
        assert_eq!(s, "Hi");
        assert_eq!(consumed, 6);
    }

    #[test]
    fn parse_hex_string_ignores_spaces_in_hex_content() {
        // GIVEN: hex string with spaces
        let (s, _) = parse_hex_string(b"<48 65 6C 6C 6F>").unwrap();
        // THEN: "Hello" decoded
        assert_eq!(s, "Hello");
    }

    #[test]
    fn parse_hex_string_returns_none_for_unclosed() {
        // GIVEN: unclosed hex string
        let result = parse_hex_string(b"<4869");
        // THEN: None
        assert!(result.is_none());
    }

    // ─── Full text extraction ─────────────────────────────────────────────

    #[test]
    fn extract_pdf_text_finds_text_in_bt_et_block() {
        // GIVEN: minimal PDF BT/ET block with Tj operator
        let pdf = b"%PDF-1.4\nBT\n(Hello PDF) Tj\nET\n";
        // WHEN: extracting text
        let text = extract_pdf_text(pdf);
        // THEN: text content extracted
        assert!(text.is_some());
        let t = text.unwrap();
        assert!(t.contains("Hello PDF"), "got: {t}");
    }

    #[test]
    fn extract_pdf_text_returns_none_for_no_bt_blocks() {
        // GIVEN: PDF with no BT/ET blocks (image-only PDF)
        let pdf = b"%PDF-1.4\nxref\n0 1\n0000000000 65535 f \n";
        // WHEN: extracting text
        let text = extract_pdf_text(pdf);
        // THEN: None (no text layer)
        assert!(text.is_none());
    }

    #[test]
    fn extract_pdf_text_handles_multiple_bt_et_blocks() {
        // GIVEN: PDF with two separate BT/ET blocks
        let pdf = b"%PDF-1.4\nBT\n(First line) Tj\nET\nBT\n(Second line) Tj\nET\n";
        // WHEN: extracting text
        let text = extract_pdf_text(pdf);
        // THEN: both blocks extracted
        let t = text.expect("expected text");
        assert!(t.contains("First line"), "got: {t}");
        assert!(t.contains("Second line"), "got: {t}");
    }

    // ─── Markdown output ──────────────────────────────────────────────────

    #[test]
    fn build_markdown_with_text_includes_extraction_note() {
        // GIVEN: extracted text and page count
        let md = build_markdown(
            Some("Sample content".to_string()),
            2,
            PdfKind::HasTextLayer,
            None,
        );
        // THEN: contains PDF header and the text
        assert!(md.contains("[PDF: 2 pages"), "got: {md}");
        assert!(md.contains("Sample content"), "got: {md}");
    }

    #[test]
    fn build_markdown_image_only_reports_scanned() {
        // GIVEN: no text, classified as image-only
        let md = build_markdown(None, 5, PdfKind::ImageOnly, None);
        // THEN: reports as scanned PDF, suggests OCR
        assert!(md.contains("[PDF:"), "got: {md}");
        assert!(md.contains("scanned"), "got: {md}");
        assert!(md.contains("OCR"), "got: {md}");
        assert!(md.contains("5 pages"), "got: {md}");
    }

    #[test]
    fn build_markdown_born_digital_never_reports_scanned() {
        // GIVEN: no text extracted but an embedded font layer is present (#195)
        let md = build_markdown(None, 28, PdfKind::HasTextLayer, None);
        // THEN: must NOT mislabel a born-digital PDF as scanned
        assert!(
            !md.contains("scanned"),
            "born-digital must not say scanned: {md}"
        );
        assert!(md.contains("text layer present"), "got: {md}");
        // The advice to rebuild with pdfium is for a build that lacks it.
        assert_eq!(
            md.contains("--features pdf"),
            !cfg!(feature = "pdf"),
            "got: {md}"
        );
    }

    /// MIK-11447 PARTIAL.6: in a pdf build the built-in reader only answers as
    /// the fallback, so no text it writes tells the user to build with the
    /// feature they already have; in the default build every text that has
    /// nothing better to offer still says so.
    #[test]
    fn the_rebuild_advice_is_for_the_build_that_lacks_pdfium() {
        let texts = [
            build_markdown(Some("Sample".to_string()), 2, PdfKind::HasTextLayer, None),
            build_markdown(None, 3, PdfKind::HasTextLayer, None),
            build_markdown(None, 3, PdfKind::Indeterminate, None),
        ];
        for md in &texts {
            assert_eq!(
                md.contains("--features pdf"),
                !cfg!(feature = "pdf"),
                "got: {md}"
            );
        }
        // The facts stay either way.
        assert!(texts[0].contains("Sample"));
        assert!(texts[1].contains("not decoded by the built-in extractor"));
        assert!(texts[2].contains("no extractable text"));
        assert!(texts[2].contains("use OCR"));
    }

    #[test]
    fn build_markdown_messages_are_distinct_per_kind() {
        // AC #195: image-only message must differ from the feature-not-compiled case.
        let image = build_markdown(None, 3, PdfKind::ImageOnly, None);
        let born = build_markdown(None, 3, PdfKind::HasTextLayer, None);
        assert_ne!(image, born, "scanned vs born-digital messages must differ");
    }

    #[test]
    fn build_markdown_single_page_uses_singular_form() {
        // GIVEN: single-page PDF with no text
        let md = build_markdown(None, 1, PdfKind::ImageOnly, None);
        // THEN: "1 page" (not "1 pages")
        assert!(md.contains("1 page"), "got: {md}");
        assert!(!md.contains("1 pages"), "got: {md}");
    }

    // ─── Loud failures and the pdftotext fallback ─────────────────────────

    fn padded_pdf(text_block: &[u8], pad: usize) -> Vec<u8> {
        let mut pdf = b"%PDF-1.4\n<< /Type /Pages /Count 1 >>\n".to_vec();
        pdf.extend_from_slice(text_block);
        pdf.extend(std::iter::repeat_n(b'%', pad));
        pdf.extend_from_slice(b"\n%%EOF");
        pdf
    }

    /// Convert with a second-opinion program that does not exist, so a
    /// `pdftotext` installed on the machine cannot change the result.
    fn offline(pdf: &[u8]) -> String {
        let missing = std::ffi::OsStr::new("no-such-pdftotext-binary");
        convert_pdf(pdf, "application/pdf", missing)
            .unwrap()
            .markdown
    }

    #[test]
    fn big_one_page_parse_with_little_text_is_flagged_implausible() {
        let pdf = padded_pdf(b"BT\n(tiny) Tj\nET\n", 1_200_000);
        let md = offline(&pdf);
        assert!(md.contains("implausible"), "got: {md}");
        assert!(!md.contains("1 page"), "page count shown as fact: {md}");
    }

    #[test]
    fn big_one_page_parse_with_plenty_of_text_is_not_implausible() {
        let line = b"BT\n(0123456789012345678901234567890123456789) Tj\nET\n";
        let block: Vec<u8> = line.iter().copied().cycle().take(line.len() * 60).collect();
        let pdf = padded_pdf(&block, 1_200_000);
        let md = offline(&pdf);
        assert!(!md.contains("implausible"), "got: {md}");
    }

    #[test]
    fn pdf_past_the_scan_window_says_text_may_be_missing() {
        let pdf = padded_pdf(b"BT\n(first page text) Tj\nET\n", MAX_SCAN_BYTES + 10);
        let md = offline(&pdf);
        assert!(md.contains("first page text"), "got: {md}");
        assert!(md.contains("was scanned"), "got: {md}");
        assert!(md.contains("may be missing"), "got: {md}");
    }

    #[test]
    fn text_past_the_output_cap_says_it_was_cut() {
        let mut block = Vec::new();
        for _ in 0..2000 {
            block.extend_from_slice(b"BT\n(0123456789012345678901234567890123456789) Tj\nET\n");
        }
        let pdf = padded_pdf(&block, 0);
        let md = offline(&pdf);
        assert!(md.contains("text output was cut"), "got: {md}");
    }

    #[test]
    fn text_that_just_fits_the_output_cap_is_not_reported_as_cut() {
        let pdf = padded_pdf(b"BT\n(short page) Tj\nET\n", 0);
        assert!(!offline(&pdf).contains("was cut"));
    }

    #[test]
    fn missing_pdftotext_is_reported_not_hidden() {
        let err = run_pdftotext(
            std::ffi::OsStr::new("no-such-pdftotext-binary"),
            b"%PDF-1.4",
        )
        .unwrap_err();
        assert!(err.contains("not installed"), "got: {err}");
    }

    #[cfg(unix)]
    #[test]
    fn pdftotext_output_is_returned_when_the_binary_works() {
        let dir = tempfile::tempdir().unwrap();
        let stub = stub_program(dir.path(), "echo recovered words");
        let (got, _) = run_pdftotext(stub.as_os_str(), b"%PDF-1.4").unwrap();
        assert!(got.contains("recovered words"), "got: {got}");
    }

    #[cfg(unix)]
    #[test]
    fn implausible_parse_uses_pdftotext_text_and_drops_the_warning() {
        let dir = tempfile::tempdir().unwrap();
        let stub = stub_program(
            dir.path(),
            "echo text only poppler can read\nhead -c 3000 /dev/zero | tr '\\0' a",
        );
        let pdf = padded_pdf(b"BT\n(tiny) Tj\nET\n", 1_200_000);

        let md = convert_pdf(&pdf, "application/pdf", stub.as_os_str())
            .unwrap()
            .markdown;

        assert!(md.contains("text only poppler can read"), "got: {md}");
        assert!(
            md.contains("recovered with the system pdftotext"),
            "got: {md}"
        );
        assert!(!md.contains("implausible"), "got: {md}");
    }

    #[test]
    fn implausible_parse_without_pdftotext_keeps_the_warning_and_says_why() {
        let pdf = padded_pdf(b"BT\n(tiny) Tj\nET\n", 1_200_000);

        let md = convert_pdf(
            &pdf,
            "application/pdf",
            std::ffi::OsStr::new("no-such-pdftotext-binary"),
        )
        .unwrap()
        .markdown;

        assert!(md.contains("implausible"), "got: {md}");
        assert!(md.contains("pdftotext is not installed"), "got: {md}");
    }

    // ─── Scanned pages (MIK-12023) ────────────────────────────────────────

    /// The markdown for `pdf` when `pdftotext` prints `text`, and whether
    /// `pdftoppm` was started. That stand-in fails on every page.
    #[cfg(unix)]
    fn with_poppler(pdf: &[u8], text: &str) -> (String, bool) {
        let dir = tempfile::tempdir().unwrap();
        let pdftotext = stub_program(dir.path(), text);
        let started = dir.path().join("started");
        crate::test_stub::stub_program(
            dir.path().join("fake-pdftoppm"),
            &format!("touch '{}'\nexit 1", started.display()),
        );
        let md = convert_pdf(pdf, "application/pdf", pdftotext.as_os_str())
            .unwrap()
            .markdown;
        (md, started.exists())
    }

    #[cfg(unix)]
    const TWO_PAGE_SCAN: &[u8] = b"%PDF-1.4\n<< /Type /Pages /Count 2 >>\n<< /Type /XObject /Subtype /Image /Filter /DCTDecode >>\n%%EOF";

    /// SCAN.1 and SCAN.5: pages without text are drawn on macOS; today's
    /// message stays when that gives nothing, with the reason in front.
    #[cfg(unix)]
    #[test]
    fn a_scan_goes_to_the_page_reader_and_keeps_its_message_when_that_fails() {
        let (md, started) = with_poppler(TWO_PAGE_SCAN, "printf '\\f\\f'");
        assert_eq!(started, cfg!(target_os = "macos"), "got: {md}");
        assert!(
            md.contains("2 pages, scanned (image-only) — no text layer detected. Use OCR"),
            "got: {md}"
        );
        let reason = if cfg!(target_os = "macos") {
            "pages 1-2 were not read: pdftoppm exited"
        } else {
            "nab reads the text in pictures of pages on macOS only"
        };
        assert!(md.contains(reason), "got: {md}");
    }

    /// SCAN.4: a PDF with a text layer never gets there, with a blank page or
    /// without one.
    #[cfg(unix)]
    #[test]
    fn a_text_layer_never_reaches_the_page_reader() {
        let pdf = padded_pdf(b"BT\n(a text layer) Tj\nET\n", 0);
        for text in ["printf 'a text layer\\f'", "printf 'a text layer\\f\\f'"] {
            let (md, started) = with_poppler(&pdf, text);
            assert!(!started, "got: {md}");
            assert!(md.contains("a text layer"), "got: {md}");
        }
    }

    /// A big file with a few words on one page: the blank pages are scans.
    #[cfg(target_os = "macos")]
    #[test]
    fn blank_pages_of_a_file_with_hardly_any_text_are_read_too() {
        let mut pdf = TWO_PAGE_SCAN.to_vec();
        pdf.extend(std::iter::repeat_n(b'%', 300_000));
        let (md, started) = with_poppler(&pdf, "printf 'few words\\f\\f'");
        assert!(started, "got: {md}");
        assert!(md.contains("few words"), "got: {md}");
        assert!(md.contains("page 2 was not read"), "got: {md}");
    }

    /// The same when nab's own reader finds the few words too.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_cover_page_that_both_readers_find_does_not_hide_the_scans() {
        let pdf = padded_pdf(b"BT\n(cover) Tj\nET\n", 300_000);
        let (md, started) = with_poppler(&pdf, "printf 'cover\\f\\f'");
        assert!(started, "got: {md}");
        assert!(md.contains("page 2 was not read"), "got: {md}");
    }

    /// A shell script standing in for `pdftotext`.
    #[cfg(unix)]
    fn stub_program(dir: &std::path::Path, body: &str) -> std::path::PathBuf {
        crate::test_stub::stub_program(dir.join("fake-pdftotext"), body)
    }

    /// Stubs must run even while other test threads fork: a fork that
    /// inherits a stub's open write descriptor makes its exec fail with
    /// ETXTBSY (MIK-11296). The fork storm runs in its own test process, so
    /// it cannot disturb the rest of the suite (other descriptors inherited
    /// across fork, such as the telemetry lock, would otherwise flake).
    #[cfg(target_os = "linux")]
    #[test]
    fn stub_programs_run_while_other_threads_fork() {
        let test_path = module_path!()
            .split_once("::")
            .map_or(module_path!(), |(_, rest)| rest);
        let name = format!("{test_path}::stub_programs_survive_a_fork_storm");
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &name, "--ignored", "--nocapture"])
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{name} in its own process: {}\n{stdout}\n{stderr}",
            output.status
        );
    }

    /// The fork storm behind `stub_programs_run_while_other_threads_fork`;
    /// run only in its own process.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "fork storm: run in its own process by stub_programs_run_while_other_threads_fork"]
    fn stub_programs_survive_a_fork_storm() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};

        /// Stops and joins the forking threads however the test ends, so a
        /// panic does not leave them spawning until the test binary exits.
        struct Forkers {
            stop: Arc<AtomicBool>,
            threads: Vec<std::thread::JoinHandle<()>>,
        }
        impl Drop for Forkers {
            fn drop(&mut self) {
                self.stop.store(true, Ordering::Relaxed);
                for thread in self.threads.drain(..) {
                    let _ = thread.join();
                }
            }
        }

        let stop = Arc::new(AtomicBool::new(false));
        let launched = Arc::new(AtomicUsize::new(0));
        let first_error = Arc::new(Mutex::new(None::<String>));
        let forkers = Forkers {
            stop: Arc::clone(&stop),
            threads: (0..8)
                .map(|_| {
                    let (stop, launched, first_error) = (
                        Arc::clone(&stop),
                        Arc::clone(&launched),
                        Arc::clone(&first_error),
                    );
                    std::thread::spawn(move || {
                        while !stop.load(Ordering::Relaxed) {
                            match std::process::Command::new("true").status() {
                                Ok(_) => {
                                    launched.fetch_add(1, Ordering::Relaxed);
                                }
                                Err(e) => {
                                    if let Ok(mut first) = first_error.lock() {
                                        first.get_or_insert_with(|| e.to_string());
                                    }
                                }
                            }
                        }
                    })
                })
                .collect(),
        };

        let dir = tempfile::tempdir().unwrap();
        let launched_before = launched.load(Ordering::Relaxed);
        let mut busy = 0;
        for i in 0..2000 {
            let stub_dir = dir.path().join(i.to_string());
            std::fs::create_dir(&stub_dir).unwrap();
            let stub = stub_program(&stub_dir, "exit 0");
            match std::process::Command::new(&stub).status() {
                Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) => busy += 1,
                other => assert!(other.unwrap().success()),
            }
        }
        let competing = launched.load(Ordering::Relaxed) - launched_before;
        drop(forkers);
        assert!(
            competing > 0,
            "no competing process launched during the loop; first launch error: {:?}",
            first_error.lock().map(|e| e.clone())
        );
        assert_eq!(busy, 0, "{busy} of 2000 stub runs failed with ETXTBSY");
    }

    #[cfg(unix)]
    #[test]
    fn pdftotext_that_hangs_is_killed_at_the_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let stub = stub_program(dir.path(), "exec sleep 30");
        let started = std::time::Instant::now();

        let err = run_pdftotext_within(
            stub.as_os_str(),
            b"%PDF-1.4",
            &[],
            std::time::Duration::from_millis(300),
        )
        .unwrap_err();

        assert!(err.contains("timed out"), "got: {err}");
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
    }

    #[cfg(unix)]
    #[test]
    fn pdftotext_output_is_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let more = PDFTOTEXT_MAX_OUTPUT + 1000;
        let stub = stub_program(
            dir.path(),
            &format!("head -c {more} /dev/zero | tr '\\0' a"),
        );

        let (got, discarded) = run_pdftotext(stub.as_os_str(), b"%PDF-1.4").unwrap();

        assert_eq!(got.len(), PDFTOTEXT_MAX_OUTPUT);
        assert!(discarded);
    }

    #[cfg(unix)]
    #[test]
    fn pdftotext_with_less_text_keeps_the_warning_and_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let stub = stub_program(dir.path(), "echo x");
        let pdf = padded_pdf(b"BT\n(tiny) Tj\nET\n", 1_200_000);

        let md = convert_pdf(&pdf, "application/pdf", stub.as_os_str())
            .unwrap()
            .markdown;

        assert!(md.contains("implausible"), "got: {md}");
        assert!(md.contains("no more text"), "got: {md}");
        assert!(!md.contains("recovered"), "got: {md}");
    }

    #[cfg(unix)]
    #[test]
    fn pdftotext_text_past_the_cap_is_trimmed_and_reported() {
        let dir = tempfile::tempdir().unwrap();
        let stub = stub_program(dir.path(), "head -c 200000 /dev/zero | tr '\\0' a");
        let pdf = padded_pdf(b"BT\n(tiny) Tj\nET\n", 1_200_000);

        let md = convert_pdf(&pdf, "application/pdf", stub.as_os_str())
            .unwrap()
            .markdown;

        assert!(md.contains("text output was cut"), "got: {md}");
        assert!(md.len() < 60_000, "{} bytes", md.len());
    }

    // ─── Pages found by the second opinion ────────────────────────────────

    /// A big PDF whose page tree says 3 pages and whose built-in text is
    /// tiny, so the `pdftotext` fallback runs.
    fn three_page_pdf() -> Vec<u8> {
        let mut pdf = b"%PDF-1.4\n<< /Type /Pages /Count 3 >>\n".to_vec();
        pdf.extend_from_slice(b"BT\n(tiny) Tj\nET\n");
        pdf.extend(std::iter::repeat_n(b'%', 1_200_000));
        pdf.extend_from_slice(b"\n%%EOF");
        pdf
    }

    /// The markdown for `three_page_pdf` when the second opinion prints `script`.
    #[cfg(unix)]
    fn with_pdftotext_printing(script: &str) -> String {
        let dir = tempfile::tempdir().unwrap();
        let stub = stub_program(dir.path(), script);
        convert_pdf(&three_page_pdf(), "application/pdf", stub.as_os_str())
            .unwrap()
            .markdown
    }

    /// `# Results` over a line of text, as `pdftotext -tsv` prints it.
    #[cfg(unix)]
    const TITLE_AND_TEXT: &str = "printf 'level\\tpage_num\\t\\n\
        1\\t1\\t0\\t0\\t0\\t0\\t0\\t0\\t612\\t792\\t-1\\t###PAGE###\\n\
        4\\t1\\t0\\t0\\t0\\t0\\t0\\t0\\t0\\t0\\t-1\\t###LINE###\\n\
        5\\t1\\t0\\t0\\t0\\t0\\t50\\t50\\t80\\t20\\t100\\tResults\\n\
        4\\t1\\t0\\t1\\t0\\t0\\t0\\t0\\t0\\t0\\t-1\\t###LINE###\\n\
        5\\t1\\t0\\t1\\t0\\t0\\t50\\t90\\t400\\t10\\t100\\tplain-text-of-this-page-in-one-long-word-so-that-most-of-the-text-is-small\\n'";

    #[cfg(unix)]
    #[test]
    fn a_text_the_built_in_reader_can_read_gets_its_headings_too() {
        let dir = tempfile::tempdir().unwrap();
        let stub = stub_program(
            dir.path(),
            &format!("[ \"$1\" = -tsv ] || exit 1\n{TITLE_AND_TEXT}"),
        );
        let read = |text: &[u8]| {
            convert_pdf(&padded_pdf(text, 0), "application/pdf", stub.as_os_str())
                .unwrap()
                .markdown
        };
        let md = read(b"BT\n(Results plain text) Tj\nET\n");
        assert!(md.contains("\n# Results\n"), "got: {md}");
        assert!(!md.contains("WARNING"), "got: {md}");

        // A reader that finds far fewer words does not replace the text.
        let long = format!("BT\n({}) Tj\nET\n", "many words ".repeat(40));
        let md = read(long.as_bytes());
        assert!(md.contains("many words many words"), "got: {md}");
        assert!(!md.contains("# Results"), "got: {md}");
    }

    #[cfg(unix)]
    #[test]
    fn a_pdftotext_without_word_positions_still_gives_its_text() {
        let md = with_pdftotext_printing(
            "[ \"$1\" = -tsv ] && exit 99\nprintf 'alpha text here\\f\\f\\f'",
        );
        assert!(md.contains("alpha text here"), "got: {md}");
    }

    #[cfg(unix)]
    #[test]
    fn pdftotext_pages_that_agree_with_the_page_tree_are_counted() {
        let md = with_pdftotext_printing("printf 'alpha text here\\fbeta text here\\f\\f'");
        assert!(md.contains("alpha text here"), "got: {md}");
        assert!(md.contains("2 of 3 pages"), "got: {md}");
    }

    #[cfg(unix)]
    #[test]
    fn pdftotext_with_text_on_every_page_adds_no_page_line() {
        let md = with_pdftotext_printing("printf 'one text\\ftwo text\\fthree text\\f'");
        assert!(md.contains("two text"), "got: {md}");
        assert!(!md.contains("of 3 pages"), "got: {md}");
    }

    #[cfg(unix)]
    #[test]
    fn pdftotext_pages_that_disagree_with_the_page_tree_say_nothing() {
        // Two form feeds for a page tree that says three.
        let md = with_pdftotext_printing("printf 'one text\\ftwo text\\f'");
        assert!(md.contains("two text"), "got: {md}");
        assert!(
            !md.contains("of 3 pages") && !md.contains("of 2 pages"),
            "got: {md}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn pdftotext_without_page_separators_says_nothing_about_pages() {
        let md = with_pdftotext_printing("printf 'one text and another text'");
        assert!(md.contains("another text"), "got: {md}");
        assert!(!md.contains(" of 3 pages"), "got: {md}");
    }

    #[cfg(unix)]
    #[test]
    fn pdftotext_output_that_was_cut_says_nothing_about_pages() {
        // The kept prefix ends on the third form feed, so it counts as three
        // pages exactly as whole output would; only the discarded flag may
        // stop the page statement.
        let head = "marker text\u{c}\u{c}";
        let fill = PDFTOTEXT_MAX_OUTPUT - head.len() - 1;
        let kept = format!("{head}{}\u{c}", "a".repeat(fill));
        assert_eq!(kept.len(), PDFTOTEXT_MAX_OUTPUT);
        assert_eq!(form_feed_pages(&kept), Some((3, 2)));

        let md = with_pdftotext_printing(&format!(
            "printf 'marker text\\f\\f'\nhead -c {fill} /dev/zero | tr '\\0' a\n\
             printf '\\f'\nhead -c 1000 /dev/zero | tr '\\0' b"
        ));
        assert!(md.contains("marker text"), "got: {md}");
        assert!(!md.contains(" of 3 pages"), "got: {md}");
    }

    #[cfg(unix)]
    #[test]
    fn pdftotext_page_separators_alone_still_confirm_the_page_count() {
        let dir = tempfile::tempdir().unwrap();
        let stub = stub_program(dir.path(), "printf '\\f\\f\\f'");
        let result = convert_pdf(&three_page_pdf(), "application/pdf", stub.as_os_str()).unwrap();

        assert!(
            result.markdown.contains("no text either"),
            "{}",
            result.markdown
        );
        assert_eq!(result.page_count, Some(3), "{}", result.markdown);
        assert!(
            !result.markdown.contains(" of 3 pages"),
            "{}",
            result.markdown
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_agreeing_pdftotext_page_count_is_kept_when_its_text_is_not_used() {
        // pdftotext finds less text than the built-in reader ("tiny") but
        // counts the same three pages as the page tree.
        let dir = tempfile::tempdir().unwrap();
        let stub = stub_program(dir.path(), "printf 'a\\f\\f\\f'");
        let result = convert_pdf(&three_page_pdf(), "application/pdf", stub.as_os_str()).unwrap();

        assert!(
            result.markdown.contains("implausible"),
            "{}",
            result.markdown
        );
        assert!(
            result.markdown.contains("no more text"),
            "{}",
            result.markdown
        );
        assert_eq!(result.page_count, Some(3), "{}", result.markdown);
        // The pages-with-text line describes pdftotext's text, not the
        // built-in text shown, so it stays out.
        assert!(
            !result.markdown.contains(" of 3 pages"),
            "{}",
            result.markdown
        );
    }

    #[test]
    fn the_three_page_fixture_has_a_page_tree_of_three() {
        assert_eq!(count_pages(&three_page_pdf()), 3);
    }

    #[test]
    fn form_feed_pages_counts_separators_before_dropping_blank_pages() {
        assert_eq!(form_feed_pages("a\u{c}b\u{c}\u{c}"), Some((3, 2)));
        assert_eq!(form_feed_pages("a\u{c}   \n\u{c}c\u{c}"), Some((3, 2)));
        assert_eq!(form_feed_pages("a\u{c}b\u{c}c\u{c}"), Some((3, 3)));
    }

    #[test]
    fn form_feed_pages_refuses_output_it_cannot_count_exactly() {
        assert_eq!(form_feed_pages("no separators"), None);
        assert_eq!(form_feed_pages(""), None);
        // Text after the last separator: not the one-per-page format.
        assert_eq!(form_feed_pages("a\u{c}b"), None);
    }

    #[test]
    fn text_pages_line_appears_only_when_some_pages_had_text() {
        assert!(text_pages_line(2, 3).is_some_and(|l| l.contains("2 of 3 pages")));
        assert_eq!(text_pages_line(3, 3), None);
        assert_eq!(text_pages_line(0, 3), None);
        assert_eq!(text_pages_line(0, 0), None);
    }

    #[test]
    fn whitespace_only_pages_do_not_count_as_text() {
        assert!(page_has_text("word"));
        assert!(!page_has_text(" \n\t "));
        assert!(!page_has_text(""));
    }

    /// A real three-page PDF (page 2 has no content) with a large unused
    /// stream, so the built-in reader judges its text implausibly small and
    /// the `pdftotext` fallback runs.
    fn real_three_page_pdf() -> Vec<u8> {
        let page = |contents: &str| {
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] {contents}\
                 /Resources << /Font << /F1 9 0 R >> >> >>"
            )
        };
        let text = |body: &str| {
            let stream = format!("BT /F1 12 Tf 20 100 Td ({body}) Tj ET");
            format!(
                "<< /Length {} >>\nstream\n{stream}\nendstream",
                stream.len()
            )
        };
        let mut pdf = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        for (id, body) in [
            (1, "<< /Type /Catalog /Pages 2 0 R >>".to_string()),
            (
                2,
                "<< /Type /Pages /Kids [3 0 R 4 0 R 5 0 R] /Count 3 >>".to_string(),
            ),
            (3, page("/Contents 6 0 R ")),
            (4, page("")),
            (5, page("/Contents 7 0 R ")),
            (6, text("first page words")),
            (7, text("third page words")),
            (
                9,
                "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
            ),
        ] {
            offsets.push((id, pdf.len()));
            pdf.extend_from_slice(format!("{id} 0 obj\n{body}\nendobj\n").as_bytes());
        }
        offsets.push((8, pdf.len()));
        pdf.extend_from_slice(b"8 0 obj\n<< /Length 1200000 >>\nstream\n");
        pdf.extend(std::iter::repeat_n(b'%', 1_200_000));
        pdf.extend_from_slice(b"\nendstream\nendobj\n");
        // A real cross-reference table: one 20-byte entry per object 0..=9.
        offsets.sort_unstable();
        let xref_at = pdf.len();
        pdf.extend_from_slice(b"xref\n0 10\n0000000000 65535 f \n");
        for (_, offset) in offsets {
            pdf.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
        }
        pdf.extend_from_slice(
            format!("trailer\n<< /Root 1 0 R /Size 10 >>\nstartxref\n{xref_at}\n%%EOF\n")
                .as_bytes(),
        );
        pdf
    }

    #[test]
    fn the_real_fixture_cross_reference_table_points_at_each_object() {
        let pdf = real_three_page_pdf();
        let text = String::from_utf8_lossy(&pdf);
        let startxref: usize = text
            .rsplit_once("startxref\n")
            .and_then(|(_, rest)| rest.lines().next())
            .and_then(|n| n.parse().ok())
            .unwrap();
        assert!(pdf[startxref..].starts_with(b"xref\n0 10\n"));
        let entries = &text[startxref + "xref\n0 10\n".len()..];
        for (id, entry) in entries.lines().take(10).enumerate().skip(1) {
            assert_eq!(entry.len(), 19, "entry {id}: {entry:?}");
            let offset: usize = entry[..10].parse().unwrap();
            assert!(
                pdf[offset..].starts_with(format!("{id} 0 obj").as_bytes()),
                "object {id} at {offset}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn real_pdftotext_counts_the_pages_of_a_real_file() {
        // Needs poppler's `pdftotext`; hosts without it have nothing to check.
        // Under another name, so that no `pdftoppm` is found beside it and the
        // blank page is not read as a picture.
        let dir = tempfile::tempdir().unwrap();
        let program = stub_program(dir.path(), "exec pdftotext \"$@\"");
        if std::process::Command::new("pdftotext")
            .arg("-v")
            .output()
            .is_err()
        {
            return;
        }
        let pdf = real_three_page_pdf();
        assert_eq!(count_pages(&pdf), 3, "the fixture's own page tree");

        let md = convert_pdf(&pdf, "application/pdf", program.as_os_str())
            .unwrap()
            .markdown;

        assert!(md.contains("first page words"), "got: {md}");
        assert!(md.contains("2 of 3 pages"), "got: {md}");
    }

    // ─── ContentHandler trait ─────────────────────────────────────────────

    /// A page with one `Tj` string of exactly `chars` letters.
    fn one_string_pdf(chars: usize) -> Vec<u8> {
        let mut block = b"BT\n(".to_vec();
        block.extend(std::iter::repeat_n(b'a', chars));
        block.extend_from_slice(b") Tj\nET\n");
        padded_pdf(&block, 0)
    }

    #[test]
    fn text_exactly_at_the_output_cap_is_not_reported_as_cut() {
        let md = offline(&one_string_pdf(MAX_OUTPUT_CHARS));
        assert!(!md.contains("was cut"), "got: {}", &md[..md.len().min(300)]);
    }

    #[test]
    fn text_one_character_over_the_output_cap_is_reported_as_cut() {
        let md = offline(&one_string_pdf(MAX_OUTPUT_CHARS + 1));
        assert!(md.contains("was cut"), "got: {}", &md[..md.len().min(300)]);
        assert!(
            md.contains("may be missing"),
            "got: {}",
            &md[..md.len().min(300)]
        );
    }

    #[test]
    fn the_cut_note_names_the_way_to_the_whole_text() {
        let md = offline(&one_string_pdf(MAX_OUTPUT_CHARS + 1));
        assert!(md.contains("`-o FILE`"), "got: {}", &md[..300]);
    }

    /// Length of the longest line: the one long string of the fixture.
    fn longest(markdown: &str) -> usize {
        markdown.lines().map(str::len).max().unwrap_or(0)
    }

    #[test]
    fn a_whole_text_from_the_built_in_reader_is_not_cut() {
        let missing = std::ffi::OsStr::new("no-such-pdftotext-binary");
        let pdf = one_string_pdf(3 * MAX_OUTPUT_CHARS);
        let md = super::convert_pdf(&pdf, "application/pdf", missing, WHOLE_TEXT)
            .unwrap()
            .markdown;
        assert_eq!(longest(&md), 3 * MAX_OUTPUT_CHARS);
        assert!(!md.contains("was cut"), "got: {}", &md[..300]);
    }

    #[cfg(unix)]
    #[test]
    fn a_whole_text_from_pdftotext_is_not_cut() {
        let dir = tempfile::tempdir().unwrap();
        let stub = crate::test_stub::stub_program(
            dir.path().join("fake-pdftotext"),
            "head -c 150000 /dev/zero | tr '\\0' a",
        );
        for (limit, letters) in [(MAX_OUTPUT_CHARS, MAX_OUTPUT_CHARS), (WHOLE_TEXT, 150_000)] {
            let md = super::convert_pdf(
                &one_string_pdf(10),
                "application/pdf",
                stub.as_os_str(),
                limit,
            )
            .unwrap()
            .markdown;
            assert_eq!(longest(&md), letters);
            assert_eq!(md.contains("was cut"), limit == MAX_OUTPUT_CHARS);
        }
    }

    #[test]
    fn a_whole_text_says_when_only_the_start_was_scanned() {
        let missing = std::ffi::OsStr::new("no-such-pdftotext-binary");
        let pdf = padded_pdf(b"BT\n(first page text) Tj\nET\n", MAX_SCAN_BYTES + 10);
        let md = super::convert_pdf(&pdf, "application/pdf", missing, WHOLE_TEXT)
            .unwrap()
            .markdown;
        assert!(md.contains("2 MiB"), "got: {}", &md[..md.len().min(300)]);
    }

    #[cfg(unix)]
    #[test]
    fn a_whole_text_says_when_pdftotext_wrote_more_than_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let stub = crate::test_stub::stub_program(
            dir.path().join("fake-pdftotext"),
            "head -c 17000000 /dev/zero | tr '\\0' a",
        );
        // Longer than the built-in reader scans, so the second reader is asked.
        let pdf = padded_pdf(b"BT\n(few words) Tj\nET\n", MAX_SCAN_BYTES + 10);
        let md = super::convert_pdf(&pdf, "application/pdf", stub.as_os_str(), WHOLE_TEXT)
            .unwrap()
            .markdown;
        assert_eq!(longest(&md), PDFTOTEXT_MAX_OUTPUT);
        assert!(md.contains("more than 16 MiB"), "got: {}", &md[..300]);
    }

    /// The limits that protect the machine hold for a saved file too.
    #[test]
    fn a_whole_text_still_stops_at_the_unpacking_limit() {
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(b"BT\n(first words) Tj\nET\n").unwrap();
        enc.write_all(&vec![b'x'; 4 * MAX_DECOMPRESSED_BYTES])
            .unwrap();
        enc.write_all(b"BT\n(words after the limit) Tj\nET\n")
            .unwrap();
        let packed = enc.finish().unwrap();
        let mut pdf = format!(
            "%PDF-1.5\n/Type /Page\n/Font /F1\n<< /Filter /FlateDecode /Length {} >>\nstream\n",
            packed.len()
        )
        .into_bytes();
        pdf.extend_from_slice(&packed);
        pdf.extend_from_slice(b"\nendstream\n");

        let missing = std::ffi::OsStr::new("no-such-pdftotext-binary");
        let md = super::convert_pdf(&pdf, "application/pdf", missing, WHOLE_TEXT)
            .unwrap()
            .markdown;
        assert!(md.contains("first words"), "got: {md}");
        assert!(!md.contains("after the limit"), "got: {md}");
        assert!(md.contains("8 MiB"), "got: {md}");
    }

    #[test]
    fn a_huge_page_count_cannot_overflow_the_plausibility_check() {
        assert!(implausible_parse(10, usize::MAX, 300_000));
    }

    #[test]
    fn streams_dropped_at_the_decode_limit_are_reported() {
        let zlib = |data: &[u8]| {
            let mut enc =
                flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
            enc.write_all(data).unwrap();
            enc.finish().unwrap()
        };
        let mut pdf = b"%PDF-1.5\n/Type /Page\n/Font /F1\n".to_vec();
        for data in [
            vec![b'x'; MAX_DECOMPRESSED_BYTES + 1024],
            b"BT\n(late page text) Tj\nET\n".to_vec(),
        ] {
            let packed = zlib(&data);
            pdf.extend_from_slice(
                format!(
                    "<< /Filter /FlateDecode /Length {} >>\nstream\n",
                    packed.len()
                )
                .as_bytes(),
            );
            pdf.extend_from_slice(&packed);
            pdf.extend_from_slice(b"\nendstream\n");
        }
        pdf.extend_from_slice(b"%%EOF");

        let md = offline(&pdf);

        assert!(md.contains("only partly decoded"), "got: {md}");
    }

    #[cfg(unix)]
    #[test]
    fn a_slightly_longer_pdftotext_result_keeps_the_implausible_warning() {
        let dir = tempfile::tempdir().unwrap();
        let stub = stub_program(dir.path(), "head -c 100 /dev/zero | tr '\\0' a");
        let pdf = padded_pdf(b"BT\n(tiny) Tj\nET\n", 1_200_000);

        let md = convert_pdf(&pdf, "application/pdf", stub.as_os_str())
            .unwrap()
            .markdown;

        assert!(md.contains("implausible"), "got: {md}");
        assert!(!md.contains("recovered"), "got: {md}");
        assert!(!md.contains("1 page"), "page count shown as fact: {md}");
    }

    #[cfg(unix)]
    #[test]
    fn a_descendant_holding_stdout_cannot_stall_past_the_deadline() {
        let dir = tempfile::tempdir().unwrap();
        // The script exits at once; its background child keeps stdout open.
        let stub = stub_program(dir.path(), "sleep 5 &\nexit 0");
        let started = std::time::Instant::now();

        let outcome = run_pdftotext_within(
            stub.as_os_str(),
            b"%PDF-1.4",
            &[],
            std::time::Duration::from_millis(300),
        );

        assert!(outcome.is_err(), "got: {outcome:?}");
        assert!(started.elapsed() < std::time::Duration::from_secs(3));
    }

    #[cfg(unix)]
    #[test]
    fn a_failing_pdftotext_is_an_error_even_with_a_full_buffer() {
        let dir = tempfile::tempdir().unwrap();
        let stub = stub_program(dir.path(), "head -c 3000000 /dev/zero | tr '\\0' a\nexit 3");

        let outcome = run_pdftotext(stub.as_os_str(), b"%PDF-1.4");

        assert!(
            outcome.is_err(),
            "got a result of {} bytes",
            outcome.map_or(0, |(text, _)| text.len())
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_pdftotext_child_runs_under_an_address_space_limit() {
        let dir = tempfile::tempdir().unwrap();
        // `ulimit -v` prints the soft address-space limit in KiB.
        let stub = stub_program(dir.path(), "ulimit -v");

        let (got, _) = run_pdftotext(stub.as_os_str(), b"%PDF-1.4").unwrap();

        assert_eq!(got.trim(), (PDFTOTEXT_MAX_ADDRESS_SPACE / 1024).to_string());
    }

    #[test]
    fn pdf_light_handler_returns_error_for_non_pdf_bytes() {
        // GIVEN: HTML bytes passed as PDF
        let handler = PdfLightHandler;
        let result = handler.to_markdown(b"<html>not a pdf</html>", "application/pdf");
        // THEN: error returned
        assert!(result.is_err());
    }

    #[test]
    fn pdf_light_handler_extracts_text_from_simple_pdf() {
        // GIVEN: minimal well-formed PDF fragment with BT/ET block
        let pdf = b"%PDF-1.4\n<< /Type /Pages /Count 1 >>\n/Type /Page\nBT\n(Test document) Tj\nET\n%%EOF";
        let handler = PdfLightHandler;
        // WHEN: converting to markdown
        let result = handler.to_markdown(pdf, "application/pdf").unwrap();
        // THEN: contains extracted text
        assert!(
            result.markdown.contains("Test document"),
            "got: {}",
            result.markdown
        );
        assert_eq!(result.page_count, Some(1));
    }

    #[test]
    fn pdf_light_handler_reports_scanned_for_image_only_pdf() {
        // GIVEN: an image-only PDF (image XObject, DCTDecode, no fonts)
        let pdf = b"%PDF-1.4\n/Type /Page\n<< /Type /XObject /Subtype /Image /Filter /DCTDecode >>\nstream\n\xff\xd8\xff\xe0junk\nendstream\nxref\n%%EOF";
        let handler = PdfLightHandler;
        // WHEN: converting to markdown
        let result = handler.to_markdown(pdf, "application/pdf").unwrap();
        // THEN: reports scanned PDF (genuine image, needs OCR)
        assert!(
            result.markdown.contains("scanned"),
            "got: {}",
            result.markdown
        );
    }

    #[test]
    fn pdf_light_handler_extracts_text_from_flate_compressed_stream() {
        // GIVEN: a born-digital PDF whose text lives in a FlateDecode stream (#195).
        // This is the regression case: raw byte scanning sees nothing; only
        // inflating the stream recovers the text.
        let content = b"BT\n(Hello from a compressed stream) Tj\nET";
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(content).unwrap();
        let compressed = enc.finish().unwrap();

        let mut pdf: Vec<u8> = Vec::new();
        pdf.extend_from_slice(b"%PDF-1.5\n/Type /Page\n/Font /F1\n");
        pdf.extend_from_slice(b"<< /Filter /FlateDecode /Length ");
        pdf.extend_from_slice(compressed.len().to_string().as_bytes());
        pdf.extend_from_slice(b" >>\nstream\n");
        pdf.extend_from_slice(&compressed);
        pdf.extend_from_slice(b"\nendstream\n%%EOF");

        let handler = PdfLightHandler;
        // WHEN: converting to markdown
        let result = handler.to_markdown(&pdf, "application/pdf").unwrap();
        // THEN: the compressed text is extracted and it is NOT called scanned
        assert!(
            result.markdown.contains("Hello from a compressed stream"),
            "got: {}",
            result.markdown
        );
        assert!(
            !result.markdown.contains("scanned"),
            "born-digital compressed PDF must not be scanned: {}",
            result.markdown
        );
    }

    #[test]
    fn collect_stream_contents_inflates_flate_and_skips_images() {
        let text = b"BT (visible) Tj ET";
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(text).unwrap();
        let compressed = enc.finish().unwrap();

        let mut pdf: Vec<u8> = Vec::new();
        // image stream — must be skipped
        pdf.extend_from_slice(
            b"<< /Subtype /Image /Filter /DCTDecode >>\nstream\nRAWIMAGE\nendstream\n",
        );
        // text stream — must be inflated
        pdf.extend_from_slice(b"<< /Filter /FlateDecode >>\nstream\n");
        pdf.extend_from_slice(&compressed);
        pdf.extend_from_slice(b"\nendstream\n");

        let (out, partial) = collect_stream_contents(&pdf).expect("streams present");
        assert!(!partial);
        let s = String::from_utf8_lossy(&out);
        assert!(s.contains("visible"), "inflated text missing: {s}");
        assert!(
            !s.contains("RAWIMAGE"),
            "image stream should be skipped: {s}"
        );
    }

    #[test]
    fn collect_stream_contents_keeps_a_stream_whose_dictionary_nests() {
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(b"BT (visible) Tj ET").unwrap();
        let compressed = enc.finish().unwrap();

        let mut pdf = Vec::new();
        pdf.extend_from_slice(b"<< /Filter /FlateDecode /Length ");
        pdf.extend_from_slice(compressed.len().to_string().as_bytes());
        pdf.extend_from_slice(b"/DecodeParms<< /Predictor 1>>>>\nstream\n");
        pdf.extend_from_slice(&compressed);
        pdf.extend_from_slice(b"\nendstream\n");

        let (out, _) = collect_stream_contents(&pdf).expect("nested dictionary is still a stream");
        let s = String::from_utf8_lossy(&out);
        assert!(s.contains("visible"), "inflated text missing: {s}");
    }

    #[test]
    fn classify_pdf_detects_born_digital_via_font() {
        let pdf = b"%PDF-1.5\n<< /Type /Font /Subtype /Type1 /FontDescriptor 1 0 R >>";
        assert_eq!(classify_pdf(pdf, b""), PdfKind::HasTextLayer);
    }

    #[test]
    fn classify_pdf_detects_image_only() {
        let pdf = b"%PDF-1.5\n<< /Subtype /Image /Filter /DCTDecode >>";
        assert_eq!(classify_pdf(pdf, b""), PdfKind::ImageOnly);
    }

    #[test]
    fn inflate_flate_handles_corrupt_tail_gracefully() {
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(b"good text here").unwrap();
        let mut compressed = enc.finish().unwrap();
        compressed.truncate(compressed.len().saturating_sub(2)); // corrupt the tail
        // Should not panic; returns whatever decoded (possibly None on tiny input).
        let _ = inflate_flate(&compressed);
    }

    #[test]
    fn inflate_capped_stops_at_the_callers_limit() {
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(b"0123456789abcdef").unwrap();
        let compressed = enc.finish().unwrap();
        assert_eq!(inflate_capped(&compressed, 4).len(), 4);
        assert_eq!(inflate_capped(&compressed, 0), Vec::<u8>::new());
    }

    #[test]
    fn pdf_light_supported_types_is_application_pdf() {
        let handler = PdfLightHandler;
        assert_eq!(handler.supported_types(), &["application/pdf"]);
    }

    #[test]
    fn count_pages_is_unknown_for_a_corrupt_or_chained_object_stream() {
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(b"<< /Type /Pages /Count 3 >>\n").unwrap();
        let compressed = enc.finish().unwrap();
        let build = |filter: &[u8], body: &[u8]| {
            let mut pdf = b"%PDF-1.5\n<< /Type /Page >>\n<< /Type /ObjStm /Filter ".to_vec();
            pdf.extend_from_slice(filter);
            // A well-formed stream states its length (a stream without one is
            // not trusted since MIK-10286).
            pdf.extend_from_slice(format!(" /Length {} >>\nstream\n", body.len()).as_bytes());
            pdf.extend_from_slice(body);
            pdf.extend_from_slice(b"\nendstream\n");
            pdf
        };
        assert_eq!(count_pages(&build(b"/FlateDecode", &compressed)), 3);
        let truncated = &compressed[..compressed.len() - 6];
        assert_eq!(count_pages(&build(b"/FlateDecode", truncated)), 0);
        let chained = build(b"[/ASCII85Decode /FlateDecode]", &compressed);
        assert_eq!(count_pages(&chained), 0);
        let predicted = build(
            b"/FlateDecode /DecodeParms << /Predictor 12 /Columns 5 >>",
            &compressed,
        );
        assert_eq!(count_pages(&predicted), 0);
        assert_eq!(count_pages(&build(b"/Crypt", &compressed)), 0);
        let flate_crypt = build(b"[/FlateDecode /Crypt]", &compressed);
        assert_eq!(count_pages(&flate_crypt), 0);
        assert_eq!(count_pages(&build(b"[/FlateDecode]", &compressed)), 3);
        let indirect = build(b"/FlateDecode /DecodeParms 7 0 R", &compressed);
        assert_eq!(count_pages(&indirect), 0);
        assert_eq!(
            count_pages(&build(b"/Fi#6cter /Crypt /FlateDecode", &compressed)),
            0
        );
        // Raw deflate (no zlib header) cut short is unknown as well.
        let mut raw =
            flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
        raw.write_all(b"<< /Type /Pages /Count 3 >>\n").unwrap();
        let raw = raw.finish().unwrap();
        assert_eq!(count_pages(&build(b"/FlateDecode", &raw)), 3);
        assert_eq!(
            count_pages(&build(b"/FlateDecode", &raw[..raw.len() - 3])),
            0
        );
        // An object stream with no endstream was never read.
        let mut open = build(b"/FlateDecode", &compressed);
        open.truncate(open.len() - b"\nendstream\n".len());
        assert_eq!(count_pages(&open), 0);
    }

    #[test]
    fn direct_length_skips_length1_and_survives_an_embedded_endstream() {
        let body = b"xx endstream yy";
        let mut pdf = b"%PDF-1.4\n<< /Length1 3 /Length ".to_vec();
        pdf.extend_from_slice(body.len().to_string().as_bytes());
        pdf.extend_from_slice(b" >>\nstream\n");
        let data_start = pdf.len();
        pdf.extend_from_slice(body);
        pdf.extend_from_slice(b"\nendstream\n");
        let span = next_stream(&pdf, 0).expect("stream");
        assert_eq!(span.data_start, data_start);
        assert_eq!(span.data_end, data_start + body.len());
    }

    #[test]
    fn count_pages_takes_the_last_page_tree_root_after_an_incremental_save() {
        let pdf = b"%PDF-1.4\n\
            1 0 obj << /Type /Pages /Kids [3 0 R 4 0 R 5 0 R] /Count 3 >> endobj\n\
            3 0 obj << /Type /Page /Parent 1 0 R >> endobj\n\
            4 0 obj << /Type /Page /Parent 1 0 R >> endobj\n\
            5 0 obj << /Type /Page /Parent 1 0 R >> endobj\n\
            %%EOF\n\
            1 0 obj << /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >> endobj\n\
            %%EOF\n";
        assert_eq!(count_pages(pdf), 2);
        // A root with nested inherited resources still yields its /Count.
        let nested_res = b"%PDF-1.4\n<< /Type /Pages /Resources << /Font << /F1 9 0 R >> >> /Kids [] /Count 5 >>\n";
        assert_eq!(count_pages(nested_res), 5);
        let compact = b"%PDF-1.4\n<</Resources<</Font<</F1 9 0 R>>>>/Type/Pages/Count 6>>\n";
        assert_eq!(count_pages(compact), 6);
        // A spot-colour image name with # escapes does not discard the count.
        let spot = b"%PDF-1.4\n<< /Type /Pages /Count 2 >>\n<< /ColorSpace [/Separation /PANTONE#20300#20C /DeviceCMYK 7 0 R] /Length 1 >>\nstream\nx\nendstream\n";
        assert_eq!(count_pages(spot), 2);
        // A nested /Pages node (with /Parent) is not the root.
        let nested =
            b"%PDF-1.4\n<< /Type /Pages /Count 4 >>\n<< /Type /Pages /Parent 1 0 R /Count 1 >>\n";
        assert_eq!(count_pages(nested), 4);
    }

    #[test]
    fn count_pages_is_unknown_when_the_byte_budget_is_spent() {
        let payload = b"<< /Type /Pages /Count 3 >>\n";
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(payload).unwrap();
        let compressed = enc.finish().unwrap();

        let mut pdf = Vec::new();
        pdf.extend_from_slice(b"%PDF-1.5\n<< /Type /Page >>\n");
        pdf.extend_from_slice(b"<< /Type /ObjStm /Filter /FlateDecode /Length ");
        pdf.extend_from_slice(compressed.len().to_string().as_bytes());
        pdf.extend_from_slice(b" >>\nstream\n");
        pdf.extend_from_slice(&compressed);
        pdf.extend_from_slice(b"\nendstream\n");

        // A stream the budget cannot cover makes the count unknown, not 1.
        assert_eq!(count_pages_with_budget(&pdf, 0), 0);
        assert_eq!(count_pages_with_budget(&pdf, 8), 0);
        assert_eq!(count_pages(&pdf), 3);
    }

    // ---- MIK-10286: crafted PDFs. Each fixture must give the true count or
    // 0 (unknown), never a wrong non-zero count; the asserts below name the
    // exact result each fixture is meant to give.

    #[test]
    fn a_comment_between_type_and_pages_does_not_hide_the_root() {
        // True count: 2. A comment sits between the two names of the root.
        let pdf = b"%PDF-1.4\n<< /Type % note\n /Pages /Count 2 >>\n";
        let n = count_pages(pdf);
        assert_eq!(n, 2, "a comment between the names must not hide the root");
    }

    #[test]
    fn an_embedded_endstream_does_not_expose_data_as_page_objects() {
        // The root is readable; only the /Length (object 9, never defined) is
        // missing, and the data holds `endstream` and a fake root after it.
        let pdf = b"%PDF-1.4\n<< /Type /Pages /Count 1 >>\n<< /Length 9 0 R >>\nstream\nendstream\n<< /Type /Pages /Count 7 >>\nendstream\n";
        let n = count_pages(pdf);
        assert_eq!(n, 0, "an unresolved indirect /Length gives no count");
    }

    #[test]
    fn a_nested_length_does_not_cut_the_stream_short() {
        // True count: 1. The first /Length belongs to a nested dictionary and
        // lands on the embedded endstream; the real /Length covers all of the data.
        let data = b"abc\nendstream\n<< /Type /Pages /Count 9 >>\n0123456789012345";
        let mut pdf =
            b"%PDF-1.4\n<< /Type /Pages /Count 1 >>\n<< /Aux << /Length 3 >> /Length ".to_vec();
        pdf.extend_from_slice(data.len().to_string().as_bytes());
        pdf.extend_from_slice(b" >>\nstream\n");
        pdf.extend_from_slice(data);
        pdf.extend_from_slice(b"\nendstream\n");
        let n = count_pages(&pdf);
        assert_eq!(n, 1, "the real /Length covers the embedded endstream");
    }

    #[test]
    fn a_commented_filter_does_not_stand_in_for_the_real_filter_chain() {
        // Two FlateDecode passes are not decoded by this reader, so the count
        // is unknown (0). A comment ahead of the real filter names a single
        // pass; reading that would give a wrong 1 where the file has 3.
        let payload = b"<< /Type /Pages /Count 3 >>\n";
        let deflate = |data: &[u8]| {
            let mut enc =
                flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
            enc.write_all(data).unwrap();
            enc.finish().unwrap()
        };
        let twice = deflate(&deflate(payload));
        let mut pdf = format!(
            "%PDF-1.5\n<< /Type /Pages /Count 1 >>\n<< % /Filter /FlateDecode\n /Type /ObjStm /Filter [/FlateDecode /FlateDecode] /Length {} >>\nstream\n",
            twice.len()
        )
        .into_bytes();
        pdf.extend_from_slice(&twice);
        pdf.extend_from_slice(b"\nendstream\n");
        let n = count_pages(&pdf);
        assert_eq!(n, 0, "two decoding passes are not read: no count");
    }

    #[test]
    fn an_escaped_objstm_name_in_an_unterminated_stream_is_unknown() {
        // A readable root; the object stream's name is written with a #
        // escape and its data never ends (8 bytes, no endstream).
        let pdf = b"%PDF-1.5\n<< /Type /Pages /Count 1 >>\n<< /Type /Obj#53tm /Filter /FlateDecode /Length 8 >>\nstream\nxxxxxxxx";
        let n = count_pages(pdf);
        assert_eq!(n, 0, "an unreadable object stream must give no count");
    }

    #[test]
    fn a_parent_prefixed_key_does_not_turn_the_page_tree_root_into_a_node() {
        // True count: 1 (the last root says so). The first revision had two
        // pages; the incremental save keeps them in the file but drops one.
        let pdf = b"%PDF-1.4\n\
            1 0 obj << /Type /Pages /Count 2 >> endobj\n\
            3 0 obj << /Type /Page >> endobj\n\
            4 0 obj << /Type /Page >> endobj\n\
            %%EOF\n\
            1 0 obj << /Type /Pages /ParentTree 9 0 R /Count 1 >> endobj\n\
            %%EOF\n";
        let n = count_pages(pdf);
        assert_eq!(n, 1, "the last root says one page");
    }

    #[test]
    fn a_long_string_in_the_structure_scan_is_skipped_not_misread() {
        // True count: 2. A large string must not change the count (finding 1:
        // the scan decodes strings it only needs to skip).
        let mut pdf = b"%PDF-1.4\n<< /Type /Pages /Count 2 >>\n<< /Title (".to_vec();
        pdf.extend_from_slice(&vec![b'a'; 4 * 1024 * 1024]);
        pdf.extend_from_slice(b") /Length 5 >>\nstream\nhello\nendstream\n<< /Type /Page >>\n");
        let n = count_pages(&pdf);
        assert_eq!(n, 2, "a large string changes nothing");
    }

    #[test]
    fn accepted_limits_give_no_count_never_a_wrong_one() {
        // Not fixed, by decision (MIK-10286): each of these is a PDF this reader
        // does not decode. The count is left out even where a root /Count is
        // visible, which is safe if less helpful.
        let payload = b"<< /Type /Pages /Count 3 >>\n";
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(payload).unwrap();
        let deflated = enc.finish().unwrap();
        let build = |dict: &[u8]| {
            let mut pdf = b"%PDF-1.5\n<< /Type /Pages /Count 1 >>\n".to_vec();
            pdf.extend_from_slice(b"<< /Type /ObjStm ");
            pdf.extend_from_slice(dict);
            pdf.extend_from_slice(format!(" /Length {} >>\nstream\n", deflated.len()).as_bytes());
            pdf.extend_from_slice(&deflated);
            pdf.extend_from_slice(b"\nendstream\nendobj\n");
            pdf
        };
        // The /Fl abbreviation and an explicit Predictor 1 are refused.
        assert_eq!(count_pages(&build(b"/Filter /Fl")), 0);
        assert_eq!(
            count_pages(&build(
                b"/Filter /FlateDecode /DecodeParms << /Predictor 1 >>"
            )),
            0
        );
    }

    #[test]
    fn an_indirect_length_is_resolved_before_an_endstream_in_the_data_is_trusted() {
        // True count: 1. The data holds a real-looking `endstream` + `endobj`
        // and a fake page after it; the stream's length is object 6.
        let data = b"abc\nendstream\nendobj\n<< /Type /Pages /Count 9 >>\n0123456789";
        let mut pdf =
            b"%PDF-1.4\n<< /Type /Pages /Count 1 >>\n5 0 obj\n<< /Length 6 0 R >>\nstream\n"
                .to_vec();
        pdf.extend_from_slice(data);
        pdf.extend_from_slice(b"\nendstream\nendobj\n6 0 obj\n");
        pdf.extend_from_slice(data.len().to_string().as_bytes());
        pdf.extend_from_slice(b"\nendobj\n");
        assert_eq!(count_pages(&pdf), 1);
        // An indirect length that is never defined: no count.
        let unresolved = b"%PDF-1.4\n<< /Type /Pages /Count 1 >>\n5 0 obj\n<< /Length 6 0 R >>\nstream\nabc\nendstream\nendobj\n";
        assert_eq!(count_pages(unresolved), 0);
    }

    #[test]
    fn a_comment_between_type_and_pages_still_finds_the_last_root() {
        // True count: 2 (the second revision's root). The new root has a
        // comment between its /Type and /Pages.
        let pdf = b"%PDF-1.4\n\
            1 0 obj << /Type /Pages /Count 3 >> endobj\n\
            3 0 obj << /Type /Page >> endobj\n\
            4 0 obj << /Type /Page >> endobj\n\
            5 0 obj << /Type /Page >> endobj\n\
            %%EOF\n\
            1 0 obj << /Type % revised\n /Pages /Count 2 >> endobj\n\
            %%EOF\n";
        assert_eq!(count_pages(pdf), 2);
    }

    #[test]
    fn a_count_that_is_not_a_whole_integer_is_not_a_root() {
        // No count: an indirect reference or a real number is not a page count,
        // and the leaves are not counted in its place.
        let reference =
            b"%PDF-1.4\n<< /Type /Pages /Count 12 0 R >>\n<< /Type /Page >>\n<< /Type /Page >>\n";
        assert_eq!(count_pages(reference), 0);
        let real =
            b"%PDF-1.4\n<< /Type /Pages /Count 3.5 >>\n<< /Type /Page >>\n<< /Type /Page >>\n";
        assert_eq!(count_pages(real), 0);
    }

    /// A stream dictionary with `extra` before its real `/Length`, over data
    /// that holds an `endstream` after three bytes and a fake page after it.
    fn crafted_length_pdf(extra: &str, length_token: &str) -> Vec<u8> {
        let data = b"abc\nendstream\n<< /Type /Pages /Count 9 >>\n0123456789";
        let mut pdf = b"%PDF-1.4\n<< /Type /Pages /Count 1 >>\n<< ".to_vec();
        pdf.extend_from_slice(extra.as_bytes());
        pdf.extend_from_slice(format!(" /Length {length_token} >>\nstream\n").as_bytes());
        pdf.extend_from_slice(data);
        pdf.extend_from_slice(b"\nendstream\n");
        pdf
    }

    #[test]
    fn a_name_in_an_array_or_in_value_position_is_not_a_key() {
        let len = "abc\nendstream\n<< /Type /Pages /Count 9 >>\n0123456789"
            .len()
            .to_string();
        // True count: 1. `/Length 3` sits inside an array / is the value of
        // /Subtype; neither is the stream's /Length (the last one is).
        let in_array = crafted_length_pdf("/Aux [/Length 3]", &len);
        assert_eq!(count_pages(&in_array), 1);
        let as_value = crafted_length_pdf("/Subtype /Length 3", &len);
        assert_eq!(count_pages(&as_value), 1);
    }

    #[test]
    fn a_length_or_endstream_that_is_not_a_whole_token_is_not_trusted() {
        // True count: 1. "3x" is not a number; the first `endstream` is
        // followed by a page dictionary, so the end is not established (0).
        let n = count_pages(&crafted_length_pdf("", "3x"));
        assert_eq!(n, 0, "a /Length that is not an integer gives no count");
        // "endstreamX" is not the keyword.
        let pdf = b"%PDF-1.4\n<< /Type /Pages /Count 1 >>\n<< /Length 3 >>\nstream\nabc\nendstreamX\n<< /Type /Pages /Count 7 >>\nendstream\nendobj\n";
        assert_eq!(count_pages(pdf), 0);
    }

    #[test]
    fn a_malformed_end_of_file_gives_no_count() {
        // An unclosed string hides the rest of the file; an open dictionary at
        // the end is cut off. Either way the count so far is not the count.
        let string = b"%PDF-1.4\n<< /Type /Pages /Count 2 >>\n(never closed\n<< /Type /Page >>\n";
        assert_eq!(count_pages(string), 0);
        let dict = b"%PDF-1.4\n<< /Type /Pages /Count 2 >>\n<< /Open ";
        assert_eq!(count_pages(dict), 0);
    }

    #[test]
    fn escaped_key_names_are_read_as_the_names_they_spell() {
        // True count: 2. The subtree node writes /Parent as /Par#65nt; reading
        // it raw would take its /Count 1 for the root's.
        let pdf = b"%PDF-1.4\n\
            1 0 obj << /Type /Pages /Count 2 >> endobj\n\
            2 0 obj << /Type /Pages /Par#65nt 1 0 R /Count 1 >> endobj\n\
            3 0 obj << /Type /Page >> endobj\n\
            4 0 obj << /Type /Page >> endobj\n";
        assert_eq!(count_pages(pdf), 2);
        // An escaped /Length is the stream's /Length (here it lands on the
        // embedded endstream, so a direct /Length that is read raw would be
        // skipped and the first endstream trusted instead; both must agree).
        let len = "abc\nendstream\n<< /Type /Pages /Count 9 >>\n0123456789"
            .len()
            .to_string();
        let mut pdf = b"%PDF-1.4\n<< /Type /Pages /Count 1 >>\n<< /Len#67th ".to_vec();
        pdf.extend_from_slice(len.as_bytes());
        pdf.extend_from_slice(
            b" >>\nstream\nabc\nendstream\n<< /Type /Pages /Count 9 >>\n0123456789\nendstream\n",
        );
        assert_eq!(count_pages(&pdf), 1);
    }

    #[test]
    fn a_single_flate_object_stream_is_read() {
        // Control for the unsupported-filter cases: one FlateDecode pass is
        // decoded, so the pages inside count.
        let payload = b"<< /Type /Pages /Count 2 >>\n";
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(payload).unwrap();
        let deflated = enc.finish().unwrap();
        let mut pdf = format!(
            "%PDF-1.5\n<< /Type /Page >>\n<< /Type /ObjStm /Filter /FlateDecode /Length {} >>\nstream\n",
            deflated.len()
        )
        .into_bytes();
        pdf.extend_from_slice(&deflated);
        pdf.extend_from_slice(b"\nendstream\nendobj\n");
        assert_eq!(count_pages(&pdf), 2);
    }

    #[test]
    fn text_extraction_follows_the_real_length_past_a_nested_commented_one() {
        // The stream's own /Length covers the embedded `endstream`; a nested
        // /Length 3 and a commented /Length 9 must not cut the data short.
        let data = b"BT (first) Tj ET\nendstream\nBT (second) Tj ET";
        let mut pdf = b"%PDF-1.4\n<< /Aux << /Length 3 >> % /Length 9\n /Length ".to_vec();
        pdf.extend_from_slice(data.len().to_string().as_bytes());
        pdf.extend_from_slice(b" >>\nstream\n");
        pdf.extend_from_slice(data);
        pdf.extend_from_slice(b"\nendstream\nendobj\n");
        let (contents, _) = collect_stream_contents(&pdf).expect("one stream");
        let text = String::from_utf8_lossy(&contents);
        assert!(text.contains("(second)"), "the body was cut short: {text}");
    }

    // ---- MIK-10286 review round 2: one lexical pass. The cost tests count
    // scanning steps (no clock): doubling the input must at most triple them.
    fn steps_of(run: impl FnOnce()) -> usize {
        STEPS.with(|s| s.set(0));
        run();
        STEPS.with(std::cell::Cell::get)
    }

    fn grows_linearly(build: impl Fn(usize) -> Vec<u8>) {
        let small = build(1500);
        let big = build(3000);
        let a = steps_of(|| {
            count_pages(&small);
        });
        let b = steps_of(|| {
            count_pages(&big);
        });
        assert!(b <= a * 3 + 1000, "steps {a} for n, {b} for 2n: not linear");
    }

    #[test]
    fn many_pages_names_in_one_dictionary_cost_linear_time() {
        // One large dictionary holding many `/Type /Pages` names (in an array,
        // so none is a key): each used to rescan the whole dictionary.
        grows_linearly(|n| {
            let mut pdf = b"%PDF-1.4\n<< /Kids [".to_vec();
            for _ in 0..n {
                pdf.extend_from_slice(b" /Type /Pages");
            }
            pdf.extend_from_slice(b" ] >>\n");
            pdf
        });
    }

    #[test]
    fn many_object_headers_before_one_long_comment_cost_linear_time() {
        // ` 0 0 obj%` repeated on one line: each header used to skip the whole
        // rest of the comment line again.
        grows_linearly(|n| {
            let mut pdf = b"%PDF-1.4\n".to_vec();
            for _ in 0..n {
                pdf.extend_from_slice(b" 0 0 obj%");
            }
            pdf.extend_from_slice(b"\n<< /Type /Page >>\n");
            pdf
        });
    }

    #[test]
    fn an_object_like_text_in_a_comment_string_or_stream_does_not_define_a_length() {
        // True count: 1. The real length object 6 says the data length;
        // lookalike definitions of object 6 come after it, in a comment and a
        // string, and must not override it.
        let data = b"abc\nendstream\n<< /Type /Pages /Count 9 >>\n0123456789";
        let mut pdf = b"%PDF-1.4\n<< /Type /Pages /Count 1 >>\n".to_vec();
        pdf.extend_from_slice(b"6 0 obj\n");
        pdf.extend_from_slice(data.len().to_string().as_bytes());
        pdf.extend_from_slice(b"\nendobj\n");
        pdf.extend_from_slice(b"% 6 0 obj 3 endobj\n(6 0 obj 3 endobj)\n");
        pdf.extend_from_slice(b"5 0 obj << /Length 6 0 R >>\nstream\n");
        pdf.extend_from_slice(data);
        pdf.extend_from_slice(b"\nendstream\nendobj\n");
        assert_eq!(count_pages(&pdf), 1);
    }

    #[test]
    fn a_double_greater_than_in_a_comment_does_not_hide_a_revised_root() {
        // True count: 2. The revised root has `>>` inside a comment before its
        // /Count; reading the dictionary end from raw bytes would cut it off.
        let pdf = b"%PDF-1.4\n\
            1 0 obj << /Type /Pages /Count 3 >> endobj\n\
            3 0 obj << /Type /Page >> endobj\n\
            4 0 obj << /Type /Page >> endobj\n\
            5 0 obj << /Type /Page >> endobj\n\
            %%EOF\n\
            1 0 obj << /Type /Pages % a comment with >> in it\n /Count 2 >> endobj\n\
            %%EOF\n";
        assert_eq!(count_pages(pdf), 2);
    }

    #[test]
    fn an_escaped_pages_or_page_name_is_read_as_what_it_spells() {
        // True count: 4 (a root whose /Type is /Pa#67es), and a root whose
        // /Count key is written /Cou#6et.
        let escaped_key = b"%PDF-1.4\n<< /Type /Pages /Cou#6et 2 >>\n";
        assert_eq!(count_pages(escaped_key), 2);
        let root = b"%PDF-1.4\n<< /Type /Pa#67es /Count 4 >>\n<< /Type /Page >>\n";
        assert_eq!(count_pages(root), 4);
    }

    #[test]
    fn junk_after_the_final_eof_does_not_discard_a_complete_file() {
        // True count: 2. Real files carry trailing bytes after %%EOF; an
        // unmatched parenthesis or `<<` there must not cost the count.
        let tail = [&b"(stray"[..], &b"<< stray"[..], &b"\x00\x00<<"[..]];
        for junk in tail {
            let mut pdf = b"%PDF-1.4\n<< /Type /Pages /Count 2 >>\n%%EOF\n".to_vec();
            pdf.extend_from_slice(junk);
            assert_eq!(count_pages(&pdf), 2, "junk {junk:?}");
        }
    }

    #[test]
    fn a_plus_sign_and_nul_or_form_feed_separators_are_accepted() {
        // True count: 3. /Count +3, and NUL / form feed between the tokens of
        // a stream end and an indirect length.
        let plus = b"%PDF-1.4\n<< /Type /Pages /Count +3 >>\n";
        assert_eq!(count_pages(plus), 3);
        let data = b"abc";
        let mut pdf =
            b"%PDF-1.4\n<< /Type /Pages /Count 1 >>\n<< /Length\x0c3 >>\nstream\n".to_vec();
        pdf.extend_from_slice(data);
        pdf.extend_from_slice(b"\nendstream\x00endobj\n");
        assert_eq!(count_pages(&pdf), 1);
    }

    #[test]
    fn a_length_object_redefined_by_an_incremental_update_keeps_both_streams_readable() {
        // True count: 1. Object 5 and its length object 6 are written twice
        // (an incremental update); each stream is confirmed by its own value.
        let (first, second) = (b"abc".as_slice(), b"abcdefghij".as_slice());
        let mut pdf =
            b"%PDF-1.4\n<< /Type /Pages /Count 1 >>\n5 0 obj << /Length 6 0 R >>\nstream\n"
                .to_vec();
        pdf.extend_from_slice(first);
        pdf.extend_from_slice(b"\nendstream\nendobj\n6 0 obj ");
        pdf.extend_from_slice(first.len().to_string().as_bytes());
        pdf.extend_from_slice(b" endobj\n%%EOF\n5 0 obj << /Length 6 0 R >>\nstream\n");
        pdf.extend_from_slice(second);
        pdf.extend_from_slice(b"\nendstream\nendobj\n6 0 obj ");
        pdf.extend_from_slice(second.len().to_string().as_bytes());
        pdf.extend_from_slice(b" endobj\n%%EOF\n");
        assert_eq!(count_pages(&pdf), 1);
    }

    #[test]
    fn nesting_beyond_the_depth_limit_gives_no_count() {
        let mut pdf = b"%PDF-1.4\n<< /Type /Pages /Count 3 >>\n".to_vec();
        pdf.extend_from_slice(&[b'['; 100]);
        pdf.extend_from_slice(&[b']'; 100]);
        assert_eq!(count_pages(&pdf), 3);
        let mut deep = b"%PDF-1.4\n<< /Type /Pages /Count 3 >>\n".to_vec();
        deep.extend_from_slice(&[b'['; 5000]);
        deep.extend_from_slice(&[b']'; 5000]);
        assert_eq!(count_pages(&deep), 0);
    }

    #[test]
    fn an_indirect_length_is_keyed_by_object_and_generation() {
        let build = |defined: &str| {
            format!(
                "%PDF-1.4\n<< /Type /Pages /Count 1 >>\n5 0 obj << /Length 6 0 R >>\nstream\nabc\nendstream\nendobj\n{defined} 3 endobj\n%%EOF\n"
            )
        };
        assert_eq!(count_pages(build("6 0 obj").as_bytes()), 1);
        // Object 6 generation 1 is not object 6 generation 0.
        assert_eq!(count_pages(build("6 1 obj").as_bytes()), 0);
    }

    #[test]
    fn an_integer_object_inside_the_stream_cannot_confirm_that_stream() {
        // The payload defines its own /Length object (30 = the payload size),
        // which would make the final `endstream` the end. Integers read from
        // inside the stream never count, so the stream is not confirmed.
        let payload = "X\nendstream\n6 0 obj 30 endobj\n";
        assert_eq!(payload.len(), 30);
        let pdf = format!(
            "%PDF-1.4\n<< /Type /Pages /Count 1 >>\n5 0 obj << /Length 6 0 R >>\nstream\n{payload}endstream\nendobj\n%%EOF\n"
        );
        assert_eq!(count_pages(pdf.as_bytes()), 0);
    }

    #[test]
    fn empty_strings_and_an_escape_at_the_end_of_a_string_are_bounded_right() {
        assert_eq!(parse_literal_string(b"()"), Some((String::new(), 2)));
        assert_eq!(parse_hex_string(b"<>"), Some((String::new(), 2)));
        // `\\` before the closing parenthesis is an escaped backslash, so the
        // parenthesis closes the string.
        let (text, used) = parse_literal_string(b"(a\\\\)tail").unwrap();
        assert_eq!((text.as_str(), used), ("a\\", 5));
        assert_eq!(skip_literal_string(b"(a\\\\)tail"), Some(5));
        assert_eq!(skip_literal_string(b"(a\\)"), None);
    }
}
