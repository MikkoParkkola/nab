//! A diagnostic that cannot be written must not cost a command its output
//! (MIK-11297). Each test points the child's stderr at a sink that fails.

#![cfg(unix)]

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use time::{Duration, OffsetDateTime, format_description::well_known::Rfc3339};

const NAB: &str = env!("CARGO_BIN_EXE_nab");

#[derive(Clone, Copy)]
enum Sink {
    /// A pipe whose reader is gone: every write fails with EPIPE.
    BrokenPipe,
    /// File descriptor 2 closed: std treats EBADF as a successful write.
    Closed,
    /// `/dev/full`: every write fails with ENOSPC.
    #[cfg(target_os = "linux")]
    DevFull,
    /// Captured, so a test can see what the child wrote.
    Writable,
}

fn versions_path(profile: &Path) -> PathBuf {
    #[cfg(target_os = "macos")]
    let base = profile.join("Library/Application Support");
    #[cfg(not(target_os = "macos"))]
    let base = profile.join(".config");
    base.join("nab/versions.json")
}

/// Seed the browser-version cache: fresh except Safari, checked `safari_age_days` ago.
/// A Safari cache over 180 days old makes nab write a notice while it builds
/// its first profile, which is inside the lazily initialised version table.
fn seed_versions(profile: &Path, safari_age_days: i64) {
    let now = OffsetDateTime::now_utc();
    let stamp = |time: OffsetDateTime| time.format(&Rfc3339).expect("format time");
    let json = format!(
        r#"{{"last_updated":"{}","safari_last_checked":"{}","chrome":[["149","149.0.7827.48"]],"firefox":["151.0"],"safari":[["18.5","620.1.16"]]}}"#,
        stamp(now),
        stamp(now - Duration::days(safari_age_days)),
    );
    let path = versions_path(profile);
    std::fs::create_dir_all(path.parent().expect("versions dir")).expect("create versions dir");
    std::fs::write(path, json).expect("seed versions");
}

fn command(program: &str, profile: &Path, args: &[&str], sink: Sink) -> Command {
    let mut command = if matches!(sink, Sink::Closed) {
        let mut sh = Command::new("sh");
        sh.args(["-c", r#"exec "$0" "$@" 2>&-"#, program]);
        sh
    } else {
        Command::new(program)
    };
    command.args(args).stdin(Stdio::null());
    common::use_profile(&mut command, profile);
    match sink {
        Sink::BrokenPipe => {
            let (reader, writer) = std::io::pipe().expect("create pipe");
            drop(reader);
            command.stderr(writer);
        }
        #[cfg(target_os = "linux")]
        Sink::DevFull => {
            let full = std::fs::OpenOptions::new()
                .write(true)
                .open("/dev/full")
                .expect("open /dev/full");
            command.stderr(full);
        }
        Sink::Closed | Sink::Writable => {}
    }
    command
}

fn run(args: &[&str], safari_age_days: i64, sink: Sink) -> Output {
    let profile = tempfile::tempdir().expect("profile dir");
    seed_versions(profile.path(), safari_age_days);
    command(NAB, profile.path(), args, sink)
        .output()
        .expect("run nab")
}

/// `nab fingerprint` prints its profiles on stdout after the first profile is built.
fn fingerprint_survives(sink: Sink) {
    let output = run(&["fingerprint", "--count", "1"], 200, sink);
    assert!(output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("Profile 1:"),
        "{output:?}"
    );
}

/// Control: with a writable stderr the seeded cache does produce the notice,
/// so the tests below reach the diagnostic they are meant to reach.
#[test]
fn the_seeded_cache_makes_nab_write_a_safari_notice() {
    let output = run(&["fingerprint", "--count", "1"], 200, Sink::Writable);
    assert!(output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("Safari versions are"),
        "{output:?}"
    );
}

#[test]
fn fingerprint_survives_a_broken_pipe_stderr() {
    fingerprint_survives(Sink::BrokenPipe);
}

#[test]
fn fingerprint_survives_a_closed_stderr() {
    fingerprint_survives(Sink::Closed);
}

#[cfg(target_os = "linux")]
#[test]
fn fingerprint_survives_a_full_disk_stderr() {
    fingerprint_survives(Sink::DevFull);
}

/// A one-shot HTTP proxy answering the first request with `body`.
fn serve_once(body: &'static str) -> String {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind proxy");
    let address = listener.local_addr().expect("proxy address");
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept request");
        let mut request = Vec::new();
        let mut chunk = [0_u8; 1024];
        while !request.windows(4).any(|window| window == b"\r\n\r\n") {
            let read = stream.read(&mut chunk).expect("read request");
            assert!(read > 0, "request ended early");
            request.extend_from_slice(&chunk[..read]);
        }
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream
            .write_all(response.as_bytes())
            .expect("write response");
    });
    format!("http://{address}")
}

/// A proxied `nab fetch --format json` of `body`, in `profile`.
fn fetch_json(profile: &Path, body: &'static str, extra: &[&str], sink: Sink) -> Output {
    let proxy = serve_once(body);
    let mut args = vec![
        "fetch",
        "--cookies",
        "none",
        "--no-save",
        "--format",
        "json",
        "--proxy",
        &proxy,
    ];
    args.extend(extra);
    args.push("http://93.184.216.34/doc.txt");
    command(NAB, profile, &args, sink)
        .output()
        .expect("run nab")
}

fn fetch_survives(safari_age_days: i64) {
    let profile = tempfile::tempdir().expect("profile dir");
    seed_versions(profile.path(), safari_age_days);
    let output = fetch_json(profile.path(), "hello", &[], Sink::BrokenPipe);
    assert!(output.status.success(), "{output:?}");
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).expect("json on stdout");
    assert!(json.to_string().contains("hello"), "{json}");
}

/// Control: a fetch writes a tracing event to stderr, so the fetch tests below
/// reach a real stderr writer. (`FmtSubscriber::builder` logs its own write
/// errors with `eprintln!` unless told not to, which is what used to panic here.)
#[test]
fn a_plain_fetch_writes_a_tracing_event_to_stderr() {
    let profile = tempfile::tempdir().expect("profile dir");
    seed_versions(profile.path(), 0);
    let output = fetch_json(profile.path(), "hello", &[], Sink::Writable);
    assert!(output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("Response received"), "{stderr}");
}

/// AC1: the notice from the version table does not stop the request.
#[test]
fn fetch_json_survives_a_broken_pipe_stderr_with_a_stale_cache() {
    fetch_survives(200);
}

/// Nothing seeded to warn about: whatever else the fetch writes to stderr
/// (progress, tracing events) must not stop it either.
#[test]
fn fetch_json_survives_a_broken_pipe_stderr_with_a_fresh_cache() {
    fetch_survives(0);
}

/// `--diff` with `--format json` sends the diff to stderr. When that write
/// fails the command fails, and the baseline stays, so a retry still shows the diff.
#[test]
fn a_diff_that_cannot_be_written_fails_and_keeps_the_baseline() {
    let profile = tempfile::tempdir().expect("profile dir");
    seed_versions(profile.path(), 0);
    let diff = ["--diff"];
    let first = fetch_json(profile.path(), "hello", &diff, Sink::Writable);
    assert!(first.status.success(), "{first:?}");
    let lost = fetch_json(profile.path(), "hello world", &diff, Sink::BrokenPipe);
    assert_eq!(lost.status.code(), Some(1), "{lost:?}");
    let retry = fetch_json(profile.path(), "hello world", &diff, Sink::Writable);
    assert!(retry.status.success(), "{retry:?}");
    let stderr = String::from_utf8_lossy(&retry.stderr);
    assert!(
        !stderr.is_empty() && !stderr.contains("No changes detected"),
        "the retry must still show the diff: {stderr}"
    );
}

/// The other direction stays as it was: a closed stdout (`nab fetch | head`)
/// is a quiet success, not an error.
#[test]
fn a_closed_stdout_is_still_a_quiet_success() {
    let profile = tempfile::tempdir().expect("profile dir");
    seed_versions(profile.path(), 0);
    let proxy = serve_once("hello");
    let (reader, writer) = std::io::pipe().expect("create pipe");
    drop(reader);
    let output = command(
        NAB,
        profile.path(),
        &[
            "fetch",
            "--cookies",
            "none",
            "--no-save",
            "--format",
            "json",
            "--proxy",
            &proxy,
            "http://93.184.216.34/doc.txt",
        ],
        Sink::Writable,
    )
    .stdout(writer)
    .output()
    .expect("run nab");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
}

/// The MCP server answers a tool call, and the next one, when its stderr is broken.
#[test]
fn nab_mcp_answers_tool_calls_with_a_broken_pipe_stderr() {
    use std::io::{BufRead, BufReader, Write};
    use std::sync::mpsc;
    use std::time::Duration as Wait;

    let profile = tempfile::tempdir().expect("profile dir");
    seed_versions(profile.path(), 200);
    let mut child = KillOnDrop(
        command(
            env!("CARGO_BIN_EXE_nab-mcp"),
            profile.path(),
            &[],
            Sink::BrokenPipe,
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("start nab-mcp"),
    );
    let mut stdin = child.0.stdin.take().expect("child stdin");
    let (lines, answers) = mpsc::channel();
    let stdout = child.0.stdout.take().expect("child stdout");
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            let _ = lines.send(line);
        }
    });
    let mut send = |message: &str| writeln!(stdin, "{message}").expect("send message");
    let wait = |id: u32| -> serde_json::Value {
        loop {
            let line = answers
                .recv_timeout(Wait::from_secs(30))
                .expect("nab-mcp answered before the deadline");
            let value: serde_json::Value = serde_json::from_str(&line).expect("json-rpc line");
            if value["id"] == id {
                return value;
            }
        }
    };
    let call = |id: u32| {
        format!(
            r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{"name":"fingerprint","arguments":{{"count":1,"browser":"chrome"}}}}}}"#
        )
    };
    send(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"stderr-test","version":"0"}}}"#,
    );
    let init_reply = wait(1);
    assert!(init_reply.get("error").is_none(), "{init_reply}");
    send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
    for id in [2, 3] {
        send(&call(id));
        let reply = wait(id);
        assert!(reply.get("error").is_none(), "{reply}");
        assert!(
            reply["result"].to_string().contains("Profile 1:"),
            "{reply}"
        );
    }
}

/// Stops and reaps the child on every exit path, including a failed assertion.
struct KillOnDrop(std::process::Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
