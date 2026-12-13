//! A local forward proxy for hermetic tests (MIK-9961).
//!
//! nab's SSRF guard refuses loopback, so a test fetches a logical public
//! origin ([`ORIGIN_HOST`]) with `--proxy` pointing at this listener. Nothing
//! is ever sent to the origin. [`Bench::routed`] answers by request path;
//! anything it does not map gets a 599 and is recorded, so a test that tries
//! to leave the bench fails in [`Bench::assert_no_unmapped`].
//!
//! One request per connection (`Connection: close`), a read timeout, a 405
//! (recorded as unmapped) for anything but `GET`, and the listener shuts down
//! when the [`Bench`] is dropped. A malformed, truncated or timed-out request,
//! a failed write and (on [`Bench::one_shot`]) a second request are failures
//! that [`Bench::wait_for_requests`] returns. Routes match path only; a test
//! that cares about the query reads it from [`Bench::requests`].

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

const READ_TIMEOUT: Duration = Duration::from_secs(15);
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
    log: Arc<Mutex<Vec<String>>>,
    unmapped: Arc<Mutex<Vec<String>>>,
    failures: Arc<Mutex<Vec<String>>>,
    done: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    accept: Option<JoinHandle<()>>,
}

impl Bench {
    /// A proxy that answers every request with `handler`.
    pub fn with_handler(handler: Handler) -> Self {
        Self::start(handler, false)
    }

    /// A proxy for a test that makes exactly one request: any later request
    /// is answered 503 and recorded as a failure the waiter sees.
    pub fn one_shot(handler: Handler) -> Self {
        Self::start(handler, true)
    }

    fn start(handler: Handler, once: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind the local bench proxy");
        listener
            .set_nonblocking(true)
            .expect("make the bench listener nonblocking");
        let addr = listener.local_addr().expect("bench proxy address");
        let mut bench = Self {
            addr,
            log: Arc::default(),
            unmapped: Arc::default(),
            failures: Arc::default(),
            done: Arc::default(),
            stop: Arc::default(),
            accept: None,
        };
        let shared = (
            Arc::clone(&bench.log),
            Arc::clone(&bench.failures),
            Arc::clone(&bench.done),
            Arc::clone(&bench.stop),
        );
        let accept = thread::spawn(move || {
            let (log, failures, done, stop) = shared;
            let mut accepted = 0_usize;
            while !stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        accepted += 1;
                        let extra = once && accepted > 1;
                        let (handler, log) = (Arc::clone(&handler), Arc::clone(&log));
                        let (failures, done) = (Arc::clone(&failures), Arc::clone(&done));
                        thread::spawn(move || {
                            serve(stream, &handler, extra, &log, &failures, &done)
                        });
                    }
                    Err(_) => thread::sleep(Duration::from_millis(10)),
                }
            }
        });
        bench.accept = Some(accept);
        bench
    }

    /// A proxy that serves `routes` by path under [`ORIGIN_HOST`] and answers
    /// 599 to anything else, recording it.
    pub fn routed(routes: Vec<Route>) -> Self {
        let unmapped = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&unmapped);
        let handler: Handler = Arc::new(move |request| {
            let line = request.lines().next().unwrap_or_default();
            let mut parts = line.split(' ');
            let (method, target) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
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
        let mut bench = Self::with_handler(handler);
        bench.unmapped = unmapped;
        bench
    }

    /// The proxy URL to hand to `nab fetch --proxy` or `HTTP_PROXY`.
    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// The request line of every request seen, in arrival order.
    pub fn requests(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }

    /// The request line of every request no route answered.
    pub fn unmapped(&self) -> Vec<String> {
        self.unmapped.lock().unwrap().clone()
    }

    /// Wait until `count` requests were answered. `Err` names what went wrong:
    /// a timeout, or the panic of the handler.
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

    /// Fail, with the whole request log, if anything left the mapped routes.
    pub fn assert_no_unmapped(&self) {
        let unmapped = self.unmapped.lock().unwrap().clone();
        assert!(
            unmapped.is_empty(),
            "unmapped requests: {unmapped:?}\nrequest log: {:?}",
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

/// Read one whole request: the head, then `Content-Length` bytes of body.
/// An empty, truncated, timed-out or over-limit request is an `Err` naming why.
fn read_request(stream: &mut TcpStream) -> Result<String, String> {
    let mut request = Vec::new();
    let mut buffer = [0_u8; 4096];
    loop {
        if request.len() > MAX_REQUEST {
            return Err("request over the size limit".to_string());
        }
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
        let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") else {
            continue;
        };
        let head = String::from_utf8_lossy(&request[..end]);
        let length = head
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().unwrap_or(0))
            })
            .unwrap_or(0);
        if request.len() >= end + 4 + length {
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
