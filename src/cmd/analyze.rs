// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
use std::path::PathBuf;

use anyhow::{Context, Result};

use super::screen_transcript::{Screen, screened_result};
use crate::AnalyzeOutputFormat;

/// Configuration for the `nab analyze` command.
#[allow(clippy::struct_excessive_bools)]
pub struct AnalyzeConfig {
    pub video: String,
    pub audio_only: bool,
    pub diarize: bool,
    pub format: AnalyzeOutputFormat,
    pub output: Option<PathBuf>,
    /// Reserved for Phase 4 Claude Vision API integration.
    pub api_key: Option<String>,
    /// Optional BCP-47 language hint (e.g. `"fi"`, `"en"`, `"zh"`).
    pub language: Option<String>,
    /// When `true`, log a notice that active reading requires the MCP server.
    ///
    /// The CLI cannot perform active reading because there is no MCP client
    /// to satisfy `sampling/createMessage`.  Setting this flag prints a helpful
    /// message rather than silently doing nothing.
    pub active_reading: bool,
}

/// Audio-only file extensions that bypass video frame extraction.
const AUDIO_EXTENSIONS: &[&str] = &[".wav", ".mp3", ".flac", ".m4a", ".aac", ".ogg"];

pub async fn cmd_analyze(cfg: &AnalyzeConfig) -> Result<()> {
    use nab::analyze::{AudioExtractor, TranscribeOptions, default_backend};
    // api_key is reserved for Phase 4 — suppress lint until then.
    let _ = cfg.api_key.as_deref();

    if cfg.active_reading {
        diag!(
            "Note: --active-reading is only available via the nab MCP server \
             (nab-mcp). The CLI cannot perform sampling/createMessage calls. \
             Proceeding with passive transcription."
        );
    }

    diag!("Analyzing: {}", cfg.video);

    // ── Auto-detect audio-only input ──────────────────────────────────────────
    let lower = cfg.video.to_lowercase();
    let is_audio_file = AUDIO_EXTENSIONS.iter().any(|ext| lower.ends_with(ext));
    let audio_only = cfg.audio_only || is_audio_file;

    if is_audio_file {
        diag!("  Detected audio-only file");
    }

    // ── Resolve audio path (extract if video) ─────────────────────────────────
    let input_path = std::path::Path::new(&cfg.video);
    // Held until this function returns, including the backend and transcribe errors.
    let temp_wav = if audio_only {
        None
    } else {
        diag!("  Extracting audio track via ffmpeg...");
        let temp = nab::analyze::TempWav::create().context("temp audio")?;
        AudioExtractor::new()
            .extract(input_path, temp.path())
            .await
            .context("ffmpeg audio extraction failed")?;
        Some(temp)
    };
    let audio_path = temp_wav.as_ref().map_or_else(
        || input_path.to_path_buf(),
        |temp| temp.path().to_path_buf(),
    );

    // ── Select backend ────────────────────────────────────────────────────────
    let backend = default_backend();
    diag!(
        "  Backend: {} (available={})",
        backend.name(),
        backend.is_available()
    );

    if !backend.is_available() {
        anyhow::bail!(
            "ASR backend '{}' is not available on this platform. \
             Install fluidaudiocli with `nab models fetch fluidaudio` or build from \
             https://github.com/FluidInference/FluidAudio",
            backend.name()
        );
    }

    if cfg.diarize {
        diag!("  Diarization: enabled");
    }

    // ── Transcribe ────────────────────────────────────────────────────────────
    let opts = TranscribeOptions {
        language: cfg.language.clone(),
        word_timestamps: true,
        diarize: cfg.diarize,
        max_duration_seconds: None,
        include_embeddings: false, // CLI does not expose embeddings; use MCP + match-speakers-with-hebb
    };

    let start = std::time::Instant::now();
    let result = backend
        .transcribe(&audio_path, opts)
        .await
        .context("transcription failed")?;
    let elapsed = start.elapsed();

    // ── Format output ─────────────────────────────────────────────────────────
    // Screening finishes before anything is announced, printed or opened: a
    // refused transcript prints nothing, not even the completion line, and
    // leaves an existing `-o` file as it was. The completion lines come after
    // screening and before the write, as they always came before it.
    let to_print = deliver(
        &result,
        cfg.format,
        &screen_value,
        cfg.output.as_deref(),
        || {
            diag!(
                "\nComplete: {} segments in {:.1}s ({:.0}x realtime)",
                result.segments.len(),
                elapsed.as_secs_f64(),
                result.rtfx,
            );

            if let Some(ref speakers) = result.speakers {
                let unique: std::collections::HashSet<_> =
                    speakers.iter().map(|s| &s.speaker).collect();
                diag!("  Speakers: {}", unique.len());
            }
        },
    )?;

    if let Some(ref path) = cfg.output {
        diag!("Saved to: {}", path.display());
    }
    if let Some(text) = to_print {
        outln!("{text}");
    }

    Ok(())
}

// ─── Screening ────────────────────────────────────────────────────────────────

/// The screen `nab analyze` applies to the transcript text; the shared
/// `screened_result` walks the fields (see `screen_transcript.rs`).
fn screen_value(text: &str) -> Result<String> {
    nab::security::guard_server_url(text, "cli_analyze")
}

/// Screen the transcript, announce it, then deliver it: `announce` runs once
/// screening has succeeded and before anything is written; the text is then
/// written to `path` (in place, as before) when one is given, otherwise
/// returned for stdout. The file is opened only after screening, so a refused
/// transcript leaves an existing file as it was and announces nothing.
fn deliver(
    result: &nab::analyze::TranscriptionResult,
    format: AnalyzeOutputFormat,
    screen: Screen<'_>,
    path: Option<&std::path::Path>,
    announce: impl FnOnce(),
) -> Result<Option<String>> {
    let formatted = render(result, format, screen)?;
    announce();
    match path {
        Some(path) => {
            std::fs::write(path, &formatted)
                .with_context(|| format!("writing to {}", path.display()))?;
            Ok(None)
        }
        None => Ok(Some(formatted)),
    }
}

/// The transcript in `format`, built from the screened result only.
fn render(
    result: &nab::analyze::TranscriptionResult,
    format: AnalyzeOutputFormat,
    screen: Screen<'_>,
) -> Result<String> {
    let result = screened_result(result, screen)?;
    Ok(match format {
        AnalyzeOutputFormat::Json => {
            serde_json::to_string_pretty(&result).context("JSON serialization failed")?
        }
        AnalyzeOutputFormat::Markdown => format_markdown(&result),
        AnalyzeOutputFormat::Srt => format_srt(&result),
    })
}

// ─── Output formatters ────────────────────────────────────────────────────────

/// Format `TranscriptionResult` as Markdown with speaker labels.
fn format_markdown(result: &nab::analyze::TranscriptionResult) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "# Transcript\n\n**Language**: {} | **Model**: {} | **RTFx**: {:.0}x\n",
        result.language, result.model, result.rtfx
    );
    for seg in &result.segments {
        let speaker = seg.speaker.as_deref().unwrap_or("");
        if speaker.is_empty() {
            let _ = writeln!(
                out,
                "**[{:.1}s–{:.1}s]** {}\n",
                seg.start, seg.end, seg.text
            );
        } else {
            let _ = writeln!(
                out,
                "**[{:.1}s–{:.1}s] {}:** {}\n",
                seg.start, seg.end, speaker, seg.text
            );
        }
    }
    out
}

/// Format `TranscriptionResult` as SRT subtitles.
fn format_srt(result: &nab::analyze::TranscriptionResult) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    for (i, seg) in result.segments.iter().enumerate() {
        let _ = writeln!(out, "{}", i + 1);
        let _ = writeln!(
            out,
            "{} --> {}",
            srt_timestamp(seg.start),
            srt_timestamp(seg.end)
        );
        let _ = writeln!(out, "{}\n", seg.text);
    }
    out
}

/// Format a time value in seconds as an SRT timestamp (`HH:MM:SS,mmm`).
fn srt_timestamp(secs: f64) -> String {
    let total_ms = std::time::Duration::try_from_secs_f64(secs.max(0.0))
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
    let ms = total_ms % 1000;
    let s = (total_ms / 1000) % 60;
    let m = (total_ms / 60_000) % 60;
    let h = total_ms / 3_600_000;
    format!("{h:02}:{m:02}:{s:02},{ms:03}")
}

#[cfg(test)]
mod tests {
    use super::{deliver, render, screen_value};
    use crate::AnalyzeOutputFormat;
    use crate::cmd::screen_transcript::fixtures::{
        SPELLING, WITHHELD, bypass, ordinary, refuse, result,
    };

    const FORMATS: [AnalyzeOutputFormat; 3] = [
        AnalyzeOutputFormat::Json,
        AnalyzeOutputFormat::Markdown,
        AnalyzeOutputFormat::Srt,
    ];

    /// Control: an ordinary transcript renders the same through the real
    /// screen as through a bypass, in every format.
    #[test]
    fn an_ordinary_transcript_renders_unchanged() {
        for format in FORMATS {
            let open = render(&ordinary(), format, &bypass).unwrap();
            assert_eq!(render(&ordinary(), format, &screen_value).unwrap(), open);
        }
    }

    /// The Markdown and SRT transcripts print the segment text, and the
    /// Markdown one the speaker label and the top-level language.
    #[test]
    fn the_markdown_and_srt_transcripts_are_screened() {
        let mut text = result();
        text.segments[0].text = SPELLING.to_owned();
        let mut speaker = result();
        speaker.segments[0].speaker = Some(SPELLING.to_owned());
        let mut language = result();
        language.language = SPELLING.to_owned();
        for (name, hostile, format) in [
            ("markdown text", &text, AnalyzeOutputFormat::Markdown),
            ("srt text", &text, AnalyzeOutputFormat::Srt),
            ("markdown speaker", &speaker, AnalyzeOutputFormat::Markdown),
            (
                "markdown language",
                &language,
                AnalyzeOutputFormat::Markdown,
            ),
        ] {
            let open = render(hostile, format, &bypass).unwrap();
            assert!(
                open.contains(SPELLING),
                "{name}: the marker never reached the sink"
            );
            let shown = render(hostile, format, &screen_value).unwrap();
            assert!(!shown.contains(SPELLING), "{name}: printed it: {shown}");
            assert!(shown.contains(WITHHELD), "{name}: no placeholder: {shown}");
        }
    }

    /// Refuse policy: nothing is rendered in any format, so nothing can be
    /// printed or written.
    #[test]
    fn a_refused_transcript_renders_nothing() {
        for format in FORMATS {
            let error = render(&result(), format, &refuse).expect_err("a refusal went on");
            assert!(error.to_string().contains("refused"), "{error}");
        }
    }

    /// A refused transcript leaves an existing `-o` file byte for byte as it
    /// was, and a redacted one is written without the marker.
    #[test]
    fn a_refused_transcript_leaves_an_existing_file_untouched() {
        let dir = tempfile::tempdir().expect("a directory");
        let path = dir.path().join("out.json");
        std::fs::write(&path, "a good earlier transcript").unwrap();
        let announced = std::cell::Cell::new(false);
        let error = deliver(
            &result(),
            AnalyzeOutputFormat::Json,
            &refuse,
            Some(&path),
            || announced.set(true),
        )
        .expect_err("a refusal went on");
        assert!(error.to_string().contains("refused"), "{error}");
        assert!(!announced.get(), "a refused transcript was announced");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "a good earlier transcript"
        );

        let mut hostile = result();
        hostile.segments[0].text = SPELLING.to_owned();
        deliver(
            &hostile,
            AnalyzeOutputFormat::Json,
            &screen_value,
            Some(&path),
            || {},
        )
        .unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(!written.contains(SPELLING), "wrote it: {written}");
        assert!(written.contains(WITHHELD), "no placeholder: {written}");
    }

    /// The completion lines come after screening and before the write: the
    /// announcement runs while the file still holds its old content.
    #[test]
    fn the_announcement_comes_after_screening_and_before_the_write() {
        let dir = tempfile::tempdir().expect("a directory");
        let path = dir.path().join("out.srt");
        std::fs::write(&path, "old").unwrap();
        let seen = std::cell::RefCell::new(String::new());
        deliver(
            &result(),
            AnalyzeOutputFormat::Srt,
            &bypass,
            Some(&path),
            || *seen.borrow_mut() = std::fs::read_to_string(&path).unwrap(),
        )
        .unwrap();
        assert_eq!(
            *seen.borrow(),
            "old",
            "the file was written before the announcement"
        );
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("Hello there")
        );
    }

    /// The file is written in place, as before: a hard link to it sees the new
    /// transcript.
    #[cfg(unix)]
    #[test]
    fn the_file_is_written_in_place() {
        let dir = tempfile::tempdir().expect("a directory");
        let path = dir.path().join("out.srt");
        let link = dir.path().join("link.srt");
        std::fs::write(&path, "old").unwrap();
        std::fs::hard_link(&path, &link).unwrap();
        deliver(
            &result(),
            AnalyzeOutputFormat::Srt,
            &bypass,
            Some(&path),
            || {},
        )
        .unwrap();
        assert!(
            std::fs::read_to_string(&link)
                .unwrap()
                .contains("Hello there")
        );
    }

    /// Without a path the text comes back for stdout.
    #[test]
    fn without_a_path_the_text_is_returned_for_stdout() {
        let text = deliver(&result(), AnalyzeOutputFormat::Srt, &bypass, None, || {}).unwrap();
        assert!(text.unwrap().contains("Hello there"));
    }
}
