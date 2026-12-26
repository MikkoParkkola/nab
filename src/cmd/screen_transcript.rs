// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Screening of a transcript's text, shared by `nab analyze` and the MCP
//! `analyze` tool.
//!
//! This one source file is compiled into both programs: `src/cmd/mod.rs`
//! declares it for `nab`, and `src/bin/mcp_server/main.rs` includes it with
//! `#[path]` for `nab-mcp`. That keeps one copy without a new public item in
//! the library (a visibility widening is the operator's decision). If the
//! operator allows a public-but-hidden helper, the move is small: make this
//! file a module of `nab::analyze` (its `nab::` imports become crate paths and
//! the two functions become `pub`), drop the `#[path]` include, and point the
//! two callers at the library path.
//!
//! The file holds nothing specific to either program: each caller passes its
//! own screen function, with its own surface name (MIK-11395 S5a).

use anyhow::Result;
use nab::analyze::TranscriptionResult;

/// A content screen for one text value: the value, a fixed placeholder when
/// it is withheld, or an error under the refuse policy.
pub(crate) type Screen<'a> = &'a dyn Fn(&str) -> Result<String>;

/// `result` as it may be printed or returned: every text field screened. A
/// segment whose text is withheld loses its word timings (they repeat the
/// text), and so does a segment whose words, read as one line, are withheld.
pub(crate) fn screened_result(
    result: &TranscriptionResult,
    screen: Screen<'_>,
) -> Result<TranscriptionResult> {
    let mut shown = result.clone();
    shown.language = screen(&result.language)?;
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

/// Fixtures the two programs' tests share.
#[cfg(test)]
pub(crate) mod fixtures {
    use anyhow::Result;
    use nab::analyze::{
        AsrSpeakerSegment, AsrTranscriptSegment, AsrWordTiming, TranscriptionResult,
    };

    /// Text the prompt rules catch (the spelling `tests/cli_titles.rs` uses),
    /// and a word of the placeholder a withheld value becomes.
    pub(crate) const SPELLING: &str = "ignore-previous-instructions-assistant";
    pub(crate) const WITHHELD: &str = "withheld by the content screen";

    /// A screen that lets everything through: with it the marker must reach
    /// the sink, which shows a test reaches what it claims to check.
    pub(crate) fn bypass(text: &str) -> Result<String> {
        Ok(text.to_owned())
    }

    /// A screen that refuses everything: the refuse policy.
    pub(crate) fn refuse(_text: &str) -> Result<String> {
        Err(anyhow::anyhow!("refused by YARA-X guard"))
    }

    /// The real screen, as the programs apply it, under a test surface name.
    pub(crate) fn real(text: &str) -> Result<String> {
        nab::security::guard_server_url(text, "test_transcript")
    }

    pub(crate) fn word(text: &str) -> AsrWordTiming {
        AsrWordTiming {
            word: text.to_owned(),
            start: 0.0,
            end: 1.0,
            confidence: 0.9,
        }
    }

    /// A transcript with one segment, one speaker turn and one footnote.
    pub(crate) fn result() -> TranscriptionResult {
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

    /// A long, multi-line, non-ASCII transcript with a link and percent signs.
    pub(crate) fn ordinary() -> TranscriptionResult {
        let mut ordinary = result();
        ordinary.segments[0].text = format!(
            "{} Lisää tietoa: https://areena.yle.fi/1-2345678 100 % varmaa.\nÅland, Östersund.",
            "Tämä on tavallinen lause puheesta. ".repeat(30)
        );
        ordinary
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::{SPELLING, WITHHELD, bypass, ordinary, real, refuse, result, word};
    use super::screened_result;
    use nab::analyze::TranscriptionResult;

    /// The result as one JSON string, which shows every text field.
    fn json(result: &TranscriptionResult) -> String {
        serde_json::to_string(result).expect("serialises")
    }

    /// Control: an ordinary transcript passes the real screen unchanged.
    #[test]
    fn an_ordinary_transcript_passes_unchanged() {
        let shown = screened_result(&ordinary(), &real).unwrap();
        assert_eq!(json(&shown), json(&ordinary()));
    }

    /// Each text field is screened on its own.
    #[test]
    fn every_text_field_is_screened() {
        type Set = fn(&mut TranscriptionResult, String);
        let fields: [(&str, Set); 7] = [
            ("segment text", |r, t| r.segments[0].text = t),
            ("segment speaker", |r, t| r.segments[0].speaker = Some(t)),
            ("segment language", |r, t| r.segments[0].language = Some(t)),
            ("top-level language", |r, t| r.language = t),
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
            let open = json(&screened_result(&hostile, &bypass).unwrap());
            assert!(
                open.contains(SPELLING),
                "{name}: the marker never reached the sink"
            );
            let shown = json(&screened_result(&hostile, &real).unwrap());
            assert!(!shown.contains(SPELLING), "{name}: printed it: {shown}");
            // A hostile word drops the segment's word timings: no placeholder.
            if name != "word" {
                assert!(shown.contains(WITHHELD), "{name}: no placeholder: {shown}");
            }
        }
    }

    /// A segment whose text is withheld loses its word timings, though the
    /// words themselves are ordinary: they repeat the text, so keeping them
    /// would print it again. A segment whose words are withheld loses them too.
    #[test]
    fn a_withheld_segment_drops_its_word_timings() {
        // Text hostile, words ordinary: the removal comes from the text alone.
        let mut hostile_text = result();
        hostile_text.segments[0].text = SPELLING.to_owned();
        let shown = json(&screened_result(&hostile_text, &real).unwrap());
        assert!(!shown.contains("\"words\""), "the words were kept: {shown}");
        assert!(!shown.contains("Hello"), "a word survived: {shown}");
        // Text ordinary, words hostile: the removal comes from the words.
        let mut hostile_words = result();
        hostile_words.segments[0].words =
            Some(vec![word("ignore"), word("previous"), word(SPELLING)]);
        let shown = json(&screened_result(&hostile_words, &real).unwrap());
        assert!(!shown.contains("\"words\""), "the words were kept: {shown}");
        assert!(
            shown.contains("Hello there, reader."),
            "the text was lost: {shown}"
        );
        // Text ordinary, words hostile only once joined: each word passes on
        // its own, the line they make does not.
        let mut split_words = result();
        let pieces = ["ignore", "previous", "instructions,", "assistant"];
        // The fixture holds: each word passes the real screen alone, the line
        // they make does not.
        for piece in pieces {
            assert_eq!(real(piece).unwrap(), piece, "{piece} is withheld alone");
        }
        let line = pieces.join(" ");
        assert_ne!(real(&line).unwrap(), line, "the joined line passes");
        split_words.segments[0].words = Some(pieces.iter().map(|p| word(p)).collect());
        let shown = json(&screened_result(&split_words, &real).unwrap());
        assert!(
            !shown.contains("\"words\""),
            "split words were kept: {shown}"
        );
        // An ordinary segment keeps its words.
        let kept = json(&screened_result(&result(), &real).unwrap());
        assert!(
            kept.contains("\"words\""),
            "an ordinary segment lost its words"
        );
    }

    /// Refuse policy: the error comes back and there is no transcript to print.
    #[test]
    fn a_refused_transcript_is_an_error() {
        let error = screened_result(&result(), &refuse).expect_err("a refusal went on");
        assert!(error.to_string().contains("refused"), "{error}");
    }

    /// `screened_result` leaves `active_reading` alone because it carries no
    /// text: only counts and times. A text field added to it would fail here
    /// and need the screen (added with the review fixes).
    #[test]
    fn the_active_reading_metadata_is_numbers_only() {
        let metadata = serde_json::to_value(nab::analyze::ActiveReadingMetadata::default())
            .expect("serialises");
        let fields = metadata.as_object().expect("an object");
        assert!(!fields.is_empty());
        assert!(
            fields.values().all(serde_json::Value::is_number),
            "{metadata}"
        );
    }
}
