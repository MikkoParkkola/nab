// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11415: a named session reaches the same refusal as any checking client.
//! A name this machine's proxy settings carry is the proxy's own, and the
//! address policy exempts it at dial, so no URL may use that exemption: the
//! check refuses it before any lookup. This runs alone in its process, so it
//! may set the proxy variable the session client reads when it is built.

use nab::{AcceleratedClient, SafeRequestOptions};

/// A name the resolver cannot answer: a lookup would end in a resolution
/// error, so an error that names the proxy proves the refusal came first.
const PROXY_HOST: &str = "proxy-name.test";

#[tokio::test]
#[allow(clippy::disallowed_methods, reason = "tests check_url itself")]
async fn a_named_session_refuses_the_environments_proxy_name_before_any_lookup() {
    // SAFETY: this file holds one test; nothing else in the process reads or
    // writes the environment while it runs.
    unsafe { std::env::set_var("HTTP_PROXY", format!("http://{PROXY_HOST}:3128")) };
    let entry = nab::session::build_transient_entry(None, None).expect("a transient session");
    let client = AcceleratedClient::from_session(&entry).expect("a session client");
    let url = format!("http://{PROXY_HOST}/page");

    let error = client
        .check_url(&url)
        .expect_err("check_url refuses the name");
    assert!(
        format!("{error:#}").contains("name of a configured proxy"),
        "check_url: {error:#}"
    );

    let error = client
        .request_safe(&url, SafeRequestOptions::default())
        .await
        .expect_err("the checked request refuses the name");
    assert!(
        format!("{error:#}").contains("name of a configured proxy"),
        "request_safe: {error:#}"
    );
}
