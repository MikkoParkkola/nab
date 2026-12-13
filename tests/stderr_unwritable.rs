//! A diagnostic that cannot be written must not cost a command its output
//! (MIK-11297). Each test points the child's stderr at a sink that fails.

#![cfg(unix)]

mod common;

use std::path::Path;
use std::process::{Command, Output, Stdio};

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

fn run(args: &[&str], sink: Sink) -> Output {
    let profile = tempfile::tempdir().expect("profile dir");
    command(NAB, profile.path(), args, sink)
        .output()
        .expect("run nab")
}

/// `nab fingerprint` prints its profiles on stdout after the first profile is
/// built. It writes nothing to stderr itself now (the version-table notices are
/// gone with the runtime refresh, MIK-11367), so this is a smoke test that
/// each unwritable sink leaves the command's output alone.
fn fingerprint_survives(sink: Sink) {
    let output = run(&["fingerprint", "--count", "1"], sink);
    assert!(output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("Profile 1:"),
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

fn fetch_survives() {
    let profile = tempfile::tempdir().expect("profile dir");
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
    let output = fetch_json(profile.path(), "hello", &[], Sink::Writable);
    assert!(output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("Response received"), "{stderr}");
}

/// Whatever the fetch writes to stderr (progress, tracing events) must not
/// stop it when stderr is broken.
#[test]
fn fetch_json_survives_a_broken_pipe_stderr() {
    fetch_survives();
}

/// `--diff` with `--format json` sends the diff to stderr. When that write
/// fails the command fails, and the baseline stays, so a retry still shows the diff.
#[test]
fn a_diff_that_cannot_be_written_fails_and_keeps_the_baseline() {
    let profile = tempfile::tempdir().expect("profile dir");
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

/// Whether `captured` holds at least `wanted` of the server's allowlist
/// warnings, waiting up to ten seconds for the stderr reader to catch up.
fn wait_for_warnings(captured: &std::sync::Mutex<String>, wanted: usize) -> bool {
    let count = || {
        captured
            .lock()
            .expect("stderr buffer")
            .matches("malformed allowlist entry")
            .count()
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while count() < wanted && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    count() >= wanted
}

/// Runs the MCP server through `initialize` and two `fetch` calls with `sink`
/// as its stderr, and returns what it wrote there (captured for a writable
/// stderr only). A malformed allowlist entry makes every `fetch` call log a
/// warning once it builds its SSRF policy, so the server really writes to
/// stderr on each call (the control below proves it, call by call). The page
/// is fetched through a local proxy named by the environment, so nothing
/// leaves the machine, and each answer must carry the proxy's page.
fn mcp_fetch_calls(sink: Sink) -> String {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::sync::mpsc;
    use std::time::Duration as Wait;

    let profile = tempfile::tempdir().expect("profile dir");
    let proxy = serve_forever("hello");
    let mut server = command(env!("CARGO_BIN_EXE_nab-mcp"), profile.path(), &[], sink);
    server
        .env("NAB_SSRF_ALLOWLIST", "not-a-network")
        .env_remove("NO_PROXY")
        .env_remove("no_proxy")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    for var in [
        "HTTPS_PROXY",
        "HTTP_PROXY",
        "ALL_PROXY",
        "https_proxy",
        "http_proxy",
        "all_proxy",
    ] {
        server.env(var, &proxy);
    }
    if matches!(sink, Sink::Writable) {
        server.stderr(Stdio::piped());
    }
    let mut child = KillOnDrop(server.spawn().expect("start nab-mcp"));
    let captured = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let stderr_reader = child.0.stderr.take().map(|mut stderr| {
        let captured = std::sync::Arc::clone(&captured);
        std::thread::spawn(move || {
            let mut chunk = [0_u8; 1024];
            while let Ok(read) = stderr.read(&mut chunk) {
                if read == 0 {
                    break;
                }
                captured
                    .lock()
                    .expect("stderr buffer")
                    .push_str(&String::from_utf8_lossy(&chunk[..read]));
            }
        })
    });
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
            r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{"name":"fetch","arguments":{{"url":"http://93.184.216.34/doc.txt"}}}}}}"#
        )
    };
    send(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"stderr-test","version":"0"}}}"#,
    );
    let init_reply = wait(1);
    assert!(init_reply.get("error").is_none(), "{init_reply}");
    send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
    for (index, id) in [2_u32, 3].into_iter().enumerate() {
        send(&call(id));
        let reply = wait(id);
        assert!(reply.get("error").is_none(), "{reply}");
        // The fetch went through the local proxy: its page is in the answer.
        assert!(reply["result"].to_string().contains("hello"), "{reply}");
        if matches!(sink, Sink::Writable) {
            // Each call writes its own warning, not just one somewhere in the session.
            assert!(
                wait_for_warnings(&captured, index + 1),
                "call {id} wrote no new warning: {}",
                captured.lock().expect("stderr buffer")
            );
        }
    }
    drop(child);
    if let Some(reader) = stderr_reader {
        reader.join().expect("stderr reader");
    }
    let mut buffer = captured.lock().expect("stderr buffer");
    std::mem::take(&mut *buffer)
}

/// A local HTTP proxy that answers every request with `body`, until the test ends.
fn serve_forever(body: &'static str) -> String {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind proxy");
    let address = listener.local_addr().expect("proxy address");
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut request = Vec::new();
            let mut chunk = [0_u8; 1024];
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                match stream.read(&mut chunk) {
                    Ok(read) if read > 0 => request.extend_from_slice(&chunk[..read]),
                    _ => break,
                }
            }
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
        }
    });
    format!("http://{address}")
}

/// Control: with a writable stderr the server writes a warning on each fetch
/// call, so the broken-pipe run below reaches a stderr write it must survive.
#[test]
fn nab_mcp_writes_a_warning_to_stderr_on_each_fetch_call() {
    let stderr = mcp_fetch_calls(Sink::Writable);
    assert!(
        stderr.matches("malformed allowlist entry").count() >= 2,
        "{stderr}"
    );
}

/// The MCP server answers a tool call, and the next one, when its stderr is broken.
#[test]
fn nab_mcp_answers_tool_calls_with_a_broken_pipe_stderr() {
    mcp_fetch_calls(Sink::BrokenPipe);
}

/// Stops and reaps the child on every exit path, including a failed assertion.
struct KillOnDrop(std::process::Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
