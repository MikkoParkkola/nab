//! A scripted HTTP proxy for unit tests of the checked request path
//! (MIK-11415): it records every request line it is sent (a `CONNECT` for an
//! https URL, an absolute-form `GET` for an http one) and answers each from a
//! script. It runs on plain threads, off any tokio runtime, so a test can
//! starve a one-worker runtime without starving the proxy. Test code only.

use std::io::{Read, Write};
use std::sync::{Arc, Mutex};

/// A running proxy: the `http://host:port` URL to route through, and the
/// request line of every request it has seen.
pub(crate) struct TestProxy {
    pub(crate) url: String,
    pub(crate) lines: Arc<Mutex<Vec<String>>>,
}

impl TestProxy {
    pub(crate) fn seen(&self) -> Vec<String> {
        self.lines.lock().unwrap().clone()
    }
}

/// Starts a proxy. `script(n, line)` is the whole reply to the `n`th request
/// (counting from 0), whose request line is `line`.
pub(crate) fn serve(script: fn(usize, &str) -> Vec<u8>) -> TestProxy {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let lines = Arc::new(Mutex::new(Vec::new()));
    let record = Arc::clone(&lines);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let record = Arc::clone(&record);
            std::thread::spawn(move || {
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
    });
    TestProxy { url, lines }
}

/// `502 Bad Gateway`: what a script answers a `CONNECT` with when the test
/// only needs to see that one was made.
pub(crate) fn bad_gateway() -> Vec<u8> {
    crate::test_loopback::http_reply("502 Bad Gateway", "", b"")
}
