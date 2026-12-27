// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Loopback listener that answers both HTTP/1.1 and an h2c prior-knowledge preface.
//!
//! Watch's initial fetch and the main client (`fetch_batch`, `benchmark`) speak
//! HTTP/1.1 over plain TCP; the h2c prior-knowledge preface is still answered
//! for clients that send it. Both responses are HTTP 200
//! with no `ETag` and no `Last-Modified`. The body can change while the listener runs.

use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";
const FRAME_CAP: usize = 1024 * 1024;

pub struct DualListener {
    addr: SocketAddr,
    body: Arc<Mutex<String>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl DualListener {
    pub fn bind_loopback(body: &str) -> Result<Self, String> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .map_err(|error| format!("premise: listener bind: {error}"))?;
        Self::from_listener(listener, body, false)
    }

    pub fn bind_ip(ip: IpAddr, body: &str) -> Result<Self, String> {
        let listener = TcpListener::bind(SocketAddr::new(ip, 0))
            .map_err(|error| format!("premise: listener bind: {error}"))?;
        Self::from_listener(listener, body, false)
    }

    /// Like [`Self::bind_ip`], but an HTTP/1.1 reply is gzip-encoded on the wire
    /// (`Content-Encoding: gzip`); the h2c path stays plain.
    pub fn bind_gzip_ip(ip: IpAddr, body: &str) -> Result<Self, String> {
        let listener = TcpListener::bind(SocketAddr::new(ip, 0))
            .map_err(|error| format!("premise: listener bind: {error}"))?;
        Self::from_listener(listener, body, true)
    }

    pub fn url(&self) -> String {
        format!("http://{}/", self.addr)
    }

    pub fn set_body(&self, body: &str) {
        *self
            .body
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = body.to_string();
    }

    fn from_listener(listener: TcpListener, body: &str, gzip: bool) -> Result<Self, String> {
        listener
            .set_nonblocking(true)
            .map_err(|error| format!("premise: listener: {error}"))?;
        let addr = listener
            .local_addr()
            .map_err(|error| format!("premise: listener: {error}"))?;
        let body = Arc::new(Mutex::new(body.to_string()));
        let stop = Arc::new(AtomicBool::new(false));
        let body_thread = Arc::clone(&body);
        let stop_thread = Arc::clone(&stop);
        let thread =
            thread::spawn(move || accept_loop(&listener, &body_thread, &stop_thread, gzip));
        Ok(Self {
            addr,
            body,
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for DualListener {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(200));
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn accept_loop(listener: &TcpListener, body: &Mutex<String>, stop: &AtomicBool, gzip: bool) {
    while !stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((socket, _)) => {
                let text = body
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                let _ = socket.set_nonblocking(false);
                let _ = socket.set_read_timeout(Some(Duration::from_secs(5)));
                let _ = socket.set_write_timeout(Some(Duration::from_secs(5)));
                serve(socket, text.as_bytes(), gzip);
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(20));
            }
            Err(_) => break,
        }
    }
}

fn serve(mut socket: TcpStream, body: &[u8], gzip: bool) {
    let mut buf = [0u8; 24];
    let mut filled = 0;
    while filled < PREFACE.len() {
        match socket.read(&mut buf[filled..]) {
            Ok(0) => return,
            Ok(count) => {
                filled += count;
                if !PREFACE.starts_with(&buf[..filled]) {
                    serve_h1(&mut socket, body, gzip);
                    return;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return,
        }
    }
    serve_h2(socket, body);
}

fn serve_h1(socket: &mut TcpStream, body: &[u8], gzip: bool) {
    let mut buf = [0u8; 8192];
    let _ = socket.read(&mut buf);
    let packed;
    let (body, encoding) = if gzip {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        let _ = encoder.write_all(body);
        packed = encoder.finish().unwrap_or_default();
        (packed.as_slice(), "Content-Encoding: gzip\r\n")
    } else {
        (body, "")
    };
    let header = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: text/plain\r\n{encoding}Connection: close\r\n\r\n",
        body.len()
    );
    let _ = socket.write_all(header.as_bytes());
    let _ = socket.write_all(body);
    close_gracefully(socket);
}

/// Closing a socket with unread bytes sends RST, which can discard a response the
/// client has not read yet ("error sending request" after 1 ms). Send FIN, then
/// read until the client closes.
fn close_gracefully(socket: &mut TcpStream) {
    let _ = socket.shutdown(std::net::Shutdown::Write);
    let _ = socket.set_read_timeout(Some(Duration::from_millis(500)));
    let mut sink = [0u8; 4096];
    while matches!(socket.read(&mut sink), Ok(count) if count > 0) {}
}

fn serve_h2(mut socket: TcpStream, body: &[u8]) {
    // `serve` already consumed the preface.
    let _ = socket.write_all(&frame(4, 0, 0, &[]));
    let mut stream_id = 0u32;
    let mut headers_done = false;
    let mut end_stream = false;
    for _ in 0..32 {
        let Some((kind, flags, stream, _payload)) = read_frame(&mut socket) else {
            return;
        };
        if kind == 4 && flags & 0x1 == 0 {
            let _ = socket.write_all(&frame(4, 0x1, 0, &[]));
        }
        if kind == 1 {
            stream_id = stream;
            if flags & 0x4 != 0 {
                headers_done = true;
            }
            if flags & 0x1 != 0 {
                end_stream = true;
            }
        }
        if kind == 9 && flags & 0x4 != 0 {
            headers_done = true;
        }
        if kind == 0 && stream == stream_id && flags & 0x1 != 0 {
            end_stream = true;
        }
        if headers_done && end_stream && stream_id != 0 {
            let _ = socket.write_all(&frame(1, 0x4, stream_id, &[0x88]));
            let _ = socket.write_all(&frame(0, 0x1, stream_id, body));
            close_gracefully(&mut socket);
            return;
        }
    }
}

fn read_frame(socket: &mut TcpStream) -> Option<(u8, u8, u32, Vec<u8>)> {
    let mut head = [0u8; 9];
    read_exact(socket, &mut head).ok()?;
    let length = ((head[0] as usize) << 16) | ((head[1] as usize) << 8) | head[2] as usize;
    if length > FRAME_CAP {
        return None;
    }
    let mut payload = vec![0u8; length];
    if length > 0 {
        read_exact(socket, &mut payload).ok()?;
    }
    let stream = u32::from_be_bytes([head[5], head[6], head[7], head[8]]) & 0x7fff_ffff;
    Some((head[3], head[4], stream, payload))
}

fn frame(kind: u8, flags: u8, stream: u32, payload: &[u8]) -> Vec<u8> {
    let length = u32::try_from(payload.len()).unwrap_or(0x00ff_ffff);
    let encoded = length.to_be_bytes();
    let mut out = Vec::with_capacity(9 + payload.len());
    out.extend_from_slice(&encoded[1..]);
    out.push(kind);
    out.push(flags);
    out.extend_from_slice(&stream.to_be_bytes());
    out.extend_from_slice(payload);
    out
}

fn read_exact(socket: &mut TcpStream, buf: &mut [u8]) -> std::io::Result<()> {
    let mut filled = 0;
    while filled < buf.len() {
        match socket.read(&mut buf[filled..]) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "eof",
                ));
            }
            Ok(count) => filled += count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// The request carries more bytes than `serve_h1` reads, so unread bytes remain
/// when the server closes. An abrupt close then sends RST and the client loses
/// the response; a graceful close delivers it every time.
#[test]
fn response_survives_unread_request_bytes() {
    let listener = DualListener::bind_loopback("batch-body").expect("listener");
    let mut stream = TcpStream::connect(listener.addr).expect("connect");
    let mut request = b"GET / HTTP/1.1\r\nHost: x\r\n\r\n".to_vec();
    request.resize(request.len() + 32 * 1024, b'x');
    stream.write_all(&request).expect("write");
    // Let the server answer, close and reset before the first read.
    thread::sleep(Duration::from_millis(300));
    let mut reply = Vec::new();
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let read = stream.read_to_end(&mut reply);
    let got = reply.len();
    assert!(read.is_ok(), "read after close: {read:?}, got {got} bytes");
    let text = String::from_utf8_lossy(&reply);
    assert!(text.ends_with("batch-body"), "reply was {text:?}");
}

/// Same as above for an h2c prior-knowledge client (the main client no longer
/// sends this): PING frames queued after the request's `END_STREAM` stay unread
/// when the server closes.
#[test]
fn h2_response_survives_unread_frames() {
    let listener = DualListener::bind_loopback("batch-body").expect("listener");
    let mut stream = TcpStream::connect(listener.addr).expect("connect");
    let mut request = PREFACE.to_vec();
    request.extend(frame(4, 0, 0, &[]));
    request.extend(frame(1, 0x5, 1, &[0x82]));
    for _ in 0..2000 {
        request.extend(frame(6, 0, 0, &[0; 8]));
    }
    stream.write_all(&request).expect("write");
    thread::sleep(Duration::from_millis(300));
    let mut reply = Vec::new();
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let read = stream.read_to_end(&mut reply);
    let got = reply.len();
    assert!(
        read.is_ok(),
        "h2 read after close: {read:?}, got {got} bytes"
    );
    assert!(reply.ends_with(b"batch-body"), "reply was {got} bytes");
}
