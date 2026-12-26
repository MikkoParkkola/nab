// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Helpers shared by the CLI integration tests.

// Each test crate that includes this module uses only a subset of it.
#![allow(dead_code)]

use std::ffi::OsStr;
use std::ops::{Deref, DerefMut};
use std::path::Path;

use assert_cmd::Command;
use tempfile::TempDir;

pub mod bench;
pub mod chrome;

/// Puts `contents` at `path` as an executable file (a stand-in for a tool).
///
/// A short-lived `sh` does the writing and the chmod, so this process never
/// holds a write descriptor for the file. Written here, the descriptor could
/// be copied by a fork on another test thread, and running the file before
/// that child had exec'd would fail with ETXTBSY ("Text file busy", MIK-11465,
/// MIK-11296). The pdftotext stubs in `src/content/pdf_light.rs` use the same
/// method through their own copy, since a unit-test module cannot include this
/// file; `tests/analyze_local_python.rs` is the only test in its binary and has
/// no other thread to fork.
#[cfg(unix)]
pub fn write_executable(path: &Path, contents: &str) {
    use std::io::Write as _;

    let mut writer = std::process::Command::new("/bin/sh")
        .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
        .arg(path)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .expect("start sh to write the stand-in");
    writer
        .stdin
        .take()
        .expect("sh stdin")
        .write_all(contents.as_bytes())
        .expect("send the stand-in to sh");
    assert!(
        writer.wait().expect("wait for sh").success(),
        "could not write {path:?}"
    );
}

pub fn net_tests_enabled() -> bool {
    net_tests_enabled_for(std::env::var_os("NAB_NET_TESTS").as_deref())
}

pub fn net_tests_enabled_for(value: Option<&OsStr>) -> bool {
    value.is_some_and(|value| {
        matches!(
            value.to_string_lossy().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes"
        )
    })
}

/// A `nab` command that owns its private profile directory.
///
/// The directory lives as long as the command, so one test cannot see another
/// test's state and, off Windows, neither sees the machine's real `~/.nab`.
/// On Windows `dirs::home_dir` asks the known-folder API and ignores
/// `USERPROFILE`, so there the command still uses the real profile; nab has no
/// setting that moves `~/.nab`, and none is added just for tests. It derefs to
/// [`Command`], so callers chain on it as before.
pub struct Nab {
    command: Command,
    _profile: TempDir,
}

impl Deref for Nab {
    type Target = Command;

    fn deref(&self) -> &Command {
        &self.command
    }
}

impl DerefMut for Nab {
    fn deref_mut(&mut self) -> &mut Command {
        &mut self.command
    }
}

/// A `nab` command with a fresh private profile.
pub fn nab() -> Nab {
    let profile = TempDir::new().expect("create profile directory");
    Nab {
        command: nab_with_profile(profile.path()),
        _profile: profile,
    }
}

/// A `nab` command that uses a profile directory the caller owns and may seed.
pub fn nab_in(profile: &TempDir) -> Command {
    nab_with_profile(profile.path())
}

/// A fresh profile whose browser-version cache is current. Without it `nab`
/// refreshes that cache on first use, with two requests to the browser
/// vendors that go around a bench proxy. The cache sits under the config
/// directory of the platform (both layouts are seeded).
pub fn offline_profile() -> TempDir {
    let profile = TempDir::new().expect("create profile directory");
    let versions = serde_json::to_string(&nab::fingerprint::autoupdate::BrowserVersions::default())
        .expect("serialize the default browser versions");
    for dir in [".config/nab", "Library/Application Support/nab"] {
        let dir = profile.path().join(dir);
        std::fs::create_dir_all(&dir).expect("create the config directory");
        std::fs::write(dir.join("versions.json"), &versions).expect("seed the version cache");
    }
    profile
}

fn nab_with_profile(profile: &Path) -> Command {
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_nab"));
    use_profile(&mut command, profile);
    Command::from_std(command)
}

/// Point `command`, and any `nab` it starts, at `profile` instead of the
/// real home directory. For tests that start `nab` through a shell.
pub fn use_profile(command: &mut std::process::Command, profile: &Path) {
    // Inherited NAB_* values would change what the child does; a test that
    // needs one sets it after this call.
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("NAB_") {
            command.env_remove(&key);
        }
    }
    command
        .env("HOME", profile)
        .env("USERPROFILE", profile)
        .env("XDG_CONFIG_HOME", profile.join(".config"))
        .env("XDG_DATA_HOME", profile.join(".local/share"))
        .env("XDG_CACHE_HOME", profile.join(".cache"));
}

/// The result of one tool call to a `nab-mcp` of its own, which reaches the
/// web through `bench` only.
pub fn call_mcp_tool(
    bench: &bench::Bench,
    tool: &str,
    arguments: &serde_json::Value,
) -> serde_json::Value {
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::process::Stdio;

    let home = offline_profile();
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_nab-mcp"));
    use_profile(&mut command, home.path());
    for var in bench::PROXY_ENV_VARS {
        command.env_remove(var);
    }
    let mut child = command
        .env("HTTP_PROXY", bench.url())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn nab-mcp");
    let request = serde_json::json!({
        "jsonrpc": "2.0", "id": 11469, "method": "tools/call",
        "params": {
            "name": tool,
            "arguments": arguments,
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": {}
            }
        }
    });
    let mut stdin = child.stdin.take().expect("stdin");
    writeln!(stdin, "{request}").expect("send the request");
    let stdout = child.stdout.take().expect("stdout");
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            let Ok(message) = serde_json::from_str::<serde_json::Value>(&line) else {
                continue;
            };
            if message.get("id") == Some(&serde_json::json!(11469)) {
                let _ = sender.send(message);
                return;
            }
        }
    });
    let response = receiver.recv_timeout(std::time::Duration::from_secs(60));
    drop(stdin);
    let _ = child.kill();
    let _ = child.wait();
    let mut message = response.expect("an MCP response");
    assert!(message.get("error").is_none(), "MCP error: {message}");
    message["result"].take()
}
