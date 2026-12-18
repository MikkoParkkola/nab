//! MIK-11460: `nab fetch --render --links` and `nab fetch --interactive --links`
//! on a real headless Chrome print the page's links as rows `[label](destination)`,
//! a blank line and a count line, and a token budget cuts the rows, not the page.
//!
//! The Chrome binary comes from the environment variable `NAB_TEST_CHROME`. The
//! page is served on the machine's routed, non-loopback address: nab never
//! allows loopback, and the render sends Chrome's traffic through nab's own
//! proxy (`proxied_context_params` in `src/render_session.rs`). Every test is
//! ignored; run each by its exact name.

mod common;

use std::io::{Read as _, Write as _};
use std::net::{IpAddr, Ipv4Addr, TcpListener, TcpStream, UdpSocket};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use common::bench::PROXY_ENV_VARS;
use common::nab;

/// The machine's routed IPv4 address, and the `NAB_SSRF_ALLOWLIST` value that
/// admits it when it is private or carrier-grade NAT (`None` when public).
fn routed_address() -> (Ipv4Addr, Option<String>) {
    let socket = UdpSocket::bind("0.0.0.0:0").expect("premise: bind a UDP socket");
    // A UDP connect sends nothing; it only asks the OS which address routes out.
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
    let relaxable = v4.is_private() || (first == 100 && (second & 0xc0) == 64);
    if relaxable {
        (v4, Some(v4.to_string()))
    } else {
        (v4, None)
    }
}

/// Answers every request with one fixed HTML page, on the routed address.
struct PageServer {
    url: String,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl PageServer {
    fn start(ip: Ipv4Addr, body: &str) -> Self {
        let listener = TcpListener::bind((ip, 0)).expect("bind the page server");
        listener
            .set_nonblocking(true)
            .expect("non-blocking listener");
        let port = listener.local_addr().expect("listener address").port();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let body = body.to_owned();
        let thread = thread::spawn(move || {
            while !flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        // Chrome may open idle connections: one thread each, so
                        // none holds up the others.
                        let page = body.clone();
                        thread::spawn(move || answer(stream, &page));
                    }
                    Err(_) => thread::sleep(Duration::from_millis(20)),
                }
            }
        });
        Self {
            url: format!("http://{ip}:{port}/page"),
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for PageServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Reads one request and writes `body` as an HTML response.
fn answer(mut stream: TcpStream, body: &str) {
    // A socket accepted from a non-blocking listener may inherit that mode.
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut request = Vec::new();
    let mut chunk = [0_u8; 1024];
    while !request.windows(4).any(|window| window == b"\r\n\r\n") {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(count) => request.extend_from_slice(&chunk[..count]),
        }
    }
    if request.is_empty() {
        return;
    }
    // DIAGNOSTIC (proof ref only): /start redirects to /page.
    if request.starts_with(b"GET /start") {
        let _ = stream.write_all(
            b"HTTP/1.1 302 Found\r\nLocation: /page\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
        return;
    }
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body.as_bytes());
}

/// A throwaway headless Chrome, killed when dropped.
struct Chrome {
    child: Child,
    _profile: tempfile::TempDir,
    ws: String,
}

impl Chrome {
    // A copy of `launch_test_chrome` in src/browser.rs, which a bin-level test cannot call; a change to one is carried to the other.
    fn launch() -> Self {
        let binary = std::env::var("NAB_TEST_CHROME")
            .expect("set NAB_TEST_CHROME to a Chrome or Chromium binary");
        let profile = tempfile::tempdir().expect("chrome profile dir");
        let stderr_path = profile.path().join("chrome-stderr.log");
        let stderr = std::fs::File::create(&stderr_path).expect("chrome stderr file");
        let mut child = Command::new(binary)
            .arg("--headless=new")
            .arg("--remote-debugging-port=0")
            .arg(format!("--user-data-dir={}", profile.path().display()))
            .args(["--no-first-run", "--disable-extensions", "--disable-gpu"])
            .arg("--no-sandbox")
            .arg("about:blank")
            .stdout(Stdio::null())
            .stderr(stderr)
            .spawn()
            .expect("launch chrome");
        let active = profile.path().join("DevToolsActivePort");
        for _ in 0..50 {
            // Line 1 is the port Chrome bound, line 2 the websocket path.
            if let Ok(text) = std::fs::read_to_string(&active) {
                let mut lines = text.lines();
                if let (Some(port), Some(path)) = (lines.next(), lines.next()) {
                    return Self {
                        child,
                        _profile: profile,
                        ws: format!("ws://127.0.0.1:{}{}", port.trim(), path.trim()),
                    };
                }
            }
            thread::sleep(Duration::from_millis(200));
        }
        let _ = child.kill();
        let _ = child.wait();
        let log = std::fs::read_to_string(&stderr_path).unwrap_or_default();
        panic!("chrome gave no DevToolsActivePort in 10 s; its stderr:\n{log}");
    }
}

impl Drop for Chrome {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Serves `page`, starts Chrome and runs `nab fetch <flag> --links` on the page
/// with `extra` arguments; returns `(stdout, stderr)` of a successful run.
fn run(page: &str, extra: &[&str], flag: &str) -> (String, String) {
    run_at(page, extra, flag, "/page")
}

fn run_at(page: &str, extra: &[&str], flag: &str, path: &str) -> (String, String) {
    let (ip, allowance) = routed_address();
    let server = PageServer::start(ip, page);
    let chrome = Chrome::launch();
    let mut command = nab();
    for name in PROXY_ENV_VARS {
        command.env_remove(name);
    }
    if let Some(value) = allowance {
        command.env("NAB_SSRF_ALLOWLIST", value);
    } else {
        command.env_remove("NAB_SSRF_ALLOWLIST");
    }
    command
        .timeout(Duration::from_secs(120))
        .args(["fetch", flag, "--links", "--cookies", "none", "--no-save"])
        .args(["--browser-cdp-url", &chrome.ws])
        .args(extra)
        .arg(server.url.replace("/page", path));
    let output = command.output().expect("run nab");
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(output.status.success(), "nab failed:\n{stderr}\n{stdout}");
    (stdout, stderr)
}

/// Whether `text` has `wanted` as a whole line.
fn has_line(text: &str, wanted: &str) -> bool {
    text.lines().any(|line| line == wanted)
}

/// The link rows and the count line of `stdout`, in order. A status line
/// carries timing, so whole outputs are never compared.
fn list_part(stdout: &str) -> Vec<&str> {
    stdout
        .lines()
        .filter(|line| line.starts_with('[') || (line.starts_with('(') && line.contains(" links")))
        .collect()
}

#[test]
#[ignore = "needs NAB_TEST_CHROME and a non-loopback interface; run by exact name"]
fn render_links_lists_the_links_and_not_the_page() {
    let page = "<html><head><title>A page</title></head><body>\n\
        <h1>The distinctive heading sentence of this page</h1>\n\
        <p>Some ordinary words.</p>\n\
        <p>See <a href=\"https://docs.invalid/one\">One link</a> and \
        <a href=\"https://docs.invalid/two\">Two\nlines</a>.</p>\n\
        </body></html>";
    let heading = "The distinctive heading sentence of this page";
    let (stdout, stderr) = run(page, &["--format", "compact"], "--render");
    assert!(
        has_line(&stdout, "[One link](https://docs.invalid/one)"),
        "{stdout}"
    );
    assert!(
        has_line(&stdout, "[Two lines](https://docs.invalid/two)"),
        "{stdout}"
    );
    assert!(has_line(&stdout, "(2 links)"), "{stdout}");
    assert!(!stdout.contains(heading), "{stdout}");
    assert!(
        !stderr.lines().any(|line| line.starts_with("[truncated")),
        "{stderr}"
    );
    let first = list_part(&stdout);

    let (alias, _) = run(page, &["--format", "compact"], "--interactive");
    assert_eq!(list_part(&alias), first, "--interactive: {alias}");
    assert!(!alias.contains(heading), "{alias}");

    let (default, _) = run(page, &[], "--render");
    assert_eq!(list_part(&default), first, "default format: {default}");
    assert!(!default.contains(heading), "{default}");
}

#[test]
#[ignore = "DIAGNOSTIC proof ref only"]
fn diag_render_after_a_redirect() {
    let page =
        "<html><body><p>See <a href=\"https://docs.invalid/one\">One link</a>.</p></body></html>";
    let (stdout, _) = run_at(page, &["--format", "compact"], "--render", "/start");
    assert!(
        has_line(&stdout, "[One link](https://docs.invalid/one)"),
        "{stdout}"
    );
}

#[test]
#[ignore = "needs NAB_TEST_CHROME and a non-loopback interface; run by exact name"]
fn render_links_of_a_page_without_links_says_zero() {
    let sentence = "Plain words and no anchors at all.";
    let page = format!("<html><body><p>{sentence}</p></body></html>");
    let (stdout, _) = run(&page, &["--format", "compact"], "--render");
    assert!(has_line(&stdout, "(0 links)"), "{stdout}");
    assert!(!stdout.contains(sentence), "{stdout}");
}

/// Tokens of the printed row of link `n`: its bytes and a newline, four to a
/// token, rounded up (`estimate_tokens` in `src/content/budget.rs`).
fn row_cost(n: usize) -> usize {
    (format!("[Link {n}](https://docs.invalid/p{n})").len() + 1).div_ceil(4)
}

#[test]
#[ignore = "needs NAB_TEST_CHROME and a non-loopback interface; run by exact name"]
fn render_links_budget_cuts_the_rows_and_says_how_many() {
    use std::fmt::Write as _;

    let mut page = String::from("<html><body>\n\n");
    for n in 1..=200 {
        let _ = write!(
            page,
            "<p><a href=\"https://docs.invalid/p{n}\">Link {n}</a> and some words.</p>\n\n"
        );
    }
    page.push_str("</body></html>");
    let (stdout, stderr) = run(
        &page,
        &["--format", "compact", "--max-output-tokens", "300"],
        "--render",
    );
    let shown = stdout
        .lines()
        .filter(|line| line.starts_with("[Link "))
        .count();
    assert!(shown > 0 && shown < 200, "{shown} rows: {stdout}");
    assert!(
        has_line(&stdout, &format!("(200 links, {shown} shown)")),
        "{stdout}"
    );

    // 300 tokens less the 20% output headroom.
    let ceiling = 240;
    let cost: usize = (1..=shown).map(row_cost).sum();
    assert!(cost <= ceiling, "{shown} rows cost {cost}, over {ceiling}");
    assert!(
        cost + row_cost(shown + 1) > ceiling,
        "row {} would fit",
        shown + 1
    );

    let cuts: Vec<&str> = stderr
        .lines()
        .filter(|line| line.starts_with("[truncated: shown "))
        .collect();
    let total: usize = (1..=200).map(row_cost).sum();
    assert_eq!(
        cuts,
        [format!("[truncated: shown {cost} of {total} tokens]")],
        "{stderr}"
    );
}
