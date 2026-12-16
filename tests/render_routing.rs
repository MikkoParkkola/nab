//! MIK-11393: the explicit browser render (`nab fetch --render`, `nab browser`)
//! must not go around the caller's proxy choice. Chrome connects on its own, so
//! with a proxy, Tor or a proxy variable set the run refuses before the browser
//! endpoint sees any connection, and names the setting.

mod common;

use std::net::TcpListener;
use std::time::Duration;

use common::nab;
use predicates::prelude::*;

const PROXY_VARS: [&str; 6] = [
    "HTTPS_PROXY",
    "HTTP_PROXY",
    "ALL_PROXY",
    "https_proxy",
    "http_proxy",
    "all_proxy",
];

/// A listener standing in for the CDP endpoint, never accepted from: a client
/// that connects to it shows up in `connected`.
struct FakeCdp {
    listener: TcpListener,
}

impl FakeCdp {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind listener");
        listener.set_nonblocking(true).expect("nonblocking");
        Self { listener }
    }

    fn url(&self) -> String {
        let port = self.listener.local_addr().expect("address").port();
        format!("ws://127.0.0.1:{port}/devtools/browser/none")
    }

    fn connected(&self) -> bool {
        // A connection waits in the backlog until accepted.
        self.listener.accept().is_ok()
    }
}

fn clean_command(cdp: &str) -> common::Nab {
    let mut command = nab();
    for name in PROXY_VARS {
        command.env_remove(name);
    }
    command
        .env("NAB_BROWSER_CDP_WS", cdp)
        .env_remove("NAB_SSRF_ALLOW_PRIVATE")
        .timeout(Duration::from_secs(60));
    command
}

#[test]
fn the_refusal_tells_the_user_to_keep_the_routing_setting_never_to_drop_it() {
    let cdp = FakeCdp::start();
    for (setting, args) in [
        ("--proxy", vec!["--proxy", "http://127.0.0.1:9"]),
        ("--tor", vec!["--tor"]),
    ] {
        let output = clean_command(&cdp.url())
            .args(["fetch", "--render", "--cookies", "none"])
            .args(&args)
            .arg("http://93.184.216.34/")
            .output()
            .expect("run nab");
        let text = String::from_utf8_lossy(&output.stderr).to_string();
        assert!(!output.status.success(), "{text}");
        // The advice keeps the setting: the user repeats the command with
        // only the browser option removed.
        assert!(
            text.contains(&format!("{setting} stays in it")),
            "{setting}: {text}"
        );
        // And it never offers a command without it.
        assert!(!text.contains("plain `nab fetch"), "{text}");
        assert!(!text.contains("goes through it"), "{text}");
    }
}

#[test]
fn render_with_a_proxy_flag_refuses_before_the_browser() {
    let cdp = FakeCdp::start();
    clean_command(&cdp.url())
        .args([
            "fetch",
            "--render",
            "--cookies",
            "none",
            "--proxy",
            "http://127.0.0.1:9",
            "http://93.184.216.34/",
        ])
        .assert()
        .failure()
        .stderr(predicate::str::contains("--proxy"));
    assert!(!cdp.connected(), "the browser endpoint was contacted");
}

#[test]
fn render_with_tor_refuses_before_the_browser() {
    let cdp = FakeCdp::start();
    clean_command(&cdp.url())
        .args([
            "fetch",
            "--render",
            "--cookies",
            "none",
            "--tor",
            "http://93.184.216.34/",
        ])
        .assert()
        .failure()
        .stderr(predicate::str::contains("--tor"));
    assert!(!cdp.connected(), "the browser endpoint was contacted");
}

#[test]
fn render_with_a_proxy_variable_refuses_before_the_browser() {
    let cdp = FakeCdp::start();
    clean_command(&cdp.url())
        .env("HTTPS_PROXY", "http://127.0.0.1:9")
        .args([
            "fetch",
            "--render",
            "--cookies",
            "none",
            "http://93.184.216.34/",
        ])
        .assert()
        .failure()
        .stderr(predicate::str::contains("HTTPS_PROXY"));
    assert!(!cdp.connected(), "the browser endpoint was contacted");
}

#[test]
fn interactive_render_with_a_proxy_variable_refuses_before_the_browser() {
    let cdp = FakeCdp::start();
    clean_command(&cdp.url())
        .env("ALL_PROXY", "socks5://127.0.0.1:9")
        .args([
            "fetch",
            "--interactive",
            "--cookies",
            "none",
            "http://93.184.216.34/",
        ])
        .assert()
        .failure()
        .stderr(predicate::str::contains("ALL_PROXY"));
    assert!(!cdp.connected(), "the browser endpoint was contacted");
}

#[test]
fn nab_browser_with_a_proxy_variable_refuses_before_the_browser() {
    let cdp = FakeCdp::start();
    clean_command(&cdp.url())
        .env("HTTP_PROXY", "http://127.0.0.1:9")
        .args(["browser", "http://93.184.216.34/"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("HTTP_PROXY"));
    assert!(!cdp.connected(), "the browser endpoint was contacted");
}

/// `nab login --browser` drives the caller's own Chrome, which does not follow
/// a proxy variable: it refuses before Chrome's port (9222, hardcoded) is
/// touched. Only in a build with the `browser` feature.
#[cfg(feature = "browser")]
#[test]
fn login_with_the_browser_and_a_proxy_variable_refuses_before_chrome() {
    let dom = DomEndpoint::watch();
    clean_command("ws://127.0.0.1:9/devtools/browser/none")
        .env("HTTPS_PROXY", "http://127.0.0.1:9")
        .args([
            "login",
            "--browser",
            "--cookies",
            "none",
            "http://93.184.216.34/",
        ])
        .assert()
        .failure()
        .stderr(predicate::str::contains(refusal_text("HTTPS_PROXY")));
    dom.assert_untouched();
}

#[test]
fn render_without_a_proxy_still_reaches_the_browser() {
    let cdp = FakeCdp::start();
    // The listener never answers the WebSocket handshake, so the run fails;
    // what matters is that the endpoint was contacted.
    clean_command(&cdp.url())
        .args([
            "fetch",
            "--render",
            "--cookies",
            "none",
            "http://93.184.216.34/",
        ])
        .timeout(Duration::from_secs(8))
        .assert()
        .failure();
    assert!(cdp.connected(), "no proxy is set: the render must start");
}

/// The refusal every browser render gives for a routing setting it cannot
/// honour, as the user reads it.
fn refusal_text(setting: &str) -> String {
    format!("the browser render cannot honour {setting}")
}

/// The endpoint the DOM renderer (`--render-dom`, an X Article) connects to:
/// Chrome's debugging port, 9222, which the renderer hardcodes. One test at a
/// time holds it (`LOCK`), and a test that cannot get the port fails: a check
/// that is skipped when the port is taken would pass without checking.
struct DomEndpoint {
    listener: TcpListener,
    _lock: std::sync::MutexGuard<'static, ()>,
}

static DOM_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

impl DomEndpoint {
    fn watch() -> Self {
        let lock = DOM_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let listener = TcpListener::bind("127.0.0.1:9222").expect(
            "port 9222 is held by another process, most likely a Chrome started with \
             --remote-debugging-port=9222 (or another run of these tests). The DOM \
             renderer always connects to that port, so these tests need it free: quit \
             that Chrome, or run them on a machine without one",
        );
        listener.set_nonblocking(true).expect("nonblocking");
        Self {
            listener,
            _lock: lock,
        }
    }

    fn assert_untouched(&self) {
        assert!(
            self.listener.accept().is_err(),
            "the DOM renderer's port was contacted"
        );
    }
}

#[test]
fn render_dom_with_a_proxy_flag_refuses_before_the_browser() {
    let dom = DomEndpoint::watch();
    clean_command("ws://127.0.0.1:9/devtools/browser/none")
        .args([
            "fetch",
            "--render-dom",
            "--cookies",
            "none",
            "--proxy",
            "http://127.0.0.1:9",
            "http://93.184.216.34/",
        ])
        .assert()
        .failure()
        .stderr(predicate::str::contains(refusal_text("--proxy")));
    dom.assert_untouched();
}

#[test]
fn render_dom_with_tor_refuses_before_the_browser() {
    let dom = DomEndpoint::watch();
    clean_command("ws://127.0.0.1:9/devtools/browser/none")
        .args([
            "fetch",
            "--render-dom",
            "--cookies",
            "none",
            "--tor",
            "http://93.184.216.34/",
        ])
        .assert()
        .failure()
        .stderr(predicate::str::contains(refusal_text("--tor")));
    dom.assert_untouched();
}

#[test]
fn render_dom_with_a_proxy_variable_refuses_before_the_browser() {
    let dom = DomEndpoint::watch();
    clean_command("ws://127.0.0.1:9/devtools/browser/none")
        .env("HTTPS_PROXY", "http://127.0.0.1:9")
        .args([
            "fetch",
            "--render-dom",
            "--cookies",
            "none",
            "http://93.184.216.34/",
        ])
        .assert()
        .failure()
        .stderr(predicate::str::contains(refusal_text("HTTPS_PROXY")));
    dom.assert_untouched();
}

/// A listener standing in for the proxy: the run went through it when a
/// connection is waiting.
struct FakeProxy {
    listener: TcpListener,
}

impl FakeProxy {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind listener");
        listener.set_nonblocking(true).expect("nonblocking");
        Self { listener }
    }

    fn url(&self) -> String {
        format!("http://{}", self.listener.local_addr().expect("address"))
    }

    /// The first request line the run sent to the proxy (for an https URL
    /// through an HTTP proxy, `CONNECT host:443 HTTP/1.1`), or `None` when
    /// nothing came. The run has ended, so a late connection waits at most 2 s;
    /// the read is bounded in size and time.
    fn first_request_line(&self) -> Option<String> {
        use std::io::Read as _;
        for _ in 0..20 {
            if let Ok((mut stream, _)) = self.listener.accept() {
                stream.set_nonblocking(false).expect("blocking");
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .expect("read timeout");
                let mut buffer = [0_u8; 1024];
                let mut filled = 0;
                // Up to the first newline, within 1 KiB and the 2 s read limit.
                while filled < buffer.len() && !buffer[..filled].contains(&b'\n') {
                    match stream.read(&mut buffer[filled..]) {
                        Ok(0) | Err(_) => break,
                        Ok(read) => filled += read,
                    }
                }
                let text = String::from_utf8_lossy(&buffer[..filled]).into_owned();
                return text.lines().next().map(str::to_owned);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        None
    }
}

#[test]
fn an_x_article_with_a_proxy_goes_through_the_proxy_not_the_browser() {
    let dom = DomEndpoint::watch();
    let proxy = FakeProxy::start();
    clean_command("ws://127.0.0.1:9/devtools/browser/none")
        .args([
            "fetch",
            "--cookies",
            "none",
            "--no-save",
            "--proxy",
            &proxy.url(),
            "https://x.com/i/article/1",
        ])
        .assert()
        .failure();
    dom.assert_untouched();
    let line = proxy.first_request_line().unwrap_or_default();
    assert!(
        line.starts_with("CONNECT x.com:443 "),
        "proxy saw: {line:?}"
    );
}

#[test]
fn an_x_article_with_a_proxy_variable_goes_through_the_proxy_not_the_browser() {
    let dom = DomEndpoint::watch();
    let proxy = FakeProxy::start();
    clean_command("ws://127.0.0.1:9/devtools/browser/none")
        .env("HTTPS_PROXY", proxy.url())
        .args([
            "fetch",
            "--cookies",
            "none",
            "--no-save",
            "https://x.com/i/article/1",
        ])
        .assert()
        .failure();
    dom.assert_untouched();
    let line = proxy.first_request_line().unwrap_or_default();
    assert!(
        line.starts_with("CONNECT x.com:443 "),
        "proxy saw: {line:?}"
    );
}

#[test]
fn every_proxy_variable_name_refuses_the_render() {
    for name in PROXY_VARS {
        let cdp = FakeCdp::start();
        clean_command(&cdp.url())
            .env(name, "http://127.0.0.1:9")
            .args([
                "fetch",
                "--render",
                "--cookies",
                "none",
                "http://93.184.216.34/",
            ])
            .assert()
            .failure()
            .stderr(predicate::str::contains(name));
        assert!(
            !cdp.connected(),
            "{name}: the browser endpoint was contacted"
        );
    }
}

#[test]
fn an_empty_or_blank_proxy_variable_is_not_a_proxy() {
    for value in ["", "   "] {
        let cdp = FakeCdp::start();
        clean_command(&cdp.url())
            .env("HTTPS_PROXY", value)
            .args([
                "fetch",
                "--render",
                "--cookies",
                "none",
                "http://93.184.216.34/",
            ])
            .timeout(Duration::from_secs(8))
            .assert()
            .failure();
        assert!(
            cdp.connected(),
            "{value:?} is no proxy: the render must start"
        );
    }
}
