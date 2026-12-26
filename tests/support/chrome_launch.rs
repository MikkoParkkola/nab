// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! One launcher for the throwaway Chrome of the real-Chrome tests (MIK-11487).
//!
//! The file is included by every test crate that starts a Chrome: the library's
//! browser tests, the `nab-mcp` bin's password-page test and the integration
//! tests' `tests/common/chrome.rs`. Each caller keeps its own flags and its own
//! way to connect (async or not); this file owns the process: the profile, the
//! captured stderr, ONE startup deadline, the read of the port Chrome chose and
//! the report of how a start failed.
//!
//! Timing: when a start is accepted, one `NAB_CHROME_START` sample line is
//! appended to the file named by the `NAB_CHROME_TIMING_LOG` variable (nothing
//! happens when it is unset); `scripts/ci/run_exact_test.sh` sets it and prints
//! the file into the job log, which is where the FLAKE.4 pass rule is counted.
//!
//! How a caller uses it: spawn, then loop on `poll_port()` (Port: the port
//! only; Endpoint: port and websocket path; Waiting; Failed) and sleep
//! `poll_interval()` between looks. Each look checks the deadline, then the
//! process, then the port file; so a published port cannot outlive the
//! deadline however often the caller's own connect fails, and a browser that
//! died with a failure is reported as that. A caller's connect attempts take
//! their limit from `connect_until()` (an instant, none once the deadline has passed) and
//! ask `settle(limit)` when one succeeds: the acceptance check, by the clock,
//! on the result in hand (past the deadline the start is over, past the
//! attempt's limit the attempt counts as failed; the timeouts are best-effort
//! waits). `give_up()` ends a start: it records the process state,
//! tears the process down (`teardown()`: kill, bounded reap) and says all of
//! that. Dropping the launcher ends Chrome too, from the spawn on, however the
//! test ends; the profile directory goes after it.

use std::cell::Cell;
use std::ffi::OsString;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// The longest a start may take. A start that is ready sooner returns at its
/// first answer, so the cap costs nothing when Chrome is fast; it is about
/// what a cold first start has been seen to need, with a wide margin.
pub(crate) const STARTUP_CAP: Duration = Duration::from_secs(60);

/// What one look at the starting Chrome found.
pub(crate) enum PortPoll {
    /// The port file holds a port but not yet the websocket path: a caller that
    /// connects by port may go on; one that needs the whole address waits.
    Port(u16),
    /// The port file is complete: the port and the browser's websocket path.
    Endpoint { port: u16, path: String },
    /// Not yet: the process is alive (or ended with status 0, which a
    /// launcher that detaches Chrome does) and the deadline is not reached.
    Waiting,
    /// The start has failed; the text is the whole report. The launcher has
    /// tried to kill and reap the process; the report says what each did, and
    /// either can have failed (cleanup is not guaranteed complete).
    Failed(String),
}

impl PortPoll {
    /// The port, from either published state.
    pub(crate) fn port(&self) -> Option<u16> {
        match self {
            Self::Port(port) | Self::Endpoint { port, .. } => Some(*port),
            Self::Waiting | Self::Failed(_) => None,
        }
    }

    /// What was published, for a failure message: `4242` or `4242/devtools/...`.
    pub(crate) fn describe(&self) -> String {
        match self {
            Self::Port(port) => port.to_string(),
            Self::Endpoint { port, path } => format!("{port}{path}"),
            Self::Waiting => "nothing yet".to_owned(),
            Self::Failed(_) => "a failed start".to_owned(),
        }
    }
}

/// A Chrome that is starting, with the profile it owns.
pub(crate) struct ChromeLaunch {
    pub(crate) child: Child,
    pub(crate) profile: tempfile::TempDir,
    stderr_path: PathBuf,
    started: Instant,
    deadline: Instant,
    /// Connect attempts the caller has started (counted in `connect_until`).
    attempts: Cell<u32>,
    /// When the port file was first read successfully, from the start.
    port_file_seen: Option<Duration>,
    /// Set when a connect was accepted: the timing line of this start.
    timing: Option<String>,
}

impl ChromeLaunch {
    /// Starts `binary` headless on a fresh profile with `--remote-debugging-port=0`
    /// and the caller's own `args`; stderr goes to a file in the profile so a
    /// failed start can show it. `cap` is the startup deadline for the whole
    /// start, the port file and the caller's connect together.
    pub(crate) fn spawn(binary: &str, args: &[OsString], cap: Duration) -> Self {
        let profile = tempfile::tempdir().expect("chrome profile dir");
        let stderr_path = profile.path().join("chrome-stderr.log");
        let stderr = std::fs::File::create(&stderr_path).expect("chrome stderr file");
        let child = Command::new(binary)
            .arg("--headless=new")
            .arg("--remote-debugging-port=0")
            .arg(format!("--user-data-dir={}", profile.path().display()))
            .args(args)
            .stdout(Stdio::null())
            .stderr(stderr)
            .spawn()
            .unwrap_or_else(|error| panic!("launch chrome {binary:?}: {error}"));
        let started = Instant::now();
        Self {
            child,
            profile,
            stderr_path,
            started,
            deadline: started + cap,
            attempts: Cell::new(0),
            port_file_seen: None,
            timing: None,
        }
    }

    /// Time left before the startup deadline.
    pub(crate) fn remaining(&self) -> Duration {
        self.deadline().saturating_duration_since(Instant::now())
    }

    /// How long a caller should sleep before it looks again: 200 ms, never
    /// past the startup deadline (zero when none is left: the next look then
    /// ends the start).
    pub(crate) fn poll_interval(&self) -> Duration {
        self.poll_interval_at(Instant::now())
    }

    /// [`Self::poll_interval`] as of the instant `now` (a test can pick it).
    pub(crate) fn poll_interval_at(&self, now: Instant) -> Duration {
        self.deadline
            .saturating_duration_since(now)
            .min(Duration::from_millis(200))
    }

    /// One look: the deadline first (so a published port cannot outlive it,
    /// however often the caller's connect fails), then the process (a failure
    /// exit is reported even when the port file was written before it died),
    /// then the port file.
    pub(crate) fn poll_port(&mut self) -> PortPoll {
        if self.remaining().is_zero() {
            return PortPoll::Failed(self.give_up("the startup deadline passed"));
        }
        // A start that ended with a failure status is over: fail at once. A
        // status 0 is a launcher that handed Chrome to another process, so the
        // wait goes on until the deadline.
        if let Ok(Some(status)) = self.child.try_wait()
            && !status.success()
        {
            return PortPoll::Failed(
                self.report(&format!("chrome exited with {status} before it was ready")),
            );
        }
        let file = std::fs::read_to_string(self.profile.path().join("DevToolsActivePort"));
        let Some(text) = file.ok() else {
            return PortPoll::Waiting;
        };
        // The first successful read of the port file is the time to the port
        // file, whatever the file holds yet (before it is parsed).
        self.port_file_seen
            .get_or_insert_with(|| self.started.elapsed());
        let mut lines = text.lines();
        let Some(port) = lines
            .next()
            .and_then(|line| line.trim().parse::<u16>().ok())
        else {
            return PortPoll::Waiting;
        };
        match lines.next().map(str::trim).filter(|path| !path.is_empty()) {
            Some(path) => PortPoll::Endpoint {
                port,
                path: path.to_owned(),
            },
            None => PortPoll::Port(port),
        }
    }

    /// Ends the start: records the process state BEFORE our own kill (so a
    /// signal 9 can be told from ours), then kills it and waits for it for at
    /// most 5 s, and returns the report: why, the state seen, the result of the
    /// kill and of the reap, how long it waited, and the stderr.
    pub(crate) fn give_up(&mut self, why: &str) -> String {
        let seen: String = match self.child.try_wait() {
            Ok(Some(status)) => format!("it had already exited with {status}"),
            Ok(None) => "it was still running".to_owned(),
            Err(error) => format!("its state could not be read: {error}"),
        };
        let ended = self.teardown();
        self.report(&format!("{why}; {seen} ({ended})"))
    }

    /// Until when one connect attempt may run: five seconds from now at most,
    /// never past the startup deadline; `None` when the deadline has passed, so
    /// no attempt starts after it. An async caller times the attempt against
    /// this instant; the timeout is a best-effort wait, and
    /// [`Self::settle`] decides on the result in hand.
    pub(crate) fn connect_until(&self) -> Option<Instant> {
        let until = self.connect_until_at(Instant::now());
        if until.is_some() {
            // An attempt that may start is counted: the attempt number of the
            // timing line, so a slow start shows as 2 or more in the log.
            self.attempts.set(self.attempts.get() + 1);
        }
        until
    }

    /// [`Self::connect_until`] as of the instant `now` (a test can pick it).
    pub(crate) fn connect_until_at(&self, now: Instant) -> Option<Instant> {
        (now < self.deadline).then(|| self.deadline.min(now + Duration::from_secs(5)))
    }

    /// The startup deadline as an instant: the one place the clock tests and
    /// the checks below read it from.
    pub(crate) fn deadline(&self) -> Instant {
        self.deadline
    }

    /// The acceptance check, called when a connect to the published port has
    /// succeeded; `until` is the limit its attempt was given
    /// ([`Self::connect_until`]). The timeouts around an attempt are
    /// best-effort waits (a timer or a blocking socket can return late), so
    /// this is where lateness is decided, by the clock, on the result in hand:
    /// - past the startup deadline: the start is over (the process is ended and
    ///   `Err` carries the report, which says what the kill and the reap did, and
    ///   they can have failed);
    /// - past the attempt's limit but inside the deadline: `Ok(false)`, the
    ///   attempt counts as failed and the caller tries again;
    /// - otherwise `Ok(true)`: ready.
    pub(crate) fn settle(&mut self, until: Instant) -> Result<bool, String> {
        let now = Instant::now();
        if now >= self.deadline() {
            return Err(self.give_up("a connect succeeded only after the startup deadline"));
        }
        let ready = now <= until;
        if ready {
            self.record_timing(now);
            if let (Some(line), Some(log)) = (
                self.timing_line(),
                std::env::var_os("NAB_CHROME_TIMING_LOG"),
            ) {
                append_timing(Path::new(&log), &line);
            }
        }
        Ok(ready)
    }

    /// The timing line of a start that is ready, or `None`: the fixed prefix
    /// `NAB_CHROME_START`, then `key=value` words: the attempt number, the time
    /// to the port file and the time to the accepted connect, both from the
    /// spawn (MIK-11487.FLAKE.4: the samples are read from CI logs). There is
    /// none for a start that saw no port file or counted no attempt.
    pub(crate) fn timing_line(&self) -> Option<String> {
        self.timing.clone()
    }

    /// Builds the timing line of the start that was just accepted, when a port
    /// file was read and an attempt was counted; otherwise there is no sample.
    fn record_timing(&mut self, accepted: Instant) {
        let attempts = self.attempts.get();
        let Some(t_port) = self.port_file_seen.map(|seen| seen.as_millis()) else {
            return;
        };
        if attempts == 0 {
            return;
        }
        let t_connect = accepted.saturating_duration_since(self.started).as_millis();
        self.timing = Some(format!(
            "NAB_CHROME_START attempt={attempts} t_port_ms={t_port} t_connect_ms={t_connect}"
        ));
    }

    /// Ends the process: kill, then a bounded reap (5 s at most, each sleep
    /// capped at the time left). Safe to call twice. Returns what happened.
    pub(crate) fn teardown(&mut self) -> String {
        end_process(&mut self.child)
    }

    /// `what` plus the time since the start and the captured stderr.
    fn report(&self, what: &str) -> String {
        let stderr = std::fs::read_to_string(&self.stderr_path).unwrap_or_default();
        format!(
            "could not connect to the throwaway chrome: {what}; waited {:.1?}; its stderr:\n{stderr}",
            self.started.elapsed()
        )
    }
}

/// Appends `line` and a newline to the file at `path`, creating it: one
/// `write_all` of the whole line on a file opened for append, so parallel
/// tests cannot interleave a line. The line goes to a file and not to stderr
/// because libtest prints `test NAME ... ` before a test and `ok` after it
/// and the exact-test wrapper reads both from the merged stream: a line on
/// stderr would split them. A failure is ignored: the start is fine without
/// its sample. The caller (`settle`) names the file with
/// `NAB_CHROME_TIMING_LOG`; unset, nothing is written anywhere.
pub(crate) fn append_timing(path: &Path, line: &str) {
    let opened = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path);
    if let Ok(mut file) = opened {
        let _ = file.write_all(format!("{line}\n").as_bytes());
    }
}

/// The launcher owns the process from the moment it is spawned until it is
/// dropped: a panic or a cancelled test at any point (while polling, while
/// connecting, or after the start has succeeded) runs a bounded cleanup here
/// (kill, then a reap of 5 s at most, which can fail to reap), and only then
/// does the profile directory it holds go (fields drop after this).
impl Drop for ChromeLaunch {
    fn drop(&mut self) {
        let _ = end_process(&mut self.child);
    }
}

/// Kills `child` and reaps it, waiting at most 5 s (each sleep capped at the
/// time left), and says what the kill and the reap did. The one teardown of
/// every launcher that owns a test Chrome (private: all callers go through
/// `ChromeLaunch`); safe to call twice.
fn end_process(child: &mut Child) -> String {
    let killed = match child.kill() {
        Ok(()) => "kill ok".to_owned(),
        Err(error) => format!("kill failed: {error}"),
    };
    let reap_by = Instant::now() + Duration::from_secs(5);
    let reaped: String = loop {
        match child.try_wait() {
            Ok(Some(status)) => break format!("reaped with {status}"),
            Ok(None) => {
                let left = reap_by.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break "not reaped within 5 s".to_owned();
                }
                std::thread::sleep(left.min(Duration::from_millis(20)));
            }
            Err(error) => break format!("reap failed: {error}"),
        }
    };
    format!("{killed}, {reaped}")
}
