//! MIK-11423: the store across real processes. The test binary re-runs itself
//! as a child (`child_main`, selected by `NAB_STORE_CHILD`); outside a child
//! that test does nothing.

use std::io::{BufRead as _, BufReader, Write as _};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use super::store::{Budget, Commit, Store};
use super::types::{Watch, WatchOptions};
use time::OffsetDateTime;

const ROLE: &str = "NAB_STORE_CHILD";
const DIR: &str = "NAB_STORE_DIR";
const ID: &str = "NAB_STORE_ID";
const VERSION: &str = "NAB_STORE_VERSION";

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
    Budget::new(Duration::from_secs(5))
}

/// Where a `commit` child leaves its result. Outside the store's own files
/// (no `.json` extension), so the strict scan ignores it.
fn outcome_file(dir: &std::path::Path, pid: u32) -> std::path::PathBuf {
    dir.join(format!("outcome-{pid}.txt"))
}

/// Start this test binary as a child running `role`, with stdin and stdout
/// piped.
fn spawn(role: &str, dir: &std::path::Path, id: &str, version: &str) -> Child {
    Command::new(std::env::current_exe().unwrap())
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
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn the child")
}

/// The first stdout line of the child that starts with `marker`.
fn wait_for(child: &mut Child, marker: &str) -> String {
    let out = child.stdout.take().expect("piped stdout");
    let mut lines = BufReader::new(out).lines();
    let found = loop {
        let line = lines.next().expect("the child ended early").unwrap();
        if let Some(rest) = line.strip_prefix(marker) {
            break rest.to_owned();
        }
    };
    // Keep reading in the background so the child never blocks on a full pipe.
    std::thread::spawn(move || lines.for_each(drop));
    found
}

/// Tell a waiting child to go on.
fn release(child: &mut Child) {
    let stdin = child.stdin.as_mut().expect("piped stdin");
    writeln!(stdin, "go").unwrap();
    stdin.flush().unwrap();
}

/// The child's side. Roles:
/// - `hold`: take the store lock and keep it until killed.
/// - `commit`: wait for "go", then commit a poll that started at VERSION.
/// - `add`: create 50 watches, each in its own transaction.
#[test]
fn child_main() {
    let Ok(role) = std::env::var(ROLE) else {
        return;
    };
    let dir = std::path::PathBuf::from(std::env::var(DIR).unwrap());
    let id = std::env::var(ID).unwrap();
    let store = Store::new(dir.clone());
    match role.as_str() {
        "hold" => {
            let _txn = store.begin(&mut budget()).unwrap();
            println!("held");
            std::thread::sleep(Duration::from_secs(60));
        }
        "commit" => {
            let version = std::env::var(VERSION).unwrap();
            println!("ready");
            let mut line = String::new();
            std::io::stdin().read_line(&mut line).unwrap();
            let mut txn = store.begin(&mut budget()).unwrap();
            let mut next = watch(&id);
            next.consecutive_errors = 7;
            let outcome = match txn.commit(&version, &next, None).unwrap() {
                Commit::Saved(_) => "saved",
                Commit::Dropped => "dropped",
            };
            std::fs::write(outcome_file(&dir, std::process::id()), outcome).unwrap();
        }
        "add" => {
            for n in 0..50 {
                let mut txn = store.begin(&mut budget()).unwrap();
                txn.create(&watch(&format!("{id}{n:03}")), None).unwrap();
            }
            println!("added");
        }
        other => panic!("unknown child role {other}"),
    }
}

#[test]
fn a_killed_lock_holder_frees_the_store() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path().to_path_buf());
    let mut child = spawn("hold", dir.path(), "x", "");
    wait_for(&mut child, "held");

    let busy = store.begin(&mut Budget::new(Duration::from_millis(150)));
    assert!(busy.is_err(), "the child holds the lock");

    child.kill().unwrap();
    child.wait().unwrap();
    assert!(
        store.begin(&mut budget()).is_ok(),
        "the OS freed the lock with the process"
    );
}

#[test]
fn two_pollers_from_one_version_finishing_in_reverse_order_save_only_one() {
    let dir = tempfile::tempdir().unwrap();
    let version = create_watch(dir.path(), "poll0001");
    let mut first = spawn("commit", dir.path(), "poll0001", &version);
    let mut second = spawn("commit", dir.path(), "poll0001", &version);
    wait_for(&mut first, "ready");
    wait_for(&mut second, "ready");

    // The poller that started first finishes last.
    release(&mut second);
    let second_pid = second.id();
    second.wait().unwrap();
    release(&mut first);
    let first_pid = first.id();
    first.wait().unwrap();

    let saved = |pid| std::fs::read_to_string(outcome_file(dir.path(), pid)).unwrap();
    assert_eq!(saved(second_pid), "saved", "the first to finish commits");
    assert_eq!(saved(first_pid), "dropped", "the late one is stale");
    let store = Store::new(dir.path().to_path_buf());
    let txn = store.begin(&mut budget()).unwrap();
    assert_eq!(txn.watches().unwrap()[0].0.consecutive_errors, 7);
}

#[test]
fn a_watch_removed_while_a_poller_is_paused_stays_removed() {
    let dir = tempfile::tempdir().unwrap();
    let version = create_watch(dir.path(), "poll0002");
    let mut poller = spawn("commit", dir.path(), "poll0002", &version);
    wait_for(&mut poller, "ready");

    // Another process removes the watch while the poll is in flight.
    {
        let store = Store::new(dir.path().to_path_buf());
        let mut txn = store.begin(&mut budget()).unwrap();
        txn.delete("poll0002").unwrap();
        txn.collect().unwrap();
    }
    release(&mut poller);
    let pid = poller.id();
    poller.wait().unwrap();

    let outcome = std::fs::read_to_string(outcome_file(dir.path(), pid)).unwrap();
    assert_eq!(outcome, "dropped");
    let store = Store::new(dir.path().to_path_buf());
    let txn = store.begin(&mut budget()).unwrap();
    assert!(txn.watches().unwrap().is_empty(), "the watch came back");
}

fn create_watch(dir: &std::path::Path, id: &str) -> String {
    let store = Store::new(dir.to_path_buf());
    let mut txn = store.begin(&mut budget()).unwrap();
    txn.create(&watch(id), None).unwrap()
}

#[test]
fn two_processes_adding_fifty_watches_each_lose_none() {
    let dir = tempfile::tempdir().unwrap();
    let mut a = spawn("add", dir.path(), "aaaaa", "");
    let mut b = spawn("add", dir.path(), "bbbbb", "");
    wait_for(&mut a, "added");
    wait_for(&mut b, "added");
    a.wait().unwrap();
    b.wait().unwrap();

    let store = Store::new(dir.path().to_path_buf());
    let txn = store.begin(&mut budget()).unwrap();
    assert_eq!(txn.watches().unwrap().len(), 100, "every watch is on disk");
}
