// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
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
/// a proxy variable: it refuses before Chrome's debugging port (here the
/// test's own endpoint) is touched. Only in a build with the `browser` feature.
#[cfg(feature = "browser")]
#[test]
fn login_with_the_browser_and_a_proxy_variable_refuses_before_chrome() {
    let dom = DomEndpoint::watch();
    dom_command(&dom)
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

/// A stand-in for the browser the DOM render (`--render-dom`, and an X
/// Article link) talks to. It sits on a port the kernel picks, and each run is
/// pointed at it with `NAB_BROWSER_CDP_PORT` (see [`dom_command`]); so no test
/// needs Chrome's usual 9222, which another run, a real Chrome or a sibling
/// test could hold.
struct DomEndpoint {
    cdp: FakeCdp,
}

impl DomEndpoint {
    fn watch() -> Self {
        Self {
            cdp: FakeCdp::start(),
        }
    }

    fn port(&self) -> u16 {
        self.cdp.listener.local_addr().expect("address").port()
    }

    /// Fails, naming the peer, if anything connected to the endpoint.
    fn assert_untouched(&self) {
        if let Ok((_, peer)) = self.cdp.listener.accept() {
            panic!("a client connected to the DOM endpoint: {peer}");
        }
    }
}

/// A run whose DOM render finds `dom` rather than Chrome's usual 9222.
fn dom_command(dom: &DomEndpoint) -> common::Nab {
    let mut command = clean_command("ws://127.0.0.1:9/devtools/browser/none");
    command.env("NAB_BROWSER_CDP_PORT", dom.port().to_string());
    command
}

/// A stand-in for the browser that answers its first connection with an HTTP
/// error at once, so a run ends quickly; the flag tells whether anything
/// connected.
#[cfg(feature = "browser")]
fn answering_endpoint() -> (u16, std::sync::Arc<std::sync::atomic::AtomicBool>) {
    use std::io::Write as _;
    use std::sync::atomic::{AtomicBool, Ordering};

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("address").port();
    let hit = std::sync::Arc::new(AtomicBool::new(false));
    let seen = std::sync::Arc::clone(&hit);
    std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            seen.store(true, Ordering::SeqCst);
            let _ = stream.write_all(
                b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        }
    });
    (port, hit)
}

/// A `--render-dom` run with `NAB_BROWSER_CDP_PORT` set to `port` (an
/// `OsStr`, so a value that is not text can be tried), against a made-up
/// page: it fails, and `stderr` says why.
#[cfg(feature = "browser")]
fn render_dom_run(port: &std::ffi::OsStr) -> std::process::Output {
    let mut run = clean_command("ws://127.0.0.1:9/devtools/browser/none");
    run.env("NAB_BROWSER_CDP_PORT", port);
    run.arg("fetch").arg("--render-dom");
    // No `--cookies none`: `--render-dom` refuses it (it always copies the
    // browser's own cookies), and the run must get as far as the port.
    run.arg("http://93.184.216.34/");
    run.timeout(Duration::from_secs(8))
        .output()
        .expect("run nab")
}

/// With the `browser` feature, `--render-dom` connects to the endpoint that
/// `NAB_BROWSER_CDP_PORT` names, not to 9222.
#[cfg(feature = "browser")]
#[test]
fn render_dom_connects_to_the_port_named_by_nab_browser_cdp_port() {
    let (port, hit) = answering_endpoint();
    let output = render_dom_run(std::ffi::OsStr::new(&port.to_string()));
    assert!(!output.status.success());
    assert!(
        hit.load(std::sync::atomic::Ordering::SeqCst),
        "the run did not connect to the named port"
    );
}

/// A value that is not a port number is refused and named, never replaced by
/// 9222: a run told to use one port must not quietly use another.
#[cfg(feature = "browser")]
#[test]
fn render_dom_refuses_a_malformed_nab_browser_cdp_port() {
    for bad in ["", "  ", "0", "70000", "abc"] {
        let output = render_dom_run(std::ffi::OsStr::new(bad));
        let text = String::from_utf8_lossy(&output.stderr).to_string();
        assert!(!output.status.success(), "{bad:?}: {text}");
        assert!(text.contains("NAB_BROWSER_CDP_PORT"), "{bad:?}: {text}");
    }
}

/// The same for a value that is not text at all.
#[cfg(all(feature = "browser", unix))]
#[test]
fn render_dom_refuses_a_nab_browser_cdp_port_that_is_not_text() {
    use std::os::unix::ffi::OsStrExt as _;

    let output = render_dom_run(std::ffi::OsStr::from_bytes(&[0xff, 0xfe]));
    let text = String::from_utf8_lossy(&output.stderr).to_string();
    assert!(!output.status.success(), "{text}");
    assert!(text.contains("NAB_BROWSER_CDP_PORT"), "{text}");
}

#[test]
fn render_dom_with_a_proxy_flag_refuses_before_the_browser() {
    let dom = DomEndpoint::watch();
    dom_command(&dom)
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
    dom_command(&dom)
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
    dom_command(&dom)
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
    dom_command(&dom)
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
    dom_command(&dom)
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

/// MIK-11450 UPB.8 (PR 577): an X Article link, which renders on its own
/// without `--render-dom`, connects to the endpoint that
/// `NAB_BROWSER_CDP_PORT` names, not to 9222.
#[cfg(feature = "browser")]
#[test]
fn an_x_article_render_connects_to_the_port_named_by_nab_browser_cdp_port() {
    let (port, hit) = answering_endpoint();
    let output = clean_command("ws://127.0.0.1:9/devtools/browser/none")
        .env("NAB_BROWSER_CDP_PORT", port.to_string())
        .args(["fetch", "--cookies", "none", "https://x.com/i/article/1"])
        .timeout(Duration::from_secs(8))
        .output()
        .expect("run nab");
    assert!(!output.status.success());
    assert!(
        hit.load(std::sync::atomic::Ordering::SeqCst),
        "the article render did not connect to the named port"
    );
}

/// The same for `nab login --browser`. A stand-in `op` (named by `NAB_OP_BIN`)
/// says 1Password is there, so the command reaches the browser step, which
/// runs before any request to the site.
#[cfg(all(feature = "browser", unix))]
#[test]
fn login_with_the_browser_connects_to_the_port_named_by_nab_browser_cdp_port() {
    let (port, hit) = answering_endpoint();
    let dir = tempfile::tempdir().expect("a directory for the stand-in op");
    let op = dir.path().join("op");
    common::write_executable(&op, "#!/bin/sh\nexit 0\n");
    let output = clean_command("ws://127.0.0.1:9/devtools/browser/none")
        .env("NAB_BROWSER_CDP_PORT", port.to_string())
        .env("NAB_OP_BIN", &op)
        .args([
            "login",
            "--browser",
            "--cookies",
            "none",
            "https://93.184.216.34/",
        ])
        .timeout(Duration::from_secs(8))
        .output()
        .expect("run nab");
    assert!(!output.status.success());
    assert!(
        hit.load(std::sync::atomic::Ordering::SeqCst),
        "the login did not connect to the named port: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}
