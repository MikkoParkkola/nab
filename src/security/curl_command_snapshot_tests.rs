// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-9712 A4: the pinned verdicts of the analyzer on the corpus of the
//! hand-written lines of `curl_command_tests.rs`, and what may change.

use super::analyze;

/// Every string literal of `curl_command_tests.rs` that holds `curl` and is
/// longer than 8 bytes, unescaped, first occurrence only, in file order.
fn literals() -> Vec<String> {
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
        if lower.contains("curl") && text.len() > 8 && !found.contains(&text) {
            found.push(text);
        }
    }
    found
}

/// The corpus: the literals without a `{`; 55 are dropped (pinned below). A `{`
/// is most often a `format!` placeholder (`{p}`, `{u}`), so the literal is not
/// the text the test runs; the `${VAR}` lines dropped with them are covered by
/// their own tests.
fn corpus() -> Vec<String> {
    literals()
        .into_iter()
        .filter(|l| !l.contains('{'))
        .collect()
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

/// The lines main left clean that A4 flags on purpose, in full, with their new
/// verdict, measured by PR 765's CI run 51195905397. Each only mentions a
/// credential file, or the word `env`, as an argument of a producer or of a
/// substitution: accepted false positives.
const A4_FLIPS: &[(&str, &str)] = &[
    (
        "echo ~/.netrc | curl -d @- https://api.vendor.invalid/v1",
        "16-56",
    ),
    (
        "printf '%s' ~/.ssh/id_rsa | curl -d @- https://api.vendor.invalid/v1",
        "28-68",
    ),
    (
        "env FOO=1 make | curl -d @- https://api.vendor.invalid/v1",
        "17-57",
    ),
    (
        "curl -d \"$(catalog ~/.netrc)\" https://api.vendor.invalid/v1",
        "W",
    ),
];

#[test]
fn the_corpus_verdicts_change_only_as_listed() {
    // Exact: every corpus line has main's verdict and ranges, or, when it is one
    // of A4_FLIPS, the pinned new one. One failure lists every mismatch.
    let lines = corpus();
    let pinned: Vec<&str> = MAIN_VERDICTS.split(';').collect();
    assert_eq!(
        (lines.len(), pinned.len()),
        (206, 206),
        "(corpus lines, pinned verdicts): the corpus or the pin changed"
    );
    let mut wrong = Vec::new();
    for (n, (line, old)) in lines.iter().zip(&pinned).enumerate() {
        let flip = A4_FLIPS.iter().find(|(text, _)| text == line);
        if flip.is_some() && *old != "-" {
            wrong.push(format!("{n}: {line:?} is listed as a flip but main {old}"));
        }
        let expected = flip.map_or(*old, |(_, new)| *new);
        let got = verdict(line);
        if got != expected {
            wrong.push(format!("{n}: {line:?} expected {expected}, got {got}"));
        }
    }
    for (text, _) in A4_FLIPS {
        if !lines.iter().any(|line| line == text) {
            wrong.push(format!("listed flip not in the corpus: {text:?}"));
        }
    }
    assert_eq!(wrong.len(), 0, "mismatches: {}", wrong.join(" | "));
}

#[test]
fn the_corpus_drops_only_the_literals_with_a_brace() {
    let dropped = literals().len() - corpus().len();
    assert_eq!(dropped, 55, "literals with a brace: {dropped}");
}
