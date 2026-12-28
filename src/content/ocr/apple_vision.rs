// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Apple Vision OCR engine.
//!
//! Uses the `VNRecognizeTextRequest` API, accessed either via:
//! 1. A direct objc2 binding (when the `VNImageRequestHandler::initWithData:options:`
//!    path is available), or
//! 2. A subprocess call to a bundled Swift helper (Phase 3 wiring).
//!
//! For Phase 1 the engine is implemented via direct objc2 bindings. The
//! Vision framework is always available on macOS 13+.
//!
//! # Supported languages (Fast level, `VNRecognizeTextRequestRevision3`)
//!
//! `en`, `fr`, `it`, `de`, `es`, `pt`. The Fast level cannot read CJK,
//! Cyrillic, Arabic, Thai or Vietnamese; the Accurate level can, but compiles a
//! model for 15-57 s on first use (MIK-11285).
//!
//! Finnish (`fi`) and Swedish (`sv`) are not read at the Fast level.

use std::path::PathBuf;
use std::sync::OnceLock;

use objc2::AnyThread;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_foundation::{NSArray, NSData, NSDictionary, NSString, NSUInteger};
use objc2_vision::{VNImageRequestHandler, VNRecognizeTextRequest, VNRequestTextRecognitionLevel};

use async_trait::async_trait;

use super::{OcrEngine, OcrError, OcrRegion, OcrResult};

// ─── Language constants ───────────────────────────────────────────────────────

/// Languages the Fast level of `VNRecognizeTextRequestRevision3` reads.
///
/// From `supportedRecognitionLanguages` on a Fast request (macOS, revision 3,
/// probed 2026-12-11). The Accurate level adds CJK, Cyrillic, Arabic and more,
/// but its first use compiles a model for 15-57 s, past the fetch OCR budget
/// (MIK-11285), so those scripts get no text.
const SUPPORTED_LANGUAGES: &[&str] = &["en", "fr", "it", "de", "es", "pt"];

// ─── Engine struct ────────────────────────────────────────────────────────────

/// OCR engine backed by Apple's Vision framework (`VNRecognizeTextRequest`).
///
/// All state is stateless — `VNImageRequestHandler` is created per-call so
/// the engine can be freely shared across async tasks via `Arc<dyn OcrEngine>`.
///
/// Requires macOS 13+ (`VNRecognizeTextRequestRevision3`).
pub struct AppleVisionEngine {
    level: VNRequestTextRecognitionLevel,
}

impl AppleVisionEngine {
    /// Create a new `AppleVisionEngine`.
    ///
    /// Infallible — Vision is always present on macOS 13+. Availability is
    /// checked lazily at call time via [`OcrEngine::is_available`].
    pub fn new() -> Self {
        Self {
            level: VNRequestTextRecognitionLevel::Fast,
        }
    }

    /// The Accurate level, for work without the 3 s budget of a web page: it reads
    /// small print and every script Vision knows, at about 0.1 s for a picture.
    /// Its first use on a Mac prepares a model for up to two minutes.
    pub(crate) fn thorough() -> Self {
        Self {
            level: VNRequestTextRecognitionLevel::Accurate,
        }
    }
}

impl Default for AppleVisionEngine {
    fn default() -> Self {
        Self::new()
    }
}

// ─── OcrEngine implementation ─────────────────────────────────────────────────

#[async_trait]
impl OcrEngine for AppleVisionEngine {
    fn name(&self) -> &'static str {
        "apple_vision"
    }

    fn supported_languages(&self) -> &'static [&'static str] {
        SUPPORTED_LANGUAGES
    }

    fn is_available(&self) -> bool {
        // Vision framework is always available on macOS 13+ (nab's minimum).
        true
    }

    async fn ocr_image(&self, image_bytes: &[u8]) -> Result<OcrResult, OcrError> {
        let bytes = image_bytes.to_vec();
        // Vision OCR is synchronous; a detached thread keeps an abandoned
        // call from holding up process exit (see `run_detached`).
        let level = self.level;
        if level == VNRequestTextRecognitionLevel::Fast {
            return super::run_detached(move || run_vision_ocr(&bytes, level)).await;
        }
        let copy = bytes.clone();
        let (thorough, fast) = futures::future::join(
            super::run_detached(move || run_vision_ocr(&bytes, level)),
            super::run_detached(move || run_vision_ocr(&copy, VNRequestTextRecognitionLevel::Fast)),
        )
        .await;
        if let (Ok(thorough), Ok(fast)) = (&thorough, &fast)
            && misses_text(&thorough.text, &fast.text)
        {
            DAMAGED.get_or_init(|| renew(stored_copy()));
        }
        thorough
    }

    fn warning(&self) -> Option<String> {
        if self.level == VNRequestTextRecognitionLevel::Fast {
            return None;
        }
        DAMAGED.get().cloned()
    }
}

// ─── Damaged model ────────────────────────────────────────────────────────────

/// Set once the model in this process turned out to be damaged; it stays loaded
/// until the process ends.
static DAMAGED: OnceLock<String> = OnceLock::new();

/// Whether the Accurate level found so much less than the Fast level that its
/// model must be damaged. macOS keeps a prepared model for each program, and
/// one of about twenty came out reading only parts of a page, the same parts
/// each time. On 26 scanned pages an intact model found at least 89% of the
/// words the Fast level found, a damaged one less than 80% on 8 of them. The
/// Fast level finds little in scripts it does not know, which is no alarm.
fn misses_text(thorough: &str, fast: &str) -> bool {
    let words = |text: &str| text.split_whitespace().count();
    let fast = words(fast);
    fast >= 50 && words(thorough) * 10 < fast * 8
}

/// Where macOS keeps the model it prepared for this program.
fn stored_copy() -> Option<PathBuf> {
    let program = std::env::current_exe().ok()?;
    let caches = dirs::cache_dir()?.join(program.file_name()?);
    Some(caches.join("com.apple.e5rt.e5bundlecache"))
}

/// Remove the damaged model, so that macOS prepares a new one for the next
/// process, and say what to do.
fn renew(stored: Option<PathBuf>) -> String {
    let advice = match stored {
        Some(stored) => match std::fs::remove_dir_all(&stored) {
            Ok(()) => "nab removed it; start nab again to get all of the text".to_string(),
            Err(why) => format!("remove {} and start nab again ({why})", stored.display()),
        },
        None => "nab cannot tell where it is stored".to_string(),
    };
    format!("text is missing: the text recognition macOS prepared for nab is damaged; {advice}")
}

// ─── Core OCR logic (blocking) ────────────────────────────────────────────────

/// Execute `VNRecognizeTextRequest` synchronously on the calling thread.
///
/// # Safety invariants
///
/// - `VNImageRequestHandler` must not be shared across threads; it is
///   created and destroyed within this function.
/// - All `Retained<T>` values are ARC-managed and safe to construct/drop on
///   any thread.
/// - The `unsafe` pointer casts performed to reinterpret `NSArray<T>` as
///   `NSArray<U>` are sound because `NSArray` is covariant in its element
///   type in Objective-C and the cast stays within the same memory layout.
fn run_vision_ocr(
    image_bytes: &[u8],
    level: VNRequestTextRecognitionLevel,
) -> Result<OcrResult, OcrError> {
    // SAFETY: NSData::from_vec does not alias or mutate after construction.
    let ns_data: Retained<NSData> = NSData::from_vec(image_bytes.to_vec());

    // SAFETY: NSDictionary::new returns an empty, valid dictionary.
    let options: Retained<NSDictionary<objc2_vision::VNImageOption, AnyObject>> =
        NSDictionary::new();

    // Build the request before the handler so any config errors surface early.
    let request = build_text_request(level);

    let handler = VNImageRequestHandler::initWithData_options(
        VNImageRequestHandler::alloc(),
        &ns_data,
        &options,
    );

    // Build a single-element NSArray<VNRecognizeTextRequest> for performRequests:error:.
    // SAFETY: The array is created from a well-formed Retained<VNRecognizeTextRequest>.
    let req_array: Retained<NSArray<VNRecognizeTextRequest>> =
        NSArray::from_retained_slice(std::slice::from_ref(&request));

    // SAFETY: VNRequest is the superclass of VNRecognizeTextRequest; the
    // reinterpret is safe because NSArray is covariant and the underlying
    // Objective-C type system allows this upcast.
    let vn_req_array: &NSArray<objc2_vision::VNRequest> = unsafe {
        &*std::ptr::from_ref::<NSArray<VNRecognizeTextRequest>>(req_array.as_ref())
            .cast::<NSArray<objc2_vision::VNRequest>>()
    };

    if let Err(err) = handler.performRequests_error(vn_req_array) {
        let msg = err.localizedDescription().to_string();
        return Err(OcrError::Framework(msg));
    }

    Ok(extract_results(&request))
}

/// Build a `VNRecognizeTextRequest` with language correction.
fn build_text_request(level: VNRequestTextRecognitionLevel) -> Retained<VNRecognizeTextRequest> {
    let request = VNRecognizeTextRequest::new();
    request.setRecognitionLevel(level);
    request.setUsesLanguageCorrection(true);
    request.setAutomaticallyDetectsLanguage(true);
    request
}

/// Extract an [`OcrResult`] from a completed `VNRecognizeTextRequest`.
fn extract_results(request: &VNRecognizeTextRequest) -> OcrResult {
    let observations = request.results();

    let observations = match observations {
        Some(obs) if !obs.is_empty() => obs,
        _ => {
            return OcrResult {
                text: String::new(),
                language: None,
                confidence: 0.0,
                regions: vec![],
            };
        }
    };

    let mut regions = Vec::with_capacity(observations.len());
    let mut total_confidence = 0.0_f32;

    for obs in &observations {
        // topCandidates(1) returns the best recognition for this observation.
        let candidates = obs.topCandidates(1 as NSUInteger);
        let Some(candidate) = candidates.iter().next() else {
            continue;
        };

        // `candidate.string()` returns `Retained<NSString>`; convert explicitly.
        let ns_text: Retained<NSString> = candidate.string();
        let text = ns_text.to_string();
        let confidence = candidate.confidence();
        // SAFETY: boundingBox() returns a CGRect value by value — no lifetime hazards.
        let bbox = unsafe { obs.boundingBox() };

        // Vision uses bottom-left origin; convert to top-left for consistency.
        #[allow(clippy::cast_possible_truncation)]
        let region = OcrRegion {
            text,
            bounding_box: [
                bbox.origin.x as f32,
                1.0 - (bbox.origin.y as f32) - (bbox.size.height as f32),
                bbox.size.width as f32,
                bbox.size.height as f32,
            ],
            confidence,
        };

        total_confidence += confidence;
        regions.push(region);
    }

    #[allow(clippy::cast_precision_loss)]
    let avg_confidence = if regions.is_empty() {
        0.0
    } else {
        total_confidence / regions.len() as f32
    };

    let full_text = regions
        .iter()
        .map(|r| r.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");

    OcrResult {
        text: full_text,
        language: None, // Vision does not expose per-call language detection result
        confidence: avg_confidence,
        regions,
    }
}

// ─── Unit tests ───────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// MIK-11285: Accurate compiles a model for 15-57 s on first use, past the
    /// 3 s OCR stage budget, so the request must use Fast with correction on.
    #[test]
    fn request_uses_fast_level_with_language_correction() {
        let request = build_text_request(AppleVisionEngine::new().level);
        assert_eq!(
            request.recognitionLevel(),
            VNRequestTextRecognitionLevel::Fast
        );
        assert!(request.usesLanguageCorrection());
    }

    /// A video's pictures are read at the Accurate level, in any script.
    #[test]
    fn a_model_that_misses_much_of_the_text_is_damaged() {
        let words = |count: usize| "word ".repeat(count);
        assert!(misses_text(&words(79), &words(100)));
        assert!(!misses_text(&words(80), &words(100)));
        // Too little to tell, and a script the Fast level cannot read.
        assert!(!misses_text("", &words(49)));
        assert!(!misses_text(&words(16), ""));
    }

    #[test]
    fn a_damaged_model_is_removed_and_the_text_says_what_to_do() {
        let caches = tempfile::tempdir().unwrap();
        let stored = caches.path().join("com.apple.e5rt.e5bundlecache");
        std::fs::create_dir_all(stored.join("26B131")).unwrap();
        let said = renew(Some(stored.clone()));
        assert!(!stored.exists());
        assert!(caches.path().exists());
        assert!(said.contains("start nab again"), "{said}");

        let said = renew(Some(stored.clone()));
        assert!(said.contains(&stored.display().to_string()), "{said}");
    }

    #[test]
    fn thorough_request_uses_the_accurate_level() {
        let request = build_text_request(AppleVisionEngine::thorough().level);
        assert_eq!(
            request.recognitionLevel(),
            VNRequestTextRecognitionLevel::Accurate
        );
        assert!(request.automaticallyDetectsLanguage());
    }

    /// `AppleVisionEngine::name()` returns `"apple_vision"`.
    #[test]
    fn name_is_apple_vision() {
        let engine = AppleVisionEngine::new();
        assert_eq!(engine.name(), "apple_vision");
    }

    /// `is_available()` returns true on macOS (Vision always present).
    #[test]
    fn is_available_on_macos() {
        let engine = AppleVisionEngine::new();
        assert!(engine.is_available());
    }

    /// `supported_languages()` lists exactly the Fast level's languages.
    #[test]
    fn supported_languages_correct_set() {
        let engine = AppleVisionEngine::new();
        let langs = engine.supported_languages();

        assert_eq!(langs, ["en", "fr", "it", "de", "es", "pt"]);
        // Fast cannot read these, so they must not be advertised.
        for absent in &["ja", "zh-Hans", "ko", "ar", "ru", "fi", "sv"] {
            assert!(!langs.contains(absent), "{absent} must not be in list");
        }
    }

    /// `OcrRegion` bounding box is a normalized `[f32; 4]`.
    #[test]
    fn ocr_region_bounding_box_is_four_floats() {
        // GIVEN a region with known bounding box
        let region = OcrRegion {
            text: "test".to_string(),
            bounding_box: [0.1, 0.2, 0.5, 0.3],
            confidence: 0.9,
        };
        // THEN all four values are accessible
        assert_eq!(region.bounding_box.len(), 4);
        assert!((region.bounding_box[0] - 0.1).abs() < f32::EPSILON);
        assert!((region.bounding_box[2] - 0.5).abs() < f32::EPSILON);
    }
}
