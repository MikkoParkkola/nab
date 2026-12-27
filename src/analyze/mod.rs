// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Transcribes sound, and the sound of a video, and tells the speakers apart.
//! Everything runs on this machine: nab never calls an online model
//! (`tests/no_online_model.rs`). Active reading asks the assistant that called nab.
//!
//! # Backend selection
//!
//! Use [`default_backend`] to obtain the best available [`AsrBackend`] for the
//! current platform. [`FluidAudioBackend`] is returned unconditionally; it calls
//! the standalone `fluidaudiocli` binary via subprocess. When that binary is not
//! installed, [`AsrBackend::is_available`] returns `false`.

pub mod active_reading;
pub mod asr_backend;
pub mod diarize;
pub mod extract;
pub mod fluidaudio_backend;

#[cfg(feature = "analyze-sherpa")]
pub mod sherpa_onnx_backend;
#[cfg(feature = "analyze-whisper")]
pub mod whisper_rs_backend;

use std::path::PathBuf;
use std::sync::Arc;

use thiserror::Error;

// ── New trait-based API (Phase 1+) ────────────────────────────────────────────
pub use active_reading::{
    ActiveReader, ActiveReadingConfig, ActiveReadingError, ActiveReadingMetadata,
    ActiveReadingOutput, LlmSampler, LookupResult, Reference, ReferenceKind, UrlFetcher,
};
pub use asr_backend::{
    AsrBackend, SpeakerSegment as AsrSpeakerSegment, TranscribeOptions,
    TranscriptSegment as AsrTranscriptSegment, TranscriptionResult, WordTiming as AsrWordTiming,
};
pub use fluidaudio_backend::FluidAudioBackend;

// ── Legacy API ────────────────────────────────────────────────────────────────
pub use diarize::{Diarizer, SpeakerSegment};
pub use extract::{AudioExtractor, TempWav};

// ─── Backend factory ──────────────────────────────────────────────────────────

/// Return the best available [`AsrBackend`] for the current platform.
///
/// Selection order (first available wins):
///
/// 1. **`FluidAudio`** (macOS aarch64 only) — ~150× `RTFx` on Apple Neural Engine.
/// 2. **`SherpaOnnx`** (all platforms, `analyze-sherpa` feature) — ~30× `RTFx` `CPU`,
///    requires model files at `~/.cache/nab/models/sherpa-onnx-nemo-parakeet-tdt-0.6b-v3/`.
/// 3. **`WhisperRs`** (all platforms, `analyze-whisper` feature) — ~3–15× `RTFx`,
///    99-language universal fallback, requires `~/.cache/nab/models/whisper-large-v3-turbo-q5_0.bin`.
/// 4. **`Stub`** — returns an error on transcription. Indicates no backend is installed.
///
/// Install backends with:
/// - `nab models fetch fluidaudio` (macOS Apple Silicon)
/// - `nab models fetch sherpa-onnx` (all platforms, `--features analyze-sherpa`)
/// - `nab models fetch whisper` (all platforms, `--features analyze-whisper`)
#[must_use]
pub fn default_backend() -> Arc<dyn AsrBackend> {
    // 1. FluidAudio — macOS Apple Silicon only.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        let fluid = FluidAudioBackend::new()
            .unwrap_or_else(|_| FluidAudioBackend::with_binary(PathBuf::from("fluidaudiocli")));
        if fluid.is_available() {
            return Arc::new(fluid);
        }
    }

    // 2. Sherpa-ONNX — cross-platform, opt-in via `analyze-sherpa` feature.
    #[cfg(feature = "analyze-sherpa")]
    {
        let sherpa = sherpa_onnx_backend::SherpaOnnxBackend::new();
        if sherpa.is_available() {
            return Arc::new(sherpa);
        }
    }

    // 3. Whisper-rs — universal fallback, opt-in via `analyze-whisper` feature.
    #[cfg(feature = "analyze-whisper")]
    {
        let whisper = whisper_rs_backend::WhisperRsBackend::new();
        if whisper.is_available() {
            return Arc::new(whisper);
        }
    }

    // 4. Stub — all backends unavailable (no models downloaded / features disabled).
    // Return a FluidAudio instance that reports is_available=false; callers that
    // check is_available() before transcribing will get a clear MissingDependency
    // error at use time rather than a panic here.
    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    {
        Arc::new(FluidAudioBackend::with_binary(PathBuf::from(
            "fluidaudiocli",
        )))
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        Arc::new(FluidAudioBackend::with_binary(PathBuf::from(
            "fluidaudiocli",
        )))
    }
}

/// Analysis pipeline errors
#[derive(Error, Debug)]
pub enum AnalysisError {
    #[error("FFmpeg error: {0}")]
    Ffmpeg(String),

    #[error("Whisper error: {0}")]
    Whisper(String),

    #[error("Diarization error: {0}")]
    Diarization(String),

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("Missing dependency: {0}")]
    MissingDependency(String),

    #[error("Unsupported format: {0}")]
    UnsupportedFormat(String),
}

pub type Result<T> = std::result::Result<T, AnalysisError>;
