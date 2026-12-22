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

/// One verdict per line, separated by `;`: `-` clean, `W` one finding over the
/// whole text, else the finding ranges `start-end` joined by `,`.
fn verdicts(lines: &[String]) -> String {
    let codes: Vec<String> = lines
        .iter()
        .map(|line| {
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
        })
        .collect();
    codes.join(";")
}

#[test]
fn zz_probe_snapshot() {
    // Print-only, in two halves (the proof tool cuts the message): SLICE is 0 or 1.
    const SLICE: usize = 0;
    let lines = corpus();
    let half = lines.len().div_ceil(2);
    let part = &lines[SLICE * half..((SLICE + 1) * half).min(lines.len())];
    panic!("SNAP {} lines {}: {}", lines.len(), SLICE, verdicts(part));
}
