// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Errors of the full PDF reader that the fallback has to tell apart
//! (MIK-11447). A cut-off download that the library calls malformed is read by
//! the built-in reader, and so is any file when the library is missing; the
//! library's own password and security errors are never answered that way. The
//! kind is taken from the library's own error value, never from the words of
//! its message.

use pdfium_render::prelude::{PdfiumError, PdfiumInternalError};

/// Opening the file needs a password, or its permissions forbid reading it.
/// The caller gets this error and no text.
#[derive(Debug)]
pub(super) struct PasswordProtected;

impl std::fmt::Display for PasswordProtected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PDF is password-protected. Provide a decrypted version.")
    }
}

impl std::error::Error for PasswordProtected {}

/// Marks an open failure that the built-in reader may answer for: the library
/// found the bytes malformed.
#[derive(Debug)]
pub(super) struct UnparsablePdf;

impl std::fmt::Display for UnparsablePdf {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Failed to parse PDF")
    }
}

/// The library is not installed on this machine, so nothing was opened and
/// nothing is known about the file.
#[derive(Debug)]
pub(super) struct LibraryMissing(pub(super) String);

impl std::fmt::Display for LibraryMissing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for LibraryMissing {}

/// Turns the library's refusal to open a document into the error this module
/// reports.
pub(super) fn open_error(error: PdfiumError) -> anyhow::Error {
    match error {
        PdfiumError::PdfiumLibraryInternalError(
            PdfiumInternalError::PasswordError | PdfiumInternalError::SecurityError,
        ) => anyhow::Error::new(PasswordProtected),
        PdfiumError::PdfiumLibraryInternalError(PdfiumInternalError::FormatError) => {
            anyhow::Error::new(error).context(UnparsablePdf)
        }
        other => anyhow::Error::new(other).context("Failed to open PDF"),
    }
}

/// Whether the built-in reader may answer in place of the full reader after
/// `error`. The library's password and security errors block the fallback.
/// A malformed file and a missing library allow it, and neither says whether
/// the file is protected: that stays undetermined.
///
/// There is no byte-level test for encryption here on purpose: it would need a
/// PDF tokenizer, which nab has not. The built-in reader already reads such
/// files in the default build, with no encryption detection either, so the
/// result is the same as there, with a notice.
pub(super) fn may_fall_back(error: &anyhow::Error) -> bool {
    error.downcast_ref::<PasswordProtected>().is_none()
        && (error.downcast_ref::<UnparsablePdf>().is_some()
            || error.downcast_ref::<LibraryMissing>().is_some())
}

/// The single notice that tells the caller this text is not from the full
/// reader.
pub(super) fn fallback_notice(error: &anyhow::Error) -> String {
    format!(
        "The full PDF reader could not read this file ({error:#}); this text comes from \
         the fallback conversion and may be incomplete."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn internal(kind: PdfiumInternalError) -> PdfiumError {
        PdfiumError::PdfiumLibraryInternalError(kind)
    }

    #[test]
    fn a_protected_file_is_never_answered_by_the_built_in_reader() {
        for kind in [
            PdfiumInternalError::PasswordError,
            PdfiumInternalError::SecurityError,
        ] {
            let error = open_error(internal(kind));
            assert!(error.downcast_ref::<PasswordProtected>().is_some());
            assert!(!may_fall_back(&error));
            assert!(error.to_string().contains("password-protected"));
        }
    }

    #[test]
    fn only_a_malformed_file_is_answered_by_the_built_in_reader() {
        let malformed = open_error(internal(PdfiumInternalError::FormatError));
        assert!(may_fall_back(&malformed));
        assert_eq!(malformed.to_string(), "Failed to parse PDF");
        for kind in [
            PdfiumInternalError::FileError,
            PdfiumInternalError::PageError,
            PdfiumInternalError::Unknown,
        ] {
            let label = format!("{kind:?}");
            let other = open_error(internal(kind));
            assert!(!may_fall_back(&other), "{label}");
        }
    }

    #[test]
    fn a_missing_library_falls_back_and_says_what_to_install() {
        let missing = anyhow::Error::new(LibraryMissing("pdfium library not found".into()));
        assert!(may_fall_back(&missing));
        assert!(fallback_notice(&missing).contains("pdfium library not found"));
    }

    #[test]
    fn the_notice_names_the_cause_and_the_other_conversion() {
        let error = open_error(internal(PdfiumInternalError::FormatError));
        let notice = fallback_notice(&error);
        assert!(notice.starts_with("The full PDF reader could not read this file"));
        assert!(notice.contains("Failed to parse PDF"));
        assert!(notice.contains("fallback conversion"));
    }
}
