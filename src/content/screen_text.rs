//! The text a video shows, each new text once, at its time (MIK-11837).
//!
//! ffmpeg takes a picture of the video every few seconds, the text recognition
//! of web page pictures reads them, and only what was not shown before stays.
//! A picture without text is told by a sentence from the model built into macOS,
//! when it is another scene than the one described before (MIK-11838).
//! It runs beside the transcription and never holds it up for long.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result};
use futures::StreamExt as _;
use tokio::process::Command;

use super::ocr::describe::{BY_MACOS, Describer, Description};
use super::ocr::{OcrEngine, OcrRegion};

/// How long reading may go on once the transcript is ready. A 38-minute talk
/// takes about one minute in all; the first reading on a Mac also prepares the
/// recognition model, for up to two minutes.
pub(super) const GRACE: Duration = Duration::from_secs(180);
/// How long reading may take in all.
pub(super) const LIMIT: Duration = Duration::from_secs(600);

const MAX_FRAMES: u32 = 360;
/// 200 lines were used up halfway through a 38-minute talk.
const MAX_LINES: usize = 1000;
const MIN_STEP: u32 = 5;
/// From this step on, pictures are too far apart for a line to be seen twice.
const WIDE_STEP: u32 = 10;
/// Longer videos (in seconds) are read from their key frames alone, which come
/// every few seconds: decoding every picture takes over ten times as long.
const FULL_DECODE: u64 = 300;
/// Smaller print is misread more often than not (share of the picture height).
const MIN_LINE_HEIGHT: f32 = 0.02;
const READERS: usize = 4;
/// A picture is compared with another at this many points a side ...
const SIDE: usize = 32;
/// ... and shows another scene when their gray values (0 to 255) differ by this much
/// on average.
const OTHER_SCENE: usize = 25;
const MAX_SCENES: usize = 30;

/// New text on the screen, or a sentence about a scene, and the second it was first seen.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Shown {
    pub seconds: u32,
    pub what: What,
    pub lines: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum What {
    Text,
    Scene,
}

/// Everything read so far.
#[derive(Default)]
pub(super) struct Read {
    /// The lines of each picture.
    pub texts: Vec<Vec<String>>,
    pub scenes: Vec<Shown>,
    /// The second of the scene being described.
    pub describing: Option<u32>,
    /// Why no scene is described.
    pub no_scenes: Option<String>,
}

/// What was read so far: the lines of each picture, one picture each `step`
/// seconds. Kept outside the reading so that a stop at the deadline loses
/// nothing.
#[derive(Default)]
pub(super) struct Frames(Mutex<Read>);

impl Frames {
    fn read(&self) -> MutexGuard<'_, Read> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn take(&self) -> Read {
        std::mem::take(&mut self.read())
    }
}

/// Seconds between two pictures of a video of this many seconds.
pub(super) fn step(length: u64) -> u32 {
    let step = length.div_ceil(u64::from(MAX_FRAMES));
    u32::try_from(step).unwrap_or(u32::MAX).max(MIN_STEP)
}

/// Run `main` with `extra` beside it. `extra` may take `limit` in all and
/// `grace` after `main` is ready; `None` when it was stopped.
pub(super) async fn beside<T>(
    main: impl Future<Output = T>,
    extra: impl Future<Output = Result<()>>,
    grace: Duration,
    limit: Duration,
) -> (T, Option<Result<()>>) {
    let mut main = Box::pin(main);
    let mut extra = Box::pin(tokio::time::timeout(limit, extra));
    let mut ended = None;
    let ready = loop {
        tokio::select! {
            ready = &mut main => break ready,
            end = &mut extra, if ended.is_none() => ended = Some(end.ok()),
        }
    };
    let ended = match ended {
        Some(ended) => ended,
        None => tokio::time::timeout(grace, extra)
            .await
            .ok()
            .and_then(Result::ok),
    };
    (ready, ended)
}

/// Take the pictures of `video` into `dir`; empty when it has none.
///
/// `length` is that of the video in seconds.
pub(super) async fn take_frames(video: &Path, dir: &Path, length: u64) -> Result<Vec<PathBuf>> {
    let step = step(length);
    std::fs::create_dir_all(dir).context("create the directory for the pictures")?;
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-protocol_whitelist", "file", "-hwaccel", "auto"]);
    if length > FULL_DECODE {
        cmd.args(["-skip_frame", "nokey"]);
    }
    // `V` leaves out the cover picture of a sound file.
    let status = cmd
        .arg("-i")
        .arg(video)
        .args(["-map", "0:V:0", "-vf"])
        .arg(format!(
            "fps=1/{step}:start_time=0,scale=-2:'min(720,ih)':out_range=pc"
        ))
        .args(["-frames:v", &MAX_FRAMES.to_string(), "-q:v", "3"])
        .arg(dir.join("%04d.jpg"))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .status()
        .await
        .context("spawn ffmpeg")?;
    let mut frames: Vec<PathBuf> = std::fs::read_dir(dir)?
        .filter_map(|entry| Some(entry.ok()?.path()))
        .collect();
    frames.sort();
    if !status.success() {
        frames.clear();
    }
    Ok(frames)
}

/// Read the text of the pictures, in order, into `read`.
pub(super) async fn read_frames(
    pictures: Vec<PathBuf>,
    engine: &dyn OcrEngine,
    read: &Frames,
) -> Result<()> {
    let mut texts = futures::stream::iter(pictures)
        .map(|picture| async move {
            let bytes = tokio::fs::read(&picture).await?;
            anyhow::Ok(engine.ocr_image(&bytes).await?.regions)
        })
        .buffered(READERS);
    while let Some(regions) = texts.next().await {
        let lines = regions?.iter().filter_map(wanted_line).collect();
        read.read().texts.push(lines);
    }
    Ok(())
}

/// Say what each new scene shows, among the pictures of `dir` without text.
pub(super) async fn describe_scenes(
    pictures: &[PathBuf],
    dir: &Path,
    step: u32,
    read: &Frames,
) -> Result<()> {
    let has_text: Vec<bool> = read.read().texts.iter().map(|t| !t.is_empty()).collect();
    if has_text.iter().all(|has| *has) {
        return Ok(());
    }
    let describer = match Describer::start().await {
        Ok(describer) => describer.without_page_limit(),
        Err(why) => {
            read.read().no_scenes = Some(why);
            return Ok(());
        }
    };
    let small = Command::new("ffmpeg")
        .args(["-protocol_whitelist", "file", "-i"])
        .arg(dir.join("%04d.jpg"))
        .arg("-vf")
        .arg(format!("scale={SIDE}:{SIDE},format=gray"))
        .args(["-f", "rawvideo", "-"])
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .context("spawn ffmpeg")?
        .stdout;
    let (small, _) = small.as_chunks();
    if small.len() != pictures.len() {
        read.read().no_scenes = Some("ffmpeg could not read every picture".to_string());
        return Ok(());
    }
    for at in new_scenes(small, &has_text) {
        let seconds = u32::try_from(at).unwrap_or(u32::MAX).saturating_mul(step);
        read.read().describing = Some(seconds);
        let picture = tokio::fs::read(&pictures[at]).await?;
        if let Description::Words(words) = describer.describe(&picture).await
            && let Some(sentence) = words.strip_suffix(BY_MACOS)
        {
            read.read().scenes.push(Shown {
                seconds,
                what: What::Scene,
                lines: vec![sentence.to_string()],
            });
        }
    }
    read.read().describing = None;
    Ok(())
}

/// The pictures without text that differ from every one chosen before, so that a talk
/// between two people gives two scenes; at most [`MAX_SCENES`], spread evenly.
fn new_scenes(small: &[[u8; SIDE * SIDE]], has_text: &[bool]) -> Vec<usize> {
    let mut chosen: Vec<usize> = Vec::new();
    for (at, (picture, has_text)) in small.iter().zip(has_text).enumerate() {
        let new = chosen.iter().all(|earlier| {
            let difference: usize = picture
                .iter()
                .zip(&small[*earlier])
                .map(|(a, b)| usize::from(a.abs_diff(*b)))
                .sum();
            difference >= OTHER_SCENE * picture.len()
        });
        if new && !has_text {
            chosen.push(at);
        }
    }
    let all = chosen.len();
    if all > MAX_SCENES {
        chosen = (0..MAX_SCENES)
            .map(|n| chosen[n * all / MAX_SCENES])
            .collect();
    }
    chosen
}

/// The line, unless it is small print or a stray sign.
fn wanted_line(region: &OcrRegion) -> Option<String> {
    let text = region.text.trim();
    let signs = text.chars().filter(|c| c.is_alphanumeric()).take(2).count();
    (region.bounding_box[3] >= MIN_LINE_HEIGHT && signs == 2).then(|| text.to_string())
}

/// What each picture shows that no earlier one did, and the second at which
/// the line limit was reached, if it was.
///
/// With narrow steps a line has to be there in two pictures in a row, which
/// drops half-finished animations and misreadings; the last picture has no
/// next one, and with wide steps a short slide would be lost.
pub(super) fn new_text(frames: &[Vec<String>], step: u32) -> (Vec<Shown>, Option<u32>) {
    let mut said: Vec<&str> = Vec::new();
    let mut shown = Vec::new();
    for ((seconds, lines), at) in (0..).step_by(step as usize).zip(frames).zip(1..) {
        let next = frames.get(at).filter(|_| step < WIDE_STEP);
        let mut fresh = Vec::new();
        for line in lines {
            let stays = next.is_none_or(|next| next.iter().any(|other| same_text(line, other)));
            if !stays || said.iter().any(|old| same_text(line, old)) {
                continue;
            }
            if said.len() == MAX_LINES {
                push_shown(&mut shown, seconds, fresh);
                return (shown, Some(seconds));
            }
            said.push(line);
            fresh.push(line.clone());
        }
        push_shown(&mut shown, seconds, fresh);
    }
    (shown, None)
}

fn push_shown(shown: &mut Vec<Shown>, seconds: u32, lines: Vec<String>) {
    if !lines.is_empty() {
        shown.push(Shown {
            seconds,
            what: What::Text,
            lines,
        });
    }
}

/// Whether two readings are the same line: at least four fifths of the signs
/// agree, and every number does ("Revenue 2025" is not "Revenue 2024").
fn same_text(a: &str, b: &str) -> bool {
    let numbers = |text: &str| -> Vec<String> {
        text.split(|c: char| !c.is_numeric())
            .filter(|part| !part.is_empty())
            .map(String::from)
            .collect()
    };
    let signs = |text: &str| text.to_lowercase().chars().collect::<Vec<_>>();
    let (left, right) = (signs(a), signs(b));
    let longest = left.len().max(right.len());
    numbers(a) == numbers(b) && 5 * edits(&left, &right) <= longest
}

/// Signs to change, add or drop to get from one text to the other.
fn edits(a: &[char], b: &[char]) -> usize {
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, x) in a.iter().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, y) in b.iter().enumerate() {
            let change = diagonal + usize::from(x != y);
            diagonal = row[j + 1];
            row[j + 1] = change.min(row[j] + 1).min(diagonal + 1);
        }
    }
    row[b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frames(texts: &[&[&str]]) -> Vec<Vec<String>> {
        texts
            .iter()
            .map(|lines| lines.iter().map(ToString::to_string).collect())
            .collect()
    }

    fn shown(seconds: u32, lines: &[&str]) -> Shown {
        Shown {
            seconds,
            what: What::Text,
            lines: lines.iter().map(ToString::to_string).collect(),
        }
    }

    /// AC.1: slides A, B, C and A again, 15 seconds each; B differs from A in
    /// one number only.
    #[test]
    fn each_slide_is_said_once_at_its_time() {
        let (a, b, c) = (
            &["Revenue 2024: 12 M"][..],
            &["Revenue 2025: 14 M"][..],
            &["Thank you"][..],
        );
        let read = frames(&[a, a, a, b, b, b, c, c, c, a, a, a]);
        assert_eq!(
            new_text(&read, 5),
            (vec![shown(0, a), shown(15, b), shown(30, c)], None)
        );
    }

    #[test]
    fn misreadings_and_half_drawn_lines_are_dropped() {
        let read = frames(&[
            &["Quarterly results"],
            &["Quarterly resu1ts of", "Quarterly results"],
            &["Quarterly resuits", "Next st"],
            &["Quarterly results", "Next steps for us"],
            &["Quarterly results", "Next steps for us"],
        ]);
        assert_eq!(
            new_text(&read, 5).0,
            [
                shown(0, &["Quarterly results"]),
                shown(15, &["Next steps for us"])
            ]
        );
    }

    #[test]
    fn one_picture_is_enough_at_the_end_and_with_wide_steps() {
        let read = frames(&[&["First slide"], &["Second one"], &["The end"]]);
        assert_eq!(new_text(&read, 5).0, [shown(10, &["The end"])]);
        assert_eq!(
            new_text(&read, 10).0,
            [
                shown(0, &["First slide"]),
                shown(10, &["Second one"]),
                shown(20, &["The end"])
            ]
        );
    }

    /// AC.4: the output is capped, and says where it stopped.
    #[test]
    fn the_line_limit_stops_the_reading() {
        let read: Vec<Vec<String>> = (0..1100).map(|n| vec![format!("Entry {n}")]).collect();
        let (shown, until) = new_text(&read, 10);
        assert_eq!((shown.len(), until), (MAX_LINES, Some(10_000)));
        let (_, until) = new_text(&read[..MAX_LINES], 10);
        assert_eq!(until, None, "exactly the limit is not cut");
    }

    #[test]
    fn small_print_and_stray_signs_do_not_count() {
        let region = |text: &str, height| OcrRegion {
            text: text.to_string(),
            bounding_box: [0.0, 0.0, 0.5, height],
            confidence: 1.0,
        };
        assert_eq!(
            wanted_line(&region(" Agenda ", 0.02)).as_deref(),
            Some("Agenda")
        );
        assert_eq!(wanted_line(&region("Agenda", 0.019)), None);
        assert_eq!(wanted_line(&region("• 1", 0.1)), None);
    }

    #[test]
    fn pictures_are_spread_over_the_whole_video() {
        for (length, wanted) in [
            (0, 5),
            (60, 5),
            (1800, 5),
            (2292, 7),
            (3600, 10),
            (36_000, 100),
        ] {
            assert_eq!(step(length), wanted, "{length}");
        }
    }

    #[test]
    fn another_number_is_another_line_in_every_script() {
        assert!(same_text("Revenue 2025 in euros", "Revenue 2025 ln euros"));
        assert!(!same_text("Revenue 2025 in euros", "Revenue 2024 in euros"));
        assert!(!same_text("الإيرادات ٢٠٢٥ باليورو", "الإيرادات ٢٠٢٤ باليورو"));
    }

    #[test]
    fn a_scene_is_described_once_and_never_for_a_slide() {
        let (day, dusk, night) = ([200; 1024], [180; 1024], [20; 1024]);
        let pictures = [day, dusk, night, night, day, night, day];
        // Dusk is too like day; the fifth picture is a slide; the last two were there before.
        let slide = [false, false, false, false, true, false, false];
        assert_eq!(new_scenes(&pictures, &slide), [0, 2]);
    }

    #[test]
    fn many_scenes_are_thinned_out_evenly() {
        // Any two of these patterns differ in half of their points.
        let pictures: Vec<[u8; 1024]> = (0..60_usize)
            .map(|scene| {
                std::array::from_fn(|point| 200 * u8::from((point & scene).count_ones() % 2 == 1))
            })
            .collect();
        let chosen = new_scenes(&pictures, &[false; 60]);
        assert_eq!(chosen.len(), MAX_SCENES);
        assert_eq!((chosen[0], chosen[1], chosen[29]), (0, 2, 58));
    }

    /// The transcript waits `grace` for the pictures, not longer.
    #[tokio::test(start_paused = true)]
    async fn a_stalled_reading_ends_after_the_grace_time() {
        let started = tokio::time::Instant::now();
        let transcript = async {
            tokio::time::sleep(Duration::from_secs(30)).await;
            "words"
        };
        let (ready, ended) = beside(transcript, std::future::pending(), GRACE, LIMIT).await;
        assert_eq!(ready, "words");
        assert!(ended.is_none());
        assert_eq!(started.elapsed(), Duration::from_secs(30) + GRACE);
    }

    #[tokio::test(start_paused = true)]
    async fn a_finished_reading_adds_no_wait() {
        let started = tokio::time::Instant::now();
        let transcript = tokio::time::sleep(Duration::from_secs(30));
        let ((), ended) = beside(transcript, async { Ok(()) }, GRACE, LIMIT).await;
        assert!(ended.is_some_and(|end| end.is_ok()));
        assert_eq!(started.elapsed().as_secs(), 30);
    }
}
