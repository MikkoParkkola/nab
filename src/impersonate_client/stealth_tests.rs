// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Tests of the `--stealth` route's host guard and redirect text (MIK-6365).

use super::*;

fn list(entries: &[&str]) -> Vec<String> {
    entries.iter().map(|entry| (*entry).to_owned()).collect()
}

/// An address for the calls that are refused before any connection: the
/// public function needs one, and a refusal never uses it.
fn any_address() -> std::net::SocketAddr {
    std::net::SocketAddr::from(([192, 0, 2, 1], 443))
}

#[test]
fn a_host_matches_an_entry_exactly_or_below_it_and_nothing_else() {
    let allowed = list(&["example.com", "docs.partner.test"]);
    for host in [
        "example.com",
        "EXAMPLE.com",
        "www.example.com",
        "a.b.example.com",
        "example.com.",
        "docs.partner.test",
        "x.docs.partner.test",
    ] {
        assert!(host_listed(&allowed, host), "{host} should match");
    }
    for host in [
        "evil-example.com",
        "xexample.com",
        "example.com.evil.test",
        "partner.test",
        "example.org",
        "",
    ] {
        assert!(!host_listed(&allowed, host), "{host} must not match");
    }
}

#[test]
fn an_empty_list_matches_nothing_not_even_the_built_in_domain() {
    assert!(!host_listed(&[], "www.linkedin.com"));
    assert!(!host_listed(&[], "example.com"));
}

#[test]
fn an_entry_without_a_dot_matches_nothing_so_a_typo_cannot_list_a_whole_suffix() {
    for entry in ["com", "test", "localhost", "COM."] {
        let allowed = list(&[entry]);
        for host in ["example.com", "a.b.test", "localhost", "com", "test"] {
            assert!(!host_listed(&allowed, host), "{entry} listed {host}");
        }
    }
    // A dotted entry still works beside a refused one.
    assert!(host_listed(
        &list(&["com", "example.com"]),
        "www.example.com"
    ));
}

#[test]
fn the_guard_refuses_everything_the_list_does_not_hold() {
    let allowed = list(&["example.com"]);
    let refused = [
        (
            "https://www.linkedin.com/in/x",
            "not on NAB_STEALTH_ALLOWLIST",
        ),
        ("https://other.test/", "not on NAB_STEALTH_ALLOWLIST"),
        ("http://example.com/", "not https"),
        ("https://ada:secret@example.com/", "user info"),
        ("not a url", "not a URL"),
    ];
    for (url, reason) in refused {
        let message = stealth_refusal(&allowed, url).unwrap_or_default();
        assert!(
            message.starts_with("--stealth: refused,"),
            "{url}: {message}"
        );
        assert!(message.contains(reason), "{url}: {message}");
        assert!(!message.contains("secret"), "{message}");
    }
    assert_eq!(
        stealth_refusal(&allowed, "https://www.example.com/a?b=c"),
        None
    );
}

#[test]
fn with_an_empty_list_the_guard_refuses_linkedin_too() {
    let message = stealth_refusal(&[], "https://www.linkedin.com/in/x").unwrap_or_default();
    assert!(
        message.contains("not on NAB_STEALTH_ALLOWLIST"),
        "{message}"
    );
}

#[tokio::test]
async fn the_stealth_route_refuses_before_any_connection() {
    // None of these hosts can be reached from a test: the refusal is the guard's.
    for url in [
        "https://www.linkedin.com/in/x",
        "https://unlisted.test/",
        "http://listed.test/",
        "https://user:pw@listed.test/",
    ] {
        let error = request_impersonated_for(&list(&["listed.test"]), url, None, any_address())
            .await
            .err()
            .expect("must refuse");
        let text = error.to_string();
        assert!(text.starts_with("--stealth: refused,"), "{url}: {text}");
        assert!(!text.contains("pw"), "{text}");
    }
}

#[test]
fn a_redirect_is_named_by_status_scheme_and_host_only() {
    let text = stealth_redirect_text(
        StatusCode::FOUND,
        "https://ada:secret@other.example:8443/private/path?token=abc#frag",
    );
    assert!(text.contains("302"), "{text}");
    assert!(text.contains("https://other.example:8443"), "{text}");
    for leaked in ["secret", "ada", "/private", "token", "frag"] {
        assert!(!text.contains(leaked), "{leaked} in {text}");
    }
    // The text tells what to do next.
    assert!(text.contains("NAB_STEALTH_ALLOWLIST"), "{text}");
}

#[test]
fn the_body_cap_error_of_the_hand_off_names_the_origin_only() {
    let cap = crate::ssrf::DEFAULT_MAX_BODY_SIZE;
    let error = within_body_cap(cap + 1, "https://x.example/signed/path?sig=abc123").unwrap_err();
    let text = error.to_string();
    assert!(text.contains("https://x.example"), "{text}");
    for leaked in ["signed", "sig=", "abc123"] {
        assert!(!text.contains(leaked), "{leaked} in {text}");
    }
}

#[test]
fn the_existing_route_keeps_its_built_in_guard_and_its_message() {
    assert!(needs_impersonation("https://www.linkedin.com/in/someuser"));
    assert!(!needs_impersonation("https://listed.test/"));
}

#[test]
fn an_operator_who_lists_linkedin_gets_it_and_a_list_without_it_does_not() {
    assert_eq!(
        stealth_refusal(&list(&["linkedin.com"]), "https://www.linkedin.com/in/x"),
        None
    );
    assert!(stealth_refusal(&list(&["partner.test"]), "https://www.linkedin.com/in/x").is_some());
}

// ── the send, against a local TLS origin the test trusts ─────────────────────

/// A local origin: its address, how many connections it accepted and the head
/// of each request it read.
struct Origin {
    port: u16,
    accepted: Arc<std::sync::atomic::AtomicUsize>,
    heads: Arc<Mutex<Vec<String>>>,
}

impl Origin {
    fn url(&self, path: &str) -> String {
        format!("https://127.0.0.1:{}{path}", self.port)
    }
}

/// A throwaway CA and a loopback origin whose certificate it signed. `answer`
/// gets the request head and returns the whole reply. The store is the CA as
/// the impersonating client wants it.
async fn origin(
    answer: impl Fn(&str) -> String + Send + Sync + 'static,
) -> (Origin, rquest::tls::trust::CertStore) {
    use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair, SanType};
    use std::net::{IpAddr, Ipv4Addr};
    use std::sync::atomic::Ordering;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let ca_key = KeyPair::generate().unwrap();
    let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params
        .distinguished_name
        .push(DnType::CommonName, "nab stealth test CA");
    let ca_cert = ca_params.self_signed(&ca_key).unwrap();
    let store = rquest::tls::trust::CertStore::from_der_certs(&[ca_cert.der().clone()]).unwrap();
    let issuer = Issuer::new(ca_params, ca_key);

    let leaf_key = KeyPair::generate().unwrap();
    let mut leaf = CertificateParams::new(Vec::<String>::new()).unwrap();
    leaf.subject_alt_names = vec![
        SanType::IpAddress(IpAddr::V4(Ipv4Addr::LOCALHOST)),
        SanType::DnsName("pinned.test".try_into().unwrap()),
    ];
    let leaf_cert = leaf.signed_by(&leaf_key, &issuer).unwrap();
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![leaf_cert.der().clone()],
            rustls::pki_types::PrivateKeyDer::try_from(leaf_key.serialize_der()).unwrap(),
        )
        .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let heads = Arc::new(Mutex::new(Vec::new()));
    let (count, log, answer) = (Arc::clone(&accepted), Arc::clone(&heads), Arc::new(answer));
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            count.fetch_add(1, Ordering::SeqCst);
            let (acceptor, log, answer) = (acceptor.clone(), Arc::clone(&log), Arc::clone(&answer));
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(stream).await else {
                    return;
                };
                let mut head = Vec::new();
                let mut chunk = [0u8; 1024];
                while !head.windows(4).any(|window| window == b"\r\n\r\n") {
                    match tls.read(&mut chunk).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => head.extend_from_slice(&chunk[..n]),
                    }
                }
                let head = String::from_utf8_lossy(&head).into_owned();
                log.lock().unwrap().push(head.clone());
                let _ = tls.write_all(answer(&head).as_bytes()).await;
                let _ = tls.shutdown().await;
            });
        }
    });
    (
        Origin {
            port,
            accepted,
            heads,
        },
        store,
    )
}

fn reply(status: &str, extra: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

#[tokio::test]
async fn the_send_makes_one_browser_get_with_the_cookies_and_returns_the_page() {
    let (site, store) = origin(|_| reply("200 OK", "", "hello")).await;
    let page = stealth_get(store, &site.url("/page"), Some("sid=1"), None)
        .await
        .unwrap();
    assert_eq!(page.status.as_u16(), 200);
    assert_eq!(page.body, "hello");
    let heads = site.heads.lock().unwrap().clone();
    assert_eq!(heads.len(), 1, "{heads:?}");
    let head = heads[0].to_ascii_lowercase();
    assert!(head.starts_with("get /page "), "{head}");
    assert!(head.contains("cookie: sid=1"), "{head}");
    assert!(
        head.contains("chrome"),
        "the emulated browser's headers: {head}"
    );
}

#[tokio::test]
async fn a_redirect_is_the_answer_and_nothing_is_sent_to_its_target() {
    let (target, _) = origin(|_| reply("200 OK", "", "elsewhere")).await;
    let to = format!("Location: {}\r\n", target.url("/secret/path?token=abc"));
    let (site, store) = origin(move |_| reply("302 Found", &to, "")).await;
    let error = stealth_get(store, &site.url("/start"), None, None)
        .await
        .err()
        .expect("a redirect is an error here");
    let text = error.to_string();
    assert!(text.contains("302"), "{text}");
    assert!(
        text.contains(&format!("https://127.0.0.1:{}", target.port)),
        "{text}"
    );
    for leaked in ["secret", "token", "abc"] {
        assert!(!text.contains(leaked), "{leaked} in {text}");
    }
    assert_eq!(site.heads.lock().unwrap().len(), 1);
    assert_eq!(target.accepted.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_redirect_inside_the_same_origin_is_not_followed_either() {
    let (site, store) = origin(|_| reply("301 Moved Permanently", "Location: /next\r\n", "")).await;
    let error = stealth_get(store, &site.url("/start"), None, None)
        .await
        .err()
        .expect("a redirect is an error here");
    assert!(error.to_string().contains("301"), "{error}");
    assert_eq!(site.heads.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn every_3xx_is_the_answer_not_only_the_five_that_redirect() {
    // 300 Multiple Choices has no useful target; the status alone is reported.
    let (site, store) = origin(|_| reply("300 Multiple Choices", "", "pick one")).await;
    let error = stealth_get(store, &site.url("/"), None, None)
        .await
        .err()
        .expect("a 3xx is an error here");
    assert!(error.to_string().contains("300"), "{error}");
    // No Location: the status alone, and no advice to run it again.
    assert!(!error.to_string().contains("run it again"), "{error}");
}

#[tokio::test]
async fn the_connection_goes_to_the_address_the_policy_approved() {
    // The name does not resolve anywhere: only the pinned address can answer,
    // and the certificate is still checked for the name.
    let (site, store) = origin(|_| reply("200 OK", "", "pinned")).await;
    let address = std::net::SocketAddr::from(([127, 0, 0, 1], site.port));
    let url = format!("https://pinned.test:{}/", site.port);
    let page = stealth_get(store, &url, None, Some(address)).await.unwrap();
    assert_eq!(page.body, "pinned");
}

#[tokio::test]
async fn a_pinned_address_with_a_certificate_for_another_name_fails_the_request() {
    // The CA is trusted and the origin answers, but its certificate names
    // pinned.test, not other.test: pinning must not switch the name check off.
    let (site, store) = origin(|_| reply("200 OK", "", "must not be used")).await;
    let address = std::net::SocketAddr::from(([127, 0, 0, 1], site.port));
    let url = format!("https://other.test:{}/", site.port);
    let result = stealth_get(store, &url, None, Some(address)).await;
    assert!(result.is_err(), "a wrong-name certificate was accepted");
    assert!(
        site.heads.lock().unwrap().is_empty(),
        "a request was sent over the failed handshake"
    );
}

#[tokio::test]
async fn a_refused_url_never_opens_a_connection() {
    let (site, _store) = origin(|_| reply("200 OK", "", "hello")).await;
    // The origin is real and listening, and it is the pinned address: a refusal
    // that came after a connection attempt would show in the count below.
    let listener = std::net::SocketAddr::from(([127, 0, 0, 1], site.port));
    let error = request_impersonated_for(&list(&["listed.test"]), &site.url("/"), None, listener)
        .await
        .err()
        .expect("must refuse");
    assert!(
        error.to_string().starts_with("--stealth: refused,"),
        "{error}"
    );
    assert_eq!(site.accepted.load(std::sync::atomic::Ordering::SeqCst), 0);
}
