// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11395 SNK.3: what both programs print when they panic. The panic is
//! planted (debug builds read `NAB_PLANTED_PANIC` right after the hook is
//! installed; a release build has no trigger, so these tests need debug
//! assertions), and its message carries a marker standing for page text.

#![cfg(debug_assertions)]

use std::process::{Command, Output};

const MARKER: &str = "PAGE-TEXT-IN-A-PANIC-MESSAGE";

fn run(program: &str, args: &[&str]) -> Output {
    let home = tempfile::tempdir().expect("a home directory");
    Command::new(program)
        .args(args)
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path())
        .env("NAB_PLANTED_PANIC", MARKER)
        .env_remove("RUST_BACKTRACE")
        .stdin(std::process::Stdio::null())
        .output()
        .expect("the program runs")
}

fn stderr_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// The CLI without `--verbose`: a fixed line with the place and the thread,
/// no message; the process still fails with the panic's exit code.
#[test]
fn the_cli_hides_the_panic_message_by_default() {
    let output = run(env!("CARGO_BIN_EXE_nab"), &["rules", "list"]);
    let said = stderr_of(&output);
    assert!(said.contains("--verbose"), "no hint: {said}");
    assert!(
        !output.status.success(),
        "the planted panic did not stop it"
    );
    assert!(said.contains("internal error (a panic)"), "{said}");
    assert!(said.contains("panic_hook.rs"), "no location: {said}");
    assert!(!said.contains(MARKER), "the message was printed: {said}");
}

/// The CLI with `--verbose` also prints the message, on its own line.
#[test]
fn the_cli_prints_the_panic_message_with_verbose() {
    let output = run(env!("CARGO_BIN_EXE_nab"), &["--verbose", "rules", "list"]);
    let said = stderr_of(&output);
    assert!(said.contains("internal error (a panic)"), "{said}");
    assert!(said.contains(&format!("panic message: {MARKER}")), "{said}");
    // The switch is already on: no hint to turn it on, and the message has a
    // line of its own.
    assert!(!said.contains("run with --verbose"), "{said}");
    assert!(
        said.lines()
            .any(|line| line == format!("panic message: {MARKER}")),
        "{said}"
    );
}

/// The MCP server has no verbose setting: it prints the fixed line only.
#[test]
fn the_mcp_server_hides_the_panic_message() {
    let output = run(env!("CARGO_BIN_EXE_nab-mcp"), &[]);
    let said = stderr_of(&output);
    assert!(
        !said.contains("--verbose"),
        "a switch the server lacks: {said}"
    );
    assert!(
        !output.status.success(),
        "the planted panic did not stop it"
    );
    assert!(said.contains("internal error (a panic)"), "{said}");
    assert!(said.contains("panic_hook.rs"), "no location: {said}");
    assert!(!said.contains(MARKER), "the message was printed: {said}");
}
