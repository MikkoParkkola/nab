//! MIK-11487: the launcher of the throwaway Chrome (tests/support/chrome_launch.rs)
//! with fake browsers, so the three ways a start can go are checked without a
//! real Chrome: ready late, dead early, never ready. Unix only: the fakes are
//! shell scripts.

#![cfg(unix)]

#[path = "support/chrome_launch.rs"]
mod chrome_launch;
mod common;

use std::ffi::OsString;
use std::time::{Duration, Instant};

use chrome_launch::{ChromeLaunch, PortPoll, STARTUP_CAP};

/// A fake browser: a script that finds the profile directory in its flags
/// (`--user-data-dir=...`), then runs `body` with it as `$dir`.
fn fake_browser(dir: &tempfile::TempDir, body: &str) -> String {
    let script = format!(
        "#!/bin/sh\n\
         for flag in \"$@\"; do case \"$flag\" in --user-data-dir=*) dir=\"${{flag#--user-data-dir=}}\";; esac; done\n\
         {body}\n"
    );
    let path = dir.path().join("fake-chrome");
    common::write_executable(&path, &script);
    path.to_string_lossy().into_owned()
}

/// Writes the port file the way Chrome does: the port, then a path.
const WRITE_PORT: &str = "printf '4242\\n/devtools/browser/fake\\n' > \"$dir/DevToolsActivePort\"";

/// Drives a start the way a caller does: look, sleep a little, look again.
fn drive(launch: &mut ChromeLaunch) -> Result<u16, String> {
    loop {
        match launch.poll_port() {
            PortPoll::Port { port, .. } => return Ok(port),
            PortPoll::Waiting => std::thread::sleep(Duration::from_millis(100)),
            PortPoll::Failed(report) => return Err(report),
        }
    }
}

fn start(body: &str, cap: Duration) -> ChromeLaunch {
    let scripts = tempfile::tempdir().expect("a directory for the fake");
    let binary = fake_browser(&scripts, body);
    let launch = ChromeLaunch::spawn(&binary, &[] as &[OsString], cap);
    // The fake's script file must outlive the start; leaking the directory is
    // fine for a test process.
    std::mem::forget(scripts);
    launch
}

/// A browser that becomes ready after 11 s, longer than the 10 s every test
/// launcher used to allow, is waited for.
#[test]
fn a_start_that_needs_more_than_ten_seconds_is_waited_for() {
    let mut launch = start(
        &format!("sleep 11\n{WRITE_PORT}\nsleep 60"),
        Duration::from_secs(30),
    );
    let began = Instant::now();
    assert_eq!(drive(&mut launch), Ok(4242));
    assert!(began.elapsed() >= Duration::from_secs(10));
    let _ = launch.child.kill();
    let _ = launch.child.wait();
}

/// A browser that dies with a failure status fails the start at once, and the
/// report names the status and carries what it wrote to stderr.
#[test]
fn a_browser_that_exits_with_a_failure_fails_the_start_at_once() {
    let mut launch = start(
        "echo 'boom: no display' >&2\nexit 3",
        Duration::from_secs(30),
    );
    let began = Instant::now();
    let report = drive(&mut launch).expect_err("the start must fail");
    assert!(
        began.elapsed() < Duration::from_secs(5),
        "took {:?}",
        began.elapsed()
    );
    assert!(report.contains("exit status: 3"), "{report}");
    assert!(report.contains("boom: no display"), "{report}");
}

/// A launcher that exits with status 0 after handing the browser to another
/// process is not a failure: the start is waited for until the port file shows.
#[test]
fn a_launcher_that_exits_with_zero_and_leaves_a_working_browser_is_waited_for() {
    let mut launch = start(
        &format!("( sleep 1; {WRITE_PORT} ) &\nexit 0"),
        Duration::from_secs(30),
    );
    assert_eq!(drive(&mut launch), Ok(4242));
}

/// A live process that never becomes ready is killed and reaped at the
/// deadline, and the report says it was still running, for how long it was
/// waited for, and carries its stderr.
#[test]
fn a_process_that_never_becomes_ready_is_killed_at_the_deadline_and_said_so() {
    let mut launch = start(
        "echo 'still starting' >&2\nsleep 300",
        Duration::from_secs(2),
    );
    let began = Instant::now();
    let report = drive(&mut launch).expect_err("the start must fail");
    let took = began.elapsed();
    assert!(
        took >= Duration::from_secs(2) && took < Duration::from_secs(8),
        "{took:?}"
    );
    assert!(report.contains("still running"), "{report}");
    assert!(report.contains("killed by the test"), "{report}");
    assert!(report.contains("waited 2."), "{report}");
    assert!(report.contains("still starting"), "{report}");
    // Reaped: the child has a status and no process is left.
    assert!(matches!(launch.child.try_wait(), Ok(Some(_))));
}

/// The cap that every start gets is wide enough for a cold start, and the time
/// left is counted from the start.
#[test]
fn the_startup_cap_covers_a_cold_start() {
    assert!(STARTUP_CAP >= Duration::from_secs(30), "{STARTUP_CAP:?}");
    let mut launch = start("sleep 60", Duration::from_secs(40));
    let left = launch.remaining();
    assert!(
        left > Duration::from_secs(30) && left <= Duration::from_secs(40),
        "{left:?}"
    );
    let _ = launch.child.kill();
    let _ = launch.child.wait();
}
