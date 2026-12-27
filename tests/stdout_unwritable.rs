// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! A failed write to stdout must not panic (MIK-11307). Stdout is the requested
//! output, so a broken pipe ends quietly with exit 0 (as `nab models list | head`
//! should) and any other write error is an error exit, never exit 101.

#![cfg(unix)]

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const NAB: &str = env!("CARGO_BIN_EXE_nab");

#[derive(Clone, Copy)]
enum Sink {
    /// A pipe whose reader is gone: every write fails with EPIPE.
    BrokenPipe,
    /// `/dev/full`: every write fails with ENOSPC.
    #[cfg(target_os = "linux")]
    DevFull,
    /// Captured, so a test can see what the command printed.
    Writable,
}

fn run(profile: &Path, args: &[&str], sink: Sink) -> Output {
    let mut command = Command::new(NAB);
    command.args(args).stdin(Stdio::null());
    common::use_profile(&mut command, profile);
    match sink {
        Sink::BrokenPipe => {
            let (reader, writer) = std::io::pipe().expect("create pipe");
            drop(reader);
            command.stdout(writer);
        }
        #[cfg(target_os = "linux")]
        Sink::DevFull => {
            let full = std::fs::OpenOptions::new()
                .write(true)
                .open("/dev/full")
                .expect("open /dev/full");
            command.stdout(full);
        }
        Sink::Writable => {}
    }
    command.output().expect("run nab")
}

/// Commands that print a listing and return `Ok` offline. (`validate` prints
/// first too, but goes on to real network checks, so it is not run here.)
const LISTINGS: &[&[&str]] = &[
    &["rules", "list"],
    &["fingerprint", "--count", "1"],
    &["models", "list"],
    &["provider", "list"],
    &["doctor"],
];

/// Control: the command works with a writable stdout, so the failures below
/// come from the failed write and nothing else.
fn works_with_a_writable_stdout(args: &[&str]) {
    let profile = tempfile::tempdir().expect("profile dir");
    let output = run(profile.path(), args, Sink::Writable);
    assert!(output.status.success(), "{args:?}: {output:?}");
    assert!(!output.stdout.is_empty(), "{args:?} printed nothing");
}

#[test]
fn the_listings_work_with_a_writable_stdout() {
    for args in LISTINGS {
        works_with_a_writable_stdout(args);
    }
}

/// STDOUT.1: a closed reader (`nab ... | head`) is a quiet success.
#[test]
fn a_listing_into_a_closed_pipe_exits_zero_without_a_panic() {
    for args in LISTINGS {
        let profile = tempfile::tempdir().expect("profile dir");
        let output = run(profile.path(), args, Sink::BrokenPipe);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(0), "{args:?}: {output:?}");
        assert!(!stderr.contains("panicked"), "{args:?}: {stderr}");
    }
}

/// MIK-11464 guard: `nab upgrade` writes its report through the marked stdout
/// writer, so a closed reader is still a quiet exit 0 after `BrokenPipe` stopped
/// being quiet in general. The reader is gone before nab starts, so the first
/// write fails.
#[test]
fn the_upgrade_report_into_a_closed_pipe_exits_zero() {
    // Control: with a writable stdout the dry run prints its report, so the
    // closed pipe below fails a real write.
    let control_profile = tempfile::tempdir().expect("profile dir");
    let control = run(
        control_profile.path(),
        &["upgrade", "--dry-run"],
        Sink::Writable,
    );
    assert!(control.status.success(), "{control:?}");
    assert!(!control.stdout.is_empty(), "the dry run printed nothing");

    let profile = tempfile::tempdir().expect("profile dir");
    let output = run(profile.path(), &["upgrade", "--dry-run"], Sink::BrokenPipe);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(!stderr.contains("panicked"), "{stderr}");
    assert!(!stderr.contains("Broken pipe"), "{stderr}");
}

/// STDOUT.2: any other write error is an error exit with a message, not 101.
#[cfg(target_os = "linux")]
#[test]
fn a_listing_onto_a_full_disk_exits_one_with_a_message() {
    for args in LISTINGS {
        let profile = tempfile::tempdir().expect("profile dir");
        let output = run(profile.path(), args, Sink::DevFull);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{args:?}: {output:?}");
        assert!(
            stderr.contains("Failed to write to stdout"),
            "{args:?}: {stderr}"
        );
    }
}

fn sites_dir(profile: &Path) -> PathBuf {
    #[cfg(target_os = "macos")]
    let base = profile.join("Library/Application Support");
    #[cfg(not(target_os = "macos"))]
    let base = profile.join(".config");
    base.join("nab/sites")
}

fn exported_files(profile: &Path) -> usize {
    std::fs::read_dir(sites_dir(profile)).map_or(0, Iterator::count)
}

/// A command that prints and then acts must still act when stdout fails:
/// `rules export` prints each path it writes, and every rule file must land.
#[test]
fn a_closed_stdout_does_not_skip_the_work_after_a_print() {
    let control = tempfile::tempdir().expect("profile dir");
    let done = run(control.path(), &["rules", "export"], Sink::Writable);
    assert!(done.status.success(), "{done:?}");
    let expected = exported_files(control.path());
    assert!(expected > 1, "the control exported {expected} files");

    let profile = tempfile::tempdir().expect("profile dir");
    let output = run(profile.path(), &["rules", "export"], Sink::BrokenPipe);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(exported_files(profile.path()), expected);
}

/// The skill step's own failure (a differing file left in place) still decides
/// the exit status when the line it prints cannot be written: a piped run must
/// not end with 0.
#[test]
fn a_differing_skill_fails_the_exit_status_even_with_a_closed_stdout() {
    let sinks = [
        Sink::BrokenPipe,
        #[cfg(target_os = "linux")]
        Sink::DevFull,
    ];
    for sink in sinks {
        let profile = tempfile::tempdir().expect("profile dir");
        let skill = profile.path().join(".claude/skills/nab/SKILL.md");
        std::fs::create_dir_all(skill.parent().unwrap()).unwrap();
        std::fs::write(&skill, b"my own skill").unwrap();
        let output = run(
            profile.path(),
            &["mcp", "install", "--client", "claude-code"],
            sink,
        );
        assert!(!output.status.success(), "{output:?}");
        assert_eq!(std::fs::read(&skill).unwrap(), b"my own skill");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!stderr.contains("panicked"), "{stderr}");
    }
}
