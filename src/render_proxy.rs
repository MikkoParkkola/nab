// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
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
pub(crate) const RENDER_BYTE_BUDGET: usize = 8 * DEFAULT_MAX_BODY_SIZE;

/// Host the namespace challenge is sent to. `.invalid` never resolves, so
/// only a browser whose traffic really reaches this proxy can get an answer.
pub(crate) const CHALLENGE_HOST: &str = "nab-render-check.invalid";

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

/// Largest single chunk accepted in a chunked body: no more than the whole
/// render may move, so a huge declared size fails at once.
const MAX_CHUNK: u64 = RENDER_BYTE_BUDGET as u64;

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
    /// Set once credentials may be typed: the only origin (host, port) the
    /// proxy serves from then on, over https.
    armed: Mutex<Option<(String, u16)>>,
    /// Every denied URL, in order. Once armed, a fixed reason code instead:
    /// the destination is page-controlled and can hold a credential.
    denials: Mutex<Vec<String>>,
    /// Bytes still allowed through; see [`RENDER_BYTE_BUDGET`].
    budget_left: AtomicUsize,
    exhausted: AtomicBool,
    /// Set once the render has ended or the budget ran out.
    stopped: AtomicBool,
    stop: Notify,
}

/// What a denial records once the proxy is armed.
pub(crate) const ARMED_DENIAL: &str = "refused: not the login origin";

impl Shared {
    fn deny(&self, url: &str) {
        let armed = self.armed.lock().is_ok_and(|armed| armed.is_some());
        let recorded = if armed {
            tracing::debug!("render proxy denied a request outside the login origin");
            ARMED_DENIAL
        } else {
            tracing::debug!(
                "render proxy denied {}",
                crate::http_client::loggable_url(url)
            );
            url
        };
        if let Ok(mut denials) = self.denials.lock() {
            denials.push(recorded.to_string());
        }
    }

    /// Whether `url` may be served: always when not armed, else only the armed
    /// origin over https.
    fn admits(&self, url: &url::Url) -> bool {
        let Ok(armed) = self.armed.lock() else {
            return false;
        };
        armed.as_ref().is_none_or(|origin| {
            url.scheme() == "https" && exact_authority(url).as_ref() == Some(origin)
        })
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
            match self
                .budget_left
                .compare_exchange(left, after, Ordering::SeqCst, Ordering::SeqCst)
            {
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
    /// Asks the accept loop to confine the proxy; answered once the barrier
    /// has drained every older connection.
    arm_tx: tokio::sync::mpsc::Sender<ArmRequest>,
}

/// An arm request: the origin to confine to, and where to say it is done.
struct ArmRequest {
    origin: (String, u16),
    done: tokio::sync::oneshot::Sender<()>,
}

impl RenderProxy {
    /// Starts a proxy on `127.0.0.1:0` for a render of `target`: first checks
    /// `target` as a render target, then serves, checking every destination
    /// against `policy` and dialling the address the check pinned. The
    /// target check runs under the same process-wide lookup cap and bound as
    /// every other check, so a hung DNS lookup cannot hold a render.
    ///
    /// # Errors
    /// [`NabError::SsrfBlocked`] when `target` is refused or its check does
    /// not finish in time; [`NabError::NetworkError`] when the loopback
    /// listener cannot be bound.
    pub async fn start(policy: SsrfPolicy, target: &str) -> Result<Self, NabError> {
        let check: Check = Arc::new(crate::ssrf::validate_url_with_policy);
        let dial: Dial = Arc::new(|addr| Box::pin(TcpStream::connect(addr)));
        let seams = Seams {
            check,
            dial,
            budget: RENDER_BYTE_BUDGET,
            lookups: &LOOKUPS,
        };
        let proxy = Self::start_with(policy, seams)
            .await
            .map_err(|e| NabError::NetworkError(format!("render proxy cannot listen: {e}")))?;
        proxy.check_target(target).await?;
        Ok(proxy)
    }

    /// Checks the render target off the async workers, under the lookup cap
    /// and the lookup bound.
    async fn check_target(&self, target: &str) -> Result<(), NabError> {
        let url = url::Url::parse(target).map_err(|e| {
            NabError::SsrfBlocked(format!("unparseable render target {target}: {e}"))
        })?;
        let policy = self.shared.policy.clone();
        let check = move || crate::ssrf::validate_render_target(&url, &policy);
        bounded_lookup(self.shared.lookups, check)
            .await
            .ok_or_else(|| NabError::SsrfBlocked(format!("checking {target} took too long")))?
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
            armed: Mutex::new(None),
            denials: Mutex::new(Vec::new()),
            budget_left: AtomicUsize::new(seams.budget),
            exhausted: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            stop: Notify::new(),
        });
        let (arm_tx, arm_rx) = tokio::sync::mpsc::channel(1);
        let task = tokio::spawn(accept_loop(listener, shared.clone(), arm_rx));
        Ok(Self {
            port,
            shared,
            task,
            arm_tx,
        })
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
    pub(crate) fn denials(&self) -> Vec<String> {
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

    /// Confines the proxy to the one https origin of `origin_url`, as an
    /// awaited barrier: the strict rule is installed, every connection or dial
    /// admitted under the old rule is cancelled and drained, and only then does
    /// this return. A caller types credentials only after it returns.
    ///
    /// # Errors
    /// [`NabError::SsrfBlocked`] when `origin_url` is not an https URL, or the
    /// proxy has already stopped.
    pub async fn arm(&self, origin_url: &str) -> Result<(), NabError> {
        let url = url::Url::parse(origin_url)
            .ok()
            .filter(|url| url.scheme() == "https")
            .ok_or_else(|| NabError::SsrfBlocked("the login origin is not an https URL".into()))?;
        let origin = exact_authority(&url)
            .ok_or_else(|| NabError::SsrfBlocked("the login origin has no host".into()))?;
        let (done, drained) = tokio::sync::oneshot::channel();
        self.arm_tx
            .send(ArmRequest { origin, done })
            .await
            .map_err(|_| NabError::SsrfBlocked("the render proxy has stopped".into()))?;
        drained
            .await
            .map_err(|_| NabError::SsrfBlocked("the render proxy stopped while arming".into()))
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
            // Both sides are compared parsed, so bracketing, case and a
            // trailing dot cannot hide a match.
            let Some(tunnel) = url::Url::parse(&format!("https://{denied}/"))
                .ok()
                .and_then(|u| authority(&u))
            else {
                return false;
            };
            pages
                .iter()
                .any(|page| page.scheme() == "https" && authority(page).as_ref() == Some(&tunnel))
        })?;
        Some(NabError::SsrfBlocked(format!(
            "the render proxy refused the page at {refused}"
        )))
    }

    /// Stops accepting, ends every relay, and waits until they are gone.
    ///
    /// # Errors
    /// [`NabError::SsrfBlocked`] when the render ran out of its byte budget
    /// at any point, up to and including this shutdown, so a render that
    /// overspent after its last check still fails.
    pub async fn shutdown(mut self) -> Result<(), NabError> {
        self.shared.halt();
        let _ = (&mut self.task).await;
        if self.budget_exhausted() {
            return Err(NabError::SsrfBlocked(
                "the render used up its network byte budget".to_string(),
            ));
        }
        Ok(())
    }
}

/// A URL's host (lowercase, without a trailing dot; IPv6 bracketed) and port.
fn authority(url: &url::Url) -> Option<(String, u16)> {
    let host = url.host_str()?.trim_end_matches('.').to_ascii_lowercase();
    Some((host, url.port_or_known_default()?))
}

/// A URL's host exactly as written (lowercase, trailing dot kept) and port. A
/// browser treats `login.example.` and `login.example` as two origins, so the
/// armed proxy does too.
fn exact_authority(url: &url::Url) -> Option<(String, u16)> {
    Some((
        url.host_str()?.to_ascii_lowercase(),
        url.port_or_known_default()?,
    ))
}

impl Drop for RenderProxy {
    fn drop(&mut self) {
        self.shared.halt();
        self.task.abort();
    }
}

/// Accepts client connections until the proxy is halted, then ends them all.
/// An arm request installs the strict origin, ends every relay admitted before
/// it, and only then answers; connections that arrive meanwhile wait in the
/// listener's queue and are served under the strict rule.
async fn accept_loop(
    listener: TcpListener,
    shared: Arc<Shared>,
    mut arm_rx: tokio::sync::mpsc::Receiver<ArmRequest>,
) {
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
            Some(request) = arm_rx.recv() => {
                if let Ok(mut armed) = shared.armed.lock() {
                    *armed = Some(request.origin);
                }
                // Aborts every relay, including one still resolving or
                // dialling, and waits until none is left.
                relays.shutdown().await;
                let _ = request.done.send(());
            }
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
    /// Set on an origin connection: every byte read from it is charged to
    /// the render's budget as it arrives, whether it is later forwarded,
    /// re-framed or dropped, so what goes on to the client is not charged
    /// again (see [`pass_on`]).
    meter: Option<Arc<Shared>>,
}

impl<S: AsyncRead + AsyncWrite + Unpin> Wire<S> {
    fn new(stream: S) -> Self {
        Self {
            stream,
            buf: Vec::new(),
            meter: None,
        }
    }

    /// An origin connection, charged on read.
    fn metered(stream: S, shared: &Arc<Shared>) -> Self {
        Self {
            meter: Some(Arc::clone(shared)),
            ..Self::new(stream)
        }
    }

    /// Reads more bytes into the buffer; `false` at end of stream or on a
    /// read error (see [`Self::read_more`] where the two differ).
    async fn fill(&mut self) -> bool {
        matches!(self.read_more().await, Ok(true))
    }

    /// Reads more bytes into the buffer: `Ok(false)` at a clean end of
    /// stream, an error when the read failed.
    async fn read_more(&mut self) -> std::io::Result<bool> {
        // Straight into the buffer: no stack array held across the await.
        self.buf.reserve(16 * 1024);
        let before = self.buf.len();
        let read = self.stream.read_buf(&mut self.buf).await?;
        if let Some(shared) = &self.meter
            && !shared.spend(read)
        {
            // The bytes just read are dropped with the relay: nothing past
            // the read that spent the budget goes anywhere.
            self.buf.truncate(before);
            return Err(std::io::Error::other("render byte budget spent"));
        }
        Ok(read > 0)
    }

    /// The next message head, blank line included, or `None` at end of
    /// stream or when it would take more than [`MAX_HEAD`] bytes.
    async fn head(&mut self) -> Option<Vec<u8>> {
        self.through(b"\r\n\r\n").await
    }

    /// The next CRLF-terminated line, terminator included, within
    /// [`MAX_HEAD`] bytes.
    async fn line(&mut self) -> Option<Vec<u8>> {
        self.through(b"\r\n").await
    }

    /// The bytes up to and including the next `delimiter`. The limit counts
    /// every byte consumed, so a delimiter arriving in the same read that
    /// crosses [`MAX_HEAD`] does not let an oversized message through.
    async fn through(&mut self, delimiter: &[u8]) -> Option<Vec<u8>> {
        loop {
            if let Some(start) = find(&self.buf, delimiter) {
                let end = start + delimiter.len();
                return (end <= MAX_HEAD).then(|| self.buf.drain(..end).collect());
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

/// A request or response head, parsed by `httparse`: its start line and
/// fields are validated there, and every field is re-serialized on its own
/// CRLF line, so nothing the peer framed oddly is passed through as is.
struct Head {
    /// Request: method, target, version. Response: version, status, reason.
    first: [String; 3],
    headers: Vec<(String, Vec<u8>)>,
}

/// Most fields accepted in one head.
const MAX_FIELDS: usize = 128;

impl Head {
    /// A request head, `raw` including its blank line.
    fn request(raw: &[u8]) -> Option<Self> {
        let mut fields = [httparse::EMPTY_HEADER; MAX_FIELDS];
        let mut parsed = httparse::Request::new(&mut fields);
        // The head must end exactly where the reader cut it: one ending
        // earlier (a bare-LF blank line) would leave bytes no one framed.
        if parsed.parse(raw).ok()? != httparse::Status::Complete(raw.len()) {
            return None;
        }
        let first = [
            parsed.method?.to_string(),
            parsed.path?.to_string(),
            format!("HTTP/1.{}", parsed.version?),
        ];
        Some(Self::with_fields(first, parsed.headers))
    }

    /// A response head, `raw` including its blank line.
    fn response(raw: &[u8]) -> Option<Self> {
        let mut fields = [httparse::EMPTY_HEADER; MAX_FIELDS];
        let mut parsed = httparse::Response::new(&mut fields);
        if parsed.parse(raw).ok()? != httparse::Status::Complete(raw.len()) {
            return None;
        }
        let first = [
            format!("HTTP/1.{}", parsed.version?),
            parsed.code?.to_string(),
            parsed.reason.unwrap_or_default().to_string(),
        ];
        Some(Self::with_fields(first, parsed.headers))
    }

    fn with_fields(first: [String; 3], fields: &[httparse::Header<'_>]) -> Self {
        let headers = fields
            .iter()
            .map(|field| (field.name.to_string(), field.value.to_vec()))
            .collect();
        Self { first, headers }
    }

    /// The values of a framing field `name`, split into its comma-separated
    /// elements and trimmed of SP/HTAB. `Ok(vec![])` when the field is
    /// absent; `Err` when any value holds a byte outside visible ASCII and
    /// SP/HTAB, since the proxy would then decide on something other than
    /// what it forwards.
    fn framing_values(&self, name: &str) -> Result<Vec<&str>, ()> {
        let mut out = Vec::new();
        for (_, value) in self
            .headers
            .iter()
            .filter(|(n, _)| n.eq_ignore_ascii_case(name))
        {
            if !value
                .iter()
                .all(|&b| b == b' ' || b == b'\t' || (0x21..=0x7e).contains(&b))
            {
                return Err(());
            }
            let text = std::str::from_utf8(value).map_err(|_| ())?;
            out.extend(text.split(',').map(|v| v.trim_matches([' ', '\t'])));
        }
        Ok(out)
    }

    /// Whether either side asked to close after this exchange. Connection
    /// options are whole tokens: `x-close-ish` is not `close`.
    fn closes(&self, version: &str) -> bool {
        let tokens = self.framing_values("connection").unwrap_or_default();
        let has = |token: &str| tokens.iter().any(|t| t.eq_ignore_ascii_case(token));
        if version == "HTTP/1.0" {
            return !has("keep-alive");
        }
        has("close")
    }

    /// The head re-serialized with `first` as its first line, skipping
    /// hop-by-hop proxy headers.
    fn to_wire(&self, first: &str) -> Vec<u8> {
        let mut out = format!("{first}\r\n").into_bytes();
        for (name, value) in &self.headers {
            let hop = ["proxy-connection", "proxy-authorization", "keep-alive"];
            if hop.iter().any(|h| name.eq_ignore_ascii_case(h)) {
                continue;
            }
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(b": ");
            out.extend_from_slice(value);
            out.extend_from_slice(b"\r\n");
        }
        out.extend_from_slice(b"\r\n");
        out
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
    let lengths = head.framing_values("content-length").ok()?;
    let codings = head.framing_values("transfer-encoding").ok()?;
    // A Connection field the proxy cannot read is refused like the others.
    head.framing_values("connection").ok()?;
    let version = if request {
        &head.first[2]
    } else {
        &head.first[0]
    };
    if version == "HTTP/1.0" && !codings.is_empty() {
        // RFC 9112 §6.1: Transfer-Encoding in an HTTP/1.0 message is faulty
        // framing.
        return None;
    }
    match (lengths.as_slice(), codings.as_slice()) {
        ([], []) if request => Some(Framing::None),
        ([], []) => Some(Framing::UntilClose),
        ([], [coding]) if coding.eq_ignore_ascii_case("chunked") => Some(Framing::Chunked),
        (all, []) => {
            // Plain digits only (`+5` and `5 5` are not lengths), and every
            // copy the same number: `005` and `5` agree.
            let mut parsed = all.iter().map(|v| {
                (!v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
                    .then(|| v.parse::<u64>().ok())
                    .flatten()
            });
            let first = parsed.next()??;
            parsed
                .all(|n| n == Some(first))
                .then_some(Framing::Length(first))
        }
        _ => None,
    }
}

/// The body framing of a response to `method`. The framing fields are
/// validated on every response head, then a 1xx, a HEAD answer, a 204 and
/// a 304 carry no body whatever they declare.
fn response_framing(head: &Head, method: &str) -> Option<Framing> {
    let status: u16 = head.first[1].parse().ok()?;
    let declared = framing(head, false)?;
    let bodiless = (100..200).contains(&status)
        || method.eq_ignore_ascii_case("HEAD")
        || status == 204
        || status == 304;
    Some(if bodiless { Framing::None } else { declared })
}

/// Writes `bytes` to `to`, charging them to the render's budget first.
async fn send<S: AsyncWrite + Unpin>(to: &mut S, bytes: &[u8], shared: &Shared) -> bool {
    shared.spend(bytes.len()) && to.write_all(bytes).await.is_ok()
}

/// Passes on `bytes` that were read from `from`: free when `from` is a
/// metered origin (they were charged on read), charged here otherwise. Bytes
/// the proxy writes of its own (framing it adds, its replies) go through
/// [`send`] instead, so every byte is charged exactly once.
async fn pass_on<A, B>(from: &Wire<A>, to: &mut B, bytes: &[u8], shared: &Shared) -> bool
where
    B: AsyncWrite + Unpin,
{
    if from.meter.is_some() {
        !shared.halted() && to.write_all(bytes).await.is_ok()
    } else {
        send(to, bytes, shared).await
    }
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
        if !pass_on(from, to, &chunk, shared).await {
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
        Framing::UntilClose => relay_until_close(from, to, shared).await,
        Framing::Chunked => loop {
            // Each chunk is re-framed from its parsed size: extensions and
            // trailers are dropped (a recipient must ignore them anyway), so
            // nothing odd in the original framing reaches the client. The
            // size lines and the closing CRLF are the proxy's own writes.
            let Some(size_line) = from.line().await else {
                return false;
            };
            let Some(size) = chunk_size(&size_line) else {
                return false;
            };
            if size > MAX_CHUNK || !send(to, format!("{size:x}\r\n").as_bytes(), shared).await {
                return false;
            }
            if size == 0 {
                // Skip any trailers, up to the blank line that ends the body,
                // within one head's worth of bytes in total.
                let mut trailers = 0usize;
                loop {
                    match from.line().await {
                        Some(line) if line == b"\r\n" => return send(to, b"\r\n", shared).await,
                        Some(line) => {
                            trailers += line.len();
                            if trailers > MAX_HEAD {
                                return false;
                            }
                        }
                        None => return false,
                    }
                }
            }
            // The chunk, then exactly the CRLF that must end it.
            if !copy_exact(from, to, size, shared).await {
                return false;
            }
            match from.line().await {
                Some(end) if end == b"\r\n" => {
                    if !pass_on(from, to, &end, shared).await {
                        return false;
                    }
                }
                _ => return false,
            }
        },
    }
}

/// The size a chunk-size line declares (RFC 9112 §7.1): hex digits, then
/// optional SP/HTAB and `;` with extensions, then CRLF. Leading zeros are
/// allowed and do not count toward the 16-digit limit; an all-zero size is
/// the last chunk. `None` for anything else.
fn chunk_size(line: &[u8]) -> Option<u64> {
    let line = line.strip_suffix(b"\r\n")?;
    let mut parts = line.splitn(2, |&b| b == b';');
    let digits = parts.next()?;
    let digits = match parts.next() {
        // Whitespace is allowed only before an extension's `;`.
        Some(_) => digits
            .iter()
            .rposition(|&b| b != b' ' && b != b'\t')
            .map_or(&digits[..0], |end| &digits[..=end]),
        None => digits,
    };
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    let significant = digits
        .iter()
        .position(|&b| b != b'0')
        .map_or(&digits[..0], |start| &digits[start..]);
    if significant.is_empty() {
        return Some(0);
    }
    if significant.len() > 16 {
        return None;
    }
    u64::from_str_radix(std::str::from_utf8(significant).ok()?, 16).ok()
}

/// Relays a body that ends when the upstream closes, re-framed as chunked
/// for the client. The final empty chunk goes out only on a clean end of
/// stream: a read error leaves the body unterminated, so the client sees a
/// failed response rather than a complete-looking truncated one.
async fn relay_until_close<A, B>(from: &mut Wire<A>, to: &mut B, shared: &Shared) -> bool
where
    A: AsyncRead + AsyncWrite + Unpin,
    B: AsyncWrite + Unpin,
{
    loop {
        if from.buf.is_empty() {
            match from.read_more().await {
                Ok(true) => continue,
                Ok(false) => return send(to, b"0\r\n\r\n", shared).await,
                Err(_) => return false,
            }
        }
        let piece = std::mem::take(&mut from.buf);
        // The size line and CRLF are the proxy's framing; the piece is the
        // origin's own bytes.
        if !send(to, format!("{:x}\r\n", piece.len()).as_bytes(), shared).await
            || !pass_on(from, to, &piece, shared).await
            || !send(to, b"\r\n", shared).await
        {
            return false;
        }
    }
}

/// Runs a blocking `lookup` off the async workers under the lookup cap.
/// Getting a slot and the lookup share one [`LOOKUP_TIMEOUT`]; `None` when
/// that runs out. The slot is held until the lookup itself returns, even
/// after its caller has stopped waiting.
async fn bounded_lookup<T, F>(lookups: &'static Semaphore, lookup: F) -> Option<T>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    let deadline = tokio::time::Instant::now() + LOOKUP_TIMEOUT;
    let permit = tokio::time::timeout_at(deadline, lookups.acquire())
        .await
        .ok()?
        .ok()?;
    let task = tokio::task::spawn_blocking(move || {
        let _slot = permit;
        lookup()
    });
    tokio::time::timeout_at(deadline, task).await.ok()?.ok()
}

/// Checks `url` and returns the address to dial, or `None` when it is
/// denied, the lookup does not finish in time, or the render has ended.
async fn pinned(shared: &Arc<Shared>, url: url::Url) -> Option<SocketAddr> {
    if !shared.admits(&url) {
        return None;
    }
    let check = shared.check.clone();
    let policy = shared.policy.clone();
    let addr = bounded_lookup(shared.lookups, move || check(&url, &policy))
        .await?
        .ok()?;
    (!shared.halted()).then_some(addr)
}

/// Dials the pinned address under the connect timeout.
async fn dial(shared: &Shared, addr: SocketAddr) -> Option<TcpStream> {
    let connect = (shared.dial)(addr);
    tokio::time::timeout(CONNECT_TIMEOUT, connect)
        .await
        .ok()?
        .ok()
}

/// Sends the fixed denial and records `url`. The recorded URL and the reply
/// are charged to the byte budget, which bounds the denial log too: a page
/// that floods denials runs out of budget and fails the render.
async fn deny<S: AsyncWrite + Unpin>(client: &mut S, url: &str, shared: &Shared) {
    if !shared.spend(url.len()) {
        return;
    }
    shared.deny(url);
    let response = format!(
        "HTTP/1.1 403 Forbidden\r\ncontent-type: text/plain\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{DENIAL_BODY}",
        DENIAL_BODY.len()
    );
    send(client, response.as_bytes(), shared).await;
}

/// Sends a bare status (no body) that ends the connection, charged to the
/// byte budget like every other byte the proxy writes.
async fn refuse<S: AsyncWrite + Unpin>(client: &mut S, status: &str, shared: &Shared) {
    let response = format!("HTTP/1.1 {status}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
    send(client, response.as_bytes(), shared).await;
}

/// The upstream connection a client connection is reusing, keyed by the
/// authority and pinned address it was opened for.
type Upstream = Option<(String, Wire<TcpStream>)>;

/// Serves one client connection: one tunnel, or a run of plain exchanges.
async fn serve_client(mut client: Wire<TcpStream>, shared: Arc<Shared>) {
    let mut upstream: Upstream = None;
    while let Some(raw) = client.head().await {
        let Some(head) = Head::request(&raw) else {
            refuse(&mut client.stream, "400 Bad Request", &shared).await;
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
    let target = format!("https://{authority}/");
    let Some(url) = url::Url::parse(&target).ok() else {
        refuse(&mut client.stream, "400 Bad Request", shared).await;
        return;
    };
    let Some(addr) = pinned(shared, url).await else {
        deny(&mut client.stream, &authority, shared).await;
        return;
    };
    let Some(upstream) = dial(shared, addr).await else {
        refuse(&mut client.stream, "502 Bad Gateway", shared).await;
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
            refuse(&mut client.stream, "400 Bad Request", shared).await;
            return false;
        }
    };
    let Some(body) = framing(head, true) else {
        refuse(&mut client.stream, "400 Bad Request", shared).await;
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
            refuse(&mut client.stream, "502 Bad Gateway", shared).await;
            return false;
        };
        *upstream = Some((key, Wire::metered(stream, shared)));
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
        let Some(mut head) = Head::response(&raw) else {
            // Includes a head that ends before the reader's boundary: what
            // came between would otherwise vanish from the body.
            refuse(client, "502 Bad Gateway", shared).await;
            return None;
        };
        let status: u16 = head.first[1].parse().ok()?;
        if status == 101 {
            // An upgrade would turn this exchange into a tunnel.
            return None;
        }
        // Framing is settled (and validated) before anything reaches the
        // client, so an ambiguous response is never half-forwarded.
        let body = response_framing(&head, method)?;
        let mut first = head.first.join(" ");
        let mut added = Vec::new();
        if body == Framing::UntilClose {
            // Re-framed as chunked, so a truncated body is visible. Chunked
            // framing needs an HTTP/1.1 status line, and the client
            // connection closes after this body either way.
            first = format!("HTTP/1.1 {} {}", head.first[1], head.first[2]);
            head.headers
                .retain(|(name, _)| !name.eq_ignore_ascii_case("connection"));
            added = vec![
                ("transfer-encoding", b"chunked".as_slice()),
                ("connection", b"close".as_slice()),
            ];
            for (name, value) in &added {
                head.headers.push(((*name).to_string(), value.to_vec()));
            }
        }
        // The origin's own head was charged when it was read; only the
        // fields the proxy added are charged here.
        let own: usize = added
            .iter()
            .map(|(name, value)| name.len() + 2 + value.len() + 2)
            .sum();
        if !shared.spend(own)
            || !pass_on(server, client, &head.to_wire(first.trim_end()), shared).await
        {
            return None;
        }
        if (100..200).contains(&status) {
            continue;
        }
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
/// (RFC 6265 5.4): a host-only cookie (no leading dot, as Chrome reports it)
/// matches that exact host; a domain cookie (`.a.test`) also matches its
/// subdomains.
#[must_use]
pub fn cookie_applies(host: &str, cookie_domain: &str) -> bool {
    let (bare, domain_cookie) = match cookie_domain.strip_prefix('.') {
        Some(rest) => (rest, true),
        None => (cookie_domain, false),
    };
    if bare.is_empty() {
        return false;
    }
    let host = host.to_ascii_lowercase();
    let bare = bare.to_ascii_lowercase();
    host == bare
        || (domain_cookie
            && host
                .strip_suffix(bare.as_str())
                .is_some_and(|rest| rest.ends_with('.')))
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Addresses the fake check pins hosts to. They are never connected to:
    /// the test dialer records them and connects to a local server instead.
    const PIN_A: &str = "203.0.113.1:80";
    const PIN_B: &str = "203.0.113.2:80";

    fn pin(addr: &str) -> SocketAddr {
        addr.parse().unwrap()
    }

    /// What a test proxy was asked to dial and check.
    #[derive(Default)]
    struct Calls {
        dialled: Mutex<Vec<SocketAddr>>,
        checked: Mutex<Vec<String>>,
    }

    /// A check that pins `a.test` to [`PIN_A`] and `b.test` to [`PIN_B`] and
    /// denies every other host.
    fn fake_check(calls: Arc<Calls>) -> Check {
        Arc::new(move |url: &url::Url, _: &SsrfPolicy| {
            let host = url.host_str().unwrap_or_default().to_string();
            calls.checked.lock().unwrap().push(host.clone());
            match host.as_str() {
                "a.test" => Ok(pin(PIN_A)),
                "b.test" => Ok(pin(PIN_B)),
                _ => Err(NabError::SsrfBlocked(format!("{host} denied"))),
            }
        })
    }

    /// A dialer that records the pinned address and connects to `server`.
    fn fake_dial(calls: Arc<Calls>, server: SocketAddr) -> Dial {
        Arc::new(move |addr| {
            calls.dialled.lock().unwrap().push(addr);
            Box::pin(TcpStream::connect(server))
        })
    }

    fn leaked_lookup_cap() -> &'static Semaphore {
        Box::leak(Box::new(Semaphore::new(MAX_LOOKUPS)))
    }

    async fn proxy_with(check: Check, dial: Dial, budget: usize) -> RenderProxy {
        let seams = Seams {
            check,
            dial,
            budget,
            lookups: leaked_lookup_cap(),
        };
        RenderProxy::start_with(SsrfPolicy::deny_all(), seams)
            .await
            .unwrap()
    }

    /// A proxy over the fake check, dialling `server`.
    async fn test_proxy(server: SocketAddr) -> (RenderProxy, Arc<Calls>) {
        let calls = Arc::new(Calls::default());
        let check = fake_check(calls.clone());
        let dial = fake_dial(calls.clone(), server);
        (proxy_with(check, dial, RENDER_BYTE_BUDGET).await, calls)
    }

    /// Each request head (and its Content-Length or chunked body, raw) an
    /// origin received.
    type Seen = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

    /// An HTTP origin answering every request with `reply`, keeping each
    /// connection open for the next request.
    async fn origin(reply: &'static str) -> (SocketAddr, Seen) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Seen::default();
        let log = seen.clone();
        tokio::spawn(async move {
            while let Ok((conn, _)) = listener.accept().await {
                let log = log.clone();
                tokio::spawn(async move {
                    let mut wire = Wire::new(conn);
                    while let Some(raw) = wire.head().await {
                        let head = Head::request(&raw).unwrap();
                        let mut body = Vec::new();
                        let framing = framing(&head, true).unwrap();
                        copy_body(&mut wire, &mut body, framing, &unlimited()).await;
                        let text = String::from_utf8_lossy(&raw).into_owned();
                        log.lock().unwrap().push((text, body));
                        // Like a real server, a HEAD answer carries no body.
                        let answer = if head.first[0] == "HEAD" {
                            reply.split_inclusive("\r\n\r\n").next().unwrap_or(reply)
                        } else {
                            reply
                        };
                        if wire.stream.write_all(answer.as_bytes()).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        (addr, seen)
    }

    /// Budget bookkeeping for test-side copies, which nothing limits.
    fn unlimited() -> Shared {
        Shared {
            policy: SsrfPolicy::deny_all(),
            check: Arc::new(|_: &url::Url, _: &SsrfPolicy| {
                Err(NabError::SsrfBlocked(String::new()))
            }),
            dial: Arc::new(|addr| Box::pin(TcpStream::connect(addr))),
            lookups: leaked_lookup_cap(),
            token_path: String::new(),
            challenge_seen: AtomicBool::new(false),
            armed: Mutex::new(None),
            denials: Mutex::new(Vec::new()),
            budget_left: AtomicUsize::new(usize::MAX),
            exhausted: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            stop: Notify::new(),
        }
    }

    /// A client connection to `proxy`, read through a [`Wire`].
    async fn client(proxy: &RenderProxy) -> Wire<TcpStream> {
        let conn = TcpStream::connect(("127.0.0.1", proxy.port)).await.unwrap();
        Wire::new(conn)
    }

    /// Sends `request` and reads one response: its head and its body.
    async fn ask(conn: &mut Wire<TcpStream>, request: &str, method: &str) -> (String, Vec<u8>) {
        conn.stream.write_all(request.as_bytes()).await.unwrap();
        let Some(raw) = conn.head().await else {
            return (String::new(), Vec::new());
        };
        let head = Head::response(&raw).unwrap();
        let mut body = Vec::new();
        let framing = response_framing(&head, method).unwrap();
        copy_body(conn, &mut body, framing, &unlimited()).await;
        (String::from_utf8_lossy(&raw).into_owned(), body)
    }

    const OK_HELLO: &str = "HTTP/1.1 200 OK\r\ncontent-length: 5\r\n\r\nhello";

    fn first_lines(seen: &Seen) -> Vec<String> {
        seen.lock()
            .unwrap()
            .iter()
            .map(|(head, _)| head.lines().next().unwrap_or_default().to_string())
            .collect()
    }

    fn dialled(calls: &Calls) -> Vec<SocketAddr> {
        calls.dialled.lock().unwrap().clone()
    }

    fn assert_no_dial(calls: &Calls) {
        assert_eq!(dialled(calls), Vec::<SocketAddr>::new());
    }

    #[tokio::test]
    async fn keepalive_checks_each_request_and_dials_each_pin() {
        let (server, seen) = origin(OK_HELLO).await;
        let (proxy, calls) = test_proxy(server).await;
        let mut conn = client(&proxy).await;
        let a = ask(
            &mut conn,
            "GET http://a.test/1 HTTP/1.1\r\nHost: a.test\r\n\r\n",
            "GET",
        )
        .await;
        let b = ask(
            &mut conn,
            "GET http://b.test/2 HTTP/1.1\r\nHost: b.test\r\n\r\n",
            "GET",
        )
        .await;
        assert_eq!(a.1, b"hello");
        assert_eq!(b.1, b"hello");
        assert_eq!(dialled(&calls), vec![pin(PIN_A), pin(PIN_B)]);
        // Forwarded in origin-form, not absolute-form.
        assert_eq!(first_lines(&seen), ["GET /1 HTTP/1.1", "GET /2 HTTP/1.1"]);
    }

    #[tokio::test]
    async fn keepalive_second_host_denied_without_dial() {
        let (server, _) = origin(OK_HELLO).await;
        let (proxy, calls) = test_proxy(server).await;
        let mut conn = client(&proxy).await;
        let a = ask(
            &mut conn,
            "GET http://a.test/1 HTTP/1.1\r\nHost: a.test\r\n\r\n",
            "GET",
        )
        .await;
        let c = ask(
            &mut conn,
            "GET http://c.test/2 HTTP/1.1\r\nHost: c.test\r\n\r\n",
            "GET",
        )
        .await;
        assert_eq!(a.1, b"hello");
        assert!(c.0.starts_with("HTTP/1.1 403"), "{:?}", c.0);
        assert_eq!(c.1, b"blocked by nab SSRF policy");
        assert_eq!(dialled(&calls), vec![pin(PIN_A)]);
        assert_eq!(proxy.denials(), ["http://c.test/2"]);
    }

    #[tokio::test]
    async fn denial_body_is_the_fixed_text() {
        assert_eq!(DENIAL_BODY, "blocked by nab SSRF policy");
    }

    #[tokio::test]
    async fn post_body_forwarded_byte_exact() {
        let (server, seen) = origin(OK_HELLO).await;
        let (proxy, _) = test_proxy(server).await;
        let mut conn = client(&proxy).await;
        let post =
            "POST http://a.test/form HTTP/1.1\r\nHost: a.test\r\ncontent-length: 7\r\n\r\nx=1&y=2";
        let reply = ask(&mut conn, post, "POST").await;
        assert_eq!(reply.1, b"hello");
        let received = seen.lock().unwrap().clone();
        assert_eq!(received.len(), 1);
        assert_eq!(received[0].1, b"x=1&y=2");
    }

    #[tokio::test]
    async fn head_response_has_no_body_and_next_request_parses() {
        let (server, seen) = origin(OK_HELLO).await;
        let (proxy, _) = test_proxy(server).await;
        let mut conn = client(&proxy).await;
        let head = ask(
            &mut conn,
            "HEAD http://a.test/h HTTP/1.1\r\nHost: a.test\r\n\r\n",
            "HEAD",
        )
        .await;
        assert!(head.0.starts_with("HTTP/1.1 200"), "{:?}", head.0);
        assert_eq!(head.1, Vec::<u8>::new());
        // The HEAD answer's Content-Length did not make the proxy wait for a
        // body, so the same connection carries the next exchange intact.
        let next = ask(
            &mut conn,
            "GET http://a.test/g HTTP/1.1\r\nHost: a.test\r\n\r\n",
            "GET",
        )
        .await;
        assert_eq!(next.1, b"hello");
        assert_eq!(first_lines(&seen), ["HEAD /h HTTP/1.1", "GET /g HTTP/1.1"]);
    }

    #[tokio::test]
    async fn chunked_request_body_forwarded_and_chunked_response_relayed() {
        let chunked = "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\n\r\n";
        let (server, seen) = origin(chunked).await;
        let (proxy, _) = test_proxy(server).await;
        let mut conn = client(&proxy).await;
        let request = "POST http://a.test/c HTTP/1.1\r\nHost: a.test\r\ntransfer-encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n";
        let reply = ask(&mut conn, request, "POST").await;
        assert_eq!(reply.1, b"3\r\nabc\r\n0\r\n\r\n");
        let received = seen.lock().unwrap().clone();
        assert_eq!(received[0].1, b"5\r\nhello\r\n0\r\n\r\n");
        // Still usable afterwards: the chunked framing ended where it should.
        let again = ask(
            &mut conn,
            "GET http://a.test/2 HTTP/1.1\r\nHost: a.test\r\n\r\n",
            "GET",
        )
        .await;
        assert_eq!(again.1, b"3\r\nabc\r\n0\r\n\r\n");
    }

    #[tokio::test]
    async fn conflicting_length_and_chunked_refused_without_check_or_dial() {
        let (server, seen) = origin(OK_HELLO).await;
        let (proxy, calls) = test_proxy(server).await;
        let mut conn = client(&proxy).await;
        let smuggle = "POST http://a.test/ HTTP/1.1\r\nHost: a.test\r\ncontent-length: 4\r\ntransfer-encoding: chunked\r\n\r\n0\r\n\r\n";
        let reply = ask(&mut conn, smuggle, "POST").await;
        assert!(reply.0.starts_with("HTTP/1.1 400"), "{:?}", reply.0);
        assert_no_dial(&calls);
        assert!(calls.checked.lock().unwrap().is_empty());
        assert!(seen.lock().unwrap().is_empty());
    }

    /// Sends `bytes` raw and returns whatever the proxy answers before it
    /// closes, bounded so a wrong implementation fails instead of hanging.
    async fn send_raw(proxy: &RenderProxy, bytes: &[u8]) -> Vec<u8> {
        let Ok(mut conn) = TcpStream::connect(("127.0.0.1", proxy.port)).await else {
            // A halted proxy no longer listens.
            return Vec::new();
        };
        let _ = conn.write_all(bytes).await;
        let mut answer = Vec::new();
        let reading = conn.read_to_end(&mut answer);
        let _ = tokio::time::timeout(Duration::from_secs(5), reading).await;
        answer
    }

    /// One GET for `a.test` through a proxy whose origin answers `reply`.
    async fn exchange_with(reply: &'static str) -> Vec<u8> {
        let (server, _) = origin(reply).await;
        let (proxy, _) = test_proxy(server).await;
        send_raw(
            &proxy,
            b"GET http://a.test/ HTTP/1.1\r\nHost: a.test\r\n\r\n",
        )
        .await
    }

    #[tokio::test]
    async fn ambiguous_response_framing_forwards_nothing() {
        let reply =
            "HTTP/1.1 200 OK\r\ncontent-length: 3\r\ntransfer-encoding: chunked\r\n\r\n0\r\n\r\n";
        let answer = exchange_with(reply).await;
        assert_eq!(
            answer,
            Vec::<u8>::new(),
            "{:?}",
            String::from_utf8_lossy(&answer)
        );
    }

    /// How a [`scripted_origin`] ends its one connection.
    #[derive(Clone, Copy)]
    enum Ending {
        /// An ordinary close: the proxy reads a clean end of stream.
        Close,
        /// A TCP reset a moment after the reply, so the proxy's next read
        /// fails rather than ending.
        Reset,
    }

    /// An origin that takes one request head, writes `reply` byte for byte,
    /// then ends the connection as `ending` says.
    async fn scripted_origin(reply: &'static [u8], ending: Ending) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let Ok((conn, _)) = listener.accept().await else {
                return;
            };
            let mut wire = Wire::new(conn);
            wire.head().await;
            let _ = wire.stream.write_all(reply).await;
            if let Ending::Reset = ending {
                // Long enough for the proxy to read the reply first.
                tokio::time::sleep(Duration::from_millis(300)).await;
                let _ = wire.stream.set_zero_linger();
            }
        });
        addr
    }

    /// One GET for `a.test` through a proxy over `server`.
    async fn get_through(server: SocketAddr) -> Vec<u8> {
        let (proxy, _) = test_proxy(server).await;
        send_raw(
            &proxy,
            b"GET http://a.test/ HTTP/1.1\r\nHost: a.test\r\n\r\n",
        )
        .await
    }

    #[tokio::test]
    async fn reset_mid_body_never_sends_the_final_chunk() {
        let server = scripted_origin(b"HTTP/1.1 200 OK\r\n\r\npartial", Ending::Reset).await;
        let answer = get_through(server).await;
        let text = String::from_utf8_lossy(&answer);
        assert!(text.starts_with("HTTP/1.1 200 OK\r\n"), "{text:?}");
        // The client must be able to tell the body is incomplete: it is
        // framed as chunked, and the chunk that would end it never comes.
        // A plain close after the bytes would look like a whole body.
        let (head, body) = text.split_once("\r\n\r\n").unwrap_or_default();
        assert!(
            head.to_ascii_lowercase()
                .contains("\r\ntransfer-encoding: chunked"),
            "{text:?}"
        );
        assert!(
            body.starts_with(char::is_alphanumeric),
            "no chunk relayed: {text:?}"
        );
        assert!(!body.ends_with("0\r\n\r\n"), "{text:?}");
    }

    #[tokio::test]
    async fn clean_close_ends_the_body_with_the_final_chunk() {
        let server = scripted_origin(b"HTTP/1.1 200 OK\r\n\r\nwhole", Ending::Close).await;
        let answer = get_through(server).await;
        let text = String::from_utf8_lossy(&answer);
        assert!(text.starts_with("HTTP/1.1 200 OK\r\n"), "{text:?}");
        assert!(
            text.ends_with("\r\n\r\n5\r\nwhole\r\n0\r\n\r\n"),
            "{text:?}"
        );
    }

    #[tokio::test]
    async fn non_utf8_header_value_relayed_unchanged() {
        let reply: &[u8] = b"HTTP/1.1 200 OK\r\nx-raw: caf\xe9\r\ncontent-length: 5\r\n\r\nhello";
        let answer = get_through(scripted_origin(reply, Ending::Close).await).await;
        let text = String::from_utf8_lossy(&answer);
        assert!(text.starts_with("HTTP/1.1 200 OK\r\n"), "{text:?}");
        assert!(
            find(&answer, b"\r\nx-raw: caf\xe9\r\n").is_some(),
            "{text:?}"
        );
        assert!(answer.ends_with(b"\r\n\r\nhello"), "{text:?}");
    }

    #[tokio::test]
    async fn bodiless_status_with_ambiguous_framing_forwards_nothing() {
        let reply =
            "HTTP/1.1 204 No Content\r\ncontent-length: 3\r\ntransfer-encoding: chunked\r\n\r\n";
        let answer = exchange_with(reply).await;
        assert_eq!(
            answer,
            Vec::<u8>::new(),
            "{:?}",
            String::from_utf8_lossy(&answer)
        );
    }

    #[tokio::test]
    async fn bare_line_feed_splits_fields_and_their_framing_is_honoured() {
        let (server, seen) = origin(OK_HELLO).await;
        let (proxy, _) = test_proxy(server).await;
        let request = b"POST http://a.test/ HTTP/1.1\r\nHost: a.test\r\nx-note: a\ncontent-length: 5\r\nconnection: close\r\n\r\nhello";
        let answer = send_raw(&proxy, request).await;
        let text = String::from_utf8_lossy(&answer);
        assert!(text.ends_with("\r\n\r\nhello"), "{text:?}");
        let received = seen.lock().unwrap().clone();
        assert_eq!(received.len(), 1);
        assert!(
            received[0]
                .0
                .contains("\r\nx-note: a\r\ncontent-length: 5\r\n"),
            "{:?}",
            received[0].0
        );
        assert_eq!(received[0].1, b"hello");
    }

    #[tokio::test]
    async fn huge_chunk_sizes_end_the_exchange() {
        // Sizes that wrap when two is added for the CRLF.
        for size in ["ffffffffffffffff", "fffffffffffffffe"] {
            let reply = format!(
                "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n{size}\r\nabc\r\n0\r\n\r\n"
            );
            let answer = exchange_with(Box::leak(reply.into_boxed_str())).await;
            let text = String::from_utf8_lossy(&answer);
            assert!(
                !text.contains("abc"),
                "{size}: chunk data relayed: {text:?}"
            );
        }
    }

    #[tokio::test]
    async fn head_ending_at_a_bare_lf_blank_line_is_refused() {
        // Response side: httparse ends this head at `\n\n`; everything up to
        // the CRLFCRLF the reader cut at would be lost from the body.
        let reply: &[u8] = b"HTTP/1.1 200 OK\ncontent-length: 4\n\nbody\r\n\r\n";
        let answer = get_through(scripted_origin(reply, Ending::Close).await).await;
        let text = String::from_utf8_lossy(&answer);
        assert!(text.starts_with("HTTP/1.1 502"), "response: {text:?}");
        // Request side: a second request hidden after the early end.
        let (server, seen) = origin(OK_HELLO).await;
        let (proxy, calls) = test_proxy(server).await;
        let request = b"GET http://a.test/ HTTP/1.1\nHost: a.test\n\nGET http://b.test/x HTTP/1.1\r\nHost: b.test\r\n\r\n";
        let _ = send_raw(&proxy, request).await;
        assert_no_dial(&calls);
        assert!(seen.lock().unwrap().is_empty(), "request forwarded");
    }

    #[tokio::test]
    async fn non_ascii_framing_value_refused_both_ways() {
        for field in [
            &b"content-length: 5\xff"[..],
            b"transfer-encoding: chunked\xff",
            b"connection: close\xff",
            b"content-length: +5",
            b"content-length: 5 5",
            b"content-length: ",
        ] {
            let name = String::from_utf8_lossy(field).into_owned();
            let mut reply = b"HTTP/1.1 200 OK\r\n".to_vec();
            reply.extend_from_slice(field);
            reply.extend_from_slice(b"\r\n\r\nhello");
            let reply: &'static [u8] = Box::leak(reply.into_boxed_slice());
            let answer = get_through(scripted_origin(reply, Ending::Close).await).await;
            let text = String::from_utf8_lossy(&answer);
            assert!(!text.contains("200 OK"), "response {name:?}: {text:?}");

            let (server, seen) = origin(OK_HELLO).await;
            let (proxy, calls) = test_proxy(server).await;
            let mut request = b"POST http://a.test/ HTTP/1.1\r\nHost: a.test\r\n".to_vec();
            request.extend_from_slice(field);
            request.extend_from_slice(b"\r\n\r\nhello");
            let _ = send_raw(&proxy, &request).await;
            assert_no_dial(&calls);
            assert!(
                seen.lock().unwrap().is_empty(),
                "request {name:?} forwarded"
            );
        }
    }

    #[tokio::test]
    async fn rechunked_http10_response_is_sent_as_http11() {
        // Chunked framing means nothing on an HTTP/1.0 status line.
        let server = scripted_origin(b"HTTP/1.0 200 OK\r\n\r\nwhole", Ending::Close).await;
        let answer = get_through(server).await;
        let text = String::from_utf8_lossy(&answer);
        assert!(text.starts_with("HTTP/1.1 200"), "{text:?}");
        let (head, _) = text.split_once("\r\n\r\n").unwrap_or_default();
        assert!(
            head.to_ascii_lowercase()
                .contains("\r\ntransfer-encoding: chunked"),
            "{text:?}"
        );
        assert!(
            head.to_ascii_lowercase().contains("\r\nconnection: close"),
            "{text:?}"
        );
        assert!(
            text.ends_with("\r\n\r\n5\r\nwhole\r\n0\r\n\r\n"),
            "{text:?}"
        );
    }

    #[test]
    fn connection_tokens_are_whole_words() {
        let head = |value: &str| {
            let raw = format!("GET / HTTP/1.1\r\nHost: a.test\r\nconnection: {value}\r\n\r\n");
            Head::request(raw.as_bytes()).unwrap()
        };
        assert!(!head("x-close-ish").closes("HTTP/1.1"));
        assert!(head("Keep-Alive, CLOSE").closes("HTTP/1.1"));
        assert!(head("not-keep-alive").closes("HTTP/1.0"));
        assert!(!head("keep-alive").closes("HTTP/1.0"));
    }

    #[tokio::test]
    async fn http10_with_transfer_encoding_refused_both_ways() {
        let reply: &[u8] =
            b"HTTP/1.0 200 OK\r\ntransfer-encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n";
        let answer = get_through(scripted_origin(reply, Ending::Close).await).await;
        let text = String::from_utf8_lossy(&answer);
        assert!(!text.contains("hello"), "response: {text:?}");
        let (server, seen) = origin(OK_HELLO).await;
        let (proxy, calls) = test_proxy(server).await;
        let request = b"POST http://a.test/ HTTP/1.0\r\nHost: a.test\r\ntransfer-encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n";
        let _ = send_raw(&proxy, request).await;
        assert_no_dial(&calls);
        assert!(seen.lock().unwrap().is_empty(), "request forwarded");
    }

    #[tokio::test]
    async fn duplicate_content_length_compared_as_numbers() {
        let same: &[u8] =
            b"HTTP/1.1 200 OK\r\ncontent-length: 005\r\ncontent-length: 5\r\n\r\nhello";
        let answer = get_through(scripted_origin(same, Ending::Close).await).await;
        let text = String::from_utf8_lossy(&answer);
        assert!(text.ends_with("hello"), "005 vs 5: {text:?}");
        let differ: &[u8] =
            b"HTTP/1.1 200 OK\r\ncontent-length: 5\r\ncontent-length: 6\r\n\r\nhello!";
        let answer = get_through(scripted_origin(differ, Ending::Close).await).await;
        let text = String::from_utf8_lossy(&answer);
        assert!(!text.contains("hello"), "5 vs 6: {text:?}");
    }

    #[tokio::test]
    async fn chunk_size_accepts_bws_and_leading_zeros() {
        let relayed = |size: &str| {
            let reply = format!(
                "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n{size}\r\nhello\r\n0\r\n\r\n"
            );
            exchange_with(Box::leak(reply.into_boxed_str()))
        };
        // Valid per RFC 9112 §7.1: BWS before `;`, any number of leading zeros.
        for size in ["5 ;x", "5\t;x", "00000000000000000005", "0005"] {
            let answer = relayed(size).await;
            let text = String::from_utf8_lossy(&answer);
            assert!(text.contains("hello"), "{size:?} refused: {text:?}");
        }
        // An all-zero size, with or without an extension, is the last chunk.
        for last in ["0000", "00;x=1"] {
            let reply = format!(
                "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n5\r\nhello\r\n{last}\r\n\r\n"
            );
            let answer = exchange_with(Box::leak(reply.into_boxed_str())).await;
            let text = String::from_utf8_lossy(&answer);
            assert!(text.ends_with("hello\r\n0\r\n\r\n"), "{last:?}: {text:?}");
        }
        // Still refused: leading space, junk without `;`, 17 significant digits.
        for size in [" 5", "5 x", "10000000000000005"] {
            let answer = relayed(size).await;
            let text = String::from_utf8_lossy(&answer);
            assert!(!text.contains("hello"), "{size:?} relayed: {text:?}");
        }
    }

    /// A proxy with a `budget`-byte budget over `server`, and one GET for
    /// `a.test` through it.
    async fn get_with_budget(server: SocketAddr, budget: usize) -> (RenderProxy, Vec<u8>) {
        let calls = Arc::new(Calls::default());
        let check = fake_check(calls.clone());
        let proxy = proxy_with(check, fake_dial(calls, server), budget).await;
        let request = b"GET http://a.test/ HTTP/1.1\r\nHost: a.test\r\n\r\n";
        let answer = send_raw(&proxy, request).await;
        (proxy, answer)
    }

    #[tokio::test]
    async fn trailers_over_the_total_cap_end_the_body() {
        // Over the cap in total, each line well under it; a budget big enough
        // that only the cap can act.
        let mut reply = b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n0\r\n".to_vec();
        let line = format!("x-t: {}\r\n", "t".repeat(1000));
        while reply.len() < 2 * MAX_HEAD {
            reply.extend_from_slice(line.as_bytes());
        }
        reply.extend_from_slice(b"\r\n");
        let reply: &'static [u8] = Box::leak(reply.into_boxed_slice());
        let server = scripted_origin(reply, Ending::Close).await;
        let (proxy, answer) = get_with_budget(server, RENDER_BYTE_BUDGET).await;
        let text = String::from_utf8_lossy(&answer);
        assert!(!text.ends_with("0\r\n\r\n"), "uncapped trailers: {text:?}");
        assert!(
            !proxy.budget_exhausted(),
            "the cap, not the budget, must act"
        );
    }

    #[tokio::test]
    async fn origin_bytes_charged_on_read() {
        let filler = "f".repeat(3_000);
        // One row per path where origin bytes are read but not forwarded;
        // each row exceeds the 2 000-byte budget only through those bytes.
        let rows = [
            (
                "stripped keep-alive field",
                format!(
                    "HTTP/1.1 200 OK\r\nkeep-alive: {filler}\r\ncontent-length: 5\r\n\r\nhello"
                ),
            ),
            (
                "chunk extension",
                format!(
                    "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n5;{filler}\r\nhello\r\n0\r\n\r\n"
                ),
            ),
            (
                "trailers",
                format!(
                    "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\nx-t: {filler}\r\n\r\n"
                ),
            ),
        ];
        for (row, reply) in rows {
            let reply: &'static [u8] = Box::leak(reply.into_boxed_str()).as_bytes();
            let server = scripted_origin(reply, Ending::Close).await;
            let (proxy, answer) = get_with_budget(server, 2_000).await;
            assert!(proxy.budget_exhausted(), "{row}: dropped bytes were free");
            let text = String::from_utf8_lossy(&answer);
            // The response never completes once the budget is spent.
            let complete = text.ends_with("hello") || text.ends_with("0\r\n\r\n");
            assert!(!complete, "{row}: relayed past the budget: {text:?}");
        }
    }

    #[tokio::test]
    async fn synthesized_framing_is_charged_once() {
        // Chunked in, re-framed chunked out: the origin's bytes are charged
        // once on read, and only the framing the proxy writes itself (the
        // `5\r\n` and `0\r\n` size lines and the closing CRLF) on write.
        const REPLY: &str =
            "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n";
        let forwarded_request = "GET / HTTP/1.1\r\nHost: a.test\r\n\r\n".len();
        let exact = forwarded_request + REPLY.len() + "5\r\n0\r\n\r\n".len();
        for (budget, whole) in [(exact, true), (exact - 1, false)] {
            let server = scripted_origin(REPLY.as_bytes(), Ending::Close).await;
            let (proxy, answer) = get_with_budget(server, budget).await;
            let text = String::from_utf8_lossy(&answer);
            assert_eq!(
                text.ends_with("hello\r\n0\r\n\r\n"),
                whole,
                "{budget}: {text:?}"
            );
            assert_eq!(proxy.budget_exhausted(), !whole, "{budget}");
        }
    }

    #[tokio::test]
    async fn chunk_without_its_crlf_ends_the_exchange() {
        let reply = "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n3\r\nabcXY0\r\n\r\n";
        let answer = exchange_with(reply).await;
        let text = String::from_utf8_lossy(&answer);
        assert!(
            !text.contains("XY"),
            "bad chunk terminator relayed: {text:?}"
        );
    }

    #[tokio::test]
    async fn denials_are_charged_to_the_budget() {
        let calls = Arc::new(Calls::default());
        let check = fake_check(calls.clone());
        let proxy = proxy_with(check, fake_dial(calls, pin(PIN_A)), 2_000).await;
        let path = "p".repeat(100);
        let request = format!("GET http://c.test/{path} HTTP/1.1\r\nHost: c.test\r\n\r\n");
        for _ in 0..20 {
            let _ = send_raw(&proxy, request.as_bytes()).await;
        }
        // Each denial costs its URL plus the 403; 20 of them exceed 2000 bytes.
        assert!(proxy.budget_exhausted(), "denials were free");
        assert!(
            proxy.denials().len() < 20,
            "denial log grew past the budget"
        );
        assert_eq!(
            proxy.denials().first().map(String::as_str),
            Some(format!("http://c.test/{path}").as_str())
        );
    }

    #[tokio::test]
    async fn head_over_the_limit_refused_even_with_its_terminator() {
        let (server, seen) = origin(OK_HELLO).await;
        let (proxy, calls) = test_proxy(server).await;
        // Over the limit by a little, terminator included: a reader that
        // checks the limit only while still searching would accept it.
        let pad = "x".repeat(MAX_HEAD - 30);
        let request =
            format!("GET http://a.test/ HTTP/1.1\r\nHost: a.test\r\nX-Pad: {pad}\r\n\r\n");
        let answer = send_raw(&proxy, request.as_bytes()).await;
        assert_no_dial(&calls);
        assert!(seen.lock().unwrap().is_empty(), "oversized head forwarded");
        let text = String::from_utf8_lossy(&answer);
        assert!(!text.starts_with("HTTP/1.1 200"), "{text:?}");
    }

    #[tokio::test]
    async fn origin_form_request_refused() {
        let (server, _) = origin(OK_HELLO).await;
        let (proxy, calls) = test_proxy(server).await;
        let mut conn = client(&proxy).await;
        let reply = ask(&mut conn, "GET /x HTTP/1.1\r\nHost: a.test\r\n\r\n", "GET").await;
        assert!(reply.0.starts_with("HTTP/1.1 400"), "{:?}", reply.0);
        assert_no_dial(&calls);
    }

    /// A server that echoes every byte back on each connection.
    async fn echo_server() -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut conn, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let (mut read, mut write) = conn.split();
                    let _ = tokio::io::copy(&mut read, &mut write).await;
                });
            }
        });
        addr
    }

    const ESTABLISHED: &[u8] = b"HTTP/1.1 200 Connection Established\r\n\r\n";

    /// Opens a CONNECT tunnel to `authority` and returns the stream with
    /// everything read before the first tunnel byte.
    async fn connect(proxy: &RenderProxy, authority: &str) -> (TcpStream, Vec<u8>) {
        let mut conn = TcpStream::connect(("127.0.0.1", proxy.port)).await.unwrap();
        let request = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n\r\n");
        conn.write_all(request.as_bytes()).await.unwrap();
        let mut answer = vec![0u8; ESTABLISHED.len()];
        let got = tokio::time::timeout(Duration::from_secs(5), conn.read_exact(&mut answer)).await;
        if !matches!(got, Ok(Ok(_))) {
            answer.clear();
        }
        (conn, answer)
    }

    #[tokio::test]
    async fn connect_allowed_answers_200_then_splices_both_ways() {
        let server = echo_server().await;
        let (proxy, calls) = test_proxy(server).await;
        let (mut tunnel, answer) = connect(&proxy, "a.test:443").await;
        assert_eq!(answer, ESTABLISHED);
        tunnel.write_all(b"ping").await.unwrap();
        let mut echoed = [0u8; 4];
        tunnel.read_exact(&mut echoed).await.unwrap();
        assert_eq!(&echoed, b"ping");
        assert_eq!(dialled(&calls), vec![pin(PIN_A)]);
    }

    #[tokio::test]
    async fn connect_denied_gets_403_and_no_dial() {
        let server = echo_server().await;
        let (proxy, calls) = test_proxy(server).await;
        let mut conn = TcpStream::connect(("127.0.0.1", proxy.port)).await.unwrap();
        conn.write_all(b"CONNECT c.test:443 HTTP/1.1\r\nHost: c.test:443\r\n\r\n")
            .await
            .unwrap();
        let mut answer = String::new();
        // A wrong dial would leave a live tunnel open: fail, not hang.
        let reading = conn.read_to_string(&mut answer);
        let read = tokio::time::timeout(Duration::from_secs(5), reading);
        assert!(read.await.is_ok(), "denied CONNECT left the tunnel open");
        assert!(answer.starts_with("HTTP/1.1 403"), "{answer:?}");
        assert!(answer.ends_with("blocked by nab SSRF policy"), "{answer:?}");
        assert_no_dial(&calls);
        assert_eq!(proxy.denials(), ["c.test:443"]);
    }

    #[test]
    fn render_byte_budget_is_eighty_mib() {
        assert_eq!(RENDER_BYTE_BUDGET, 83_886_080);
    }

    /// Bytes one 100-byte echo round trip through a fresh tunnel charges:
    /// the 200 line plus 100 bytes each way.
    const TUNNEL_ROUND_TRIP: usize = ESTABLISHED.len() + 200;

    /// Runs one 100-byte echo through a tunnel on a proxy with `budget`;
    /// returns whether the full echo came back, and the proxy.
    async fn echo_under_budget(budget: usize) -> (bool, RenderProxy) {
        let server = echo_server().await;
        let calls = Arc::new(Calls::default());
        let check = fake_check(calls.clone());
        let proxy = proxy_with(check, fake_dial(calls, server), budget).await;
        let (mut tunnel, answer) = connect(&proxy, "a.test:443").await;
        assert_eq!(answer, ESTABLISHED);
        tunnel.write_all(&[7u8; 100]).await.unwrap();
        let mut back = vec![0u8; 100];
        let read = tokio::time::timeout(Duration::from_secs(2), tunnel.read_exact(&mut back));
        (matches!(read.await, Ok(Ok(_))), proxy)
    }

    #[tokio::test]
    async fn budget_exact_amount_relays_one_byte_less_stops() {
        let (full, proxy) = echo_under_budget(TUNNEL_ROUND_TRIP).await;
        assert!(full, "the exact budget must carry the whole round trip");
        assert!(!proxy.budget_exhausted());
        let (full, proxy) = echo_under_budget(TUNNEL_ROUND_TRIP - 1).await;
        assert!(!full, "one byte under the budget must not carry it");
        assert!(proxy.budget_exhausted());
    }

    #[tokio::test]
    async fn budget_exhaustion_closes_every_relay() {
        let (http_server, _) = origin(OK_HELLO).await;
        let echo = echo_server().await;
        let calls = Arc::new(Calls::default());
        let check = fake_check(calls.clone());
        // a.test goes to the HTTP origin, b.test to the echo server.
        let dial: Dial = Arc::new(move |addr| {
            let to = if addr == pin(PIN_A) {
                http_server
            } else {
                echo
            };
            Box::pin(TcpStream::connect(to))
        });
        let proxy = proxy_with(check, dial, 4096).await;
        // A plain keep-alive connection, idle after one exchange.
        let mut plain = client(&proxy).await;
        let first = ask(
            &mut plain,
            "GET http://a.test/ HTTP/1.1\r\nHost: a.test\r\n\r\n",
            "GET",
        )
        .await;
        assert_eq!(first.1, b"hello");
        // A tunnel that then pushes past the budget.
        let (mut tunnel, answer) = connect(&proxy, "b.test:443").await;
        assert_eq!(answer, ESTABLISHED);
        let _ = tunnel.write_all(&[1u8; 8192]).await;
        let mut sink = Vec::new();
        let drained = tokio::time::timeout(Duration::from_secs(2), tunnel.read_to_end(&mut sink));
        assert!(drained.await.is_ok(), "tunnel left open after exhaustion");
        assert!(proxy.budget_exhausted());
        // The idle plain connection was closed too.
        let mut rest = Vec::new();
        let closed =
            tokio::time::timeout(Duration::from_secs(2), plain.stream.read_to_end(&mut rest));
        assert!(
            matches!(closed.await, Ok(Ok(0))),
            "plain relay outlived the budget"
        );
    }

    #[tokio::test]
    async fn connection_over_the_cap_closed_without_response() {
        assert_eq!(MAX_CLIENT_CONNECTIONS, 32);
        let (server, _) = origin(OK_HELLO).await;
        let (proxy, _) = test_proxy(server).await;
        let mut held = Vec::new();
        for _ in 0..MAX_CLIENT_CONNECTIONS {
            held.push(client(&proxy).await);
        }
        // Let the accept loop take all 32 before the next one arrives.
        tokio::time::sleep(Duration::from_millis(200)).await;
        let mut over = client(&proxy).await;
        let mut bytes = Vec::new();
        let read =
            tokio::time::timeout(Duration::from_secs(2), over.stream.read_to_end(&mut bytes));
        assert!(
            matches!(read.await, Ok(Ok(0))),
            "33rd connection not closed empty: {bytes:?}"
        );
        // The 32 held ones are all still served.
        let held_reply = ask(
            &mut held[0],
            "GET http://a.test/ HTTP/1.1\r\nHost: a.test\r\n\r\n",
            "GET",
        )
        .await;
        assert_eq!(held_reply.1, b"hello");
        // Once one closes, a new connection is served again.
        drop(held.pop());
        tokio::time::sleep(Duration::from_millis(200)).await;
        let mut again = client(&proxy).await;
        let reply = ask(
            &mut again,
            "GET http://a.test/ HTTP/1.1\r\nHost: a.test\r\n\r\n",
            "GET",
        )
        .await;
        assert_eq!(reply.1, b"hello");
    }

    /// A check for `a.test` that blocks the calling thread for `stall` first.
    fn slow_check(stall: Duration) -> Check {
        Arc::new(move |url: &url::Url, _: &SsrfPolicy| {
            std::thread::sleep(stall);
            if url.host_str() == Some("a.test") {
                Ok(pin(PIN_A))
            } else {
                Err(NabError::SsrfBlocked(String::new()))
            }
        })
    }

    #[tokio::test]
    async fn lookup_finishing_inside_five_seconds_is_used() {
        assert_eq!(LOOKUP_TIMEOUT, Duration::from_secs(5));
        let (server, _) = origin(OK_HELLO).await;
        let calls = Arc::new(Calls::default());
        let check = slow_check(Duration::from_millis(4_200));
        let proxy = proxy_with(check, fake_dial(calls.clone(), server), RENDER_BYTE_BUDGET).await;
        let mut conn = client(&proxy).await;
        let reply = ask(
            &mut conn,
            "GET http://a.test/ HTTP/1.1\r\nHost: a.test\r\n\r\n",
            "GET",
        )
        .await;
        assert_eq!(reply.1, b"hello");
        assert_eq!(dialled(&calls), vec![pin(PIN_A)]);
    }

    #[tokio::test]
    async fn lookup_past_five_seconds_is_denied_without_dial() {
        let (server, _) = origin(OK_HELLO).await;
        let calls = Arc::new(Calls::default());
        let check = slow_check(Duration::from_millis(6_000));
        let proxy = proxy_with(check, fake_dial(calls.clone(), server), RENDER_BYTE_BUDGET).await;
        let mut conn = client(&proxy).await;
        let started = std::time::Instant::now();
        let reply = ask(
            &mut conn,
            "GET http://a.test/ HTTP/1.1\r\nHost: a.test\r\n\r\n",
            "GET",
        )
        .await;
        let waited = started.elapsed();
        assert!(reply.0.starts_with("HTTP/1.1 403"), "{:?}", reply.0);
        assert!(
            waited >= Duration::from_millis(4_800) && waited < Duration::from_millis(5_800),
            "{waited:?}"
        );
        assert_no_dial(&calls);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn lookup_cap_is_process_wide_and_freed_only_by_a_returning_lookup() {
        assert_eq!(MAX_LOOKUPS, 16);
        let (server, _) = origin(OK_HELLO).await;
        let lookups = leaked_lookup_cap();
        let (release, held) = std::sync::mpsc::channel::<()>();
        let held = Arc::new(Mutex::new(held));
        let check: Check = Arc::new(move |url: &url::Url, _: &SsrfPolicy| {
            if url.host_str() == Some("stuck.test") {
                let _ = held.lock().unwrap().recv();
            }
            Ok(pin(PIN_A))
        });
        let build = |check: Check| {
            let calls = Arc::new(Calls::default());
            let seams = Seams {
                check,
                dial: fake_dial(calls, server),
                budget: RENDER_BYTE_BUDGET,
                lookups,
            };
            RenderProxy::start_with(SsrfPolicy::deny_all(), seams)
        };
        // Two renders, eight stuck lookups each: all 16 slots taken.
        let renders = [
            build(check.clone()).await.unwrap(),
            build(check).await.unwrap(),
        ];
        for proxy in &renders {
            for _ in 0..MAX_LOOKUPS / 2 {
                let mut conn = client(proxy).await;
                tokio::spawn(async move {
                    let stuck = "GET http://stuck.test/ HTTP/1.1\r\nHost: stuck.test\r\n\r\n";
                    ask(&mut conn, stuck, "GET").await
                });
            }
        }
        // Past the stuck callers' own 5 s timeout: they gave up, but their
        // lookups still run, so their slots must still be held.
        tokio::time::sleep(LOOKUP_TIMEOUT + Duration::from_millis(500)).await;
        let free = "GET http://a.test/ HTTP/1.1\r\nHost: a.test\r\n\r\n";
        let mut conn = client(&renders[0]).await;
        let started = std::time::Instant::now();
        let waited_out = ask(&mut conn, free, "GET").await;
        assert!(
            waited_out.0.starts_with("HTTP/1.1 403"),
            "{:?}",
            waited_out.0
        );
        assert!(
            started.elapsed() >= Duration::from_millis(4_800),
            "17th lookup did not wait"
        );
        // One lookup returns: exactly one slot frees and the next request runs.
        release.send(()).unwrap();
        let mut conn = client(&renders[1]).await;
        let reply = ask(&mut conn, free, "GET").await;
        assert_eq!(reply.1, b"hello");
        for _ in 1..MAX_LOOKUPS {
            let _ = release.send(());
        }
    }

    #[tokio::test]
    async fn start_uses_the_process_wide_lookup_cap() {
        let target = "http://1.1.1.1/";
        let first = RenderProxy::start(SsrfPolicy::deny_all(), target)
            .await
            .unwrap();
        let second = RenderProxy::start(SsrfPolicy::deny_all(), target)
            .await
            .unwrap();
        // Every render shares the one static cap; none gets its own.
        assert!(std::ptr::eq(first.shared.lookups, &raw const LOOKUPS));
        assert!(std::ptr::eq(first.shared.lookups, second.shared.lookups));
    }

    #[tokio::test]
    async fn no_dial_once_the_render_has_ended() {
        let calls = Arc::new(Calls::default());
        let check = fake_check(calls.clone());
        let proxy = proxy_with(
            check,
            fake_dial(calls.clone(), pin(PIN_A)),
            RENDER_BYTE_BUDGET,
        )
        .await;
        let url = url::Url::parse("http://a.test/").unwrap();
        assert_eq!(pinned(&proxy.shared, url.clone()).await, Some(pin(PIN_A)));
        proxy.shared.halt();
        assert_eq!(pinned(&proxy.shared, url).await, None);
    }

    #[tokio::test]
    async fn challenge_answered_204_with_no_check_and_no_dial() {
        let (server, _) = origin(OK_HELLO).await;
        let (proxy, calls) = test_proxy(server).await;
        let url = proxy.challenge_url();
        let token = url.trim_start_matches(&format!("http://{CHALLENGE_HOST}/"));
        assert_eq!(token.len(), 32);
        assert!(token.chars().all(|c| c.is_ascii_hexdigit()));
        assert!(!proxy.challenge_seen());
        let mut conn = client(&proxy).await;
        let request = format!("GET {url} HTTP/1.1\r\nHost: {CHALLENGE_HOST}\r\n\r\n");
        let reply = ask(&mut conn, &request, "GET").await;
        assert!(reply.0.starts_with("HTTP/1.1 204"), "{:?}", reply.0);
        assert!(proxy.challenge_seen());
        assert!(calls.checked.lock().unwrap().is_empty());
        assert_no_dial(&calls);
    }

    #[tokio::test]
    async fn wrong_challenge_token_denied_and_not_seen() {
        let (server, _) = origin(OK_HELLO).await;
        let (proxy, calls) = test_proxy(server).await;
        let mut conn = client(&proxy).await;
        let wrong = format!("http://{CHALLENGE_HOST}/{}", "0".repeat(32));
        let request = format!("GET {wrong} HTTP/1.1\r\nHost: {CHALLENGE_HOST}\r\n\r\n");
        let reply = ask(&mut conn, &request, "GET").await;
        assert!(reply.0.starts_with("HTTP/1.1 403"), "{:?}", reply.0);
        assert!(!proxy.challenge_seen());
        assert_no_dial(&calls);
    }

    fn stored_cookie() -> serde_json::Value {
        serde_json::json!({
            "name": "sid", "value": "v1", "domain": ".a.test", "path": "/",
            "expires": 1_900_000_000.0, "size": 5, "httpOnly": true, "secure": true,
            "session": false, "sameSite": "Lax", "priority": "Medium",
            "sameParty": false, "sourceScheme": "Secure", "sourcePort": 443
        })
    }

    fn keys(value: &serde_json::Value) -> Vec<String> {
        let mut keys: Vec<String> = value.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        keys
    }

    #[test]
    fn persistent_cookie_copied_field_by_field() {
        let param = cookie_for_context(&stored_cookie()).unwrap();
        let expected = [
            "domain",
            "expires",
            "httpOnly",
            "name",
            "path",
            "priority",
            "sameSite",
            "secure",
            "sourcePort",
            "sourceScheme",
            "value",
        ];
        assert_eq!(keys(&param), expected);
        assert_eq!(param["expires"], 1_900_000_000.0);
        assert_eq!(param["sourcePort"], 443);
    }

    #[test]
    fn session_cookie_carries_no_expiry() {
        let mut stored = stored_cookie();
        stored["session"] = serde_json::json!(true);
        stored["expires"] = serde_json::json!(-1);
        let param = cookie_for_context(&stored).unwrap();
        assert!(param.get("expires").is_none(), "{param}");
        assert_eq!(param["value"], "v1");
    }

    #[test]
    fn partition_key_copied_with_exactly_its_two_fields() {
        let mut stored = stored_cookie();
        stored["partitionKey"] = serde_json::json!({
            "topLevelSite": "https://top.test",
            "hasCrossSiteAncestor": false,
            "extra": "dropped",
        });
        stored["partitionKeyOpaque"] = serde_json::json!(false);
        let param = cookie_for_context(&stored).unwrap();
        assert_eq!(
            param["partitionKey"],
            serde_json::json!({ "topLevelSite": "https://top.test", "hasCrossSiteAncestor": false })
        );
        assert!(param.get("partitionKeyOpaque").is_none());
    }

    #[test]
    fn opaque_partition_key_cookie_skipped() {
        let mut stored = stored_cookie();
        stored["partitionKey"] =
            serde_json::json!({ "topLevelSite": "", "hasCrossSiteAncestor": false });
        stored["partitionKeyOpaque"] = serde_json::json!(true);
        assert_eq!(cookie_for_context(&stored), None);
    }

    #[test]
    fn cookie_applies_to_host_and_subdomains_only() {
        let cases = [
            ("a.test", ".a.test", true),
            ("www.a.test", ".a.test", true),
            ("a.test", "a.test", true),
            // A host-only cookie (no leading dot) is for that exact host.
            ("www.a.test", "a.test", false),
            ("WWW.A.TEST", ".a.test", true),
            ("evila.test", ".a.test", false),
            ("a.test.evil", ".a.test", false),
            ("b.test", ".a.test", false),
            ("a.test", "", false),
            ("a.test", ".", false),
        ];
        for (host, domain, expected) in cases {
            assert_eq!(cookie_applies(host, domain), expected, "{host} vs {domain}");
        }
    }

    #[tokio::test]
    async fn page_refusal_only_for_the_page_itself() {
        let (server, _) = origin(OK_HELLO).await;
        let (proxy, _) = test_proxy(server).await;
        let mut conn = client(&proxy).await;
        let _ = ask(
            &mut conn,
            "GET http://c.test/img.png HTTP/1.1\r\nHost: c.test\r\n\r\n",
            "GET",
        )
        .await;
        let page = vec![
            "http://a.test/".to_string(),
            "https://d.test/next".to_string(),
        ];
        assert!(
            proxy.page_refusal(&page).is_none(),
            "a sub-resource denial failed the page"
        );
        // An https main-frame hop is denied at CONNECT, recorded as host:port.
        let _ = connect(&proxy, "d.test:443").await;
        let refusal = proxy
            .page_refusal(&page)
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(refusal.contains("SSRF blocked"), "{refusal:?}");
        assert!(refusal.contains("d.test:443"), "{refusal:?}");
    }

    #[tokio::test]
    async fn page_refusal_matches_tunnel_authorities_however_written() {
        // (CONNECT authority, the page it denies, the same host on another port)
        for (authority, page, elsewhere) in [
            (
                "[2001:db8::1]:443",
                "https://[2001:DB8::1]/x",
                "https://[2001:db8::1]:9/x",
            ),
            (
                "Example.TEST.:443",
                "https://example.test/x",
                "https://example.test:9/x",
            ),
            ("e.test:8443", "https://e.test:8443/x", "https://e.test/x"),
        ] {
            let (server, _) = origin(OK_HELLO).await;
            let (proxy, _) = test_proxy(server).await;
            let _ = connect(&proxy, authority).await;
            assert_eq!(proxy.denials(), [authority]);
            let pages = [page.to_string()];
            assert!(
                proxy.page_refusal(&pages).is_some(),
                "{authority} vs {page}"
            );
            let other = [elsewhere.to_string()];
            assert!(
                proxy.page_refusal(&other).is_none(),
                "{authority} vs {elsewhere}"
            );
        }
    }

    #[tokio::test]
    async fn shutdown_reports_a_budget_spent_after_the_last_check() {
        let (server, _) = origin(OK_HELLO).await;
        let calls = Arc::new(Calls::default());
        let dial = fake_dial(calls.clone(), server);
        let proxy = proxy_with(fake_check(calls), dial, 10).await;
        assert!(!proxy.budget_exhausted());
        let _ = send_raw(
            &proxy,
            b"GET http://a.test/ HTTP/1.1\r\nHost: a.test\r\n\r\n",
        )
        .await;
        let error = proxy.shutdown().await.map_err(|e| e.to_string());
        assert!(
            error.as_ref().is_err_and(|e| e.contains("byte budget")),
            "{error:?}"
        );
        // The control: a proxy that stayed in budget shuts down cleanly.
        let (server, _) = origin(OK_HELLO).await;
        let (proxy, _) = test_proxy(server).await;
        assert!(proxy.shutdown().await.is_ok());
    }

    // ── armed mode (MIK-11224): confined to the login origin ───────────────

    /// After `arm`, only the login origin gets a tunnel; any other gets a 403
    /// and no dial, and the login origin still works.
    #[tokio::test]
    async fn armed_proxy_serves_only_the_login_origin() {
        let server = echo_server().await;
        let (proxy, calls) = test_proxy(server).await;
        proxy.arm("https://a.test/signin").await.unwrap();
        let (_, answer) = connect(&proxy, "b.test:443").await;
        assert_ne!(answer, ESTABLISHED, "another origin got a tunnel");
        assert!(dialled(&calls).iter().all(|a| *a != pin(PIN_B)));
        let (_, other_port) = connect(&proxy, "a.test:8443").await;
        assert_ne!(other_port, ESTABLISHED, "another port got a tunnel");
        let (mut tunnel, answer) = connect(&proxy, "a.test:443").await;
        assert_eq!(answer, ESTABLISHED);
        tunnel.write_all(b"ok").await.unwrap();
        let mut echoed = [0u8; 2];
        tunnel.read_exact(&mut echoed).await.unwrap();
        assert_eq!(&echoed, b"ok");
    }

    /// An armed proxy refuses plain http even to the login host (a same-host
    /// http form POST would put the credential on the wire in the clear), and
    /// dials nothing for it.
    #[tokio::test]
    async fn an_armed_proxy_refuses_plain_http_to_the_login_host() {
        let (server, seen) = origin(OK_HELLO).await;
        let (proxy, calls) = test_proxy(server).await;
        proxy.arm("https://a.test/signin").await.unwrap();
        let mut conn = client(&proxy).await;
        let (head, _) = ask(
            &mut conn,
            "POST http://a.test/collect HTTP/1.1\r\nHost: a.test\r\nContent-Length: 2\r\n\r\npw",
            "POST",
        )
        .await;
        assert!(!head.starts_with("HTTP/1.1 200"), "{head}");
        assert_no_dial(&calls);
        assert_eq!(first_lines(&seen), Vec::<String>::new());
    }

    /// `arm` returns only once everything admitted before it is gone: an open
    /// tunnel (even to the login origin) is closed, so the browser must
    /// reconnect under the strict rule.
    #[tokio::test]
    async fn arming_closes_every_tunnel_admitted_under_the_old_rule() {
        let server = echo_server().await;
        let (proxy, _) = test_proxy(server).await;
        let (mut cdn, answer) = connect(&proxy, "b.test:443").await;
        assert_eq!(answer, ESTABLISHED);
        let (mut login, answer) = connect(&proxy, "a.test:443").await;
        assert_eq!(answer, ESTABLISHED);
        proxy.arm("https://a.test/").await.unwrap();
        for tunnel in [&mut cdn, &mut login] {
            let _ = tunnel.write_all(b"late").await;
            let mut buf = [0u8; 4];
            let got = tokio::time::timeout(Duration::from_secs(2), tunnel.read(&mut buf)).await;
            assert!(
                matches!(got, Ok(Ok(0) | Err(_))),
                "an old tunnel survived arm: {got:?}"
            );
        }
    }

    /// A dial still in flight when `arm` is called must not complete after it.
    #[tokio::test]
    async fn arming_cancels_a_dial_that_was_still_in_flight() {
        let server = echo_server().await;
        let calls = Arc::new(Calls::default());
        let slow: Dial = Arc::new(move |_addr| {
            Box::pin(async move {
                tokio::time::sleep(Duration::from_millis(400)).await;
                TcpStream::connect(server).await
            })
        });
        let proxy = proxy_with(fake_check(calls), slow, RENDER_BYTE_BUDGET).await;
        let mut conn = TcpStream::connect(("127.0.0.1", proxy.port)).await.unwrap();
        conn.write_all(b"CONNECT b.test:443 HTTP/1.1\r\nHost: b.test:443\r\n\r\n")
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        proxy.arm("https://a.test/").await.unwrap();
        let mut buf = vec![0u8; ESTABLISHED.len()];
        let got = tokio::time::timeout(Duration::from_secs(2), conn.read_exact(&mut buf)).await;
        assert!(
            !matches!(got, Ok(Ok(_))) || buf != ESTABLISHED,
            "a dial admitted before arm opened a tunnel after it"
        );
    }

    /// A host spelled with a trailing dot is a different origin from the one
    /// without: while armed, only the exact login host is served.
    #[tokio::test]
    async fn an_armed_proxy_does_not_treat_a_trailing_dot_host_as_the_login_origin() {
        let server = echo_server().await;
        let calls = Arc::new(Calls::default());
        // A check that pins every host, so only the armed rule can refuse.
        let check: Check = Arc::new(|_: &url::Url, _: &SsrfPolicy| Ok(pin(PIN_A)));
        let proxy = proxy_with(check, fake_dial(calls.clone(), server), RENDER_BYTE_BUDGET).await;
        proxy.arm("https://a.test/signin").await.unwrap();
        let (_, dotted) = connect(&proxy, "a.test.:443").await;
        assert_ne!(dotted, ESTABLISHED, "a trailing-dot host got a tunnel");
        let (_, exact) = connect(&proxy, "a.test:443").await;
        assert_eq!(exact, ESTABLISHED);
    }

    /// Armed denials are recorded as fixed codes, never the destination: it
    /// is page-controlled and may hold the credential itself.
    #[tokio::test]
    async fn armed_denials_record_a_code_and_never_the_destination() {
        let server = echo_server().await;
        let (proxy, _) = test_proxy(server).await;
        proxy.arm("https://a.test/").await.unwrap();
        let _ = connect(&proxy, "secret-password-host.test:443").await;
        let denials = proxy.denials();
        assert_eq!(denials.len(), 1, "{denials:?}");
        assert!(
            denials.iter().all(|d| !d.contains("secret-password")),
            "{denials:?}"
        );
    }
}
