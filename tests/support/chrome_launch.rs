//! The launcher of the throwaway Chrome as it behaved before MIK-11487, behind
//! the same interface (proof ref only, never merged): a fixed 10 s wait on the
//! port file, no look at the process, one report line on failure.

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

pub(crate) const STARTUP_CAP: Duration = Duration::from_secs(10);

pub(crate) enum PortPoll {
    Port { port: u16, path: String },
    Waiting,
    Failed(String),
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
        if Instant::now() >= self.deadline {
            let _ = self.child.kill();
            let status = self.child.wait();
            let log = std::fs::read_to_string(&self.stderr_path).unwrap_or_default();
            return PortPoll::Failed(format!(
                "could not connect to the throwaway chrome (port None, exit {status:?}); its stderr:\n{log}"
            ));
        }
        PortPoll::Waiting
    }
}
