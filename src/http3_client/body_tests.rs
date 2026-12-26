// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11469 increment 3b: the HTTP/3 body is read under the size cap. The reader
//! takes any stream of chunks, so these tests drive the production loop with
//! fake chunks (no QUIC) and watch how many chunks it pulled.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use bytes::{Buf, Bytes};
use futures::StreamExt;

use super::*;
use crate::http_client::BodyTooLarge;

type Fake = Result<Bytes>;

fn chunk(len: usize) -> Fake {
    Ok(Bytes::from(vec![b'x'; len]))
}

fn is_too_large(error: &anyhow::Error, cap: usize) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<BodyTooLarge>()
            .is_some_and(|e| e.cap == cap)
    })
}

/// Chunks that count how many of them the reader pulled.
fn counted(
    chunks: Vec<Fake>,
    pulled: &Arc<AtomicUsize>,
) -> impl futures::Stream<Item = Fake> + Unpin {
    let pulled = Arc::clone(pulled);
    futures::stream::iter(chunks).inspect(move |_| {
        pulled.fetch_add(1, Ordering::SeqCst);
    })
}

/// A body of exactly the cap, in several chunks, is whole.
#[tokio::test]
async fn a_body_of_exactly_the_cap_is_whole() {
    let pulled = Arc::default();
    let body = read_h3_body(counted(vec![chunk(4), chunk(4), chunk(2)], &pulled), 10)
        .await
        .expect("exactly the cap is whole");
    assert_eq!(body.len(), 10);
}

/// One byte past the cap, across a chunk boundary, is the typed refusal; the
/// chunks after the one that crossed it are never pulled.
#[tokio::test]
async fn a_body_one_byte_over_the_cap_is_refused_and_the_rest_is_not_pulled() {
    let pulled = Arc::new(AtomicUsize::new(0));
    let chunks = vec![chunk(4), chunk(4), chunk(3), chunk(5), chunk(5)];
    let error = read_h3_body(counted(chunks, &pulled), 10)
        .await
        .expect_err("11 bytes over a 10 byte cap");
    assert!(is_too_large(&error, 10), "{error:#}");
    assert_eq!(
        pulled.load(Ordering::SeqCst),
        3,
        "chunks after the refusal were pulled"
    );
}

/// A single chunk larger than the cap is refused whole: nothing of it is kept.
#[tokio::test]
async fn one_chunk_larger_than_the_cap_is_refused() {
    let error = read_h3_body(futures::stream::iter(vec![chunk(1000)]), 10)
        .await
        .expect_err("a chunk over the cap");
    assert!(is_too_large(&error, 10), "{error:#}");
}

/// A chunk made of two segments that crosses the cap in its SECOND segment is
/// refused whole: the first segment is not appended either, and the buffer the
/// caller owns is unchanged.
#[test]
fn a_segmented_chunk_is_refused_before_any_segment_is_kept() {
    let mut segmented = Bytes::from(vec![b'a'; 6]).chain(Bytes::from(vec![b'b'; 6]));
    let mut body = vec![b'x'; 2];
    let error = push_chunk(&mut body, &mut segmented, 10).expect_err("14 bytes over a 10 byte cap");
    assert!(is_too_large(&error, 10), "{error:#}");
    assert_eq!(
        body,
        vec![b'x'; 2],
        "a refused chunk left something in the buffer"
    );
    // A chunk that fits exactly is appended whole.
    let mut fits = Bytes::from(vec![b'c'; 8]);
    push_chunk(&mut body, &mut fits, 10).expect("2 + 8 is the cap");
    assert_eq!(body.len(), 10);
}

/// A read error stops the read and keeps its context.
#[tokio::test]
async fn a_read_error_stops_the_read() {
    let pulled = Arc::new(AtomicUsize::new(0));
    let chunks = vec![chunk(2), Err(anyhow::anyhow!("stream reset")), chunk(2)];
    let error = read_h3_body(counted(chunks, &pulled), 10)
        .await
        .expect_err("an error");
    assert!(format!("{error:#}").contains("stream reset"), "{error:#}");
    assert_eq!(pulled.load(Ordering::SeqCst), 2);
}
