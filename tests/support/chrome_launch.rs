//! One launcher for the throwaway Chrome of the real-Chrome tests (MIK-11487).
//!
//! The file is included by every test crate that starts a Chrome: the library's
//! browser tests, the `nab-mcp` bin's password-page test and the integration
//! tests' `tests/common/chrome.rs`. Each caller keeps its own flags and its own
//! way to connect (async or not); this file owns the process: the profile, the
//! captured stderr, ONE startup deadline, the read of the port Chrome chose and
//! the report of how a start failed.
//!
//! The caller drives the start in a loop (sleeping its own way):
//! `poll_port()` says Port, Waiting or Failed; once it has the port the caller
//! connects, each attempt bounded by `remaining()`, and on a failed connect
//! calls `poll_port()` again so the same deadline and the same exit check
//! apply. `give_up()` ends it: kill, reap, and a message that says what was
//! seen.

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

/// The longest a start may take. A start that is ready sooner returns at its
/// first answer, so the cap costs nothing when Chrome is fast; it is about
/// what a cold first start has been seen to need, with a wide margin.
pub(crate) const STARTUP_CAP: Duration = Duration::from_secs(60);

/// What one look at the starting Chrome found.
pub(crate) enum PortPoll {
    /// Chrome wrote its port file: the port it bound, and the browser's
    /// websocket path (the file's second line; empty if absent).
    Port { port: u16, path: String },
    /// Not yet: the process is alive (or ended with status 0, which a
    /// launcher that detaches Chrome does) and the deadline is not reached.
    Waiting,
    /// The start has failed; the text is the whole report. The process is
    /// already killed and reaped.
    Failed(String),
}

/// A Chrome that is starting, with the profile it owns.
pub(crate) struct ChromeLaunch {
    pub(crate) child: Child,
    pub(crate) profile: tempfile::TempDir,
    stderr_path: PathBuf,
    started: Instant,
    deadline: Instant,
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
        }
    }

    /// Time left before the startup deadline.
    pub(crate) fn remaining(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }

    /// One look: the port file, the process, the deadline, in that order.
    pub(crate) fn poll_port(&mut self) -> PortPoll {
        let file = std::fs::read_to_string(self.profile.path().join("DevToolsActivePort"));
        let found = file.ok().and_then(|text| {
            let mut lines = text.lines();
            let port = lines.next()?.trim().parse::<u16>().ok()?;
            let path = lines.next().unwrap_or_default().trim().to_owned();
            Some((port, path))
        });
        if let Some((port, path)) = found {
            return PortPoll::Port { port, path };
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
        if Instant::now() >= self.deadline {
            return PortPoll::Failed(self.give_up("the startup deadline passed"));
        }
        PortPoll::Waiting
    }

    /// Ends the start: records whether the process had already exited (before
    /// our own kill, so a signal 9 can be told from ours), kills and reaps it,
    /// and returns the report: why, how long it waited, the exit state and the
    /// stderr.
    pub(crate) fn give_up(&mut self, why: &str) -> String {
        let seen: String = match self.child.try_wait() {
            Ok(Some(status)) => format!("it had already exited with {status}"),
            Ok(None) => "it was still running and was killed by the test".to_owned(),
            Err(error) => format!("its state could not be read: {error}"),
        };
        let _ = self.child.kill();
        let reaped: Option<ExitStatus> = self.child.wait().ok();
        self.report(&format!("{why}; {seen} (reaped: {reaped:?})"))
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
