//! `analyze` MCP tool — transcribe audio/video with multilingual SOTA ASR.
//!
//! Delegates to [`nab::analyze::default_backend`] which selects:
//! - `FluidAudio` (`Parakeet TDT v3`, `CoreML`, 143× `RTFx`) on macOS Apple Silicon
//! - A stub returning `MissingDependency` on all other platforms
//!
//! For video files the audio track is first extracted with `ffmpeg` via
//! [`nab::analyze::AudioExtractor`] into a temporary WAV file, then passed
//! to the ASR backend.  Pure audio files (`.wav`, `.mp3`, `.flac`, `.m4a`,
//! `.aac`, `.ogg`) are passed directly without extraction.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use nab::analyze::{AudioExtractor, TranscribeOptions, default_backend};
use rust_mcp_sdk::McpServer;
use rust_mcp_sdk::macros::{JsonSchema, mcp_tool};
use rust_mcp_sdk::schema::{CallToolResult, TextContent, schema_utils::CallToolError};
use serde::{Deserialize, Serialize};

use crate::hebb_client::HebbClient;
use crate::screen_transcript::{Screen, screened_result};

// ─── Tool definition ──────────────────────────────────────────────────────────

#[mcp_tool(
    name = "analyze",
    description = "Transcribe audio or video file with multilingual SOTA ASR.

Returns JSON with text, segments, word-level timestamps, and optional speaker
diarization.

Supported inputs:
- Audio: .wav, .mp3, .flac, .m4a, .aac, .ogg (passed directly to ASR)
- Video: .mp4, .mkv, .mov, .avi, .webm (audio extracted via ffmpeg first)

Language support (Parakeet TDT v3, macOS Apple Silicon):
- English, German, French, Spanish, Italian, Portuguese, Dutch, Polish, Russian,
  Ukrainian, Czech, Slovak, Romanian, Hungarian, Finnish, Swedish, Danish,
  Norwegian, Greek, Turkish, Arabic, Hebrew, Hindi, Japanese, Chinese

Backend:
- macOS Apple Silicon: FluidAudio (CoreML, Neural Engine, ~143× realtime)
- Other platforms: returns backend unavailability error

Active reading (active_reading=true):
- Identifies papers, people, tools, and claims in the transcript via MCP sampling
- Fetches and summarises each reference
- Inlines numbered footnotes into the transcript segments
- Requires the MCP client to support sampling/createMessage

Returns: JSON-serialized TranscriptionResult with segments, language, RTFx,
processing time, optional speaker diarization, and optional footnotes.",
    read_only_hint = true,
    open_world_hint = false
)]
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct AnalyzeTool {
    /// Local file path to the audio or video to transcribe.
    ///
    /// Only local paths are supported in Phase 1. URL support (HTTP download
    /// before transcription) is planned for Phase 2.
    pub input: String,

    /// BCP-47 language hint, e.g. `"fi"`, `"en-US"`, `"zh"`.
    ///
    /// When omitted the backend performs automatic language detection.
    /// Providing a hint avoids the detection step and may improve accuracy for
    /// short clips.
    ///
    /// Omit (or pass empty string) for automatic detection.
    #[serde(default)]
    pub language: String,

    /// Enable speaker diarization.
    ///
    /// When `true`, the `FluidAudio` `VBx` diarizer runs after transcription and
    /// assigns a speaker label (e.g. `"SPEAKER_00"`) to each segment.
    /// Adds ~20–50 ms of processing on typical recordings.
    #[serde(default)]
    pub diarize: bool,

    /// Enable active reading — live reference lookup during transcription.
    ///
    /// When `true`, the host LLM is asked (via `sampling/createMessage`) to
    /// identify references in the transcript chunks — papers, people, tools, and
    /// claims — and each surviving reference is fetched and summarised as a
    /// numbered footnote inlined into the transcript.
    ///
    /// Requires the MCP client to advertise `sampling` capability. Falls back
    /// to passive transcription with a warning if sampling is unavailable.
    #[serde(default)]
    pub active_reading: bool,

    /// Include 256-dimensional speaker embeddings in diarization output.
    ///
    /// When `true` (and `diarize = true`), each entry in `speakers[]` gains an
    /// `embedding` field containing the raw diarizer embedding vector. Use this
    /// with the `match-speakers-with-hebb` prompt to resolve `SPEAKER_NN` labels
    /// to real names via the hebb voiceprint database.
    ///
    /// Omitted by default — embeddings add ~1 KB of JSON per speaker turn and
    /// are only needed for voiceprint workflows.
    #[serde(default)]
    pub include_embeddings: bool,
}

impl AnalyzeTool {
    /// Run the analyze tool.
    ///
    /// `runtime` is passed through to the active-reading sampler when
    /// `self.active_reading` is `true`. It is unused otherwise.
    pub async fn run(
        &self,
        runtime: Option<&Arc<dyn McpServer>>,
    ) -> Result<CallToolResult, CallToolError> {
        let input_path = PathBuf::from(&self.input);

        tracing::info!(
            input = %self.input,
            language = ?self.language,
            diarize = self.diarize,
            active_reading = self.active_reading,
            "analyze start"
        );

        // ── Validate input exists ──────────────────────────────────────────────
        if !input_path.exists() {
            return Err(CallToolError::from_message(format!(
                "File not found: {}",
                self.input
            )));
        }

        // The temp wav, when there is one, drops before this function returns.
        // That includes the active-reading refusal.
        let prepared = prepare_audio(&input_path).await?;

        // ── Build transcription options ────────────────────────────────────────
        let opts = TranscribeOptions {
            language: if self.language.is_empty() {
                None
            } else {
                Some(self.language.clone())
            },
            word_timestamps: true,
            diarize: self.diarize,
            max_duration_seconds: None,
            include_embeddings: self.include_embeddings,
        };

        // ── Dispatch to backend ────────────────────────────────────────────────
        let backend = default_backend();
        tracing::info!(backend = %backend.name(), "using ASR backend");

        if !backend.is_available() {
            return Err(CallToolError::from_message(format!(
                "ASR backend '{}' is not available on this platform. \
                 Install fluidaudiocli with `nab models fetch fluidaudio` or build from \
                 github.com/FluidInference/FluidAudio",
                backend.name()
            )));
        }

        let mut result = backend
            .transcribe(&prepared.path, opts)
            .await
            .map_err(|e| CallToolError::from_message(format!("transcription failed: {e}")))?;

        tracing::info!(
            segments = result.segments.len(),
            rtfx = result.rtfx,
            backend = %result.backend,
            "analyze complete"
        );

        // ── hebb voice matching ────────────────────────────────────────────────
        if self.diarize
            && self.include_embeddings
            && let Some(ref mut speakers) = result.speakers
        {
            let speaker_map = match match_speakers_with_hebb(speakers).await {
                Ok(m) => m,
                Err(e) => {
                    tracing::warn!(
                        "hebb voice match skipped: {}",
                        crate::shown_message(&e.to_string())
                    );
                    HashMap::new()
                }
            };
            if !speaker_map.is_empty() {
                apply_speaker_names(&mut result.segments, &speaker_map);
            }
        }

        // ── Active reading pass ────────────────────────────────────────────────
        if self.active_reading {
            apply_active_reading(&mut result, runtime).await?;
        }

        // ── Serialize and return ───────────────────────────────────────────────
        // Both forms come from one screened result: nothing is returned that
        // the screen did not see, and a refusal returns no transcript at all.
        let (json, structured) = result_forms(&result, &screen_value)?;

        let mut call_result = CallToolResult::text_content(vec![TextContent::from(json)]);
        call_result.structured_content = structured;
        Ok(call_result)
    }
}

// ─── Screening ────────────────────────────────────────────────────────────────

/// The screen the `analyze` tool applies to the transcript text; the shared
/// `screened_result` walks the fields (see `src/cmd/screen_transcript.rs`).
fn screen_value(text: &str) -> anyhow::Result<String> {
    nab::security::guard_server_url(text, "mcp_analyze")
}

/// The tool's two forms of the result, the JSON text and the structured value,
/// built from the screened result only.
fn result_forms(
    result: &nab::analyze::TranscriptionResult,
    screen: Screen<'_>,
) -> Result<(String, Option<serde_json::Map<String, serde_json::Value>>), CallToolError> {
    let result =
        screened_result(result, screen).map_err(|e| CallToolError::from_message(e.to_string()))?;
    let json = serde_json::to_string_pretty(&result)
        .map_err(|e| CallToolError::from_message(format!("serialization failed: {e}")))?;
    let structured = serde_json::to_value(&result)
        .ok()
        .and_then(|v| v.as_object().cloned());
    Ok((json, structured))
}

// ─── Active reading helper ────────────────────────────────────────────────────

/// Run the active-reading pass on `result`.
///
/// Failures of the send itself are logged as warnings; the transcript is returned
/// unmodified so the caller still has the passive result. A refusal leaves this
/// helper before any `sampling/createMessage`.
async fn apply_active_reading(
    result: &mut nab::analyze::TranscriptionResult,
    runtime: Option<&Arc<dyn McpServer>>,
) -> Result<(), CallToolError> {
    use crate::active_reading_mcp::{McpLlmSampler, NabUrlFetcher};
    use nab::analyze::{ActiveReader, ActiveReadingConfig};

    if !crate::ask::sampling_would(runtime) {
        tracing::warn!(
            "active reading requested but the MCP client does not support sampling; \
             falling back to passive transcription"
        );
        return Ok(());
    }
    // Empty segments never reach the sampler. Refusing them fails a call that
    // can finish. A non-empty transcript still refuses before `process`: a
    // sampling error inside `process` is swallowed into a successful transcript.
    if result.segments.is_empty() {
        if crate::ask::is_refuse() {
            return Ok(());
        }
    } else if crate::ask::is_refuse() {
        return Err(CallToolError::new(crate::ask::WaitRefusal));
    }
    let runtime = runtime
        .ok_or_else(|| CallToolError::from_message("MCP runtime required for active reading"))?;

    let sampler = McpLlmSampler::new(runtime.clone());
    let policy = nab::SsrfPolicy::from_env();
    let client = match nab::AcceleratedClient::new_guarded(
        policy.clone(),
        nab::Redirects::Follow,
        &nab::Route::Environment,
    ) {
        Ok(c) => Arc::new(c),
        Err(e) => {
            tracing::warn!(
                "active reading: could not create HTTP client: {}",
                crate::shown_message(&e.to_string())
            );
            return Ok(());
        }
    };
    let fetcher = NabUrlFetcher::new(client, policy);

    let mut reader = ActiveReader::new(&sampler, &fetcher, ActiveReadingConfig::default());

    match reader.process(result).await {
        Ok(output) => {
            tracing::info!(
                footnotes = output.footnotes.len(),
                tokens_spent = output.metadata.tokens_spent,
                "active reading complete"
            );
            result.footnotes = Some(output.footnotes);
            result.active_reading = Some(output.metadata);
        }
        Err(e) => {
            tracing::warn!(
                "active reading failed: {}; returning passive transcript",
                crate::shown_message(&e.to_string())
            );
        }
    }
    Ok(())
}

// ─── hebb voice-match helper ─────────────────────────────────────────────────

const VOICE_MATCH_THRESHOLD: f32 = 0.7;
const VOICE_MATCH_LIMIT: u32 = 3;

/// For each speaker segment that carries an embedding, query hebb's
/// `voice_match` tool.  Returns a map of `speaker_label → resolved_name`
/// for every speaker that matched at or above [`VOICE_MATCH_THRESHOLD`].
///
/// Silently returns an empty map when hebb is unavailable.
async fn match_speakers_with_hebb(
    speakers: &[nab::analyze::AsrSpeakerSegment],
) -> anyhow::Result<HashMap<String, String>> {
    if !HebbClient::is_available() {
        return Ok(HashMap::new());
    }

    let client_arc = HebbClient::global().await?;
    let mut map = HashMap::new();

    for seg in speakers {
        let embedding = match &seg.embedding {
            Some(e) if !e.is_empty() => e,
            _ => continue,
        };

        let mut client = client_arc.lock().await;
        match client
            .voice_match(embedding, VOICE_MATCH_THRESHOLD, VOICE_MATCH_LIMIT)
            .await
        {
            Ok(matches) => {
                if let Some(best) = matches
                    .into_iter()
                    .find(|m| m.similarity >= VOICE_MATCH_THRESHOLD)
                    && let Some(name) = best.name
                {
                    map.insert(seg.speaker.clone(), name);
                }
            }
            Err(e) => {
                tracing::warn!(
                    speaker = %seg.speaker,
                    "voice_match failed: {}",
                    crate::shown_message(&e.to_string())
                );
            }
        }
    }

    Ok(map)
}

/// Replace `SPEAKER_NN` labels in transcript segments with resolved names
/// from `speaker_map`.  Segments whose speaker label has no mapping are
/// left unchanged.
fn apply_speaker_names(
    segments: &mut [nab::analyze::AsrTranscriptSegment],
    speaker_map: &HashMap<String, String>,
) {
    for seg in segments {
        if let Some(label) = &seg.speaker
            && let Some(name) = speaker_map.get(label)
        {
            seg.speaker = Some(name.clone());
        }
    }
}

// ─── Audio extraction helper ──────────────────────────────────────────────────

/// Audio file extensions that can be passed directly to the ASR backend.
const AUDIO_EXTENSIONS: &[&str] = &["wav", "mp3", "flac", "m4a", "aac", "ogg", "opus"];

/// Return `true` if the file extension indicates a pure audio file.
fn is_audio_file(path: &std::path::Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            let lower = ext.to_ascii_lowercase();
            AUDIO_EXTENSIONS.iter().any(|&a| a == lower)
        })
}

struct PreparedAudio {
    path: PathBuf,
    /// Present only when `path` is an extracted wav. Drop removes that file.
    _temp: Option<nab::analyze::TempWav>,
}

/// Extract audio when the input is a video. An audio file is returned as itself.
async fn prepare_audio(input: &std::path::Path) -> Result<PreparedAudio, CallToolError> {
    if is_audio_file(input) {
        return Ok(PreparedAudio {
            path: input.to_path_buf(),
            _temp: None,
        });
    }

    let temp = nab::analyze::TempWav::create()
        .map_err(|error| CallToolError::from_message(format!("temp audio: {error}")))?;

    tracing::info!(
        video = %input.display(),
        output = %temp.path().display(),
        "extracting audio from video"
    );

    AudioExtractor::new()
        .extract(input, temp.path())
        .await
        .map_err(|e| CallToolError::from_message(format!("audio extraction failed: {e}")))?;

    let path = temp.path().to_path_buf();
    Ok(PreparedAudio {
        path,
        _temp: Some(temp),
    })
}

// ─── Unit tests ───────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use nab::analyze::{AsrSpeakerSegment, AsrTranscriptSegment};

    use super::*;

    /// MIK-11437 S4.2: the tool takes no `backend` parameter (it was declared
    /// and never read); the output still reports the backend that ran.
    #[test]
    fn the_analyze_input_schema_has_no_backend_parameter() {
        let schema = serde_json::to_value(AnalyzeTool::tool().input_schema).expect("schema");
        assert!(schema.pointer("/properties/input").is_some(), "{schema}");
        assert!(schema.pointer("/properties/backend").is_none(), "{schema}");
    }

    /// A client written against the old schema may still send `backend`: the
    /// request is accepted and the field is ignored, not rejected.
    #[test]
    fn a_request_that_still_sends_backend_is_accepted() {
        let request = serde_json::json!({ "input": "talk.wav", "backend": "whisper-rs" });
        let tool: AnalyzeTool = serde_json::from_value(request).expect("accepted");
        assert_eq!(tool.input, "talk.wav");
    }
    fn make_segment(speaker: Option<&str>) -> AsrTranscriptSegment {
        AsrTranscriptSegment {
            text: "hello".to_string(),
            start: 0.0,
            end: 1.0,
            confidence: 1.0,
            language: None,
            speaker: speaker.map(String::from),
            words: None,
        }
    }

    fn make_speaker(label: &str, embedding: Option<Vec<f32>>) -> AsrSpeakerSegment {
        AsrSpeakerSegment {
            speaker: label.to_string(),
            start: 0.0,
            end: 1.0,
            embedding,
        }
    }

    fn bare_transcript(segments: Vec<AsrTranscriptSegment>) -> nab::analyze::TranscriptionResult {
        nab::analyze::TranscriptionResult {
            segments,
            language: "en".to_string(),
            duration_seconds: 0.0,
            model: "none".to_string(),
            backend: "none".to_string(),
            rtfx: 0.0,
            processing_time_seconds: 0.0,
            speakers: None,
            footnotes: None,
            active_reading: None,
        }
    }

    /// An empty transcript never reaches the sampler. Refusing it would turn a
    /// call that can finish into a JSON-RPC error.
    #[tokio::test]
    async fn refuse_keeps_an_empty_transcript() {
        let mut result = bare_transcript(vec![]);
        let outcome = crate::ask::scope(
            crate::ask::Ask::Refuse { sampling: true },
            apply_active_reading(&mut result, None),
        )
        .await;
        assert!(outcome.is_ok(), "empty segments are served: {outcome:?}");
    }

    /// A transcript with segments would sample. Refuse returns before that send.
    #[tokio::test]
    async fn refuse_stops_before_sampling_when_segments_exist() {
        let mut result = bare_transcript(vec![make_segment(None)]);
        let outcome = crate::ask::scope(
            crate::ask::Ask::Refuse { sampling: true },
            apply_active_reading(&mut result, None),
        )
        .await;
        let error = outcome.expect_err("segments would sample");
        assert!(
            error.to_string().contains("would wait"),
            "refusal, not a later error: {error}"
        );
    }

    // ── apply_speaker_names ──────────────────────────────────────────────────

    /// Segments with a mapped speaker label get the resolved name applied.
    #[test]
    fn apply_speaker_names_replaces_matched_label() {
        // GIVEN a segment with SPEAKER_00 and a map resolving it to "Alice"
        let mut segments = vec![make_segment(Some("SPEAKER_00"))];
        let mut map = HashMap::new();
        map.insert("SPEAKER_00".to_string(), "Alice".to_string());
        // WHEN we apply the names
        apply_speaker_names(&mut segments, &map);
        // THEN the label is replaced
        assert_eq!(segments[0].speaker.as_deref(), Some("Alice"));
    }

    /// Segments whose label is not in the map are left unchanged.
    #[test]
    fn apply_speaker_names_leaves_unmatched_label_unchanged() {
        // GIVEN a segment with SPEAKER_01, a map with only SPEAKER_00
        let mut segments = vec![make_segment(Some("SPEAKER_01"))];
        let mut map = HashMap::new();
        map.insert("SPEAKER_00".to_string(), "Alice".to_string());
        // WHEN applied
        apply_speaker_names(&mut segments, &map);
        // THEN SPEAKER_01 is unchanged
        assert_eq!(segments[0].speaker.as_deref(), Some("SPEAKER_01"));
    }

    /// Segments with no speaker label are unaffected.
    #[test]
    fn apply_speaker_names_skips_segments_without_speaker() {
        // GIVEN a segment with no speaker label
        let mut segments = vec![make_segment(None)];
        let map: HashMap<String, String> = HashMap::new();
        // WHEN applied
        apply_speaker_names(&mut segments, &map);
        // THEN the speaker remains None
        assert!(segments[0].speaker.is_none());
    }

    // ── match_speakers_with_hebb (hebb unavailable) ──────────────────────────

    /// When hebb is unavailable, `match_speakers_with_hebb` returns an empty map
    /// without error so callers do not need to handle the unavailability case.
    #[tokio::test]
    async fn match_speakers_with_hebb_returns_empty_when_hebb_unavailable() {
        // GIVEN hebb-mcp is not installed (CI environment)
        // AND a speaker segment with an embedding
        let speakers = vec![make_speaker("SPEAKER_00", Some(vec![0.1; 256]))];
        // WHEN we check availability (cheap, no subprocess)
        let available = HebbClient::is_available();
        if available {
            // Skip: hebb is actually installed — cannot test the fallback path.
            return;
        }
        // THEN match returns Ok(empty map) — no crash, no error propagated
        let result = match_speakers_with_hebb(&speakers).await;
        assert!(result.is_ok(), "expected Ok, got: {result:?}");
        assert!(result.unwrap().is_empty());
    }

    // ── MIK-11395 S5a: the returned transcript is screened ───────────────────

    use crate::screen_transcript::fixtures::{
        SPELLING, WITHHELD, bypass, ordinary, refuse, result as transcript,
    };

    /// Both forms of the result as one string each.
    fn forms(result: &nab::analyze::TranscriptionResult, screen: Screen<'_>) -> (String, String) {
        let (json, structured) = result_forms(result, screen).expect("forms");
        let structured = serde_json::to_string(&structured.expect("structured")).unwrap();
        (json, structured)
    }

    /// Control: an ordinary transcript has the same two forms through the real
    /// screen as through a bypass.
    #[test]
    fn an_ordinary_transcript_has_the_same_forms() {
        assert_eq!(
            forms(&ordinary(), &screen_value),
            forms(&ordinary(), &bypass)
        );
    }

    /// The JSON text and the structured value alike are built from the
    /// screened result: a hostile segment and a hostile top-level language
    /// reach neither.
    #[test]
    fn both_forms_are_screened() {
        let mut text = transcript();
        text.segments[0].text = SPELLING.to_owned();
        let mut language = transcript();
        language.language = SPELLING.to_owned();
        for (name, hostile) in [("segment text", &text), ("language", &language)] {
            let (open_json, open_structured) = forms(hostile, &bypass);
            assert!(
                open_json.contains(SPELLING),
                "{name}: json never reached the sink"
            );
            assert!(
                open_structured.contains(SPELLING),
                "{name}: structured never reached the sink"
            );
            let (json, structured) = forms(hostile, &screen_value);
            for (form, shown) in [("json", &json), ("structured", &structured)] {
                assert!(
                    !shown.contains(SPELLING),
                    "{name} {form}: printed it: {shown}"
                );
                assert!(
                    shown.contains(WITHHELD),
                    "{name} {form}: no placeholder: {shown}"
                );
            }
        }
    }

    /// Refuse policy: no transcript is returned, in either form.
    #[test]
    fn a_refused_transcript_returns_nothing() {
        let error = result_forms(&transcript(), &refuse).expect_err("a refusal went on");
        assert!(error.to_string().contains("refused"), "{error}");
    }
}
