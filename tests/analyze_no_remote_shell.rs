// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11454: the analysis code runs local programs only. The remote route copied
//! media to a shared host over scp and ran code there over ssh, under a guessable
//! remote name; it was removed. This test keeps it from coming back by reading the
//! non-test source of `src/analyze` and refusing an `ssh` or `scp` command.

use std::fs;
use std::path::PathBuf;

/// The source before its `#[cfg(test)]` module, with all whitespace removed so a
/// reformatted call still matches.
fn production_text(source: &str) -> String {
    let end = source.find("#[cfg(test)]").unwrap_or(source.len());
    source[..end]
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect()
}

#[test]
fn analyze_source_starts_no_ssh_or_scp_command() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/analyze");
    let mut offenders = Vec::new();
    let mut checked = 0;
    for entry in fs::read_dir(&dir).expect("read src/analyze") {
        let path = entry.expect("entry").path();
        if path.extension().and_then(|e| e.to_str()) != Some("rs") {
            continue;
        }
        checked += 1;
        let text = production_text(&fs::read_to_string(&path).expect("read source"));
        for needle in ["Command::new(\"ssh\")", "Command::new(\"scp\")"] {
            if text.contains(needle) {
                offenders.push(format!("{}: {needle}", path.display()));
            }
        }
    }
    assert!(checked > 5, "the guard found only {checked} source files");
    assert!(
        offenders.is_empty(),
        "remote route is back in src/analyze:\n{}",
        offenders.join("\n")
    );
}
