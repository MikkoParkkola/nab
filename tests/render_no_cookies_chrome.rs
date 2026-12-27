// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11463 A1 against a real headless Chrome: `nab fetch --render --cookies
//! none` sends NO cookie to the page, even when the browser holds one for that
//! host; without the flag the browser's own cookie is sent (the control, which
//! also proves the cookie was really there).
//!
//! Needs `NAB_TEST_CHROME` (the Chrome binary), like the other real-Chrome
//! tests; CI runs it by exact name in the Browser job. Nothing here sleeps for
//! a fixed time: each wait is a loop on something that must happen, with a
//! deadline that fails the test.

mod common;

use std::io::{Read as _, Write as _};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use common::bench::PROXY_ENV_VARS;
use common::chrome::{Chrome, routed_address};
use common::nab;

const SEED_NAME: &str = "seed";

/// What the server saw per request: the path and the `Cookie` header, `None`
/// when no such header was sent.
type RequestLog = Mutex<Vec<(String, Option<String>)>>;

/// Serves `/seed` (sets a cookie) and `/page` (sets none), and records every
/// request for either, in order.
struct CookieServer {
    base: String,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    log: Arc<RequestLog>,
}

impl CookieServer {
    fn start(ip: Ipv4Addr) -> Self {
        let listener = TcpListener::bind((ip, 0)).expect("bind the page server");
        listener.set_nonblocking(true).expect("non-blocking socket");
        let port = listener.local_addr().expect("server address").port();
        let stop = Arc::new(AtomicBool::new(false));
        let done = Arc::clone(&stop);
        let log: Arc<RequestLog> = Arc::default();
        let worker_log = Arc::clone(&log);
        let worker = thread::spawn(move || {
            while !done.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((conn, _)) => {
                        let log = Arc::clone(&worker_log);
                        thread::spawn(move || reply(conn, &log));
                    }
                    Err(_) => thread::sleep(Duration::from_millis(20)),
                }
            }
        });
        Self {
            base: format!("http://{ip}:{port}"),
            stop,
            worker: Some(worker),
            log,
        }
    }

    fn page_url(&self) -> String {
        format!("{}/page", self.base)
    }

    fn seed_url(&self) -> String {
        format!("{}/seed", self.base)
    }

    /// The `Cookie` headers of the requests for `path`, in order.
    fn cookie_headers(&self, path: &str) -> Vec<Option<String>> {
        self.log
            .lock()
            .unwrap()
            .iter()
            .filter(|(seen, _)| seen == path)
            .map(|(_, header)| header.clone())
            .collect()
    }
}

impl Drop for CookieServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn reply(mut conn: TcpStream, log: &RequestLog) {
    let _ = conn.set_nonblocking(false);
    let _ = conn.set_read_timeout(Some(Duration::from_secs(5)));
    let mut request = Vec::new();
    let mut buf = [0_u8; 1024];
    while !request.windows(4).any(|w| w == b"\r\n\r\n") {
        match conn.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => request.extend_from_slice(&buf[..n]),
        }
    }
    let text = String::from_utf8_lossy(&request).into_owned();
    let mut lines = text.lines();
    let path = lines
        .next()
        .and_then(|first| first.split_whitespace().nth(1))
        .unwrap_or_default()
        .to_owned();
    if path != "/page" && path != "/seed" {
        let _ = conn
            .write_all(b"HTTP/1.1 404 Not Found\r\nConnection: close\r\nContent-Length: 0\r\n\r\n");
        return;
    }
    // Presence is recorded apart from the value: an empty Cookie header is
    // still a header that was sent.
    let cookie = lines.find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("cookie")
            .then(|| value.trim().to_owned())
    });
    log.lock().unwrap().push((path.clone(), cookie));
    // Only `/seed` sets the cookie, so a render of `/page` can never plant it.
    let set_cookie = if path == "/seed" {
        format!("Set-Cookie: {SEED_NAME}=1; Path=/\r\n")
    } else {
        String::new()
    };
    let html = "<html><body><p>A page with enough words to be read as a page.</p></body></html>";
    let header = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\n\
         {set_cookie}Content-Length: {}\r\nConnection: close\r\n\r\n",
        html.len()
    );
    let _ = conn.write_all(header.as_bytes());
    let _ = conn.write_all(html.as_bytes());
}

/// Opens `url` in a new tab of the browser's DEFAULT context (where the
/// cookie the page sets is stored), through the browser's HTTP endpoint.
fn open_tab(ws: &str, url: &str) {
    let port: u16 = ws
        .strip_prefix("ws://127.0.0.1:")
        .and_then(|rest| rest.split('/').next())
        .and_then(|port| port.parse().ok())
        .expect("a ws://127.0.0.1:PORT address");
    let mut conn = TcpStream::connect(("127.0.0.1", port)).expect("connect to the browser");
    conn.set_read_timeout(Some(Duration::from_secs(10)))
        .expect("read timeout");
    let request = format!(
        "PUT /json/new?{url} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    );
    conn.write_all(request.as_bytes())
        .expect("send the request");
    let mut answer = String::new();
    let _ = conn.read_to_string(&mut answer);
    assert!(
        answer.starts_with("HTTP/1.1 200"),
        "no tab opened: {answer}"
    );
}

/// Time left until `deadline`; the test fails when none is.
fn remaining(deadline: Instant, what: &str) -> Duration {
    let left = deadline.saturating_duration_since(Instant::now());
    assert!(!left.is_zero(), "the time budget ran out before {what}");
    left
}

/// Runs `nab fetch <route> <cookies args> <url>` against `chrome` (`route` is
/// `--render` or `--interactive`, never both), capped to the time left.
fn render(
    chrome: &Chrome,
    route: &str,
    allowance: Option<&str>,
    url: &str,
    cookies: &[&str],
    deadline: Instant,
) {
    let mut command = nab();
    for name in PROXY_ENV_VARS {
        command.env_remove(name);
    }
    match allowance {
        Some(value) => command.env("NAB_SSRF_ALLOWLIST", value),
        None => command.env_remove("NAB_SSRF_ALLOWLIST"),
    };
    let output = command
        .timeout(remaining(deadline, "a render").min(Duration::from_secs(60)))
        .args(["fetch", route, "--no-save"])
        .args(cookies)
        .args(["--browser-cdp-url", &chrome.ws])
        .arg(url)
        .output()
        .expect("run nab");
    assert!(
        output.status.success(),
        "nab failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Waits until `done` holds, polling; fails the test at the deadline.
fn wait_for(what: &str, deadline: Instant, done: impl Fn() -> bool) {
    while !done() {
        remaining(deadline, what);
        thread::sleep(Duration::from_millis(50));
    }
}

#[test]
#[ignore = "real Chrome via NAB_TEST_CHROME, and an interface that is not loopback"]
fn render_with_cookies_none_sends_no_cookie_and_without_it_sends_the_browsers() {
    let (ip, allowance) = routed_address();
    let server = CookieServer::start(ip);
    let chrome = Chrome::launch();
    let page = server.page_url();
    let allowance = allowance.as_deref();
    // One budget for the whole test, so no wait or render can overrun it.
    let deadline = Instant::now() + Duration::from_secs(180);
    let cookie = format!("{SEED_NAME}=1");
    let sent_cookie = |headers: &Option<String>| {
        headers
            .as_deref()
            .is_some_and(|header| header.contains(&cookie))
    };

    // Put the cookie in the browser: a tab of its default context loads
    // `/seed`, which sets it. Wait for that request to arrive.
    open_tab(&chrome.ws, &server.seed_url());
    wait_for("the seeding request", deadline, || {
        !server.cookie_headers("/seed").is_empty()
    });

    // Control: the default render of `/page` (which sets nothing) sends the
    // browser's own cookie, so the cookie is there. Repeated until the stored
    // cookie shows up (the browser stores it after the response).
    loop {
        render(&chrome, "--render", allowance, &page, &[], deadline);
        if server
            .cookie_headers("/page")
            .last()
            .is_some_and(sent_cookie)
        {
            break;
        }
        remaining(deadline, "the control render to send the browser's cookie");
        thread::sleep(Duration::from_millis(200));
    }

    // The claim: `--cookies none` sends no Cookie header at all.
    let before = server.cookie_headers("/page").len();
    render(
        &chrome,
        "--render",
        allowance,
        &page,
        &["--cookies", "none"],
        deadline,
    );
    let after = server.cookie_headers("/page");
    assert!(after.len() > before, "the render never reached the page");
    for header in &after[before..] {
        assert!(header.is_none(), "a Cookie header was sent: {header:?}");
    }

    // `--interactive` is the same route under another name: the same claim.
    let before = server.cookie_headers("/page").len();
    render(
        &chrome,
        "--interactive",
        allowance,
        &page,
        &["--cookies", "none"],
        deadline,
    );
    let after = server.cookie_headers("/page");
    assert!(
        after.len() > before,
        "the --interactive render never reached the page"
    );
    for header in &after[before..] {
        assert!(header.is_none(), "a Cookie header was sent: {header:?}");
    }

    // The cookie is still in the browser after that render: a default render
    // sends it again, so the claim did not pass by clearing it.
    render(&chrome, "--render", allowance, &page, &[], deadline);
    assert!(
        server
            .cookie_headers("/page")
            .last()
            .is_some_and(sent_cookie),
        "the cookie is gone after the cookie-free render: {:?}",
        server.cookie_headers("/page")
    );
}
