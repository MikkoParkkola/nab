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
/// Chrome's debugging port on this machine. `None` when something else owns
/// the port, in which case the connection check is skipped.
struct DomEndpoint {
    listener: Option<TcpListener>,
}

impl DomEndpoint {
    fn watch() -> Self {
        let listener = TcpListener::bind("127.0.0.1:9222").ok();
        if let Some(listener) = &listener {
            listener.set_nonblocking(true).expect("nonblocking");
        }
        Self { listener }
    }

    fn assert_untouched(&self) {
        match &self.listener {
            Some(listener) => assert!(
                listener.accept().is_err(),
                "the DOM renderer's port was contacted"
            ),
            // Said loudly so a pass that checked nothing about the port shows
            // in the log. Written to the real stderr: the test harness hides
            // `eprintln!` of a passing test.
            None => {
                use std::io::Write as _;
                let _ = writeln!(std::io::stderr(), "SKIPPED 9222 check: port in use");
            }
        }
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

    fn was_used(&self) -> bool {
        // The run has ended; give a late connection no more than this.
        for _ in 0..20 {
            if self.listener.accept().is_ok() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        false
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
    assert!(proxy.was_used(), "the fetch did not go through the proxy");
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
    assert!(proxy.was_used(), "the fetch did not go through the proxy");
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
