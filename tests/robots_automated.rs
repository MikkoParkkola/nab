// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-9896: robots.txt on nab's automated paths (batch fetch, watch).
//!
//! A fixture site on a local listener serves pages and a robots.txt and
//! records every request path, so a test can say "this path was never asked
//! for". Every client nab uses here is SSRF-guarded (MIK-11358), and loopback
//! is never admitted, so the site binds the machine's routed private address
//! and each test allows that one address (`NAB_SSRF_ALLOWLIST`).

#![allow(deprecated)] // cargo_bin deprecation — replacement not yet stable

mod common;

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::{Arc, Mutex};
use std::thread;

/// What the fixture answers for a path.
#[derive(Clone)]
enum Route {
    /// A status, a content type and a body.
    Text(u16, &'static str, String),
    /// A redirect to `Location`.
    Redirect(String),
    /// A redirect with its own status (301, 303, 307, 308).
    RedirectWith(u16, String),
    /// The request is read and never answered.
    Stall,
    /// The inner route, answered after this many seconds.
    Slow(u64, Box<Route>),
    /// A status and headers that promise a body, then silence.
    StallBody(u16),
}

/// How long a stalled request is held: past every limit the code under test
/// has, short enough that a leaked handler thread is soon gone.
const STALL: std::time::Duration = std::time::Duration::from_secs(40);

/// Requests in flight now and at most, across every site that shares it, and
/// how long each request is held before it is answered.
struct Gauge {
    now: std::sync::atomic::AtomicUsize,
    peak: std::sync::atomic::AtomicUsize,
    delay: std::time::Duration,
}

impl Gauge {
    fn new(delay: std::time::Duration) -> Arc<Self> {
        Arc::new(Self {
            now: std::sync::atomic::AtomicUsize::new(0),
            peak: std::sync::atomic::AtomicUsize::new(0),
            delay,
        })
    }

    fn peak(&self) -> usize {
        self.peak.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// What a site's handler threads share.
struct Shared {
    routes: Mutex<HashMap<String, Route>>,
    hits: Mutex<Vec<String>>,
    /// The raw request text of each request, in arrival order.
    requests: Mutex<Vec<String>>,
    /// When each request arrived.
    arrivals: Mutex<Vec<std::time::Instant>>,
    gauge: Option<Arc<Gauge>>,
}

/// A site on a local listener.
struct Site {
    addr: SocketAddr,
    shared: Arc<Shared>,
}

impl Site {
    fn start(routes: Vec<(&str, Route)>) -> Self {
        let ip = routed_private_ip().expect("NAB_NET_TESTS needs a routed private IPv4 address");
        Self::start_on(&ip.to_string(), routes)
    }

    /// A site whose requests are counted and held by `gauge`.
    fn start_gauged(routes: Vec<(&str, Route)>, gauge: &Arc<Gauge>) -> Self {
        let ip = routed_private_ip().expect("NAB_NET_TESTS needs a routed private IPv4 address");
        Self::start_with(&ip.to_string(), routes, Some(Arc::clone(gauge)))
    }

    fn start_on(ip: &str, routes: Vec<(&str, Route)>) -> Self {
        Self::start_with(ip, routes, None)
    }

    fn start_with(ip: &str, routes: Vec<(&str, Route)>, gauge: Option<Arc<Gauge>>) -> Self {
        let listener = TcpListener::bind((ip, 0)).expect("bind fixture site");
        let addr = listener.local_addr().expect("fixture address");
        let table: HashMap<String, Route> = routes
            .into_iter()
            .map(|(path, route)| (path.to_string(), route))
            .collect();
        let shared = Arc::new(Shared {
            routes: Mutex::new(table),
            hits: Mutex::new(Vec::new()),
            requests: Mutex::new(Vec::new()),
            arrivals: Mutex::new(Vec::new()),
            gauge,
        });
        let served = Arc::clone(&shared);
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let shared = Arc::clone(&served);
                thread::spawn(move || answer(stream, &shared));
            }
        });
        Self { addr, shared }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    /// How many requests asked for exactly `path`.
    fn count(&self, path: &str) -> usize {
        self.shared
            .hits
            .lock()
            .unwrap()
            .iter()
            .filter(|p| *p == path)
            .count()
    }

    /// How many requests this site has seen.
    fn seen(&self) -> usize {
        self.shared.arrivals.lock().unwrap().len()
    }

    /// The time between each request after the first `skip` ones and the one
    /// before it (robots.txt and pages alike), shortest first.
    fn gaps_after(&self, skip: usize) -> Vec<std::time::Duration> {
        let mut arrivals = self.shared.arrivals.lock().unwrap()[skip..].to_vec();
        arrivals.sort();
        let mut gaps: Vec<_> = arrivals.windows(2).map(|w| w[1] - w[0]).collect();
        gaps.sort();
        gaps
    }

    /// The paths of the requests after the first `skip` ones, in arrival order,
    /// for a failure message.
    fn paths_after(&self, skip: usize) -> Vec<String> {
        let hits = self.shared.hits.lock().unwrap();
        hits.get(skip..).unwrap_or_default().to_vec()
    }

    /// The request line (`GET /x HTTP/1.1`) of every request for `path`.
    fn request_lines(&self, path: &str) -> Vec<String> {
        self.shared
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|text| text.split_whitespace().nth(1) == Some(path))
            .map(|text| text.lines().next().unwrap_or_default().to_string())
            .collect()
    }

    /// The headers of the last request for `path`, lower-cased.
    fn last_headers(&self, path: &str) -> String {
        self.shared
            .requests
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|text| text.split_whitespace().nth(1) == Some(path))
            .map(|text| text.to_ascii_lowercase())
            .unwrap_or_default()
    }

    fn set(&self, path: &str, route: Route) {
        self.shared
            .routes
            .lock()
            .unwrap()
            .insert(path.to_string(), route);
    }
}

fn answer(mut stream: std::net::TcpStream, shared: &Shared) {
    let mut buffer = [0_u8; 4096];
    let mut request = Vec::new();
    // A client that goes quiet must not hold a handler thread forever.
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(10)));
    while !request.windows(4).any(|w| w == b"\r\n\r\n") {
        match stream.read(&mut buffer) {
            Ok(0) | Err(_) => return,
            Ok(n) => request.extend_from_slice(&buffer[..n]),
        }
    }
    let text = String::from_utf8_lossy(&request).into_owned();
    let path = text.split_whitespace().nth(1).unwrap_or("/").to_string();
    shared.hits.lock().unwrap().push(path.clone());
    shared.requests.lock().unwrap().push(text);
    shared
        .arrivals
        .lock()
        .unwrap()
        .push(std::time::Instant::now());
    if let Some(gauge) = &shared.gauge {
        use std::sync::atomic::Ordering::SeqCst;
        let now = gauge.now.fetch_add(1, SeqCst) + 1;
        gauge.peak.fetch_max(now, SeqCst);
        thread::sleep(gauge.delay);
        gauge.now.fetch_sub(1, SeqCst);
    }
    let mut route = shared.routes.lock().unwrap().get(&path).cloned();
    // Each delay is served in turn; what is left is answered below.
    while let Some(Route::Slow(seconds, inner)) = route {
        thread::sleep(std::time::Duration::from_secs(seconds));
        route = Some(*inner);
    }
    let response = match route {
        // The loop above leaves no `Slow` behind.
        Some(Route::Slow(..)) => unreachable!("every delay was served"),
        Some(Route::Text(status, content_type, body)) => format!(
            "HTTP/1.1 {status} X\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\
             Connection: close\r\n\r\n{body}",
            body.len()
        ),
        Some(Route::Redirect(location)) => format!(
            "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\n\
             Connection: close\r\n\r\n"
        ),
        Some(Route::RedirectWith(status, location)) => format!(
            "HTTP/1.1 {status} X\r\nLocation: {location}\r\nContent-Length: 0\r\n\
             Connection: close\r\n\r\n"
        ),
        Some(Route::Stall) => {
            thread::sleep(STALL);
            return;
        }
        Some(Route::StallBody(status)) => {
            let head = format!(
                "HTTP/1.1 {status} X\r\nContent-Type: text/html\r\nContent-Length: 1000\r\n\
                 Connection: close\r\n\r\n"
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.flush();
            thread::sleep(STALL);
            return;
        }
        None => {
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
        }
    };
    let _ = stream.write_all(response.as_bytes());
}

fn page(body: &str) -> Route {
    Route::Text(
        200,
        "text/html",
        format!("<html><body><p>{body}</p></body></html>"),
    )
}

fn robots(text: &str) -> Route {
    Route::Text(200, "text/plain", text.to_string())
}

/// The fixture tests serve on the machine's routed private address, which
/// the default CI jobs cannot be assumed to have: like the other network
/// cases they run only under `NAB_NET_TESTS=1`, and then a missing address
/// fails loudly.
macro_rules! net_only {
    () => {
        if !common::net_tests_enabled() {
            note("skipped: the fixture tests run under NAB_NET_TESTS=1");
            return;
        }
        let _deadline = Deadline::start();
    };
}

/// The longest one fixture test may run. Every blocking step has its own
/// limit; this one catches a hang none of them covers.
const TEST_DEADLINE: std::time::Duration = std::time::Duration::from_secs(60);

/// Ends the whole test run, with the test's name on stderr, when its test is
/// still going after [`TEST_DEADLINE`]. A panic would not do: the stuck thread
/// is the one that would have to raise it. Dropping the guard (the test ended,
/// passed or not) cancels it.
struct Deadline {
    _cancel: std::sync::mpsc::Sender<()>,
}

impl Deadline {
    fn start() -> Self {
        let name = std::thread::current()
            .name()
            .unwrap_or("a fixture test")
            .to_string();
        let (cancel, cancelled) = std::sync::mpsc::channel::<()>();
        std::thread::spawn(move || {
            if cancelled.recv_timeout(TEST_DEADLINE)
                == Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            {
                note(&format!(
                    "TEST DEADLINE: {name} ran past {}s and is stuck; ending the run",
                    TEST_DEADLINE.as_secs()
                ));
                std::process::exit(101);
            }
        });
        Self { _cancel: cancel }
    }
}

/// A skip notice on stderr; a failed write is not a test failure.
fn note(text: &str) {
    let _ = writeln!(std::io::stderr(), "{text}");
}

/// Runs `command` to its end, or kills and reaps it when `limit` passes and
/// fails the test: a stuck tool must not hang the run.
fn output_within(
    command: &mut std::process::Command,
    limit: std::time::Duration,
) -> std::process::Output {
    use std::process::Stdio;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn a tool");
    let mut stdout = child.stdout.take().expect("piped stdout");
    let mut stderr = child.stderr.take().expect("piped stderr");
    let drain = |reader: &mut dyn Read| {
        let mut bytes = Vec::new();
        let _ = reader.read_to_end(&mut bytes);
        bytes
    };
    let (out, err) = (
        thread::spawn(move || drain(&mut stdout)),
        thread::spawn(move || drain(&mut stderr)),
    );
    let deadline = std::time::Instant::now() + limit;
    let status = loop {
        match child.try_wait().expect("wait for a tool") {
            Some(status) => break status,
            None if std::time::Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                panic!(
                    "{:?} did not finish within {limit:?}",
                    command.get_program()
                );
            }
            None => thread::sleep(std::time::Duration::from_millis(50)),
        }
    };
    std::process::Output {
        status,
        stdout: out.join().unwrap_or_default(),
        stderr: err.join().unwrap_or_default(),
    }
}

/// Kills and waits for a spawned server on every path, a panic included.
struct Reaped(std::process::Child);

impl Drop for Reaped {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The machine's routed private IPv4 address, if it has one. Loopback is never
/// admitted by nab's SSRF guard (MIK-11358), so a fixture lives on this
/// address and the test allows that one address.
fn routed_private_ip() -> Option<std::net::IpAddr> {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("192.0.2.1:9").ok()?; // no packet is sent
    match socket.local_addr().ok()?.ip() {
        std::net::IpAddr::V4(ip) if ip.is_private() => Some(std::net::IpAddr::V4(ip)),
        _ => None,
    }
}

// ─── Watch ────────────────────────────────────────────────────────────────────

mod watch {
    use super::*;
    use serde_json::Value;
    use std::process::{Command, Output, Stdio};
    use std::time::{Duration, Instant};

    const BLOCK_PRIVATE: &str = "User-agent: nab-watch\nDisallow: /private\n";

    /// A private profile for `nab` and `nab-mcp`, allowing the fixture's address.
    /// A watch is added with `nab watch add`; `nab-mcp` polls the watches that
    /// are due as soon as it starts, so one start is one poll. The report of
    /// a poll (the event) is not stored, so what a test can see is the
    /// watch the poll saved and the requests the site received; the
    /// once-only report is a unit test in src/watch/poller.rs.
    struct Home {
        profile: tempfile::TempDir,
        ip: String,
        /// The last time this test saw the watch's check on record move
        /// (the add, then each poll), taken after the fact.
        since: std::cell::Cell<Instant>,
    }

    impl Home {
        fn new(site: &Site) -> Self {
            Self {
                profile: tempfile::tempdir().unwrap(),
                ip: site.addr.ip().to_string(),
                since: std::cell::Cell::new(Instant::now()),
            }
        }

        fn command(&self, bin: &str) -> Command {
            let mut command = Command::new(bin);
            common::use_profile(&mut command, self.profile.path());
            for name in [
                "HTTPS_PROXY",
                "https_proxy",
                "HTTP_PROXY",
                "http_proxy",
                "ALL_PROXY",
                "all_proxy",
            ] {
                command.env_remove(name);
            }
            command.env("NAB_SSRF_ALLOWLIST", &self.ip);
            command
        }

        fn nab(&self, args: &[&str]) -> Output {
            output_within(
                self.command(env!("CARGO_BIN_EXE_nab")).args(args),
                Duration::from_secs(60),
            )
        }

        fn add(&self, url: &str) -> Output {
            let out = self.nab(&["watch", "add", url, "--interval", "1s"]);
            self.since.set(Instant::now());
            out
        }

        fn watches(&self) -> Vec<Value> {
            let out = self.nab(&["watch", "list", "--format", "json"]);
            serde_json::from_slice(&out.stdout).unwrap_or_default()
        }

        /// Starts `nab-mcp` once the watch is due and returns the watch after
        /// the poll it makes at start. The server polls only on its first
        /// tick, so the watch must already be due: the 1 s interval has to
        /// have passed since the check on record, which is older than `since`.
        /// Waiting out what is left of it is measured from `since`, so a
        /// loaded machine only waits less, and the wait for the poll itself
        /// is polled against a deadline.
        fn poll(&self) -> Value {
            let before = self
                .watches()
                .first()
                .expect("no watch is registered: the add did not succeed")["last_check_at"]
                .clone();
            if let Some(left) = Duration::from_millis(1300).checked_sub(self.since.get().elapsed())
            {
                thread::sleep(left);
            }
            let _server = Reaped(
                self.command(env!("CARGO_BIN_EXE_nab-mcp"))
                    .stdin(Stdio::piped())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .expect("spawn nab-mcp"),
            );
            let deadline = Instant::now() + Duration::from_secs(40);
            while Instant::now() < deadline {
                if let Some(now) = self.watches().first()
                    && now["last_check_at"] != before
                {
                    self.since.set(Instant::now());
                    return now.clone();
                }
                thread::sleep(Duration::from_millis(300));
            }
            panic!("nab-mcp did not poll the watch within 40 s: last_check_at stayed {before}");
        }
    }

    fn registered(out: &Output) -> bool {
        out.status.success()
    }

    fn text(out: &Output) -> String {
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    }

    #[test]
    fn a_poll_of_a_disallowed_url_makes_no_page_request_and_is_not_an_error() {
        net_only!();
        // Registered while robots.txt allows it; the site then disallows it.
        let site = Site::start(vec![
            ("/robots.txt", robots("")),
            ("/private", page("secret")),
        ]);
        let home = Home::new(&site);
        assert!(registered(&home.add(&site.url("/private"))));
        let (pages, robots_asked) = (site.count("/private"), site.count("/robots.txt"));
        site.set("/robots.txt", robots(BLOCK_PRIVATE));

        let watch = home.poll();
        assert_eq!(
            site.count("/private"),
            pages,
            "the disallowed page was requested"
        );
        assert_eq!(site.count("/robots.txt"), robots_asked + 1);
        assert_eq!(watch["consecutive_errors"], 0, "a skip is not an error");
        assert_eq!(watch["interval_secs"], 1, "no back-off");
    }

    #[test]
    fn an_allowed_url_is_still_polled() {
        net_only!();
        let site = Site::start(vec![
            ("/robots.txt", robots(BLOCK_PRIVATE)),
            ("/ok", page("fine")),
        ]);
        let home = Home::new(&site);
        assert!(registered(&home.add(&site.url("/ok"))));
        let pages = site.count("/ok");

        let watch = home.poll();
        assert_eq!(site.count("/ok"), pages + 1);
        assert_eq!(watch["consecutive_errors"], 0);
    }

    #[test]
    fn the_watcher_user_agent_goes_on_to_the_other_origin_of_a_redirect() {
        net_only!();
        // Two sites on the same address with different ports are two origins.
        let target = Site::start(vec![("/robots.txt", robots("")), ("/page", page("fine"))]);
        let start = Site::start(vec![
            ("/robots.txt", robots("")),
            ("/go", Route::Redirect(target.url("/page"))),
        ]);
        let home = Home::new(&start);
        assert!(registered(&home.add(&start.url("/go"))));

        // The page request and the robots.txt request of the new origin both
        // say who the watcher is: the redirect must not turn it into the
        // browser identity nab uses elsewhere.
        for path in ["/page", "/robots.txt"] {
            let seen = target.last_headers(path);
            assert!(seen.contains("user-agent: nab-watch/"), "{path}: {seen}");
        }
    }

    #[test]
    fn an_unreachable_robots_txt_skips_the_poll_and_is_asked_again_next_time() {
        net_only!();
        let site = Site::start(vec![("/robots.txt", robots("")), ("/ok", page("fine"))]);
        let home = Home::new(&site);
        assert!(registered(&home.add(&site.url("/ok"))));
        let pages = site.count("/ok");
        site.set("/robots.txt", Route::Text(503, "text/plain", String::new()));

        let first = home.poll();
        assert_eq!(
            site.count("/ok"),
            pages,
            "no request while robots.txt is unreachable"
        );
        assert_eq!(first["consecutive_errors"], 0);
        assert_eq!(first["interval_secs"], 1, "no back-off");

        // The next poll (a new start here) asks again and goes ahead.
        site.set("/robots.txt", robots(BLOCK_PRIVATE));
        let second = home.poll();
        assert_eq!(site.count("/ok"), pages + 1, "the next poll went ahead");
        assert_eq!(second["consecutive_errors"], 0);
    }

    #[test]
    fn a_slow_but_answering_redirect_chain_is_not_a_failed_poll() {
        net_only!();
        // Four answers of 8 s each (a robots.txt and a page on two origins):
        // 32 s in all, no one of them near its own limit.
        let target = Site::start(vec![("/robots.txt", robots("")), ("/page", page("fine"))]);
        let start = Site::start(vec![
            ("/robots.txt", robots("")),
            ("/go", Route::Redirect(target.url("/page"))),
        ]);
        let home = Home::new(&start);
        assert!(registered(&home.add(&start.url("/go"))));
        let slow = |route: Route| Route::Slow(8, Box::new(route));
        start.set("/robots.txt", slow(robots("")));
        start.set("/go", slow(Route::Redirect(target.url("/page"))));
        target.set("/robots.txt", slow(robots("")));
        target.set("/page", slow(page("changed")));

        let watch = home.poll();
        assert_eq!(
            watch["consecutive_errors"], 0,
            "a slow chain is not a failure: {watch}"
        );
        // The poll went through to the page (a skipped poll would leave
        // the count as it was and also record no error).
        assert_eq!(
            watch["snapshots"].as_array().map(Vec::len),
            Some(2),
            "the changed page was not recorded: {watch}"
        );
    }

    #[test]
    fn watches_on_one_origin_are_polled_a_pace_apart() {
        net_only!();
        let site = Site::start(vec![
            ("/robots.txt", robots("")),
            ("/a", page("a")),
            ("/b", page("b")),
            ("/c", page("c")),
        ]);
        let home = Home::new(&site);
        for path in ["/a", "/b", "/c"] {
            assert!(registered(&home.add(&site.url(path))));
        }
        // The registrations are not paced; only what the server's poll sends
        // is looked at.
        let before = site.seen();
        let pages_before: usize = ["/a", "/b", "/c"].iter().map(|p| site.count(p)).sum();
        // The 1 s interval must have passed for the watches to be due.
        thread::sleep(Duration::from_millis(1400));
        let _server = Reaped(
            home.command(env!("CARGO_BIN_EXE_nab-mcp"))
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn nab-mcp"),
        );
        let deadline = Instant::now() + Duration::from_secs(40);
        while Instant::now() < deadline {
            let pages: usize = ["/a", "/b", "/c"].iter().map(|p| site.count(p)).sum();
            if pages >= pages_before + 3 {
                break;
            }
            thread::sleep(Duration::from_millis(200));
        }
        let gaps = site.gaps_after(before);
        assert!(gaps.len() >= 3, "the poll sent too little: {gaps:?}");
        assert!(
            gaps[0] >= Duration::from_millis(120),
            "requests together: {gaps:?}"
        );
    }

    #[test]
    fn a_batch_and_a_watch_poll_in_one_server_are_paced_against_each_other() {
        use std::io::{BufRead, BufReader};
        net_only!();
        let site = Site::start(vec![
            ("/robots.txt", robots("")),
            ("/w", page("watched")),
            ("/a", page("a")),
            ("/b", page("b")),
        ]);
        let home = Home::new(&site);
        assert!(registered(&home.add(&site.url("/w"))));
        let before = site.seen();
        // The 1 s interval must have passed for the watch to be due at start.
        thread::sleep(Duration::from_millis(1400));
        let mut server = Reaped(
            home.command(env!("CARGO_BIN_EXE_nab-mcp"))
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn nab-mcp"),
        );
        let mut stdin = server.0.stdin.take().unwrap();
        let stdout = server.0.stdout.take().unwrap();
        let (lines_tx, lines_rx) = std::sync::mpsc::channel::<String>();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if lines_tx.send(line).is_err() {
                    break;
                }
            }
        });
        let mut send = |message: Value| {
            writeln!(stdin, "{message}").unwrap();
            stdin.flush().unwrap();
        };
        let reply = |id: i64| {
            let deadline = Instant::now() + Duration::from_secs(60);
            loop {
                let line = lines_rx
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap_or_else(|e| panic!("nab-mcp did not answer {id}: {e}"));
                let value: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
                if value["id"] == serde_json::json!(id) {
                    return;
                }
            }
        };
        send(
            serde_json::json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
            "protocolVersion":"2025-11-25","capabilities":{},
            "clientInfo":{"name":"robots-test","version":"0"}}}),
        );
        reply(1);
        send(serde_json::json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
        send(
            serde_json::json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{
            "name":"fetch_batch","arguments":{"urls":[site.url("/a"), site.url("/b")]}}}),
        );
        reply(2);
        // The watch poll runs in the server's own background task, so it can
        // reach the site after the batch has answered: wait for every request
        // the gaps below are taken over, then measure all of them.
        let deadline = Instant::now() + Duration::from_secs(60);
        while ["/w", "/a", "/b"]
            .iter()
            .any(|path| !site.paths_after(before).iter().any(|seen| seen == path))
        {
            assert!(
                Instant::now() < deadline,
                "the poll or the batch never reached the site: {:?}",
                site.paths_after(before)
            );
            thread::sleep(Duration::from_millis(50));
        }
        let gaps = site.gaps_after(before);
        assert!(
            gaps.len() >= 3,
            "the server sent too little: {gaps:?} for {:?}",
            site.paths_after(before)
        );
        assert!(
            gaps[0] >= Duration::from_millis(120),
            "requests together: {gaps:?}"
        );
    }

    #[test]
    fn a_robots_txt_that_never_answers_skips_the_poll_and_is_not_an_error() {
        net_only!();
        let site = Site::start(vec![("/robots.txt", robots("")), ("/ok", page("fine"))]);
        let home = Home::new(&site);
        assert!(registered(&home.add(&site.url("/ok"))));
        let pages = site.count("/ok");
        site.set("/robots.txt", Route::Stall);

        let watch = home.poll();
        assert_eq!(site.count("/ok"), pages, "the page was requested");
        assert_eq!(
            watch["consecutive_errors"], 0,
            "a stalled robots.txt is a skip, not an error: {watch}"
        );
    }

    #[test]
    fn a_503_with_a_stalled_body_backs_the_watch_off_at_once() {
        net_only!();
        let site = Site::start(vec![("/robots.txt", robots("")), ("/p", page("fine"))]);
        let home = Home::new(&site);
        assert!(registered(&home.add(&site.url("/p"))));
        site.set("/p", Route::StallBody(503));

        let watch = home.poll();
        assert_eq!(
            watch["consecutive_errors"], 0,
            "the status decides: no body is waited for: {watch}"
        );
        assert!(
            watch["interval_secs"].as_u64().unwrap_or(0) > 1,
            "the interval did not back off: {watch}"
        );
    }

    #[test]
    fn a_redirect_into_a_disallowed_path_is_not_followed() {
        net_only!();
        let site = Site::start(vec![
            ("/robots.txt", robots("")),
            ("/start", Route::Redirect("/private".into())),
            ("/private", page("secret")),
        ]);
        let home = Home::new(&site);
        assert!(registered(&home.add(&site.url("/start"))));
        let (starts, pages) = (site.count("/start"), site.count("/private"));
        site.set("/robots.txt", robots(BLOCK_PRIVATE));

        let watch = home.poll();
        assert_eq!(site.count("/start"), starts + 1);
        assert_eq!(
            site.count("/private"),
            pages,
            "the redirect target was requested"
        );
        assert_eq!(watch["consecutive_errors"], 0);
    }

    /// A page larger than the 10 MiB body cap.
    fn too_big() -> Route {
        Route::Text(200, "text/html", "x".repeat(11 * 1024 * 1024))
    }

    #[test]
    fn a_response_cut_at_the_size_cap_is_not_registered() {
        net_only!();
        let site = Site::start(vec![("/robots.txt", robots("")), ("/big", too_big())]);
        let home = Home::new(&site);
        let out = home.add(&site.url("/big"));
        assert!(!registered(&out), "{}", text(&out));
        assert!(text(&out).contains("larger than"), "{}", text(&out));
        let watches = home.watches();
        assert!(watches.is_empty(), "{watches:?}");
    }

    #[test]
    fn a_poll_cut_at_the_size_cap_keeps_the_snapshot_and_is_reported_as_an_error() {
        net_only!();
        let site = Site::start(vec![("/robots.txt", robots("")), ("/p", page("small"))]);
        let home = Home::new(&site);
        assert!(registered(&home.add(&site.url("/p"))));
        site.set("/p", too_big());

        let watch = home.poll();
        assert_eq!(watch["snapshots"].as_array().map(Vec::len), Some(1));
        assert_eq!(watch["consecutive_errors"], 1, "{watch}");
    }

    #[test]
    fn registering_a_watch_on_a_disallowed_url_is_refused() {
        net_only!();
        let site = Site::start(vec![
            ("/robots.txt", robots(BLOCK_PRIVATE)),
            ("/private", page("secret")),
            ("/ok", page("fine")),
        ]);
        let home = Home::new(&site);
        let refused = home.add(&site.url("/private"));
        assert!(!registered(&refused), "{}", text(&refused));
        assert!(text(&refused).contains("robots.txt"), "{}", text(&refused));
        assert_eq!(site.count("/private"), 0);
        let watches = home.watches();
        assert!(watches.is_empty(), "{watches:?}");

        assert!(registered(&home.add(&site.url("/ok"))));
        assert_eq!(home.watches().len(), 1);
    }
}

// ─── CLI batch ────────────────────────────────────────────────────────────────

mod batch {
    use super::*;
    use std::time::Duration;

    const BLOCK_PRIVATE: &str = "User-agent: nab\nDisallow: /private\n";

    /// Runs `nab fetch --batch` over `urls`; returns whether it exited 0 and
    /// everything it printed.
    fn run_batch(urls: &[String], extra: &[&str]) -> (bool, String) {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("urls.txt");
        std::fs::write(&file, urls.join("\n")).unwrap();
        let mut command = common::nab();
        for name in [
            "HTTPS_PROXY",
            "https_proxy",
            "HTTP_PROXY",
            "http_proxy",
            "ALL_PROXY",
            "all_proxy",
        ] {
            command.env_remove(name);
        }
        let ip = routed_private_ip().expect("a routed private IPv4 address");
        command
            .env_remove("NAB_SSRF_ALLOW_PRIVATE")
            .env("NAB_SSRF_ALLOWLIST", ip.to_string())
            .args(["fetch", "--batch"])
            .arg(&file)
            .args(["--cookies", "none", "--no-save"])
            .args(extra)
            .timeout(Duration::from_secs(60));
        let output = command.output().expect("run nab");
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        (output.status.success(), text)
    }

    #[test]
    fn a_batch_skips_a_disallowed_url_and_reports_it() {
        net_only!();
        let site = Site::start(vec![
            ("/robots.txt", robots(BLOCK_PRIVATE)),
            ("/ok", page("fine")),
            ("/private", page("secret")),
        ]);
        let (ok, text) = run_batch(&[site.url("/ok"), site.url("/private")], &[]);
        assert!(ok, "{text}");
        assert_eq!(site.count("/ok"), 1);
        assert_eq!(
            site.count("/private"),
            0,
            "the disallowed page was requested"
        );
        assert_eq!(
            site.count("/robots.txt"),
            1,
            "one robots.txt request per host"
        );
        assert!(text.contains("skipped (robots.txt)"), "{text}");
        assert!(text.contains("/private"), "{text}");
    }

    #[test]
    fn the_robots_txt_request_carries_none_of_the_callers_headers() {
        net_only!();
        let site = Site::start(vec![("/robots.txt", robots("")), ("/ok", page("fine"))]);
        let (ok, text) = run_batch(
            &[site.url("/ok")],
            &[
                "--add-header",
                "Authorization: Bearer topsecret",
                "--add-header",
                "X-Key: secretkey",
                "--add-header",
                "Cookie: sid=secretcookie",
            ],
        );
        assert!(ok, "{text}");
        // The page request has them: the control.
        let page_headers = site.last_headers("/ok");
        assert!(
            page_headers.contains("authorization: bearer topsecret"),
            "{page_headers}"
        );
        // The policy request carries the User-Agent and nothing of the caller's.
        let robots_headers = site.last_headers("/robots.txt");
        for name in ["authorization", "x-key", "cookie", "secret"] {
            assert!(
                !robots_headers.contains(name),
                "{name} reached robots.txt: {robots_headers}"
            );
        }
    }

    #[test]
    fn a_batch_where_every_url_is_skipped_still_exits_zero() {
        net_only!();
        let site = Site::start(vec![
            ("/robots.txt", robots("User-agent: *\nDisallow: /\n")),
            ("/a", page("a")),
            ("/b", page("b")),
        ]);
        let (ok, text) = run_batch(&[site.url("/a"), site.url("/b")], &[]);
        assert!(ok, "a skip is not a failure: {text}");
        assert_eq!(site.count("/a") + site.count("/b"), 0);
        assert!(text.contains("2 skipped") || text.matches("skipped (robots.txt)").count() == 2);
    }

    #[test]
    fn a_redirect_into_a_disallowed_path_is_not_followed_by_a_batch() {
        net_only!();
        let site = Site::start(vec![
            ("/robots.txt", robots(BLOCK_PRIVATE)),
            ("/start", Route::Redirect("/private".into())),
            ("/private", page("secret")),
        ]);
        let (ok, text) = run_batch(&[site.url("/start")], &[]);
        assert!(ok, "{text}");
        assert_eq!(site.count("/start"), 1);
        assert_eq!(
            site.count("/private"),
            0,
            "the redirect target was requested"
        );
        assert!(text.contains("skipped (robots.txt)"), "{text}");
    }

    #[test]
    fn a_skip_is_a_json_entry_without_a_status() {
        net_only!();
        let site = Site::start(vec![
            ("/robots.txt", robots(BLOCK_PRIVATE)),
            ("/private", page("secret")),
        ]);
        let (ok, text) = run_batch(&[site.url("/private")], &["--format", "json"]);
        assert!(ok, "{text}");
        assert!(text.contains("\"skipped\""), "{text}");
        assert!(text.contains("robots.txt"), "{text}");
        assert_eq!(site.count("/private"), 0);
    }

    #[test]
    fn an_unreachable_robots_txt_skips_the_run_and_says_so() {
        net_only!();
        let site = Site::start(vec![
            ("/robots.txt", Route::Text(500, "text/plain", String::new())),
            ("/ok", page("fine")),
        ]);
        let (ok, text) = run_batch(&[site.url("/ok")], &[]);
        assert!(ok, "{text}");
        assert_eq!(
            site.count("/ok"),
            0,
            "no request while robots.txt is unreachable"
        );
        assert!(text.contains("robots.txt unreachable"), "{text}");
    }

    #[test]
    fn a_batch_obeys_the_nab_group_not_the_watchers() {
        net_only!();
        let site = Site::start(vec![
            (
                "/robots.txt",
                robots("User-agent: nab-watch\nDisallow: /\n"),
            ),
            ("/ok", page("fine")),
        ]);
        let (ok, text) = run_batch(&[site.url("/ok")], &[]);
        assert!(ok, "{text}");
        assert_eq!(site.count("/ok"), 1, "{text}");
    }

    #[test]
    fn a_missing_robots_txt_allows_everything() {
        net_only!();
        let site = Site::start(vec![("/ok", page("fine"))]);
        let (ok, text) = run_batch(&[site.url("/ok")], &[]);
        assert!(ok, "{text}");
        assert_eq!(site.count("/ok"), 1);
        assert_eq!(site.count("/robots.txt"), 1);
    }

    #[test]
    fn a_post_turned_into_a_get_by_a_redirect_stays_a_get_after_a_307() {
        net_only!();
        let site = Site::start(vec![
            ("/robots.txt", robots("")),
            ("/start", Route::Redirect("/mid".into())),
            ("/mid", Route::RedirectWith(307, "/end".into())),
            ("/end", page("done")),
        ]);
        let (ok, text) = run_batch(&[site.url("/start")], &["-X", "POST", "-d", "body=1"]);
        assert!(ok, "{text}");
        let lines = site.request_lines("/end");
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            lines[0].starts_with("GET "),
            "the body was sent again: {lines:?}"
        );
    }

    #[test]
    fn a_head_stays_a_head_across_a_redirect() {
        net_only!();
        let site = Site::start(vec![
            ("/robots.txt", robots("")),
            ("/start", Route::RedirectWith(301, "/end".into())),
            ("/end", page("done")),
        ]);
        let (ok, text) = run_batch(&[site.url("/start")], &["-X", "HEAD"]);
        assert!(ok, "{text}");
        let lines = site.request_lines("/end");
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].starts_with("HEAD "), "{lines:?}");
    }

    #[test]
    fn cookie_and_authorization_do_not_follow_a_redirect_to_another_origin() {
        net_only!();
        let other = Site::start(vec![("/robots.txt", robots("")), ("/end", page("done"))]);
        let site = Site::start(vec![
            ("/robots.txt", robots("")),
            ("/start", Route::Redirect(other.url("/end"))),
        ]);
        let (ok, text) = run_batch(
            &[site.url("/start")],
            &[
                "--add-header",
                "Authorization: Bearer abc",
                "--add-header",
                "Cookie: s=1",
            ],
        );
        assert!(ok, "{text}");
        let first = site.last_headers("/start");
        assert!(
            first.contains("authorization:") && first.contains("cookie:"),
            "{first}"
        );
        let second = other.last_headers("/end");
        assert!(!second.contains("authorization:"), "{second}");
        assert!(!second.contains("cookie:"), "{second}");
    }

    #[test]
    fn a_robots_txt_redirect_into_a_refused_address_is_unreachable() {
        net_only!();
        let site = Site::start(vec![
            (
                "/robots.txt",
                Route::Redirect("http://169.254.169.254/robots.txt".into()),
            ),
            ("/ok", page("fine")),
        ]);
        let (ok, text) = run_batch(&[site.url("/ok")], &[]);
        assert!(ok, "{text}");
        assert_eq!(site.count("/ok"), 0);
        assert!(text.contains("robots.txt unreachable"), "{text}");
    }

    #[test]
    fn an_added_header_replaces_the_one_of_the_same_name() {
        net_only!();
        let site = Site::start(vec![("/robots.txt", robots("")), ("/p", page("fine"))]);
        let (ok, text) = run_batch(&[site.url("/p")], &["--add-header", "User-Agent: my-agent"]);
        assert!(ok, "{text}");
        let sent = site.last_headers("/p");
        assert_eq!(sent.matches("user-agent:").count(), 1, "{sent}");
        assert!(sent.contains("user-agent: my-agent"), "{sent}");
        // The robots.txt request carries the page request's User-Agent.
        let asked = site.last_headers("/robots.txt");
        assert!(asked.contains("user-agent: my-agent"), "{asked}");
    }

    #[test]
    fn the_parallel_limit_covers_the_robots_lookups() {
        net_only!();
        let gauge = Gauge::new(std::time::Duration::from_millis(400));
        let first = Site::start_gauged(
            vec![("/robots.txt", robots("")), ("/p", page("one"))],
            &gauge,
        );
        let second = Site::start_gauged(
            vec![("/robots.txt", robots("")), ("/p", page("two"))],
            &gauge,
        );
        let (ok, text) = run_batch(&[first.url("/p"), second.url("/p")], &["--parallel", "1"]);
        assert!(ok, "{text}");
        assert_eq!(gauge.peak(), 1, "two requests were in flight at once");
    }
}

// ─── Single fetches are unchanged (AC2) ───────────────────────────────────────

mod single {
    use super::*;
    use std::time::Duration;

    #[test]
    fn a_plain_fetch_of_a_disallowed_url_still_fetches_it_and_never_reads_robots_txt() {
        net_only!();
        let ip = routed_private_ip().expect("NAB_NET_TESTS needs a routed private IPv4 address");
        let site = Site::start_on(
            &ip.to_string(),
            vec![
                ("/robots.txt", robots("User-agent: *\nDisallow: /\n")),
                ("/private", page("the disallowed page is still fetched")),
            ],
        );
        let mut command = common::nab();
        for name in [
            "HTTPS_PROXY",
            "https_proxy",
            "HTTP_PROXY",
            "http_proxy",
            "ALL_PROXY",
            "all_proxy",
        ] {
            command.env_remove(name);
        }
        let output = command
            .args([
                "fetch",
                "--cookies",
                "none",
                "--no-save",
                "--allow-private-ip",
            ])
            .arg(format!("{ip}/32"))
            .arg(site.url("/private"))
            .timeout(Duration::from_secs(60))
            .output()
            .expect("run nab");
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(text.contains("still fetched"), "{text}");
        assert_eq!(site.count("/private"), 1);
        assert_eq!(
            site.count("/robots.txt"),
            0,
            "a single fetch reads no robots.txt"
        );
    }
}

// ─── MCP fetch_batch ──────────────────────────────────────────────────────────

mod mcp {
    use super::*;
    use serde_json::{Value, json};
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};

    /// Runs `nab-mcp` over stdio, calls `fetch_batch` on `urls` with `allow`
    /// (one private address) on the SSRF allowlist, and returns the tool result.
    fn fetch_batch(urls: &[String], allow: &str) -> Value {
        fetch_batches(&[urls.to_vec()], allow).remove(0)
    }

    /// As [`fetch_batch`], with every batch sent before any answer is read,
    /// so the calls overlap in one server process.
    fn fetch_batches(batches: &[Vec<String>], allow: &str) -> Vec<Value> {
        let home = tempfile::tempdir().unwrap();
        let mut server = Command::new(env!("CARGO_BIN_EXE_nab-mcp"));
        for name in [
            "HTTPS_PROXY",
            "https_proxy",
            "HTTP_PROXY",
            "http_proxy",
            "ALL_PROXY",
            "all_proxy",
        ] {
            server.env_remove(name);
        }
        let mut child = Reaped(
            server
                .env("HOME", home.path())
                .env("XDG_DATA_HOME", home.path())
                .env_remove("NAB_SSRF_ALLOW_PRIVATE")
                .env("NAB_SSRF_ALLOWLIST", allow)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn nab-mcp"),
        );
        let mut stdin = child.0.stdin.take().unwrap();
        // A reader thread hands over each line, so a silent server fails the
        // test at a deadline instead of hanging it.
        let (lines_tx, lines_rx) = std::sync::mpsc::channel::<String>();
        let stdout = child.0.stdout.take().unwrap();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if lines_tx.send(line).is_err() {
                    break;
                }
            }
        });
        let mut send = |message: Value| {
            writeln!(stdin, "{message}").unwrap();
            stdin.flush().unwrap();
        };
        // An answer for another id is kept for its own `reply`.
        let early = std::cell::RefCell::new(HashMap::<i64, Value>::new());
        let reply = |id: i64| -> Value {
            if let Some(value) = early.borrow_mut().remove(&id) {
                return value;
            }
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
            loop {
                let left = deadline.saturating_duration_since(std::time::Instant::now());
                let line = lines_rx
                    .recv_timeout(left)
                    .unwrap_or_else(|e| panic!("nab-mcp did not answer {id}: {e}"));
                let value: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
                if value["id"] == json!(id) {
                    return value;
                }
                if let Some(other) = value["id"].as_i64() {
                    early.borrow_mut().insert(other, value);
                }
            }
        };
        send(
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
            "protocolVersion":"2025-11-25","capabilities":{},
            "clientInfo":{"name":"robots-test","version":"0"}}}),
        );
        let _ = reply(1);
        send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
        // The ids the calls go out under, in order.
        let ids = 2..2 + i64::try_from(batches.len()).expect("a handful of batches");
        for (id, urls) in ids.clone().zip(batches) {
            send(
                json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{
                "name":"fetch_batch","arguments":{"urls":urls}}}),
            );
        }
        ids.map(|id| reply(id)["result"].clone()).collect()
    }

    /// The structured `results` entry for `url`.
    fn entry<'a>(result: &'a Value, url: &str) -> &'a Value {
        result["structuredContent"]["results"]
            .as_array()
            .unwrap_or_else(|| panic!("no structured results in {result}"))
            .iter()
            .find(|item| item["url"] == json!(url))
            .unwrap_or_else(|| panic!("no entry for {url} in {result}"))
    }

    fn private_site(routes: Vec<(&str, Route)>) -> Option<(Site, String)> {
        if !common::net_tests_enabled() {
            note("skipped: the fixture tests run under NAB_NET_TESTS=1");
            return None;
        }
        let ip = routed_private_ip().expect("NAB_NET_TESTS needs a routed private IPv4 address");
        Some((Site::start_on(&ip.to_string(), routes), ip.to_string()))
    }

    /// The pace one origin is owed between two requests (200 ms), less what
    /// scheduling and the network take off a measured gap.
    const PACE_FLOOR: std::time::Duration = std::time::Duration::from_millis(120);

    #[test]
    fn a_batch_to_one_origin_goes_out_a_pace_apart() {
        let Some((site, ip)) = private_site(vec![
            ("/robots.txt", robots("")),
            ("/a", page("a")),
            ("/b", page("b")),
            ("/c", page("c")),
            ("/d", page("d")),
        ]) else {
            return;
        };
        let urls: Vec<String> = ["/a", "/b", "/c", "/d"].map(|p| site.url(p)).to_vec();
        let _ = fetch_batch(&urls, &ip);
        let gaps = site.gaps_after(0);
        assert_eq!(gaps.len(), 4, "robots.txt and four pages: {gaps:?}");
        assert!(gaps[0] >= PACE_FLOOR, "two requests together: {gaps:?}");
    }

    #[test]
    fn two_overlapping_batches_on_one_origin_are_paced_against_each_other() {
        let Some((site, ip)) = private_site(vec![
            ("/robots.txt", robots("")),
            ("/a", page("a")),
            ("/b", page("b")),
            ("/c", page("c")),
            ("/d", page("d")),
        ]) else {
            return;
        };
        let first = ["/a", "/b"].map(|p| site.url(p)).to_vec();
        let second = ["/c", "/d"].map(|p| site.url(p)).to_vec();
        let _ = fetch_batches(&[first, second], &ip);
        // Each batch asks for robots.txt once: six requests in all.
        let gaps = site.gaps_after(0);
        assert_eq!(gaps.len(), 5, "two robots.txt and four pages: {gaps:?}");
        assert!(gaps[0] >= PACE_FLOOR, "two requests together: {gaps:?}");
    }

    #[test]
    fn the_tool_skips_a_disallowed_url_in_both_result_formats() {
        let Some((site, ip)) = private_site(vec![
            (
                "/robots.txt",
                robots("User-agent: nab\nDisallow: /private\n"),
            ),
            ("/ok", page("fine")),
            ("/private", page("secret")),
        ]) else {
            return;
        };
        let (ok, private) = (site.url("/ok"), site.url("/private"));
        let result = fetch_batch(&[ok.clone(), private.clone()], &ip);
        assert_eq!(site.count("/ok"), 1);
        assert_eq!(
            site.count("/private"),
            0,
            "the disallowed page was requested"
        );
        assert_eq!(site.count("/robots.txt"), 1);
        assert_eq!(entry(&result, &ok)["status"], json!(200));
        let skipped = entry(&result, &private);
        assert_eq!(skipped["skipped"], json!("robots.txt"), "{skipped}");
        assert!(skipped["status"].is_null(), "{skipped}");
        let text = result["content"][0]["text"].as_str().unwrap_or_default();
        assert!(
            text.contains("disallowed by robots.txt"),
            "text format: {text}"
        );
    }

    #[test]
    fn an_unreachable_robots_txt_is_named_in_both_result_formats() {
        let Some((site, ip)) = private_site(vec![
            ("/robots.txt", Route::Text(503, "text/plain", String::new())),
            ("/ok", page("fine")),
        ]) else {
            return;
        };
        let url = site.url("/ok");
        let result = fetch_batch(std::slice::from_ref(&url), &ip);
        assert_eq!(site.count("/ok"), 0);
        assert_eq!(
            entry(&result, &url)["skipped"],
            json!("robots.txt unreachable")
        );
        let text = result["content"][0]["text"].as_str().unwrap_or_default();
        assert!(
            text.contains("robots.txt unreachable"),
            "text format: {text}"
        );
    }
}
