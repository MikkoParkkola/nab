// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! The first-address check of a command, kept off the async runtime.
//!
//! `AcceleratedClient::check_url` is the early refusal of a request's first
//! address: a scheme that is not http or https, the name of a configured proxy,
//! a denied IP literal, and, only on a route where the client itself resolves
//! names, a name that resolves to a denied address. The route decides which of
//! these apply, and the check applies the client's own route-specific rule.
//!
//! The name lookup inside it blocks, so a command on the async runtime must not
//! call it directly (MIK-11415 PROXY.21). This is the one place that calls it:
//! it runs the same check on the blocking pool and waits for it, so what is
//! refused, and the message, are exactly the check's own.
//!
//! A command must call this BEFORE any site rule or other provider can send to
//! the address: the checked request path vets what it sends itself, but a
//! provider's own client does not vet its first address, and this check is what
//! refuses it. `clippy.toml` bans a direct call of `check_url` everywhere else,
//! so the compiler's own lint run keeps every other caller out.

use std::sync::Arc;

use anyhow::Result;
use nab::AcceleratedClient;

/// Runs `client.check_url(url)` on the blocking pool and returns its answer.
///
/// # Errors
///
/// The check's own refusal, or a failure of the blocking task itself.
#[allow(
    clippy::disallowed_methods,
    reason = "the one caller of check_url: it runs it on the blocking pool"
)]
pub(super) async fn check_first_url(client: &Arc<AcceleratedClient>, url: &str) -> Result<()> {
    let (client, url) = (Arc::clone(client), url.to_owned());
    tokio::task::spawn_blocking(move || client.check_url(&url))
        .await
        .map_err(|error| {
            anyhow::Error::new(error).context("the first-address check did not finish")
        })?
}
