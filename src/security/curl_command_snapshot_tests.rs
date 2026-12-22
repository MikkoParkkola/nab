// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0

//! MIK-9712 A4: the pinned verdicts of the analyzer on the corpus of the
//! hand-written lines of `curl_command_tests.rs`, and what may change.

use super::analyze;

/// The hand-written lines of the corpus: every string literal of
/// `curl_command_tests.rs` that holds `curl`, is longer than 8 bytes and has no
/// format placeholder, unescaped, first occurrence only, in file order.
fn corpus() -> Vec<String> {
    let source = include_str!("curl_command_tests.rs");
    let bytes = source.as_bytes();
    let (mut found, mut at) = (Vec::<String>::new(), 0);
    while let Some(open) = source[at..].find('"').map(|n| n + at) {
        let (mut end, mut text, mut closed) = (open + 1, String::new(), false);
        while end < bytes.len() && bytes[end] != b'\n' {
            match bytes[end] {
                b'"' => {
                    closed = true;
                    break;
                }
                b'\\' if end + 1 < bytes.len() && bytes[end + 1] != b'\n' => {
                    text.push(match bytes[end + 1] {
                        b'n' => '\n',
                        b'r' => '\r',
                        b't' => '\t',
                        other => other as char,
                    });
                    end += 2;
                }
                other => {
                    text.push(other as char);
                    end += 1;
                }
            }
        }
        if !closed {
            at = open + 1;
            continue;
        }
        at = end + 1;
        let lower = text.to_ascii_lowercase();
        if lower.contains("curl") && text.len() > 8 && !text.contains('{') && !found.contains(&text)
        {
            found.push(text);
        }
    }
    found
}

/// The verdict on one line: `-` clean, `W` one finding over the whole text, else
/// the finding ranges `start-end` joined by `,`.
fn verdict(line: &str) -> String {
    let found = analyze(line.as_bytes());
    let whole = line.trim_end().len();
    match found.as_slice() {
        [] => "-".to_owned(),
        [one] if one.range.start == 0 && one.range.end == whole => "W".to_owned(),
        many => many
            .iter()
            .map(|f| format!("{}-{}", f.range.start, f.range.end))
            .collect::<Vec<_>>()
            .join(","),
    }
}

/// The analyzer's verdict on each corpus line on main (18bc88b7), in corpus
/// order, measured by running them (two halves of 103, 2026-12-22).
const MAIN_VERDICTS: &str = concat!(
    "-;-;-;-;-;-;-;11-50;W;15-47;23-56;22-54;16-48;6-39;11-44;W;W;W;W;-;-;-;-;-;-;W;W;W;W;W;W;W;W;W;W;W;W;W;W;W;W;W;W;W;W;-;-;-;-;-;-;-;-;W;23-55;22-54;21-53;12-44;18-50;24-56;6-38;11-43;16-56;W;W;W;W;W;W;15-46;-;-;W;W;W;W;W;-;-;-;-;-;-;-;-;W;W;W;W;W;11-50;6-45;4-43;5-44;9-48;4-43;W;-;-;-;-;-;-",
    ";",
    "-;-;51-90;34-67;-;-;-;-;-;-;-;-;-;-;-;-;-;-;-;-;-;-;-;-;-;-;-;-;W;W;15-46;W;6-44;-;-;-;24-62;16-54;12-58;W;W;W;W;W;W;W;0-44;W;-;-;W;W;-;-;-;-;-;-;-;-;-;-;-;W;-;-;-;36-67;-;-;W;W;W;W;W;-;-;-;-;W;W;-;-;-;-;W;W;W;W;W;W;W;W;-;-;-;-;-;-;-;-;-;-"
);

/// Parts of the lines main left clean and A4 flags on purpose: the accepted
/// false positives, where the text of a producer or of a substitution only
/// mentions a credential file, or the word `env`, as an argument.
const ACCEPTED_NEW_FLAGS: &[&str] = &[
    "echo ~/.netrc |",
    "printf '%s' ~/.ssh/id_rsa |",
    "env FOO=1 make |",
    "$(catalog ~/.netrc)",
];

#[test]
fn the_corpus_verdicts_change_only_as_listed() {
    // Exact: the analyzer's verdict AND finding range on every hand-written line
    // equals main's, except that a line main left clean may be flagged when it
    // holds a part from ACCEPTED_NEW_FLAGS. Nothing flagged on main may become
    // clean or move.
    let lines = corpus();
    let pinned: Vec<&str> = MAIN_VERDICTS.split(';').collect();
    assert_eq!(
        lines.len(),
        206,
        "the corpus changed: {} lines",
        lines.len()
    );
    assert_eq!(pinned.len(), lines.len());
    let mut accepted_seen = 0;
    for (line, old) in lines.iter().zip(&pinned) {
        let now = verdict(line);
        if now == *old {
            continue;
        }
        let accepted = ACCEPTED_NEW_FLAGS.iter().any(|part| line.contains(part));
        assert!(*old == "-" && accepted, "{line:?}: main {old}, now {now}");
        accepted_seen += 1;
    }
    assert_eq!(accepted_seen, ACCEPTED_NEW_FLAGS.len());
}
