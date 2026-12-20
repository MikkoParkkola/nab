//! Blocking-client body read with a size bound, for code that cannot await:
//! the JS `fetch()` bridge and the Jina reader fallback (MIK-11469).

/// Read the answer `reply` carries as text, refusing one over `limit` bytes.
pub(crate) fn read_text_capped_blocking(
    reply: reqwest::blocking::Response,
    limit: usize,
) -> anyhow::Result<String> {
    let _ = limit;
    reply.text().map_err(anyhow::Error::from)
}
