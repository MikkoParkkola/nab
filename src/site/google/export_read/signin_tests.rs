// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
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

/// A request that fails after connecting: a listener on a held port accepts
/// the connection and closes it, so the failure does not depend on the OS not
/// reusing a released port. `query` is sent as the address's query.
async fn a_failed_request(query: &str) -> reqwest::Error {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a listener");
    let port = listener.local_addr().expect("its address").port();
    let closer = std::thread::spawn(move || {
        let _ = listener.accept();
    });
    let client = crate::tls::reqwest_builder(crate::tls::Alpn::Http1And2)
        .build()
        .expect("a client");
    let failure = client
        .get(format!("http://127.0.0.1:{port}/p?{query}"))
        .send()
        .await
        .expect_err("the listener closes the connection");
    closer.join().expect("the listener thread ends");
    failure
}

/// RED while only a top-level transport error loses its address: here the
/// failure sits deeper in the chain, under a wrapper and a context. The
/// sentinel is first proven to be in the raw message.
#[tokio::test]
async fn a_transport_failure_deeper_in_the_chain_shows_no_signed_address() {
    let failure = a_failed_request("token=SECRETCHAIN").await;
    let error = anyhow::Error::new(Wrapped(failure)).context("Failed to fetch Google export URL");
    assert!(format!("{error:#}").contains("SECRETCHAIN"), "{error:#}");
    let shown = format!("{:#}", without_url(&error));
    assert!(!shown.contains("SECRETCHAIN"), "{shown}");
    assert!(
        shown.contains("Failed to fetch Google export URL"),
        "{shown}"
    );
}

/// RED while the address is found by scanning text: a parenthesis or a bracket
/// may legally sit in a query and ended the scan inside the token, so the rest
/// of it stayed in the message. The failure's own address is replaced as a
/// whole.
#[tokio::test]
async fn a_token_with_brackets_in_the_signed_address_does_not_survive() {
    let failure = a_failed_request("sig=abc(SECRETPAREN)def[SECRETBRACKET]ghi'SECRETQUOTE").await;
    let error = anyhow::Error::new(Wrapped(failure)).context("Failed to fetch Google export URL");
    let raw = format!("{error:#}");
    for secret in ["SECRETPAREN", "SECRETBRACKET"] {
        assert!(
            raw.contains(secret),
            "{secret} not in the raw message: {raw}"
        );
    }
    let shown = format!("{:#}", without_url(&error));
    for secret in ["SECRETPAREN", "SECRETBRACKET", "SECRETQUOTE", "sig="] {
        assert!(!shown.contains(secret), "{secret} shown: {shown}");
    }
    assert!(shown.contains("/p"), "the path is kept: {shown}");
}

/// A resolver that refuses every name the way the address policy does.
struct Refusing;

impl reqwest::dns::Resolve for Refusing {
    fn resolve(&self, _name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        Box::pin(async {
            Err::<reqwest::dns::Addrs, Box<dyn std::error::Error + Send + Sync>>(
                crate::error::NabError::SsrfBlocked("a private address".into()).into(),
            )
        })
    }
}

async fn a_refused_transport_failure() -> reqwest::Error {
    let client = crate::tls::reqwest_builder(crate::tls::Alpn::Http1And2)
        .dns_resolver(std::sync::Arc::new(Refusing))
        .build()
        .expect("a client");
    client
        .get("http://refused.example:9/p?token=SECRETTYPED")
        .send()
        .await
        .expect_err("the name is refused")
}

/// An address refusal that travels with a transport failure keeps its type
/// after the sanitising, so the caller that decides on it (`is_ssrf_refusal`)
/// still does, whether the failure is the top of the chain or sits under a
/// wrapper and a context.
#[tokio::test]
async fn an_address_refusal_inside_a_transport_failure_is_still_matched() {
    let bare = anyhow::Error::new(a_refused_transport_failure().await);
    assert!(crate::http_client::is_ssrf_refusal(&bare), "{bare:#}");
    let cleaned = without_url(&bare);
    assert!(
        crate::http_client::is_ssrf_refusal(&cleaned),
        "the top-level case lost the type: {cleaned:#}"
    );

    let deeper = anyhow::Error::new(Wrapped(a_refused_transport_failure().await))
        .context("Failed to fetch Google export URL");
    assert!(crate::http_client::is_ssrf_refusal(&deeper), "{deeper:#}");
    let cleaned = without_url(&deeper);
    assert!(
        crate::http_client::is_ssrf_refusal(&cleaned),
        "the rebuilt chain lost the type: {cleaned:#}"
    );
    let shown = format!("{cleaned:#}");
    assert!(!shown.contains("SECRETTYPED"), "{shown}");
    assert!(
        shown.contains("Failed to fetch Google export URL"),
        "{shown}"
    );
}

/// `error` before and after the cleaning: each sentinel is in the raw chain and
/// gone after, and `kept` still shows.
fn assert_cleaned(error: &anyhow::Error, sentinels: &[&str], kept: &str) {
    let raw = format!("{error:#}");
    for sentinel in sentinels {
        assert!(
            raw.contains(sentinel),
            "{sentinel} not in the raw chain: {raw}"
        );
    }
    let shown = format!("{:#}", without_url(error));
    for sentinel in sentinels {
        assert!(!shown.contains(sentinel), "{sentinel} shown: {shown}");
    }
    assert!(shown.contains(kept), "{kept} lost: {shown}");
}

/// A refusal that holds an address in its text is cleaned with no transport
/// failure anywhere in the chain, and keeps its type.
#[test]
fn a_refusal_with_a_token_in_its_text_is_cleaned_without_a_transport_failure() {
    let refusal = crate::error::NabError::SsrfBlocked(
        "refused the redirect to http://files.example/p?sig=SECRETTOP".into(),
    );
    let error = anyhow::Error::new(refusal).context("Failed to fetch Google export URL");
    assert!(crate::http_client::is_ssrf_refusal(&error));
    assert_cleaned(&error, &["SECRETTOP"], "refused the redirect to");
    let again = anyhow::Error::new(crate::error::NabError::SsrfBlocked(
        "http://files.example/p?sig=SECRETTYPEKEPT".into(),
    ));
    assert!(crate::http_client::is_ssrf_refusal(&without_url(&again)));
}

/// The scan does not depend on the letter case of the scheme, drops user
/// information, and replaces an address it cannot parse whole.
#[test]
fn the_backstop_scan_handles_case_user_information_and_unparseable_addresses() {
    assert_cleaned(
        &anyhow::anyhow!("failed at HTTP://files.example/p?sig=SECRETUPPER"),
        &["SECRETUPPER"],
        "files.example/p",
    );
    let (user, pass) = ("alice", "SECRETPASS");
    assert_cleaned(
        &anyhow::anyhow!("failed at http://{user}:{pass}@files.example/p?x=1"),
        &[pass, user],
        "files.example/p",
    );
    assert_cleaned(
        &anyhow::anyhow!("failed at http://[bad/secret-path-SECRETBAD?sig=SECRETBADQ"),
        &["SECRETBAD", "SECRETBADQ"],
        "<address removed>",
    );
}

/// The port of a local server that answers its first request with a redirect
/// to a signed path.
async fn a_redirecting_port() -> u16 {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("a listener");
    let port = listener.local_addr().expect("its address").port();
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("a connection");
        let mut buffer = vec![0_u8; 2048];
        let _ = stream.read(&mut buffer).await;
        let reply =
            "HTTP/1.1 302 Found\r\nLocation: /next?sig=SECRETREDIR\r\nContent-Length: 0\r\n\r\n";
        let _ = stream.write_all(reply.as_bytes()).await;
    });
    port
}

/// A redirect that our own policy refuses: the transport failure at the top of
/// the chain has its own address cleared, but its source is our error, whose
/// text quotes the redirect target with its query.
#[tokio::test]
async fn a_refused_redirect_target_is_not_shown_by_a_top_level_failure_source() {
    let port = a_redirecting_port().await;
    let refusing = reqwest::redirect::Policy::custom(|attempt| {
        let target = attempt.url().to_string();
        attempt.error(crate::error::NabError::InvalidUrl(format!(
            "URL has no host: {target}"
        )))
    });
    let client = crate::tls::reqwest_builder(crate::tls::Alpn::Http1And2)
        .redirect(refusing)
        .build()
        .expect("a client");
    let failure = client
        .get(format!("http://127.0.0.1:{port}/start"))
        .send()
        .await
        .expect_err("the redirect is refused");
    assert_cleaned(
        &anyhow::Error::new(failure).context("Failed to fetch Google export URL"),
        &["SECRETREDIR"],
        "Failed to fetch Google export URL",
    );
}
