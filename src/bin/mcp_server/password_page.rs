//! The one-shot loopback page that collects a typed password (MIK-11321).
//!
//! A password must never pass through the MCP client, so the MCP spec routes
//! it through URL-mode elicitation: the client opens this page in the user's
//! browser and the password goes from the page straight to nab.

use std::fmt::Write as _;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use subtle::ConstantTimeEq;
use tokio::sync::{oneshot, watch};
use zeroize::Zeroizing;

/// The largest form body the page accepts.
const BODY_LIMIT: usize = 4 * 1024;
/// How long a finished page may take to flush its last reply.
const DRAIN: Duration = Duration::from_secs(2);

/// A running password page. Dropping it shuts the listener down.
pub(crate) struct PasswordPage {
    url: String,
    stop: Arc<watch::Sender<bool>>,
    /// The task that owns the listener; kept so tests can wait for it to end.
    #[cfg(test)]
    serve_task: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for PasswordPage {
    fn drop(&mut self) {
        self.stop.send_replace(true);
    }
}

struct Page {
    token: String,
    host: String,
    origin: String,
    form: String,
    slot: Mutex<Option<oneshot::Sender<Zeroizing<String>>>>,
    stop: Arc<watch::Sender<bool>>,
}

impl PasswordPage {
    /// Bind a loopback listener and serve the form for `site` and `username`.
    /// The returned receiver yields the password the first valid POST carries.
    pub(crate) async fn start(
        site: &str,
        username: &str,
    ) -> io::Result<(Self, oneshot::Receiver<Zeroizing<String>>)> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let token =
            rand::random::<[u8; 32]>()
                .iter()
                .fold(String::with_capacity(64), |mut hex, b| {
                    let _ = write!(hex, "{b:02x}");
                    hex
                });
        let (tx, rx) = oneshot::channel();
        let (stop, mut stopped) = watch::channel(false);
        let stop = Arc::new(stop);
        let page = Arc::new(Page {
            host: format!("127.0.0.1:{port}"),
            origin: format!("http://127.0.0.1:{port}"),
            form: form_html(site, username),
            slot: Mutex::new(Some(tx)),
            stop: Arc::clone(&stop),
            token: token.clone(),
        });
        let app = Router::new()
            .route("/login/{token}", get(show).post(submit))
            .fallback(|| async { reply(StatusCode::NOT_FOUND, String::new()) })
            .layer(DefaultBodyLimit::max(BODY_LIMIT))
            .with_state(page);

        let mut done = stopped.clone();
        let serve_task = tokio::spawn(async move {
            let serve = axum::serve(listener, app).with_graceful_shutdown(async move {
                let _ = stopped.wait_for(|v| *v).await;
            });
            // A drain bound: a stuck connection must not keep the port bound.
            tokio::select! {
                _ = serve => {}
                () = async {
                    let _ = done.wait_for(|v| *v).await;
                    tokio::time::sleep(DRAIN).await;
                } => {}
            }
        });
        let url = format!("http://127.0.0.1:{port}/login/{token}");
        // Outside tests nothing waits for the task; dropping the handle only
        // detaches it.
        #[cfg(not(test))]
        drop(serve_task);
        Ok((
            Self {
                url,
                stop,
                #[cfg(test)]
                serve_task: Some(serve_task),
            },
            rx,
        ))
    }

    /// The URL the user opens, token included.
    pub(crate) fn url(&self) -> &str {
        &self.url
    }

    /// The serve task, which owns the listener: when it ends, the listener is
    /// closed. For tests, so they can wait for that without connecting to a
    /// port another test may have taken.
    #[cfg(test)]
    pub(crate) fn take_serve_task(&mut self) -> Option<tokio::task::JoinHandle<()>> {
        self.serve_task.take()
    }
}

/// HTML-escape a value for element text and attribute context.
pub(crate) fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

fn form_html(site: &str, username: &str) -> String {
    let (site, username) = (escape(site), escape(username));
    format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <title>nab: password for {site}</title>\
         <style>body{{font-family:system-ui,sans-serif;max-width:28rem;margin:4rem auto}}</style>\
         </head><body><h1>Sign in</h1>\
         <p>Requested site: <strong><bdi>{site}</bdi></strong></p>\
         <p>Account: <strong><bdi>{username}</bdi></strong></p>\
         <form method=\"post\"><label>Password \
         <input type=\"password\" name=\"password\" required autofocus \
         autocomplete=\"current-password\"></label> <button type=\"submit\">Sign in</button>\
         </form></body></html>"
    )
}

const DONE_HTML: &str = "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
    <title>nab: done</title></head><body><p>Login details received. \
    You can close this tab.</p></body></html>";

/// Every reply carries the same hardening headers.
fn reply(status: StatusCode, body: String) -> Response {
    let mut res = (status, body).into_response();
    let h = res.headers_mut();
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; \
             frame-ancestors 'none'",
        ),
    );
    // `same-origin`, not `no-referrer`: under `no-referrer` a browser sends
    // `Origin: null` on the form POST, which the Origin check would refuse.
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("same-origin"),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    res
}

fn same_host(page: &Page, headers: &HeaderMap) -> bool {
    headers
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .is_some_and(|h| h == page.host)
}

fn right_token(page: &Page, token: &str) -> bool {
    page.token.as_bytes().ct_eq(token.as_bytes()).into()
}

async fn show(
    State(page): State<Arc<Page>>,
    Path(token): Path<String>,
    headers: HeaderMap,
) -> Response {
    if !same_host(&page, &headers) {
        return reply(StatusCode::FORBIDDEN, String::new());
    }
    if !right_token(&page, &token) {
        return reply(StatusCode::NOT_FOUND, String::new());
    }
    reply(StatusCode::OK, page.form.clone())
}

async fn submit(
    State(page): State<Arc<Page>>,
    Path(token): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !same_host(&page, &headers) {
        return reply(StatusCode::FORBIDDEN, String::new());
    }
    if !right_token(&page, &token) {
        return reply(StatusCode::NOT_FOUND, String::new());
    }
    let header_is = |name: &str, ok: &dyn Fn(&str) -> bool| {
        headers.get(name).is_none_or(|v| v.to_str().is_ok_and(ok))
    };
    if !header_is("origin", &|v| v == page.origin)
        || !header_is("sec-fetch-site", &|v| v == "same-origin")
    {
        return reply(StatusCode::FORBIDDEN, String::new());
    }
    let is_form = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|m| {
            m.trim()
                .eq_ignore_ascii_case("application/x-www-form-urlencoded")
        });
    if !is_form {
        return reply(StatusCode::UNSUPPORTED_MEDIA_TYPE, String::new());
    }
    let password = url::form_urlencoded::parse(&body)
        .find(|(name, _)| name == "password")
        .map(|(_, value)| Zeroizing::new(value.into_owned()))
        .unwrap_or_default();
    if password.is_empty() {
        let retry = form_html_retry(&page);
        return reply(StatusCode::OK, retry);
    }
    let sender = page.slot.lock().expect("password slot").take();
    // A failed send (the login already gave up) returns the password, which
    // is wiped when dropped here.
    match sender.map(|tx| tx.send(password)) {
        Some(Ok(())) => {
            page.stop.send_replace(true);
            reply(StatusCode::OK, DONE_HTML.to_owned())
        }
        _ => reply(StatusCode::GONE, String::new()),
    }
}

/// The form again, with a note, after an empty submission.
fn form_html_retry(page: &Page) -> String {
    page.form
        .replacen("<form", "<p>Enter your password to continue.</p><form", 1)
}

// The one launcher of the test Chrome, shared with the library and integration tests.
#[cfg(all(test, feature = "browser"))]
#[path = "../../../tests/support/chrome_launch.rs"]
mod chrome_launch;

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn http() -> reqwest::Client {
        nab::tls::reqwest_builder(nab::tls::Alpn::Http1)
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .expect("test client")
    }

    async fn page() -> (PasswordPage, oneshot::Receiver<Zeroizing<String>>) {
        PasswordPage::start("https://example.com/login", "ann@example.com")
            .await
            .expect("the page starts")
    }

    fn host_of(url: &str) -> String {
        let u = reqwest::Url::parse(url).expect("page url");
        format!(
            "{}:{}",
            u.host_str().expect("host"),
            u.port().expect("port")
        )
    }

    async fn post(url: &str, body: &str) -> reqwest::Response {
        http()
            .post(url)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(body.to_owned())
            .send()
            .await
            .expect("post")
    }

    #[tokio::test]
    async fn the_page_is_served_on_loopback_with_the_token_in_the_path() {
        let (page, _rx) = page().await;
        let url = reqwest::Url::parse(page.url()).expect("url");
        assert_eq!(url.scheme(), "http");
        assert_eq!(url.host_str(), Some("127.0.0.1"));
        let token = url.path().strip_prefix("/login/").expect("/login/ path");
        assert_eq!(token.len(), 64, "32 random bytes as hex");
        assert!(token.bytes().all(|b| b.is_ascii_hexdigit()));
    }

    #[tokio::test]
    async fn the_form_carries_the_security_headers_and_escapes_what_it_shows() {
        let (page, _rx) = PasswordPage::start("https://x.test/<b>login</b>", "<i>ann</i>&co")
            .await
            .expect("the page starts");
        let res = http().get(page.url()).send().await.expect("get");
        assert_eq!(res.status(), 200);
        let h = res.headers().clone();
        assert_eq!(h["cache-control"], "no-store");
        let csp = h["content-security-policy"].to_str().expect("csp");
        assert!(csp.contains("default-src 'none'"), "csp: {csp}");
        assert!(csp.contains("form-action 'self'"), "csp: {csp}");
        assert!(csp.contains("frame-ancestors 'none'"), "csp: {csp}");
        assert_eq!(h["referrer-policy"], "same-origin");
        assert_eq!(h["x-content-type-options"], "nosniff");
        let body = res.text().await.expect("body");
        assert!(body.contains("&lt;b&gt;login&lt;/b&gt;"), "site escaped");
        assert!(
            body.contains("&lt;i&gt;ann&lt;/i&gt;&amp;co"),
            "user escaped"
        );
        assert!(!body.contains("<b>login"), "no raw markup");
        assert!(body.contains("type=\"password\""));
        let token = page.url().rsplit('/').next().expect("token");
        assert!(!body.contains(token), "the token is not echoed in the page");
    }

    #[tokio::test]
    async fn a_wrong_token_a_wrong_method_and_a_wrong_host_are_refused() {
        let (page, mut rx) = page().await;
        let wrong =
            page.url().rsplit_once('/').expect("split").0.to_owned() + "/" + &"0".repeat(64);
        assert_eq!(http().get(&wrong).send().await.expect("get").status(), 404);
        assert_eq!(post(&wrong, "password=x").await.status(), 404);
        let put = http()
            .put(page.url())
            .body("password=x")
            .send()
            .await
            .expect("put");
        assert_eq!(put.status(), 405);
        let rebinding = http()
            .get(page.url())
            .header("host", "evil.example")
            .send()
            .await
            .expect("get");
        assert!(rebinding.status().is_client_error(), "wrong Host refused");
        let cross_origin = http()
            .post(page.url())
            .header("content-type", "application/x-www-form-urlencoded")
            .header("origin", "http://evil.example")
            .body("password=x")
            .send()
            .await
            .expect("post");
        assert!(
            cross_origin.status().is_client_error(),
            "wrong Origin refused"
        );
        let cross_site = http()
            .post(page.url())
            .header("content-type", "application/x-www-form-urlencoded")
            .header("sec-fetch-site", "cross-site")
            .body("password=x")
            .send()
            .await
            .expect("post");
        assert!(cross_site.status().is_client_error(), "cross-site refused");
        assert!(rx.try_recv().is_err(), "nothing was submitted");
        // None of that consumed the slot.
        assert_eq!(post(page.url(), "password=right").await.status(), 200);
        assert_eq!(rx.await.expect("password").as_str(), "right");
    }

    #[tokio::test]
    async fn only_form_posts_within_the_size_limit_are_taken() {
        let (page, rx) = page().await;
        let json = http()
            .post(page.url())
            .header("content-type", "application/json")
            .body("{\"password\":\"x\"}")
            .send()
            .await
            .expect("post");
        assert_eq!(json.status(), 415);
        let big = format!("password={}", "a".repeat(8 * 1024));
        assert_eq!(post(page.url(), &big).await.status(), 413);
        let charset = http()
            .post(page.url())
            .header(
                "content-type",
                "application/x-www-form-urlencoded; charset=utf-8",
            )
            .body("username=other&password=p%40ss+word")
            .send()
            .await
            .expect("post");
        assert_eq!(charset.status(), 200, "a charset parameter is fine");
        assert_eq!(rx.await.expect("password").as_str(), "p@ss word");
    }

    #[tokio::test]
    async fn a_browser_form_post_is_taken_and_an_origin_of_null_is_not() {
        let (page, rx) = page().await;
        let origin = page
            .url()
            .rsplit_once("/login/")
            .expect("page url")
            .0
            .to_owned();
        let from_a_browser = |origin: &str| {
            http()
                .post(page.url())
                .header("content-type", "application/x-www-form-urlencoded")
                .header("origin", origin.to_owned())
                .header("sec-fetch-site", "same-origin")
                .body("password=typed")
                .send()
        };
        // What a browser sends when the page's own form is submitted under a
        // `no-referrer` policy: refused, which is why the page uses
        // `same-origin` instead.
        let null_origin = from_a_browser("null").await.expect("post");
        assert_eq!(null_origin.status(), 403);
        let ok = from_a_browser(&origin).await.expect("post");
        assert_eq!(ok.status(), 200);
        assert_eq!(rx.await.expect("password").as_str(), "typed");
    }

    #[tokio::test]
    async fn an_empty_password_redisplays_the_form_and_keeps_the_slot_open() {
        let (page, rx) = page().await;
        let empty = post(page.url(), "password=").await;
        assert_eq!(empty.status(), 200);
        assert!(
            empty
                .text()
                .await
                .expect("body")
                .contains("type=\"password\"")
        );
        assert_eq!(post(page.url(), "password=hunter2").await.status(), 200);
        assert_eq!(rx.await.expect("password").as_str(), "hunter2");
    }

    #[tokio::test]
    async fn the_reply_never_echoes_the_password_and_a_second_post_finds_the_slot_gone() {
        let (page, rx) = page().await;
        let ok = post(page.url(), "password=s3cretvalue").await;
        assert_eq!(ok.status(), 200);
        for (name, value) in ok.headers() {
            assert!(
                !value.to_str().unwrap_or_default().contains("s3cretvalue"),
                "header {name} echoes the password"
            );
        }
        assert!(!ok.text().await.expect("body").contains("s3cretvalue"));
        assert_eq!(rx.await.expect("password").as_str(), "s3cretvalue");
        // Use the same host header the listener expects; the listener may be
        // closed by now, which is also "gone".
        if let Ok(again) = http()
            .post(page.url())
            .header("host", host_of(page.url()))
            .header("content-type", "application/x-www-form-urlencoded")
            .body("password=second")
            .send()
            .await
        {
            assert_eq!(again.status(), 410);
        }
    }

    #[tokio::test]
    async fn concurrent_posts_have_exactly_one_winner() {
        let (page, rx) = page().await;
        let url = page.url().to_owned();
        // All eight start together: each waits at the barrier for the others,
        // and every task is spawned before any result is awaited.
        let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(8));
        let posts: Vec<_> = (0..8)
            .map(|i| {
                let url = url.clone();
                let barrier = std::sync::Arc::clone(&barrier);
                tokio::spawn(async move {
                    barrier.wait().await;
                    // A loser may find the listener already closed; that is not a win.
                    let sent = http()
                        .post(&url)
                        .header("content-type", "application/x-www-form-urlencoded")
                        .body(format!("password=p{i}"))
                        .send()
                        .await;
                    sent.map_or(0, |res| res.status().as_u16())
                })
            })
            .collect();
        let mut ok = 0;
        for p in posts {
            if p.await.expect("join") == 200 {
                ok += 1;
            }
        }
        assert_eq!(ok, 1, "exactly one POST wins");
        assert!(rx.await.expect("password").starts_with('p'));
    }

    /// Owns the throwaway Chrome: killed and reaped on every exit, a failed
    /// assertion included.
    #[cfg(feature = "browser")]
    struct Reaped(std::process::Child);

    #[cfg(feature = "browser")]
    impl Drop for Reaped {
        fn drop(&mut self) {
            let _ = super::chrome_launch::end_process(&mut self.0);
        }
    }

    /// A real Chrome submits the form: it sends the real `Origin` and
    /// `Sec-Fetch-Site` headers, which a fake client cannot. Run with
    /// `NAB_TEST_CHROME=<chrome binary> cargo test --features browser --bin nab-mcp
    /// real_chrome -- --ignored --nocapture`.
    #[cfg(feature = "browser")]
    #[tokio::test]
    #[ignore = "launches a headless Chrome (NAB_TEST_CHROME)"]
    async fn real_chrome_submits_the_form() {
        use super::chrome_launch::{ChromeLaunch, PortPoll, STARTUP_CAP};
        let chrome = std::env::var("NAB_TEST_CHROME")
            .expect("set NAB_TEST_CHROME to a Chrome or Chromium binary");
        // The shared launcher: one startup deadline for the port file and the
        // connect, an early failure when Chrome dies, a report of what was seen.
        // Chrome for Testing on Linux does not start its sandbox in a test box.
        let flags: Vec<std::ffi::OsString> = [
            "--no-first-run",
            "--disable-extensions",
            "--disable-gpu",
            "--no-sandbox",
            "about:blank",
        ]
        .map(Into::into)
        .to_vec();
        let mut launch = ChromeLaunch::spawn(&chrome, &flags, STARTUP_CAP);
        let mut last_connect = String::from("no connect was tried");
        let (browser, mut handler) = loop {
            let look = launch.poll_port();
            if let PortPoll::Failed(report) = &look {
                panic!("{report}\nlast connect attempt: {last_connect}");
            }
            if let Some(port) = look.port() {
                // The attempt is prepared first and its limit is an instant, so
                // a pause before it starts cannot run it past the deadline.
                let shown = look.describe();
                let url = format!("http://localhost:{port}");
                let attempt = chromiumoxide::Browser::connect(url);
                if let Some(limit) = launch.connect_until() {
                    let until = tokio::time::Instant::from_std(limit);
                    match tokio::time::timeout_at(until, attempt).await {
                        // A timer can hand back a ready result after its
                        // instant; a result seen past the limit is late.
                        Ok(Ok(pair)) if launch.attempt_in_time(limit) => {
                            if let Err(report) = launch.finish() {
                                panic!("{report}");
                            }
                            break pair;
                        }
                        Ok(Ok(_late)) => {
                            last_connect = format!("{shown}: answered after its limit");
                        }
                        Ok(Err(error)) => last_connect = format!("{shown}: {error}"),
                        Err(_) => last_connect = format!("{shown}: no answer before its limit"),
                    }
                }
            }
            tokio::time::sleep(launch.poll_interval()).await;
        };
        let _profile = launch.profile;
        let _child = Reaped(launch.child);
        tokio::spawn(
            async move { while futures::StreamExt::next(&mut handler).await.is_some() {} },
        );

        let (page, rx) = page().await;
        let tab = browser.new_page(page.url()).await.expect("open the page");
        tab.evaluate(
            "document.querySelector('input[type=password]').value = 'typed-in-chrome'; \
             document.querySelector('form').requestSubmit(); 'submitted'",
        )
        .await
        .expect("fill and submit");
        let got = tokio::time::timeout(Duration::from_secs(20), rx)
            .await
            .expect("no password within 20 s")
            .expect("password");
        assert_eq!(got.as_str(), "typed-in-chrome");

        let mut shown = String::new();
        for _ in 0..50 {
            shown = tab
                .evaluate("document.body.innerText")
                .await
                .ok()
                .and_then(|v| v.into_value::<String>().ok())
                .unwrap_or_default();
            if shown.contains("Login details received") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        assert!(
            shown.contains("Login details received"),
            "the browser shows the success page, not: {shown:?}"
        );
    }

    /// Whether something accepts a TCP connection at `addr` right now.
    async fn accepts(addr: &str) -> bool {
        tokio::net::TcpStream::connect(addr).await.is_ok()
    }

    #[tokio::test]
    async fn dropping_the_page_closes_the_listener() {
        let (mut page, _rx) = page().await;
        let addr = host_of(page.url());
        assert!(accepts(&addr).await, "the page listens before the drop");
        let serve = page.take_serve_task().expect("serve task handle");
        drop(page);
        // The serve task owns the listener, so the task ending is the
        // listener closing. Nothing here sleeps for a fixed time or dials a
        // port that another test could have been given; the timeout only
        // bounds a hang.
        let ended = tokio::time::timeout(Duration::from_secs(10), serve).await;
        assert!(ended.is_ok(), "the serve task ends after the drop");
        assert!(ended.unwrap().is_ok(), "the serve task did not panic");
    }

    /// The wait in the test above has to tell a page that stops from one that
    /// does not: while the page is alive its serve task keeps running, and it
    /// ends only once the page is dropped.
    #[tokio::test]
    async fn a_live_page_keeps_its_listener_until_it_is_dropped() {
        let (mut page, _rx) = page().await;
        let mut serve = page.take_serve_task().expect("serve task handle");
        let early = tokio::time::timeout(Duration::from_millis(300), &mut serve).await;
        assert!(early.is_err(), "a live page keeps its serve task running");
        drop(page);
        let ended = tokio::time::timeout(Duration::from_secs(10), serve).await;
        assert!(
            ended.is_ok(),
            "the serve task ends once the page is dropped"
        );
    }
}
