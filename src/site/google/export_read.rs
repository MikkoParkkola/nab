//! The Google export read through the checked request path (MIK-11415
//! PROXY.2 and PROXY.3, group B).
//!
//! Every export of a document, sheet or slide deck is one GET with the
//! caller's browser Cookie header. It goes through
//! `AcceleratedClient::request_safe_with_gate`: each name is looked up off the
//! runtime thread under a deadline, each hop is judged on that answer, and a
//! hop to a sign-in page ends the chain before anything is sent to it.

/// The user agent of every export request and hop: Google serves another
/// export to a client that does not look like a browser.
#[cfg(test)]
pub(super) const EXPORT_USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) \
     AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

/// The export at `url` as bytes, read through `client` under the SSRF
/// `policy` and refused above `cap` bytes.
#[cfg(test)]
pub(super) async fn export_bytes(
    client: &crate::http_client::AcceleratedClient,
    url: &str,
    cookie_header: &str,
    policy: crate::ssrf::SsrfPolicy,
    cap: usize,
) -> anyhow::Result<bytes::Bytes> {
    // Red head: not moved yet.
    let _ = (client, url, cookie_header, policy, cap);
    anyhow::bail!("the Google export read is not on the checked request path yet")
}

#[cfg(test)]
mod tests;
