// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! A local forward proxy for hermetic tests (MIK-9961).
//!
//! nab's SSRF guard refuses loopback, so a test fetches a logical public
//! origin ([`ORIGIN_HOST`]) with `--proxy` pointing at this listener. Nothing
//! is ever sent to the origin. [`Bench::routed`] answers by request path;
//! anything it does not map gets a 599 and is recorded, so a test that tries
//! to leave the bench fails in [`Bench::assert_no_unmapped`].
//!
//! One request per connection (`Connection: close`), a read timeout, and the
//! listener shuts down when the [`Bench`] is dropped. [`Bench::routed`] answers
//! 405 (recorded as unmapped) to anything but `GET`; a generic handler sees
//! every method. A malformed, truncated or timed-out request, a failed write
//! and (on [`Bench::one_shot`]) a second request are failures that
//! [`Bench::wait_for_requests`], [`Bench::settle`] and [`Bench::assert_clean`]
//! report. Routes match path only; a test that cares about the query reads it
//! from [`Bench::requests`].

#![allow(dead_code)]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// The logical public origin: an IP literal, so no DNS is involved.
pub const ORIGIN_HOST: &str = "93.184.216.34";
/// [`ORIGIN_HOST`] as an `http` origin.
pub const ORIGIN_URL: &str = "http://93.184.216.34";

/// Every proxy variable a child must not inherit when a test sets its own.
pub const PROXY_ENV_VARS: [&str; 8] = [
    "HTTP_PROXY",
    "http_proxy",
    "HTTPS_PROXY",
    "https_proxy",
    "ALL_PROXY",
    "all_proxy",
    "NO_PROXY",
    "no_proxy",
];

// A bound that only catches a hang: a gate host under load ran this suite about
// 7x slower than usual (see PROXY_ACCEPT_TIMEOUT in cli_fetch.rs).
const READ_TIMEOUT: Duration = Duration::from_secs(90);
const MAX_REQUEST: usize = 1024 * 1024;

/// Answers one request (its full text) with the bytes of an HTTP response.
pub type Handler = Arc<dyn Fn(&str) -> Vec<u8> + Send + Sync>;

/// An HTTP response with a body and `Connection: close`.
pub fn http_bytes_response(status: &str, content_type: Option<&str>, body: &[u8]) -> Vec<u8> {
    let content_type_line = content_type
        .map(|content_type| format!("Content-Type: {content_type}\r\n"))
        .unwrap_or_default();
    let head = format!(
        "HTTP/1.1 {status}\r\n{content_type_line}Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let mut response = head.into_bytes();
    response.extend_from_slice(body);
    response
}

/// One mapped page: the request path (no query) and its reply.
pub struct Route {
    pub path: &'static str,
    pub status: &'static str,
    pub content_type: Option<&'static str>,
    pub body: Vec<u8>,
}

impl Route {
    pub fn html(path: &'static str, body: impl Into<Vec<u8>>) -> Self {
        Self::ok(path, "text/html; charset=utf-8", body)
    }

    pub fn ok(path: &'static str, content_type: &'static str, body: impl Into<Vec<u8>>) -> Self {
        Self {
            path,
            status: "200 OK",
            content_type: Some(content_type),
            body: body.into(),
        }
    }
}

/// The proxy: a listener thread, a request log and the failures it saw.
pub struct Bench {
    addr: SocketAddr,
    listener: Arc<TcpListener>,
    handler: Handler,
    once: bool,
    log: Arc<Mutex<Vec<String>>>,
    unmapped: Arc<Mutex<Vec<String>>>,
    failures: Arc<Mutex<Vec<String>>>,
    /// Connections accepted; `done` counts the ones answered.
    accepted: Arc<AtomicUsize>,
    done: Arc<AtomicUsize>,
    /// Held across each accept and its count, so a connection taken off the
    /// queue by the accept thread is counted before [`Bench::drain`] looks.
    accept_lock: Arc<Mutex<()>>,
    stop: Arc<AtomicBool>,
    accept: Option<JoinHandle<()>>,
}

impl Bench {
    /// A proxy that answers every request with `handler`.
    pub fn with_handler(handler: Handler) -> Self {
        Self::start(handler, false, Arc::default())
    }

    /// A proxy for a test that makes exactly one request: any later request
    /// is answered 503 and recorded as a failure the waiter sees.
    pub fn one_shot(handler: Handler) -> Self {
        Self::start(handler, true, Arc::default())
    }

    /// `failures` is shared so a handler can record a malformed request.
    fn start(handler: Handler, once: bool, failures: Arc<Mutex<Vec<String>>>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind the local bench proxy");
        listener
            .set_nonblocking(true)
            .expect("make the bench listener nonblocking");
        let addr = listener.local_addr().expect("bench proxy address");
        let mut bench = Self {
            addr,
            listener: Arc::new(listener),
            handler,
            once,
            log: Arc::default(),
            unmapped: Arc::default(),
            failures,
            accepted: Arc::default(),
            done: Arc::default(),
            accept_lock: Arc::default(),
            stop: Arc::default(),
            accept: None,
        };
        let shared = (
            Arc::clone(&bench.listener),
            Arc::clone(&bench.handler),
            [Arc::clone(&bench.log), Arc::clone(&bench.failures)],
            [Arc::clone(&bench.accepted), Arc::clone(&bench.done)],
            Arc::clone(&bench.accept_lock),
            Arc::clone(&bench.stop),
        );
        let accept = thread::spawn(move || {
            let (listener, handler, logs, counts, lock, stop) = shared;
            while !stop.load(Ordering::Relaxed) {
                accept_ready(
                    &listener,
                    &handler,
                    once,
                    [&logs[0], &logs[1]],
                    [&counts[0], &counts[1]],
                    &lock,
                );
                thread::sleep(Duration::from_millis(10));
            }
        });
        bench.accept = Some(accept);
        bench
    }

    /// A proxy that serves `routes` by path under [`ORIGIN_HOST`] and answers
    /// 599 to anything else, recording it. A request line that is not exactly
    /// `METHOD TARGET HTTP/1.0|1.1` is answered 400 and recorded as a failure.
    pub fn routed(routes: Vec<Route>) -> Self {
        let unmapped = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&unmapped);
        let failures = Arc::new(Mutex::new(Vec::new()));
        let malformed = Arc::clone(&failures);
        let handler: Handler = Arc::new(move |request| {
            let line = request.lines().next().unwrap_or_default();
            let fields: Vec<&str> = line.split(' ').collect();
            let [method, target, version] = fields[..] else {
                malformed
                    .lock()
                    .unwrap()
                    .push(format!("malformed request line: {line:?}"));
                return http_bytes_response("400 Bad Request", None, b"");
            };
            if !matches!(version, "HTTP/1.0" | "HTTP/1.1") {
                malformed
                    .lock()
                    .unwrap()
                    .push(format!("unsupported HTTP version in: {line:?}"));
                return http_bytes_response("400 Bad Request", None, b"");
            }
            if method != "GET" {
                // CONNECT (a tunnel) and any other verb leave the bench's mapped GET routes.
                seen.lock().unwrap().push(line.to_string());
                return http_bytes_response("405 Method Not Allowed", None, b"");
            }
            let rest = target.strip_prefix("http://").unwrap_or("");
            let (host, path) = rest.split_once('/').map_or((rest, ""), |(h, p)| (h, p));
            let path = format!("/{}", path.split('?').next().unwrap_or(""));
            let mapped = routes
                .iter()
                .find(|r| host == ORIGIN_HOST && r.path == path);
            if let Some(route) = mapped {
                return http_bytes_response(route.status, route.content_type, &route.body);
            }
            seen.lock().unwrap().push(line.to_string());
            let body = format!("{{\"unmapped\":\"{method} {target}\"}}");
            http_bytes_response("599 Unmapped", Some("application/json"), body.as_bytes())
        });
        let mut bench = Self::start(handler, false, failures);
        bench.unmapped = unmapped;
        bench
    }

    /// The proxy URL to hand to `nab fetch --proxy` or `HTTP_PROXY`.
    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// The request line of every request seen, in the order the workers log them.
    pub fn requests(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }

    /// The request line of every request no route answered.
    pub fn unmapped(&self) -> Vec<String> {
        self.unmapped.lock().unwrap().clone()
    }

    /// Wait until `count` requests were answered. `Err` is a timeout or the
    /// first recorded proxy failure (a handler panic, a malformed request, a
    /// failed write, an extra request on a one-shot proxy).
    pub fn wait_for_requests(&self, count: usize, timeout: Duration) -> Result<(), String> {
        let deadline = Instant::now() + timeout;
        while self.done.load(Ordering::SeqCst) < count {
            if Instant::now() >= deadline {
                return Err("timed out waiting for proxied request".to_string());
            }
            thread::sleep(Duration::from_millis(10));
        }
        match self.failures.lock().unwrap().first() {
            Some(failure) => Err(failure.clone()),
            None => Ok(()),
        }
    }

    /// Accept and serve every connection waiting on the listener; the accept
    /// thread and [`Bench::drain`] both call it, so a connection the thread has
    /// not reached yet is still counted before the bench reports clean.
    fn accept_ready(&self) {
        accept_ready(
            &self.listener,
            &self.handler,
            self.once,
            [&self.log, &self.failures],
            [&self.accepted, &self.done],
            &self.accept_lock,
        );
    }

    /// Wait until every connection was accepted and answered, so nothing is
    /// queued or in flight. Call it after the client under test has exited.
    fn drain(&self, timeout: Duration) -> Result<(), String> {
        let deadline = Instant::now() + timeout;
        loop {
            self.accept_ready();
            if self.done.load(Ordering::SeqCst) >= self.accepted.load(Ordering::SeqCst) {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err("a connection was accepted and never answered".to_string());
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// For a test that expects exactly `expected` requests: after the client
    /// exited, drain the connections and fail on any recorded failure or any
    /// request count other than `expected`.
    pub fn settle(&self, expected: usize, timeout: Duration) -> Result<(), String> {
        self.wait_for_requests(expected, timeout)?;
        self.drain(timeout)?;
        if let Some(failure) = self.failures.lock().unwrap().first() {
            return Err(failure.clone());
        }
        let seen = self.accepted.load(Ordering::SeqCst);
        if seen == expected {
            Ok(())
        } else {
            Err(format!(
                "expected {expected} request(s), saw {seen}: {:?}",
                self.requests()
            ))
        }
    }

    /// Fail, with the whole request log, if anything left the mapped routes.
    pub fn assert_no_unmapped(&self) {
        let unmapped = self.unmapped.lock().unwrap().clone();
        assert!(
            unmapped.is_empty(),
            "unmapped requests: {unmapped:?}\nrequest log: {:?}",
            self.requests()
        );
    }

    /// After the client exited: every connection answered, nothing unmapped,
    /// and no read, write or handler failure, so a failed exchange followed by
    /// a good retry does not pass.
    pub fn assert_clean(&self) {
        if let Err(problem) = self.drain(Duration::from_secs(5)) {
            panic!("{problem}; request log: {:?}", self.requests());
        }
        self.assert_no_unmapped();
        let failures = self.failures.lock().unwrap().clone();
        assert!(
            failures.is_empty(),
            "proxy failures: {failures:?}\nrequest log: {:?}",
            self.requests()
        );
    }
}

impl Drop for Bench {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(accept) = self.accept.take() {
            let _ = accept.join();
        }
    }
}

/// Accept every connection waiting on the (nonblocking) listener and hand each
/// to a worker thread. Each accept and its count happen under `lock`, so no
/// caller sees a connection that was taken off the queue but not yet counted.
/// `WouldBlock` is the empty queue; any other listener error is a failure.
fn accept_ready(
    listener: &TcpListener,
    handler: &Handler,
    once: bool,
    [log, failures]: [&Arc<Mutex<Vec<String>>>; 2],
    [accepted, done]: [&Arc<AtomicUsize>; 2],
    lock: &Mutex<()>,
) {
    loop {
        let guard = lock.lock().unwrap();
        let stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return,
            Err(error) => {
                failures
                    .lock()
                    .unwrap()
                    .push(format!("accepting a connection failed: {error}"));
                return;
            }
        };
        let before = accepted.fetch_add(1, Ordering::SeqCst);
        drop(guard);
        let extra = once && before >= 1;
        let (handler, log) = (Arc::clone(handler), Arc::clone(log));
        let (failures, done) = (Arc::clone(failures), Arc::clone(done));
        thread::spawn(move || {
            serve(stream, &handler, extra, &log, &failures, &done);
        });
    }
}

/// Read one whole request: the head, then `Content-Length` bytes of body.
/// An empty, truncated, timed-out or over-limit request is an `Err` naming why.
fn read_request(stream: &mut TcpStream) -> Result<String, String> {
    let mut request = Vec::new();
    let mut buffer = [0_u8; 4096];
    loop {
        let read = stream
            .read(&mut buffer)
            .map_err(|error| format!("reading the request failed: {error}"))?;
        if read == 0 {
            return Err(format!(
                "connection closed after {} request bytes",
                request.len()
            ));
        }
        request.extend_from_slice(&buffer[..read]);
        if request.len() > MAX_REQUEST {
            return Err("request over the size limit".to_string());
        }
        let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") else {
            continue;
        };
        let head = String::from_utf8_lossy(&request[..end]);
        let mut length = 0_usize;
        for line in head.lines() {
            let Some((name, value)) = line.split_once(':') else {
                continue;
            };
            if name.eq_ignore_ascii_case("content-length") {
                length = value
                    .trim()
                    .parse::<usize>()
                    .map_err(|_| format!("invalid Content-Length: {:?}", value.trim()))?;
            }
        }
        let needed = end
            .checked_add(4)
            .and_then(|head_len| head_len.checked_add(length))
            .filter(|total| *total <= MAX_REQUEST)
            .ok_or_else(|| "request over the size limit".to_string())?;
        if request.len() >= needed {
            return Ok(String::from_utf8_lossy(&request).into_owned());
        }
    }
}

/// Read one request, answer it, count it. Never panics: a handler panic, a
/// malformed request, an extra request on a one-shot proxy and a failed write
/// are each recorded for the waiter.
fn serve(
    mut stream: TcpStream,
    handler: &Handler,
    extra: bool,
    log: &Mutex<Vec<String>>,
    failures: &Mutex<Vec<String>>,
    done: &AtomicUsize,
) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(READ_TIMEOUT));
    let response = match read_request(&mut stream) {
        Err(failure) => {
            failures.lock().unwrap().push(failure);
            http_bytes_response("400 Bad Request", None, b"")
        }
        Ok(text) => {
            let line = text.lines().next().unwrap_or_default().to_string();
            log.lock().unwrap().push(line.clone());
            if extra {
                failures
                    .lock()
                    .unwrap()
                    .push(format!("unexpected extra request: {line}"));
                http_bytes_response("503 Service Unavailable", None, b"")
            } else {
                catch_unwind(AssertUnwindSafe(|| handler(&text))).unwrap_or_else(|panic| {
                    let message = panic
                        .downcast_ref::<&str>()
                        .map(|m| (*m).to_string())
                        .or_else(|| panic.downcast_ref::<String>().cloned())
                        .unwrap_or_else(|| "test proxy panicked".to_string());
                    failures.lock().unwrap().push(message);
                    http_bytes_response("500 Internal Server Error", None, b"")
                })
            }
        }
    };
    if let Err(error) = stream.write_all(&response).and_then(|()| stream.flush()) {
        failures
            .lock()
            .unwrap()
            .push(format!("writing the response failed: {error}"));
    }
    done.fetch_add(1, Ordering::SeqCst);
}
