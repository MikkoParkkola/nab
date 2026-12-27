// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! The bump-fingerprint workflow's rewrite of the bundled browser versions
//! (MIK-11367). The workflow runs `scripts/bump_fingerprint.py`; this runs the
//! same script on a copy of the real source file with fixture versions, so a
//! rewrite that deletes a field, or leaves the list unchanged, fails here
//! before it reaches a weekly bump. The fixture versions are newer than any
//! real ones, and the assertions compare against the file as it is, so a bump
//! that lands in the repository does not break the test.

// Unix only: the workflow runs on Linux, and the Windows jobs run only the CLI
// suites (cli_fetch, cli_auth), never this file.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::Command;

/// Whether python3 can run here. Without it the script cannot run, so a test
/// stands down with a visible note instead of failing for a missing tool.
fn python3_available() -> bool {
    let found = Command::new("python3").arg("--version").output().is_ok();
    if !found {
        let _ = std::io::Write::write_all(
            &mut std::io::stderr(),
            b"SKIPPED: python3 is not installed; the bump script was not run\n",
        );
    }
    found
}

const TODAY: &str = "2099-01-02";
const CLOSER: &str = "            ],\n";

struct Run {
    original: String,
    rewritten: String,
    target: PathBuf,
}

fn run(dir: &Path) -> Run {
    run_on(dir, |text| text)
}

/// Run the script on a copy of the real source after `edit` has changed it.
fn run_on(dir: &Path, edit: impl FnOnce(String) -> String) -> Run {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/fingerprint/autoupdate.rs");
    let target = dir.join("autoupdate.rs");
    let edited = edit(std::fs::read_to_string(&source).expect("read the real source file"));
    std::fs::write(&target, &edited).expect("write the copy");
    let chrome = dir.join("chrome.json");
    std::fs::write(
        &chrome,
        r#"{"versions":[
            {"version":"910.0.1.2"},{"version":"910.0.1.1"},{"version":"909.0.5.5"},
            {"version":"908.0.4.4"},{"version":"907.0.3.3"},{"version":"906.0.2.2"},
            {"version":"905.0.1.1"},{"version":"904.0.1.1"}]}"#,
    )
    .expect("write chrome fixture");
    let firefox = dir.join("firefox.json");
    std::fs::write(&firefox, r#"{"LATEST_FIREFOX_VERSION":"930.0.1"}"#)
        .expect("write firefox fixture");
    let output = Command::new("python3")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/bump_fingerprint.py"))
        .args([&target, &chrome, &firefox])
        .env("BUMP_FINGERPRINT_TODAY", TODAY)
        .output()
        .expect("run python3");
    assert!(output.status.success(), "{output:?}");
    Run {
        original: edited,
        rewritten: std::fs::read_to_string(&target).expect("read the rewritten file"),
        target,
    }
}

/// The lines of `field`'s list in `text`: between its `vec![` and its closing
/// line (`],`, possibly followed by a comment).
fn list<'a>(text: &'a str, field: &str) -> &'a str {
    let opener = format!("            {field}: vec![\n");
    assert_eq!(text.matches(&opener).count(), 1, "{field} must appear once");
    let start = text.find(&opener).expect("the list") + opener.len();
    let mut end = start;
    for line in text[start..].split_inclusive('\n') {
        if line.starts_with("            ],") {
            break;
        }
        end += line.len();
    }
    &text[start..end]
}

#[test]
fn a_bump_updates_chrome_and_firefox_and_keeps_safari() {
    if !python3_available() {
        return;
    }
    let dir = tempfile::tempdir().expect("temp dir");
    let run = run(dir.path());

    let chrome: Vec<&str> = list(&run.rewritten, "chrome").lines().collect();
    assert_eq!(
        chrome,
        [
            r#"                ("910".into(), "910.0.1.2".into()),"#,
            r#"                ("909".into(), "909.0.5.5".into()),"#,
            r#"                ("908".into(), "908.0.4.4".into()),"#,
            r#"                ("907".into(), "907.0.3.3".into()),"#,
            r#"                ("906".into(), "906.0.2.2".into()),"#,
        ]
    );
    let firefox: Vec<&str> = list(&run.rewritten, "firefox").lines().collect();
    assert_eq!(
        firefox,
        [
            r#"                "930.0".into(),"#,
            r#"                "929.0".into(),"#,
            r#"                "928.0".into(),"#,
            r#"                "927.0".into(),"#,
        ]
    );
    // Safari is not a bumped field: its list is exactly what it was.
    let safari = list(&run.rewritten, "safari");
    assert_ne!(safari, "", "the Safari list is empty");
    assert_eq!(safari, list(&run.original, "safari"));

    // The three lists still close, and the stamp moved.
    assert_eq!(run.rewritten.matches(&format!("\n{CLOSER}")).count(), 3);
    assert!(run.rewritten.contains(&format!("Last refreshed: {TODAY}")));
}

/// A valid comment after a list's closing `],` must not make the rewrite run on
/// into the next list.
#[test]
fn a_comment_after_a_closing_line_does_not_swallow_the_next_list() {
    if !python3_available() {
        return;
    }
    let dir = tempfile::tempdir().expect("temp dir");
    let run = run_on(dir.path(), |text| {
        let start = text
            .find("            firefox: vec![\n")
            .expect("the firefox list");
        let closer = start + text[start..].find(CLOSER).expect("its closing line");
        let mut edited = text;
        edited.insert_str(closer + "            ],".len(), " // newest first");
        edited
    });
    let safari = list(&run.rewritten, "safari");
    assert_ne!(safari, "", "the Safari list is empty");
    assert_eq!(safari, list(&run.original, "safari"));
    assert_eq!(list(&run.rewritten, "firefox").lines().count(), 4);
    assert!(run.rewritten.contains("            ], // newest first\n"));
}

#[test]
fn the_rewritten_source_still_parses() {
    if !python3_available() {
        return;
    }
    let dir = tempfile::tempdir().expect("temp dir");
    let run = run(dir.path());
    // rustfmt parses the file and fails on invalid Rust; a toolchain without it
    // cannot run this check.
    match Command::new("rustfmt")
        .args(["--edition", "2024", "--check"])
        .arg(&run.target)
        .output()
    {
        Ok(output) => assert!(output.status.success(), "{output:?}"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => panic!("run rustfmt: {error}"),
    }
}

#[test]
fn a_missing_list_stops_the_run_instead_of_editing_around_it() {
    if !python3_available() {
        return;
    }
    let dir = tempfile::tempdir().expect("temp dir");
    let source = dir.path().join("autoupdate.rs");
    std::fs::write(&source, "fn main() {}\n").expect("write a file with no lists");
    let chrome = dir.path().join("chrome.json");
    std::fs::write(&chrome, r#"{"versions":[{"version":"910.0.1.2"}]}"#).expect("fixture");
    let firefox = dir.path().join("firefox.json");
    std::fs::write(&firefox, r#"{"LATEST_FIREFOX_VERSION":"930.0.1"}"#).expect("fixture");
    let output = Command::new("python3")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/bump_fingerprint.py"))
        .args([&source, &chrome, &firefox])
        .output()
        .expect("run python3");
    assert!(!output.status.success(), "{output:?}");
    assert_eq!(
        std::fs::read_to_string(&source).unwrap(),
        "fn main() {}\n",
        "the file must be left alone"
    );
}

const GOOD_CHROME: &str = r#"{"versions":[{"version":"910.0.1.2"}]}"#;
const GOOD_FIREFOX: &str = r#"{"LATEST_FIREFOX_VERSION":"930.0.1"}"#;
const EMPTY_CHROME: &str = r#"{"versions":[]}"#;
const EMPTY_FIREFOX: &str = r#"{"LATEST_FIREFOX_VERSION":"0.0"}"#;

/// MIK-11387: a download that succeeds but holds no versions (or no JSON at
/// all) reaches the script as empty data. The script must stop with a message
/// naming the input, not report "nothing patched" and succeed, or the weekly
/// job goes green while versions go stale. (A failed download never gets here:
/// the workflow's fetch step fails first.)
#[test]
fn empty_version_data_fails_the_run_and_names_the_input() {
    if !python3_available() {
        return;
    }
    let cases = [
        (EMPTY_CHROME, GOOD_FIREFOX, vec!["Chrome"]),
        (GOOD_CHROME, EMPTY_FIREFOX, vec!["Firefox"]),
        (EMPTY_CHROME, EMPTY_FIREFOX, vec!["Chrome", "Firefox"]),
        // A 200 response with an empty body is not JSON at all.
        ("", GOOD_FIREFOX, vec!["Chrome"]),
        (GOOD_CHROME, "", vec!["Firefox"]),
    ];
    for (chrome_json, firefox_json, named) in cases {
        let dir = tempfile::tempdir().expect("temp dir");
        let real = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/fingerprint/autoupdate.rs");
        let original = std::fs::read_to_string(real).expect("read the real source file");
        let source = dir.path().join("autoupdate.rs");
        std::fs::write(&source, &original).expect("write the copy");
        let chrome = dir.path().join("chrome.json");
        std::fs::write(&chrome, chrome_json).expect("fixture");
        let firefox = dir.path().join("firefox.json");
        std::fs::write(&firefox, firefox_json).expect("fixture");
        let output = Command::new("python3")
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/bump_fingerprint.py"))
            .args([&source, &chrome, &firefox])
            .env("BUMP_FINGERPRINT_TODAY", TODAY)
            .output()
            .expect("run python3");
        assert!(
            !output.status.success(),
            "{chrome_json} {firefox_json}: {output:?}"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        for name in named {
            assert!(stderr.contains(name), "stderr must name {name}: {stderr}");
        }
        assert_eq!(
            std::fs::read_to_string(&source).unwrap(),
            original,
            "the file must be left alone"
        );
    }
}
