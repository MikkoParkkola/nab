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
    // yt-dlp has no Apple Podcasts extractor; the iTunes lookup gives the audio URL.
    let apple = resolve_apple_episode(url).await?;

    let temp_dir = tempfile::tempdir().context("create temp dir")?;
    let wav_path = temp_dir.path().join("audio.wav");

    let metadata = if let Some(ep) = apple {
        // yt-dlp never sees the enclosure URL: nab downloads it itself.
        let raw = temp_dir.path().join("audio_raw.bin");
        download_apple_audio(&ep.audio_url, &raw).await?;
        convert_to_wav(&raw, &wav_path).await?;
        MediaMetadata {
            title: Some(ep.title),
            uploader: ep.uploader,
            duration_string: None,
            url: url.to_owned(),
        }
    } else {
        let mut m = download_audio(url, &wav_path)
            .await
            .context("audio download via yt-dlp/ffmpeg")?;
        m.url = url.to_owned();
        m
    };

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
    let launch = if e.kind() == std::io::ErrorKind::NotFound {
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

/// yt-dlp's words for a login, age or bot check, matched in `ERROR` lines only.
const LOGIN_PHRASES: &[&str] = &[
    "sign in to confirm",
    "requires login",
    "login required",
    "log in",
    "age-restricted",
    "confirm your age",
    "not a bot",
    "use --cookies",
];

/// Lowercased `stderr` with every URL token removed, so a keyword inside an
/// echoed URL never classifies a failure.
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
    if login {
        FailureKind::NeedsLogin
    } else if lines
        .iter()
        .any(|l| l.contains("is older than") || l.contains("outdated"))
    {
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

/// Arguments for the single yt-dlp call that prints metadata and downloads audio.
fn ytdlp_args<'a>(url: &'a str, out: &'a str, cookies: Option<&'a str>) -> Vec<&'a str> {
    let mut args = vec![
        "--no-playlist",
        "-f",
        "bestaudio",
        "--print",
        "%(title)s\n%(uploader)s\n%(duration_string)s",
        "--no-simulate",
    ];
    // The user's yt-dlp config may set cookie options; only the auth retry uses them.
    match cookies {
        Some(browser) => args.extend(["--cookies-from-browser", browser]),
        None => args.extend(["--no-cookies-from-browser", "--no-cookies"]),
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

/// Strip userinfo, query and fragment from every URL in `text`; a URL that
/// does not parse is replaced outright.
fn sanitize_urls(text: &str) -> String {
    fn token(t: &str) -> String {
        let Some(at) = t.find("://") else {
            return t.to_owned();
        };
        let start = t[..at]
            .rfind(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')))
            .map_or(0, |i| i + 1);
        let rest = &t[start..];
        let core = rest.trim_end_matches(|c: char| "'\")>],.;:".contains(c));
        let clean = match url::Url::parse(core) {
            Ok(mut u) => {
                let _ = u.set_username("");
                let _ = u.set_password(None);
                u.set_query(None);
                u.set_fragment(None);
                u.to_string()
            }
            Err(_) => "<url>".to_owned(),
        };
        format!("{}{clean}{}", &t[..start], &rest[core.len()..])
    }
    text.lines()
        .map(|l| l.split(' ').map(token).collect::<Vec<_>>().join(" "))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Largest Apple podcast enclosure nab will download (bytes).
const APPLE_AUDIO_MAX_BYTES: usize = 256 * 1024 * 1024;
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
    match cmd.args(args).output().await {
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
/// system `yt-dlp` falls back to `uvx --from "yt-dlp[default]" yt-dlp`.
async fn download_audio(url: &str, wav_path: &Path) -> Result<MediaMetadata> {
    let temp_base = wav_path
        .parent()
        .context("wav_path has no parent directory")?;
    let temp_audio = temp_base.join("audio_raw.%(ext)s");
    let out = temp_audio.to_str().context("non-UTF-8 temp path")?;

    let mut cookies: Option<&'static str> = None;
    let mut via_uvx = false;
    let mut outdated_noted = false;
    let mut earlier: Option<String> = None;
    let run = loop {
        let args = ytdlp_args(url, out, cookies);
        let failure = match run_ytdlp(via_uvx, &args).await {
            Ok(run) => {
                if !outdated_noted && classify_stderr(&run.stderr) == FailureKind::Outdated {
                    warn!("{OUTDATED_NOTICE}");
                }
                break run;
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

    // Find the file yt-dlp produced (extension is unknown ahead of time).
    let downloaded = find_downloaded_audio(temp_base)
        .context("no audio file produced by yt-dlp — check URL and yt-dlp installation")?;

    convert_to_wav(&downloaded, wav_path).await?;
    Ok(parse_metadata(&run.stdout, url))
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
    let client = AcceleratedClient::new()?;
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
async fn download_apple_audio(audio_url: &str, dest: &Path) -> Result<()> {
    let url = apple_audio_url(audio_url)?;
    let cfg = SafeFetchConfig {
        max_body_size: APPLE_AUDIO_MAX_BYTES,
        prefer_markdown: false,
        ..SafeFetchConfig::default()
    };
    let resp = AcceleratedClient::new()?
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
        "Apple episode audio exceeds the {APPLE_AUDIO_MAX_BYTES} byte cap"
    );
    tokio::fs::write(dest, &resp.body)
        .await
        .context("write Apple episode audio")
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
            launch: Launch::Ran,
            program: "yt-dlp",
            stderr: stderr.to_string(),
        }
    }

    // ── review round 1 findings ───────────────────────────────────────────

    #[test]
    fn first_attempt_overrides_config_cookies() {
        // F3: a user's yt-dlp config must not add cookies to the first attempt
        let args = ytdlp_args("https://youtu.be/x", "/tmp/a.%(ext)s", None);
        assert!(args.contains(&"--no-cookies-from-browser"), "{args:?}");
        assert!(args.contains(&"--no-cookies"), "{args:?}");
        let retry = ytdlp_args("https://youtu.be/x", "/tmp/a.%(ext)s", Some("firefox"));
        assert!(!retry.contains(&"--no-cookies-from-browser"), "{retry:?}");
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
        let gone = spawn_failure("yt-dlp", &Error::from(ErrorKind::NotFound));
        assert_eq!(next_attempt(&gone, false, false), Retry::ViaUvx);
        let denied = spawn_failure("yt-dlp", &Error::from(ErrorKind::PermissionDenied));
        assert_eq!(next_attempt(&denied, false, false), Retry::GiveUp);
        let uvx = spawn_failure("uvx", &Error::from(ErrorKind::PermissionDenied));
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
