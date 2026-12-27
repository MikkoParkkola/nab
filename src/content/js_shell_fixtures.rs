// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Test fixtures for client-rendered shells (MIK-6331): the HTML shapes that
//! nab printed as an empty page with exit 0.

/// A Vite or React `index.html` of exactly 2,559 bytes: a title, a stylesheet,
/// a module script and an empty mount element. The shape of the epochal.com
/// repro (title only after extraction, content painted by JavaScript).
pub(crate) fn epochal_shell() -> String {
    let head = "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>Introducing Epochal</title><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\"><script type=\"module\" crossorigin src=\"/assets/index-9c1d2e.js\"></script><link rel=\"stylesheet\" href=\"/assets/index-4f3a1b.css\"></head><body><div id=\"root\"></div>";
    let tail = "</body></html>";
    let pad = 2559 - head.len() - tail.len() - "<!---->".len();
    format!("{head}<!--{}-->{tail}", "x".repeat(pad))
}

/// The modaic.dev repro: an empty body and one module script.
pub(crate) fn modaic_shell() -> String {
    "<!doctype html><html><head><meta charset=\"utf-8\"><title>Latency doesn't lie</title></head><body><script type=\"module\" src=\"/_next/static/chunks/main-app.js\"></script></body></html>".to_string()
}

/// A small page that really is static: readable text and a module script for
/// a widget. It must never be taken for a shell.
pub(crate) fn static_page_with_module_script() -> (String, String) {
    let text = "This post explains how the build cache works. It stores the output of every step, keyed by the hash of its inputs, so an unchanged step is never run twice. The second half shows how to inspect a cache entry and how to clear one safely when a step is not deterministic.";
    let html = format!(
        "<!doctype html><html><head><title>Build cache</title><script type=\"module\" src=\"/widget.js\"></script></head><body><main><h1>Build cache</h1><p>{text}</p></main></body></html>"
    );
    let markdown = format!("# Build cache\n\n{text}");
    (html, markdown)
}

/// A client-rendered page whose mount element already holds its content (the
/// server rendered it, JavaScript only hydrates it). Under 200 extracted
/// characters, but not a shell.
pub(crate) fn populated_mount() -> (String, String) {
    let html = "<!doctype html><html><head><title>Note</title><script type=\"module\" src=\"/assets/app.js\"></script></head><body><div id=\"root\"><h1>Release note</h1><p>Version 2 ships on Friday.</p></div></body></html>".to_string();
    let markdown = "# Release note\n\nVersion 2 ships on Friday.".to_string();
    (html, markdown)
}

/// A page with no script at all and little text.
pub(crate) fn tiny_static_page() -> (String, String) {
    let html = "<!doctype html><html><head><title>Moved</title></head><body><p>This page has moved.</p></body></html>".to_string();
    let markdown = "This page has moved.".to_string();
    (html, markdown)
}
