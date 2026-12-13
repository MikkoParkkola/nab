//! The bump-fingerprint workflow's rewrite of the bundled browser versions
//! (MIK-11367). The workflow runs scripts/bump_fingerprint.py; this runs the
//! same script on a copy of the real source file with fixture versions, so a
//! rewrite that deletes a field, or leaves the list unchanged, fails here
//! before it reaches a weekly bump.

#![cfg(unix)]

use std::path::Path;
use std::process::Command;

fn rewritten(dir: &Path) -> String {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/fingerprint/autoupdate.rs");
    let target = dir.join("autoupdate.rs");
    std::fs::copy(&source, &target).expect("copy the real source file");
    let chrome = dir.join("chrome.json");
    std::fs::write(
        &chrome,
        r#"{"versions":[
            {"version":"210.0.1.2"},{"version":"210.0.1.1"},{"version":"209.0.5.5"},
            {"version":"208.0.4.4"},{"version":"207.0.3.3"},{"version":"206.0.2.2"},
            {"version":"205.0.1.1"},{"version":"204.0.1.1"}]}"#,
    )
    .expect("write chrome fixture");
    let firefox = dir.join("firefox.json");
    std::fs::write(&firefox, r#"{"LATEST_FIREFOX_VERSION":"230.0.1"}"#)
        .expect("write firefox fixture");
    let output = Command::new("python3")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/bump_fingerprint.py"))
        .args([&target, &chrome, &firefox])
        .output()
        .expect("run python3");
    assert!(output.status.success(), "{output:?}");
    std::fs::read_to_string(&target).expect("read the rewritten file")
}

fn count(text: &str, needle: &str) -> usize {
    text.matches(needle).count()
}

#[test]
fn a_bump_updates_chrome_and_firefox_and_keeps_every_field() {
    let dir = tempfile::tempdir().expect("temp dir");
    let text = rewritten(dir.path());

    // Each list appears once, and Chrome and Firefox carry the fixture versions.
    for field in ["chrome: vec![", "firefox: vec![", "safari: vec!["] {
        assert_eq!(count(&text, field), 1, "{field} must appear exactly once");
    }
    assert!(text.contains(r#"("210".into(), "210.0.1.2".into()),"#));
    assert!(text.contains(r#"("206".into(), "206.0.2.2".into()),"#));
    assert!(!text.contains(r#"("205".into()"#), "only the newest five Chrome majors");
    assert!(!text.contains(r#"("159".into()"#), "the old Chrome list is gone");
    for version in ["230.0", "229.0", "228.0", "227.0"] {
        assert!(text.contains(&format!("\"{version}\".into(),")), "{version}");
    }
    assert!(!text.contains(r#""162.0".into(),"#), "the old Firefox list is gone");

    // Safari is not a bumped field: its list is kept as it was.
    assert!(text.contains(r#"("18.5".into(), "620.1.16".into()),"#));
    assert!(text.contains(r#"("18.2".into(), "619.1.15".into()),"#));

    // The default block still has its three closers, and the date moved.
    assert_eq!(count(&text, "\n            ],\n"), 3, "list closers");
    assert!(!text.contains("Last refreshed: 2026-12-09"), "date not stamped");
}

#[test]
fn the_rewritten_source_still_parses() {
    let dir = tempfile::tempdir().expect("temp dir");
    let text = rewritten(dir.path());
    let target = dir.path().join("autoupdate.rs");
    std::fs::write(&target, text).expect("write the rewritten file");
    // rustfmt parses the file and fails on invalid Rust; a toolchain without it
    // cannot run this check.
    match Command::new("rustfmt")
        .args(["--edition", "2024", "--check"])
        .arg(&target)
        .output()
    {
        Ok(output) => assert!(output.status.success(), "{output:?}"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => panic!("run rustfmt: {error}"),
    }
}
