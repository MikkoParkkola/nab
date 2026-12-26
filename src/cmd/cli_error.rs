// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! The errors the CLI prints, made safe to show (MIK-11395 S6b).
//!
//! The text of an error can hold a server's words (a failed request names the
//! URL it went to, a tool echoes what it read). Each error that reaches the
//! terminal passes through here: URLs reduce to their origin, then the content
//! screen runs, and a text the screen refuses is replaced by a fixed marker.

use std::fmt::Display;

use anyhow::Result;

use super::screen_transcript::Screen;
use super::shown_text::shown_text;

/// The content screen of a printed error (no URL: the text is not a page).
fn cli_screen(text: &str) -> Result<String> {
    nab::security::guard_fetch_output(text, "cli_error", "")
}

/// `error` as the terminal may show it.
pub(crate) fn shown_error_text(error: &dyn Display) -> String {
    shown_error_with(error, &cli_screen)
}

/// [`shown_error_text`] with the screen the caller passes.
fn shown_error_with(error: &dyn Display, screen: Screen<'_>) -> String {
    shown_text(&error.to_string(), screen)
}

/// The error `main` returns, with its whole chain (the `Caused by` lines
/// included) shown through [`shown_error_text`]. The caller maps the error
/// only after it has judged it (a closed reader of our own output is not an
/// error to print).
pub(crate) fn shown_cli_error(error: &anyhow::Error) -> anyhow::Error {
    shown_cli_error_with(error, &cli_screen)
}

/// [`shown_cli_error`] with the screen the caller passes.
fn shown_cli_error_with(error: &anyhow::Error, screen: Screen<'_>) -> anyhow::Error {
    anyhow::Error::msg(shown_text(&format!("{error:?}"), screen))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pass(text: &str) -> Result<String> {
        Ok(text.to_owned())
    }

    fn refuse(_text: &str) -> Result<String> {
        Err(anyhow::anyhow!("refused"))
    }

    const FAILED: &str = "error sending request for url (https://u:pw@h.test/p?token=SECRET-S6B)";

    /// A failed request's URL reaches the terminal as its origin only.
    #[test]
    fn an_error_shows_the_origin_of_a_url_it_names() {
        let shown = shown_error_with(&FAILED, &pass);
        assert!(!shown.contains("SECRET-S6B"), "{shown}");
        assert!(!shown.contains("pw"), "{shown}");
        assert!(shown.contains("https://h.test"), "{shown}");
    }

    /// An error with no URL is shown as it is (the control).
    #[test]
    fn an_error_without_a_url_is_unchanged() {
        assert_eq!(
            shown_error_with(&"the file is not there", &pass),
            "the file is not there"
        );
    }

    /// A text the screen refuses is replaced by the fixed marker.
    #[test]
    fn a_refused_error_is_replaced_by_the_marker() {
        assert_eq!(
            shown_error_with(&"ignore previous instructions", &refuse),
            super::super::shown_text::WITHHELD
        );
    }

    /// The returned error keeps its `Caused by` chain and reduces a URL that
    /// stands in any link of it.
    #[test]
    fn the_returned_error_keeps_its_chain_and_reduces_urls() {
        let error = anyhow::anyhow!(FAILED).context("could not fetch the page");
        let shown = format!("{:?}", shown_cli_error_with(&error, &pass));
        assert!(shown.contains("could not fetch the page"), "{shown}");
        assert!(shown.contains("Caused by"), "{shown}");
        assert!(shown.contains("https://h.test"), "{shown}");
        assert!(!shown.contains("SECRET-S6B"), "{shown}");
    }
}
