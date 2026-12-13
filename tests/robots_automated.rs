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
}

/// A site on a local listener.
struct Site {
    addr: SocketAddr,
    routes: Arc<Mutex<HashMap<String, Route>>>,
    hits: Arc<Mutex<Vec<String>>>,
}

impl Site {
    fn start(routes: Vec<(&str, Route)>) -> Self {
        let ip = routed_private_ip().expect("NAB_NET_TESTS needs a routed private IPv4 address");
        Self::start_on(&ip.to_string(), routes)
    }

    fn start_on(ip: &str, routes: Vec<(&str, Route)>) -> Self {
        let listener = TcpListener::bind((ip, 0)).expect("bind fixture site");
        let addr = listener.local_addr().expect("fixture address");
        let table: HashMap<String, Route> = routes
            .into_iter()
            .map(|(path, route)| (path.to_string(), route))
            .collect();
        let routes = Arc::new(Mutex::new(table));
        let hits = Arc::new(Mutex::new(Vec::new()));
        let (served_routes, served_hits) = (Arc::clone(&routes), Arc::clone(&hits));
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (routes, hits) = (Arc::clone(&served_routes), Arc::clone(&served_hits));
                thread::spawn(move || answer(stream, &routes, &hits));
            }
        });
        Self { addr, routes, hits }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    /// How many requests asked for exactly `path`.
    fn count(&self, path: &str) -> usize {
        self.hits
            .lock()
            .unwrap()
            .iter()
            .filter(|p| *p == path)
            .count()
    }

    fn set(&self, path: &str, route: Route) {
        self.routes.lock().unwrap().insert(path.to_string(), route);
    }
}

fn answer(
    mut stream: std::net::TcpStream,
    routes: &Mutex<HashMap<String, Route>>,
    hits: &Mutex<Vec<String>>,
) {
    let mut buffer = [0_u8; 4096];
    let mut request = Vec::new();
    while !request.windows(4).any(|w| w == b"\r\n\r\n") {
        match stream.read(&mut buffer) {
            Ok(0) | Err(_) => return,
            Ok(n) => request.extend_from_slice(&buffer[..n]),
        }
    }
    let text = String::from_utf8_lossy(&request).into_owned();
    let path = text.split_whitespace().nth(1).unwrap_or("/").to_string();
    hits.lock().unwrap().push(path.clone());
    let route = routes.lock().unwrap().get(&path).cloned();
    let response = match route {
        Some(Route::Text(status, content_type, body)) => format!(
            "HTTP/1.1 {status} X\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\
             Connection: close\r\n\r\n{body}",
            body.len()
        ),
        Some(Route::Redirect(location)) => format!(
            "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\n\
             Connection: close\r\n\r\n"
        ),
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
    };
}

/// A skip notice on stderr; a failed write is not a test failure.
fn note(text: &str) {
    let _ = writeln!(std::io::stderr(), "{text}");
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
            self.command(env!("CARGO_BIN_EXE_nab"))
                .args(args)
                .output()
                .expect("run nab")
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
            if let Some(left) = Duration::from_millis(1300).checked_sub(self.since.elapsed()) {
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
        assert!(home.watches().is_empty());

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
        let home = tempfile::tempdir().unwrap();
        let mut child = Reaped(
            Command::new(env!("CARGO_BIN_EXE_nab-mcp"))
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
        let mut lines = BufReader::new(child.0.stdout.take().unwrap()).lines();
        let mut send = |message: Value| {
            writeln!(stdin, "{message}").unwrap();
            stdin.flush().unwrap();
        };
        let mut reply = |id: i64| -> Value {
            for line in lines.by_ref() {
                let value: Value = serde_json::from_str(&line.unwrap()).unwrap_or(Value::Null);
                if value["id"] == json!(id) {
                    return value;
                }
            }
            panic!("nab-mcp closed before answering {id}");
        };
        send(
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
            "protocolVersion":"2025-11-25","capabilities":{},
            "clientInfo":{"name":"robots-test","version":"0"}}}),
        );
        let _ = reply(1);
        send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
        send(
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{
            "name":"fetch_batch","arguments":{"urls":urls}}}),
        );
        let answer = reply(2);
        answer["result"].clone()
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
