//! The launcher of the throwaway Chrome as it behaved before MIK-11487, behind
//! the same interface (proof ref only, never merged): a fixed 10 s wait, no
//! look at the process, a published port handed out as ready, one report line.

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

pub(crate) const STARTUP_CAP: Duration = Duration::from_secs(10);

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
    deadline: Instant,
}

impl ChromeLaunch {
    /// `cap` is ignored: the old loops allowed 50 polls of 200 ms.
    pub(crate) fn spawn(binary: &str, args: &[OsString], _cap: Duration) -> Self {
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
        Self {
            child,
            profile,
            stderr_path,
            deadline: Instant::now() + Duration::from_secs(10),
        }
    }

    pub(crate) fn remaining(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }

    pub(crate) fn poll_interval(&self) -> Duration {
        Duration::from_millis(200)
    }

    pub(crate) fn poll_port(&mut self) -> PortPoll {
        // The old loops were bounded by their 50 polls: after 10 s, give up.
        if Instant::now() >= self.deadline {
            let _ = self.child.kill();
            let status = self.child.wait();
            let log = std::fs::read_to_string(&self.stderr_path).unwrap_or_default();
            return PortPoll::Failed(format!(
                "could not connect to the throwaway chrome (port None, exit {status:?}); its stderr:\n{log}"
            ));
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
}
