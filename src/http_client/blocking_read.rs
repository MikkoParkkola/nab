// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Blocking-client body read with a size bound, for code that cannot await:
//! the JS `fetch()` bridge and the Jina reader fallback (MIK-11469).

use std::io::Read;

use super::BodyTooLarge;

/// Read the answer `reply` carries as text, refusing one over `limit` bytes.
///
/// The bytes counted are the decoded ones: reqwest undoes gzip and brotli
/// before they reach `Read`. One byte past `limit` is read to tell a body of
/// exactly `limit` from a longer one, then the read stops. The text is decoded
/// by the one page rule, as the async readers do.
pub(crate) fn read_text_capped_blocking(
    reply: reqwest::blocking::Response,
    limit: usize,
) -> anyhow::Result<String> {
    let content_type = reply
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let mut bytes = Vec::with_capacity(limit.min(1 << 20));
    reply
        .take(u64::try_from(limit).unwrap_or(u64::MAX).saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(without_url)?;
    if bytes.len() > limit {
        return Err(BodyTooLarge { cap: limit }.into());
    }
    Ok(crate::content::charset::decode_body(&bytes, &content_type).into_owned())
}

/// A read error without the request URL that reqwest puts in it (the URL may
/// hold a form's fields or a token).
fn without_url(error: std::io::Error) -> anyhow::Error {
    match error.into_inner() {
        Some(inner) => match inner.downcast::<reqwest::Error>() {
            Ok(reqwest_error) => super::without_url(anyhow::Error::new(reqwest_error)),
            Err(other) => anyhow::anyhow!("Failed to read the response body: {other}"),
        },
        None => anyhow::anyhow!("Failed to read the response body"),
    }
}
