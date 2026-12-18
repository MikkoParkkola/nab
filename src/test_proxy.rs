//! A scripted HTTP proxy for unit tests of the checked request path
//! (MIK-11415): it records every request line it is sent (a `CONNECT` for an
//! https URL, an absolute-form `GET` for an http one) and answers each from a
//! script. It runs on plain threads, off any tokio runtime, so a test can
//! starve a one-worker runtime without starving the proxy. The accept thread
//! stops when the proxy is dropped. Test code only.

use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// A running proxy: the `http://host:port` URL to route through, and the
/// request line of every request it has seen.
pub(crate) struct TestProxy {
    pub(crate) url: String,
    lines: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    accepter: Option<std::thread::JoinHandle<()>>,
}

impl TestProxy {
    /// The request line of every request seen so far, in order.
    pub(crate) fn seen(&self) -> Vec<String> {
        self.lines.lock().unwrap().clone()
    }

    /// A guarded client that follows redirects and routes every request
    /// through this proxy, under the strictest SSRF policy.
    pub(crate) fn guarded_client(&self) -> crate::http_client::AcceleratedClient {
        crate::http_client::AcceleratedClient::new_guarded(
            crate::ssrf::SsrfPolicy::deny_all(),
            crate::http_client::Redirects::Follow,
            &crate::http_client::Route::Proxy(self.url.clone()),
        )
        .expect("guarded client")
    }
}

impl Drop for TestProxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(accepter) = self.accepter.take() {
            let _ = accepter.join();
        }
    }
}

/// Starts a proxy. `script(n, line)` is the whole reply to the `n`th request
/// (counting from 0), whose request line is `line`.
pub(crate) fn serve(script: fn(usize, &str) -> Vec<u8>) -> TestProxy {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let lines = Arc::new(Mutex::new(Vec::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let accepter = {
        let (record, stop) = (Arc::clone(&lines), Arc::clone(&stop));
        std::thread::spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => answer(stream, &record, script),
                    Err(_) => std::thread::sleep(Duration::from_millis(5)),
                }
            }
        })
    };
    TestProxy {
        url,
        lines,
        stop,
        accepter: Some(accepter),
    }
}

/// Reads one request head, records its request line and writes the reply, on
/// a thread of its own so a slow client cannot hold up the next one.
fn answer(
    mut stream: std::net::TcpStream,
    record: &Arc<Mutex<Vec<String>>>,
    script: fn(usize, &str) -> Vec<u8>,
) {
    let record = Arc::clone(record);
    std::thread::spawn(move || {
        let _ = stream.set_nonblocking(false);
        let mut head = Vec::new();
        let mut chunk = [0_u8; 512];
        while !head.windows(4).any(|w| w == b"\r\n\r\n") {
            match stream.read(&mut chunk) {
                Ok(0) | Err(_) => return,
                Ok(n) => head.extend_from_slice(&chunk[..n]),
            }
        }
        let text = String::from_utf8_lossy(&head);
        let line = text.lines().next().unwrap_or_default().to_owned();
        let n = {
            let mut seen = record.lock().unwrap();
            seen.push(line.clone());
            seen.len() - 1
        };
        let _ = stream.write_all(&script(n, &line));
    });
}

/// `502 Bad Gateway`: what a script answers a `CONNECT` with when the test
/// only needs to see that one was made.
pub(crate) fn bad_gateway() -> Vec<u8> {
    crate::test_loopback::http_reply("502 Bad Gateway", "", b"")
}

/// Whether `error`, or anything it wraps, is an SSRF refusal: the answer a
/// denied first URL or redirect hop must give, not any failure at all.
pub(crate) fn is_ssrf_refusal(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<crate::error::NabError>(),
            Some(crate::error::NabError::SsrfBlocked(_))
        )
    })
}
