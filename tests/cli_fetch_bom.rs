// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11473: a page with no Content-Type that starts with a byte-order mark
//! (UTF-8, or UTF-16 either way) is a page for `nab fetch` too: its text is
//! printed, not its source. The bytes come from the hermetic bench proxy at a
//! logical public origin.

#![allow(deprecated)] // cargo_bin deprecation — replacement not yet stable

mod common;

use std::time::Duration;

use common::bench::{Bench, ORIGIN_URL, Route};
use common::nab;

/// A long enough sentence for the article extractor to keep the paragraph.
const FILLER: &str = "and the sentence runs on a while so the extractor finds plenty of text here";

const PAGE_TAIL: &str = "</p></article></body></html>";

fn page_text() -> String {
    format!(
        "<!doctype html><html><head><title>Saved receipt</title></head><body><article>\
         <h1>Saved receipt</h1><p>The receipt is kept, {FILLER}.{PAGE_TAIL}"
    )
}

fn utf16_with_mark(text: &str, big_endian: bool) -> Vec<u8> {
    let mut bytes = if big_endian {
        vec![0xFE, 0xFF]
    } else {
        vec![0xFF, 0xFE]
    };
    for unit in text.encode_utf16() {
        let pair = if big_endian {
            unit.to_be_bytes()
        } else {
            unit.to_le_bytes()
        };
        bytes.extend_from_slice(&pair);
    }
    bytes
}

fn fetch_headerless(body: Vec<u8>) -> std::process::Output {
    let bench = Bench::routed(vec![Route {
        path: "/page",
        status: "200 OK",
        content_type: None,
        body,
    }]);
    nab()
        .args(["fetch", "--cookies", "none", "--no-save", "--proxy"])
        .arg(bench.url())
        .arg(format!("{ORIGIN_URL}/page"))
        .timeout(Duration::from_secs(60))
        .output()
        .expect("nab runs")
}

/// Without a mark the page is a page (passes before and after).
#[test]
fn a_headerless_page_without_a_mark_is_printed_as_text() {
    let output = fetch_headerless(page_text().into_bytes());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{stdout}");
    assert!(stdout.contains("plenty of text here"), "{stdout}");
    assert!(
        !stdout.contains("<p>") && !stdout.contains("<!doctype"),
        "source markup was printed: {stdout}"
    );
}

/// Behind a byte-order mark it is still a page.
#[test]
fn a_headerless_page_behind_a_byte_order_mark_is_printed_as_text() {
    let mut utf8 = b"\xEF\xBB\xBF".to_vec();
    utf8.extend_from_slice(page_text().as_bytes());
    for (name, body) in [
        ("UTF-8", utf8),
        ("UTF-16LE", utf16_with_mark(&page_text(), false)),
        ("UTF-16BE", utf16_with_mark(&page_text(), true)),
    ] {
        let output = fetch_headerless(body);
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{name}: {stdout}");
        assert!(
            stdout.contains("plenty of text here"),
            "{name}: the page text is missing: {stdout}"
        );
        assert!(
            !stdout.contains("<p>") && !stdout.contains("<!doctype"),
            "{name}: source markup was printed: {stdout}"
        );
    }
}
