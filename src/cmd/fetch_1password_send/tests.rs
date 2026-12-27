// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Tests of the saved-login send (MIK-11489, second step). The pure ones come
//! first; the flow tests run against a local TLS origin that the test client
//! trusts through a throwaway CA, so the real checked chain is used.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};

use super::*;

fn login() -> Login {
    Login {
        username: "ada".to_owned(),
        password: "pw-hunter2-11489".to_owned(),
    }
}

fn basic_of(login: &Login) -> String {
    base64::Engine::encode(
        &base64::engine::general_purpose::STANDARD,
        format!("{}:{}", login.username, login.password),
    )
}

fn header(value: &str) -> (String, String) {
    ("WWW-Authenticate".to_owned(), value.to_owned())
}

// ── the challenge parser ─────────────────────────────────────────────────────

#[test]
fn a_basic_challenge_is_found_in_any_spelling_and_position() {
    let yes = [
        vec![header(r#"Basic realm="x""#)],
        vec![header("basic REALM=x")],
        vec![header("Basic")],
        vec![
            header(r#"Digest realm="a", nonce="n""#),
            header("Basic realm=\"b\""),
        ],
        vec![header(r#"Digest realm="a", Basic realm="b""#)],
        // A quoted comma does not split a challenge, so the real Basic after it
        // is still found.
        vec![header(r#"Digest realm="a,b", Basic realm="c""#)],
        vec![("www-authenticate".to_owned(), "Basic realm=y".to_owned())],
    ];
    for headers in yes {
        assert!(offers_basic(&headers), "{headers:?}");
    }
}

#[test]
fn another_scheme_or_a_lookalike_is_not_a_basic_challenge() {
    let no = [
        vec![],
        vec![header("Negotiate")],
        vec![header(r#"Bearer realm="Basic realm""#)],
        vec![header(r#"Digest realm="Basic", nonce="x""#)],
        // Quoted commas with challenge-like text, an escaped quote, and a
        // parameter that is merely named Basic.
        vec![header(r#"Bearer error_description="a, Basic realm=x""#)],
        vec![header(r#"Bearer realm="a\", Basic realm=b""#)],
        vec![header("Bearer Basic=x")],
        // A parameter named Basic with spaces before the equals sign.
        vec![header(r#"Bearer realm="a", Basic = x"#)],
        vec![header("Bearer error=x, basic\t=y")],
        vec![header("Basicfoo realm=x")],
        vec![("Content-Type".to_owned(), "Basic".to_owned())],
    ];
    for headers in no {
        assert!(!offers_basic(&headers), "{headers:?}");
    }
}

// ── the token and the redaction ──────────────────────────────────────────────

#[test]
fn the_basic_token_is_the_base64_of_username_colon_password() {
    let login = login();
    assert_eq!(*login.basic_token(), basic_of(&login));
}

#[test]
fn every_occurrence_of_the_password_and_the_basic_token_is_replaced() {
    let login = login();
    let token = basic_of(&login);
    let page = format!(
        "<p>sent {pw} and {pw} again; Basic {token} then {token}; done</p>",
        pw = login.password
    );
    let out = String::from_utf8(redact(page.as_bytes(), &login)).unwrap();
    assert_eq!(
        out,
        format!("<p>sent {MARKER} and {MARKER} again; Basic {MARKER} then {MARKER}; done</p>")
    );
}

#[test]
fn a_body_without_the_secrets_is_returned_unchanged() {
    let login = login();
    let page = b"<p>nothing to hide, user ada</p>";
    assert_eq!(redact(page, &login), page.to_vec());
}

// ── a local TLS origin the test client trusts ────────────────────────────────

/// A running origin: its address and the head of every request it received.
struct Origin {
    addr: SocketAddr,
    seen: Arc<Mutex<Vec<String>>>,
}

impl Origin {
    fn url(&self, path: &str) -> String {
        format!("https://{}:{}{path}", self.addr.ip(), self.addr.port())
    }

    fn heads(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }

    /// Every `Authorization` field of each request, one list per request (an
    /// empty list when a request carried none).
    fn authorizations(&self) -> Vec<Vec<String>> {
        self.heads()
            .iter()
            .map(|head| {
                head.lines()
                    .filter(|line| line.to_ascii_lowercase().starts_with("authorization:"))
                    .map(|line| line.split_once(':').unwrap().1.trim().to_owned())
                    .collect()
            })
            .collect()
    }

    /// The request line of each request, e.g. `GET /a HTTP/1.1`.
    fn request_lines(&self) -> Vec<String> {
        self.heads()
            .iter()
            .map(|head| head.lines().next().unwrap_or_default().to_owned())
            .collect()
    }

    /// No request carried an `Authorization` field.
    fn saw_no_login(&self) -> bool {
        self.authorizations().iter().all(Vec::is_empty)
    }
}

/// The throwaway CA of a test, and its certificate as DER.
struct Trust {
    issuer: rcgen::Issuer<'static, rcgen::KeyPair>,
    root_der: Vec<u8>,
}

fn trust() -> Trust {
    use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair};
    let key = KeyPair::generate().unwrap();
    let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params
        .distinguished_name
        .push(DnType::CommonName, "nab login send test CA");
    let cert = params.self_signed(&key).unwrap();
    Trust {
        root_der: cert.der().to_vec(),
        issuer: Issuer::new(params, key),
    }
}

/// The machine's own private network address. The checked request chain never
/// allows a loopback address, whatever the policy says, so the test origin
/// listens on this one instead (the policy of these tests allows private
/// ranges). Found without sending a packet: a UDP socket "connected" to a
/// documentation address only asks the routing table which address it would use.
fn lan_ip() -> Ipv4Addr {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
    socket.connect("192.0.2.1:9").unwrap();
    match socket.local_addr().unwrap().ip() {
        IpAddr::V4(ip) if ip.is_private() => ip,
        other => panic!("these tests need a private network address on this machine, got {other}"),
    }
}

/// Start an origin on the private network address. `answer` gets the request
/// head and returns the whole response text.
async fn serve(trust: &Trust, answer: impl Fn(&str) -> String + Send + Sync + 'static) -> Origin {
    use rcgen::{CertificateParams, KeyPair, SanType};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let ip = lan_ip();
    let key = KeyPair::generate().unwrap();
    let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
    params.subject_alt_names = vec![SanType::IpAddress(IpAddr::V4(ip))];
    let leaf = params.signed_by(&key, &trust.issuer).unwrap();
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![leaf.der().clone()],
            rustls::pki_types::PrivateKeyDer::try_from(key.serialize_der()).unwrap(),
        )
        .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = tokio::net::TcpListener::bind((ip, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&seen);
    let answer = Arc::new(answer);
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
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
    Origin { addr, seen }
}

/// An HTTP/1.1 response text with `Connection: close`.
fn reply(status: &str, extra: &[&str], body: &str) -> String {
    let mut head = format!("HTTP/1.1 {status}\r\nContent-Type: text/html\r\n");
    for line in extra {
        head.push_str(line);
        head.push_str("\r\n");
    }
    format!(
        "{head}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

/// A client that trusts the test CA, with the no-redirect twin the chain needs.
// The shipped client builders carry a browser fingerprint this test has no use
// for; the origin here is a local one that only needs the test CA trusted.
#[allow(clippy::disallowed_methods)]
fn client_trusting(trust: &Trust) -> AcceleratedClient {
    let root = reqwest::Certificate::from_der(&trust.root_der).unwrap();
    let build = |redirects: bool| {
        let builder = reqwest::Client::builder()
            .add_root_certificate(root.clone())
            .no_proxy()
            .timeout(std::time::Duration::from_secs(20))
            .http1_only();
        let builder = if redirects {
            builder
        } else {
            builder.redirect(reqwest::redirect::Policy::none())
        };
        builder.build().unwrap()
    };
    AcceleratedClient::from_clients(build(true), build(false)).unwrap()
}

fn loopback_policy() -> nab::SsrfPolicy {
    nab::SsrfPolicy::deny_all().with_allow_private(true)
}

fn has_authorization(head: &str, expected: &str) -> bool {
    head.lines()
        .any(|line| line.eq_ignore_ascii_case(&format!("Authorization: {expected}")))
}

const CHALLENGE: &str = r#"WWW-Authenticate: Basic realm="saved""#;

/// An origin that asks for Basic until it is given the login, then answers 200
/// with `welcome`.
async fn basic_gate(trust: &Trust, login: &Login) -> Origin {
    let expected = format!("Basic {}", basic_of(login));
    serve(trust, move |head| {
        if has_authorization(head, &expected) {
            reply("200 OK", &[], "welcome")
        } else {
            reply("401 Unauthorized", &[CHALLENGE], "log in")
        }
    })
    .await
}

async fn run(trust: &Trust, url: &str, login: &Login) -> Result<SafeFetchResponse> {
    let client = client_trusting(trust);
    let policy = loopback_policy();
    let fetch = fetch_with_login(&client, url, &policy, login);
    tokio::time::timeout(std::time::Duration::from_secs(30), fetch)
        .await
        .expect("the fetch did not finish in 30 s")
}

/// The one Authorization value the saved login produces.
fn basic_value(login: &Login) -> Vec<String> {
    vec![format!("Basic {}", basic_of(login))]
}

// ── the flow ─────────────────────────────────────────────────────────────────

#[tokio::test]
async fn the_login_goes_on_one_repeat_after_the_basic_challenge_and_not_before() {
    let (trust, login) = (trust(), login());
    let origin = basic_gate(&trust, &login).await;
    let response = run(&trust, &origin.url("/page"), &login).await.unwrap();
    assert_eq!(response.status.as_u16(), 200);
    assert_eq!(String::from_utf8_lossy(&response.body), "welcome");
    assert_eq!(
        origin.authorizations(),
        [Vec::<String>::new(), basic_value(&login)]
    );
    assert_eq!(
        origin.request_lines()[0],
        origin.request_lines()[1],
        "the repeat is the same request"
    );
}

#[tokio::test]
async fn a_site_that_never_challenges_never_sees_the_login() {
    let (trust, login) = (trust(), login());
    let origin = serve(&trust, |_| reply("200 OK", &[], "open")).await;
    let response = run(&trust, &origin.url("/"), &login).await.unwrap();
    assert_eq!(response.status.as_u16(), 200);
    assert_eq!(origin.authorizations(), [Vec::<String>::new()]);
}

#[tokio::test]
async fn a_401_without_a_challenge_or_a_basic_challenge_on_another_status_gets_no_login() {
    for (status, extra) in [
        ("401 Unauthorized", None),
        ("407 Proxy Authentication Required", Some(CHALLENGE)),
        ("403 Forbidden", Some(CHALLENGE)),
    ] {
        let (trust, login) = (trust(), login());
        let origin = serve(&trust, move |_| reply(status, extra.as_slice(), "no")).await;
        let _ = run(&trust, &origin.url("/"), &login).await;
        assert_eq!(origin.authorizations(), [Vec::<String>::new()], "{status}");
    }
}

#[tokio::test]
async fn a_second_401_ends_the_fetch_after_the_bare_request_and_one_repeat() {
    let (trust, login) = (trust(), login());
    // The repeat is refused with a fresh challenge, then with a bare 401.
    for second in [
        reply("401 Unauthorized", &[CHALLENGE], "no"),
        reply("401 Unauthorized", &[], "no"),
    ] {
        let origin = serve(&trust, {
            let expected = format!("Basic {}", basic_of(&login));
            move |head| {
                if has_authorization(head, &expected) {
                    second.clone()
                } else {
                    reply("401 Unauthorized", &[CHALLENGE], "log in")
                }
            }
        })
        .await;
        let error = run(&trust, &origin.url("/"), &login).await.unwrap_err();
        assert!(
            error.to_string().contains("refused the saved login"),
            "{error}"
        );
        assert_eq!(
            origin.authorizations(),
            [Vec::<String>::new(), basic_value(&login)]
        );
    }
}

#[tokio::test]
async fn another_scheme_gets_no_login_and_a_plain_message() {
    for scheme in [
        "Digest realm=\"d\", nonce=\"n\"",
        "Negotiate",
        "Bearer realm=\"b\"",
    ] {
        let (trust, login) = (trust(), login());
        let line = format!("WWW-Authenticate: {scheme}");
        let origin = serve(&trust, move |_| {
            reply("401 Unauthorized", &[line.as_str()], "no")
        })
        .await;
        let error = run(&trust, &origin.url("/"), &login).await.unwrap_err();
        assert!(error.to_string().contains("Basic"), "{scheme}: {error}");
        assert_eq!(origin.authorizations(), [Vec::<String>::new()], "{scheme}");
    }
}

/// The client the chain uses here is built with `from_clients`, which does not
/// follow a redirect that leaves the origin: the answer is the redirect itself.
/// So the destination of such a redirect is never reached, and these two tests
/// pin what that means for the login: no repeat is made after the redirect, and
/// nothing is ever sent to the other origin. That the chain drops caller
/// headers when it does follow a cross-origin redirect is tested in the
/// library (`a_cross_origin_redirect_drops_every_caller_header`).
#[tokio::test]
async fn a_challenge_behind_a_redirect_to_another_origin_gets_no_login() {
    let (trust, login) = (trust(), login());
    let elsewhere = serve(&trust, |_| reply("401 Unauthorized", &[CHALLENGE], "no")).await;
    let target = format!("Location: {}", elsewhere.url("/there"));
    let origin = serve(&trust, move |_| reply("302 Found", &[target.as_str()], "")).await;
    let response = run(&trust, &origin.url("/start"), &login).await.unwrap();
    assert_eq!(response.status.as_u16(), 302);
    assert_eq!(origin.authorizations(), [Vec::<String>::new()]);
    assert!(elsewhere.heads().is_empty(), "{:?}", elsewhere.heads());
}

#[tokio::test]
async fn a_redirect_off_the_origin_on_the_repeat_sends_the_login_nowhere_else() {
    let (trust, login) = (trust(), login());
    let elsewhere = serve(&trust, |_| reply("200 OK", &[], "other site")).await;
    let target = format!("Location: {}", elsewhere.url("/there"));
    let expected = format!("Basic {}", basic_of(&login));
    let origin = serve(&trust, move |head| {
        if has_authorization(head, &expected) {
            reply("302 Found", &[target.as_str()], "")
        } else {
            reply("401 Unauthorized", &[CHALLENGE], "log in")
        }
    })
    .await;
    let response = run(&trust, &origin.url("/start"), &login).await.unwrap();
    assert_eq!(response.status.as_u16(), 302);
    assert_eq!(
        origin.authorizations(),
        [Vec::<String>::new(), basic_value(&login)]
    );
    assert!(elsewhere.saw_no_login());
    assert!(elsewhere.heads().is_empty(), "{:?}", elsewhere.heads());
}

#[tokio::test]
async fn a_redirect_inside_the_origin_is_repeated_from_the_start_with_the_login_on_both_hops() {
    let (trust, login) = (trust(), login());
    let expected = format!("Basic {}", basic_of(&login));
    let origin = serve(&trust, move |head| {
        let first = head.lines().next().unwrap_or_default();
        if first.starts_with("GET /a ") {
            reply("302 Found", &["Location: /b"], "")
        } else if has_authorization(head, &expected) {
            reply("200 OK", &[], "welcome")
        } else {
            reply("401 Unauthorized", &[CHALLENGE], "log in")
        }
    })
    .await;
    let response = run(&trust, &origin.url("/a"), &login).await.unwrap();
    assert_eq!(response.status.as_u16(), 200);
    let paths: Vec<String> = origin
        .request_lines()
        .iter()
        .map(|line| line.split(' ').nth(1).unwrap_or_default().to_owned())
        .collect();
    assert_eq!(paths, ["/a", "/b", "/a", "/b"]);
    assert_eq!(
        origin.authorizations(),
        [
            Vec::<String>::new(),
            Vec::<String>::new(),
            basic_value(&login),
            basic_value(&login)
        ]
    );
}

#[tokio::test]
async fn an_echo_of_the_password_or_the_token_in_the_page_is_replaced() {
    let (trust, login) = (trust(), login());
    let expected = format!("Basic {}", basic_of(&login));
    let password = login.password.clone();
    let origin = serve(&trust, move |head| {
        if has_authorization(head, &expected) {
            reply(
                "200 OK",
                &[],
                &format!("you sent {expected} for {password}"),
            )
        } else {
            reply("401 Unauthorized", &[CHALLENGE], "log in")
        }
    })
    .await;
    let response = run(&trust, &origin.url("/"), &login).await.unwrap();
    let page = String::from_utf8_lossy(&response.body).into_owned();
    assert!(!page.contains(&login.password), "{page}");
    assert!(!page.contains(&basic_of(&login)), "{page}");
    assert!(page.contains(MARKER), "{page}");
}

/// An answer of another content type than the helper's HTML.
fn reply_typed(content_type: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

#[tokio::test]
async fn a_binary_answer_that_repeats_the_login_is_refused_and_never_altered() {
    let (trust, login) = (trust(), login());
    let expected = format!("Basic {}", basic_of(&login));
    let password = login.password.clone();
    let origin = serve(&trust, move |head| {
        if has_authorization(head, &expected) {
            reply_typed("application/octet-stream", &format!("MZ..{password}..PK"))
        } else {
            reply("401 Unauthorized", &[CHALLENGE], "log in")
        }
    })
    .await;
    let error = run(&trust, &origin.url("/file"), &login).await.unwrap_err();
    let text = error.to_string();
    assert!(text.contains("repeats the saved login"), "{text}");
    assert!(!text.contains(&login.password), "{text}");
}

/// The password written as decimal character references, which the page
/// converter turns back into the password.
fn spelled_as_references(text: &str) -> String {
    use std::fmt::Write as _;
    text.chars().fold(String::new(), |mut out, c| {
        let _ = write!(out, "&#{};", c as u32);
        out
    })
}

#[test]
fn a_page_that_spells_the_login_in_character_references_is_refused_after_conversion() {
    let login = login();
    let spelled = spelled_as_references(&login.password);
    let html = format!(
        "<html><head><title>{spelled}</title></head><body><h1>Hello</h1><p>sent {spelled}</p></body></html>"
    );
    // The raw bytes never show the password, so the byte screen lets them by.
    assert!(!html.contains(&login.password));
    let converted = nab::content::ContentRouter::with_html_options(
        nab::content::html::HtmlConversionOptions::default(),
    )
    .convert_with_url(html.as_bytes(), "text/html", Some("https://example.test/"))
    .unwrap();
    assert!(
        converted.markdown.contains(&login.password),
        "the converter must decode the references: {}",
        converted.markdown
    );
    let error = refuse_if_repeated(&login, &[converted.markdown.as_str()]).unwrap_err();
    let text = error.to_string();
    assert!(text.contains("repeats the saved login"), "{text}");
    assert!(!text.contains(&login.password), "{text}");
    // The title is derived text as well.
    let title = scraper::Html::parse_document(&html)
        .select(&scraper::Selector::parse("title").unwrap())
        .next()
        .map(|el| el.text().collect::<String>())
        .unwrap();
    assert!(refuse_if_repeated(&login, &[title.as_str()]).is_err());
    // A page that does not repeat it passes.
    assert!(refuse_if_repeated(&login, &["# Hello", "title"]).is_ok());
}

#[tokio::test]
async fn a_binary_answer_without_the_login_is_delivered_unchanged() {
    let (trust, login) = (trust(), login());
    let expected = format!("Basic {}", basic_of(&login));
    let origin = serve(&trust, move |head| {
        if has_authorization(head, &expected) {
            reply_typed("application/octet-stream", "MZ..plain..PK")
        } else {
            reply("401 Unauthorized", &[CHALLENGE], "log in")
        }
    })
    .await;
    let response = run(&trust, &origin.url("/file"), &login).await.unwrap();
    assert_eq!(&response.body[..], b"MZ..plain..PK");
}

/// Like [`run`], but with the delivery as well.
async fn run_sent(
    trust: &Trust,
    url: &str,
    login: &Login,
) -> Result<(SafeFetchResponse, Delivery)> {
    let client = client_trusting(trust);
    let policy = loopback_policy();
    let fetch = fetch_with_login_sent(&client, url, &policy, login);
    tokio::time::timeout(std::time::Duration::from_secs(30), fetch)
        .await
        .expect("no answer in 30 s")
}

#[tokio::test]
async fn a_response_header_that_repeats_the_login_is_refused() {
    let (trust, login) = (trust(), login());
    for echoed in [login.password.clone(), basic_of(&login)] {
        let want = format!("Basic {}", basic_of(&login));
        let header = format!("X-Echo: {echoed}");
        let origin = serve(&trust, move |head| {
            answer_after_login(head, &want, reply("200 OK", &[header.as_str()], "welcome"))
        })
        .await;
        let error = run(&trust, &origin.url("/"), &login).await.unwrap_err();
        assert!(error.to_string().contains("repeats the saved"), "{error}");
        assert!(!error.to_string().contains(&login.password));
    }
}

#[tokio::test]
async fn an_echo_in_a_single_byte_ascii_superset_charset_is_replaced_not_refused() {
    let (trust, login) = (trust(), login());
    for charset in ["windows-1252", "iso-8859-1"] {
        let want = format!("Basic {}", basic_of(&login));
        let page = reply_typed(
            &format!("text/html; charset={charset}"),
            &format!("you sent {}", login.password),
        );
        let origin = serve(&trust, move |head| {
            answer_after_login(head, &want, page.clone())
        })
        .await;
        let response = run(&trust, &origin.url("/"), &login).await.unwrap();
        let shown = String::from_utf8_lossy(&response.body).into_owned();
        assert!(!shown.contains(&login.password), "{charset}: {shown}");
        assert!(shown.contains(MARKER), "{charset}: {shown}");
    }
}

#[tokio::test]
async fn a_bare_401_says_the_login_was_not_sent_and_why() {
    let (trust, login) = (trust(), login());
    let origin = serve(&trust, |_| reply("401 Unauthorized", &[], "no")).await;
    let (response, delivery) = run_sent(&trust, &origin.url("/"), &login).await.unwrap();
    assert_eq!(response.status.as_u16(), 401);
    let Delivery::NotSentBecause(why) = delivery else {
        panic!("a reason was expected, got {delivery:?}");
    };
    assert!(why.contains("401"), "{why}");
}

#[tokio::test]
async fn a_non_ascii_login_echoed_under_windows_1252_is_refused_not_replaced() {
    // The edge of the single-byte charsets: a UTF-8 spelling of this password is
    // other characters there, so a byte replacement is not attempted.
    let trust = trust();
    let login = Login {
        username: "ada".to_owned(),
        password: "p\u{e4}-hunter2-11489".to_owned(),
    };
    let want = format!("Basic {}", basic_of(&login));
    let page = reply_typed(
        "text/html; charset=windows-1252",
        &format!("you sent {}", login.password),
    );
    let origin = serve(&trust, move |head| {
        answer_after_login(head, &want, page.clone())
    })
    .await;
    let error = run(&trust, &origin.url("/"), &login).await.unwrap_err();
    assert!(error.to_string().contains("repeats the saved"), "{error}");
}

/// `ok` once the request carries `want`, a Basic challenge before that.
fn answer_after_login(head: &str, want: &str, ok: String) -> String {
    if has_authorization(head, want) {
        ok
    } else {
        reply("401 Unauthorized", &[CHALLENGE], "log in")
    }
}
