//! MIK-11487: the launcher of the throwaway Chrome (`tests/support/chrome_launch.rs`)
//! with fake browsers, so the ways a start can go are checked without a real
//! Chrome: ready late, dead early, handed on by a launcher that exits 0, never
//! ready, and ready on paper but unreachable. Unix only: the fakes are shell
//! scripts.

#![cfg(unix)]

mod common;

use std::ffi::OsString;
use std::net::{SocketAddr, TcpStream};
use std::ops::{Deref, DerefMut};
use std::time::{Duration, Instant};

// The one mount of the launcher in this crate is the one in common::chrome.
use common::chrome::chrome_launch::{ChromeLaunch, PortPoll, STARTUP_CAP};

/// A started fake browser. It owns the directory of its script and kills and
/// reaps the process when it is dropped, so a failed assertion leaves nothing
/// behind.
struct Fake {
    launch: ChromeLaunch,
    _scripts: tempfile::TempDir,
}

impl Deref for Fake {
    type Target = ChromeLaunch;
    fn deref(&self) -> &ChromeLaunch {
        &self.launch
    }
}

impl DerefMut for Fake {
    fn deref_mut(&mut self) -> &mut ChromeLaunch {
        &mut self.launch
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        // The launcher's own bounded teardown, the same one Chrome's Drop uses.
        let _ = self.launch.teardown();
    }
}

/// Starts a fake browser: a script that finds the profile directory in its
/// flags (`--user-data-dir=...`) as `$dir`, then runs `body`. A body that
/// stands in for a running browser ends in `exec sleep N`, so the process the
/// test kills is the sleeping one.
fn start(body: &str, cap: Duration) -> Fake {
    let scripts = tempfile::tempdir().expect("a directory for the fake");
    let script = format!(
        "#!/bin/sh\n\
         for flag in \"$@\"; do case \"$flag\" in --user-data-dir=*) dir=\"${{flag#--user-data-dir=}}\";; esac; done\n\
         {body}\n"
    );
    let path = scripts.path().join("fake-chrome");
    common::write_executable(&path, &script);
    let binary = path.to_string_lossy().into_owned();
    Fake {
        launch: ChromeLaunch::spawn(&binary, &[] as &[OsString], cap),
        _scripts: scripts,
    }
}

/// The shell line that writes the port file the way Chrome does: the port, then
/// the websocket path.
fn write_port(port: u16) -> String {
    format!("printf '{port}\\n/devtools/browser/fake\\n' > \"$dir/DevToolsActivePort\"")
}

/// Drives a start the way a caller does: look, sleep a little, look again.
/// `reachable` says whether the published port takes a connection (a caller's
/// own connect attempt, bounded by the time left).
fn drive(launch: &mut ChromeLaunch, reachable: bool) -> Result<String, String> {
    drive_counting(launch, reachable, &mut 0)
}

/// [`drive`] that also counts the connect attempts that failed, and that has a
/// cutoff of its own: a launcher whose loop never ends fails the test here
/// instead of hanging it.
fn drive_counting(
    launch: &mut ChromeLaunch,
    reachable: bool,
    failed_attempts: &mut usize,
) -> Result<String, String> {
    let cutoff = Instant::now() + launch.remaining() + Duration::from_secs(10);
    loop {
        assert!(
            Instant::now() < cutoff,
            "the start did not end within its deadline plus 10 s"
        );
        let look = launch.poll_port();
        match &look {
            PortPoll::Failed(report) => return Err(report.clone()),
            PortPoll::Waiting => {}
            PortPoll::Port(_) | PortPoll::Endpoint { .. } => {
                let port = look.port().expect("a published port");
                let addr = SocketAddr::from(([127, 0, 0, 1], port));
                if let Some(until) = launch.connect_until() {
                    let bound = until.saturating_duration_since(Instant::now());
                    if reachable || TcpStream::connect_timeout(&addr, bound).is_ok() {
                        launch.finish()?;
                        return Ok(look.describe());
                    }
                    *failed_attempts += 1;
                }
            }
        }
        std::thread::sleep(launch.poll_interval());
    }
}

/// A browser that becomes ready after 11 s, longer than the 10 s every test
/// launcher used to allow, is waited for.
#[test]
fn a_start_that_needs_more_than_ten_seconds_is_waited_for() {
    let mut fake = start(
        &format!("sleep 11\n{}\nexec sleep 60", write_port(4242)),
        Duration::from_secs(30),
    );
    let began = Instant::now();
    let answer = drive(&mut fake, true).expect("the start must succeed");
    assert_eq!(answer, "4242/devtools/browser/fake");
    assert!(began.elapsed() >= Duration::from_secs(10));
}

/// A browser that dies with a failure status fails the start at once, and the
/// report names the status and carries what it wrote to stderr.
#[test]
fn a_browser_that_exits_with_a_failure_fails_the_start_at_once() {
    let began = Instant::now();
    let mut fake = start(
        "echo 'boom: no display' >&2\nexit 3",
        Duration::from_secs(30),
    );
    let report = drive(&mut fake, true).expect_err("the start must fail");
    assert!(
        began.elapsed() < Duration::from_secs(5),
        "took {:?}",
        began.elapsed()
    );
    assert!(report.contains("exit status: 3"), "{report}");
    assert!(report.contains("boom: no display"), "{report}");
}

/// A browser that publishes its port and then dies with a failure is reported
/// as that failure, not handed out as a ready port.
#[test]
fn a_browser_that_dies_after_publishing_its_port_is_reported_as_dead() {
    let mut fake = start(
        &format!("{}\necho 'crashed late' >&2\nexit 9", write_port(4242)),
        Duration::from_secs(30),
    );
    // Wait for the exit itself (bounded), not for a guess of how long it takes.
    let gone_by = Instant::now() + Duration::from_secs(10);
    while matches!(fake.child.try_wait(), Ok(None)) {
        assert!(Instant::now() < gone_by, "the fake never exited");
        std::thread::sleep(Duration::from_millis(10));
    }
    // The port really was published before the crash, or this would test nothing.
    let published = std::fs::read_to_string(fake.profile.path().join("DevToolsActivePort"))
        .expect("the fake published its port file");
    assert!(published.contains("/devtools/browser/fake"), "{published}");
    let report = drive(&mut fake, true).expect_err("the start must fail");
    assert!(report.contains("exit status: 9"), "{report}");
    assert!(report.contains("crashed late"), "{report}");
}

/// A launcher that exits with status 0 after handing the browser to another
/// process is not a failure: the start is waited for until the port file shows.
#[test]
fn a_launcher_that_exits_with_zero_and_leaves_a_working_browser_is_waited_for() {
    let mut fake = start(
        &format!("( sleep 1; {} ) &\nexit 0", write_port(4242)),
        Duration::from_secs(30),
    );
    let answer = drive(&mut fake, true).expect("the start must succeed");
    assert_eq!(answer, "4242/devtools/browser/fake");
}

/// A live process that never becomes ready is killed and reaped at the
/// deadline, and the report says what was seen before the kill, what the kill
/// and the reap did, how long it was waited for, and carries its stderr.
#[test]
fn a_process_that_never_becomes_ready_is_killed_at_the_deadline_and_said_so() {
    let began = Instant::now();
    let mut fake = start(
        "echo 'still starting' >&2\nexec sleep 300",
        Duration::from_secs(2),
    );
    let report = drive(&mut fake, true).expect_err("the start must fail");
    let took = began.elapsed();
    assert!(
        took >= Duration::from_secs(2) && took < Duration::from_secs(15),
        "{took:?}"
    );
    assert!(report.contains("it was still running"), "{report}");
    assert!(report.contains("kill ok"), "{report}");
    assert!(report.contains("reaped with"), "{report}");
    assert!(report.contains("waited "), "{report}");
    assert!(report.contains("still starting"), "{report}");
    // Reaped: the child has a status and no process is left.
    assert!(matches!(fake.child.try_wait(), Ok(Some(_))));
}

/// A port that is published but takes no connection does not keep the start
/// open past the deadline: the caller's failing connects end with the report.
#[test]
fn a_published_port_that_takes_no_connection_ends_at_the_deadline() {
    // A port that nothing answers on, and that nothing else can take while the
    // test runs: a socket that is bound but never listens refuses every connect
    // and keeps the port reserved until it is dropped at the end.
    let reserved = tokio::net::TcpSocket::new_v4().expect("a socket");
    reserved
        .bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .expect("bind a port");
    let closed = reserved.local_addr().expect("its address").port();
    let began = Instant::now();
    let mut fake = start(
        &format!("{}\nexec sleep 300", write_port(closed)),
        Duration::from_secs(2),
    );
    // The endpoint is published before the first look: the driver must then see
    // it, fail to connect to it, and still end at the deadline.
    let published_by = Instant::now() + Duration::from_secs(1);
    while !fake.profile.path().join("DevToolsActivePort").exists() {
        assert!(Instant::now() < published_by, "the fake never published");
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut failed_attempts = 0;
    let report =
        drive_counting(&mut fake, false, &mut failed_attempts).expect_err("the start must fail");
    let took = began.elapsed();
    assert!(
        took >= Duration::from_secs(2) && took < Duration::from_secs(15),
        "{took:?}"
    );
    assert!(failed_attempts >= 1, "no connect attempt was recorded");
    assert!(report.contains("startup deadline"), "{report}");
    assert!(report.contains("it was still running"), "{report}");
    drop(reserved);
}

/// The wait never sleeps past the time left: far from the deadline it is 200 ms,
/// with 3 ms to go it is 3 ms, at the deadline it is none. The instants are
/// chosen by the test, so no clock speed matters.
#[test]
fn the_poll_interval_never_passes_the_time_left() {
    let fake = start("exec sleep 60", Duration::from_secs(60));
    let now = Instant::now();
    // Within 5 s of the deadline, the limit of an attempt is the deadline itself.
    let deadline = fake
        .connect_until_at(now + Duration::from_secs(58))
        .expect("time is left");
    assert_eq!(
        fake.poll_interval_at(now),
        Duration::from_millis(200),
        "far from the deadline"
    );
    let three_ms_before = deadline
        .checked_sub(Duration::from_millis(3))
        .expect("the deadline is far from the clock's origin");
    assert_eq!(
        fake.poll_interval_at(three_ms_before),
        Duration::from_millis(3)
    );
    assert_eq!(fake.poll_interval_at(deadline), Duration::ZERO);
}

/// With no time left no connect attempt may start, and one that may start ends
/// by the deadline and at most 5 s from when it starts.
#[test]
fn no_connect_attempt_starts_when_the_deadline_has_passed() {
    let fake = start("exec sleep 60", Duration::from_secs(60));
    let now = Instant::now();
    // Far from the deadline: five seconds from the moment of the attempt.
    assert_eq!(
        fake.connect_until_at(now + Duration::from_secs(10)),
        Some(now + Duration::from_secs(15))
    );
    // Close to the deadline: the deadline, which is before now + 60 s.
    let last = fake
        .connect_until_at(now + Duration::from_secs(58))
        .expect("time is left");
    assert!(last < now + Duration::from_secs(60), "{last:?}");
    // At and after the deadline: no attempt.
    assert_eq!(fake.connect_until_at(last), None);
    assert_eq!(fake.connect_until_at(last + Duration::from_secs(1)), None);
}

/// A connect that succeeded after the deadline is not accepted: the start
/// fails with a report and the process is ended.
#[test]
fn a_connect_that_succeeds_after_the_deadline_is_not_accepted() {
    let mut fake = start("exec sleep 60", Duration::from_millis(200));
    std::thread::sleep(Duration::from_millis(350));
    let report = fake.finish().expect_err("past the deadline");
    assert!(report.contains("after the startup deadline"), "{report}");
    assert!(matches!(fake.child.try_wait(), Ok(Some(_))), "{report}");
}

/// A connect that returns after the limit of its attempt is late, whatever it
/// returns: `timeout_at` can hand back a ready result after its instant, so the
/// caller asks, and a late one does not count (MIK-11487.FLAKE.7).
#[test]
fn a_result_that_arrives_after_its_attempt_limit_is_not_in_time() {
    let fake = start("exec sleep 60", Duration::from_secs(60));
    assert!(
        fake.attempt_in_time(Instant::now() + Duration::from_secs(3600)),
        "a limit far ahead"
    );
    // An instant that is certainly behind us once the sleep is over.
    let limit = Instant::now();
    std::thread::sleep(Duration::from_millis(20));
    assert!(!fake.attempt_in_time(limit), "a limit that has passed");
}

/// The one teardown kills, reaps, says what happened, and is safe twice.
#[test]
fn the_teardown_kills_and_reaps_the_process_and_can_run_twice() {
    let mut fake = start("exec sleep 300", Duration::from_secs(30));
    let first = fake.teardown();
    assert!(first.contains("reaped with"), "{first}");
    assert!(matches!(fake.child.try_wait(), Ok(Some(_))));
    let second = fake.teardown();
    assert!(second.contains("reaped with"), "{second}");
}

/// A port published alone is seen as that, and the websocket path added later
/// turns it into the full endpoint: both states and the step between them.
#[test]
fn a_port_published_alone_is_seen_before_the_websocket_path_arrives() {
    let mut fake = start("exec sleep 60", Duration::from_secs(30));
    let profile = fake.profile.path().join("DevToolsActivePort");
    // The test writes each state itself, so no writer's timing matters.
    std::fs::write(&profile, "4242\n").expect("write the port alone");
    assert!(matches!(fake.poll_port(), PortPoll::Port(4242)));
    std::fs::write(&profile, "4242\n/devtools/browser/fake\n").expect("write the whole file");
    match fake.poll_port() {
        PortPoll::Endpoint { port: 4242, path } => assert_eq!(path, "/devtools/browser/fake"),
        PortPoll::Failed(report) => panic!("{report}"),
        _ => panic!("the websocket path was not read"),
    }
}

/// The cap that every start gets is wide enough for a cold start, and the time
/// left is counted from the start.
#[test]
fn the_startup_cap_covers_a_cold_start() {
    assert!(STARTUP_CAP >= Duration::from_secs(30), "{STARTUP_CAP:?}");
    let fake = start("exec sleep 60", Duration::from_secs(40));
    let left = fake.remaining();
    assert!(
        left > Duration::from_secs(30) && left <= Duration::from_secs(40),
        "{left:?}"
    );
}
