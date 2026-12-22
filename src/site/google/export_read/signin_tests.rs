// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0

//! MIK-11415 (the two small points of the PR 735 review): the sign-in check of
//! an export hop reads the address as an address (host and first path
//! segment), not as text, and nothing it says or any transport failure it
//! passes on shows a signed address or a login's user information.

use super::{SignInGate, without_url};
use crate::http_client::HopGate;
use url::Url;

fn gate() -> SignInGate {
    SignInGate {
        first: Url::parse("https://docs.google.com/spreadsheets/d/x/export?format=csv")
            .expect("a URL"),
    }
}

/// `Ok` when the gate lets the hop through, the message when it ends the chain.
async fn judged(hop: &str) -> Result<(), String> {
    let hop = Url::parse(hop).expect("a URL");
    gate()
        .admit(&hop)
        .await
        .map_err(|error| format!("{error:#}"))
}

/// A hop is a sign-in page when its host is the accounts host or its first
/// path segment is `signin`.
#[tokio::test]
async fn a_hop_to_the_accounts_host_or_a_signin_path_ends_the_chain() {
    for hop in [
        "https://accounts.google.com/ServiceLogin?continue=x",
        "https://docs.google.com/signin/v2/identifier?x=1",
        "https://ACCOUNTS.google.com/o/oauth2/auth",
    ] {
        assert!(judged(hop).await.is_err(), "{hop} was let through");
    }
}

/// RED while the check is a text scan: an address that only mentions a sign-in
/// page (in its query, in another host name, or in the middle of a path) is
/// not one, and the export goes on.
#[tokio::test]
async fn an_address_that_only_mentions_a_sign_in_page_is_not_one() {
    for hop in [
        "https://docs.google.com/spreadsheets/d/x/export?next=https://accounts.google.com/signin",
        "https://notaccounts.google.com.example.test/export",
        "https://drive.google.com/files/signin-guide/export",
    ] {
        assert_eq!(judged(hop).await, Ok(()), "{hop} was refused");
    }
}

/// RED while the message keeps user information: a sign-in redirect may carry
/// a name and password in its address as well as tokens in its query.
#[tokio::test]
async fn the_sign_in_message_shows_no_user_information_query_or_fragment() {
    let message =
        judged("https://alice:hunter2@accounts.google.com/signin?continue=SECRETQ#SECRETF")
            .await
            .expect_err("the chain ends here");
    assert!(message.contains("accounts.google.com/signin"), "{message}");
    for secret in ["alice", "hunter2", "SECRETQ", "SECRETF"] {
        assert!(!message.contains(secret), "{secret} shown: {message}");
    }
}

/// A transport failure that is not the top of the chain: some error type that
/// holds the failure as its source, as a context or a wrapper does.
#[derive(Debug)]
struct Wrapped(reqwest::Error);

impl std::fmt::Display for Wrapped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the export transport failed")
    }
}

impl std::error::Error for Wrapped {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

/// RED while only a top-level transport error loses its address: here the
/// failure sits deeper in the chain, under a wrapper and a context. The
/// sentinel is first proven to be in the raw message.
#[tokio::test]
async fn a_transport_failure_deeper_in_the_chain_shows_no_signed_address() {
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .expect("a free port")
        .local_addr()
        .expect("its address")
        .port();
    let client = crate::tls::reqwest_builder(crate::tls::Alpn::Http1And2)
        .build()
        .expect("a client");
    let failure = client
        .get(format!("http://127.0.0.1:{port}/p?token=SECRETCHAIN"))
        .send()
        .await
        .expect_err("nothing listens");
    let error = anyhow::Error::new(Wrapped(failure)).context("Failed to fetch Google export URL");
    assert!(format!("{error:#}").contains("SECRETCHAIN"), "{error:#}");
    let shown = format!("{:#}", without_url(error));
    assert!(!shown.contains("SECRETCHAIN"), "{shown}");
    assert!(
        shown.contains("Failed to fetch Google export URL"),
        "{shown}"
    );
}
