//! The browser login on a real Chrome that nab controls (MIK-11224).
//!
//! The operator's decision: the login does not ship until its real script has
//! run against a real Chrome, on a real two-form page. These tests launch a
//! throwaway headless Chrome (`NAB_TEST_CHROME`), serve a two-form https page
//! of their own and drive `BrowserLogin::login` end to end. They are
//! `#[ignore]`d for a plain `cargo test`; the CI job `browser-chrome` runs
//! each by its exact name and fails when one did not run and pass.
//!
//! The page records what happens in it BEFORE the document is replaced or the
//! tab is closed: its own capture-phase listeners send each click, submit and
//! input, with the decoy field's value at that moment, to the server as a GET
//! made with a SYNCHRONOUS `XMLHttpRequest`, so the record is at the server
//! before the handler returns (a `keepalive` fetch survives a navigation but is
//! lost when a refused login closes the tab at once). The server log is the
//! evidence; nothing is read from the page afterwards.

use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::AsyncWriteExt;

use super::{ChromeCerts, launch_test_chrome};
use crate::auth::Credential;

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
  // A SYNCHRONOUS request: the record is at the server before the handler
  // returns, so it exists even when the login is refused and the tab is closed
  // a moment later (a keepalive fetch is lost to that teardown).
  const request = new XMLHttpRequest();
  request.open('GET', '/evidence?' + q, false);
  try { request.send(); } catch (_) {}
};
document.addEventListener('click', (e) => {
  const button = e.target.closest('button');
  if (button) { note('click', button.id); }
}, true);
document.addEventListener('submit', (e) => note('submit', e.target.id), true);
// What was typed where, recorded before any navigation replaces the page:
// every write into a username or a password field reports the field's id.
document.addEventListener('input', (e) => {
  // A write reports `-input`; the fill's cleanup, which empties a field, reports
  // `-cleared` (it empties both fields, written or not).
  const what = e.target.type === 'password' ? 'password'
    : e.target.name === 'username' ? 'username' : null;
  if (what) { note(what + (e.target.value === '' ? '-cleared' : '-input'), e.target.id); }
}, true);
</script>
</body></html>"#;

/// A script that runs `body` when the username receives an input event.
fn on_username_input(body: &str) -> String {
    format!(
        "<script>document.getElementById('a-user').addEventListener('input', () => {{ {body} }});\
         </script></body>"
    )
}

/// The page variants of the fill cases: `PAGE` plus a script (and, for one, a
/// changed attribute) that makes the document change under the filler. `to` is
/// the address a handler submits the form to in the leak case. The variants are
/// in three groups, one function each, each handing on what it does not know.
fn variant_page(path: &str, to: &str) -> Option<String> {
    let page = match path {
        "/login" => PAGE.to_owned(),
        // The password field moves into the decoy form once the username is typed.
        "/login-shift" => PAGE.replace(
            "</body>",
            &on_username_input("document.getElementById('a-pass').setAttribute('form', 'decoy');"),
        ),
        // The submit button is disabled until the username has been typed.
        "/login-enable" => PAGE
            .replace("<button id=\"a-go\">", "<button id=\"a-go\" disabled>")
            .replace(
                "</body>",
                &on_username_input("document.getElementById('a-go').disabled = false;"),
            ),
        _ => return submit_control_pages(path, to),
    };
    Some(page)
}

/// Second group: which submit control the fill chooses and what a changed or
/// missing one does.
fn submit_control_pages(path: &str, to: &str) -> Option<String> {
    let page = match path {
        // The submit button is disabled and nothing ever enables it.
        "/login-dead" => PAGE.replace("<button id=\"a-go\">", "<button id=\"a-go\" disabled>"),
        // The only submit control of the form is disabled through a fieldset.
        "/login-dead-fieldset" => PAGE.replace("<button id=\"a-go\">Sign in</button>", ""),
        // The chosen submit control is replaced by an identical clone (same id,
        // same markup, a different object).
        "/login-clone" => PAGE.replace(
            "</body>",
            &on_username_input(
                "const g = document.getElementById('a-go'); g.replaceWith(g.cloneNode(true));",
            ),
        ),
        // The chosen submit control is retargeted to the decoy form.
        "/login-retarget" => PAGE.replace(
            "</body>",
            &on_username_input("document.getElementById('a-go').setAttribute('form', 'decoy');"),
        ),
        // A form-less login: another matching submit control is inserted before
        // the chosen one.
        "/login-formless-early" => FORMLESS_PAGE.replace(
            "document.getElementById('a-pass').setAttribute('form', 'other')",
            "document.getElementById('a-go').before(Object.assign(\
             document.createElement('button'), { id: 'a-early', type: 'submit' }))",
        ),
        // A form with no submit control; the typed username appends a plain one
        // whose submission is the form's own.
        "/login-appears-same" => PAGE
            .replace(
                "<fieldset disabled><button id=\"a-dead\">Disabled</button></fieldset>",
                "",
            )
            .replace("<button id=\"a-go\">Sign in</button>", "")
            .replace(
                "</body>",
                &on_username_input(
                    "const b = document.createElement('button'); b.id = 'a-new'; \
                     b.type = 'submit'; document.getElementById('a').appendChild(b);",
                ),
            ),
        // Whenever a username or password field is emptied (the fill's cleanup),
        // the page puts a value back.
        "/login-refill" => PAGE
            .replace(
                "<button id=\"a-go\">Sign in</button>",
                "<button id=\"a-go\" formaction=\"/session-a\">Sign in</button>",
            )
            .replace(
                "</body>",
                "<script>\
             document.getElementById('a-pass').addEventListener('input', (e) => \
               { if (e.target.value === '') { e.target.value = 'refilled'; } });\
             document.getElementById('a-user').addEventListener('input', () => \
               { document.getElementById('a-go').setAttribute('formaction', '/session-other'); });\
             </script></body>",
            ),
        // The form has no submit control at all; the typed username adds one whose
        // own formaction goes to another path.
        "/login-appears" => PAGE
            .replace(
                "<fieldset disabled><button id=\"a-dead\">Disabled</button></fieldset>",
                "",
            )
            .replace("<button id=\"a-go\">Sign in</button>", "")
            .replace(
                "</body>",
                &on_username_input(
                    "const b = document.createElement('button'); b.id = 'a-new'; \
                     b.type = 'submit'; b.setAttribute('formaction', '/session-other'); \
                     document.getElementById('a').appendChild(b);",
                ),
            ),
        // The chosen submit control's formaction becomes a URL that does not parse.
        "/login-badaction" => PAGE.replace(
            "</body>",
            &on_username_input(
                "document.getElementById('a-go').setAttribute('formaction', 'http://[');",
            ),
        ),
        _ => return changing_pages(path, to),
    };
    Some(page)
}

/// Third group: the submit control's state or action, the owner and the origin
/// change under the filler.
fn changing_pages(path: &str, to: &str) -> Option<String> {
    let page = match path {
        // Staged validation with a second, always enabled, submit control: the
        // typed username disables "Sign in", the typed password enables it
        // again. The control to click is the one chosen at the start.
        "/login-staged" => PAGE
            .replace(
                "<button id=\"a-go\">Sign in</button>",
                "<button id=\"a-go\">Sign in</button><button id=\"a-alt\">Other</button>",
            )
            .replace(
                "</body>",
                "<script>\
                 document.getElementById('a-user').addEventListener('input', () => \
                   { document.getElementById('a-go').disabled = true; });\
                 document.getElementById('a-pass').addEventListener('input', () => \
                   { document.getElementById('a-go').disabled = false; });\
                 </script></body>",
            ),
        // The submit button's own `formaction` changes to another path of the
        // same origin once the username has been typed.
        "/login-action" => PAGE.replace(
            "</body>",
            &on_username_input(
                "document.getElementById('a-go').setAttribute('formaction', '/session-other');",
            ),
        ),
        // A handler submits form A to ANOTHER origin during the first write.
        "/login-leak" => PAGE.replace(
            "</body>",
            &on_username_input(&format!(
                "const f = document.getElementById('a'); f.action = '{to}'; f.submit();"
            )),
        ),
        // A form-less login whose password field acquires a form (a form of
        // another purpose) once the username has been typed.
        "/login-formless" => FORMLESS_PAGE.to_owned(),
        _ => return None,
    };
    Some(page)
}

/// A script-driven login: no form around the fields. Once the username is
/// typed the password field gains an owner, a form of another purpose.
const FORMLESS_PAGE: &str = r#"<!doctype html>
<html><body>
<form id="other" method="post" action="/search"></form>
<input name="username" id="a-user">
<input type="password" name="password" id="a-pass">
<button type="submit" id="a-go">Sign in</button>
<script>
const note = (kind, id) => {
  const request = new XMLHttpRequest();
  request.open('GET', '/evidence?' + new URLSearchParams({ kind, id }), false);
  try { request.send(); } catch (_) {}
};
document.addEventListener('click', (e) => {
  const button = e.target.closest('button');
  if (button) { note('click', button.id); }
}, true);
document.addEventListener('input', (e) => {
  // A write reports `-input`; the fill's cleanup, which empties a field, reports
  // `-cleared` (it empties both fields, written or not).
  const what = e.target.type === 'password' ? 'password'
    : e.target.name === 'username' ? 'username' : null;
  if (what) { note(what + (e.target.value === '' ? '-cleared' : '-input'), e.target.id); }
}, true);
document.getElementById('a-user').addEventListener('input', () =>
  document.getElementById('a-pass').setAttribute('form', 'other'));
</script></body></html>"#;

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
        l if l.starts_with("GET /login") => {
            let target = l.trim_start_matches("GET ");
            let parsed = url::Url::parse(&format!("https://fixture{target}")).ok();
            let path = parsed
                .as_ref()
                .map(|u| u.path().to_owned())
                .unwrap_or_default();
            let to = parsed
                .and_then(|u| {
                    u.query_pairs()
                        .find(|(k, _)| k == "to")
                        .map(|(_, v)| v.into_owned())
                })
                .unwrap_or_default();
            match variant_page(&path, &to) {
                Some(page) => http("200 OK", "", &page),
                None => http("404 Not Found", "", ""),
            }
        }
        "POST /session-other" | "POST /collect" => http("200 OK", "", "<p>received</p>"),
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
                // A page that never answers: the login waits on it, so a test
                // can cancel the login at a known point.
                let hang = line == "GET /hang";
                seen.lock().unwrap().push(Seen { line });
                if hang {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                }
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

    /// The address of `path_and_query` (a page variant) on this site.
    pub(super) fn url_for(&self, path_and_query: &str) -> String {
        format!("https://{}:{}{path_and_query}", self.ip, self.port)
    }

    /// The origin of this site, as a handler would name it.
    pub(super) fn origin(&self) -> String {
        format!("https://{}:{}", self.ip, self.port)
    }

    pub(super) fn requests(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }

    /// The requests seen since the last call, and a clean log for the next case.
    pub(super) fn take_requests(&self) -> Vec<Seen> {
        std::mem::take(&mut *self.seen.lock().unwrap())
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

/// MIK-11432.CANCEL.1: a login without credentials runs in the browser's own
/// default context, on a tab it opens. Cancelling the login future while it
/// waits on the page must not leave that tab open with the Fetch interception
/// on and nobody to settle its requests: the tab is closed.
#[tokio::test]
#[ignore = "needs NAB_TEST_CHROME and a non-loopback interface; run by exact name"]
async fn real_chrome_cancelled_login_closes_its_tab() {
    let ip = lan_ip();
    // SAFETY: set before the login starts; the job runs this test by itself
    // (--test-threads=1), so nothing else in the process reads the
    // environment during it.
    unsafe { std::env::set_var(crate::ssrf::ALLOWLIST_ENV, ip.to_string()) };
    let site = serve_two_forms(ip).await;
    let (child, profile, browser) = launch_test_chrome(ChromeCerts::AcceptSelfSigned).await;
    let _chrome = ChromeProcess(Some(child));
    // The tabs are listed over a connection of the TEST's own (Chrome's DevTools
    // HTTP endpoint), not through the object under test: what the login does to
    // its own connection must not decide what the test can see.
    let port = std::fs::read_to_string(profile.path().join("DevToolsActivePort"))
        .ok()
        .and_then(|text| text.lines().next()?.trim().parse::<u16>().ok())
        .expect("the throwaway chrome's DevTools port");

    // Run the login until the page was requested: from then the login's tab is
    // open, its Fetch interception is armed and the login waits on /hang. The
    // login's tab is found by what it loads (Chrome lists a tab with a pending
    // navigation under that URL; the browser's startup tab stays about:blank),
    // so the test asserts about THAT tab, not about a count that the startup
    // tab can change. The URL outlives the future that borrows it.
    let hang_url = site.url_for("/hang");
    let mut login = Box::pin(browser.login(&hang_url, None));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let (login_tab, others) = loop {
        let ended = tokio::select! {
            outcome = &mut login => Some(outcome),
            () = tokio::time::sleep(Duration::from_millis(100)) => None,
        };
        if let Some(outcome) = ended {
            panic!("the login must still be waiting on /hang: {outcome:?}");
        }
        if site.requests().iter().any(|s| s.line == "GET /hang") {
            let listed = tokio::time::timeout(Duration::from_secs(5), open_tabs(port))
                .await
                .expect("listing the tabs stalled while the login ran");
            if let Some(at) = listed.iter().position(|(_, url)| url.contains("/hang")) {
                let mut others = listed.clone();
                let (id, _) = others.remove(at);
                break (id, others);
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "no tab shows /hang while the login waits: {listed:?}"
            );
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the login never reached /hang: {:#?}",
            site.requests()
        );
    };

    // Cancel the login (drop its future), then give the spawned close a
    // bounded time: the login's own tab must be gone, and the tabs that were
    // not the login's must still be there.
    drop(login);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut listed_after;
    let mut gone;
    loop {
        // One request is bounded on its own (a stalled list fails in 5 s), the
        // phase by the deadline: the last request must not be cut by a phase
        // deadline that has already passed.
        listed_after = tokio::time::timeout(Duration::from_secs(5), open_tabs(port))
            .await
            .expect("listing the tabs stalled after the cancel");
        gone = !listed_after.iter().any(|(id, _)| *id == login_tab);
        if gone || tokio::time::Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    drop(browser);
    assert!(
        gone,
        "the cancelled login left its tab open: {login_tab} is still listed in {listed_after:?}"
    );
    for (id, url) in &others {
        assert!(
            listed_after.iter().any(|(listed, _)| listed == id),
            "a tab that is not the login's was closed too: {url}"
        );
    }
}

/// The browser's tabs as CHROME lists them over its `DevTools` HTTP endpoint on
/// `port`: (target id, URL). A connection of the test's own: not the handler of
/// the object under test (whose per-tab `Page::url()` stalled while the login's
/// navigation hung, in Spark runs of an earlier version of this test).
async fn open_tabs(port: u16) -> Vec<(String, String)> {
    let body = crate::tls::reqwest_builder(crate::tls::Alpn::Http1)
        .no_proxy()
        .build()
        .expect("http client")
        .get(format!("http://127.0.0.1:{port}/json/list"))
        .send()
        .await
        .expect("the DevTools tab list")
        .text()
        .await
        .expect("the DevTools tab list body");
    let targets: Vec<serde_json::Value> =
        serde_json::from_str(&body).expect("the DevTools tab list is JSON");
    targets
        .iter()
        .filter(|target| target["type"] == "page")
        .filter_map(|target| {
            Some((
                target["id"].as_str()?.to_owned(),
                target["url"].as_str()?.to_owned(),
            ))
        })
        .collect()
}

/// A writer that keeps everything the log wrote, so a test can read it back.
#[derive(Clone, Default)]
struct CapturedLog(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for CapturedLog {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// MIK-11431.LOG.1: with TRACE on for every target (what an embedder or a user
/// debugging a login turns on), no browser login writes the username or the
/// password to the log. chromiumoxide logs every command it sends, parameters
/// whole, so the login is refused before any credential command goes out.
#[tokio::test]
#[ignore = "needs NAB_TEST_CHROME and a non-loopback interface; run by exact name"]
async fn real_chrome_login_under_trace_logs_no_credential() {
    let captured = CapturedLog::default();
    let writer = captured.clone();
    // Scoped to this test's thread, and put back when the test ends: a global
    // subscriber would stay at TRACE and make every later login in the same
    // process refuse. `#[tokio::test]` runs on one thread, so chromiumoxide's
    // tasks log under it too.
    let _trace = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish(),
    );

    let ip = lan_ip();
    // SAFETY: set before the login starts; the real-Chrome tests run one at a
    // time (--test-threads=1), so nothing else reads the environment meanwhile.
    unsafe { std::env::set_var(crate::ssrf::ALLOWLIST_ENV, ip.to_string()) };
    let site = serve_two_forms(ip).await;
    let (child, _profile, browser) = launch_test_chrome(ChromeCerts::AcceptSelfSigned).await;
    let _chrome = ChromeProcess(Some(child));

    // The control: a command that is not a login goes through the same
    // transport, and the capture must show it. Without this, "no credential in
    // the log" could hold only because nothing of the transport reached the
    // capture (another thread, a subscriber out of effect). The refused login
    // sends nothing, so it cannot be its own proof.
    browser.browser.version().await.expect("a harmless command");
    let seen = String::from_utf8_lossy(&captured.0.lock().unwrap()).into_owned();
    assert!(
        seen.contains("chromiumoxide::conn"),
        "the capture holds no line from the browser transport:\n{seen}"
    );

    let outcome = tokio::time::timeout(
        Duration::from_secs(60),
        browser.login(&site.login_url(), Some(&credential())),
    )
    .await
    .expect("the login timed out");
    drop(browser);

    let log = String::from_utf8_lossy(&captured.0.lock().unwrap()).into_owned();
    let error = outcome.expect_err("a login under TRACE must be refused");
    assert!(
        format!("{error:#}").contains("chromiumoxide::conn"),
        "{error:#}"
    );
    assert!(
        !log.contains(USERNAME),
        "the username reached the log:\n{log}"
    );
    assert!(
        !log.contains(PASSWORD),
        "the password reached the log:\n{log}"
    );
    assert!(
        site.requests().iter().all(|s| !s.line.starts_with("POST ")),
        "a refused login must not submit anything: {:#?}",
        site.requests()
    );
}

/// The production plan on a real Chrome: in every selector list a selector the
/// page rejects reads as "no match" and the next, valid selector is the one
/// used; the username found is the one OWNED by the password field's form
/// (form A), whose submit control is its own.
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
    let plan = live
        .plan_with(serde_json::json!({
            "passwords": ["input:has-text('x')", "input[type='password']"],
            "usernames": ["input:has-text('x')", "input[name='username']"],
            "submits": ["button:has-text('x')", "button[type='submit']"],
        }))
        .await
        .expect("a rejected selector does not end the plan");
    let _ = page.close().await;
    drop(browser);

    assert!(plan.password, "the password field was not found: {plan:?}");
    assert!(plan.username, "no username owned by form A: {plan:?}");
    assert!(plan.submitter, "no submit control of form A: {plan:?}");
}

/// What the fixture's pages recorded of one kind, as ids in arrival order.
fn ids_of_kind(requests: &[Seen], kind: &str) -> Vec<String> {
    evidence(requests)
        .into_iter()
        .filter(|(k, ..)| k == kind)
        .map(|(_, id, _)| id)
        .collect()
}

/// The `POST` request lines the fixture saw.
fn posts_in(requests: &[Seen]) -> Vec<String> {
    requests
        .iter()
        .map(|s| s.line.clone())
        .filter(|l| l.starts_with("POST "))
        .collect()
}

/// The refusal texts of the fill (fixed text, no host and no value).
const OWNER_CHANGED: &str = "left the form it was found in";
const SUBMISSION_CHANGED: &str = "submission changed during the fill";
const SUBMITTER_DISABLED: &str = "submit control is disabled";
const SUBMITTER_GONE: &str = "submit control is gone";
const NOT_KNOWN_CLEARED: &str = "fields cleared: unknown";
const CLEARED: &str = "fields cleared: yes";

/// The fill on a page that changes under it, one case per page variant, on one
/// real Chrome. Every case asserts its own specific outcome and what the
/// fixtures recorded: the password writes (an `input` listener reports each),
/// the outbound submissions (the servers' request logs).
#[tokio::test]
#[ignore = "needs NAB_TEST_CHROME and a non-loopback interface; run by exact name"]
async fn real_chrome_fill_cases() {
    let ip = lan_ip();
    // SAFETY: set before the logins start; the job runs this test by itself
    // (--test-threads=1), so nothing else in the process reads the
    // environment during it.
    unsafe { std::env::set_var(crate::ssrf::ALLOWLIST_ENV, ip.to_string()) };
    let site = serve_two_forms(ip).await;
    // A second site, another origin: a handler that submits there must reach
    // nothing.
    let other = serve_two_forms(ip).await;
    let (child, _profile, browser) = launch_test_chrome(ChromeCerts::AcceptSelfSigned).await;
    let _chrome = ChromeProcess(Some(child));

    let login = |path: String| {
        let url = site.url_for(&path);
        let browser = &browser;
        async move {
            let outcome = tokio::time::timeout(
                Duration::from_secs(60),
                browser.login(&url, Some(&credential())),
            )
            .await
            .unwrap_or_else(|_| panic!("{path}: the login timed out"));
            // The page's own keepalive reports and any late request land
            // before the case reads the log.
            tokio::time::sleep(Duration::from_millis(500)).await;
            outcome.map_err(|e| format!("{e:#}"))
        }
    };

    plain_and_changing_cases(&site, &login).await;
    // The refusal cases are collected, so one run reports every failing case;
    // they are printed before the last group runs (which asserts as it goes) and
    // asserted once at the end.
    let mut problems = submit_control_cases(&site, &login).await;
    problems.extend(held_control_cases(&site, &login).await);
    problems.extend(report_cases(&site, &login).await);
    if !problems.is_empty() {
        eprintln!("failing cases so far:\n{}", problems.join("\n"));
    }
    leaking_cases(&site, &other, &login).await;
    drop(browser);
    assert!(
        problems.is_empty(),
        "{} problem(s):\n{}",
        problems.len(),
        problems.join("\n")
    );
}

/// One page whose login must be REFUSED with `text` (and the fields cleared),
/// with no POST and no click. Answers what went wrong, empty when nothing did:
/// the cases are collected and asserted once at the end, so one run reports
/// every failing case instead of stopping at the first.
async fn refused_case<F, Fut>(site: &TwoFormSite, login: &F, path: &str, text: &str) -> Vec<String>
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<crate::browser::Cookie>, String>>,
{
    let outcome = login(path.to_owned()).await;
    let requests = site.take_requests();
    let mut problems = Vec::new();
    match outcome {
        Ok(cookies) => problems.push(format!(
            "{path}: the login went through ({} cookies), a refusal was expected",
            cookies.len()
        )),
        Err(error) if !(error.contains(text) && error.contains(CLEARED)) => {
            problems.push(format!(
                "{path}: expected \"{text}\" and \"{CLEARED}\": {error}"
            ));
        }
        Err(_) => {}
    }
    if !posts_in(&requests).is_empty() {
        problems.push(format!("{path}: a POST reached the site: {requests:#?}"));
    }
    if !ids_of_kind(&requests, "click").is_empty() {
        problems.push(format!("{path}: a click was recorded: {requests:#?}"));
    }
    problems
}

/// Which submit control the fill clicks: a control that stays disabled is
/// refused whatever disables it, a control that appears or a formaction that
/// stops parsing is a changed submission, and the control chosen at the start is
/// the one clicked even when a handler flips another control's state during the
/// fill. Answers every problem found.
async fn submit_control_cases<F, Fut>(site: &TwoFormSite, login: &F) -> Vec<String>
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<crate::browser::Cookie>, String>>,
{
    let mut problems = Vec::new();
    // A. The only submit control stays disabled by its own attribute (a-dead,
    // disabled through a fieldset, comes first in the form and ranks lower).
    // B. The only submit control is disabled through a fieldset.
    for path in ["/login-dead", "/login-dead-fieldset"] {
        problems.extend(refused_case(site, login, path, SUBMITTER_DISABLED).await);
    }
    // D. A submit control that appears during the fill and submits somewhere
    // else, and a chosen control whose formaction stops parsing: both are a
    // changed submission, so the fill stops and clears the fields (the second
    // used to leave the page function by an exception, fields still filled).
    for path in ["/login-appears", "/login-badaction"] {
        problems.extend(refused_case(site, login, path, SUBMISSION_CHANGED).await);
    }

    // C. Staged validation: the username input disables "Sign in", the password
    // input enables it again, a second submit control stays enabled the whole
    // time. The login goes through with a click on "Sign in" only.
    let outcome = login("/login-staged".to_owned()).await;
    let requests = site.take_requests();
    match outcome {
        Ok(cookies)
            if cookies
                .iter()
                .any(|c| c.name == "sid" && c.value == site.sid) => {}
        Ok(_) => problems.push("/login-staged: no session cookie came back".to_owned()),
        Err(error) => problems.push(format!("/login-staged: the login failed: {error}")),
    }
    if ids_of_kind(&requests, "click") != ["a-go"] {
        problems.push(format!("/login-staged: clicks {requests:#?}"));
    }
    if posts_in(&requests) != ["POST /session-a"] {
        problems.push(format!("/login-staged: posts {requests:#?}"));
    }
    problems
}

/// Cases 1 to 4 of [`real_chrome_fill_cases`]: the plain page, and pages whose
/// field, button or action change under the fill.
async fn plain_and_changing_cases<F, Fut>(site: &TwoFormSite, login: &F)
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<crate::browser::Cookie>, String>>,
{
    // 1. The plain two-form page: form A is logged in, its password written once.
    let cookies = login("/login".to_owned())
        .await
        .unwrap_or_else(|e| panic!("/login: {e}"));
    let requests = site.take_requests();
    assert_eq!(
        cookies
            .iter()
            .find(|c| c.name == "sid")
            .map(|c| c.value.clone()),
        Some(site.sid.clone())
    );
    assert_eq!(posts_in(&requests), ["POST /session-a"], "/login");
    assert_eq!(
        ids_of_kind(&requests, "password-input"),
        ["a-pass"],
        "/login"
    );
    assert_eq!(
        ids_of_kind(&requests, "username-input"),
        ["a-user"],
        "/login"
    );

    // 2. The password field moves into the decoy form once the username is
    // typed: refused, the username cleared, no password written, no POST.
    let error = login("/login-shift".to_owned())
        .await
        .expect_err("/login-shift must be refused");
    let requests = site.take_requests();
    assert!(
        error.contains(OWNER_CHANGED) && error.contains(CLEARED),
        "/login-shift: {error}"
    );
    assert!(
        posts_in(&requests).is_empty(),
        "/login-shift: {requests:#?}"
    );
    // The username was written once (the trigger of the page's handler) and
    // emptied once by the cleanup; the password was never written (the cleanup
    // empties it too, which the page reports as a clearing, not a write).
    assert_eq!(
        ids_of_kind(&requests, "username-input"),
        ["a-user"],
        "the trigger: /login-shift"
    );
    assert_eq!(
        ids_of_kind(&requests, "username-cleared"),
        ["a-user"],
        "the cleanup: /login-shift"
    );
    assert!(
        ids_of_kind(&requests, "password-input").is_empty(),
        "/login-shift: {requests:#?}"
    );

    // 3. The submit button is enabled only by the username input: a login.
    let cookies = login("/login-enable".to_owned())
        .await
        .unwrap_or_else(|e| panic!("/login-enable: {e}"));
    let requests = site.take_requests();
    assert!(
        cookies
            .iter()
            .any(|c| c.name == "sid" && c.value == site.sid),
        "/login-enable"
    );
    assert_eq!(ids_of_kind(&requests, "click"), ["a-go"], "/login-enable");

    // 4. The submit button's own formaction changes (same origin, another
    // path) once the username is typed: refused, cleared, nothing posted.
    let error = login("/login-action".to_owned())
        .await
        .expect_err("/login-action must be refused");
    let requests = site.take_requests();
    assert!(
        error.contains(SUBMISSION_CHANGED) && error.contains(CLEARED),
        "/login-action: {error}"
    );
    assert!(
        posts_in(&requests).is_empty(),
        "/login-action: {requests:#?}"
    );
}

/// Two guards on what the fill reports. A page that puts a value back when the
/// cleanup empties a field makes the read-back non-empty: the refusal says the
/// fields are NOT known to be cleared (the cleanup cannot beat a page that
/// refills; it must not claim it did). A form with no submit control at the
/// start that gains a plain one (the form's own submission) is filled and
/// nothing is clicked, as for any form without a submit control.
async fn report_cases<F, Fut>(site: &TwoFormSite, login: &F) -> Vec<String>
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<crate::browser::Cookie>, String>>,
{
    let mut problems = Vec::new();
    let outcome = login("/login-refill".to_owned()).await;
    let requests = site.take_requests();
    match outcome {
        Err(error) if error.contains(SUBMISSION_CHANGED) && error.contains(NOT_KNOWN_CLEARED) => {}
        other => problems.push(format!(
            "/login-refill: expected a refusal with \"{NOT_KNOWN_CLEARED}\": {other:?}"
        )),
    }
    if !posts_in(&requests).is_empty() || !ids_of_kind(&requests, "click").is_empty() {
        problems.push(format!("/login-refill: a POST or a click: {requests:#?}"));
    }

    let outcome = login("/login-appears-same".to_owned()).await;
    let requests = site.take_requests();
    if let Err(error) = outcome {
        problems.push(format!("/login-appears-same: refused: {error}"));
    }
    if !posts_in(&requests).is_empty() || !ids_of_kind(&requests, "click").is_empty() {
        problems.push(format!(
            "/login-appears-same: a POST or a click: {requests:#?}"
        ));
    }
    problems
}

/// The submit control chosen at the start is held BY REFERENCE: a look-alike
/// that replaces it, a control moved to another form, and (with no form) another
/// matching control inserted before it are each a lost control, refused with the
/// fields cleared, no click and no POST. Answers every problem found.
async fn held_control_cases<F, Fut>(site: &TwoFormSite, login: &F) -> Vec<String>
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<crate::browser::Cookie>, String>>,
{
    let mut problems = Vec::new();
    for path in ["/login-clone", "/login-retarget", "/login-formless-early"] {
        problems.extend(refused_case(site, login, path, SUBMITTER_GONE).await);
    }
    problems
}

/// Cases 5 and 6 of [`real_chrome_fill_cases`]: a handler that submits to
/// another origin, and a form-less login that gains a form.
async fn leaking_cases<F, Fut>(site: &TwoFormSite, other: &TwoFormSite, login: &F)
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<crate::browser::Cookie>, String>>,
{
    // 5. A handler submits form A to another origin during the first write:
    // the other origin sees nothing, and the login fails.
    let to = format!("{}/collect", other.origin());
    let error = login(format!("/login-leak?to={to}"))
        .await
        .expect_err("/login-leak must be refused");
    let requests = site.take_requests();
    assert!(
        error.contains(SUBMISSION_CHANGED) || error.contains("another origin"),
        "/login-leak: {error}"
    );
    assert!(
        other.take_requests().is_empty(),
        "the other origin was reached"
    );
    assert!(posts_in(&requests).is_empty(), "/login-leak: {requests:#?}");

    // 6. A form-less login whose password field gains a form once the username
    // is typed: refused, cleared, no password written.
    let error = login("/login-formless".to_owned())
        .await
        .expect_err("/login-formless must be refused");
    let requests = site.take_requests();
    assert!(
        error.contains(OWNER_CHANGED) && error.contains(CLEARED),
        "/login-formless: {error}"
    );
    assert!(
        ids_of_kind(&requests, "password-input").is_empty(),
        "/login-formless"
    );
}

/// A throwaway Chrome that is killed and reaped when the test ends, however
/// it ends: a failed assertion must not leave a browser running.
struct ChromeProcess(Option<std::process::Child>);

impl Drop for ChromeProcess {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = crate::browser::chrome_launch::end_process(&mut child);
        }
    }
}
