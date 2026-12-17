//! THROWAWAY PROBE (PR 589 investigation), never merged: how the HTML
//! conversion time grows with the size of a body of zero bytes. Run:
//! `cargo test --features pdf --test probe_html_scale -- --nocapture --test-threads 1`

// A timing line on stderr is the point of this probe.
#![allow(clippy::disallowed_macros)]

use nab::content::ContentRouter;

fn time_html(mib: usize) {
    let input = vec![0u8; mib * 1024 * 1024];
    let started = std::time::Instant::now();
    let result = ContentRouter::new().convert(&input, "text/html");
    let ms = started.elapsed().as_millis();
    eprintln!("PROBE html zeros {mib} MiB: {ms} ms, ok={}", result.is_ok());
    assert!(result.is_ok());
}

#[test]
fn html_zeros_2_mib() {
    time_html(2);
}

#[test]
fn html_zeros_4_mib() {
    time_html(4);
}

#[test]
fn html_zeros_8_mib() {
    time_html(8);
}
