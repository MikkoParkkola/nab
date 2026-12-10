//! Per-render forward proxy that carries every request a browser render makes.
//!
//! A render's browser context is pointed at this proxy, so nab checks each
//! destination against the SSRF policy and dials only the address the check
//! pinned. CONNECT is the only request that becomes a raw tunnel. Any other
//! request is forwarded one HTTP/1.1 exchange at a time, and each exchange is
//! checked again, so a kept-alive connection cannot reuse an earlier decision.
//!
//! Hidden from the docs: this exists for nab's own render paths.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, Semaphore};
use tokio::task::JoinSet;

use crate::error::NabError;
use crate::ssrf::{DEFAULT_MAX_BODY_SIZE, SsrfPolicy};

/// Bytes one render may move through its proxy, summed across every exchange
/// and tunnel in both directions: room for eight responses of the largest
/// size the plain HTTP path accepts. Running out stops every relay and fails
/// the render.
pub const RENDER_BYTE_BUDGET: usize = 8 * DEFAULT_MAX_BODY_SIZE;

/// Host the namespace challenge is sent to. `.invalid` never resolves, so
/// only a browser whose traffic really reaches this proxy can get an answer.
pub const CHALLENGE_HOST: &str = "nab-render-check.invalid";

/// The body of every denial. It carries no address or resolution detail.
pub(crate) const DENIAL_BODY: &str = "blocked by nab SSRF policy";

/// Most client connections one render may hold open at once; the next one
/// is closed without a response.
const MAX_CLIENT_CONNECTIONS: usize = 32;

/// Most DNS lookups in flight across all renders in the process. A lookup
/// cannot be cancelled, so its slot frees only when the lookup returns.
const MAX_LOOKUPS: usize = 16;

/// Bound on one DNS lookup, and on getting a lookup slot.
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);

/// Connect timeout, the same as the plain HTTP client's.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Longest request or response head accepted, in bytes.
const MAX_HEAD: usize = 64 * 1024;

static LOOKUPS: Semaphore = Semaphore::const_new(MAX_LOOKUPS);

/// Checks a destination and returns the one address nab may dial for it.
/// Blocking: it may resolve DNS.
pub(crate) type Check =
    Arc<dyn Fn(&url::Url, &SsrfPolicy) -> Result<SocketAddr, NabError> + Send + Sync>;

/// Opens the upstream connection to a pinned address.
pub(crate) type Dial = Arc<
    dyn Fn(SocketAddr) -> futures::future::BoxFuture<'static, std::io::Result<TcpStream>>
        + Send
        + Sync,
>;

/// What a test may swap out; [`RenderProxy::start`] uses the real ones.
pub(crate) struct Seams {
    pub(crate) check: Check,
    pub(crate) dial: Dial,
    pub(crate) budget: usize,
    /// The lookup cap; process-wide in production.
    pub(crate) lookups: &'static Semaphore,
}

/// State shared by the accept loop and every connection task.
struct Shared {
    policy: SsrfPolicy,
    check: Check,
    dial: Dial,
    lookups: &'static Semaphore,
    /// Path of the namespace challenge URL, `/` plus 32 hex digits.
    token_path: String,
    challenge_seen: AtomicBool,
    /// Every denied URL, in order.
    denials: Mutex<Vec<String>>,
    /// Bytes still allowed through; see [`RENDER_BYTE_BUDGET`].
    budget_left: AtomicUsize,
    exhausted: AtomicBool,
    /// Set once the render has ended or the budget ran out.
    stopped: AtomicBool,
    stop: Notify,
}

impl Shared {
    fn deny(&self, url: &str) {
        tracing::debug!("render proxy denied {url}");
        if let Ok(mut denials) = self.denials.lock() {
            denials.push(url.to_string());
        }
    }

    /// Takes `n` bytes from the budget; `false` (and every relay stopped)
    /// once it is spent.
    fn spend(&self, n: usize) -> bool {
        // A compare-exchange loop rather than `fetch_update`, which newer
        // toolchains deprecate under a name the MSRV may lack.
        let mut left = self.budget_left.load(Ordering::SeqCst);
        loop {
            let Some(after) = left.checked_sub(n) else {
                self.exhausted.store(true, Ordering::SeqCst);
                self.halt();
                return false;
            };
            match self.budget_left.compare_exchange(
                left,
                after,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return true,
                Err(now) => left = now,
            }
        }
    }

    fn halt(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.stop.notify_waiters();
    }

    fn halted(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }
}

/// A running proxy; dropping it stops the proxy and every relay.
pub struct RenderProxy {
    port: u16,
    shared: Arc<Shared>,
    task: tokio::task::JoinHandle<()>,
}

impl RenderProxy {
    /// Starts a proxy on `127.0.0.1:0` that checks every destination against
    /// `policy` and dials the address the check pinned.
    ///
    /// # Errors
    /// Fails if the loopback listener cannot be bound.
    pub async fn start(policy: SsrfPolicy) -> std::io::Result<Self> {
        let check: Check = Arc::new(crate::ssrf::validate_url_with_policy);
        let dial: Dial = Arc::new(|addr| Box::pin(TcpStream::connect(addr)));
        let seams = Seams {
            check,
            dial,
            budget: RENDER_BYTE_BUDGET,
            lookups: &LOOKUPS,
        };
        Self::start_with(policy, seams).await
    }

    pub(crate) async fn start_with(policy: SsrfPolicy, seams: Seams) -> std::io::Result<Self> {
        use rand::RngExt;
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
        let port = listener.local_addr()?.port();
        let token: u128 = rand::rng().random();
        let shared = Arc::new(Shared {
            policy,
            check: seams.check,
            dial: seams.dial,
            lookups: seams.lookups,
            token_path: format!("/{token:032x}"),
            challenge_seen: AtomicBool::new(false),
            denials: Mutex::new(Vec::new()),
            budget_left: AtomicUsize::new(seams.budget),
            exhausted: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            stop: Notify::new(),
        });
        let task = tokio::spawn(accept_loop(listener, shared.clone()));
        Ok(Self { port, shared, task })
    }

    /// The `proxyServer` value for the browser context.
    #[must_use]
    pub fn server(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// The per-render namespace challenge URL.
    #[must_use]
    pub fn challenge_url(&self) -> String {
        format!("http://{CHALLENGE_HOST}{}", self.shared.token_path)
    }

    /// Whether the challenge URL has reached this proxy.
    #[must_use]
    pub fn challenge_seen(&self) -> bool {
        self.shared.challenge_seen.load(Ordering::SeqCst)
    }

    /// Every URL denied so far, in order.
    #[must_use]
    pub fn denials(&self) -> Vec<String> {
        self.shared
            .denials
            .lock()
            .map(|d| d.clone())
            .unwrap_or_default()
    }

    /// Whether the render ran out of its byte budget.
    #[must_use]
    pub fn budget_exhausted(&self) -> bool {
        self.shared.exhausted.load(Ordering::SeqCst)
    }

    /// The SSRF error for a render whose page itself was denied: `page_urls`
    /// are the render target and every URL its main frame navigated to.
    /// `None` when only sub-resources were denied.
    #[must_use]
    pub fn page_refusal(&self, page_urls: &[String]) -> Option<NabError> {
        let pages: Vec<url::Url> = page_urls
            .iter()
            .filter_map(|u| url::Url::parse(u).ok())
            .collect();
        let refused = self.denials().into_iter().find(|denied| {
            if denied.contains("://") {
                // A plain-HTTP denial records the full request URL.
                return url::Url::parse(denied).is_ok_and(|d| pages.contains(&d));
            }
            // A CONNECT denial records `host:port` only; it is an https page.
            pages.iter().any(|page| {
                page.scheme() == "https"
                    && page.host_str().is_some_and(|host| {
                        let port = page.port_or_known_default().unwrap_or(443);
                        *denied == format!("{host}:{port}")
                    })
            })
        })?;
        Some(NabError::SsrfBlocked(format!(
            "the render proxy refused the page at {refused}"
        )))
    }

    /// Stops accepting, ends every relay, and waits until they are gone.
    pub async fn shutdown(mut self) {
        self.shared.halt();
        let _ = (&mut self.task).await;
    }
}

impl Drop for RenderProxy {
    fn drop(&mut self) {
        self.shared.halt();
        self.task.abort();
    }
}

/// Accepts client connections until the proxy is halted, then ends them all.
async fn accept_loop(listener: TcpListener, shared: Arc<Shared>) {
    let mut relays = JoinSet::new();
    loop {
        let stop = shared.stop.notified();
        tokio::pin!(stop);
        stop.as_mut().enable();
        if shared.halted() {
            break;
        }
        tokio::select! {
            () = &mut stop => break,
            accepted = listener.accept() => {
                let Ok((client, _)) = accepted else {
                    continue;
                };
                while relays.try_join_next().is_some() {}
                if relays.len() >= MAX_CLIENT_CONNECTIONS {
                    // Over the cap: closed at once, with no response.
                    drop(client);
                    continue;
                }
                relays.spawn(serve_client(Wire::new(client), shared.clone()));
            }
        }
    }
    drop(listener);
    relays.shutdown().await;
}

/// A stream plus the bytes read from it but not consumed yet.
struct Wire<S> {
    stream: S,
    buf: Vec<u8>,
}

impl<S: AsyncRead + AsyncWrite + Unpin> Wire<S> {
    fn new(stream: S) -> Self {
        Self {
            stream,
            buf: Vec::new(),
        }
    }

    /// Reads more bytes into the buffer; `false` at end of stream.
    async fn fill(&mut self) -> bool {
        // Straight into the buffer: no stack array held across the await.
        self.buf.reserve(16 * 1024);
        matches!(self.stream.read_buf(&mut self.buf).await, Ok(n) if n > 0)
    }

    /// The next message head (without its blank line), or `None` at end of
    /// stream or past [`MAX_HEAD`].
    async fn head(&mut self) -> Option<String> {
        loop {
            if let Some(end) = find(&self.buf, b"\r\n\r\n") {
                let head: Vec<u8> = self.buf.drain(..end + 4).collect();
                return String::from_utf8(head[..end].to_vec()).ok();
            }
            if self.buf.len() > MAX_HEAD || !self.fill().await {
                return None;
            }
        }
    }

    /// The next CRLF-terminated line, terminator included.
    async fn line(&mut self) -> Option<Vec<u8>> {
        loop {
            if let Some(end) = find(&self.buf, b"\r\n") {
                return Some(self.buf.drain(..end + 2).collect());
            }
            if self.buf.len() > MAX_HEAD || !self.fill().await {
                return None;
            }
        }
    }

    /// Up to `max` bytes: buffered ones first, else one read.
    async fn some(&mut self, max: usize) -> Option<Vec<u8>> {
        if self.buf.is_empty() && !self.fill().await {
            return None;
        }
        let n = self.buf.len().min(max);
        Some(self.buf.drain(..n).collect())
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// A parsed request or response head.
struct Head {
    /// Request: method, target, version. Response: version, status, reason.
    first: [String; 3],
    headers: Vec<(String, String)>,
}

impl Head {
    fn parse(raw: &str) -> Option<Self> {
        let mut lines = raw.split("\r\n");
        let mut parts = lines.next()?.splitn(3, ' ');
        let first = [
            parts.next()?.to_string(),
            parts.next()?.to_string(),
            parts.next().unwrap_or_default().to_string(),
        ];
        let headers = lines
            .map(|line| {
                let (name, value) = line.split_once(':')?;
                Some((name.trim().to_string(), value.trim().to_string()))
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Self { first, headers })
    }

    /// Every value of header `name`.
    fn values<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.headers
            .iter()
            .filter(move |(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// Whether either side asked to close after this exchange.
    fn closes(&self, version: &str) -> bool {
        let connection = self.values("connection").collect::<Vec<_>>().join(",");
        let tokens = connection.to_ascii_lowercase();
        if version == "HTTP/1.0" {
            return !tokens.contains("keep-alive");
        }
        tokens.contains("close")
    }

    /// The head re-serialized with `first` as its first line, skipping
    /// hop-by-hop proxy headers.
    fn to_wire(&self, first: &str) -> Vec<u8> {
        let mut out = format!("{first}\r\n");
        for (name, value) in &self.headers {
            let hop = ["proxy-connection", "proxy-authorization", "keep-alive"];
            if hop.iter().any(|h| name.eq_ignore_ascii_case(h)) {
                continue;
            }
            out.push_str(name);
            out.push_str(": ");
            out.push_str(value);
            out.push_str("\r\n");
        }
        out.push_str("\r\n");
        out.into_bytes()
    }
}

/// How a message body is delimited.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Framing {
    None,
    Length(u64),
    Chunked,
    /// Response only: the body runs until the server closes.
    UntilClose,
}

/// The body framing of `head`, or `None` when it is ambiguous (both
/// Content-Length and Transfer-Encoding, differing lengths, or a transfer
/// coding other than plain `chunked`): such a message is refused, since the
/// proxy and the server could disagree on where it ends.
fn framing(head: &Head, request: bool) -> Option<Framing> {
    let lengths: Vec<&str> = head.values("content-length").collect();
    let codings: Vec<&str> = head.values("transfer-encoding").collect();
    match (lengths.as_slice(), codings.as_slice()) {
        ([], []) if request => Some(Framing::None),
        ([], []) => Some(Framing::UntilClose),
        ([], [coding]) if coding.eq_ignore_ascii_case("chunked") => Some(Framing::Chunked),
        (all, []) => {
            let first = all.first()?;
            if all.iter().any(|v| v != first) {
                return None;
            }
            first.parse().ok().map(Framing::Length)
        }
        _ => None,
    }
}

/// The body framing of a response to `method` with `status`.
fn response_framing(head: &Head, method: &str) -> Option<Framing> {
    let status: u16 = head.first[1].parse().ok()?;
    if method.eq_ignore_ascii_case("HEAD") || status == 204 || status == 304 {
        return Some(Framing::None);
    }
    framing(head, false)
}

/// Writes `bytes` to `to`, charging them to the render's budget first.
async fn send<S: AsyncWrite + Unpin>(to: &mut S, bytes: &[u8], shared: &Shared) -> bool {
    shared.spend(bytes.len()) && to.write_all(bytes).await.is_ok()
}

/// Copies exactly `n` body bytes from `from` to `to`.
async fn copy_exact<A, B>(from: &mut Wire<A>, to: &mut B, mut n: u64, shared: &Shared) -> bool
where
    A: AsyncRead + AsyncWrite + Unpin,
    B: AsyncWrite + Unpin,
{
    while n > 0 {
        let want = usize::try_from(n).unwrap_or(usize::MAX).min(16 * 1024);
        let Some(chunk) = from.some(want).await else {
            return false;
        };
        n -= chunk.len() as u64;
        if !send(to, &chunk, shared).await {
            return false;
        }
    }
    true
}

/// Copies one message body, framed as `framing`, from `from` to `to`.
async fn copy_body<A, B>(from: &mut Wire<A>, to: &mut B, framing: Framing, shared: &Shared) -> bool
where
    A: AsyncRead + AsyncWrite + Unpin,
    B: AsyncWrite + Unpin,
{
    match framing {
        Framing::None => true,
        Framing::Length(n) => copy_exact(from, to, n, shared).await,
        Framing::UntilClose => {
            while let Some(chunk) = from.some(16 * 1024).await {
                if !send(to, &chunk, shared).await {
                    return false;
                }
            }
            true
        }
        Framing::Chunked => loop {
            let Some(size_line) = from.line().await else {
                return false;
            };
            let text = String::from_utf8_lossy(&size_line);
            let digits = text.trim_end().split(';').next().unwrap_or_default().trim();
            let Ok(size) = u64::from_str_radix(digits, 16) else {
                return false;
            };
            if !send(to, &size_line, shared).await {
                return false;
            }
            if size == 0 {
                // Trailers, up to the blank line that ends the body.
                loop {
                    let Some(line) = from.line().await else {
                        return false;
                    };
                    if !send(to, &line, shared).await {
                        return false;
                    }
                    if line == b"\r\n" {
                        return true;
                    }
                }
            }
            // The chunk and its CRLF.
            if !copy_exact(from, to, size + 2, shared).await {
                return false;
            }
        },
    }
}

/// Checks `url` and returns the address to dial, or `None` when it is
/// denied, the lookup does not finish in time, or the render has ended.
async fn pinned(shared: &Arc<Shared>, url: url::Url) -> Option<SocketAddr> {
    let permit = tokio::time::timeout(LOOKUP_TIMEOUT, shared.lookups.acquire())
        .await
        .ok()?
        .ok()?;
    let check = shared.check.clone();
    let policy = shared.policy.clone();
    let lookup = tokio::task::spawn_blocking(move || {
        // The slot is held until the lookup itself returns, even after its
        // caller has stopped waiting.
        let _slot = permit;
        check(&url, &policy)
    });
    let addr = tokio::time::timeout(LOOKUP_TIMEOUT, lookup)
        .await
        .ok()?
        .ok()?
        .ok()?;
    (!shared.halted()).then_some(addr)
}

/// Dials the pinned address under the connect timeout.
async fn dial(shared: &Shared, addr: SocketAddr) -> Option<TcpStream> {
    let connect = (shared.dial)(addr);
    tokio::time::timeout(CONNECT_TIMEOUT, connect).await.ok()?.ok()
}

/// Sends the fixed denial and records `url`.
async fn deny<S: AsyncWrite + Unpin>(client: &mut S, url: &str, shared: &Shared) {
    shared.deny(url);
    let response = format!(
        "HTTP/1.1 403 Forbidden\r\ncontent-type: text/plain\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{DENIAL_BODY}",
        DENIAL_BODY.len()
    );
    let _ = client.write_all(response.as_bytes()).await;
}

/// Sends a bare status (no body) that ends the connection.
async fn refuse<S: AsyncWrite + Unpin>(client: &mut S, status: &str) {
    let response = format!("HTTP/1.1 {status}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
    let _ = client.write_all(response.as_bytes()).await;
}

/// The upstream connection a client connection is reusing, keyed by the
/// authority and pinned address it was opened for.
type Upstream = Option<(String, Wire<TcpStream>)>;

/// Serves one client connection: one tunnel, or a run of plain exchanges.
async fn serve_client(mut client: Wire<TcpStream>, shared: Arc<Shared>) {
    let mut upstream: Upstream = None;
    while let Some(raw) = client.head().await {
        let Some(head) = Head::parse(&raw) else {
            refuse(&mut client.stream, "400 Bad Request").await;
            return;
        };
        if head.first[0].eq_ignore_ascii_case("CONNECT") {
            tunnel(client, &head, &shared).await;
            return;
        }
        if !exchange(&mut client, &head, &mut upstream, &shared).await {
            return;
        }
    }
}

/// CONNECT: check the authority, dial the pin, answer 200 and splice.
async fn tunnel(mut client: Wire<TcpStream>, head: &Head, shared: &Arc<Shared>) {
    let authority = head.first[1].clone();
    let Ok(url) = url::Url::parse(&format!("https://{authority}/")) else {
        refuse(&mut client.stream, "400 Bad Request").await;
        return;
    };
    let Some(addr) = pinned(shared, url).await else {
        deny(&mut client.stream, &authority, shared).await;
        return;
    };
    let Some(upstream) = dial(shared, addr).await else {
        refuse(&mut client.stream, "502 Bad Gateway").await;
        return;
    };
    let established = b"HTTP/1.1 200 Connection Established\r\n\r\n";
    if !send(&mut client.stream, established, shared).await {
        return;
    }
    let mut upstream = upstream;
    // Bytes the client sent right behind its CONNECT head.
    let early = std::mem::take(&mut client.buf);
    if !early.is_empty() && !send(&mut upstream, &early, shared).await {
        return;
    }
    let (client_read, client_write) = tokio::io::split(client.stream);
    let (upstream_read, upstream_write) = tokio::io::split(upstream);
    tokio::join!(
        splice(client_read, upstream_write, shared),
        splice(upstream_read, client_write, shared),
    );
}

/// One direction of a tunnel, charged to the budget, until either side ends.
async fn splice<R, W>(mut from: R, mut to: W, shared: &Shared)
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut chunk = vec![0u8; 16 * 1024];
    loop {
        let n = match from.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        if !send(&mut to, &chunk[..n], shared).await {
            break;
        }
    }
    let _ = to.shutdown().await;
}

/// One plain HTTP exchange; `true` when the client connection stays open
/// for the next request.
async fn exchange(
    client: &mut Wire<TcpStream>,
    head: &Head,
    upstream: &mut Upstream,
    shared: &Arc<Shared>,
) -> bool {
    let [method, target, version] = &head.first;
    let url = match url::Url::parse(target) {
        Ok(url) if url.scheme() == "http" => url,
        // Only absolute-form http targets; https arrives via CONNECT.
        _ => {
            refuse(&mut client.stream, "400 Bad Request").await;
            return false;
        }
    };
    let Some(body) = framing(head, true) else {
        refuse(&mut client.stream, "400 Bad Request").await;
        return false;
    };
    if url.host_str() == Some(CHALLENGE_HOST) {
        return answer_challenge(client, &url, head, body, shared).await;
    }
    let Some(addr) = pinned(shared, url.clone()).await else {
        deny(&mut client.stream, target, shared).await;
        return false;
    };
    let key = format!(
        "{}:{}|{addr}",
        url.host_str().unwrap_or_default(),
        url.port_or_known_default().unwrap_or_default()
    );
    if upstream.as_ref().is_none_or(|(open, _)| *open != key) {
        let Some(stream) = dial(shared, addr).await else {
            refuse(&mut client.stream, "502 Bad Gateway").await;
            return false;
        };
        *upstream = Some((key, Wire::new(stream)));
    }
    let Some((_, server)) = upstream.as_mut() else {
        return false;
    };
    let path = &url[url::Position::BeforePath..url::Position::AfterQuery];
    let request_head = head.to_wire(&format!("{method} {path} {version}"));
    if !send(&mut server.stream, &request_head, shared).await
        || !copy_body(client, &mut server.stream, body, shared).await
    {
        return false;
    }
    let Some(response) = relay_response(server, &mut client.stream, method, shared).await else {
        return false;
    };
    let keep = !head.closes(version) && !response;
    if !keep {
        *upstream = None;
    }
    keep
}

/// Relays the response (after any interim 1xx) to `client`. `Some(closes)`
/// on success, where `closes` says the connection cannot be reused.
async fn relay_response(
    server: &mut Wire<TcpStream>,
    client: &mut TcpStream,
    method: &str,
    shared: &Shared,
) -> Option<bool> {
    loop {
        let raw = server.head().await?;
        let head = Head::parse(&raw)?;
        let first = head.first.join(" ");
        let status: u16 = head.first[1].parse().ok()?;
        if status == 101 {
            // An upgrade would turn this exchange into a tunnel.
            return None;
        }
        if !send(client, &head.to_wire(first.trim_end()), shared).await {
            return None;
        }
        if (100..200).contains(&status) {
            continue;
        }
        let body = response_framing(&head, method)?;
        if !copy_body(server, client, body, shared).await {
            return None;
        }
        let closes = body == Framing::UntilClose || head.closes(&head.first[0]);
        return Some(closes);
    }
}

/// Answers the namespace challenge itself, with no lookup and no dial.
async fn answer_challenge(
    client: &mut Wire<TcpStream>,
    url: &url::Url,
    head: &Head,
    body: Framing,
    shared: &Shared,
) -> bool {
    let target = &head.first[1];
    if url.path() != shared.token_path || url.query().is_some() {
        deny(&mut client.stream, target, shared).await;
        return false;
    }
    if !copy_body(client, &mut tokio::io::sink(), body, shared).await {
        return false;
    }
    shared.challenge_seen.store(true, Ordering::SeqCst);
    let answer = b"HTTP/1.1 204 No Content\r\ncontent-length: 0\r\n\r\n";
    send(&mut client.stream, answer, shared).await && !head.closes(&head.first[2])
}

/// Whether a cookie stored for `cookie_domain` goes with requests to `host`
/// (exact host, or a subdomain of a dot-scoped domain).
#[must_use]
pub fn cookie_applies(host: &str, cookie_domain: &str) -> bool {
    let bare = cookie_domain.strip_prefix('.').unwrap_or(cookie_domain);
    if bare.is_empty() {
        return false;
    }
    let host = host.to_ascii_lowercase();
    let bare = bare.to_ascii_lowercase();
    host == bare
        || host
            .strip_suffix(bare.as_str())
            .is_some_and(|rest| rest.ends_with('.'))
}

/// Turns one cookie as `Storage.getCookies` reports it into the
/// `CookieParam` that `Storage.setCookies` takes, copying each field the
/// protocol accepts back. A cookie whose partition key Chrome marks opaque
/// cannot be recreated and yields `None`.
#[must_use]
pub fn cookie_for_context(stored: &serde_json::Value) -> Option<serde_json::Value> {
    use serde_json::{Map, Value};
    if stored.get("partitionKeyOpaque") == Some(&Value::Bool(true)) {
        tracing::debug!("not copying a cookie whose partition key is opaque");
        return None;
    }
    let copied = [
        "name",
        "value",
        "domain",
        "path",
        "secure",
        "httpOnly",
        "sameSite",
        "priority",
        "sourceScheme",
        "sourcePort",
    ];
    let mut param: Map<String, Value> = copied
        .iter()
        .filter_map(|field| Some(((*field).to_string(), stored.get(*field)?.clone())))
        .collect();
    let session = stored.get("session") == Some(&Value::Bool(true));
    if let (false, Some(expiry)) = (session, stored.get("expires")) {
        param.insert("expires".into(), expiry.clone());
    }
    if let Some(partition) = stored.get("partitionKey") {
        let mut key = Map::new();
        for part in ["topLevelSite", "hasCrossSiteAncestor"] {
            if let Some(v) = partition.get(part) {
                key.insert(part.into(), v.clone());
            }
        }
        param.insert("partitionKey".into(), Value::Object(key));
    }
    Some(Value::Object(param))
}

