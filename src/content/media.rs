// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Media URL detection and transcription for `nab fetch`.
//!
//! When `nab fetch` encounters a URL that resolves to audio or video content,
//! this module extracts the audio via `yt-dlp` and transcribes it via the
//! analyze pipeline (`FluidAudio` on macOS arm64, `sherpa-onnx` or `whisper-rs`
//! fallback elsewhere).
//!
//! The output is LLM-friendly markdown with a metadata header and
//! timestamped transcript segments.
//!
//! # Example
//!
//! ```rust,no_run
//! use nab::content::media::is_media_url;
//!
//! assert!(is_media_url("https://www.youtube.com/watch?v=abc123"));
//! assert!(!is_media_url("https://example.com/article"));
//! ```

use std::fmt::Write as _;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::process::Command;
use tracing::{info, warn};

use super::ocr::fetch_integration::Pictures;
use super::ocr::{OcrEngine, thorough_engine};
use super::screen_text::{self, Frames, Shown, What};
use crate::analyze::{AnalysisError, TranscribeOptions, TranscriptionResult, default_backend};
use crate::http_client::{AcceleratedClient, SafeFetchConfig};

// ─── URL detection ─────────────────────────────────────────────────────────────

/// Hostnames that host audio or video content requiring extraction + transcription.
const MEDIA_HOSTS: &[&str] = &[
    "youtube.com",
    "youtu.be",
    "vimeo.com",
    "soundcloud.com",
    "spotify.com",
    "podcasts.apple.com",
    "anchor.fm",
    "overcast.fm",
    "twitch.tv",
    "dailymotion.com",
    "rumble.com",
    "bitchute.com",
    // Podcast hosting platforms: their episode pages are player shells.
    "buzzsprout.com",
    "libsyn.com",
    "simplecast.com",
    "transistor.fm",
    "captivate.fm",
    "podbean.com",
    "megaphone.fm",
    "art19.com",
    "redcircle.com",
    "fireside.fm",
    "pinecast.com",
];

/// File extensions (before the query string) that indicate a direct media file.
const MEDIA_EXTENSIONS: &[&str] = &[
    ".mp3", ".mp4", ".m4a", ".m4b", ".oga", ".wav", ".ogg", ".flac", ".webm", ".opus", ".aac",
    ".wma", ".avi", ".mkv", ".mov", ".m4v", ".ogv",
];

/// Whether a `Content-Type` names a recording. A playlist (`audio/x-mpegurl`)
/// is a text list of addresses, not one. Ogg has its older name too, which
/// Wikimedia sends.
#[must_use]
pub fn is_media_type(content_type: &str) -> bool {
    let kind = content_type.split(';').next().unwrap_or_default();
    let kind = kind.trim().to_ascii_lowercase();
    kind == "application/ogg"
        || (kind.starts_with("audio/") || kind.starts_with("video/")) && !kind.contains("mpegurl")
}

/// Returns `true` when `url` points to audio or video content that `nab fetch`
/// should transcribe rather than render as HTML.
///
/// Matches on:
/// - Known video/audio hosting platforms: the URL's parsed host is one of them
///   or a subdomain of one (never a mention in the path or query).
/// - Direct media file extensions in the URL path (before the query string).
///
/// A `YouTube` page that lists videos is not one recording (see `video_list`).
///
/// # Examples
///
/// ```rust
/// use nab::content::media::is_media_url;
///
/// assert!(is_media_url("https://www.youtube.com/watch?v=abc"));
/// assert!(is_media_url("https://example.com/audio.mp3?token=xyz"));
/// assert!(!is_media_url("https://example.com/article.html"));
/// ```
#[must_use]
pub fn is_media_url(url: &str) -> bool {
    if on_media_host(url) {
        return super::video_list::video_list_address(url).is_none();
    }
    let lower = url.to_lowercase();
    let path_part = lower.split('?').next().unwrap_or(&lower);
    MEDIA_EXTENSIONS.iter().any(|ext| path_part.ends_with(ext))
}

/// Whether the host of `url` (scheme optional) is a [`MEDIA_HOSTS`] entry or
/// a subdomain of one.
fn on_media_host(url: &str) -> bool {
    // A scheme is a `://` before any path, query or fragment character.
    let has_scheme = url
        .find("://")
        .is_some_and(|i| !url[..i].contains(['/', '?', '#']));
    let with_scheme = if has_scheme {
        url.to_owned()
    } else {
        format!("https://{url}")
    };
    url::Url::parse(&with_scheme)
        .ok()
        .and_then(|u| u.host_str().map(str::to_owned))
        .is_some_and(|host| {
            MEDIA_HOSTS
                .iter()
                .any(|h| host == *h || host.strip_suffix(h).is_some_and(|p| p.ends_with('.')))
        })
}

// ─── Metadata ──────────────────────────────────────────────────────────────────

/// Metadata extracted from a media URL before transcription.
#[derive(Debug, Clone)]
pub struct MediaMetadata {
    /// Media title as reported by yt-dlp (e.g., video title, podcast episode name).
    pub title: Option<String>,
    /// Channel or artist name.
    pub uploader: Option<String>,
    /// Duration in `H:MM:SS` or `M:SS` format.
    pub duration_string: Option<String>,
    /// The original URL that was fetched.
    pub url: String,
}

// ─── Result ────────────────────────────────────────────────────────────────────

/// The output of [`fetch_media_as_markdown`].
pub struct MediaFetchResult {
    /// LLM-ready markdown with metadata header and timestamped segments.
    pub markdown: String,
    /// Metadata extracted from the media source before transcription.
    pub metadata: MediaMetadata,
    /// Raw transcription result including all segments, `RTFx`, model info, etc.
    pub transcription: TranscriptionResult,
    /// Set when speaker separation was asked for but could not run, so the
    /// transcript has no speaker labels; says why.
    pub diarization_note: Option<String>,
}

// ─── Public API ────────────────────────────────────────────────────────────────

/// Extract audio from `url` via `yt-dlp`, transcribe it, and return markdown.
///
/// # Arguments
///
/// * `url` — Any URL accepted by `yt-dlp` (`YouTube`, `SoundCloud`, `Vimeo`, direct
///   `.mp3`/`.mp4`/etc. links, podcast RSS episodes, …).
/// * `language` — Optional BCP-47 language hint (e.g. `"fi"`, `"en-US"`).
///   Pass `None` to let the model auto-detect the language.
/// * `diarize` — When `true`, also run speaker diarization and annotate each
///   segment with a speaker label (requires `FluidAudio` diarizer).
/// * `pictures`: with [`Pictures::All`] the transcript also holds the text a
///   video shows, each new text once, at its time. macOS only; elsewhere the
///   transcript says that the text was not read.
///
/// # Errors
///
/// Returns an error when:
/// - `yt-dlp` is not installed or cannot extract audio from the URL.
/// - `ffmpeg` is not installed or conversion to 16 kHz mono `WAV` fails.
/// - No ASR backend is available (run `nab models fetch fluidaudio` first).
/// - The ASR backend's `transcribe` call fails.
///
/// # Apple Podcasts
///
/// `podcasts.apple.com` episode URLs (`...?i=<episode id>`) have no yt-dlp
/// extractor. nab asks the iTunes lookup API for the episode (first by its own
/// id, then in the show's newest 200), takes the `episodeUrl` audio enclosure,
/// and downloads it itself through the SSRF-checked fetch (private addresses
/// refused, redirects validated, 256 MiB cap). Only self-contained audio (MP3,
/// AAC, MP4/M4A, Ogg, WAV, FLAC, detected from the file's first bytes) is
/// converted; playlists and anything else are refused. It also fails for a show
/// page without `?i=`, an episode the lookup does not list, or a lookup answer
/// over 2 MiB.
pub async fn fetch_media_as_markdown(
    url: &str,
    language: Option<&str>,
    diarize: bool,
    pictures: Pictures,
) -> Result<MediaFetchResult> {
    // yt-dlp has no Apple Podcasts extractor; the iTunes lookup gives the audio URL.
    let apple = resolve_apple_episode(url).await?;

    let temp_dir = tempfile::tempdir().context("create temp dir")?;
    let wav_path = temp_dir.path().join(WAV_NAME);

    let mut downloaded = None;
    // The length of a video that has no sound.
    let mut silent = None;
    let metadata = if let Some(ep) = apple {
        // yt-dlp never sees the enclosure URL: nab downloads it itself.
        let raw = temp_dir.path().join("audio_raw.bin");
        let format = download_apple_audio(&ep.audio_url, &raw).await?;
        convert_to_wav(&raw, &wav_path, Some(format)).await?;
        MediaMetadata {
            title: Some(ep.title),
            uploader: ep.uploader,
            duration_string: None,
            url: url.to_owned(),
        }
    } else {
        let (mut m, file, length) = download_audio(url, &wav_path)
            .await
            .context("audio download via yt-dlp/ffmpeg")?;
        url.clone_into(&mut m.url);
        downloaded = Some(file);
        silent = length;
        m
    };
    let recording = Recording {
        metadata,
        downloaded,
        pictures_url: Some(url.to_owned()),
        silent,
    };
    transcribe_recording(recording, temp_dir.path(), language, diarize, pictures).await
}

/// [`fetch_media_as_markdown`] for a recording that is already downloaded from
/// `url`: nothing here opens a connection.
///
/// # Errors
///
/// As [`fetch_media_as_markdown`], and when `body` is not a self-contained
/// audio or video file of a known kind.
#[doc(hidden)]
pub async fn recording_as_markdown(
    body: &[u8],
    url: &str,
    language: Option<&str>,
    diarize: bool,
    pictures: Pictures,
) -> Result<MediaFetchResult> {
    let format = sniff_audio_format(body)?;
    let temp_dir = tempfile::tempdir().context("create temp dir")?;
    let raw = temp_dir.path().join("recording.bin");
    tokio::fs::write(&raw, body)
        .await
        .context("write the recording")?;
    let silent = silent_length(&raw).await;
    if silent.is_none() {
        convert_to_wav(&raw, &temp_dir.path().join(WAV_NAME), Some(format)).await?;
    }
    let recording = Recording {
        metadata: MediaMetadata {
            title: None,
            uploader: None,
            duration_string: None,
            url: url.to_owned(),
        },
        downloaded: Some(raw),
        pictures_url: None,
        silent,
    };
    transcribe_recording(recording, temp_dir.path(), language, diarize, pictures).await
}

/// The sound of a recording, as [`convert_to_wav`] leaves it in the work folder.
const WAV_NAME: &str = "audio.wav";

/// A recording on disk, ready to transcribe.
struct Recording {
    metadata: MediaMetadata,
    /// The file as downloaded, when it may hold pictures.
    downloaded: Option<PathBuf>,
    /// Where yt-dlp may get the pictures when `downloaded` holds none; `None`
    /// keeps it out.
    pictures_url: Option<String>,
    /// The length of a video that has no sound.
    silent: Option<u64>,
}

/// Transcribe the [`WAV_NAME`] in `dir`, and read the pictures when asked to.
async fn transcribe_recording(
    recording: Recording,
    dir: &Path,
    language: Option<&str>,
    diarize: bool,
    pictures: Pictures,
) -> Result<MediaFetchResult> {
    let Recording {
        mut metadata,
        downloaded,
        pictures_url,
        silent,
    } = recording;
    if let Some(length) = silent.filter(|length| *length > 0) {
        metadata.duration_string.get_or_insert_with(|| {
            format_seconds(f64::from(u32::try_from(length).unwrap_or(u32::MAX)))
        });
    }
    let url = metadata.url.as_str();
    let wav_path = dir.join(WAV_NAME);

    let backend = default_backend();
    if silent.is_none() && !backend.is_available() {
        anyhow::bail!(
            "No ASR backend available. Run `nab models fetch fluidaudio` first \
             (macOS Apple Silicon) or `nab models fetch sherpa-onnx` (all platforms)."
        );
    }

    let transcribe = async {
        if silent.is_some() {
            return Ok((no_speech(), None));
        }
        info!(url, backend = backend.name(), "transcribing media");
        transcribe_with_degrade(diarize, |diarize| {
            let opts = TranscribeOptions {
                language: language.map(String::from),
                word_timestamps: true,
                diarize,
                ..Default::default()
            };
            backend.transcribe(&wav_path, opts)
        })
        .await
    };
    let (transcribed, mut screen) = match downloaded.filter(|_| pictures == Pictures::All) {
        Some(file) => {
            // The sound is as long as the video, and always known here.
            let (length, grace) = if let Some(length) = silent {
                (length, screen_text::LIMIT)
            } else {
                let bytes = std::fs::metadata(&wav_path).context("read WAV")?.len();
                (bytes / WAV_BYTES_PER_SECOND, screen_text::GRACE)
            };
            with_screen_text(
                transcribe,
                pictures_url.as_deref(),
                &file,
                length,
                grace,
                dir,
            )
            .await
        }
        None => (transcribe.await, ScreenText::default()),
    };
    let (result, diarization_note) = match transcribed {
        // What the video shows is worth having without its words.
        Err(error) if !screen.shown.is_empty() => {
            screen.add_note(format!("Speech not transcribed: {error:#}"));
            (no_speech(), None)
        }
        transcribed => transcribed?,
    };
    if result.segments.is_empty() && screen.shown.is_empty() {
        anyhow::ensure!(
            pictures != Pictures::All,
            "no speech, and nothing read from the pictures"
        );
        screen.add_note(NO_SPEECH_HINT.to_string());
    }

    let markdown = transcript_markdown(&metadata, &result, &screen);

    Ok(MediaFetchResult {
        markdown,
        metadata,
        transcription: result,
        diarization_note,
    })
}

const NO_SPEECH_HINT: &str =
    "No speech found. For a video, `--pictures` tells what it shows (macOS).";

/// The transcript of a video without speech.
fn no_speech() -> TranscriptionResult {
    TranscriptionResult {
        segments: Vec::new(),
        language: String::new(),
        duration_seconds: 0.0,
        model: String::new(),
        backend: String::new(),
        rtfx: 0.0,
        processing_time_seconds: 0.0,
        speakers: None,
        footnotes: None,
        active_reading: None,
    }
}

/// What a video shows, for the transcript.
#[derive(Default)]
struct ScreenText {
    shown: Vec<Shown>,
    /// Why some or all of it is missing.
    note: Option<String>,
}

impl ScreenText {
    fn add_note(&mut self, note: String) {
        self.note = Some(match self.note.take() {
            Some(earlier) => format!("{earlier}; {note}"),
            None => note,
        });
    }
}

/// Run `transcribe` and read what the screen shows beside it, for at most `grace`
/// after the transcript is ready.
async fn with_screen_text<T>(
    transcribe: impl Future<Output = T>,
    url: Option<&str>,
    downloaded: &Path,
    length: u64,
    grace: Duration,
    dir: &Path,
) -> (T, ScreenText) {
    let engine = thorough_engine();
    if !engine.is_available() {
        let note = "Text on screen not read: this needs macOS".to_string();
        return (
            transcribe.await,
            ScreenText {
                shown: Vec::new(),
                note: Some(note),
            },
        );
    }
    let frames = Frames::default();
    let reading = read_screen(url, downloaded, length, dir, engine.as_ref(), &frames);
    let (transcribed, ended) =
        screen_text::beside(transcribe, reading, grace, screen_text::LIMIT).await;

    let screen_text::Read {
        texts: read,
        cards,
        scenes,
        describing,
        no_scenes,
    } = frames.take();
    let step = screen_text::step(length);
    let (mut shown, full_at) = screen_text::new_text(&read, &cards, step);
    shown.extend(scenes);
    shown.sort_by_key(|shown| shown.seconds);
    let end = u32::try_from(read.len())
        .unwrap_or(u32::MAX)
        .saturating_mul(step);
    let until = |seconds: u32, why: &str| {
        format!(
            "Text on screen read up to {}: {why}",
            format_seconds(f64::from(seconds))
        )
    };
    let note = match (full_at, ended) {
        (Some(seconds), _) => Some(until(seconds, "line limit")),
        (None, Some(Ok(()))) => None,
        // A link to sound only (a podcast, a song) shows nothing.
        (None, Some(Err(error))) if format!("{error:#}").contains("format is not available") => {
            None
        }
        (None, Some(Err(error))) if read.is_empty() => {
            Some(format!("Text on screen not read: {error:#}"))
        }
        (None, Some(Err(error))) => Some(until(end, &format!("{error:#}"))),
        (None, None) if read.is_empty() => Some("Text on screen not read: time limit".to_string()),
        (None, None) if describing.is_some() => {
            let at = format_seconds(f64::from(describing.unwrap_or_default()));
            Some(format!("Scenes described up to {at}: time limit"))
        }
        (None, None) => Some(until(end, "time limit")),
    };
    let mut screen = ScreenText { shown, note };
    if let Some(why) = no_scenes {
        screen.add_note(format!("Scenes not described: {why}"));
    }
    if let Some(warning) = engine.warning() {
        screen.add_note(format!("Text on screen: {warning}"));
    }
    (transcribed, screen)
}

/// Read the text a video shows into `read`: from the file the sound came in
/// when that holds the video, else from a download of the pictures alone, for
/// which yt-dlp gets `url`. Without a `url`, a file without pictures shows nothing.
async fn read_screen(
    url: Option<&str>,
    downloaded: &Path,
    length: u64,
    dir: &Path,
    engine: &dyn OcrEngine,
    read: &Frames,
) -> Result<()> {
    let mut frames = dir.join("frames");
    let mut pictures = screen_text::take_frames(downloaded, &frames, length).await?;
    if pictures.is_empty() {
        let Some(url) = url else {
            return Ok(());
        };
        let video_dir = dir.join("video");
        std::fs::create_dir(&video_dir).context("create the directory for the video")?;
        let (_, video) = tokio::select! {
            video = ytdlp_download(url, &video_dir, picture_args) => video?,
            () = grows_past(&video_dir, MAX_VIDEO_BYTES) => {
                anyhow::bail!("the video is larger than {} MB", MAX_VIDEO_BYTES / 1_000_000)
            }
        };
        frames = dir.join("video-frames");
        pictures = screen_text::take_frames(&video, &frames, length).await?;
        anyhow::ensure!(!pictures.is_empty(), "ffmpeg found no picture in the video");
    }
    screen_text::read_frames(pictures.clone(), engine, read).await?;
    screen_text::describe_scenes(&pictures, &frames, screen_text::step(length), read).await
}

/// Most a download of a video's pictures may take on the disk.
const MAX_VIDEO_BYTES: u64 = 500_000_000;

/// Ends once the files under `dir` hold more than `limit` bytes: a streamed
/// video names no size beforehand, so `--max-filesize` cannot see it.
async fn grows_past(dir: &Path, limit: u64) {
    fn size(dir: &Path) -> u64 {
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| match entry.metadata() {
                Ok(meta) if meta.is_dir() => size(&entry.path()),
                Ok(meta) => meta.len(),
                Err(_) => 0,
            })
            .sum()
    }
    while size(dir) <= limit {
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// Run `run(diarize)`; when speaker separation fails, run it once more
/// without it and return a note saying why the transcript has no speakers.
/// Any other failure is returned as it is.
async fn transcribe_with_degrade<F, Fut>(
    diarize: bool,
    mut run: F,
) -> Result<(TranscriptionResult, Option<String>)>
where
    F: FnMut(bool) -> Fut,
    Fut: std::future::Future<Output = crate::analyze::Result<TranscriptionResult>>,
{
    match run(diarize).await {
        Ok(result) => Ok((result, None)),
        Err(AnalysisError::Diarization(why)) if diarize => {
            let result = run(false).await.context("transcription failed")?;
            let note = format!(
                "speaker separation was not available ({why}); the transcript has no speaker labels"
            );
            Ok((result, Some(note)))
        }
        Err(e) => Err(anyhow::Error::new(e).context("transcription failed")),
    }
}

// ─── Internals ─────────────────────────────────────────────────────────────────

/// Largest ID3 tag the sniffer skips (bytes).
const MAX_ID3_BYTES: usize = 16 * 1024 * 1024;

/// ffmpeg demuxer name for a self-contained audio file, read from its first
/// bytes. Playlists (HLS, concat) and anything unknown are refused, because
/// their demuxers can open other files or URLs.
fn sniff_audio_format(head: &[u8]) -> Result<&'static str> {
    // An ID3 tag can precede MP3 or ADTS AAC frames: skip it (bounded), sniff the frame.
    if let [b'I', b'D', b'3', _, _, flags, s0, s1, s2, s3, ..] = head {
        let size = [s0, s1, s2, s3]
            .iter()
            .fold(0_usize, |acc, b| (acc << 7) | usize::from(**b & 0x7F));
        let footer = if flags & 0x10 != 0 { 10 } else { 0 };
        let tag_len = 10 + size + footer;
        if tag_len <= MAX_ID3_BYTES
            && let Some([0xFF, b1, ..]) = head.get(tag_len..)
            && b1 & 0xF6 == 0xF0
        {
            return Ok("aac");
        }
        return Ok("mp3");
    }
    let format = match head {
        [0xFF, b1, ..] if b1 & 0xF6 == 0xF0 => "aac",
        [0xFF, b1, ..] if b1 & 0xE0 == 0xE0 => "mp3",
        [_, _, _, _, b'f', b't', b'y', b'p', ..] => "mov",
        [b'O', b'g', b'g', b'S', ..] => "ogg",
        [
            b'R',
            b'I',
            b'F',
            b'F',
            _,
            _,
            _,
            _,
            b'W',
            b'A',
            b'V',
            b'E',
            ..,
        ] => "wav",
        [b'f', b'L', b'a', b'C', ..] => "flac",
        [0x1A, 0x45, 0xDF, 0xA3, ..] => "matroska",
        _ => anyhow::bail!(
            "not a plain recording \
             (MP3, AAC, MP4/M4A, Ogg, WAV, FLAC or WebM/MKV); refusing to convert it"
        ),
    };
    Ok(format)
}

/// Longest audio nab converts, in seconds.
const MAX_AUDIO_SECONDS: u64 = 4 * 60 * 60;
/// Size of 16 kHz mono 16-bit PCM for [`MAX_AUDIO_SECONDS`]; a WAV this big
/// means ffmpeg stopped at the duration cap.
const MAX_WAV_BYTES: u64 = MAX_AUDIO_SECONDS * WAV_BYTES_PER_SECOND;

/// One second of what [`convert_to_wav`] writes: 16 kHz, one channel, 16 bits.
const WAV_BYTES_PER_SECOND: u64 = 32_000;

/// Convert an audio file to 16 kHz mono WAV via ffmpeg. `format` forces the
/// demuxer; local files only, so a container cannot pull in other protocols.
/// Output is capped at [`MAX_AUDIO_SECONDS`] and a little over [`MAX_WAV_BYTES`].
async fn convert_to_wav(input: &Path, output: &Path, format: Option<&str>) -> Result<()> {
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-protocol_whitelist", "file"]);
    if let Some(format) = format {
        cmd.args(["-f", format]);
    }
    let status = cmd
        .args([
            "-i",
            input.to_str().context("non-UTF-8 input path")?,
            "-ar",
            "16000",
            "-ac",
            "1",
            "-c:a",
            "pcm_s16le",
            "-t",
            &MAX_AUDIO_SECONDS.to_string(),
            "-fs",
            &(MAX_WAV_BYTES + 1024 * 1024).to_string(),
            output.to_str().context("non-UTF-8 output path")?,
            "-y",
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await
        .context("spawn ffmpeg")?;

    if !status.success() {
        return Err(anyhow::anyhow!("ffmpeg conversion failed: {status}"));
    }
    let len = std::fs::metadata(output)
        .context("read converted WAV")?
        .len();
    anyhow::ensure!(
        !hit_audio_cap(len),
        "the audio is longer than {} hours; refusing to transcribe a partial file",
        MAX_AUDIO_SECONDS / 3600
    );
    Ok(())
}

fn hit_audio_cap(wav_len: u64) -> bool {
    wav_len >= MAX_WAV_BYTES
}

// ─── yt-dlp attempt policy (MIK-11314) ─────────────────────────────────────────

/// What a failed yt-dlp run's stderr says about the cause.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FailureKind {
    /// Login, age or bot check: cookies from the user's browser may help.
    NeedsLogin,
    /// The binary reports itself outdated: a fresh one via `uvx` may help.
    Outdated,
    Other,
}

/// A failed yt-dlp run: either it never started or it exited non-zero.
#[derive(Debug, Clone)]
struct YtdlpFailure {
    launch: Launch,
    program: &'static str,
    stderr: String,
}

/// How the yt-dlp process came to fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Launch {
    /// It ran and exited non-zero.
    Ran,
    /// The executable does not exist.
    Missing,
    /// The executable exists but could not be started (permissions, ...).
    Broken,
}

fn spawn_failure(program: &'static str, e: &std::io::Error) -> YtdlpFailure {
    spawn_failure_with(program, e, which::which(program).is_ok())
}

/// `NotFound` means "not installed" only when the program is also off `PATH`;
/// a program on `PATH` that reports `NotFound` is broken (e.g. a bad shebang).
fn spawn_failure_with(program: &'static str, e: &std::io::Error, on_path: bool) -> YtdlpFailure {
    let launch = if e.kind() == std::io::ErrorKind::NotFound && !on_path {
        Launch::Missing
    } else {
        Launch::Broken
    };
    YtdlpFailure {
        launch,
        program,
        stderr: e.to_string(),
    }
}

/// The next step after a failed attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Retry {
    WithCookies,
    ViaUvx,
    GiveUp,
}

/// yt-dlp's own login, age and bot-check messages, matched in `ERROR` lines
/// only. Anything else is reported, never retried.
const LOGIN_PHRASES: &[&str] = &[
    "sign in to confirm",
    "login required",
    "requires login",
    "--cookies-from-browser or --cookies",
    "only works when logged-in",
    "use --cookies",
];

/// Lowercased `stderr` lines with every URL token removed, so a keyword inside
/// an echoed URL never classifies a failure.
fn lines_without_urls(stderr: &str) -> Vec<String> {
    stderr
        .lines()
        .map(|l| {
            l.split_whitespace()
                .filter(|t| !t.contains("://"))
                .collect::<Vec<_>>()
                .join(" ")
                .to_lowercase()
        })
        .collect()
}

fn classify_stderr(stderr: &str) -> FailureKind {
    let lines = lines_without_urls(stderr);
    let login = lines
        .iter()
        .filter(|l| l.starts_with("error"))
        .any(|l| LOGIN_PHRASES.iter().any(|p| l.contains(p)));
    // yt-dlp's version warning: "WARNING: Your yt-dlp version (...) is older than ...".
    let outdated = lines.iter().any(|l| {
        l.starts_with("warning") && l.contains("your yt-dlp version") && l.contains("is older than")
    });
    if login {
        FailureKind::NeedsLogin
    } else if outdated {
        FailureKind::Outdated
    } else {
        FailureKind::Other
    }
}

fn next_attempt(failure: &YtdlpFailure, cookies_used: bool, via_uvx: bool) -> Retry {
    match failure.launch {
        Launch::Missing => {
            return if via_uvx {
                Retry::GiveUp
            } else {
                Retry::ViaUvx
            };
        }
        Launch::Broken => return Retry::GiveUp,
        Launch::Ran => {}
    }
    match classify_stderr(&failure.stderr) {
        FailureKind::Outdated if !via_uvx => Retry::ViaUvx,
        FailureKind::NeedsLogin if !cookies_used => Retry::WithCookies,
        _ => Retry::GiveUp,
    }
}

/// Arguments for the single yt-dlp call that prints metadata, downloads audio
/// and prints the file it wrote (the last stdout line).
///
/// `--ignore-config` on every call: the user's yt-dlp config (cookies,
/// `--add-headers`, ...) must never change what nab sends.
fn ytdlp_args<'a>(url: &'a str, out: &'a str, cookies: Option<&'a str>) -> Vec<&'a str> {
    let mut args = vec![
        "--ignore-config",
        "--no-playlist",
        "-f",
        "bestaudio/best/bestvideo",
        "--print",
        "%(title)s\n%(uploader)s\n%(duration_string)s",
        "--print",
        "after_move:filepath",
        "--no-simulate",
    ];
    if let Some(browser) = cookies {
        args.extend(["--cookies-from-browser", browser]);
    }
    args.extend(["-o", out, "--", url]);
    args
}

/// The yt-dlp call for a video's pictures without the sound: 720 lines, or the
/// nearest there is, which is enough for the text nab keeps.
fn picture_args<'a>(url: &'a str, out: &'a str, cookies: Option<&'a str>) -> Vec<&'a str> {
    let mut args = vec![
        "--ignore-config",
        "--no-playlist",
        "--match-filters",
        "!is_live",
        "-S",
        "res:720",
        "-f",
        "bestvideo/best[vcodec!=none]",
        "--max-filesize",
        "500M",
        "--print",
        "after_move:filepath",
        "--no-simulate",
    ];
    if let Some(browser) = cookies {
        args.extend(["--cookies-from-browser", browser]);
    }
    args.extend(["-o", out, "--", url]);
    args
}

fn parse_metadata(stdout: &str, url: &str) -> MediaMetadata {
    let mut lines = stdout.lines().map(str::trim);
    let mut field = || {
        lines
            .next()
            .filter(|s| !s.is_empty() && *s != "NA")
            .map(String::from)
    };
    MediaMetadata {
        title: field(),
        uploader: field(),
        duration_string: field(),
        url: url.to_owned(),
    }
}

fn failure_message(failure: &YtdlpFailure) -> String {
    let stderr = sanitize_urls(failure.stderr.trim());
    if failure.launch != Launch::Ran {
        return format!(
            "{} could not be started (is it installed?): {stderr}",
            failure.program
        );
    }
    // yt-dlp's own `ERROR:` lines say what went wrong; warnings are noise.
    let errors: Vec<&str> = stderr.lines().filter(|l| l.contains("ERROR")).collect();
    let detail = if errors.is_empty() {
        stderr.clone()
    } else {
        errors.join("\n")
    };
    format!("{} failed: {detail}", failure.program)
}

/// Reduce every `http(s)` URL anywhere in `text` to `scheme://host[:port]` plus
/// its path. A URL that does not parse becomes `<url>`; a path that looks like
/// it carries a secret or another URL (quote, space, `http`, `%2F%2F`, `@`, `=`)
/// becomes `/<redacted>`: an ambiguous span is never kept in part. A URL ends
/// at whitespace, an angle bracket or the start of the next URL; quotes belong
/// to the URL, so an apostrophe cannot cut a query short.
fn sanitize_urls(text: &str) -> String {
    const SUSPECT_PATH: &[&str] = &[
        "'", "%27", "\"", " ", "%22", "%20", "http", "%2f%2f", "@", "%40", "=", "%3d",
    ];
    let lower = text.to_ascii_lowercase();
    let mut starts: Vec<usize> = lower
        .match_indices("http://")
        .chain(lower.match_indices("https://"))
        .map(|(i, _)| i)
        .collect();
    starts.sort_unstable();
    let mut out = String::with_capacity(text.len());
    let mut pos = 0;
    for (n, &start) in starts.iter().enumerate() {
        let next = starts.get(n + 1).copied().unwrap_or(text.len());
        let stop = text[start..]
            .find(|c: char| c.is_whitespace() || "<>".contains(c))
            .map_or(text.len(), |i| start + i);
        let span = &text[start..stop.min(next)];
        let core = span.trim_end_matches(|c: char| ")],.;:'\"".contains(c));
        out.push_str(&text[pos..start]);
        match url::Url::parse(core) {
            Ok(u) if u.host_str().is_some() => {
                let path = u.path();
                let path_lower = path.to_ascii_lowercase();
                let path = if SUSPECT_PATH.iter().any(|s| path_lower.contains(s)) {
                    "/<redacted>"
                } else {
                    path
                };
                let port = u.port().map(|p| format!(":{p}")).unwrap_or_default();
                let host = u.host_str().unwrap_or_default();
                let _ = write!(out, "{}://{host}{port}{path}", u.scheme());
            }
            _ => out.push_str("<url>"),
        }
        pos = start + core.len();
    }
    out.push_str(&text[pos..]);
    out
}

/// Largest recording nab downloads itself (bytes).
#[doc(hidden)]
pub const RECORDING_MAX_BYTES: usize = 256 * 1024 * 1024;
/// Redirect hops allowed for an enclosure: podcast hosts chain 5+ tracking
/// redirects (podtrac, pdst.fm, ...). Every hop is still SSRF-checked.
const APPLE_AUDIO_MAX_REDIRECTS: u32 = 10;

fn apple_audio_config() -> SafeFetchConfig {
    SafeFetchConfig {
        max_body_size: RECORDING_MAX_BYTES,
        max_redirects: APPLE_AUDIO_MAX_REDIRECTS,
        prefer_markdown: false,
    }
}
/// Largest iTunes lookup response nab will read (bytes).
const LOOKUP_MAX_BYTES: usize = 2 * 1024 * 1024;

/// The enclosure URL from an Apple lookup, accepted only as plain http(s).
fn apple_audio_url(raw: &str) -> Result<url::Url> {
    let u = url::Url::parse(raw).context("Apple episode audio URL is not a valid URL")?;
    anyhow::ensure!(
        matches!(u.scheme(), "http" | "https"),
        "Apple episode audio URL must be http or https"
    );
    Ok(u)
}

/// Lookup URLs to try in order: the episode by its own id, then the show's newest 200.
fn apple_lookup_urls(podcast: u64, episode: u64) -> [String; 2] {
    [
        format!("https://itunes.apple.com/lookup?id={episode}"),
        format!("https://itunes.apple.com/lookup?id={podcast}&entity=podcastEpisode&limit=200"),
    ]
}

/// A response body as text; a body cut at the byte cap is an error.
fn capped_text(body: &[u8], truncated: bool) -> Result<String> {
    anyhow::ensure!(
        !truncated,
        "response exceeds the {LOOKUP_MAX_BYTES} byte cap"
    );
    Ok(String::from_utf8_lossy(body).into_owned())
}

const OUTDATED_NOTICE: &str =
    "yt-dlp is outdated; update it with `yt-dlp -U` (or `brew upgrade yt-dlp`)";

/// Result of one successful yt-dlp run.
struct YtdlpRun {
    stdout: String,
    stderr: String,
}

/// Run `cmd` to its end and give its output; stop it when the caller stops waiting.
///
/// On Unix it is asked to end (SIGTERM), not killed: `uvx` hands that on to the
/// yt-dlp it started, which would go on downloading if `uvx` were killed.
async fn output_or_stop(cmd: &mut Command) -> std::io::Result<std::process::Output> {
    #[cfg(unix)]
    struct Stop(Option<libc::pid_t>);
    #[cfg(unix)]
    impl Drop for Stop {
        fn drop(&mut self) {
            if let Some(pid) = self.0 {
                // SAFETY: `kill` only sends a signal. `pid` is a child that nobody
                // has waited for yet, so the number is still its own.
                unsafe {
                    libc::kill(pid, libc::SIGTERM);
                }
            }
        }
    }

    let child = cmd
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(cfg!(not(unix)))
        .spawn()?;
    #[cfg(unix)]
    let mut stop = Stop(child.id().and_then(|id| id.try_into().ok()));
    let output = child.wait_with_output().await;
    #[cfg(unix)]
    {
        stop.0 = None;
    }
    output
}

/// What yt-dlp prints for `args`, through `uvx` when it is not installed.
pub(super) async fn ytdlp_output(args: &[&str]) -> Result<String> {
    let run = match run_ytdlp(false, args).await {
        Err(failure) if next_attempt(&failure, false, false) == Retry::ViaUvx => {
            run_ytdlp(true, args).await
        }
        run => run,
    };
    run.map(|run| run.stdout)
        .map_err(|failure| anyhow::anyhow!("{}", failure_message(&failure)))
}

/// Run yt-dlp (or `uvx yt-dlp` when `via_uvx`), keeping stdout and stderr.
async fn run_ytdlp(via_uvx: bool, args: &[&str]) -> std::result::Result<YtdlpRun, YtdlpFailure> {
    let program = if via_uvx { "uvx" } else { "yt-dlp" };
    let mut cmd = if via_uvx {
        let mut c = Command::new("uvx");
        c.args(["--from", "yt-dlp[default]", "yt-dlp"]);
        c
    } else {
        Command::new("yt-dlp")
    };
    match output_or_stop(cmd.args(args)).await {
        Err(e) => Err(spawn_failure(program, &e)),
        Ok(o) => {
            let stdout = String::from_utf8_lossy(&o.stdout).into_owned();
            let stderr = String::from_utf8_lossy(&o.stderr).into_owned();
            if o.status.success() {
                Ok(YtdlpRun { stdout, stderr })
            } else {
                Err(YtdlpFailure {
                    launch: Launch::Ran,
                    program,
                    stderr,
                })
            }
        }
    }
}

/// Download audio from `url` to `wav_path` (16 kHz mono WAV) and return the
/// metadata yt-dlp printed during the same call.
///
/// Public URLs go out without cookies. Only a login, age or bot-check failure
/// adds the cookies of the user's default browser; only a missing or outdated
/// system `yt-dlp` falls back to `uvx --from "yt-dlp[default]" yt-dlp`, which
/// starts without cookies again. Every attempt writes into its own directory,
/// and the file converted is the one the successful attempt reports.
///
/// A video without sound gives no WAV but its length in seconds.
async fn download_audio(
    url: &str,
    wav_path: &Path,
) -> Result<(MediaMetadata, PathBuf, Option<u64>)> {
    let temp_base = wav_path
        .parent()
        .context("wav_path has no parent directory")?;
    let (run, downloaded) = ytdlp_download(url, temp_base, ytdlp_args).await?;
    let silent = silent_length(&downloaded).await;
    if silent.is_none() {
        convert_to_wav(&downloaded, wav_path, None).await?;
    }
    Ok((parse_metadata(&run.stdout, url), downloaded, silent))
}

/// The length in seconds of a video file without sound; `None` for every other file.
async fn silent_length(file: &Path) -> Option<u64> {
    let output = Command::new("ffprobe")
        .args(["-v", "error", "-protocol_whitelist", "file"])
        .args(["-show_entries", "stream=codec_type:format=duration"])
        .args(["-of", "default=noprint_wrappers=1"])
        .arg(file)
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .ok()
        .filter(|output| output.status.success())?;
    parse_silent_length(&String::from_utf8_lossy(&output.stdout))
}

fn parse_silent_length(probe: &str) -> Option<u64> {
    let has = |kind: &str| probe.lines().any(|line| line.trim() == kind);
    if !has("codec_type=video") || has("codec_type=audio") {
        return None;
    }
    let length = probe
        .lines()
        .find_map(|line| line.strip_prefix("duration="));
    let length = length.and_then(|length| length.trim().parse::<f64>().ok());
    // Without a known length the pictures are taken as from a short video.
    let length = length.and_then(|length| Duration::try_from_secs_f64(length).ok());
    Some(length.unwrap_or_default().as_secs())
}

/// Builds one yt-dlp call from the URL, the output template and the browser
/// whose cookies to use.
type YtdlpArgs = for<'a> fn(&'a str, &'a str, Option<&'a str>) -> Vec<&'a str>;

/// Download with yt-dlp into `temp_base` and return the run and its file.
async fn ytdlp_download(
    url: &str,
    temp_base: &Path,
    args: YtdlpArgs,
) -> Result<(YtdlpRun, PathBuf)> {
    let mut cookies: Option<&'static str> = None;
    let mut via_uvx = false;
    let mut outdated_noted = false;
    let mut earlier: Option<String> = None;
    let mut attempt = 0_u32;
    let (run, attempt_dir) = loop {
        attempt += 1;
        let attempt_dir = temp_base.join(format!("attempt{attempt}"));
        std::fs::create_dir(&attempt_dir).context("create yt-dlp attempt dir")?;
        let template = attempt_dir.join("audio_raw.%(ext)s");
        let out = template.to_str().context("non-UTF-8 temp path")?;
        let args = args(url, out, cookies);
        let failure = match run_ytdlp(via_uvx, &args).await {
            Ok(run) => {
                if !outdated_noted && classify_stderr(&run.stderr) == FailureKind::Outdated {
                    warn!("{OUTDATED_NOTICE}");
                }
                break (run, attempt_dir);
            }
            Err(f) => f,
        };
        if !outdated_noted && classify_stderr(&failure.stderr) == FailureKind::Outdated {
            warn!("{OUTDATED_NOTICE}");
            outdated_noted = true;
        }
        match next_attempt(&failure, cookies.is_some(), via_uvx) {
            Retry::ViaUvx => {
                let why = failure_message(&failure);
                info!("{why}; retrying via uvx");
                earlier = Some(why);
                via_uvx = true;
                cookies = None;
            }
            Retry::WithCookies => {
                let Ok(browser) = crate::browser_detect::detect_default_browser() else {
                    anyhow::bail!(
                        "{} (a login is needed and no default browser was found for cookies)",
                        failure_message(&failure)
                    );
                };
                info!(
                    browser = browser.as_str(),
                    "login needed, retrying with browser cookies"
                );
                cookies = Some(browser.as_str());
            }
            Retry::GiveUp => match earlier {
                Some(why) => anyhow::bail!("{} (earlier: {why})", failure_message(&failure)),
                None => anyhow::bail!("{}", failure_message(&failure)),
            },
        }
    };

    // yt-dlp prints the final file path last (`after_move:filepath`).
    let downloaded = run
        .stdout
        .lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.starts_with(&attempt_dir) && p.is_file())
        .context("yt-dlp did not report the file it wrote — check URL and yt-dlp installation")?;
    Ok((run, downloaded))
}

/// An Apple Podcasts episode resolved through the iTunes lookup API.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AppleEpisode {
    audio_url: String,
    title: String,
    uploader: Option<String>,
}

/// `(podcast id, episode id)` from a `podcasts.apple.com/.../id<N>?i=<M>` URL.
fn parse_apple_ids(url: &str) -> Option<(u64, u64)> {
    let parsed = url::Url::parse(url).ok()?;
    if parsed.host_str()? != "podcasts.apple.com" {
        return None;
    }
    let podcast = parsed
        .path_segments()?
        .find_map(|seg| seg.strip_prefix("id")?.parse::<u64>().ok())?;
    let episode = parsed
        .query_pairs()
        .find(|(k, _)| k == "i")?
        .1
        .parse::<u64>()
        .ok()?;
    Some((podcast, episode))
}

fn pick_apple_episode(lookup_json: &str, episode_id: u64) -> Option<AppleEpisode> {
    let json: serde_json::Value = serde_json::from_str(lookup_json).ok()?;
    let ep = json
        .get("results")?
        .as_array()?
        .iter()
        .find(|r| r.get("trackId").and_then(serde_json::Value::as_u64) == Some(episode_id))?;
    let text = |key: &str| ep.get(key).and_then(|v| v.as_str()).map(String::from);
    Some(AppleEpisode {
        audio_url: text("episodeUrl")?,
        title: text("trackName")?,
        uploader: text("collectionName"),
    })
}

/// Resolve a `podcasts.apple.com` URL to its audio enclosure through the
/// iTunes lookup API. `Ok(None)` for every other host.
async fn resolve_apple_episode(url: &str) -> Result<Option<AppleEpisode>> {
    let is_apple = url::Url::parse(url).is_ok_and(|u| u.host_str() == Some("podcasts.apple.com"));
    if !is_apple {
        return Ok(None);
    }
    let (podcast, episode) = parse_apple_ids(url).context(
        "Apple Podcasts show pages have no single audio file; \
         use an episode URL (it ends in ?i=<episode id>)",
    )?;
    let client = AcceleratedClient::new_guarded(
        crate::ssrf::SsrfPolicy::from_env(),
        crate::http_client::Redirects::Follow,
        &crate::http_client::Route::Environment,
    )?;
    let cfg = SafeFetchConfig {
        max_body_size: LOOKUP_MAX_BYTES,
        prefer_markdown: false,
        ..SafeFetchConfig::default()
    };
    let mut last_err = None;
    for lookup in apple_lookup_urls(podcast, episode) {
        let body = match client.fetch_safe(&lookup, &cfg).await {
            Ok(r) if r.status.is_success() => capped_text(&r.body, r.truncated),
            Ok(r) => Err(anyhow::anyhow!("HTTP {}", r.status)),
            Err(e) => Err(e),
        };
        match body {
            Ok(body) => {
                if let Some(ep) = pick_apple_episode(&body, episode) {
                    return Ok(Some(ep));
                }
            }
            Err(e) => last_err = Some(e),
        }
    }
    match last_err {
        Some(e) => Err(e.context("iTunes lookup for the Apple Podcasts episode failed")),
        None => anyhow::bail!("episode not found in the iTunes lookup"),
    }
}

/// Download an Apple enclosure through nab's SSRF-checked fetch (address
/// pinned per hop, every redirect validated, size capped) into `dest`.
/// Returns the ffmpeg demuxer for the file; anything but plain audio is refused.
async fn download_apple_audio(audio_url: &str, dest: &Path) -> Result<&'static str> {
    let url = apple_audio_url(audio_url)?;
    let cfg = apple_audio_config();
    let resp = AcceleratedClient::new_guarded(
        crate::ssrf::SsrfPolicy::from_env(),
        crate::http_client::Redirects::Follow,
        &crate::http_client::Route::Environment,
    )?
    .fetch_safe(url.as_str(), &cfg)
    .await
    .context("download Apple episode audio")?;
    anyhow::ensure!(
        resp.status.is_success(),
        "Apple episode audio download returned HTTP {}",
        resp.status
    );
    anyhow::ensure!(
        !resp.truncated,
        "Apple episode audio exceeds the {RECORDING_MAX_BYTES} byte cap"
    );
    let format = sniff_audio_format(&resp.body)?;
    tokio::fs::write(dest, &resp.body)
        .await
        .context("write Apple episode audio")?;
    Ok(format)
}

// ─── Markdown formatting ───────────────────────────────────────────────────────

/// Format a [`TranscriptionResult`] as LLM-friendly markdown.
///
/// Produces:
/// - A `# Title` heading (URL as fallback).
/// - A metadata block: source URL, uploader, duration, model, `RTFx`, language.
/// - A `## Transcript` section with `**[M:SS]** segment text` lines.
/// - Speaker labels (`**[M:SS] SPEAKER_00**`) when diarization was run.
#[must_use]
pub fn format_transcript_markdown(
    metadata: &MediaMetadata,
    result: &TranscriptionResult,
) -> String {
    transcript_markdown(metadata, result, &ScreenText::default())
}

/// [`format_transcript_markdown`] with the text a video shows between the
/// spoken words, at its time.
fn transcript_markdown(
    metadata: &MediaMetadata,
    result: &TranscriptionResult,
    screen: &ScreenText,
) -> String {
    let mut out = String::with_capacity(result.segments.len() * 120 + 512);

    // ── Header ──────────────────────────────────────────────────────────────
    let heading = metadata.title.as_deref().unwrap_or(metadata.url.as_str());
    let _ = writeln!(out, "# {heading}\n");
    let _ = writeln!(out, "**Source**: {}", metadata.url);
    if let Some(ref uploader) = metadata.uploader {
        let _ = writeln!(out, "**Uploader**: {uploader}");
    }
    if let Some(ref dur) = metadata.duration_string {
        let _ = writeln!(out, "**Duration**: {dur}");
    }
    if result.model.is_empty() {
        out.push_str("\n---\n\n");
    } else {
        let _ = writeln!(
            out,
            "**Model**: {} | **RTFx**: {:.0}×",
            result.model, result.rtfx
        );
        let _ = writeln!(out, "**Language**: {}", result.language);
        out.push_str("\n---\n\n## Transcript\n\n");
    }

    // ── Segments ────────────────────────────────────────────────────────────
    let mut shown = screen.shown.iter().peekable();
    for seg in &result.segments {
        while let Some(text) = shown.next_if(|text| f64::from(text.seconds) <= seg.start) {
            write_shown(&mut out, text);
        }
        let timestamp = format_seconds(seg.start);
        let text = seg.text.trim();
        if text.is_empty() {
            continue;
        }
        match seg.speaker.as_deref() {
            Some(speaker) => {
                let _ = writeln!(out, "**[{timestamp}] {speaker}** {text}\n");
            }
            None => {
                let _ = writeln!(out, "**[{timestamp}]** {text}\n");
            }
        }
    }

    for text in shown {
        write_shown(&mut out, text);
    }
    if let Some(note) = &screen.note {
        let _ = writeln!(out, "[{note}]");
    }

    // Trim trailing whitespace.
    let trimmed = out.trim_end();
    trimmed.to_owned()
}

fn write_shown(out: &mut String, text: &Shown) {
    let _ = writeln!(
        out,
        "**[{}] {}:** {}\n",
        format_seconds(f64::from(text.seconds)),
        match text.what {
            What::Text => "On screen",
            What::Scene => "Scene",
        },
        text.lines.join(" | ")
    );
}

/// Convert `seconds` (f64) to `M:SS` or `H:MM:SS` timestamp string.
pub(super) fn format_seconds(seconds: f64) -> String {
    let total = Duration::try_from_secs_f64(seconds.max(0.0)).map_or(0, |d| d.as_secs());
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

// ─── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use crate::analyze::asr_backend::TranscriptSegment;

    use super::*;

    fn make_result(segments: Vec<TranscriptSegment>) -> TranscriptionResult {
        TranscriptionResult {
            segments,
            language: "en".to_string(),
            duration_seconds: 120.0,
            model: "parakeet-tdt-0.6b-v3".to_string(),
            backend: "fluidaudio".to_string(),
            rtfx: 131.0,
            processing_time_seconds: 0.92,
            speakers: None,
            footnotes: None,
            active_reading: None,
        }
    }

    fn make_metadata(title: Option<&str>, url: &str) -> MediaMetadata {
        MediaMetadata {
            title: title.map(String::from),
            uploader: Some("Test Channel".to_string()),
            duration_string: Some("2:00".to_string()),
            url: url.to_string(),
        }
    }

    // ── is_media_url ──────────────────────────────────────────────────────

    #[test]
    fn is_media_url_youtube_watch() {
        // GIVEN a standard YouTube watch URL
        // WHEN checked
        // THEN it is recognised as media
        assert!(is_media_url("https://www.youtube.com/watch?v=Cn8HBj8QAbk"));
    }

    #[test]
    fn is_media_url_youtu_be_shortlink() {
        // GIVEN a youtu.be short URL
        assert!(is_media_url("https://youtu.be/Cn8HBj8QAbk"));
    }

    #[test]
    fn is_media_url_vimeo() {
        // GIVEN a Vimeo video URL
        assert!(is_media_url("https://vimeo.com/123456789"));
    }

    #[test]
    fn is_media_url_soundcloud() {
        // GIVEN a SoundCloud track URL
        assert!(is_media_url("https://soundcloud.com/artist/track"));
    }

    #[test]
    fn is_media_url_direct_mp3() {
        // GIVEN a direct .mp3 link (no query string)
        assert!(is_media_url("https://example.com/podcast/episode.mp3"));
    }

    #[test]
    fn is_media_url_direct_mp4() {
        // GIVEN a direct .mp4 link
        assert!(is_media_url("https://cdn.example.com/video.mp4"));
    }

    #[test]
    fn is_media_url_audiobook_and_ogg_audio() {
        assert!(is_media_url("https://cdn.example.com/book.m4b"));
        assert!(is_media_url("https://cdn.example.com/talk.oga"));
    }

    #[test]
    fn is_media_url_direct_ogv() {
        assert!(is_media_url("https://cdn.example.com/film.ogv"));
    }

    #[test]
    fn is_media_url_direct_mp3_with_query_params() {
        // GIVEN a direct media link with a query string token
        // WHEN checked
        // THEN the extension before '?' is matched correctly
        assert!(is_media_url(
            "https://example.com/video.mp4?token=abc&expires=9999"
        ));
    }

    #[test]
    fn is_media_url_html_page_returns_false() {
        // GIVEN a plain HTML article URL
        // THEN it is NOT recognised as media
        assert!(!is_media_url("https://example.com/article"));
    }

    #[test]
    fn podcast_hosting_platforms_are_media() {
        for url in [
            "https://www.buzzsprout.com/1234567/episodes/12345678-the-title",
            "https://thatshow.libsyn.com/episode-12",
            "https://thatshow.simplecast.com/episodes/abc-123",
            "https://share.transistor.fm/s/abc123",
            "https://player.captivate.fm/episode/abc-123",
            "https://thatshow.podbean.com/e/the-title/",
            "https://player.megaphone.fm/ABC1234567890",
            "https://art19.com/shows/thatshow/episodes/abc-123",
            "https://redcircle.com/shows/thatshow/episodes/abc-123",
            "https://thatshow.fireside.fm/12",
            "https://pinecast.com/listen/abc-123",
        ] {
            assert!(is_media_url(url), "{url}");
        }
    }

    #[test]
    fn media_hosts_match_the_host_not_the_text() {
        for url in [
            "https://m.youtube.com/watch?v=abc",
            "https://music.youtube.com/watch?v=abc",
            "youtube.com/watch?v=abc",
            "HTTPS://WWW.BUZZSPROUT.COM/1/episodes/2",
        ] {
            assert!(is_media_url(url), "{url}");
        }
        for url in [
            "https://news.test/article?ref=youtube.com",
            "https://news.test/post/buzzsprout.com-review",
            "https://notbuzzsprout.com/post",
            "https://buzzsprout.com.evil.test/post",
            "https://user@news.test/#youtube.com",
        ] {
            assert!(!is_media_url(url), "{url}");
        }
    }

    #[tokio::test]
    async fn diarization_failure_retries_without_it_and_says_so() {
        let calls = std::cell::RefCell::new(Vec::new());
        let (_, note) = transcribe_with_degrade(true, |d| {
            calls.borrow_mut().push(d);
            let r = if d {
                Err(AnalysisError::Diarization("model missing".into()))
            } else {
                Ok(make_result(vec![]))
            };
            async move { r }
        })
        .await
        .unwrap();
        assert_eq!(*calls.borrow(), vec![true, false]);
        let note = note.expect("a note");
        assert!(note.contains("model missing"), "{note}");
    }

    #[tokio::test]
    async fn diarization_success_needs_no_retry_and_no_note() {
        let calls = std::cell::RefCell::new(Vec::new());
        let (_, note) = transcribe_with_degrade(true, |d| {
            calls.borrow_mut().push(d);
            async move { Ok(make_result(vec![])) }
        })
        .await
        .unwrap();
        assert_eq!(*calls.borrow(), vec![true]);
        assert_eq!(note, None);
    }

    #[tokio::test]
    async fn other_failures_and_plain_runs_are_not_retried() {
        let calls = std::cell::RefCell::new(Vec::new());
        let err = transcribe_with_degrade(true, |d| {
            calls.borrow_mut().push(d);
            async move { Err(AnalysisError::Whisper("boom".into())) }
        })
        .await
        .map(|_| ())
        .unwrap_err();
        assert!(format!("{err:#}").contains("boom"), "{err:#}");
        assert_eq!(*calls.borrow(), vec![true]);

        let calls = std::cell::RefCell::new(Vec::new());
        let err = transcribe_with_degrade(false, |d| {
            calls.borrow_mut().push(d);
            async move { Err(AnalysisError::Diarization("x".into())) }
        })
        .await
        .map(|_| ())
        .unwrap_err();
        assert!(format!("{err:#}").contains('x'), "{err:#}");
        assert_eq!(*calls.borrow(), vec![false]);
    }

    #[test]
    fn two_speakers_are_attributed_per_segment() {
        let seg = |text: &str, start: f64, speaker: &str| TranscriptSegment {
            text: text.to_string(),
            start,
            end: start + 2.0,
            confidence: 0.9,
            language: None,
            speaker: Some(speaker.to_string()),
            words: None,
        };
        let result = make_result(vec![
            seg("Welcome to the show.", 0.0, "SPEAKER_00"),
            seg("Thanks for having me.", 4.0, "SPEAKER_01"),
            seg("Let us start.", 9.0, "SPEAKER_00"),
        ]);
        let md = format_transcript_markdown(
            &make_metadata(Some("Interview"), "https://x.test/e"),
            &result,
        );
        assert!(
            md.contains("**[0:00] SPEAKER_00** Welcome to the show."),
            "{md}"
        );
        assert!(
            md.contains("**[0:04] SPEAKER_01** Thanks for having me."),
            "{md}"
        );
        assert!(md.contains("**[0:09] SPEAKER_00** Let us start."), "{md}");
    }

    #[test]
    fn is_media_url_pdf_returns_false() {
        // GIVEN a PDF link
        // THEN it is NOT recognised as media
        assert!(!is_media_url("https://example.com/paper.pdf"));
    }

    // ── format_transcript_markdown ────────────────────────────────────────

    #[test]
    fn format_transcript_markdown_includes_header_with_title() {
        // GIVEN a result with a known title
        let meta = make_metadata(Some("My Podcast Episode"), "https://example.com/ep1.mp3");
        let result = make_result(vec![]);

        // WHEN formatted
        let md = format_transcript_markdown(&meta, &result);

        // THEN the title appears as a heading
        assert!(md.contains("# My Podcast Episode"), "got:\n{md}");
        assert!(
            md.contains("**Source**: https://example.com/ep1.mp3"),
            "got:\n{md}"
        );
        assert!(md.contains("**Uploader**: Test Channel"), "got:\n{md}");
        assert!(md.contains("**Duration**: 2:00"), "got:\n{md}");
    }

    #[test]
    fn format_transcript_markdown_uses_url_when_no_title() {
        // GIVEN metadata with no title
        let meta = MediaMetadata {
            title: None,
            uploader: None,
            duration_string: None,
            url: "https://example.com/audio.mp3".to_string(),
        };
        let result = make_result(vec![]);

        // WHEN formatted
        let md = format_transcript_markdown(&meta, &result);

        // THEN the URL is used as the heading
        assert!(md.contains("# https://example.com/audio.mp3"), "got:\n{md}");
    }

    #[test]
    fn format_transcript_markdown_includes_timestamps() {
        // GIVEN a result with two segments at known offsets
        let segments = vec![
            TranscriptSegment {
                text: "Hello world.".to_string(),
                start: 0.0,
                end: 2.5,
                confidence: 0.98,
                language: None,
                speaker: None,
                words: None,
            },
            TranscriptSegment {
                text: "Second segment.".to_string(),
                start: 15.0,
                end: 18.0,
                confidence: 0.96,
                language: None,
                speaker: None,
                words: None,
            },
        ];
        let meta = make_metadata(Some("Test"), "https://example.com/video.mp4");
        let result = make_result(segments);

        // WHEN formatted
        let md = format_transcript_markdown(&meta, &result);

        // THEN each segment has a correct timestamp marker
        assert!(md.contains("**[0:00]** Hello world."), "got:\n{md}");
        assert!(md.contains("**[0:15]** Second segment."), "got:\n{md}");
    }

    #[test]
    fn format_transcript_markdown_includes_speaker_labels_when_diarized() {
        // GIVEN a diarized segment with a speaker label
        let segments = vec![TranscriptSegment {
            text: "Welcome to the show.".to_string(),
            start: 0.5,
            end: 3.0,
            confidence: 0.99,
            language: None,
            speaker: Some("SPEAKER_00".to_string()),
            words: None,
        }];
        let meta = make_metadata(Some("Interview"), "https://youtube.com/watch?v=abc");
        let result = make_result(segments);

        // WHEN formatted
        let md = format_transcript_markdown(&meta, &result);

        // THEN the speaker label appears inline with the timestamp
        assert!(
            md.contains("**[0:00] SPEAKER_00** Welcome to the show."),
            "got:\n{md}"
        );
    }

    #[test]
    fn format_seconds_minutes_only() {
        assert_eq!(format_seconds(75.9), "1:15");
    }

    #[test]
    fn format_seconds_hours() {
        assert_eq!(format_seconds(3661.0), "1:01:01");
    }

    #[test]
    fn format_seconds_zero() {
        assert_eq!(format_seconds(0.0), "0:00");
    }

    #[test]
    fn only_a_video_without_sound_is_silent() {
        let silent = "codec_type=video\nduration=85.886000\n";
        assert_eq!(parse_silent_length(silent), Some(85));
        assert_eq!(
            parse_silent_length("codec_type=video\nduration=N/A\n"),
            Some(0)
        );
        let talk = "codec_type=video\ncodec_type=audio\nduration=85.9\n";
        assert_eq!(parse_silent_length(talk), None);
        assert_eq!(
            parse_silent_length("codec_type=audio\nduration=85.9\n"),
            None
        );
        assert_eq!(parse_silent_length(""), None);
    }

    #[test]
    fn a_silent_video_gives_its_scenes_and_texts() {
        let line = |seconds, what, line: &str| Shown {
            seconds,
            what,
            lines: vec![line.to_string()],
        };
        let mut screen = ScreenText {
            shown: vec![
                line(0, What::Text, "Down the Well"),
                line(10, What::Scene, "A man stands near a well."),
            ],
            note: None,
        };
        screen.add_note("Speech not transcribed: x".to_string());
        let md = transcript_markdown(
            &make_metadata(None, "https://e.invalid"),
            &no_speech(),
            &screen,
        );
        assert!(
            md.ends_with(
                "---\n\n**[0:00] On screen:** Down the Well\n\n**[0:10] Scene:** \
                 A man stands near a well.\n\n[Speech not transcribed: x]"
            ),
            "{md}"
        );
        assert!(!md.contains("Model"), "{md}");
    }

    /// Like `uvx`, the program here passes a request to end on to the one it
    /// started, which a kill would leave running.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_download_nobody_waits_for_ends_with_all_it_started() {
        let dir = tempfile::tempdir().expect("folder");
        let beat = dir.path().join("beat");
        let script = format!(
            "(for i in $(seq 900); do echo >> '{}'; sleep 0.05; done) & trap \"kill $!; exit\" TERM; wait",
            beat.display()
        );
        let mut cmd = Command::new("sh");
        let run = output_or_stop(cmd.args(["-c", &script]));
        let started = async {
            while !beat.exists() {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        };
        tokio::select! {
            _ = run => panic!("the program does not end by itself"),
            () = started => {}
        }
        let size = || std::fs::metadata(&beat).expect("beat").len();
        for _ in 0..100 {
            let before = size();
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            if size() == before {
                return;
            }
        }
        panic!("still running");
    }

    // ── yt-dlp attempt policy (MIK-11314) ─────────────────────────────────

    fn failed(stderr: &str) -> YtdlpFailure {
        YtdlpFailure {
            launch: Launch::Ran,
            program: "yt-dlp",
            stderr: stderr.to_string(),
        }
    }

    // ── review round 1 findings ───────────────────────────────────────────

    #[test]
    fn every_call_ignores_the_users_yt_dlp_config() {
        // a config can add cookies or `--add-headers "Cookie: ..."`
        for cookies in [None, Some("firefox")] {
            let args = ytdlp_args("https://youtu.be/x", "/tmp/a.%(ext)s", cookies);
            assert_eq!(args.first(), Some(&"--ignore-config"), "{args:?}");
        }
    }

    #[test]
    fn playlist_enclosure_is_refused() {
        // an HLS/concat body can make ffmpeg open other files or URLs
        let m3u8 = b"#EXTM3U\n#EXTINF:1,\nfile:///etc/passwd\n";
        assert!(sniff_audio_format(m3u8).is_err());
        assert!(sniff_audio_format(b"ffconcat version 1.0\nfile x").is_err());
        assert!(sniff_audio_format(b"").is_err());
    }

    #[test]
    fn a_playlist_type_is_no_recording_and_a_parameter_does_not_decide() {
        assert!(is_media_type("Audio/MPEG; charset=binary"));
        assert!(is_media_type("video/mp4; profile=mpegurl"));
        assert!(is_media_type("application/ogg"));
        assert!(!is_media_type("audio/x-mpegurl; charset=utf-8"));
        assert!(!is_media_type("text/html; note=audio/mpeg"));
    }

    #[test]
    fn plain_audio_gets_an_explicit_demuxer() {
        let ok = |b: &[u8]| sniff_audio_format(b).ok();
        assert_eq!(ok(b"ID3\x04\0\0\0\0\0\0\xFF\xFB\x90"), Some("mp3"));
        // an ID3 tag (here 4 bytes) before ADTS AAC frames is still AAC
        assert_eq!(ok(b"ID3\x04\0\0\0\0\0\x04abcd\xFF\xF1\x50"), Some("aac"));
        assert_eq!(ok(&[0xFF, 0xFB, 0x90, 0]), Some("mp3"));
        assert_eq!(ok(&[0xFF, 0xF1, 0x50, 0x80]), Some("aac"));
        assert_eq!(ok(b"\0\0\0\x20ftypM4A "), Some("mov"));
        assert_eq!(ok(b"OggS\0\x02"), Some("ogg"));
        assert_eq!(ok(b"RIFF\x24\0\0\0WAVEfmt "), Some("wav"));
        assert_eq!(ok(b"fLaC\0\0\0\x22"), Some("flac"));
        assert_eq!(ok(b"\x1A\x45\xDF\xA3\x01"), Some("matroska"));
    }

    #[test]
    fn ambiguous_url_spans_keep_only_the_host() {
        // an apostrophe, an embedded URL or a path secret must not leave a fragment
        for text in [
            "failed https://h.example/it's/x?sig=SECRET end",
            "failed https://h.example/go/http%3A%2F%2Fb.example%2Fx?q=SECRET",
            "failed https://h.example/a;sig=SECRET?q=1",
            "failed https://h.example/u@SECRET/x",
        ] {
            let out = sanitize_urls(text);
            assert!(!out.contains("SECRET"), "{out}");
            assert!(out.contains("https://h.example/<redacted>"), "{out}");
        }
        assert_eq!(
            sanitize_urls("x https://h.example:8443/a/b.mp3?t=1 y"),
            "x https://h.example:8443/a/b.mp3 y"
        );
    }

    #[test]
    fn vimeo_login_error_gets_the_cookie_retry() {
        // exact line from yt-dlp 2026.08.19 on a Vimeo URL
        let s = "WARNING: Your yt-dlp version (2026.01.01) is older than 90 days!\n\
                 ERROR: [vimeo] 76979871: The web client only works when logged-in. \
                 Use --cookies, --cookies-from-browser, --netrc, --netrc-cmd or \
                 --netrc-location to provide account credentials";
        assert_eq!(classify_stderr(s), FailureKind::NeedsLogin);
        assert_eq!(next_attempt(&failed(s), false, true), Retry::WithCookies);
    }

    #[test]
    fn enclosure_download_allows_a_podcast_tracking_chain() {
        // podtrac -> pdst.fm -> vpixl -> pscrb.fm -> swap.fm -> host is 6+ hops
        let cfg = apple_audio_config();
        assert!(cfg.max_redirects >= 7, "{}", cfg.max_redirects);
        assert_eq!(cfg.max_body_size, RECORDING_MAX_BYTES);
    }

    #[test]
    fn a_wav_at_the_duration_cap_is_an_error() {
        assert!(!hit_audio_cap(MAX_WAV_BYTES - 1));
        assert!(hit_audio_cap(MAX_WAV_BYTES));
    }

    #[test]
    fn every_url_in_the_text_is_sanitised() {
        let text = "a https://u:p@h1.example/x?k=S1#f,https://h2.example/y?k=S2\t\
                    http://u2:p2@h3.example/z?k=S3 <https://h4.example/?k=S4>";
        let out = sanitize_urls(text);
        for secret in ["u:p", "S1", "S2", "S3", "S4", "u2", "p2", "k="] {
            assert!(!out.contains(secret), "{secret} in {out}");
        }
        for host in ["h1.example/x", "h2.example/y", "h3.example/z", "h4.example"] {
            assert!(out.contains(host), "{host} missing in {out}");
        }
    }

    #[test]
    fn free_form_errors_are_not_retried() {
        // only yt-dlp's own phrases count, so a site's wording gives up
        for s in [
            "ERROR: Please log in to continue",
            "ERROR: this build is outdated",
            "ERROR: age-restricted content",
        ] {
            assert_eq!(next_attempt(&failed(s), false, false), Retry::GiveUp, "{s}");
        }
    }

    #[test]
    fn single_result_lookup_finds_an_old_episode() {
        // the id lookup returns just the episode, however old
        let one = r#"{"resultCount":1,"results":[{"kind":"podcast-episode",
            "trackId":7,"trackName":"Old","episodeUrl":"https://cdn.example.com/o.mp3"}]}"#;
        assert_eq!(
            pick_apple_episode(one, 7).map(|e| e.title),
            Some("Old".into())
        );
    }

    /// MIK-11837: the pictures come without the sound, bounded in size, with
    /// the same care for the user's config and the URL as the sound.
    #[test]
    fn the_picture_call_is_bounded_and_ignores_the_user_config() {
        let args = picture_args("-oevil", "/tmp/v.%(ext)s", Some("firefox"));
        assert_eq!(args[0], "--ignore-config");
        for pair in [
            ["-S", "res:720"],
            ["-f", "bestvideo/best[vcodec!=none]"],
            ["--max-filesize", "500M"],
            ["--match-filters", "!is_live"],
            ["--cookies-from-browser", "firefox"],
            ["--", "-oevil"],
        ] {
            assert!(args.windows(2).any(|w| w == pair), "{pair:?}: {args:?}");
        }
        assert!(
            !picture_args("https://youtu.be/x", "/tmp/v", None).contains(&"--cookies-from-browser")
        );
    }

    #[test]
    fn text_on_screen_stands_between_the_words_at_its_time() {
        let segments = [(4.0, "Hello."), (20.0, "Next.")]
            .into_iter()
            .map(|(start, text)| TranscriptSegment {
                text: text.into(),
                start,
                end: start + 5.0,
                confidence: 1.0,
                language: None,
                speaker: None,
                words: None,
            })
            .collect();
        let result = make_result(segments);
        let screen = ScreenText {
            shown: [(0, "Title"), (10, "Agenda"), (60, "Thanks")]
                .into_iter()
                .map(|(seconds, line)| Shown {
                    what: What::Text,
                    seconds,
                    lines: vec![line.into(), "second line".into()],
                })
                .collect(),
            note: Some("Text on screen read up to 1:10: time limit".into()),
        };
        let md = transcript_markdown(&make_metadata(None, "https://e.invalid"), &result, &screen);
        let body = md.split("## Transcript\n\n").nth(1).expect("a transcript");
        assert_eq!(
            body,
            "**[0:00] On screen:** Title | second line\n\n\
             **[0:04]** Hello.\n\n\
             **[0:10] On screen:** Agenda | second line\n\n\
             **[0:20]** Next.\n\n\
             **[1:00] On screen:** Thanks | second line\n\n\
             [Text on screen read up to 1:10: time limit]"
        );
    }

    #[test]
    fn url_follows_the_end_of_options_marker() {
        // F1: a URL starting with '-' must not be read as an option
        let args = ytdlp_args("-oevil", "/tmp/a.%(ext)s", None);
        let n = args.len();
        assert_eq!(&args[n - 2..], ["--", "-oevil"], "{args:?}");
    }

    #[test]
    fn apple_enclosure_must_be_plain_http() {
        // F1: only http(s) enclosures are fetched
        assert!(apple_audio_url("https://cdn.example.com/a.mp3").is_ok());
        assert!(apple_audio_url("http://cdn.example.com/a.mp3").is_ok());
        for bad in ["file:///etc/passwd", "ftp://x/a.mp3", "-oevil", "not a url"] {
            assert!(apple_audio_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn errors_hide_url_secrets() {
        // F2: signed URLs and credentials never reach the error text
        let f = failed(
            "ERROR: unable to download https://user:pw@cdn.example.com/a.mp3?sig=SECRET&x=1#frag: HTTP 403",
        );
        let msg = failure_message(&f);
        for secret in ["user", "pw", "SECRET", "sig=", "frag"] {
            assert!(!msg.contains(secret), "{secret} in {msg}");
        }
        assert!(msg.contains("cdn.example.com/a.mp3"), "{msg}");
        assert!(msg.contains("HTTP 403"), "{msg}");
        assert!(!sanitize_urls("see 'https://a.example/p?t=SECRET'.").contains("SECRET"));
    }

    #[test]
    fn warning_plus_login_error_still_needs_login() {
        // F4: the outdated warning must not hide the login error
        let s = "WARNING: Your yt-dlp version (2024.01.01) is older than 90 days!\n\
                 ERROR: [youtube] x: Sign in to confirm you're not a bot";
        assert_eq!(classify_stderr(s), FailureKind::NeedsLogin);
        assert_eq!(next_attempt(&failed(s), false, false), Retry::WithCookies);
    }

    #[test]
    fn keywords_inside_urls_do_not_classify() {
        // F4: only the words yt-dlp prints count, never a echoed URL
        for s in [
            "ERROR: Unsupported URL: https://example.com/login?next=/outdated",
            "ERROR: unable to download https://example.com/sign-in/age-restricted",
        ] {
            assert_eq!(classify_stderr(s), FailureKind::Other, "{s}");
        }
    }

    #[test]
    fn lookup_body_over_the_cap_is_rejected() {
        // F5
        assert!(capped_text(b"{}", false).is_ok());
        assert!(capped_text(b"{}", true).is_err());
    }

    #[test]
    fn lookup_tries_the_episode_id_before_the_scan() {
        // F6: episodes older than the newest 200 are still found
        let urls = apple_lookup_urls(111, 222);
        assert_eq!(urls[0], "https://itunes.apple.com/lookup?id=222");
        assert!(urls[1].contains("id=111") && urls[1].contains("limit=200"));
    }

    #[test]
    fn only_a_missing_executable_falls_back_to_uvx() {
        // F7 and F8
        use std::io::{Error, ErrorKind};
        let gone = spawn_failure_with("yt-dlp", &Error::from(ErrorKind::NotFound), false);
        assert_eq!(next_attempt(&gone, false, false), Retry::ViaUvx);
        // NotFound from a program that is on PATH is a broken install, not a missing one
        let broken = spawn_failure_with("yt-dlp", &Error::from(ErrorKind::NotFound), true);
        assert_eq!(next_attempt(&broken, false, false), Retry::GiveUp);
        let denied = spawn_failure_with("yt-dlp", &Error::from(ErrorKind::PermissionDenied), false);
        assert_eq!(next_attempt(&denied, false, false), Retry::GiveUp);
        let uvx = spawn_failure_with("uvx", &Error::from(ErrorKind::PermissionDenied), false);
        assert!(failure_message(&uvx).contains("uvx"));
    }

    #[test]
    fn args_carry_no_cookies_by_default() {
        // YTDLP.1: a public URL needs no browser profile
        let args = ytdlp_args("https://youtu.be/x", "/tmp/a.%(ext)s", None);
        assert!(!args.contains(&"--cookies-from-browser"), "{args:?}");
        assert!(!args.contains(&"brave"), "{args:?}");
    }

    #[test]
    fn args_add_the_named_browser_when_asked() {
        let args = ytdlp_args("https://youtu.be/x", "/tmp/a.%(ext)s", Some("firefox"));
        let i = args.iter().position(|a| *a == "--cookies-from-browser");
        assert_eq!(i.map(|i| args[i + 1]), Some("firefox"), "{args:?}");
    }

    #[test]
    fn args_download_and_print_metadata_in_one_call() {
        // YTDLP.3: one extraction prints metadata and downloads
        let args = ytdlp_args("https://youtu.be/x", "/tmp/a.%(ext)s", None);
        assert!(args.contains(&"--print"), "{args:?}");
        assert!(args.contains(&"--no-simulate"), "{args:?}");
        // MIK-11602: a direct .ogg link has one format of unknown codec, which
        // `bestaudio` alone does not match.
        assert!(args.contains(&"bestaudio/best/bestvideo"), "{args:?}");
        assert_eq!(args.last(), Some(&"https://youtu.be/x"));
    }

    #[test]
    fn classify_login_age_and_bot_messages() {
        for s in [
            "ERROR: [youtube] x: Sign in to confirm you're not a bot. Use --cookies-from-browser",
            "ERROR: [youtube] x: Sign in to confirm your age",
            "ERROR: [vimeo] x: This video requires login",
        ] {
            assert_eq!(classify_stderr(s), FailureKind::NeedsLogin, "{s}");
        }
    }

    #[test]
    fn classify_outdated_and_other() {
        assert_eq!(
            classify_stderr("WARNING: Your yt-dlp version (2024.01.01) is older than 90 days!"),
            FailureKind::Outdated
        );
        assert_eq!(
            classify_stderr("ERROR: Unsupported URL: https://podcasts.apple.com/x"),
            FailureKind::Other
        );
    }

    #[test]
    fn missing_binary_goes_to_uvx_once() {
        // YTDLP.2: uvx is for a missing binary
        let gone = YtdlpFailure {
            launch: Launch::Missing,
            program: "yt-dlp",
            stderr: String::new(),
        };
        assert_eq!(next_attempt(&gone, false, false), Retry::ViaUvx);
        assert_eq!(next_attempt(&gone, false, true), Retry::GiveUp);
    }

    #[test]
    fn plain_failure_does_not_retry_via_uvx() {
        // YTDLP.2: a generic failure is reported, not retried through uvx
        let f = failed("ERROR: Unsupported URL: https://example.com");
        assert_eq!(next_attempt(&f, false, false), Retry::GiveUp);
    }

    #[test]
    fn outdated_system_binary_goes_to_uvx() {
        let f =
            failed("ERROR: x\nWARNING: Your yt-dlp version (2024.01.01) is older than 90 days!");
        assert_eq!(next_attempt(&f, false, false), Retry::ViaUvx);
        assert_eq!(next_attempt(&f, false, true), Retry::GiveUp);
    }

    #[test]
    fn login_failure_adds_cookies_once() {
        // YTDLP.1: cookies only after a login/age/bot failure
        let f = failed("ERROR: Sign in to confirm you're not a bot");
        assert_eq!(next_attempt(&f, false, false), Retry::WithCookies);
        assert_eq!(next_attempt(&f, true, false), Retry::GiveUp);
    }

    #[test]
    fn error_message_keeps_the_real_stderr() {
        // YTDLP.2: the user sees yt-dlp's own words
        let f = failed("WARNING: noise\nERROR: Unsupported URL: https://podcasts.apple.com/x\n");
        let msg = failure_message(&f);
        assert!(
            msg.contains("Unsupported URL: https://podcasts.apple.com/x"),
            "{msg}"
        );
    }

    #[test]
    fn error_message_names_a_missing_binary() {
        let gone = YtdlpFailure {
            launch: Launch::Missing,
            program: "yt-dlp",
            stderr: "No such file or directory".to_string(),
        };
        let msg = failure_message(&gone);
        assert!(msg.contains("yt-dlp"), "{msg}");
        assert!(msg.contains("No such file"), "{msg}");
    }

    #[test]
    fn parse_metadata_reads_three_lines_and_drops_na() {
        let m = parse_metadata("Title\nNA\n3:21\n", "https://youtu.be/x");
        assert_eq!(m.title.as_deref(), Some("Title"));
        assert_eq!(m.uploader, None);
        assert_eq!(m.duration_string.as_deref(), Some("3:21"));
        assert_eq!(m.url, "https://youtu.be/x");
    }

    // ── Apple Podcasts (YTDLP.6) ──────────────────────────────────────────

    #[test]
    fn apple_ids_from_episode_url() {
        let url = "https://podcasts.apple.com/us/podcast/the-daily/id1200361736?i=1000806946060";
        assert_eq!(
            parse_apple_ids(url),
            Some((1_200_361_736, 1_000_806_946_060))
        );
    }

    #[test]
    fn apple_ids_need_an_episode() {
        let show = "https://podcasts.apple.com/us/podcast/the-daily/id1200361736";
        assert_eq!(parse_apple_ids(show), None);
        assert_eq!(parse_apple_ids("https://example.com/id1?i=2"), None);
    }

    const LOOKUP: &str = r#"{"resultCount":3,"results":[
        {"kind":"podcast","trackId":1200361736,"collectionName":"The Daily"},
        {"kind":"podcast-episode","trackId":1000806946060,"trackName":"A Showdown",
         "collectionName":"The Daily","episodeUrl":"https://cdn.example.com/a.mp3?x=1"},
        {"kind":"podcast-episode","trackId":1000806756548,"trackName":"Other",
         "episodeUrl":"https://cdn.example.com/b.mp3"}]}"#;

    #[test]
    fn apple_episode_is_picked_by_track_id() {
        let ep = pick_apple_episode(LOOKUP, 1_000_806_946_060).expect("episode");
        assert_eq!(ep.audio_url, "https://cdn.example.com/a.mp3?x=1");
        assert_eq!(ep.title, "A Showdown");
        assert_eq!(ep.uploader.as_deref(), Some("The Daily"));
    }

    #[test]
    fn apple_episode_missing_is_none() {
        assert_eq!(pick_apple_episode(LOOKUP, 42), None);
        assert_eq!(pick_apple_episode("not json", 42), None);
    }
}
