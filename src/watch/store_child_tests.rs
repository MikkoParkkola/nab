// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11423: the store across real processes. The test binary re-runs itself
//! as a child (`child_main`, selected by `NAB_STORE_CHILD`); outside a child
//! that test returns at once.
//!
//! Every wait has a deadline. Parent and child signal through files in the
//! store folder (no `.json` extension, so the store's scan ignores them); a
//! child has no stdin or stdout, and its stderr is drained by the parent, so
//! no print can block on a closed pipe and a hung child is killed, not awaited.

use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::store::{Budget, Commit, Store};
use super::types::{Watch, WatchOptions};
use time::OffsetDateTime;

const ROLE: &str = "NAB_STORE_CHILD";
const DIR: &str = "NAB_STORE_DIR";
const ID: &str = "NAB_STORE_ID";
const VERSION: &str = "NAB_STORE_VERSION";
const TAG: &str = "NAB_STORE_TAG";

/// Longest any wait on a child or a signal file may take.
const DEADLINE: Duration = Duration::from_secs(10);

fn watch(id: &str) -> Watch {
    Watch {
        id: id.into(),
        url: format!("https://{id}.example/"),
        selector: None,
        interval_secs: 3600,
        created_at: OffsetDateTime::now_utc(),
        last_check_at: None,
        last_change_at: None,
        last_etag: None,
        last_last_modified: None,
        snapshots: vec![],
        consecutive_errors: 0,
        options: WatchOptions::default(),
    }
}

fn budget() -> Budget {
    Budget::new(DEADLINE)
}

/// A signal file of one child: `ready`, `go` or `outcome`.
fn signal(dir: &Path, tag: &str, name: &str) -> PathBuf {
    dir.join(format!("sig-{tag}-{name}.txt"))
}

/// Poll for `path` until `DEADLINE`; false when it never appeared.
fn appears(path: &Path) -> bool {
    let end = Instant::now() + DEADLINE;
    while Instant::now() < end {
        if path.exists() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    false
}

/// A running child with its stderr collected in the background.
struct Kid {
    child: Child,
    stderr: Arc<Mutex<String>>,
    tag: String,
}

impl Kid {
    fn spawn(role: &str, dir: &Path, id: &str, version: &str, tag: &str) -> Self {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "watch::store_child_tests::child_main",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(ROLE, role)
            .env(DIR, dir)
            .env(ID, id)
            .env(VERSION, version)
            .env(TAG, tag)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn the child");
        let stderr = Arc::new(Mutex::new(String::new()));
        let mut pipe = child.stderr.take().expect("piped stderr");
        let sink = Arc::clone(&stderr);
        std::thread::spawn(move || {
            let mut text = String::new();
            let _ = pipe.read_to_string(&mut text);
            sink.lock().unwrap().push_str(&text);
        });
        Self {
            child,
            stderr,
            tag: tag.to_owned(),
        }
    }

    /// Kill the child and fail the test with what it said.
    fn fail(&mut self, why: &str) -> ! {
        self.kill();
        std::thread::sleep(Duration::from_millis(50));
        let said = self.stderr.lock().unwrap().clone();
        panic!("child {}: {why}; stderr:\n{said}", self.tag);
    }

    /// Wait until the child has written its `name` signal.
    fn wait_for(&mut self, dir: &Path, name: &str) {
        if !appears(&signal(dir, &self.tag, name)) {
            self.fail(&format!("no '{name}' signal within the deadline"));
        }
    }

    /// Let the child go on past its wait.
    fn release(&self, dir: &Path) {
        std::fs::write(signal(dir, &self.tag, "go"), "go").unwrap();
    }

    /// Wait for the child to exit; it must succeed.
    fn finish(&mut self) {
        let end = Instant::now() + DEADLINE;
        loop {
            match self.child.try_wait().unwrap() {
                Some(status) if status.success() => return,
                Some(status) => self.fail(&format!("exited with {status}")),
                None if Instant::now() >= end => self.fail("did not finish within the deadline"),
                None => std::thread::sleep(Duration::from_millis(10)),
            }
        }
    }

    /// Kill the child (a crash) and reap it.
    fn kill(&mut self) {
        let _ = self.child.kill();
        self.reap();
    }

    /// Wait up to the deadline for the child to be gone; never blocks longer.
    fn reap(&mut self) {
        let end = Instant::now() + DEADLINE;
        while Instant::now() < end {
            if !matches!(self.child.try_wait(), Ok(None)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

/// A test that fails with children running must not leave one holding the
/// store lock: every child is killed when its handle goes.
impl Drop for Kid {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            self.kill();
        }
    }
}

/// The child's side. Roles:
/// - `hold`: take the store lock, signal `ready`, keep it (at most 30 s).
/// - `commit`: signal `ready`, wait for `go`, commit a poll that started at
///   VERSION, write the result to `outcome`.
/// - `add`: create 50 watches, each in its own transaction.
#[test]
fn child_main() {
    let Ok(role) = std::env::var(ROLE) else {
        return;
    };
    let dir = PathBuf::from(std::env::var(DIR).unwrap());
    let id = std::env::var(ID).unwrap();
    let tag = std::env::var(TAG).unwrap();
    let store = Store::new(dir.clone());
    match role.as_str() {
        "hold" => {
            let _txn = store.begin(&mut budget()).unwrap();
            std::fs::write(signal(&dir, &tag, "ready"), "ready").unwrap();
            std::thread::sleep(Duration::from_secs(30));
        }
        "commit" => {
            let version = std::env::var(VERSION).unwrap();
            std::fs::write(signal(&dir, &tag, "ready"), "ready").unwrap();
            assert!(appears(&signal(&dir, &tag, "go")), "never released");
            let mut txn = store.begin(&mut budget()).unwrap();
            let mut next = watch(&id);
            next.consecutive_errors = 7;
            let outcome = match txn.commit(&version, &next, None).unwrap() {
                Commit::Saved(_) => "saved",
                Commit::Dropped => "dropped",
            };
            std::fs::write(signal(&dir, &tag, "outcome"), outcome).unwrap();
        }
        "add" => {
            for n in 0..50 {
                let mut txn = store.begin(&mut budget()).unwrap();
                txn.create(&watch(&format!("{id}{n:03}")), None).unwrap();
            }
        }
        other => panic!("unknown child role {other}"),
    }
}

fn create_watch(dir: &Path, id: &str) -> String {
    let store = Store::new(dir.to_path_buf());
    let mut txn = store.begin(&mut budget()).unwrap();
    txn.create(&watch(id), None).unwrap()
}

fn outcome(dir: &Path, kid: &Kid) -> String {
    std::fs::read_to_string(signal(dir, &kid.tag, "outcome")).unwrap()
}

#[test]
fn a_killed_lock_holder_frees_the_store() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path().to_path_buf());
    let mut holder = Kid::spawn("hold", dir.path(), "x", "", "holder");
    holder.wait_for(dir.path(), "ready");

    let busy = store.begin(&mut Budget::new(Duration::from_millis(150)));
    assert!(busy.is_err(), "the child holds the lock");

    holder.kill();
    assert!(
        store.begin(&mut budget()).is_ok(),
        "the OS freed the lock with the process"
    );
}

#[test]
fn two_processes_adding_fifty_watches_each_lose_none() {
    let dir = tempfile::tempdir().unwrap();
    let mut a = Kid::spawn("add", dir.path(), "aaaaa", "", "a");
    let mut b = Kid::spawn("add", dir.path(), "bbbbb", "", "b");
    a.finish();
    b.finish();

    let store = Store::new(dir.path().to_path_buf());
    let txn = store.begin(&mut budget()).unwrap();
    assert_eq!(txn.watches().unwrap().len(), 100, "every watch is on disk");
}

#[test]
fn two_pollers_from_one_version_finishing_in_reverse_order_save_only_one() {
    let dir = tempfile::tempdir().unwrap();
    let version = create_watch(dir.path(), "poll0001");
    let mut first = Kid::spawn("commit", dir.path(), "poll0001", &version, "first");
    let mut second = Kid::spawn("commit", dir.path(), "poll0001", &version, "second");
    first.wait_for(dir.path(), "ready");
    second.wait_for(dir.path(), "ready");

    // The poller that started first finishes last.
    second.release(dir.path());
    second.finish();
    first.release(dir.path());
    first.finish();

    assert_eq!(outcome(dir.path(), &second), "saved", "first to finish");
    assert_eq!(
        outcome(dir.path(), &first),
        "dropped",
        "the late one is stale"
    );
    let store = Store::new(dir.path().to_path_buf());
    let txn = store.begin(&mut budget()).unwrap();
    assert_eq!(txn.watches().unwrap()[0].watch.consecutive_errors, 7);
}

#[test]
fn a_watch_removed_while_a_poller_is_paused_stays_removed() {
    let dir = tempfile::tempdir().unwrap();
    let version = create_watch(dir.path(), "poll0002");
    let mut poller = Kid::spawn("commit", dir.path(), "poll0002", &version, "poller");
    // The poller is seen paused (it has read its version) before the remove.
    poller.wait_for(dir.path(), "ready");

    {
        let store = Store::new(dir.path().to_path_buf());
        let mut txn = store.begin(&mut budget()).unwrap();
        txn.delete("poll0002").unwrap();
        txn.collect().unwrap();
    }
    poller.release(dir.path());
    poller.finish();

    assert_eq!(outcome(dir.path(), &poller), "dropped");
    let store = Store::new(dir.path().to_path_buf());
    let txn = store.begin(&mut budget()).unwrap();
    assert!(txn.watches().unwrap().is_empty(), "the watch came back");
}
