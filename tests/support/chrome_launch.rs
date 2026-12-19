//! RED variant of the launcher for MIK-11487.FLAKE.6/7: the API of the fix with
//! the old behaviour: Drop only kills (it never reaps, so the process stays a
//! zombie), and `settle` accepts every result that is not past the deadline's
//! check (it never refuses a late attempt, and never ends a start past the
//! deadline).

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

pub(crate) const STARTUP_CAP: Duration = Duration::from_secs(60);

pub(crate) enum PortPoll {
    Port(u16),
    Endpoint { port: u16, path: String },
    Waiting,
    Failed(String),
}

impl PortPoll {
    pub(crate) fn port(&self) -> Option<u16> {
        match self {
            Self::Port(port) | Self::Endpoint { port, .. } => Some(*port),
            Self::Waiting | Self::Failed(_) => None,
        }
    }

    pub(crate) fn describe(&self) -> String {
        match self {
            Self::Port(port) => port.to_string(),
            Self::Endpoint { port, path } => format!("{port}{path}"),
            Self::Waiting => "nothing yet".to_owned(),
            Self::Failed(_) => "a failed start".to_owned(),
        }
    }
}

pub(crate) struct ChromeLaunch {
    pub(crate) child: Child,
    pub(crate) profile: tempfile::TempDir,
    stderr_path: PathBuf,
    started: Instant,
    deadline: Instant,
}

impl ChromeLaunch {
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

    pub(crate) fn remaining(&self) -> Duration {
        self.deadline().saturating_duration_since(Instant::now())
    }

    pub(crate) fn poll_interval(&self) -> Duration {
        self.poll_interval_at(Instant::now())
    }

    pub(crate) fn poll_interval_at(&self, now: Instant) -> Duration {
        self.deadline
            .saturating_duration_since(now)
            .min(Duration::from_millis(200))
    }

    pub(crate) fn poll_port(&mut self) -> PortPoll {
        if self.remaining().is_zero() {
            return PortPoll::Failed(self.give_up("the startup deadline passed"));
        }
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

    pub(crate) fn give_up(&mut self, why: &str) -> String {
        let seen: String = match self.child.try_wait() {
            Ok(Some(status)) => format!("it had already exited with {status}"),
            Ok(None) => "it was still running".to_owned(),
            Err(error) => format!("its state could not be read: {error}"),
        };
        let ended = self.teardown();
        self.report(&format!("{why}; {seen} ({ended})"))
    }

    pub(crate) fn connect_until(&self) -> Option<Instant> {
        self.connect_until_at(Instant::now())
    }

    pub(crate) fn connect_until_at(&self, now: Instant) -> Option<Instant> {
        (now < self.deadline).then(|| self.deadline.min(now + Duration::from_secs(5)))
    }

    pub(crate) fn deadline(&self) -> Instant {
        self.deadline
    }

    /// RED: every result is accepted.
    pub(crate) fn settle(&mut self, until: Instant) -> Result<bool, String> {
        let _ = until;
        Ok(true)
    }

    pub(crate) fn teardown(&mut self) -> String {
        end_process(&mut self.child)
    }

    fn report(&self, what: &str) -> String {
        let stderr = std::fs::read_to_string(&self.stderr_path).unwrap_or_default();
        format!(
            "could not connect to the throwaway chrome: {what}; waited {:.1?}; its stderr:\n{stderr}",
            self.started.elapsed()
        )
    }
}

/// RED: kills and never reaps.
impl Drop for ChromeLaunch {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}

pub(crate) fn end_process(child: &mut Child) -> String {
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
