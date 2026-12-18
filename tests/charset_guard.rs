//! MIK-11453 CHS.4: one decoding rule. The files that turn a response body into
//! text go through `nab::content::charset::decode_body`, so none of them may
//! decode bytes on its own with `from_utf8_lossy`: a page in another charset
//! would be garbled on that one path while the rest of the tool reads it.

use std::path::Path;

/// Source files whose response-body decoding must be the shared function.
const BODY_READERS: [&str; 8] = [
    "src/cmd/fetch.rs",
    "src/cmd/fetch_batch.rs",
    "src/cmd/submit.rs",
    "src/bin/mcp_server/tools/fetch.rs",
    "src/bin/mcp_server/tools/fetch_batch.rs",
    "src/bin/mcp_server/tools/submit.rs",
    "src/content/html.rs",
    "src/content/plain.rs",
];

fn source(relative: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(relative);
    std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

#[test]
fn no_body_reader_decodes_bytes_on_its_own() {
    for file in BODY_READERS {
        let text = source(file);
        let hits: Vec<usize> = text
            .lines()
            .enumerate()
            .filter(|(_, line)| line.contains("from_utf8_lossy") || line.contains(".text().await"))
            .map(|(number, _)| number + 1)
            .collect();
        assert!(
            hits.is_empty(),
            "{file} reads a response body as text on its own at lines {hits:?}: use \
             nab::content::charset::decode_body (the Jina Reader reply in html.rs is \
             the known exception)"
        );
    }
}

#[test]
fn the_submit_reply_decodes_through_the_shared_function() {
    let output = source("src/cmd/output.rs");
    assert!(
        output.contains("decode_body(&body, &content_type)"),
        "the reply to a submit POST no longer decodes by the page rule"
    );
}

#[test]
fn the_client_helpers_decode_through_the_shared_function() {
    let client = source("src/http_client.rs");
    assert!(
        client.contains("decode_body(&self.body, &self.content_type)"),
        "SafeFetchResponse::text_lossy no longer decodes by charset"
    );
    assert!(
        client.contains("decode_body(&bytes, &content_type)"),
        "AcceleratedClient::fetch_text no longer decodes by charset"
    );
}
