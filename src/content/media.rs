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
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::process::Command;
use tracing::{info, warn};

use crate::analyze::{TranscribeOptions, TranscriptionResult, default_backend};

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
];

/// File extensions (before the query string) that indicate a direct media file.
const MEDIA_EXTENSIONS: &[&str] = &[
    ".mp3", ".mp4", ".m4a", ".wav", ".ogg", ".flac", ".webm", ".opus", ".aac", ".wma", ".avi",
    ".mkv", ".mov",
];

/// Returns `true` when `url` points to audio or video content that `nab fetch`
/// should transcribe rather than render as HTML.
///
/// Matches on:
/// - Known video/audio hosting platforms (case-insensitive host check).
/// - Direct media file extensions in the URL path (before the query string).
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
    let lower = url.to_lowercase();
    if MEDIA_HOSTS.iter().any(|h| lower.contains(h)) {
        return true;
    }
    let path_part = lower.split('?').next().unwrap_or(&lower);
    MEDIA_EXTENSIONS.iter().any(|ext| path_part.ends_with(ext))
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
///
/// # Errors
///
/// Returns an error when:
/// - `yt-dlp` is not installed or cannot extract audio from the URL.
/// - `ffmpeg` is not installed or conversion to 16 kHz mono `WAV` fails.
/// - No ASR backend is available (run `nab models fetch fluidaudio` first).
/// - The ASR backend's `transcribe` call fails.
pub async fn fetch_media_as_markdown(
    url: &str,
    language: Option<&str>,
    diarize: bool,
) -> Result<MediaFetchResult> {
    let metadata = extract_metadata(url).await;

    let temp_dir = tempfile::tempdir().context("create temp dir")?;
    let wav_path = temp_dir.path().join("audio.wav");

    download_audio(url, &wav_path)
        .await
        .context("audio download via yt-dlp/ffmpeg")?;

    let backend = default_backend();
    if !backend.is_available() {
        anyhow::bail!(
            "No ASR backend available. Run `nab models fetch fluidaudio` first \
             (macOS Apple Silicon) or `nab models fetch sherpa-onnx` (all platforms)."
        );
    }

    let opts = TranscribeOptions {
        language: language.map(String::from),
        word_timestamps: true,
        diarize,
        ..Default::default()
    };

    info!(url, backend = backend.name(), "transcribing media");
    let result = backend
        .transcribe(&wav_path, opts)
        .await
        .context("transcription failed")?;

    let markdown = format_transcript_markdown(&metadata, &result);

    Ok(MediaFetchResult {
        markdown,
        metadata,
        transcription: result,
    })
}

// ─── Internals ─────────────────────────────────────────────────────────────────

/// Attempt to extract title, uploader, and duration from `url` via yt-dlp.
///
/// All fields are `None` on failure — metadata extraction is best-effort.
async fn extract_metadata(url: &str) -> MediaMetadata {
    let output = Command::new("yt-dlp")
        .args([
            "--no-playlist",
            "--skip-download",
            "--print",
            "%(title)s\n%(uploader)s\n%(duration_string)s",
            url,
        ])
        .output()
        .await;

    let stdout = match output {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).into_owned(),
        Ok(o) => {
            warn!(
                "yt-dlp metadata failed: {}",
                String::from_utf8_lossy(&o.stderr).trim()
            );
            return MediaMetadata {
                title: None,
                uploader: None,
                duration_string: None,
                url: url.to_owned(),
            };
        }
        Err(e) => {
            warn!("yt-dlp not found or spawn failed: {e}");
            return MediaMetadata {
                title: None,
                uploader: None,
                duration_string: None,
                url: url.to_owned(),
            };
        }
    };

    let mut lines = stdout.lines();
    let title = lines
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "NA")
        .map(String::from);
    let uploader = lines
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "NA")
        .map(String::from);
    let duration_string = lines
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "NA")
        .map(String::from);

    MediaMetadata {
        title,
        uploader,
        duration_string,
        url: url.to_owned(),
    }
}

/// Download audio from `url` to `wav_path` (16 kHz mono WAV).
///
/// Tries `yt-dlp` first with browser cookies for sites that require auth
/// (`YouTube` `PO` token, `Spotify`, etc.). Falls back to
/// `uvx --from "yt-dlp[default]" yt-dlp` when the system `yt-dlp` binary is absent.
async fn download_audio(url: &str, wav_path: &Path) -> Result<()> {
    let temp_base = wav_path
        .parent()
        .context("wav_path has no parent directory")?;
    let temp_audio = temp_base.join("audio_raw.%(ext)s");

    // Build base yt-dlp args: best audio, save as temp_audio.
    let common_args: &[&str] = &[
        "--no-playlist",
        "-f",
        "bestaudio",
        "--cookies-from-browser",
        "brave",
        "-o",
        temp_audio.to_str().context("non-UTF-8 temp path")?,
        url,
    ];

    let ytdlp_status = run_ytdlp("yt-dlp", common_args).await;

    if ytdlp_status.is_err() {
        info!("system yt-dlp failed, retrying via uvx");
        // uvx wraps: uvx --from "yt-dlp[default]" yt-dlp <args>
        let mut uvx_args = vec!["--from", "yt-dlp[default]", "yt-dlp"];
        uvx_args.extend(common_args);
        run_ytdlp("uvx", &uvx_args)
            .await
            .context("yt-dlp via uvx also failed")?;
    }

    // Find the file yt-dlp produced (extension is unknown ahead of time).
    let downloaded = find_downloaded_audio(temp_base)
        .context("no audio file produced by yt-dlp — check URL and yt-dlp installation")?;

    convert_to_wav(&downloaded, wav_path).await
}

/// Invoke `binary` with `args` and return `Ok(())` if it exits successfully.
async fn run_ytdlp(binary: &str, args: &[&str]) -> Result<()> {
    let status = Command::new(binary)
        .args(args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await
        .with_context(|| format!("spawn {binary}"))?;

    if status.success() {
        Ok(())
    } else {
        Err(anyhow::anyhow!("{binary} exited with {status}"))
    }
}

/// Find the audio file written by yt-dlp in `dir` (skips `audio.wav` itself).
fn find_downloaded_audio(dir: &Path) -> Option<std::path::PathBuf> {
    std::fs::read_dir(dir).ok()?.find_map(|entry| {
        let path = entry.ok()?.path();
        let name = path.file_name()?.to_str()?;
        // Exclude our own output file and the raw template.
        if name == "audio.wav" || name.contains("audio_raw.%(ext)s") {
            return None;
        }
        if name.starts_with("audio_raw.") && path.is_file() {
            return Some(path);
        }
        None
    })
}

/// Convert any audio file to 16 kHz mono WAV via ffmpeg.
async fn convert_to_wav(input: &Path, output: &Path) -> Result<()> {
    let status = Command::new("ffmpeg")
        .args([
            "-i",
            input.to_str().context("non-UTF-8 input path")?,
            "-ar",
            "16000",
            "-ac",
            "1",
            "-c:a",
            "pcm_s16le",
            output.to_str().context("non-UTF-8 output path")?,
            "-y",
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await
        .context("spawn ffmpeg")?;

    if status.success() {
        Ok(())
    } else {
        Err(anyhow::anyhow!("ffmpeg conversion failed: {status}"))
    }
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
    spawn_failed: bool,
    stderr: String,
}

/// The next step after a failed attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Retry {
    WithCookies,
    ViaUvx,
    GiveUp,
}

fn classify_stderr(_stderr: &str) -> FailureKind {
    unimplemented!()
}

fn next_attempt(_failure: &YtdlpFailure, _cookies_used: bool, _via_uvx: bool) -> Retry {
    unimplemented!()
}

/// Arguments for the single yt-dlp call that prints metadata and downloads audio.
fn ytdlp_args<'a>(_url: &'a str, _out: &'a str, _cookies: Option<&'a str>) -> Vec<&'a str> {
    unimplemented!()
}

fn parse_metadata(_stdout: &str, _url: &str) -> MediaMetadata {
    unimplemented!()
}

fn failure_message(_failure: &YtdlpFailure) -> String {
    unimplemented!()
}

/// An Apple Podcasts episode resolved through the iTunes lookup API.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AppleEpisode {
    audio_url: String,
    title: String,
    uploader: Option<String>,
}

/// `(podcast id, episode id)` from a `podcasts.apple.com/.../id<N>?i=<M>` URL.
fn parse_apple_ids(_url: &str) -> Option<(u64, u64)> {
    unimplemented!()
}

fn pick_apple_episode(_lookup_json: &str, _episode_id: u64) -> Option<AppleEpisode> {
    unimplemented!()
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
    let _ = writeln!(
        out,
        "**Model**: {} | **RTFx**: {:.0}×",
        result.model, result.rtfx
    );
    let _ = writeln!(out, "**Language**: {}", result.language);
    out.push_str("\n---\n\n## Transcript\n\n");

    // ── Segments ────────────────────────────────────────────────────────────
    for seg in &result.segments {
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

    // Trim trailing whitespace.
    let trimmed = out.trim_end();
    trimmed.to_owned()
}

/// Convert `seconds` (f64) to `M:SS` or `H:MM:SS` timestamp string.
fn format_seconds(seconds: f64) -> String {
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

    // ── yt-dlp attempt policy (MIK-11314) ─────────────────────────────────

    fn failed(stderr: &str) -> YtdlpFailure {
        YtdlpFailure {
            spawn_failed: false,
            stderr: stderr.to_string(),
        }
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
        assert!(args.contains(&"bestaudio"), "{args:?}");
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
            spawn_failed: true,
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
        let f = failed("ERROR: x\nWARNING: yt-dlp is outdated");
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
            spawn_failed: true,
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
