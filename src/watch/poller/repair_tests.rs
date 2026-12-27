// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11423: a poll that finds the latest snapshot body missing or damaged
//! repairs it from the page it just fetched, and logs the watch and the fault.

use std::sync::{Arc, Mutex};

use super::*;
use crate::watch::types::WatchOptions;

fn watch(id: &str) -> Watch {
    Watch {
        options: WatchOptions::default(),
        snapshots: Vec::new(),
        consecutive_errors: 0,
        interval_secs: 7200,
        created_at: OffsetDateTime::now_utc(),
        url: String::from("https://x.test/p"),
        id: id.to_owned(),
        selector: None,
        last_etag: None,
        last_last_modified: None,
        last_check_at: None,
        last_change_at: None,
    }
}

fn page() -> bytes::Bytes {
    bytes::Bytes::from_static(b"the page text")
}

/// A watch whose latest snapshot is `page()`, with the body in `dir` as given.
fn watch_with_latest(id: &str, dir: &std::path::Path) -> (Watch, String) {
    let first = handle_body(watch(id), &page(), None, None, dir);
    let (hash, _) = first.body.expect("the first poll owes its body");
    (first.result.updated_watch, hash)
}

/// Collects what `tracing` prints, so a test can look for a line.
#[derive(Clone, Default)]
struct Lines(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Lines {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Lines {
    type Writer = Lines;
    fn make_writer(&'a self) -> Lines {
        self.clone()
    }
}

fn poll_logged(w: Watch, dir: &std::path::Path) -> (Polled, String) {
    let lines = Lines::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(lines.clone())
        .with_ansi(false)
        .finish();
    let polled =
        tracing::subscriber::with_default(subscriber, || handle_body(w, &page(), None, None, dir));
    let text = String::from_utf8(lines.0.lock().unwrap().clone()).unwrap();
    (polled, text)
}

#[test]
fn a_missing_latest_body_is_repaired_and_the_fault_is_logged() {
    let dir = tempfile::tempdir().unwrap();
    let (w, hash) = watch_with_latest("repair001", dir.path());
    // The first poll's body was never written: the file is missing.

    let (polled, log) = poll_logged(w, dir.path());

    let (owed_hash, owed_bytes) = polled.body.expect("the repair is owed");
    assert_eq!(owed_hash, hash);
    assert_eq!(owed_hash, crate::watch::diff::sha256_hex(&owed_bytes));
    assert!(log.contains("repair001"), "names the watch: {log}");
    assert!(log.contains("Missing"), "names the fault: {log}");
}

#[test]
fn a_damaged_latest_body_is_repaired_and_logged_as_corrupt() {
    let dir = tempfile::tempdir().unwrap();
    let (w, hash) = watch_with_latest("repair002", dir.path());
    std::fs::write(dir.path().join(&hash), b"damaged").unwrap();

    let (polled, log) = poll_logged(w, dir.path());

    assert_eq!(polled.body.expect("the repair is owed").0, hash);
    assert!(
        log.contains("repair002") && log.contains("Corrupt"),
        "{log}"
    );
}

#[test]
fn a_change_against_a_damaged_baseline_says_so_instead_of_diffing_it() {
    let dir = tempfile::tempdir().unwrap();
    let (w, hash) = watch_with_latest("repair004", dir.path());
    std::fs::write(dir.path().join(&hash), b"GARBAGE-MARKER").unwrap();
    let other = bytes::Bytes::from_static(b"a different page text");

    let polled = handle_body(w, &other, None, None, dir.path());

    let WatchEvent::Changed { summary, .. } = polled.result.event else {
        panic!("the page changed");
    };
    assert!(summary.contains("baseline"), "{summary}");
    assert!(!summary.contains("GARBAGE"), "{summary}");
}

/// The request of a watch with stored validators: sent without them while the
/// latest body is missing or damaged (so no 304 hides the gap), with them
/// otherwise; the snapshot history is the same either way.
#[test]
fn the_request_drops_stored_validators_only_while_the_latest_body_is_unavailable() {
    let dir = tempfile::tempdir().unwrap();
    let (mut w, hash) = watch_with_latest("repair005", dir.path());
    w.last_etag = Some("\"v1\"".to_owned());
    w.last_last_modified = Some("Wed, 21 Oct 2026 07:28:00 GMT".to_owned());

    let missing = request_view(&w, dir.path());
    assert!(missing.last_etag.is_none() && missing.last_last_modified.is_none());
    assert_eq!(missing.snapshots.len(), w.snapshots.len());

    std::fs::write(dir.path().join(&hash), b"damaged").unwrap();
    assert!(request_view(&w, dir.path()).last_etag.is_none());

    let content = crate::watch::diff::extract_content(
        &String::from_utf8_lossy(&page()),
        None,
        &WatchOptions::default().diff_kind,
    );
    std::fs::write(dir.path().join(&hash), content.as_bytes()).unwrap();
    let intact = request_view(&w, dir.path());
    assert_eq!(intact.last_etag, w.last_etag);
    assert_eq!(intact.last_last_modified, w.last_last_modified);
}

#[test]
fn an_intact_latest_body_owes_nothing_and_logs_no_repair() {
    let dir = tempfile::tempdir().unwrap();
    let (w, hash) = watch_with_latest("repair003", dir.path());
    let bytes = page();
    let content = crate::watch::diff::extract_content(
        &String::from_utf8_lossy(&bytes),
        None,
        &WatchOptions::default().diff_kind,
    );
    std::fs::write(dir.path().join(&hash), content.as_bytes()).unwrap();

    let (polled, log) = poll_logged(w, dir.path());

    assert!(polled.body.is_none(), "nothing to repair");
    assert!(!log.contains("repairing"), "{log}");
}
