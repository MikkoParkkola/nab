//! The browser login on a real Chrome that nab controls (MIK-11224).
//!
//! The operator's decision: the login does not ship until its real script has
//! run against a real Chrome, on a real two-form page. These tests launch a
//! throwaway headless Chrome (`NAB_TEST_CHROME`), serve a two-form https page
//! of their own and drive `BrowserLogin::login` end to end. They are
//! `#[ignore]`d for a plain `cargo test`; the CI job `browser-chrome` runs
//! each by its exact name and fails when one did not run and pass.
//!
//! The page records what happens in it BEFORE the document is replaced by a
//! successful submission: its own capture-phase listeners send each click and
//! submit, with the decoy field's value at that moment, to the server as a GET
//! with `fetch(..., {keepalive: true})`, which survives the navigation. The
//! server log is the evidence; nothing is read from the page afterwards.

use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::AsyncWriteExt;

use super::{ChromeCerts, launch_test_chrome};
use crate::auth::Credential;
use crate::browser::{FormLookup, LoginPage, PASSWORD_SELECTORS};

/// One request the fixture server saw.
#[derive(Debug, Clone)]
pub(super) struct Seen {
    /// `METHOD /target`, the target with its query.
    pub line: String,
}

/// The two-form site: what it answers, and what it saw.
pub(super) struct TwoFormSite {
    pub ip: IpAddr,
    pub port: u16,
    /// The session cookie value the server hands out, and only after a
    /// submission it has validated.
    pub sid: String,
    pub seen: Arc<Mutex<Vec<Seen>>>,
}

/// The credential the login types, and the form it belongs to.
pub(super) const USERNAME: &str = "alice-real";
pub(super) const PASSWORD: &str = "p4ss-for-form-a";

/// Document order and ownership matter. The decoy form comes FIRST and holds
/// a field matching the production username selector, so a lookup over the
/// whole page finds it before form A's. Inside form A's element sits a second
/// decoy field (`trap`) that belongs to the decoy form through its `form`
/// attribute, so a lookup by DOM containment finds it; the real username sits
/// OUTSIDE form A's element and belongs to it through `form="a"`. A button
/// disabled through an ancestor fieldset comes before the enabled one. The
/// decoy has no password field.
const PAGE: &str = r#"<!doctype html>
<html><head><title>two forms</title></head><body>
<form id="decoy" method="post" action="/search">
  <input name="username" id="decoy-user" value="">
  <button id="decoy-go">Search</button>
</form>
<form id="a" method="post" action="/session-a">
  <input name="username" id="trap" form="decoy" value="">
  <input type="password" name="password" id="a-pass">
  <fieldset disabled><button id="a-dead">Disabled</button></fieldset>
  <button id="a-go">Sign in</button>
</form>
<input name="username" id="a-user" form="a">
<script>
const note = (kind, id) => {
  const q = new URLSearchParams({
    kind, id,
    decoy: document.getElementById('decoy-user').value
      + document.getElementById('trap').value,
  });
  fetch('/evidence?' + q, { keepalive: true });
};
document.addEventListener('click', (e) => {
  const button = e.target.closest('button');
  if (button) { note('click', button.id); }
}, true);
document.addEventListener('submit', (e) => note('submit', e.target.id), true);
</script>
</body></html>"#;

/// The address the fixture and the confined proxy can both reach: loopback
/// can never be allowlisted, so the test serves on the LAN address and admits
/// it through `NAB_SSRF_ALLOWLIST`, as the other Chrome tests do.
pub(super) fn lan_ip() -> IpAddr {
    let ip = std::net::UdpSocket::bind("0.0.0.0:0")
        .and_then(|sock| sock.connect("192.0.2.1:9").map(|()| sock))
        .and_then(|sock| sock.local_addr())
        .expect("a non-loopback interface")
        .ip();
    assert!(!ip.is_loopback(), "needs a non-loopback interface");
    ip
}

fn http(status: &str, extra: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\n{extra}Content-Type: text/html\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    )
}

/// The server's answer to one request, and whether the submission was valid.
fn answer(line: &str, body: &str, sid: &str) -> String {
    match line {
        // The page moves the password field into the decoy form as soon as the
        // username has been typed: the login form changes under the filler.
        l if l.starts_with("GET /login-shift") => {
            let script = "<script>document.getElementById('a-user')\
                .addEventListener('input', () => document.getElementById('a-pass')\
                .setAttribute('form', 'decoy'));</script></body>";
            http("200 OK", "", &PAGE.replace("</body>", script))
        }
        l if l.starts_with("GET /login") => http("200 OK", "", PAGE),
        l if l.starts_with("GET /home") => http("200 OK", "", "<p>home</p>"),
        l if l.starts_with("GET /evidence") => http("204 No Content", "", ""),
        "POST /session-a" => {
            let fields: Vec<(String, String)> = url::form_urlencoded::parse(body.as_bytes())
                .into_owned()
                .collect();
            let has = |name: &str, value: &str| fields.iter().any(|(k, v)| k == name && v == value);
            // The cookie is set only for a submission with the right action
            // and both credential values.
            if has("username", USERNAME) && has("password", PASSWORD) {
                let cookie = format!("Set-Cookie: sid={sid}; Path=/; Secure; HttpOnly\r\n");
                http("303 See Other", &format!("Location: /home\r\n{cookie}"), "")
            } else {
                http("400 Bad Request", "", "<p>wrong submission</p>")
            }
        }
        "POST /search" => http("200 OK", "", "<p>searched</p>"),
        _ => http("404 Not Found", "", ""),
    }
}

/// Serve the two-form page over https on `ip` (self-signed; the test Chrome
/// runs with `--ignore-certificate-errors`), one request per connection.
pub(super) async fn serve_two_forms(ip: IpAddr) -> TwoFormSite {
    let key = rcgen::KeyPair::generate().expect("key");
    let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).expect("params");
    params.subject_alt_names = vec![rcgen::SanType::IpAddress(ip)];
    let cert = params.self_signed(&key).expect("certificate");
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("tls versions")
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.der().clone()],
            rustls::pki_types::PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
        )
        .expect("server config");
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = tokio::net::TcpListener::bind((ip, 0)).await.expect("bind");
    let port = listener.local_addr().expect("address").port();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let sid = format!("{:x}{:x}", std::process::id(), nanos);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (seen_by_server, sid_by_server) = (Arc::clone(&seen), sid.clone());
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            let (seen, sid) = (Arc::clone(&seen_by_server), sid_by_server.clone());
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(tcp).await else {
                    return;
                };
                let (head, body) =
                    crate::tls::tests::read_request(&mut tls, Duration::from_secs(5)).await;
                let mut words = head.split_whitespace();
                let line = format!(
                    "{} {}",
                    words.next().unwrap_or_default(),
                    words.next().unwrap_or_default()
                );
                let reply = answer(&line, &body, &sid);
                seen.lock().unwrap().push(Seen { line });
                let _ = tls.write_all(reply.as_bytes()).await;
                let _ = tls.shutdown().await;
            });
        }
    });
    TwoFormSite {
        ip,
        port,
        sid,
        seen,
    }
}

impl TwoFormSite {
    pub(super) fn login_url(&self) -> String {
        format!("https://{}:{}/login", self.ip, self.port)
    }

    /// The page whose password field moves to the decoy form mid-login.
    pub(super) fn shifting_login_url(&self) -> String {
        format!("https://{}:{}/login-shift", self.ip, self.port)
    }

    pub(super) fn requests(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }
}

pub(super) fn credential() -> Credential {
    Credential {
        title: "two forms".to_owned(),
        username: Some(USERNAME.to_owned()),
        password: Some(PASSWORD.to_owned()),
        url: None,
        totp: None,
        has_totp: false,
        passkey_credential_id: None,
    }
}

/// Every evidence record the page sent, as `(kind, id, decoy_value)`.
fn evidence(requests: &[Seen]) -> Vec<(String, String, String)> {
    requests
        .iter()
        .filter_map(|seen| seen.line.strip_prefix("GET /evidence?"))
        .map(|query| {
            let get = |name: &str| {
                url::form_urlencoded::parse(query.as_bytes())
                    .find(|(k, _)| k == name)
                    .map(|(_, v)| v.into_owned())
                    .unwrap_or_default()
            };
            (get("kind"), get("id"), get("decoy"))
        })
        .collect()
}

/// The production script on a real Chrome, on a page of two forms: the
/// credential goes into form A and only form A is submitted, by a click on
/// A's typeless button, while the decoy form before it stays untouched.
///
/// Run by exact name, as the CI job does (see the job's step).
#[tokio::test]
#[ignore = "needs NAB_TEST_CHROME and a non-loopback interface; run by exact name"]
async fn real_chrome_two_form_login() {
    let ip = lan_ip();
    // SAFETY: set before the login starts; the job runs this test by itself
    // (--test-threads=1), so nothing else in the process reads the
    // environment during it.
    unsafe { std::env::set_var(crate::ssrf::ALLOWLIST_ENV, ip.to_string()) };
    let site = serve_two_forms(ip).await;
    let (child, _profile, browser) = launch_test_chrome(ChromeCerts::AcceptSelfSigned).await;
    let _chrome = ChromeProcess(Some(child));

    let outcome = tokio::time::timeout(
        Duration::from_secs(60),
        browser.login(&site.login_url(), Some(&credential())),
    )
    .await;
    drop(browser);
    let requests = site.requests();
    let cookies = outcome
        .expect("the login timed out")
        .unwrap_or_else(|e| panic!("the login failed: {e:#}\nrequests: {requests:#?}"));

    // The server hands out its session cookie only for a valid submission of
    // form A: getting it back proves the right form was submitted, with both
    // values.
    let sid = cookies.iter().find(|c| c.name == "sid");
    assert_eq!(sid.map(|c| c.value.as_str()), Some(site.sid.as_str()));

    // Exactly one POST, to form A's action; the decoy's action never.
    let posts: Vec<&str> = requests
        .iter()
        .map(|s| s.line.as_str())
        .filter(|l| l.starts_with("POST "))
        .collect();
    assert_eq!(posts, ["POST /session-a"], "{requests:#?}");

    // What the page saw, recorded before the navigation replaced it: one click,
    // on form A's button; one submit, of form A; the decoy field empty at
    // every moment.
    let records = evidence(&requests);
    let ids_of = |kind: &str| -> Vec<&str> {
        records
            .iter()
            .filter(|(k, ..)| k == kind)
            .map(|(_, id, _)| id.as_str())
            .collect()
    };
    assert_eq!(ids_of("click"), ["a-go"], "{records:?}");
    assert_eq!(ids_of("submit"), ["a"], "{records:?}");
    assert!(
        records.iter().all(|(_, _, decoy)| decoy.is_empty()),
        "the decoy form's field was filled: {records:?}"
    );
}

/// The production lookup on a real Chrome: a selector the page rejects reads
/// as "not found" and the next, valid selector is the one that is selected.
#[tokio::test]
#[ignore = "needs NAB_TEST_CHROME and a non-loopback interface; run by exact name"]
async fn real_chrome_selector_recovery() {
    let site = serve_two_forms(lan_ip()).await;
    let (child, _profile, browser) = launch_test_chrome(ChromeCerts::AcceptSelfSigned).await;
    let _chrome = ChromeProcess(Some(child));

    let page = browser
        .browser
        .new_page(site.login_url().as_str())
        .await
        .expect("open the page");
    page.wait_for_navigation().await.expect("the page loads");
    let origin = format!("https://{}:{}", site.ip, site.port);
    let live = crate::browser::LivePage::new(&page, origin);
    let found = live
        .find_first(&["button:has-text('x')", "#a-go"])
        .await
        .expect("a rejected selector does not end the lookup");
    let selected = live
        .call_selected("function() { return this.id; }", Vec::new())
        .await
        .expect("read the selected control");
    // The same recovery through the form-scoped lookup (the username of the
    // password field's form): the rejected selector is skipped, and the control
    // chosen is the one OWNED by form A (outside its element, `form="a"`), not
    // the decoy's field inside it.
    assert!(
        live.find_password(&PASSWORD_SELECTORS[..])
            .await
            .expect("look for the password field"),
        "the password field was not found"
    );
    let scoped = live
        .find_in_login_form(&["input:has-text('x')", "input[name='username']"])
        .await
        .expect("a rejected selector does not end the form-scoped lookup");
    let scoped_id = live
        .call_selected("function() { return this.id; }", Vec::new())
        .await
        .expect("read the form-scoped control");
    let _ = page.close().await;
    drop(browser);

    assert!(found, "the valid selector was not found after the bad one");
    assert!(
        scoped == FormLookup::Found,
        "no username owned by the password field's form: {scoped:?}"
    );
    assert_eq!(
        scoped_id.as_ref().and_then(serde_json::Value::as_str),
        Some("a-user")
    );
    assert_eq!(
        selected.as_ref().and_then(serde_json::Value::as_str),
        Some("a-go")
    );
}

/// The password field moves into the decoy form while the login is filling
/// (the page does it once the username has been typed). The filler keeps the
/// form it chose: the move is refused as an error, nothing is submitted, and
/// no button is clicked. A filler that looks the form up again would type the
/// password into the decoy form and click the decoy's button.
#[tokio::test]
#[ignore = "needs NAB_TEST_CHROME and a non-loopback interface; run by exact name"]
async fn real_chrome_form_changes_midway_is_refused() {
    let ip = lan_ip();
    // SAFETY: set before the login starts; the job runs this test by itself
    // (--test-threads=1), so nothing else in the process reads the
    // environment during it.
    unsafe { std::env::set_var(crate::ssrf::ALLOWLIST_ENV, ip.to_string()) };
    let site = serve_two_forms(ip).await;
    let (child, _profile, browser) = launch_test_chrome(ChromeCerts::AcceptSelfSigned).await;
    let _chrome = ChromeProcess(Some(child));

    let outcome = tokio::time::timeout(
        Duration::from_secs(60),
        browser.login(&site.shifting_login_url(), Some(&credential())),
    )
    .await;
    drop(browser);
    let requests = site.requests();

    let error = outcome
        .expect("the login timed out")
        .expect_err("a form that changed under the filler must refuse the login");
    let posts: Vec<&str> = requests
        .iter()
        .map(|s| s.line.as_str())
        .filter(|l| l.starts_with("POST "))
        .collect();
    assert!(posts.is_empty(), "{error:#}: {requests:#?}");
    let clicks: Vec<String> = evidence(&requests)
        .into_iter()
        .filter(|(kind, ..)| kind == "click")
        .map(|(_, id, _)| id)
        .collect();
    assert!(clicks.is_empty(), "{error:#}: clicked {clicks:?}");
}

/// A throwaway Chrome that is killed and reaped when the test ends, however
/// it ends: a failed assertion must not leave a browser running.
struct ChromeProcess(Option<std::process::Child>);

impl Drop for ChromeProcess {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}
