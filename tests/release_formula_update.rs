//! `scripts/release/update-nab-formula.rb` rewrites the tap formula's four
//! URL + sha256 pairs from a release's `checksums-sha256.txt` (MIK-11334).
//! The release workflow's `tap` job runs it; a wrong or partial rewrite must
//! fail the job instead of publishing a half-updated formula.

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/release_formula")
        .join(name)
}

fn run(formula: &Path, version: &str, checksums: &Path) -> Output {
    Command::new("ruby")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/release/update-nab-formula.rb"))
        .args([formula.as_os_str(), version.as_ref(), checksums.as_os_str()])
        .output()
        .expect("ruby must be on PATH")
}

fn temp_formula(dir: &Path) -> PathBuf {
    let path = dir.join("nab.rb");
    std::fs::copy(fixture("nab-old.rb"), &path).unwrap();
    path
}

#[test]
fn rewrites_all_four_platforms() {
    let dir = tempfile::tempdir().unwrap();
    let formula = temp_formula(dir.path());
    let out = run(&formula, "0.14.0", &fixture("checksums-0.14.0.txt"));
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let text = std::fs::read_to_string(&formula).unwrap();
    assert!(!text.contains("v0.1.0"), "old version left behind:\n{text}");
    assert_eq!(text.matches("/download/v0.14.0/nab-").count(), 4);
    for (asset, sha) in [
        (
            "nab-aarch64-apple-darwin",
            "509a1de4ee75eced13bf3ce68a2c4ecdfbcb693da74e363b2d750a73157dfed9",
        ),
        (
            "nab-x86_64-apple-darwin",
            "62bdd7b602719b8b8e7e636f677d172e43030b0857b2a0891eb1cc5152bb94eb",
        ),
        (
            "nab-aarch64-unknown-linux-gnu",
            "2cb4d8093e32174e69f889e8684609a2ceb4e2c5385a6bbb206cbb4a793bf722",
        ),
        (
            "nab-x86_64-unknown-linux-gnu",
            "a59839bb256f94095b88d5028c6d2923683d07ffebe40a96f27162ec77cfeeaf",
        ),
    ] {
        let pair = format!("v0.14.0/{asset}\"\n      sha256 \"{sha}\"");
        assert!(text.contains(&pair), "missing {asset} pair:\n{text}");
    }
}

#[test]
fn missing_checksum_fails_and_leaves_formula_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let formula = temp_formula(dir.path());
    let checksums = dir.path().join("checksums.txt");
    // Only one platform present.
    std::fs::write(
        &checksums,
        "509a1de4ee75eced13bf3ce68a2c4ecdfbcb693da74e363b2d750a73157dfed9  nab-aarch64-apple-darwin\n",
    )
    .unwrap();
    let before = std::fs::read(&formula).unwrap();
    let out = run(&formula, "0.14.0", &checksums);
    assert!(!out.status.success(), "must fail on a missing checksum");
    assert_eq!(std::fs::read(&formula).unwrap(), before);
}

#[test]
fn formula_without_a_platform_block_fails() {
    let dir = tempfile::tempdir().unwrap();
    let formula = dir.path().join("nab.rb");
    std::fs::write(&formula, "class Nab < Formula\nend\n").unwrap();
    let out = run(&formula, "0.14.0", &fixture("checksums-0.14.0.txt"));
    assert!(!out.status.success(), "must fail when no URL block matches");
}
