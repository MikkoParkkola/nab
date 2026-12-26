// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11381 WAT.1: registration makes one request and fails when its
//! snapshot cannot be saved.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;

fn response(body: &'static str) -> SafeFetchResponse {
    SafeFetchResponse {
        status: reqwest::StatusCode::OK,
        version: reqwest::Version::HTTP_11,
        url: url::Url::parse("https://x.test/p").unwrap(),
        content_type: "text/plain".into(),
        headers: vec![("etag".to_owned(), "\"v1\"".to_owned())],
        body: bytes::Bytes::from_static(body.as_bytes()),
        truncated: false,
        redirect_count: 0,
    }
}

/// A GET that answers "first page" to its first call and "second page" to
/// every later one, counting its calls.
fn scripted(
    calls: &Arc<AtomicUsize>,
) -> impl Fn(String) -> std::future::Ready<Result<SafeFetchResponse>> {
    let calls = Arc::clone(calls);
    move |_url| {
        let n = calls.fetch_add(1, Ordering::SeqCst);
        std::future::ready(Ok(response(if n == 0 {
            "first page"
        } else {
            "second page"
        })))
    }
}

fn manager() -> (WatchManager, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let mgr = WatchManager::with_storage_dir(dir.path().to_owned()).unwrap();
    (mgr, dir)
}

/// RED: fails on main (registration fetches the page twice).
#[tokio::test]
async fn registration_requests_the_page_once() {
    let (mgr, _dir) = manager();
    let calls = Arc::new(AtomicUsize::new(0));
    mgr.add_with(
        "https://x.test/p",
        AddOptions::with_interval(3600),
        scripted(&calls),
    )
    .await
    .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1, "requests made");
}

/// RED: fails on main (the hash comes from the first response, the stored
/// body from the second).
#[tokio::test]
async fn the_stored_body_is_the_one_the_snapshot_hash_names() {
    let (mgr, _dir) = manager();
    let calls = Arc::new(AtomicUsize::new(0));
    let id = mgr
        .add_with(
            "https://x.test/p",
            AddOptions::with_interval(3600),
            scripted(&calls),
        )
        .await
        .unwrap();
    let watch = mgr.get(&id).await.unwrap();
    let sha = watch.snapshots.first().unwrap().sha256.clone();
    let stored =
        storage::load_snapshot_body(&mgr.store.snapshot_dir(), &sha).expect("a stored body");
    assert_eq!(
        diff::sha256_hex(&stored),
        sha,
        "the body is not the hashed one"
    );
}

/// RED: fails on main (a snapshot that cannot be written is ignored and the
/// watch is registered without its body).
#[tokio::test]
async fn a_failed_snapshot_write_fails_the_registration() {
    let (mgr, dir) = manager();
    // A file where the snapshot directory must be: nothing can be saved there.
    std::fs::write(dir.path().join("snapshots"), b"in the way").unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let added = mgr
        .add_with(
            "https://x.test/p",
            AddOptions::with_interval(3600),
            scripted(&calls),
        )
        .await;
    assert!(added.is_err(), "registered without a snapshot body");
    assert!(mgr.list().await.is_empty(), "the table holds the watch");
    assert!(
        storage::load_all_watches(mgr.store.dir()).is_empty(),
        "a watch file was left behind"
    );
}
