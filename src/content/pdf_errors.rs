//! Errors of the full PDF reader that the fallback has to tell apart
//! (MIK-11447). A cut-off download that the library calls malformed is read by
//! the built-in reader; a protected file never is; a missing library is, as
//! long as the body does not look encrypted. The kind is taken from the
//! library's own error value, never from the words of its message.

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
/// `error`.
///
/// A malformed file or a missing library: yes, unless the body carries an
/// encryption entry. A cut-off file can still be a protected one, and without
/// the library nobody can say, and text pulled from a protected file by the
/// built-in reader would be noise behind a success exit.
pub(super) fn may_fall_back(error: &anyhow::Error, body: &[u8]) -> bool {
    if error.downcast_ref::<PasswordProtected>().is_some() || looks_encrypted(body) {
        return false;
    }
    error.downcast_ref::<UnparsablePdf>().is_some()
        || error.downcast_ref::<LibraryMissing>().is_some()
}

/// Whether the body holds an `/Encrypt` entry: the key followed, after any
/// white space, by an object number or a dictionary. The bare word in
/// ordinary page text does not count.
fn looks_encrypted(body: &[u8]) -> bool {
    let key = b"/Encrypt";
    body.windows(key.len())
        .enumerate()
        .filter(|(_, window)| *window == key)
        .any(|(at, _)| {
            body[at + key.len()..]
                .iter()
                .find(|byte| !byte.is_ascii_whitespace())
                .is_some_and(|byte| byte.is_ascii_digit() || *byte == b'<')
        })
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
            assert!(!may_fall_back(&error, b"%PDF-1.4"));
            assert!(error.to_string().contains("password-protected"));
        }
    }

    #[test]
    fn only_a_malformed_file_is_answered_by_the_built_in_reader() {
        let malformed = open_error(internal(PdfiumInternalError::FormatError));
        assert!(may_fall_back(&malformed, b"%PDF-1.4"));
        assert_eq!(malformed.to_string(), "Failed to parse PDF");
        for kind in [
            PdfiumInternalError::FileError,
            PdfiumInternalError::PageError,
            PdfiumInternalError::Unknown,
        ] {
            let other = open_error(internal(kind));
            assert!(!may_fall_back(&other, b"%PDF-1.4"), "{kind:?}");
        }
    }

    #[test]
    fn a_missing_library_falls_back_unless_the_body_is_marked_encrypted() {
        let missing = anyhow::Error::new(LibraryMissing("pdfium library not found".into()));
        assert!(may_fall_back(&missing, b"%PDF-1.4\n1 0 obj << >> endobj"));
        assert!(!may_fall_back(
            &missing,
            b"%PDF-1.4\ntrailer << /Encrypt 5 0 R >>"
        ));
    }

    #[test]
    fn a_damaged_file_that_looks_encrypted_is_not_answered_either() {
        let malformed = open_error(internal(PdfiumInternalError::FormatError));
        assert!(!may_fall_back(
            &malformed,
            b"%PDF-1.4\ntrailer << /Size 9 /Encrypt\n 5 0 R >>"
        ));
        assert!(!may_fall_back(
            &malformed,
            b"%PDF-1.4 /Encrypt<</Filter /Standard>>"
        ));
    }

    #[test]
    fn the_word_in_ordinary_text_does_not_count_as_an_encryption_entry() {
        let missing = anyhow::Error::new(LibraryMissing("pdfium library not found".into()));
        assert!(may_fall_back(
            &missing,
            b"%PDF-1.4\n(a note about the /Encrypt dictionary) Tj"
        ));
        assert!(may_fall_back(&missing, b"%PDF-1.4 /Encrypt"));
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
