// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Loopback servers for unit tests of the library (MIK-11469): a canned reply,
//! and a body that never ends. Test code only, crate-private.

use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// The raw head of each request a server saw.
pub(crate) type Heads = Arc<Mutex<Vec<String>>>;

/// A whole HTTP response with an honest `Content-Length`.
pub(crate) fn http_reply(status: &str, headers: &str, body: &[u8]) -> Vec<u8> {
    let mut reply = format!(
        "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    reply.extend_from_slice(body);
    reply
}

/// Reads one request head from `stream` (up to the blank line).
fn read_head(stream: &mut std::net::TcpStream) -> String {
    let mut raw = Vec::new();
    let mut chunk = [0u8; 512];
    while !raw.windows(4).any(|w| w == b"\r\n\r\n") {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => raw.extend_from_slice(&chunk[..n]),
        }
    }
    String::from_utf8_lossy(&raw).into_owned()
}

/// A local server on a background thread that answers every request with
/// `reply` (a whole HTTP response). Returns the port and the raw head of each
/// request.
pub(crate) fn serve_reply(reply: Vec<u8>) -> (u16, Heads) {
    serve_with(move |_| reply.clone())
}

/// [`serve_reply`] where the answer is made from the raw head of the request.
pub(crate) fn serve_with(answer: impl Fn(&str) -> Vec<u8> + Send + 'static) -> (u16, Heads) {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Heads::default();
    let record = Heads::clone(&seen);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let head = read_head(&mut stream);
            let reply = answer(&head);
            record.lock().unwrap().push(head);
            let _ = stream.write_all(&reply);
        }
    });
    (port, seen)
}

/// A local server whose answer has NO `Content-Length` (chunked) and never
/// ends: it sends exactly `bytes` bytes of body and then keeps the connection
/// open without a last chunk. A reader that counts as it reads sees the cap
/// pass (or the exact cap, then silence) before any end of body; one that
/// waits for the end of the body waits forever. Returns the port and a flag
/// that turns true once all `bytes` bytes have been written.
pub(crate) fn serve_stalling(bytes: usize) -> (u16, Arc<AtomicBool>) {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let written = Arc::new(AtomicBool::new(false));
    let done = Arc::clone(&written);
    std::thread::spawn(move || {
        // Connections are kept open, answer unfinished, for the life of the
        // test process.
        let mut kept_open = Vec::new();
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let _ = read_head(&mut stream);
            let head =
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nTransfer-Encoding: chunked\r\n\r\n";
            if stream.write_all(head.as_bytes()).is_err() {
                continue;
            }
            let block = vec![b'x'; 64 * 1024];
            let mut left = bytes;
            while left > 0 {
                let take = left.min(block.len());
                let frame = format!("{take:x}\r\n");
                if stream.write_all(frame.as_bytes()).is_err()
                    || stream.write_all(&block[..take]).is_err()
                    || stream.write_all(b"\r\n").is_err()
                {
                    break;
                }
                left -= take;
            }
            if left == 0 {
                done.store(true, Ordering::SeqCst);
            }
            kept_open.push(stream);
        }
    });
    (port, written)
}
