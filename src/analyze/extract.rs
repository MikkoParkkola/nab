// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Audio extraction via ffmpeg

use std::path::Path;
use tokio::process::Command;

use super::{AnalysisError, Result};

/// A temporary wav removed when this value drops.
///
/// Both analyze callers used to delete the file only after a successful
/// transcription. The MCP refusal, a missing backend, and a failed extract
/// all return before that delete. Drop runs on every return, so the file
/// cannot outlive the call. The handle is closed: ffmpeg can replace the
/// empty file, including on Windows.
pub struct TempWav {
    path: tempfile::TempPath,
}

impl TempWav {
    /// Create an empty `.wav` in the system temp directory.
    ///
    /// # Errors
    ///
    /// Returns an error when the temp directory cannot be used.
    pub fn create() -> std::io::Result<Self> {
        let file = tempfile::Builder::new()
            .prefix("nab-analyze-")
            .suffix(".wav")
            .tempfile()?;
        Ok(Self {
            path: file.into_temp_path(),
        })
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        self.path.as_ref()
    }
}

/// Audio extractor
pub struct AudioExtractor;

impl AudioExtractor {
    #[must_use]
    pub fn new() -> Self {
        Self
    }

    /// Extract audio track as WAV (16kHz mono for Whisper)
    pub async fn extract(&self, video_path: &Path, output_path: &Path) -> Result<()> {
        let status = Command::new("ffmpeg")
            .args([
                "-i",
                video_path.to_str().ok_or_else(|| {
                    AnalysisError::Io(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "Invalid video path",
                    ))
                })?,
                "-vn", // No video
                "-acodec",
                "pcm_s16le", // 16-bit PCM
                "-ar",
                "16000", // 16kHz sample rate (Whisper optimal)
                "-ac",
                "1", // Mono
                output_path.to_str().ok_or_else(|| {
                    AnalysisError::Io(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "Invalid output path",
                    ))
                })?,
                "-y",
            ])
            .status()
            .await?;

        if !status.success() {
            return Err(AnalysisError::Ffmpeg("Audio extraction failed".to_string()));
        }

        Ok(())
    }

    /// Extract audio segment between timestamps
    pub async fn extract_segment(
        &self,
        video_path: &Path,
        start: f64,
        end: f64,
        output_path: &Path,
    ) -> Result<()> {
        let duration = end - start;

        let status = Command::new("ffmpeg")
            .args([
                "-ss",
                &format!("{start:.3}"),
                "-t",
                &format!("{duration:.3}"),
                "-i",
                video_path.to_str().ok_or_else(|| {
                    AnalysisError::Io(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "Invalid video path",
                    ))
                })?,
                "-vn",
                "-acodec",
                "pcm_s16le",
                "-ar",
                "16000",
                "-ac",
                "1",
                output_path.to_str().ok_or_else(|| {
                    AnalysisError::Io(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "Invalid output path",
                    ))
                })?,
                "-y",
            ])
            .status()
            .await?;

        if !status.success() {
            return Err(AnalysisError::Ffmpeg(
                "Audio segment extraction failed".to_string(),
            ));
        }

        Ok(())
    }
}

impl Default for AudioExtractor {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn temp_wav_removes_the_file_on_drop() {
        let wav = TempWav::create().expect("temp wav");
        let path = wav.path().to_path_buf();
        assert!(path.is_file(), "create leaves a wav to replace");
        std::fs::write(&path, b"wav").expect("write");
        drop(wav);
        assert!(!path.exists(), "drop removes the wav");
    }
}
