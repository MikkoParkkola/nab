// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11381 review fix: one poll cycle at a time.

use std::time::Duration;

use super::*;

fn manager() -> (Arc<WatchManager>, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let mgr = WatchManager::with_storage_dir(dir.path().to_owned()).unwrap();
    (Arc::new(mgr), dir)
}

/// RED: fails on the code it follows (`poll_due` takes no cycle lock, so a
/// second caller runs while another cycle is still going).
#[tokio::test]
async fn poll_due_waits_for_a_running_cycle() {
    let (mgr, _dir) = manager();
    let cycle = mgr.poll_cycle.lock().await;
    let other = Arc::clone(&mgr);
    let mut call = tokio::spawn(async move { other.poll_due().await });

    let early = tokio::time::timeout(Duration::from_millis(150), &mut call).await;
    assert!(early.is_err(), "poll_due ran while a cycle was held");

    drop(cycle);
    tokio::time::timeout(Duration::from_secs(5), call)
        .await
        .expect("poll_due ends once the cycle is free")
        .unwrap();
}
