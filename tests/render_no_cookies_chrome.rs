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

/// Serves one page at `/page` that sets a cookie, and records the `Cookie`
/// header (empty when absent) of every request for it, in order.
struct CookieServer {
    base: String,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    cookie_headers: Arc<Mutex<Vec<String>>>,
}

impl CookieServer {
    fn start(ip: Ipv4Addr) -> Self {
        let listener = TcpListener::bind((ip, 0)).expect("bind the page server");
        listener.set_nonblocking(true).expect("non-blocking socket");
        let port = listener.local_addr().expect("server address").port();
        let stop = Arc::new(AtomicBool::new(false));
        let done = Arc::clone(&stop);
        let cookie_headers = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&cookie_headers);
        let worker = thread::spawn(move || {
            while !done.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((conn, _)) => {
                        let log = Arc::clone(&log);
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
            cookie_headers,
        }
    }

    fn page_url(&self) -> String {
        format!("{}/page", self.base)
    }

    fn seen(&self) -> Vec<String> {
        self.cookie_headers.lock().unwrap().clone()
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

fn reply(mut conn: TcpStream, log: &Mutex<Vec<String>>) {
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
    let is_page = lines
        .next()
        .and_then(|first| first.split_whitespace().nth(1))
        .is_some_and(|path| path == "/page");
    if !is_page {
        let _ = conn
            .write_all(b"HTTP/1.1 404 Not Found\r\nConnection: close\r\nContent-Length: 0\r\n\r\n");
        return;
    }
    let cookie = lines
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("cookie")
                .then(|| value.trim().to_owned())
        })
        .unwrap_or_default();
    log.lock().unwrap().push(cookie);
    let html = "<html><body><p>A page that sets a cookie and has enough words to be read.</p></body></html>";
    let header = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\n\
         Set-Cookie: {SEED_NAME}=1; Path=/\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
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

/// Runs `nab fetch --render <cookies args> <url>` against `chrome`.
fn render(chrome: &Chrome, allowance: Option<&str>, url: &str, cookies: &[&str]) {
    let mut command = nab();
    for name in PROXY_ENV_VARS {
        command.env_remove(name);
    }
    match allowance {
        Some(value) => command.env("NAB_SSRF_ALLOWLIST", value),
        None => command.env_remove("NAB_SSRF_ALLOWLIST"),
    };
    let output = command
        .timeout(Duration::from_secs(120))
        .args(["fetch", "--render", "--no-save"])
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
fn wait_for(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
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

    // Put the cookie in the browser: a tab of its default context loads the
    // page, which sets it. Wait for that request to arrive, then for the
    // browser to hand the cookie back (the control render below shows it).
    open_tab(&chrome.ws, &page);
    wait_for("the seeding request", || !server.seen().is_empty());

    // Control: the default render sends the browser's own cookie, which also
    // proves the cookie is there. Repeated until the stored cookie shows up
    // (the browser stores it after the response), bounded by the deadline.
    let cookie = format!("{SEED_NAME}=1");
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        render(&chrome, allowance.as_deref(), &page, &[]);
        if server
            .seen()
            .last()
            .is_some_and(|header| header.contains(&cookie))
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the control render never sent the browser's cookie: {:?}",
            server.seen()
        );
        thread::sleep(Duration::from_millis(200));
    }

    // The claim: `--cookies none` sends none, though the browser holds one.
    let before = server.seen().len();
    render(&chrome, allowance.as_deref(), &page, &["--cookies", "none"]);
    let after = server.seen();
    assert!(after.len() > before, "the render never reached the page");
    for header in &after[before..] {
        assert!(header.is_empty(), "a cookie was sent: {header}");
    }
}
