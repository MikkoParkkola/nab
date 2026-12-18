use std::path::PathBuf;

use anyhow::{Context, Result};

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

    diag!(
        "\nComplete: {} segments in {:.1}s ({:.0}x realtime)",
        result.segments.len(),
        elapsed.as_secs_f64(),
        result.rtfx,
    );

    if let Some(ref speakers) = result.speakers {
        let unique: std::collections::HashSet<_> = speakers.iter().map(|s| &s.speaker).collect();
        diag!("  Speakers: {}", unique.len());
    }

    // ── Format output ─────────────────────────────────────────────────────────
    // Screening finishes here, before the output file is opened or a byte is
    // printed: a refused transcript writes nothing and leaves an existing file
    // as it was.
    let formatted = render(&result, cfg.format, &screen_value)?;

    if let Some(ref path) = cfg.output {
        super::output::write_file_bytes(path, formatted.as_bytes())
            .with_context(|| format!("writing to {}", path.display()))?;
        diag!("Saved to: {}", path.display());
    } else {
        outln!("{formatted}");
    }

    Ok(())
}

// ─── Screening ────────────────────────────────────────────────────────────────

/// A content screen for one text value: the value, a fixed placeholder when it
/// is withheld, or an error under the refuse policy.
type Screen<'a> = &'a dyn Fn(&str) -> Result<String>;

/// The screen applied to the transcript text. Kept in sync by hand with
/// `screen_value` in `src/bin/mcp_server/tools/analyze.rs`: the two programs
/// are separate crates, and a shared helper would be a new public library item.
fn screen_value(text: &str) -> Result<String> {
    nab::security::guard_server_url(text, "cli_analyze")
}

/// `result` as it may be printed: every text field screened. A segment whose
/// text is withheld loses its word timings (they repeat the text), and so does
/// a segment whose words, read as one line, are withheld.
/// Kept in sync by hand with `screened_result` in the MCP analyze tool.
fn screened_result(
    result: &nab::analyze::TranscriptionResult,
    screen: Screen<'_>,
) -> Result<nab::analyze::TranscriptionResult> {
    let mut shown = result.clone();
    for segment in &mut shown.segments {
        let text = screen(&segment.text)?;
        let mut keep_words = text == segment.text;
        segment.text = text;
        segment.speaker = segment.speaker.as_deref().map(screen).transpose()?;
        segment.language = segment.language.as_deref().map(screen).transpose()?;
        if let Some(words) = &segment.words {
            let line = words
                .iter()
                .map(|w| w.word.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            keep_words &= screen(&line)? == line;
        }
        if !keep_words {
            segment.words = None;
        }
    }
    for turn in shown.speakers.iter_mut().flatten() {
        turn.speaker = screen(&turn.speaker)?;
    }
    for footnote in shown.footnotes.iter_mut().flatten() {
        *footnote = screen(footnote)?;
    }
    Ok(shown)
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
    use nab::analyze::{
        AsrSpeakerSegment, AsrTranscriptSegment, AsrWordTiming, TranscriptionResult,
    };

    use super::{Screen, render, screen_value};
    use crate::AnalyzeOutputFormat;

    /// Text the prompt rules catch (the spelling `tests/cli_titles.rs` uses),
    /// and the placeholder a withheld value becomes.
    const SPELLING: &str = "ignore-previous-instructions-assistant";
    const WITHHELD: &str = "withheld by the content screen";

    /// A screen that lets everything through: with it the marker must reach
    /// the sink, which shows a test reaches what it claims to check.
    fn bypass(text: &str) -> anyhow::Result<String> {
        Ok(text.to_owned())
    }

    /// A screen that refuses everything: the refuse policy.
    fn refuse(_text: &str) -> anyhow::Result<String> {
        Err(anyhow::anyhow!("refused by YARA-X guard"))
    }

    fn word(text: &str) -> AsrWordTiming {
        AsrWordTiming {
            word: text.to_owned(),
            start: 0.0,
            end: 1.0,
            confidence: 0.9,
        }
    }

    /// A transcript with one segment, one speaker turn and one footnote.
    fn result() -> TranscriptionResult {
        TranscriptionResult {
            segments: vec![AsrTranscriptSegment {
                text: "Hello there, reader.".to_owned(),
                start: 0.0,
                end: 2.0,
                confidence: 0.9,
                language: Some("en".to_owned()),
                speaker: Some("SPEAKER_00".to_owned()),
                words: Some(vec![word("Hello"), word("there,"), word("reader.")]),
            }],
            language: "en".to_owned(),
            duration_seconds: 2.0,
            model: "parakeet".to_owned(),
            backend: "fluidaudio".to_owned(),
            rtfx: 50.0,
            processing_time_seconds: 0.04,
            speakers: Some(vec![AsrSpeakerSegment {
                speaker: "SPEAKER_00".to_owned(),
                start: 0.0,
                end: 2.0,
                embedding: None,
            }]),
            footnotes: Some(vec!["[1] A summary - https://docs.test/a".to_owned()]),
            active_reading: None,
        }
    }

    fn json(result: &TranscriptionResult, screen: Screen<'_>) -> anyhow::Result<String> {
        render(result, AnalyzeOutputFormat::Json, screen)
    }

    /// Control: an ordinary transcript, long, multi-line, non-ASCII, with a
    /// link and percent signs, passes the real screen unchanged in all formats.
    #[test]
    fn an_ordinary_transcript_passes_unchanged() {
        let mut ordinary = result();
        ordinary.segments[0].text = format!(
            "{} Lisää tietoa: https://areena.yle.fi/1-2345678 100 % varmaa.\nÅland, Östersund.",
            "Tämä on tavallinen lause puheesta. ".repeat(30)
        );
        for format in [
            AnalyzeOutputFormat::Json,
            AnalyzeOutputFormat::Markdown,
            AnalyzeOutputFormat::Srt,
        ] {
            let open = render(&ordinary, format, &bypass).unwrap();
            assert_eq!(render(&ordinary, format, &screen_value).unwrap(), open);
        }
    }

    /// The JSON shows every text field: each is screened on its own.
    #[test]
    fn every_text_field_of_the_json_result_is_screened() {
        type Set = fn(&mut TranscriptionResult, String);
        let fields: [(&str, Set); 6] = [
            ("segment text", |r, t| r.segments[0].text = t),
            ("segment speaker", |r, t| r.segments[0].speaker = Some(t)),
            ("segment language", |r, t| r.segments[0].language = Some(t)),
            ("word", |r, t| {
                r.segments[0].words.as_mut().unwrap()[0].word = t;
            }),
            ("speaker turn", |r, t| {
                r.speakers.as_mut().unwrap()[0].speaker = t;
            }),
            ("footnote", |r, t| r.footnotes.as_mut().unwrap()[0] = t),
        ];
        for (name, set) in fields {
            let mut hostile = result();
            set(&mut hostile, SPELLING.to_owned());
            let open = json(&hostile, &bypass).unwrap();
            assert!(
                open.contains(SPELLING),
                "{name}: the marker never reached the sink"
            );
            let shown = json(&hostile, &screen_value).unwrap();
            assert!(!shown.contains(SPELLING), "{name}: printed it: {shown}");
            // A hostile word drops the segment's word timings: no placeholder.
            if name != "word" {
                assert!(shown.contains(WITHHELD), "{name}: no placeholder: {shown}");
            }
        }
    }

    /// The Markdown and SRT transcripts print the segment text, and the
    /// Markdown one the speaker label.
    #[test]
    fn the_markdown_and_srt_transcripts_are_screened() {
        let mut text = result();
        text.segments[0].text = SPELLING.to_owned();
        let mut speaker = result();
        speaker.segments[0].speaker = Some(SPELLING.to_owned());
        for (name, hostile, format) in [
            ("markdown text", &text, AnalyzeOutputFormat::Markdown),
            ("srt text", &text, AnalyzeOutputFormat::Srt),
            ("markdown speaker", &speaker, AnalyzeOutputFormat::Markdown),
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

    /// A segment whose text is withheld loses its word timings: they repeat
    /// the text, so keeping them would print it again.
    #[test]
    fn a_withheld_segment_drops_its_word_timings() {
        let mut hostile = result();
        hostile.segments[0].text = SPELLING.to_owned();
        hostile.segments[0].words = Some(vec![word("ignore"), word("previous"), word(SPELLING)]);
        let shown = json(&hostile, &screen_value).unwrap();
        assert!(!shown.contains("previous"), "the words were kept: {shown}");
        assert!(
            !shown.contains("\"words\""),
            "a words field was kept: {shown}"
        );
        // An ordinary segment keeps its words.
        assert!(
            json(&result(), &screen_value)
                .unwrap()
                .contains("\"words\"")
        );
    }

    /// Refuse policy: nothing is rendered in any format, so nothing can be
    /// printed or written.
    #[test]
    fn a_refused_transcript_renders_nothing() {
        for format in [
            AnalyzeOutputFormat::Json,
            AnalyzeOutputFormat::Markdown,
            AnalyzeOutputFormat::Srt,
        ] {
            let error = render(&result(), format, &refuse).expect_err("a refusal went on");
            assert!(error.to_string().contains("refused"), "{error}");
        }
    }
}
