// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0

//! The first-address check of a command, kept off the async runtime.
//!
//! `AcceleratedClient::check_url` refuses a scheme, a configured proxy's own
//! name, a denied IP literal and a name that resolves to a denied address. The
//! name part is a blocking lookup, so a command that runs on the async runtime
//! must not call it directly (MIK-11415 PROXY.21). This is the one place that
//! calls it: it runs the same check on the blocking pool and waits for it, so
//! what is refused, and the message, are exactly the check's own. The source
//! scan in `tests/no_blocking_first_url_check.rs` keeps every other caller out.

use std::sync::Arc;

use anyhow::Result;
use nab::AcceleratedClient;

/// Runs `client.check_url(url)` on the blocking pool and returns its answer.
///
/// # Errors
///
/// The check's own refusal, or a failure of the blocking task itself.
pub(super) async fn check_first_url(client: &Arc<AcceleratedClient>, url: &str) -> Result<()> {
    let (client, url) = (Arc::clone(client), url.to_owned());
    tokio::task::spawn_blocking(move || client.check_url(&url))
        .await
        .map_err(|error| anyhow::anyhow!("the first-address check did not finish: {error}"))?
}
