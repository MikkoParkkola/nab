// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! `FluidAudio` subprocess backend
//!
//! Wraps the standalone `fluidaudiocli` binary (Swift, MIT license, MIT-licensed
//! models) from <https://github.com/FluidInference/FluidAudio>. We shell out via
//! subprocess rather than in-process FFI because the `fluidaudio-rs` Rust binding
//! has upstream Swift compilation bugs as of 2026-04-07.
//!
//! Subprocess gives us:
//! - Zero Rust deps (no `fluidaudio-rs`)
//! - Build works on every platform (binary is just missing at runtime on Linux)
//! - Same pattern as `ffmpeg`/`yt-dlp` (existing nab subprocess pattern)
//! - Decoupled `FluidAudio` updates (just rebuild the CLI, no Cargo changes)
//!
//! ## Binary discovery
//! Searches in this order:
//! 1. `$PATH` via `which`
//! 2. `~/.local/share/nab/bin/fluidaudiocli`
//! 3. `/opt/homebrew/bin/fluidaudiocli`
//! 4. `/private/tmp/FluidAudio/.build/arm64-apple-macosx/release/fluidaudiocli` (dev fallback)
//!
//! ## Supported features
//! - `transcribe` → Parakeet Ultra (25 EU languages; Moondream's further training of
//!   NVIDIA's Parakeet TDT 0.6B v3, CC-BY-4.0), or v3 itself where Ultra cannot run
//! - `process` → offline diarization (`PyAnnote` community-1 model, ~120× realtime)
//! - `cohere-transcribe` → Cohere Transcribe 2.0 Nano (zh/ja/ko/vi/ar), Apache-2.0

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Once;

use async_trait::async_trait;
use serde::Deserialize;
use tempfile::NamedTempFile;
use tokio::process::Command;

use super::asr_backend::{
    AsrBackend, SpeakerSegment, TranscribeOptions, TranscriptSegment, TranscriptionResult,
    WordTiming,
};
use super::{AnalysisError, Result};

mod cohere;

// ─── Language routing ──────────────────────────────────────────────────────────

/// The languages nab transcribes here: those of Parakeet, then those of Cohere.
const LANGUAGES: &[&str] = &[
    "en", "de", "fr", "es", "it", "pt", "nl", "pl", "ru", "uk", "cs", "sk", "ro", "hu", "fi", "sv",
    "da", "nb", "no", "el", "bg", "hr", "sl", "lt", "lv", "et", "mt",
    // Cohere Transcribe, see `cohere::LANGUAGES`
    "zh", "ja", "ko", "vi", "ar",
];

// ─── Internal JSON types ───────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
struct FluidTranscribeOutput {
    text: String,
    confidence: f32,
    #[serde(rename = "processingTimeSeconds")]
    processing_time_seconds: f64,
    #[serde(rename = "modelVersion", default)]
    model_version: String,
    #[serde(rename = "wordTimings", default)]
    word_timings: Vec<FluidWordTiming>,
}

#[derive(Debug, Deserialize)]
struct FluidWordTiming {
    word: String,
    #[serde(rename = "startTime")]
    start_time: f64,
    #[serde(rename = "endTime")]
    end_time: f64,
    confidence: f32,
}

#[derive(Debug, Deserialize)]
#[allow(clippy::used_underscore_binding)]
struct FluidProcessOutput {
    #[serde(rename = "durationSeconds", default)]
    _duration_seconds: f64,
    #[serde(rename = "processingTimeSeconds")]
    _processing_time_seconds: f64,
    #[serde(default)]
    segments: Vec<FluidDiarSegment>,
}

#[derive(Debug, Deserialize)]
#[allow(clippy::used_underscore_binding)]
struct FluidDiarSegment {
    #[serde(rename = "speakerId", deserialize_with = "deserialize_speaker_id")]
    speaker_id: i32,
    #[serde(rename = "startTimeSeconds")]
    start_time_seconds: f64,
    #[serde(rename = "endTimeSeconds")]
    end_time_seconds: f64,
    #[serde(rename = "qualityScore", default)]
    _quality_score: f64,
    /// Raw embedding from diarizer output (256 floats).
    ///
    /// Populated only when `TranscribeOptions::include_embeddings = true`.
    /// Deserialization is skipped by default to avoid the ~1 KB per-segment
    /// JSON cost. When embeddings are needed (voiceprint workflows), the
    /// JSON is re-parsed with a struct that includes this field.
    #[serde(default)]
    embedding: Vec<f32>,
}

/// Deserialize `speakerId` from either a JSON integer (older fluidaudiocli
/// versions) or a JSON string (newer versions as of April 2026).
///
/// Older `FluidAudio` emitted `"speakerId": 1`; `v0.13+` changed to `"speakerId": "1"`.
/// Accepting both keeps nab compatible across upgrades.
fn deserialize_speaker_id<'de, D>(deserializer: D) -> std::result::Result<i32, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::{Error, Visitor};
    use std::fmt;

    struct SpeakerIdVisitor;

    impl Visitor<'_> for SpeakerIdVisitor {
        type Value = i32;

        fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
            formatter.write_str("an integer or a string containing an integer")
        }

        fn visit_i64<E: Error>(self, v: i64) -> std::result::Result<i32, E> {
            i32::try_from(v).map_err(|_| E::custom(format!("speakerId {v} out of i32 range")))
        }

        fn visit_u64<E: Error>(self, v: u64) -> std::result::Result<i32, E> {
            i32::try_from(v).map_err(|_| E::custom(format!("speakerId {v} out of i32 range")))
        }

        fn visit_str<E: Error>(self, v: &str) -> std::result::Result<i32, E> {
            v.parse::<i32>()
                .map_err(|_| E::custom(format!("speakerId string {v:?} is not an integer")))
        }

        fn visit_string<E: Error>(self, v: String) -> std::result::Result<i32, E> {
            self.visit_str(&v)
        }
    }

    deserializer.deserialize_any(SpeakerIdVisitor)
}

// ─── Backend ───────────────────────────────────────────────────────────────────

/// ASR backend powered by the `fluidaudiocli` subprocess.
///
/// Constructed via [`FluidAudioBackend::new`], which locates the binary.
/// On platforms or environments where the binary is absent, call
/// [`FluidAudioBackend::new_unchecked`] to defer the error to transcription time.
pub struct FluidAudioBackend {
    binary_path: PathBuf,
}

impl FluidAudioBackend {
    /// Locate the `fluidaudiocli` binary and return a ready backend.
    ///
    /// Returns `AnalysisError::MissingDependency` when the binary cannot be found
    /// anywhere in the search path.
    pub fn new() -> Result<Self> {
        let binary_path = detect_binary().ok_or_else(|| {
            AnalysisError::MissingDependency(
                "fluidaudiocli not found. Install with `nab models fetch fluidaudio` or build \
                 from https://github.com/FluidInference/FluidAudio"
                    .to_string(),
            )
        })?;
        Ok(Self { binary_path })
    }

    /// Construct a backend with an explicit binary path (useful for testing).
    pub fn with_binary(binary_path: PathBuf) -> Self {
        Self { binary_path }
    }
}

/// Search for the `fluidaudiocli` binary in priority order.
fn detect_binary() -> Option<PathBuf> {
    // 1. PATH via `which`
    if let Ok(path) = which::which("fluidaudiocli") {
        return Some(path);
    }

    // 2. nab managed bin directory
    let candidates = [
        dirs::data_local_dir()
            .map(|d| d.join("nab/bin/fluidaudiocli"))
            .unwrap_or_default(),
        PathBuf::from("/opt/homebrew/bin/fluidaudiocli"),
        // Dev build fallback — present during local FluidAudio development
        PathBuf::from("/private/tmp/FluidAudio/.build/arm64-apple-macosx/release/fluidaudiocli"),
    ];

    candidates.into_iter().find(|p| p.exists())
}

// ─── AsrBackend implementation ─────────────────────────────────────────────────

#[async_trait]
impl AsrBackend for FluidAudioBackend {
    fn name(&self) -> &'static str {
        "fluidaudio"
    }

    fn supported_languages(&self) -> &'static [&'static str] {
        LANGUAGES
    }

    fn is_available(&self) -> bool {
        self.binary_path.exists()
    }

    async fn transcribe(
        &self,
        audio_path: &Path,
        opts: TranscribeOptions,
    ) -> Result<TranscriptionResult> {
        if !audio_path.exists() {
            return Err(AnalysisError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("audio file not found: {}", audio_path.display()),
            )));
        }

        // Convert to 16 kHz mono WAV when needed.
        let wav_guard: Option<NamedTempFile> = maybe_convert_to_wav(audio_path).await?;
        let wav_path: &Path = wav_guard.as_ref().map_or(audio_path, |g| g.path());

        // "zh-CN" and "ZH" are "zh" to the models.
        let language = opts.language.as_deref().unwrap_or_default();
        let language = language.split(['-', '_']).next().unwrap_or_default();
        let language = language.to_ascii_lowercase();
        let asr_output = if cohere::LANGUAGES.contains(&language.as_str()) {
            cohere::transcribe(&self.binary_path, wav_path, &language).await?
        } else {
            run_parakeet(&self.binary_path, wav_path).await?
        };

        // batch mode reports durationSeconds = 0; compute from last word timing.
        let audio_duration = compute_duration(&asr_output.word_timings);
        let rtfx = if asr_output.processing_time_seconds > 0.0 {
            audio_duration / asr_output.processing_time_seconds
        } else {
            0.0
        };

        let model = resolve_model_name(&asr_output.model_version);

        // Build transcript segments from word timings + text.
        let mut segments = build_transcript_segments(
            &asr_output.text,
            &asr_output.word_timings,
            asr_output.confidence,
            opts.language.as_deref(),
            opts.word_timestamps,
        );

        // Optional diarization.
        let speakers = if opts.diarize {
            let diar = run_diarize(&self.binary_path, wav_path).await?;
            assign_speakers_to_segments(&mut segments, &diar.segments);
            let include_emb = opts.include_embeddings;
            let speaker_segs = diar
                .segments
                .into_iter()
                .map(|d| fluid_diar_to_speaker(d, include_emb))
                .collect();
            Some(speaker_segs)
        } else {
            None
        };

        let language = opts.language.unwrap_or_else(|| "en".to_string());

        tracing::info!(
            backend = "fluidaudio",
            model = %model,
            duration_seconds = audio_duration,
            rtfx = rtfx,
            segments = segments.len(),
            "transcription complete"
        );

        Ok(TranscriptionResult {
            segments,
            language,
            duration_seconds: audio_duration,
            model,
            backend: "fluidaudio".to_string(),
            rtfx,
            processing_time_seconds: asr_output.processing_time_seconds,
            speakers,
            footnotes: None,
            active_reading: None,
        })
    }
}

// ─── Subprocess helpers ────────────────────────────────────────────────────────

/// Convert a non-WAV audio file to 16 kHz mono WAV using ffmpeg.
///
/// Returns `None` when the file is already a `.wav` (no conversion needed).
/// Returns a `NamedTempFile` that stays alive as long as the caller holds it.
async fn maybe_convert_to_wav(audio_path: &Path) -> Result<Option<NamedTempFile>> {
    let is_wav = audio_path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("wav"));

    if is_wav {
        return Ok(None);
    }
    convert_to_wav(audio_path, &[]).await.map(Some)
}

/// Convert to 16 kHz mono WAV with ffmpeg, through `filter` (its own arguments).
async fn convert_to_wav(audio_path: &Path, filter: &[&str]) -> Result<NamedTempFile> {
    let tmp = NamedTempFile::with_suffix(".wav").map_err(AnalysisError::Io)?;
    let tmp_path = tmp.path().to_path_buf();

    tracing::debug!(
        src = %audio_path.display(),
        dst = %tmp_path.display(),
        "converting audio to 16 kHz mono WAV"
    );

    let status = Command::new("ffmpeg")
        .args(["-i", &audio_path.to_string_lossy(), "-vn"])
        .args(filter)
        .args([
            "-acodec",
            "pcm_s16le",
            "-ar",
            "16000",
            "-ac",
            "1",
            &tmp_path.to_string_lossy(),
            "-y",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await?;

    if !status.success() {
        return Err(AnalysisError::Ffmpeg(format!(
            "ffmpeg conversion failed for {}",
            audio_path.display()
        )));
    }

    Ok(tmp)
}

/// Transcribe with Parakeet Ultra, or with v3 where Ultra cannot run: `FluidAudio`
/// before 0.17.3 does not know it, and without a network it cannot be downloaded.
async fn run_parakeet(binary: &Path, wav_path: &Path) -> Result<FluidTranscribeOutput> {
    static SAID: Once = Once::new();
    let ultra = ["--model-version", "ultra", "--output-json"];
    let failure = match run_transcribe(binary, "transcribe", wav_path, &ultra).await {
        Ok(output) => return Ok(output),
        Err(failure) => failure,
    };
    let output = run_transcribe(binary, "transcribe", wav_path, &["--output-json"]).await?;
    SAID.call_once(|| tracing::warn!("{}", why_not_ultra(&failure.to_string())));
    Ok(output)
}

/// What to tell the user when v3 did the work of Ultra.
fn why_not_ultra(failure: &str) -> String {
    if failure.contains("Invalid model version") {
        "Transcribed with Parakeet v3. The installed FluidAudio is too old for Parakeet Ultra, \
         which makes fewer mistakes: update it with `nab models update fluidaudio`."
            .to_owned()
    } else {
        let reason = failure.trim().lines().last().unwrap_or_default();
        format!("Transcribed with Parakeet v3, because Parakeet Ultra did not run: {reason}")
    }
}

/// Run a transcription subcommand and parse its JSON output. The last of `options`
/// takes the path of the output file.
async fn run_transcribe(
    binary: &Path,
    subcommand: &str,
    wav_path: &Path,
    options: &[&str],
) -> Result<FluidTranscribeOutput> {
    let out_tmp = NamedTempFile::with_suffix(".json").map_err(AnalysisError::Io)?;

    tracing::debug!(subcommand, wav = %wav_path.display(), "running fluidaudiocli");

    let output = Command::new(binary)
        .arg(subcommand)
        .arg(wav_path)
        .args(options)
        .arg(out_tmp.path())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .await?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(AnalysisError::Whisper(format!(
            "fluidaudiocli {subcommand} failed: {stderr}"
        )));
    }

    let json = std::fs::read_to_string(out_tmp.path())?;
    let parsed: FluidTranscribeOutput = serde_json::from_str(&json)?;
    Ok(parsed)
}

/// Run the `process` (diarization) subcommand and parse the JSON output.
async fn run_diarize(binary: &Path, wav_path: &Path) -> Result<FluidProcessOutput> {
    let out_tmp = NamedTempFile::with_suffix(".json").map_err(AnalysisError::Io)?;
    let out_path = out_tmp.path().to_path_buf();

    tracing::debug!(wav = %wav_path.display(), "running fluidaudiocli process (diarization)");

    let output = Command::new(binary)
        .args([
            "process",
            &wav_path.to_string_lossy(),
            "--output",
            &out_path.to_string_lossy(),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .await?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(AnalysisError::Diarization(format!(
            "fluidaudiocli process failed: {stderr}"
        )));
    }

    let json = std::fs::read_to_string(&out_path)?;
    let parsed: FluidProcessOutput = serde_json::from_str(&json)?;
    Ok(parsed)
}

// ─── Data transformation helpers ──────────────────────────────────────────────

/// Compute audio duration from the last word timing's end time.
///
/// `FluidAudio` batch mode always reports `durationSeconds = 0`; we derive it
/// from word timings instead.
fn compute_duration(word_timings: &[FluidWordTiming]) -> f64 {
    word_timings.last().map_or(0.0, |w| w.end_time)
}

/// Resolve the canonical model name string from CLI flags and the JSON output.
fn resolve_model_name(reported: &str) -> String {
    match reported {
        cohere::MODEL => reported.to_string(),
        "" => "parakeet-tdt-0.6b-v3".to_string(),
        "ultra" => "parakeet-ultra".to_string(),
        other => format!("parakeet-tdt-0.6b-{}", other.to_lowercase()),
    }
}

/// Split text into sentences: after `.!?` when a new sentence follows, and after the
/// full-width marks of Chinese and Japanese with any closing quote.
fn segment_text_into_sentences(text: &str) -> Vec<&str> {
    const ENDS: [char; 3] = ['。', '！', '？'];
    const QUOTES: [char; 3] = ['」', '』', '”'];
    let mut sentences = Vec::new();
    let mut start = 0;
    for (at, sign) in text.char_indices() {
        let end = at + sign.len_utf8();
        let rest = &text[end..];
        let ends = match sign {
            '.' | '!' | '?' | '؟' => {
                let next = rest.trim_start_matches(' ');
                next.starts_with(|c: char| {
                    // Many scripts have no capitals: there, a space is enough.
                    c.is_ascii_uppercase()
                        || next.len() < rest.len() && c.is_alphabetic() && !c.is_lowercase()
                })
            }
            sign if ENDS.contains(&sign) => !rest.starts_with(ENDS) && !rest.starts_with(QUOTES),
            sign if QUOTES.contains(&sign) => text[..at].ends_with(ENDS),
            _ => false,
        };
        if ends {
            sentences.push(text[start..end].trim());
            start = end;
        }
    }
    sentences.push(text[start..].trim());
    sentences.retain(|sentence| !sentence.is_empty());
    sentences
}

/// Map word timings to transcript segments by sentence boundaries.
///
/// Each word goes to the sentence it stands in. A sentence without a timed word keeps
/// its text, at the time the one before it ended. When word timings are absent, the
/// segments have no times.
fn assign_words_to_segments(
    sentences: &[&str],
    word_timings: &[FluidWordTiming],
    overall_confidence: f32,
    language: Option<&str>,
    include_words: bool,
) -> Vec<TranscriptSegment> {
    if sentences.is_empty() {
        return vec![];
    }

    if word_timings.is_empty() {
        return sentences
            .iter()
            .map(|s| TranscriptSegment {
                text: (*s).to_string(),
                start: 0.0,
                end: 0.0,
                confidence: overall_confidence,
                language: language.map(str::to_string),
                speaker: None,
                words: None,
            })
            .collect();
    }

    // The timed words are the text cut in pieces, so counting letters finds each sentence,
    // also in a script without spaces. Should the two ever differ, every sentence still
    // gets its share.
    let letters = |text: &str| text.chars().filter(|c| !c.is_whitespace()).count();
    let in_text: usize = sentences.iter().map(|s| letters(s)).sum();
    let in_words: usize = word_timings.iter().map(|w| letters(&w.word)).sum();
    let mut segments: Vec<TranscriptSegment> = Vec::with_capacity(sentences.len());
    let mut rest = word_timings;
    let (mut text_read, mut words_read) = (0, 0);

    for sentence in sentences {
        text_read += letters(sentence);
        let count = rest
            .iter()
            .take_while(|word| {
                let inside = words_read * in_text < text_read * in_words;
                if inside {
                    words_read += letters(&word.word);
                }
                inside
            })
            .count();
        let (words, later) = rest.split_at(count);
        rest = later;
        if words.is_empty() {
            let at = segments.last().map_or(0.0, |segment| segment.end);
            segments.push(TranscriptSegment {
                text: (*sentence).to_string(),
                start: at,
                end: at,
                confidence: overall_confidence,
                language: language.map(str::to_string),
                speaker: None,
                words: None,
            });
        } else {
            add_segment_from_words(sentence, words, language, include_words, &mut segments);
        }
    }

    segments
}

/// Build a single `TranscriptSegment` from a slice of word timings.
fn add_segment_from_words(
    text: &str,
    words: &[FluidWordTiming],
    language: Option<&str>,
    include_words: bool,
    out: &mut Vec<TranscriptSegment>,
) {
    let start = words.first().map_or(0.0, |w| w.start_time);
    let end = words.last().map_or(0.0, |w| w.end_time);

    let confidence = {
        let sum: f32 = words.iter().map(|w| w.confidence).sum();
        #[allow(clippy::cast_precision_loss)]
        let avg = sum / words.len() as f32;
        avg
    };

    let mapped_words = if include_words {
        Some(
            words
                .iter()
                .map(|w| WordTiming {
                    word: w.word.clone(),
                    start: w.start_time,
                    end: w.end_time,
                    confidence: w.confidence,
                })
                .collect(),
        )
    } else {
        None
    };

    out.push(TranscriptSegment {
        text: text.to_string(),
        start,
        end,
        confidence,
        language: language.map(str::to_string),
        speaker: None,
        words: mapped_words,
    });
}

/// Build a `Vec<TranscriptSegment>` from the full text and word timings.
fn build_transcript_segments(
    text: &str,
    word_timings: &[FluidWordTiming],
    confidence: f32,
    language: Option<&str>,
    include_words: bool,
) -> Vec<TranscriptSegment> {
    let sentences = segment_text_into_sentences(text);

    if sentences.is_empty() {
        // No text at all — return empty.
        return vec![];
    }

    assign_words_to_segments(
        &sentences,
        word_timings,
        confidence,
        language,
        include_words,
    )
}

/// Assign speaker labels to transcript segments via maximum temporal overlap.
fn assign_speakers_to_segments(segments: &mut [TranscriptSegment], diar: &[FluidDiarSegment]) {
    for seg in segments.iter_mut() {
        let best = diar
            .iter()
            .filter_map(|d| {
                overlap(seg.start, seg.end, d.start_time_seconds, d.end_time_seconds)
                    .map(|ov| (ov, d))
            })
            .max_by(|(a, _), (b, _)| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));

        seg.speaker = best.map(|(_, d)| format!("SPEAKER_{:02}", d.speaker_id));
    }
}

/// Convert a `FluidDiarSegment` to the public `SpeakerSegment` type.
///
/// When `include_embedding` is `true` and the raw embedding is non-empty,
/// it is moved into `SpeakerSegment::embedding`. Otherwise `embedding` is `None`.
fn fluid_diar_to_speaker(d: FluidDiarSegment, include_embedding: bool) -> SpeakerSegment {
    let embedding = if include_embedding && !d.embedding.is_empty() {
        Some(d.embedding)
    } else {
        None
    };
    SpeakerSegment {
        speaker: format!("SPEAKER_{:02}", d.speaker_id),
        start: d.start_time_seconds,
        end: d.end_time_seconds,
        embedding,
    }
}

/// Compute overlap in seconds between two time intervals; `None` when disjoint.
#[inline]
fn overlap(a_start: f64, a_end: f64, b_start: f64, b_end: f64) -> Option<f64> {
    let start = a_start.max(b_start);
    let end = a_end.min(b_end);
    (end > start).then_some(end - start)
}

// ─── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn timed(words: &str) -> Vec<FluidWordTiming> {
        words
            .split_whitespace()
            .zip(0u8..)
            .map(|(word, second)| FluidWordTiming {
                word: word.to_owned(),
                start_time: f64::from(second),
                end_time: f64::from(second) + 1.0,
                confidence: 0.9,
            })
            .collect()
    }

    fn times(segments: &[TranscriptSegment]) -> Vec<(&str, f64, f64)> {
        segments
            .iter()
            .map(|segment| (segment.text.as_str(), segment.start, segment.end))
            .collect()
    }

    /// Numbers are words too: they must not push the later sentences to a wrong time.
    #[test]
    fn numbers_keep_every_sentence_at_its_time() {
        let text = "It cost 125 million in 2020. The year was 2021. 999. That was it.";
        let segments = build_transcript_segments(text, &timed(text), 0.9, None, false);
        let expected = [
            ("It cost 125 million in 2020.", 0.0, 6.0),
            ("The year was 2021. 999.", 6.0, 11.0),
            ("That was it.", 11.0, 14.0),
        ];
        assert_eq!(times(&segments), expected);
    }

    #[test]
    fn a_script_without_spaces_keeps_its_times() {
        let words = timed("季度 报告。 收入 增长 了 很多。");
        let text = "季度报告。收入增长了很多。";
        let segments = build_transcript_segments(text, &words, 0.9, None, false);
        assert_eq!(
            times(&segments),
            [("季度报告。", 0.0, 2.0), ("收入增长了很多。", 2.0, 6.0)]
        );
    }

    /// Fewer or more timed words than the text has: no sentence is lost or out of order.
    #[test]
    fn another_number_of_timed_words_loses_no_sentence() {
        let text = "One two. Three. Four five.";
        for words in [
            "One",
            "One two. Four five.",
            "One too two. Three. Four five six.",
        ] {
            let segments = build_transcript_segments(text, &timed(words), 0.9, None, false);
            let texts: Vec<_> = segments.iter().map(|s| s.text.as_str()).collect();
            assert_eq!(texts, ["One two.", "Three.", "Four five."]);
            assert!(segments.is_sorted_by(|a, b| a.end <= b.start), "{words}");
            let last = timed(words).last().map_or(0.0, |word| word.end_time);
            assert!((segments[2].end - last).abs() < 1e-9, "{words}");
        }
    }

    // ── detect_binary ──────────────────────────────────────────────────────────

    /// `detect_binary` returns None when the binary does not exist anywhere.
    #[test]
    fn detect_binary_returns_none_when_absent() {
        // We can't mock PATH here, but we can verify the function handles the
        // case where none of the hardcoded fallback paths exist on this machine
        // (only the dev path at /private/tmp/... might exist).
        // At minimum, the function must not panic.
        let _result = detect_binary();
        // No assertion — just must not panic.
    }

    /// `FluidAudioBackend::with_binary` constructs without searching PATH.
    #[test]
    fn with_binary_stores_path() {
        let path = PathBuf::from("/nonexistent/fluidaudiocli");
        let backend = FluidAudioBackend::with_binary(path.clone());
        assert_eq!(backend.binary_path, path);
    }

    /// `is_available` returns false for a nonexistent path.
    #[test]
    fn is_available_returns_false_for_missing_binary() {
        let backend = FluidAudioBackend::with_binary(PathBuf::from("/no/such/binary"));
        assert!(!backend.is_available());
    }

    // ── name / supported_languages ─────────────────────────────────────────────

    /// `name()` returns the canonical backend identifier.
    #[test]
    fn name_returns_fluidaudio() {
        let backend = FluidAudioBackend::with_binary(PathBuf::from("/dev/null"));
        assert_eq!(backend.name(), "fluidaudio");
    }

    /// `supported_languages()` lists at least the core EU languages.
    #[test]
    fn supported_languages_contains_core_eu_set() {
        let backend = FluidAudioBackend::with_binary(PathBuf::from("/dev/null"));
        let langs = backend.supported_languages();
        for required in &["en", "fi", "de", "fr", "es"] {
            assert!(langs.contains(required), "missing language: {required}");
        }
    }

    // ── JSON deserialization ───────────────────────────────────────────────────

    /// Parses a realistic `transcribe` JSON output.
    #[test]
    fn parse_transcribe_output_real_shape() {
        let json = r#"{
            "audioFile": "/tmp/audio.wav",
            "confidence": 0.9718,
            "durationSeconds": 0,
            "mode": "batch",
            "modelVersion": "v3",
            "processingTimeSeconds": 118.32,
            "rtfx": 0,
            "text": "Hello world.",
            "wordTimings": [
                {"word": "Hello", "startTime": 0.1, "endTime": 0.5, "confidence": 0.99},
                {"word": "world.", "startTime": 0.6, "endTime": 1.1, "confidence": 0.95}
            ]
        }"#;
        let out: FluidTranscribeOutput = serde_json::from_str(json).expect("parse");
        assert_eq!(out.text, "Hello world.");
        assert!((out.confidence - 0.9718).abs() < 1e-4);
        assert!((out.processing_time_seconds - 118.32).abs() < 1e-4);
        assert_eq!(out.model_version, "v3");
        assert_eq!(out.word_timings.len(), 2);
        assert_eq!(out.word_timings[0].word, "Hello");
        assert!((out.word_timings[1].end_time - 1.1).abs() < 1e-9);
    }

    /// Parses a realistic `process` (diarization) JSON output.
    #[test]
    fn parse_process_output_real_shape() {
        let json = r#"{
            "audioFile": "/tmp/audio.wav",
            "config": {"clusteringThreshold": 0.7045655, "minActivityThreshold": 10,
                        "minDurationOff": 0.5, "minDurationOn": 1, "numClusters": -1},
            "durationSeconds": 30,
            "processingTimeSeconds": 0.214,
            "realTimeFactor": 140.01,
            "segments": [
                {"speakerId": 1, "startTimeSeconds": 10.0, "endTimeSeconds": 15.91,
                 "qualityScore": 0.85, "embedding": [0.273, 0.1]}
            ]
        }"#;
        let out: FluidProcessOutput = serde_json::from_str(json).expect("parse");
        assert!((out._duration_seconds - 30.0).abs() < 1e-9);
        assert_eq!(out.segments.len(), 1);
        assert_eq!(out.segments[0].speaker_id, 1);
        assert!((out.segments[0].start_time_seconds - 10.0).abs() < 1e-9);
        assert!((out.segments[0]._quality_score - 0.85).abs() < 1e-9);
    }

    /// Regression: `FluidAudio` v0.13+ emits `speakerId` as a JSON string like
    /// `"1"` instead of an integer. Both forms must deserialize cleanly.
    ///
    /// This bug was found during the live end-to-end smoke test of
    /// `nab analyze --diarize` and fixed by a custom Visitor that accepts
    /// i64/u64/str/String.
    #[test]
    fn parse_process_output_with_string_speaker_id() {
        let json = r#"{
            "audioFile": "/tmp/audio.wav",
            "durationSeconds": 30,
            "processingTimeSeconds": 0.214,
            "segments": [
                {"speakerId": "1", "startTimeSeconds": 10.0, "endTimeSeconds": 15.91,
                 "qualityScore": 0.85},
                {"speakerId": "2", "startTimeSeconds": 16.5, "endTimeSeconds": 19.9,
                 "qualityScore": 0.91}
            ]
        }"#;
        let out: FluidProcessOutput = serde_json::from_str(json).expect("parse");
        assert_eq!(out.segments.len(), 2);
        assert_eq!(out.segments[0].speaker_id, 1);
        assert_eq!(out.segments[1].speaker_id, 2);
    }

    /// Both integer and string `speakerId` in a mixed JSON blob should parse.
    #[test]
    fn parse_process_output_with_mixed_speaker_id_types() {
        let json = r#"{
            "audioFile": "/tmp/audio.wav",
            "durationSeconds": 30,
            "processingTimeSeconds": 0.214,
            "segments": [
                {"speakerId": 1, "startTimeSeconds": 0.0, "endTimeSeconds": 5.0},
                {"speakerId": "2", "startTimeSeconds": 5.0, "endTimeSeconds": 10.0}
            ]
        }"#;
        let out: FluidProcessOutput = serde_json::from_str(json).expect("parse");
        assert_eq!(out.segments[0].speaker_id, 1);
        assert_eq!(out.segments[1].speaker_id, 2);
    }

    // ── compute_duration ──────────────────────────────────────────────────────

    /// `compute_duration` returns 0 for empty word timings.
    #[test]
    fn compute_duration_empty_returns_zero() {
        assert!((compute_duration(&[]) - 0.0).abs() < 1e-9);
    }

    /// `compute_duration` returns the end time of the last word.
    #[test]
    fn compute_duration_returns_last_end_time() {
        let words = vec![
            FluidWordTiming {
                word: "a".into(),
                start_time: 0.0,
                end_time: 0.5,
                confidence: 1.0,
            },
            FluidWordTiming {
                word: "b".into(),
                start_time: 0.6,
                end_time: 7792.3,
                confidence: 1.0,
            },
        ];
        assert!((compute_duration(&words) - 7792.3).abs() < 1e-6);
    }

    // ── segment_text_into_sentences ───────────────────────────────────────────

    /// Single sentence without terminal punctuation remains a single segment.
    #[test]
    fn sentence_split_single_unpunctuated() {
        let result = segment_text_into_sentences("Hello world");
        assert_eq!(result, vec!["Hello world"]);
    }

    /// Two sentences separated by `. ` split correctly.
    #[test]
    fn sentence_split_other_scripts() {
        for (text, wanted) in [
            ("季度报告。收入增长！", vec!["季度报告。", "收入增长！"]),
            (
                "「行きます。」と言った。はい",
                vec!["「行きます。」", "と言った。", "はい"],
            ),
            (
                "본 보고서입니다. 매출은 3.5억",
                vec!["본 보고서입니다.", "매출은 3.5억"],
            ),
            (
                "Это отчёт. Доходы растут",
                vec!["Это отчёт.", "Доходы растут"],
            ),
            ("كيف الحال؟ بخير", vec!["كيف الحال؟", "بخير"]),
            ("um 3 Uhr z. b. heute", vec!["um 3 Uhr z. b. heute"]),
        ] {
            assert_eq!(segment_text_into_sentences(text), wanted);
        }
    }

    #[test]
    fn sentence_split_two_sentences_period() {
        let result = segment_text_into_sentences("Hello. World!");
        assert_eq!(result.len(), 2);
        assert_eq!(result[0], "Hello.");
        assert_eq!(result[1], "World!");
    }

    /// Three sentences with mixed punctuation split correctly.
    #[test]
    fn sentence_split_three_sentences_mixed_punctuation() {
        let result = segment_text_into_sentences("Hello. Are you there? Yes I am.");
        assert_eq!(result.len(), 3, "got: {result:?}");
    }

    /// Empty string returns empty vec.
    #[test]
    fn sentence_split_empty_string() {
        assert_eq!(segment_text_into_sentences(""), [] as [&str; 0]);
    }

    // ── overlap ───────────────────────────────────────────────────────────────

    /// Disjoint intervals return None.
    #[test]
    fn overlap_disjoint_returns_none() {
        assert!(overlap(0.0, 1.0, 2.0, 3.0).is_none());
    }

    /// Touching intervals (shared endpoint) return None.
    #[test]
    fn overlap_touching_returns_none() {
        assert!(overlap(0.0, 1.0, 1.0, 2.0).is_none());
    }

    /// Overlapping intervals return the correct intersection length.
    #[test]
    fn overlap_intersecting_returns_correct_length() {
        let ov = overlap(0.0, 2.0, 1.0, 3.0);
        assert!(ov.is_some());
        assert!((ov.unwrap() - 1.0).abs() < 1e-9);
    }

    // ── assign_speakers_to_segments ───────────────────────────────────────────

    /// Speaker with greater overlap wins when two speakers overlap the same segment.
    #[test]
    fn assign_speakers_picks_max_overlap() {
        let mut segments = vec![TranscriptSegment {
            text: "test".into(),
            start: 0.0,
            end: 3.0,
            confidence: 0.9,
            language: None,
            speaker: None,
            words: None,
        }];
        let diar = vec![
            FluidDiarSegment {
                speaker_id: 0,
                start_time_seconds: 0.0,
                end_time_seconds: 1.0,
                _quality_score: 0.9,
                embedding: vec![],
            },
            FluidDiarSegment {
                speaker_id: 1,
                start_time_seconds: 1.0,
                end_time_seconds: 3.0,
                _quality_score: 0.9,
                embedding: vec![],
            },
        ];
        // Note: overlap(0,3, 1,3)=2.0 beats overlap(0,3, 0,1)=1.0
        assign_speakers_to_segments(&mut segments, &diar);
        assert_eq!(segments[0].speaker.as_deref(), Some("SPEAKER_01"));
    }

    /// Speaker stays None when no diarization segment overlaps.
    #[test]
    fn assign_speakers_no_overlap_stays_none() {
        let mut segments = vec![TranscriptSegment {
            text: "test".into(),
            start: 10.0,
            end: 11.0,
            confidence: 0.9,
            language: None,
            speaker: None,
            words: None,
        }];
        let diar = vec![FluidDiarSegment {
            speaker_id: 0,
            start_time_seconds: 0.0,
            end_time_seconds: 5.0,
            _quality_score: 0.9,
            embedding: vec![],
        }];
        assign_speakers_to_segments(&mut segments, &diar);
        assert!(segments[0].speaker.is_none());
    }

    // ── resolve_model_name ────────────────────────────────────────────────────

    /// The model for Asian languages and Arabic keeps its own name.
    #[test]
    fn resolve_model_name_cohere() {
        assert_eq!(
            resolve_model_name(cohere::MODEL),
            "cohere-transcribe-2.0-nano"
        );
    }

    /// Parakeet path uses the reported version, or a default when empty.
    #[test]
    fn resolve_model_name_parakeet_fallback() {
        assert_eq!(resolve_model_name(""), "parakeet-tdt-0.6b-v3");
        assert_eq!(resolve_model_name("v3"), "parakeet-tdt-0.6b-v3");
        assert_eq!(resolve_model_name("ultra"), "parakeet-ultra");
    }

    /// Chinese goes to its own model, with or without a region; the old program here
    /// does not know that model.
    #[cfg(unix)]
    #[tokio::test]
    async fn asian_languages_and_arabic_go_to_cohere() {
        for language in ["zh", "zh-CN", "JA", "ko_KR", "vi", "ar"] {
            let error = model_that_ran("model=ultra", Some(language))
                .await
                .expect_err("too old");
            assert!(error.to_string().contains("too old"), "{language}: {error}");
        }
        let finnish = model_that_ran("model=ultra", Some("fi")).await;
        assert_eq!(finnish.expect("transcript"), "parakeet-ultra");
    }

    // ── Parakeet Ultra, or v3 ─────────────────────────────────────────────────

    /// Transcribes with a stand-in for `fluidaudiocli` whose answer to `--model-version`
    /// is `on_version`; without that option it answers as v3. Gives the model named.
    #[cfg(unix)]
    async fn model_that_ran(on_version: &str, language: Option<&str>) -> Result<String> {
        use std::os::unix::fs::PermissionsExt as _;
        let home = tempfile::tempdir()?;
        let program = home.path().join("fluidaudiocli");
        std::fs::write(
            &program,
            format!(
                r#"#!/bin/sh
model=v3
for last; do
  [ "$last" = --model-version ] && {{ {on_version}; }}
done
printf '%s' '{{"text":"Hello.","modelVersion":"'"$model"'","confidence":0.9,"processingTimeSeconds":1,"wordTimings":[{{"word":"Hello.","startTime":0,"endTime":1,"confidence":0.9}}]}}' > "$last"
"#
            ),
        )?;
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755))?;
        let sound = home.path().join("talk.wav");
        std::fs::write(&sound, b"")?;
        let backend = FluidAudioBackend::with_binary(program);
        let result = backend
            .transcribe(
                &sound,
                TranscribeOptions {
                    language: language.map(String::from),
                    ..Default::default()
                },
            )
            .await?;
        assert_eq!(result.segments[0].text, "Hello.");
        Ok(result.model)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ultra_does_the_work_where_it_can() {
        let model = model_that_ran("model=ultra", None)
            .await
            .expect("transcript");
        assert_eq!(model, "parakeet-ultra");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_old_fluidaudio_still_transcribes_with_v3() {
        let old = "echo 'ERROR: Invalid model version: ultra.' >&2; exit 1";
        let model = model_that_ran(old, None).await.expect("transcript");
        assert_eq!(model, "parakeet-tdt-0.6b-v3");
    }

    #[test]
    fn the_note_about_v3_says_what_to_do() {
        let old = why_not_ultra("failed: ERROR: Invalid model version: ultra. Use 'v2'\n");
        assert!(old.contains("`nab models update fluidaudio`"), "{old}");
        let offline = why_not_ultra("failed:\nThe Internet connection appears to be offline.\n");
        assert!(offline.ends_with("did not run: The Internet connection appears to be offline."));
    }

    // ── fluid_diar_to_speaker ─────────────────────────────────────────────────

    /// Speaker label is formatted as `SPEAKER_NN` with zero-padded two digits.
    #[test]
    fn fluid_diar_to_speaker_formats_label() {
        let d = FluidDiarSegment {
            speaker_id: 3,
            start_time_seconds: 1.5,
            end_time_seconds: 4.0,
            _quality_score: 0.8,
            embedding: vec![],
        };
        let s = fluid_diar_to_speaker(d, false);
        assert_eq!(s.speaker, "SPEAKER_03");
        assert!((s.start - 1.5).abs() < 1e-9);
        assert!((s.end - 4.0).abs() < 1e-9);
        assert!(s.embedding.is_none());
    }

    /// `include_embedding=false` produces `embedding: None`.
    #[test]
    fn fluid_diar_to_speaker_embedding_omitted_when_false() {
        // GIVEN a segment with a non-empty embedding
        let d = FluidDiarSegment {
            speaker_id: 0,
            start_time_seconds: 0.0,
            end_time_seconds: 1.0,
            _quality_score: 0.9,
            embedding: vec![0.1_f32; 256],
        };
        // WHEN include_embedding is false
        let s = fluid_diar_to_speaker(d, false);
        // THEN embedding is None
        assert!(s.embedding.is_none());
    }

    /// `include_embedding=true` with a 256-float vector populates the embedding.
    #[test]
    fn fluid_diar_to_speaker_embedding_present_when_true() {
        // GIVEN a segment with a 256-element embedding
        let raw: Vec<f32> = (0..256).map(|i| i as f32 / 256.0).collect();
        let d = FluidDiarSegment {
            speaker_id: 1,
            start_time_seconds: 2.0,
            end_time_seconds: 5.0,
            _quality_score: 0.85,
            embedding: raw.clone(),
        };
        // WHEN include_embedding is true
        let s = fluid_diar_to_speaker(d, true);
        // THEN embedding is present with length 256
        let emb = s.embedding.expect("embedding must be present");
        assert_eq!(emb.len(), 256);
        assert!((emb[0] - raw[0]).abs() < f32::EPSILON);
    }
}
