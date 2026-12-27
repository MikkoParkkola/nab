// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
/// Nab core library — HTTP fetch primitives for LLM consumption.
///
/// Extracted from the nab binary crate for use as a library dependency
/// in botnaut-client and other portfolio repos.
pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}
