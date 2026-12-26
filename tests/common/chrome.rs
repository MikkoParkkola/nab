// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Test support: a headless Chrome plus a tiny page server, for tests that
//! drive `nab fetch --render` all the way through (MIK-11480).
//!
//! `NAB_TEST_CHROME` names the browser binary. nab refuses loopback, so the
//! page is served on this machine's routed address instead. Tests using this
//! module are `#[ignore]`d and are run one by one, by exact name.

use std::io::{Read as _, Write as _};
use std::net::{IpAddr, Ipv4Addr, TcpListener, TcpStream, UdpSocket};
use std::process::Output;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use super::bench::PROXY_ENV_VARS;
use super::nab;

// The one launcher of the test Chrome, shared with the library and bin tests.
#[path = "../support/chrome_launch.rs"]
pub mod chrome_launch;
use chrome_launch::{ChromeLaunch, PortPoll, STARTUP_CAP};

/// This machine's outward-facing IPv4 address, with the value for
/// `NAB_SSRF_ALLOWLIST` that lets nab fetch it (`None` if it is public).
pub fn routed_address() -> (Ipv4Addr, Option<String>) {
    let socket = UdpSocket::bind("0.0.0.0:0").expect("premise: bind a UDP socket");
    // Connecting a UDP socket sends no packet; the OS just picks the interface.
    socket
        .connect("1.1.1.1:80")
        .expect("premise: no route to a public address");
    let ip = socket.local_addr().expect("premise: local address").ip();
    let IpAddr::V4(v4) = ip else {
        panic!("premise: routed address {ip} is not IPv4");
    };
    assert!(
        !v4.is_loopback() && !v4.is_link_local(),
        "premise: routed address {v4} is loopback or link-local"
    );
    let [first, second, _, _] = v4.octets();
    let shared_space = first == 100 && (second & 0xc0) == 64;
    if v4.is_private() || shared_space {
        (v4, Some(v4.to_string()))
    } else {
        (v4, None)
    }
}

/// Serves one HTML page at `/page` and a 302 from `/start` to it (any other
/// path is a 404), and logs the path of every request.
pub struct PageServer {
    base: String,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    pub requested: Arc<Mutex<Vec<String>>>,
}

impl PageServer {
    pub fn start(ip: Ipv4Addr, body: &str) -> Self {
        let listener = TcpListener::bind((ip, 0)).expect("bind the page server");
        listener.set_nonblocking(true).expect("non-blocking socket");
        let port = listener.local_addr().expect("server address").port();
        let stop = Arc::new(AtomicBool::new(false));
        let done = Arc::clone(&stop);
        let requested = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&requested);
        let html = body.to_owned();
        let worker = thread::spawn(move || {
            while !done.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((conn, _)) => {
                        // A thread per connection: Chrome opens idle ones.
                        let html = html.clone();
                        let log = Arc::clone(&log);
                        thread::spawn(move || reply(conn, &html, &log));
                    }
                    Err(_) => thread::sleep(Duration::from_millis(20)),
                }
            }
        });
        Self {
            base: format!("http://{ip}:{port}"),
            stop,
            worker: Some(worker),
            requested,
        }
    }

    pub fn page_url(&self) -> String {
        format!("{}/page", self.base)
    }

    pub fn redirect_url(&self) -> String {
        format!("{}/start", self.base)
    }
}

impl Drop for PageServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// Answers one request: `/start` gets a redirect, `/page` the page, anything
/// else a 404. The path is logged first.
fn reply(mut conn: TcpStream, html: &str, log: &Mutex<Vec<String>>) {
    // The accepted socket may have inherited non-blocking mode.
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
    if request.is_empty() {
        return;
    }
    let line = String::from_utf8_lossy(&request);
    let path = line
        .lines()
        .next()
        .and_then(|first| first.split_whitespace().nth(1))
        .unwrap_or_default()
        .to_string();
    log.lock().unwrap().push(path.clone());
    if path == "/start" {
        let _ = conn.write_all(
            b"HTTP/1.1 302 Found\r\nLocation: /page\r\nContent-Length: 0\r\n\
              Connection: close\r\n\r\n",
        );
        return;
    }
    if path != "/page" {
        let _ = conn
            .write_all(b"HTTP/1.1 404 Not Found\r\nConnection: close\r\nContent-Length: 0\r\n\r\n");
        return;
    }
    let header = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n",
        html.len()
    );
    let _ = conn.write_all(header.as_bytes());
    let _ = conn.write_all(html.as_bytes());
}

/// A headless Chrome of its own, killed on drop.
pub struct Chrome {
    // Held for its Drop: the launcher ends the process, then drops the profile.
    _launch: ChromeLaunch,
    pub ws: String,
}

impl Chrome {
    /// Starts the browser named by `NAB_TEST_CHROME` through the shared
    /// launcher (the same one the library and bin tests use) and waits for its
    /// `DevTools` address; a failed start panics with the launcher's report.
    pub fn launch() -> Self {
        let binary = std::env::var("NAB_TEST_CHROME")
            .expect("set NAB_TEST_CHROME to a Chrome or Chromium binary");
        let flags: Vec<std::ffi::OsString> = [
            "--no-first-run",
            "--disable-extensions",
            "--disable-gpu",
            "--no-sandbox",
            "about:blank",
        ]
        .map(Into::into)
        .to_vec();
        let mut launch = ChromeLaunch::spawn(&binary, &flags, STARTUP_CAP);
        let mut last_connect = String::from("no connect was tried");
        loop {
            let look = launch.poll_port();
            if let PortPoll::Failed(report) = &look {
                panic!("{report}\nlast connect attempt: {last_connect}");
            }
            // The address is complete once the file has its websocket path; it
            // counts as ready when the port takes a connection and `settle`
            // accepts it. The socket timeout is a best-effort wait: lateness is
            // decided by the clock on the result in hand, not by the timeout.
            if let PortPoll::Endpoint { port, path } = &look
                && let Some(until) = launch.connect_until()
            {
                let addr = std::net::SocketAddr::from(([127, 0, 0, 1], *port));
                // The handed-out value is made first, so nothing is left to do
                // between `settle` (the last clock check) and the return.
                let ws = format!("ws://127.0.0.1:{port}{path}");
                let bound = until.saturating_duration_since(std::time::Instant::now());
                match TcpStream::connect_timeout(&addr, bound) {
                    Ok(_) => match launch.settle(until) {
                        Ok(true) => {
                            return Self {
                                _launch: launch,
                                ws,
                            };
                        }
                        Ok(false) => {
                            last_connect = format!("{}: answered after its limit", look.describe());
                        }
                        Err(report) => panic!("{report}"),
                    },
                    Err(error) => last_connect = format!("{}: {error}", look.describe()),
                }
            }
            thread::sleep(launch.poll_interval());
        }
    }
}

/// Where a render starts.
#[derive(Clone, Copy)]
pub enum Start {
    Page,
    Redirect,
}

/// A finished render and the paths the page server was asked for, in order.
pub struct Rendered {
    pub output: Output,
    pub requested: Vec<String>,
}

/// Serves `page`, starts Chrome, and runs `nab fetch --render` (plus `extra`
/// arguments) from the chosen address.
pub fn fetch_render(page: &str, start: Start, extra: &[&str]) -> Rendered {
    fetch(page, start, Mode::Render, extra)
}

/// Which flag asks `nab fetch` for the browser render: the two are aliases.
#[derive(Clone, Copy)]
pub enum Mode {
    Render,
    Interactive,
}

/// [`fetch_render`] with the render flag chosen.
pub fn fetch(page: &str, start: Start, mode: Mode, extra: &[&str]) -> Rendered {
    let flag = match mode {
        Mode::Render => "--render",
        Mode::Interactive => "--interactive",
    };
    let (ip, allowance) = routed_address();
    let server = PageServer::start(ip, page);
    let chrome = Chrome::launch();
    let mut command = nab();
    for name in PROXY_ENV_VARS {
        command.env_remove(name);
    }
    match allowance {
        Some(value) => command.env("NAB_SSRF_ALLOWLIST", value),
        None => command.env_remove("NAB_SSRF_ALLOWLIST"),
    };
    let url = match start {
        Start::Page => server.page_url(),
        Start::Redirect => server.redirect_url(),
    };
    command
        .timeout(Duration::from_secs(120))
        .args(["fetch", flag, "--cookies", "none", "--no-save"])
        .args(["--browser-cdp-url", &chrome.ws])
        .args(extra)
        .arg(url);
    let output = command.output().expect("run nab");
    let requested = server.requested.lock().unwrap().clone();
    Rendered { output, requested }
}
