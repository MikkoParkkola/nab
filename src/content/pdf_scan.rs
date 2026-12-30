// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! The text of scanned PDF pages: poppler's `pdftoppm` draws a page, the
//! recognition built into macOS reads the picture (MIK-12023).

use std::ffi::OsStr;
use std::fmt::Write as _;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, mpsc};
use std::time::{Duration, Instant};

use tokio::sync::{Semaphore, SemaphorePermit, TryAcquireError};

use super::ocr::{OcrEngine, thorough_engine};
use super::pdf_light::{
    NOT_INSTALLED, PDFTOTEXT_TIMEOUT, cap_chars, cut_note, over_char_cap, pdf_file, run_poppler,
};

/// The longer side of a page's picture in pixels, whatever size the page
/// claims to be: about 170 dpi for A4, and never more than 12 MB of pixels.
const PICTURE_SIDE: &str = "2000";

/// The longest the pages of a document may take. With the 20 s `pdftotext` may
/// need before, it ends in the 60 s after which many MCP clients give up.
const LIMIT: Duration = Duration::from_secs(30);

/// How much longer the first picture may take. macOS prepares its recognition
/// model for each program that uses it: 16 to 47 s were measured,
/// up to two minutes seen. It starts over when the program ends before, so a
/// command that gave up at [`LIMIT`] would never get there.
const PREPARATION: Duration = Duration::from_mins(2);

/// A picture takes a second or two; one that takes longer than this waits
/// for the preparation.
const SLOW: Duration = Duration::from_secs(3);

/// What reading the pages gave.
#[derive(Debug, Default)]
pub(super) struct Scan {
    /// The document as it is shown, `None` when no picture gave any text.
    pub(super) markdown: Option<String>,
    /// Which pages were not read, and why.
    pub(super) notices: Vec<String>,
}

/// Why a page has no text.
enum Unread {
    /// Something about this page; the next may do better.
    Page(String),
    /// No later page can be read either.
    Rest(String),
    /// The time is over.
    Time,
}

/// The recognition, for one page at a time in the whole program. It cannot be
/// interrupted, so a page that was given up on holds its place until macOS is
/// done: fetching again waits for that instead of adding to it.
struct Reader {
    engine: Arc<dyn OcrEngine>,
    place: &'static Semaphore,
    /// A page was read, so macOS has nothing left to prepare.
    prepared: AtomicBool,
}

/// The time left for a document.
struct Clock {
    deadline: Instant,
    /// What is left of [`PREPARATION`], once for all pages together.
    reserve: Duration,
}

impl Clock {
    fn start(reader: &Reader, limit: Duration, preparation: Duration) -> Self {
        Self {
            deadline: Instant::now() + limit,
            reserve: if reader.prepared.load(Ordering::Relaxed) {
                Duration::ZERO
            } else {
                preparation
            },
        }
    }

    fn left(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }

    /// Take what waiting for macOS cost from the reserve while there is any.
    fn waited(&mut self, time: Duration) {
        let spent = time.min(self.reserve);
        self.reserve -= spent;
        self.deadline += spent;
    }
}

/// Read the pages of a scanned PDF. `layer` holds the text of each page that
/// has some already: such a page keeps it and is not drawn.
pub(super) fn read(
    bytes: &[u8],
    pages: usize,
    layer: &[String],
    pdftoppm: &OsStr,
    limit: usize,
) -> Scan {
    static PLACE: Semaphore = Semaphore::const_new(1);
    static READER: LazyLock<Reader> = LazyLock::new(|| Reader {
        engine: Arc::from(thorough_engine()),
        place: &PLACE,
        prepared: AtomicBool::new(false),
    });
    read_within(
        bytes,
        pages,
        layer,
        pdftoppm,
        &READER,
        limit,
        (LIMIT, PREPARATION),
    )
}

fn read_within(
    bytes: &[u8],
    pages: usize,
    layer: &[String],
    pdftoppm: &OsStr,
    reader: &Reader,
    chars: usize,
    (limit, preparation): (Duration, Duration),
) -> Scan {
    let mut scan = Scan::default();
    if !reader.engine.is_available() {
        scan.notices
            .push("nab reads the text in pictures of pages on macOS only".to_string());
        return scan;
    }
    let file = match pdf_file(bytes) {
        Ok(file) => file,
        Err(why) => {
            scan.notices
                .push(format!("the scanned pages were not read: {why}"));
            return scan;
        }
    };

    let mut clock = Clock::start(reader, limit, preparation);
    let mut text = String::new();
    let [mut read, mut failed, mut left_out]: [PageList; 3] = Default::default();
    let mut found = false;
    let mut first_failure = None;
    let mut stopped = None;
    for page in 1..=pages {
        let words = if let Some(kept) = layer.get(page - 1).filter(|kept| !kept.trim().is_empty()) {
            kept.clone()
        } else if stopped.is_some() {
            if page > layer.len() {
                left_out.add(page, pages);
                break;
            }
            left_out.add(page, page);
            continue;
        } else {
            match read_page(file.path(), page, pdftoppm, reader, &mut clock) {
                Ok(words) => {
                    reader.prepared.store(true, Ordering::Relaxed);
                    clock.reserve = Duration::ZERO;
                    read.add(page, page);
                    found |= !words.trim().is_empty();
                    words
                }
                Err(Unread::Page(why)) => {
                    failed.add(page, page);
                    first_failure.get_or_insert(why);
                    continue;
                }
                Err(Unread::Rest(why)) => {
                    left_out.add(page, page);
                    stopped = Some(why);
                    continue;
                }
                Err(Unread::Time) => {
                    left_out.add(page, page);
                    stopped = Some(format!(
                        "the time limit of {} s was reached",
                        limit.as_secs()
                    ));
                    continue;
                }
            }
        };
        let words = match words.trim() {
            "" => "(no text found)",
            words => words,
        };
        let _ = write!(text, "\n\n[Page {page}]\n\n{words}");
        // More pages would be read only to be cut off.
        if stopped.is_none() && over_char_cap(&text, chars) {
            stopped = Some("the output limit was reached".to_string());
        }
    }

    for (list, why) in [(&failed, first_failure), (&left_out, stopped)] {
        if let Some(why) = why.filter(|_| !list.0.is_empty()) {
            let were = if list.is_one() { "was" } else { "were" };
            scan.notices.push(format!("{list} {were} not read: {why}"));
        }
    }
    scan.notices
        .extend(reader.engine.warning().filter(|_| !read.0.is_empty()));
    if found {
        let count = if pages == 1 { "page" } else { "pages" };
        let (markdown, cut) = cap_chars(
            format!(
                "[PDF: {pages} {count}, scanned; text recognised from pictures of {read}, \
             so it may hold misreadings]{text}"
            ),
            chars,
        );
        if cut {
            scan.notices.push(cut_note());
        }
        scan.markdown = Some(markdown);
    } else if !read.0.is_empty() {
        scan.notices
            .push(format!("no text was recognised in the pictures of {read}"));
    }
    scan
}

/// Draw one page and read its picture, which stays in memory.
fn read_page(
    file: &Path,
    page: usize,
    pdftoppm: &OsStr,
    reader: &Reader,
    clock: &mut Clock,
) -> Result<String, Unread> {
    let out_of_time = |preparing: bool| {
        if preparing {
            Unread::Rest(
                "macOS did not finish preparing its text recognition; fetch the PDF again when \
                 the Mac is less busy"
                    .to_string(),
            )
        } else {
            Unread::Time
        }
    };
    let preparing = !clock.reserve.is_zero();
    let started = Instant::now();
    let place = reader.wait(clock.left() + clock.reserve);
    clock.waited(started.elapsed());
    let place = place.ok_or_else(|| out_of_time(preparing))?;
    let number = page.to_string();
    let mut command = std::process::Command::new(pdftoppm);
    // Without a name for the picture it goes to standard output.
    command
        .args([
            "-png",
            "-scale-to",
            PICTURE_SIDE,
            "-f",
            &number,
            "-l",
            &number,
        ])
        .arg(file);
    let drawn = run_poppler(command, "pdftoppm", clock.left().min(PDFTOTEXT_TIMEOUT));
    let picture = match drawn {
        _ if clock.left().is_zero() => return Err(Unread::Time),
        Err(why) if why.ends_with(NOT_INSTALLED) => {
            return Err(Unread::Rest(format!("{why} (it comes with poppler)")));
        }
        Err(why) => return Err(Unread::Page(why)),
        Ok(picture) if picture.discarded => {
            return Err(Unread::Page("its picture is too large".to_string()));
        }
        Ok(picture) => picture.kept,
    };
    let started = Instant::now();
    let words = recognise(&reader.engine, place, picture, clock.left() + clock.reserve);
    clock.waited(started.elapsed());
    words.map_err(|why| match why {
        Unread::Time => out_of_time(preparing),
        why => why,
    })
}

impl Reader {
    /// The place for one page, waited for no longer than `left`.
    fn wait(&self, left: Duration) -> Option<SemaphorePermit<'static>> {
        let end = Instant::now() + left;
        loop {
            match self.place.try_acquire() {
                Ok(place) => return Some(place),
                Err(TryAcquireError::NoPermits) if Instant::now() < end => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(_) => return None,
            }
        }
    }
}

/// The text in `picture`, waited for no longer than `left`. The recognition
/// cannot be interrupted, so it runs on a thread that is left behind when the
/// time is over, and gives `place` back when it ends.
fn recognise(
    engine: &Arc<dyn OcrEngine>,
    place: SemaphorePermit<'static>,
    picture: Vec<u8>,
    left: Duration,
) -> Result<String, Unread> {
    let (sender, answer) = mpsc::channel();
    let engine = Arc::clone(engine);
    std::thread::Builder::new()
        .name("nab-scan".to_string())
        .spawn(move || {
            // Conversions run with and without a tokio runtime around them.
            let words = futures::executor::block_on(engine.ocr_image(&picture));
            drop(place);
            let _ = sender.send(words);
        })
        .map_err(|e| Unread::Page(e.to_string()))?;
    let patience = left.min(SLOW);
    let mut read = answer.recv_timeout(patience);
    if matches!(read, Err(mpsc::RecvTimeoutError::Timeout)) && patience < left {
        tracing::info!(
            "macOS is preparing its text recognition, as for the first scanned PDF after nab \
             was installed; this can take two minutes"
        );
        read = answer.recv_timeout(left.saturating_sub(patience));
    }
    match read {
        Ok(Ok(page)) => Ok(page.text),
        Ok(Err(error)) => Err(Unread::Page(error.to_string())),
        Err(mpsc::RecvTimeoutError::Timeout) => Err(Unread::Time),
        Err(mpsc::RecvTimeoutError::Disconnected) => Err(Unread::Page(
            "the text recognition ended without a result".to_string(),
        )),
    }
}

/// Page numbers in rising order, as ranges: `pages 1-3, 5`.
#[derive(Default)]
struct PageList(Vec<(usize, usize)>);

impl PageList {
    fn add(&mut self, from: usize, to: usize) {
        match self.0.last_mut() {
            Some((_, last)) if *last + 1 == from => *last = to,
            _ => self.0.push((from, to)),
        }
    }

    fn is_one(&self) -> bool {
        matches!(self.0[..], [(from, to)] if from == to)
    }
}

impl std::fmt::Display for PageList {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.is_one() { "page" } else { "pages" })?;
        for (i, (from, to)) in self.0.iter().enumerate() {
            f.write_str(if i == 0 { " " } else { ", " })?;
            write!(f, "{from}")?;
            if from != to {
                write!(f, "-{to}")?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::ocr::{OcrError, OcrResult};
    use super::super::pdf_light::MAX_OUTPUT_CHARS;
    use super::*;

    /// Reads a stub's "picture", which is plain text, as that text. A picture
    /// that says `slow` keeps it busy, as macOS does while it prepares.
    struct Echo {
        available: bool,
        warning: Option<String>,
    }

    #[async_trait::async_trait]
    impl OcrEngine for Echo {
        fn name(&self) -> &'static str {
            "echo"
        }
        fn supported_languages(&self) -> &'static [&'static str] {
            &["*"]
        }
        fn is_available(&self) -> bool {
            self.available
        }
        fn warning(&self) -> Option<String> {
            self.warning.clone()
        }
        async fn ocr_image(&self, image_bytes: &[u8]) -> Result<OcrResult, OcrError> {
            let text = String::from_utf8_lossy(image_bytes).into_owned();
            if text.contains("slow") {
                std::thread::sleep(Duration::from_secs(20));
            } else if text.contains("late") {
                std::thread::sleep(SHORT + Duration::from_secs(1));
            }
            Ok(OcrResult {
                text,
                language: None,
                confidence: 1.0,
                regions: Vec::new(),
            })
        }
    }

    /// With a place of its own, so that tests do not wait for each other.
    fn reader(available: bool) -> Reader {
        Reader {
            engine: Arc::new(Echo {
                available,
                warning: None,
            }),
            place: Box::leak(Box::new(Semaphore::new(1))),
            prepared: AtomicBool::new(false),
        }
    }

    /// `pages` pages drawn by a `pdftoppm` that runs `script`, in which `$5` is
    /// the page number.
    #[cfg(unix)]
    fn scan(script: &str, pages: usize, layer: &[&str], limit: Duration) -> Scan {
        scan_with(&reader(true), script, pages, layer, limit, SHORT)
    }

    #[cfg(unix)]
    fn scan_with(
        reader: &Reader,
        script: &str,
        pages: usize,
        layer: &[&str],
        limit: Duration,
        preparation: Duration,
    ) -> Scan {
        let dir = tempfile::tempdir().unwrap();
        let stub = crate::test_stub::stub_program(dir.path().join("fake-pdftoppm"), script);
        let layer: Vec<String> = layer.iter().map(ToString::to_string).collect();
        read_within(
            b"%PDF-1.4",
            pages,
            &layer,
            stub.as_os_str(),
            reader,
            MAX_OUTPUT_CHARS,
            (limit, preparation),
        )
    }

    /// Never reached, also on a busy machine.
    const AMPLE: Duration = Duration::from_secs(120);

    /// Enough to draw the pages before the `slow` one on a busy machine.
    const SHORT: Duration = Duration::from_secs(6);

    /// SCAN.1
    #[cfg(unix)]
    #[test]
    fn pages_come_in_order_and_the_answer_says_they_were_recognised() {
        let scan = scan("echo words of $5", 3, &[], AMPLE);
        assert_eq!(
            scan.markdown.as_deref(),
            Some(
                "[PDF: 3 pages, scanned; text recognised from pictures of pages 1-3, \
                 so it may hold misreadings]\n\n\
                 [Page 1]\n\nwords of 1\n\n[Page 2]\n\nwords of 2\n\n[Page 3]\n\nwords of 3"
            )
        );
        assert!(scan.notices.is_empty(), "{:?}", scan.notices);
    }

    #[cfg(unix)]
    #[test]
    fn a_warning_of_the_recognition_reaches_the_reader() {
        let mut reader = reader(true);
        reader.engine = Arc::new(Echo {
            available: true,
            warning: Some("text is missing".to_string()),
        });
        let read = scan_with(&reader, "echo words of $5", 1, &[], AMPLE, SHORT);
        assert_eq!(read.notices, ["text is missing"]);
    }

    /// One page at a time, a bounded picture, and no file name to write it to.
    #[cfg(unix)]
    #[test]
    fn one_bounded_page_is_drawn_to_standard_output() {
        let scan = scan("echo \"$1 $2 $3 $4 $5 $6 $7 count $#\"", 1, &[], AMPLE);
        let text = scan.markdown.unwrap();
        assert!(
            text.contains("-png -scale-to 2000 -f 1 -l 1 count 8"),
            "{text}"
        );
    }

    /// SCAN.3
    #[cfg(unix)]
    #[test]
    fn the_time_limit_names_the_pages_that_were_read_and_those_that_were_not() {
        let script = "[ $5 = 3 ] && echo slow || echo words of $5";
        let scan = scan(script, 9, &[], SHORT);
        let text = scan.markdown.unwrap();
        assert!(text.contains("pictures of pages 1-2,"), "{text}");
        assert!(text.contains("words of 2"), "{text}");
        assert_eq!(
            scan.notices,
            ["pages 3-9 were not read: the time limit of 6 s was reached"]
        );
    }

    /// SCAN.3: a first picture that waits for macOS does not cost the pages
    /// their time.
    #[cfg(unix)]
    #[test]
    fn the_preparation_of_the_recognition_has_time_of_its_own() {
        let script = "[ $5 = 1 ] && echo late || echo words of $5";
        let scan = scan(script, 2, &[], SHORT);
        let text = scan.markdown.unwrap();
        assert!(text.contains("pictures of pages 1-2,"), "{text}");
        assert!(scan.notices.is_empty(), "{:?}", scan.notices);
    }

    /// SCAN.3: and when even that is not enough, the answer says what to do.
    #[cfg(unix)]
    #[test]
    fn a_preparation_that_does_not_end_says_to_fetch_again() {
        let scan = scan("echo slow", 2, &[], SHORT);
        assert!(scan.markdown.is_none());
        assert_eq!(scan.notices.len(), 1, "{:?}", scan.notices);
        let note = &scan.notices[0];
        assert!(note.contains("pages 1-2 were not read"), "{note}");
        assert!(note.contains("preparing"), "{note}");
        assert!(note.contains("fetch the PDF again"), "{note}");
    }

    /// Fetching again while macOS is busy waits for it, and starts nothing.
    #[cfg(unix)]
    #[test]
    fn a_second_scan_waits_for_the_first_and_adds_no_work() {
        let reader = reader(true);
        let busy = reader.place.try_acquire().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let drawn = dir.path().join("drawn");
        let script = format!("touch '{}'\necho words of $5", drawn.display());
        let moment = Duration::from_millis(50);
        let scan = scan_with(&reader, &script, 2, &[], moment, moment);
        assert!(!drawn.exists());
        assert!(
            scan.notices[0].contains("fetch the PDF again"),
            "{:?}",
            scan.notices
        );

        drop(busy);
        let scan = scan_with(&reader, &script, 2, &[], AMPLE, SHORT);
        assert!(scan.markdown.unwrap().contains("words of 2"));

        // A page was read, so there is no preparation to wait for any more.
        let _busy = reader.place.try_acquire().unwrap();
        let scan = scan_with(&reader, &script, 2, &[], moment, AMPLE);
        assert!(
            scan.notices[0].contains("the time limit"),
            "{:?}",
            scan.notices
        );
    }

    /// A page that was given up on is still being read.
    #[test]
    fn a_reading_that_was_left_behind_keeps_its_place() {
        let reader = reader(true);
        let place = reader.wait(Duration::ZERO).unwrap();
        let words = recognise(
            &reader.engine,
            place,
            b"slow".to_vec(),
            Duration::from_millis(20),
        );
        assert!(matches!(words, Err(Unread::Time)));
        assert!(reader.wait(Duration::ZERO).is_none());
    }

    /// Pages that fail one after the other do not get the time again each.
    #[test]
    fn the_preparation_is_paid_for_once() {
        let start = Instant::now();
        let mut clock = Clock {
            deadline: start,
            reserve: Duration::from_secs(6),
        };
        clock.waited(Duration::from_secs(5));
        clock.waited(Duration::from_secs(5));
        assert_eq!(clock.deadline, start + Duration::from_secs(6));
        assert!(clock.reserve.is_zero());
    }

    #[cfg(unix)]
    #[test]
    fn a_whole_text_is_read_to_the_last_page() {
        let dir = tempfile::tempdir().unwrap();
        let stub = crate::test_stub::stub_program(
            dir.path().join("fake-pdftoppm"),
            "head -c 30000 /dev/zero | tr '\\0' a",
        );
        let scan = read_within(
            b"%PDF-1.4",
            4,
            &[],
            stub.as_os_str(),
            &reader(true),
            super::super::pdf_light::WHOLE_TEXT,
            (AMPLE, SHORT),
        );
        let text = scan.markdown.unwrap();
        assert!(text.contains("[Page 4]"));
        assert!(text.len() > 120_000);
        assert!(scan.notices.is_empty(), "{:?}", scan.notices);
    }

    /// Reading more than the output holds would be thrown away.
    #[cfg(unix)]
    #[test]
    fn reading_stops_once_the_output_is_full() {
        let script = "head -c 30000 /dev/zero | tr '\\0' a";
        let scan = scan(script, 9, &[], AMPLE);
        assert!(scan.markdown.unwrap().contains("pictures of pages 1-2,"));
        assert_eq!(
            scan.notices,
            [
                "pages 3-9 were not read: the output limit was reached",
                &cut_note()
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_page_that_cannot_be_drawn_is_named_and_the_others_are_read() {
        let script = "[ $5 = 2 ] && exit 1\necho words of $5";
        let scan = scan(script, 3, &[], AMPLE);
        let text = scan.markdown.unwrap();
        assert!(text.contains("pictures of pages 1, 3,"), "{text}");
        assert!(text.contains("words of 3"), "{text}");
        assert_eq!(scan.notices.len(), 1);
        assert!(
            scan.notices[0].starts_with("page 2 was not read: pdftoppm exited"),
            "{:?}",
            scan.notices
        );
    }

    /// A page with a text layer keeps it, also behind the time limit.
    #[cfg(unix)]
    #[test]
    fn a_page_with_a_text_layer_keeps_it() {
        let script = "[ $5 = 3 ] && echo slow || echo words of $5";
        let layer = ["", "layer two", "", "layer four", ""];
        let scan = scan(script, 5, &layer, SHORT);
        let text = scan.markdown.unwrap();
        assert!(text.contains("pictures of page 1,"), "{text}");
        assert!(text.contains("[Page 2]\n\nlayer two"), "{text}");
        assert!(text.contains("[Page 4]\n\nlayer four"), "{text}");
        assert!(!text.contains("words of 2"), "{text}");
        assert_eq!(
            scan.notices,
            ["pages 3, 5 were not read: the time limit of 6 s was reached"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn pictures_without_text_give_no_document_and_say_so() {
        let scan = scan("echo", 2, &[], AMPLE);
        assert!(scan.markdown.is_none());
        assert_eq!(
            scan.notices,
            ["no text was recognised in the pictures of pages 1-2"]
        );
    }

    /// SCAN.5
    #[test]
    fn without_pdftoppm_the_notice_names_it() {
        let missing = OsStr::new("no-such-pdftoppm-binary");
        let scan = read_within(
            b"%PDF-1.4",
            2,
            &[],
            missing,
            &reader(true),
            MAX_OUTPUT_CHARS,
            (AMPLE, SHORT),
        );
        assert!(scan.markdown.is_none());
        assert_eq!(
            scan.notices,
            ["pages 1-2 were not read: pdftoppm is not installed (it comes with poppler)"]
        );
    }

    /// SCAN.5: nothing is started where nothing can read the picture.
    #[test]
    fn elsewhere_than_on_macos_the_notice_says_so() {
        let missing = OsStr::new("no-such-pdftoppm-binary");
        let scan = read_within(
            b"%PDF-1.4",
            2,
            &[],
            missing,
            &reader(false),
            MAX_OUTPUT_CHARS,
            (AMPLE, SHORT),
        );
        assert!(scan.markdown.is_none());
        assert_eq!(
            scan.notices,
            ["nab reads the text in pictures of pages on macOS only"]
        );
    }

    /// The real programs on a one-page scan. By hand: `cargo test --lib
    /// live_scan -- --ignored --nocapture`, with `NAB_SCAN_PDF=FILE` for
    /// another file.
    #[cfg(target_os = "macos")]
    #[ignore = "live: real pdftoppm and Apple Vision"]
    #[test]
    fn live_scan_is_read_by_the_converter() {
        let own = std::env::var_os("NAB_SCAN_PDF");
        let file = own.clone().unwrap_or_else(|| {
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/ocr/release-notes.pdf"
            )
            .into()
        });
        let started = std::time::Instant::now();
        let read = super::super::ContentRouter::new()
            .convert(&std::fs::read(file).unwrap(), "application/pdf")
            .unwrap();
        println!("{}\n--- {:?}", read.markdown, started.elapsed());
        if own.is_none() {
            assert!(read.markdown.contains("recognised from pictures of page 1"));
            assert!(
                read.markdown.to_lowercase().contains("release"),
                "{}",
                read.markdown
            );
        }
    }
}
