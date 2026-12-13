//! MIK-9896: robots.txt on nab's automated paths (batch fetch, watch).
//!
//! A fixture site on a local listener serves pages and a robots.txt and
//! records every request path, so a test can say "this path was never asked
//! for". The watch client and the batch client do not go through the SSRF
//! guard, so loopback works for them; the tests that need the guard use a
//! routed private address instead.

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
        Self::start_on("127.0.0.1", routes)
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

// ─── Watch ────────────────────────────────────────────────────────────────────

mod watch {
    use super::*;
    use nab::watch::WatchManager;
    use nab::watch::poller::poll_one;
    use nab::watch::types::{AddOptions, Watch, WatchEvent, WatchOptions};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use time::OffsetDateTime;

    const BLOCK_PRIVATE: &str = "User-agent: nab-watch\nDisallow: /private\n";

    fn watch_for(url: &str) -> Watch {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        Watch {
            id: format!("rt{:06}", NEXT.fetch_add(1, Ordering::SeqCst)),
            url: url.to_string(),
            selector: None,
            interval_secs: 3600,
            created_at: OffsetDateTime::now_utc(),
            last_check_at: None,
            last_change_at: None,
            last_etag: None,
            last_last_modified: None,
            snapshots: vec![],
            consecutive_errors: 0,
            options: WatchOptions::default(),
        }
    }

    async fn poll(watch: Watch) -> nab::watch::poller::PollResult {
        let dir = tempfile::tempdir().unwrap();
        poll_one(watch, dir.path(), dir.path()).await
    }

    fn skip_text(event: &WatchEvent) -> Option<&str> {
        match event {
            WatchEvent::Error { error, .. } => Some(error),
            _ => None,
        }
    }

    #[tokio::test]
    async fn a_poll_of_a_disallowed_url_makes_no_page_request_and_is_not_an_error() {
        let site = Site::start(vec![
            ("/robots.txt", robots(BLOCK_PRIVATE)),
            ("/private", page("secret")),
        ]);
        let result = poll(watch_for(&site.url("/private"))).await;
        assert_eq!(
            site.count("/private"),
            0,
            "the disallowed page was requested"
        );
        assert_eq!(site.count("/robots.txt"), 1);
        let text = skip_text(&result.event).expect("an error event");
        assert!(text.contains("robots.txt"), "{text}");
        assert_eq!(
            result.updated_watch.consecutive_errors, 0,
            "a skip is not an error"
        );
        assert_eq!(result.updated_watch.interval_secs, 3600, "no back-off");
        assert!(result.updated_watch.last_check_at.is_some());
    }

    #[tokio::test]
    async fn an_allowed_url_is_still_polled() {
        let site = Site::start(vec![
            ("/robots.txt", robots(BLOCK_PRIVATE)),
            ("/ok", page("fine")),
        ]);
        let result = poll(watch_for(&site.url("/ok"))).await;
        assert_eq!(site.count("/ok"), 1);
        assert!(skip_text(&result.event).is_none(), "{:?}", result.event);
    }

    #[tokio::test]
    async fn a_watch_that_stays_disallowed_reports_once() {
        let site = Site::start(vec![
            ("/robots.txt", robots(BLOCK_PRIVATE)),
            ("/private", page("secret")),
        ]);
        let first = poll(watch_for(&site.url("/private"))).await;
        assert!(skip_text(&first.event).is_some());
        let second = poll(first.updated_watch).await;
        assert!(
            matches!(second.event, WatchEvent::Checked { changed: false, .. }),
            "{:?}",
            second.event
        );
        assert_eq!(site.count("/private"), 0);
    }

    #[tokio::test]
    async fn an_unreachable_robots_txt_skips_the_poll_and_is_asked_again_next_time() {
        let site = Site::start(vec![
            ("/robots.txt", Route::Text(503, "text/plain", String::new())),
            ("/ok", page("fine")),
        ]);
        let first = poll(watch_for(&site.url("/ok"))).await;
        let text = skip_text(&first.event).expect("a skip event");
        assert!(text.contains("unreachable"), "{text}");
        assert_eq!(
            site.count("/ok"),
            0,
            "no request while robots.txt is unreachable"
        );
        assert_eq!(first.updated_watch.consecutive_errors, 0);

        site.set("/robots.txt", robots(BLOCK_PRIVATE));
        let second = poll(first.updated_watch).await;
        assert_eq!(
            site.count("/ok"),
            1,
            "the next poll asked again and went ahead"
        );
        assert!(skip_text(&second.event).is_none(), "{:?}", second.event);
    }

    #[tokio::test]
    async fn a_redirect_into_a_disallowed_path_is_not_followed() {
        let site = Site::start(vec![
            ("/robots.txt", robots(BLOCK_PRIVATE)),
            ("/start", Route::Redirect("/private".into())),
            ("/private", page("secret")),
        ]);
        let result = poll(watch_for(&site.url("/start"))).await;
        assert_eq!(site.count("/start"), 1);
        assert_eq!(
            site.count("/private"),
            0,
            "the redirect target was requested"
        );
        let text = skip_text(&result.event).expect("a skip event");
        assert!(text.contains("robots.txt"), "{text}");
        assert!(
            text.contains("/private"),
            "the skip names the target: {text}"
        );
    }

    #[tokio::test]
    async fn registering_a_watch_on_a_disallowed_url_is_refused() {
        let site = Site::start(vec![
            ("/robots.txt", robots(BLOCK_PRIVATE)),
            ("/private", page("secret")),
            ("/ok", page("fine")),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let manager = WatchManager::with_storage_dir(dir.path().join("watches")).unwrap();
        let err = manager
            .add(&site.url("/private"), AddOptions::with_interval(3600))
            .await
            .expect_err("a disallowed URL must not be registered");
        let text = format!("{err:#}");
        assert!(text.contains("robots.txt"), "{text}");
        assert_eq!(site.count("/private"), 0);
        assert!(manager.list().await.is_empty());

        manager
            .add(&site.url("/ok"), AddOptions::with_interval(3600))
            .await
            .expect("an allowed URL registers");
        assert_eq!(manager.list().await.len(), 1);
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
        command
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
    use std::net::{IpAddr, UdpSocket};
    use std::time::Duration;

    /// The machine's routed private IPv4 address, if it has one: a fixture on
    /// it passes the SSRF guard once the test allows that one address.
    fn routed_private_ip() -> Option<IpAddr> {
        let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
        socket.connect("192.0.2.1:9").ok()?; // no packet is sent
        match socket.local_addr().ok()?.ip() {
            IpAddr::V4(ip) if ip.is_private() => Some(IpAddr::V4(ip)),
            _ => None,
        }
    }

    #[test]
    fn a_plain_fetch_of_a_disallowed_url_still_fetches_it_and_never_reads_robots_txt() {
        let Some(ip) = routed_private_ip() else {
            eprintln!("skipped: no routed private address on this machine");
            return;
        };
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
