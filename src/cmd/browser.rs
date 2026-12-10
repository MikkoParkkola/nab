use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::{
    Message,
    client::IntoClientRequest,
    http::{HeaderName, HeaderValue},
};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

use nab::NabError;
use nab::content::budget::{max_tokens_with_output_headroom, truncate_to_budget};

use super::output::{output_body, write_stdout_line};
use crate::OutputFormat;

const DEFAULT_CDP_ENV: &str = "NAB_BROWSER_CDP_WS";
const RENDER_TIMEOUT: Duration = Duration::from_secs(90);
const PAGE_LOAD_TIMEOUT: Duration = Duration::from_secs(45);
const CONVERSION_TIMEOUT: Duration = Duration::from_mins(1);
/// Bound on waiting for settlement replies, and separately on cleanup.
const SETTLE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone)]
pub struct BrowserConfig {
    pub url: String,
    pub format: OutputFormat,
    pub output_file: Option<PathBuf>,
    pub max_body: usize,
    pub max_output_tokens: Option<usize>,
    pub cdp_url: Option<String>,
    pub headers_env: String,
    pub wait_ms: u64,
    pub html_options: nab::content::html::HtmlConversionOptions,
}

pub async fn cmd_browser(cfg: &BrowserConfig) -> Result<()> {
    let started = Instant::now();
    let cdp_url = resolve_cdp_url(cfg.cdp_url.as_deref())?;
    let headers = load_header_overrides(&cfg.headers_env)?;

    // The render bounds itself (only reads are cut off, so a paused request
    // is never dropped half-settled and cleanup always runs).
    let rendered = render_with_browser(BrowserRenderOptions {
        url: cfg.url.clone(),
        cdp_url,
        headers,
        wait_ms: cfg.wait_ms,
        policy: nab::ssrf::SsrfPolicy::from_env(),
        page_load_timeout: PAGE_LOAD_TIMEOUT,
        render_timeout: RENDER_TIMEOUT,
    })
    .await?;

    let converted = html_to_markdown(
        rendered.html.clone(),
        rendered.final_url.clone(),
        cfg.format,
        cfg.html_options,
    )
    .await?;
    let guarded =
        nab::security::guard_fetch_output(&converted.markdown, "cli_browser", &rendered.final_url)?;
    let markdown = apply_browser_output_token_budget(&guarded, cfg.max_output_tokens);
    let elapsed = started.elapsed();

    print_browser_output(
        cfg,
        &BrowserResponse {
            final_url: &rendered.final_url,
            title: &rendered.title,
            html_bytes: rendered.html.len(),
            markdown: &markdown,
            elapsed,
            conversion_elapsed_ms: converted.elapsed_ms,
        },
    )
}

struct BrowserRenderOptions {
    url: String,
    cdp_url: String,
    headers: Vec<(HeaderName, HeaderValue)>,
    wait_ms: u64,
    /// Loaded from the environment at the CLI entry; tests pass their own.
    policy: nab::ssrf::SsrfPolicy,
    page_load_timeout: Duration,
    /// Bound on the whole render; cleanup gets its own after it.
    render_timeout: Duration,
}

struct BrowserRenderResult {
    final_url: String,
    title: String,
    html: String,
}

async fn render_with_browser(options: BrowserRenderOptions) -> Result<BrowserRenderResult> {
    // The CDP session state makes this future large; box it once here so the
    // CLI and test callers hold only a pointer.
    Box::pin(render_session(options)).await
}

async fn render_session(options: BrowserRenderOptions) -> Result<BrowserRenderResult> {
    let deadline = tokio::time::Instant::now() + options.render_timeout;
    // Refuse a bad target before a browser is involved at all.
    let preflight = check_off_thread(
        options.url.clone(),
        options.policy.clone(),
        nab::ssrf::validate_render_target,
    );
    within(deadline, preflight).await??;

    let mut request = options
        .cdp_url
        .as_str()
        .into_client_request()
        .context("invalid CDP WebSocket URL")?;
    for (name, value) in options.headers.clone() {
        request.headers_mut().insert(name, value);
    }

    let _ = rustls::crypto::ring::default_provider().install_default();
    // CDP stays on tokio-tungstenite's bundled public roots (webpki-roots via
    // rustls-webpki, which distrusts the compromised eMudhra intermediates). The
    // shared verifier would widen it to OS-private roots.
    #[allow(
        clippy::disallowed_methods,
        reason = "CDP keeps bundled public roots; see comment above"
    )]
    let connecting = connect_async(request);
    let (stream, _) = within(deadline, connecting)
        .await?
        .context("failed to connect to CDP WebSocket endpoint")?;
    let mut client = CdpClient::new(stream, deadline);

    let mut target_id = None;
    let rendered = render_target(&mut client, &options, &mut target_id).await;
    let cleanup = client.close(target_id.as_deref()).await;
    let dom = match (rendered, cleanup) {
        (Ok(dom), Ok(())) => dom,
        (Ok(dom), Err(close)) => {
            tracing::warn!("browser render cleanup failed: {close:#}");
            dom
        }
        (Err(render), Ok(())) => return Err(render),
        (Err(render), Err(close)) => {
            return Err(render.context(format!("cleanup also failed: {close:#}")));
        }
    };

    if dom.html.trim().is_empty() {
        bail!("browser rendered an empty DOM");
    }

    Ok(BrowserRenderResult {
        final_url: dom.url,
        title: dom.title,
        html: dom.html,
    })
}

/// Creates and attaches the render target, recording its id in `target_id`
/// as soon as it exists so the caller can close it, then drives the render.
async fn render_target(
    client: &mut CdpClient,
    options: &BrowserRenderOptions,
    target_id: &mut Option<String>,
) -> Result<RenderedDom> {
    let create = json!({ "url": "about:blank" });
    let create_id = client
        .send_command("Target.createTarget", create, None)
        .await?;
    // If the reply misses the deadline, Chrome may still create the target:
    // cleanup keeps waiting for this reply to close it.
    client.pending_create = Some(create_id);
    let target = client.reply_to(create_id, "Target.createTarget").await?;
    let id = target
        .get("targetId")
        .and_then(Value::as_str)
        .context("CDP Target.createTarget response did not include targetId")?
        .to_string();
    *target_id = Some(id.clone());

    let attach = client
        .command(
            "Target.attachToTarget",
            json!({ "targetId": id, "flatten": true }),
            None,
        )
        .await?;
    let session_id = attach
        .get("sessionId")
        .and_then(Value::as_str)
        .context("CDP Target.attachToTarget response did not include sessionId")?
        .to_string();
    drive_render(client, &session_id, options).await
}

/// Runs `work`, failing with the render timeout error once `deadline` passes.
/// Only for work that leaves nothing half-done in the browser when dropped.
async fn within<T>(deadline: tokio::time::Instant, work: impl Future<Output = T>) -> Result<T> {
    tokio::time::timeout_at(deadline, work)
        .await
        .map_err(|_| timed_out())
}

/// Arms the request guard, navigates, waits for load plus `wait_ms`, and
/// reads the DOM. Any refused top-level document ends it with the SSRF error.
async fn drive_render(
    client: &mut CdpClient,
    session_id: &str,
    options: &BrowserRenderOptions,
) -> Result<RenderedDom> {
    let session = Some(session_id);
    client.command("Page.enable", json!({}), session).await?;
    client.command("Runtime.enable", json!({}), session).await?;
    // Fetch never pauses WebSocket traffic, so block it outright; a service
    // worker would serve requests from a cache the guard never sees.
    let block = |scheme: &str| json!({ "urlPattern": format!("{scheme}://*:*/*"), "block": true });
    let sockets = json!({ "urlPatterns": [block("ws"), block("wss")] });
    if client
        .command("Network.setBlockedURLs", sockets, session)
        .await
        .is_err()
    {
        // A Chrome that predates `urlPatterns` takes the older wildcard list.
        let legacy = json!({ "urls": ["ws://*", "wss://*"] });
        client
            .command("Network.setBlockedURLs", legacy, session)
            .await?;
    }
    let bypass = json!({ "bypass": true });
    client
        .command("Network.setBypassServiceWorker", bypass, session)
        .await?;
    // Popups would open as targets the guard never sees; the CSP sandbox
    // covers the document, this covers script that runs before it applies.
    let popups = json!({ "source": nab::ssrf::RENDER_BLOCK_POPUPS });
    client
        .command("Page.addScriptToEvaluateOnNewDocument", popups, session)
        .await?;
    // The guard compares each pause's frame to the page's main frame; read
    // its id rather than assume it equals the target id.
    let tree = client
        .command("Page.getFrameTree", json!({}), session)
        .await?;
    let main_frame = tree["frameTree"]["frame"]["id"]
        .as_str()
        .context("CDP Page.getFrameTree response did not include the main frame id")?
        .to_string();
    client.guard = Some(RequestGuard {
        policy: options.policy.clone(),
        session_id: session_id.to_string(),
        main_frame,
    });
    let every = |stage: &str| json!({ "urlPattern": "*", "requestStage": stage });
    let patterns = json!([every("Request"), every("Response")]);
    client
        .command(
            "Fetch.enable",
            json!({ "patterns": patterns, "handleAuthRequests": false }),
            session,
        )
        .await?;
    let navigated = client
        .command("Page.navigate", json!({ "url": options.url }), session)
        .await?;
    // A navigation Chrome could not start has no DOM worth reading.
    if let Some(error) = navigated.get("errorText").and_then(Value::as_str) {
        bail!("browser navigation failed: {error}");
    }

    // Missing the load event is not an error: the DOM is read regardless.
    let load_deadline = tokio::time::Instant::now() + options.page_load_timeout;
    client
        .wait_event("Page.loadEventFired", session, load_deadline)
        .await?;
    let settle_end = tokio::time::Instant::now() + Duration::from_millis(options.wait_ms);
    client.drain_until(settle_end).await?;
    client.await_settlements().await?;

    let eval_result = client
        .command(
            "Runtime.evaluate",
            json!({
                "expression": r#"(() => {
                    const root = document.documentElement;
                    return {
                        url: location.href,
                        title: document.title || "",
                        html: root ? root.outerHTML : ""
                    };
                })()"#,
                "returnByValue": true,
                "awaitPromise": true
            }),
            session,
        )
        .await?;
    if let Some(exception) = eval_result.get("exceptionDetails") {
        bail!("browser DOM extraction failed: {exception}");
    }
    // Pauses settled while the DOM was read: their replies count too.
    client.await_settlements().await?;
    serde_json::from_value(
        eval_result
            .get("result")
            .and_then(|result| result.get("value"))
            .cloned()
            .context("CDP Runtime.evaluate response did not include a by-value DOM result")?,
    )
    .context("failed to decode rendered DOM payload")
}

#[derive(Debug, Deserialize)]
struct RenderedDom {
    url: String,
    title: String,
    html: String,
}

struct ConvertedBrowserBody {
    markdown: String,
    elapsed_ms: f64,
}

async fn html_to_markdown(
    html: String,
    final_url: String,
    format: OutputFormat,
    html_options: nab::content::html::HtmlConversionOptions,
) -> Result<ConvertedBrowserBody> {
    let router = nab::content::ContentRouter::with_html_options(html_options);
    let bytes = Bytes::from(html).to_vec();

    let result = tokio::time::timeout(
        CONVERSION_TIMEOUT,
        tokio::task::spawn_blocking(move || {
            router.convert_with_url(&bytes, "text/html; charset=utf-8", Some(&final_url))
        }),
    )
    .await
    .map_err(|_| anyhow!("Content conversion timed out after 60s"))???;

    if matches!(format, OutputFormat::Full)
        && let Some(pages) = result.page_count
    {
        write_stdout_line(&format!("   Pages: {pages}"))?;
        write_stdout_line(&format!("   Conversion: {:.1}ms", result.elapsed_ms))?;
    }

    Ok(ConvertedBrowserBody {
        markdown: result.markdown,
        elapsed_ms: result.elapsed_ms,
    })
}

struct BrowserResponse<'a> {
    final_url: &'a str,
    title: &'a str,
    html_bytes: usize,
    markdown: &'a str,
    elapsed: Duration,
    conversion_elapsed_ms: f64,
}

fn print_browser_output(cfg: &BrowserConfig, resp: &BrowserResponse<'_>) -> Result<()> {
    let out_path = cfg.output_file.as_deref();
    match cfg.format {
        OutputFormat::Compact => {
            write_stdout_line(&format!(
                "200 {}B {:.0}ms",
                resp.html_bytes,
                resp.elapsed.as_secs_f64() * 1000.0
            ))?;
            output_body(resp.markdown, out_path, false, cfg.max_body)?;
        }
        OutputFormat::Json => {
            let output = json!({
                "url": cfg.url,
                "final_url": resp.final_url,
                "title": resp.title,
                "status": 200,
                "content_type": "text/html",
                "markdown": resp.markdown,
                "metadata": {
                    "renderer": "cdp",
                    "html_bytes": resp.html_bytes,
                    "conversion_elapsed_ms": (resp.conversion_elapsed_ms * 10.0).round() / 10.0
                },
                "elapsed_ms": (resp.elapsed.as_secs_f64() * 1000.0 * 10.0).round() / 10.0,
            });
            write_stdout_line(&serde_json::to_string(&output)?)?;
            if let Some(path) = out_path {
                std::fs::write(path, resp.markdown)?;
            }
        }
        OutputFormat::Full => {
            write_stdout_line(&format!("🌐 Browser rendering: {}", cfg.url))?;
            write_stdout_line("🔌 CDP endpoint: configured")?;
            write_stdout_line("\n📊 Response:")?;
            write_stdout_line("   Status: 200")?;
            write_stdout_line(&format!("   Final URL: {}", resp.final_url))?;
            if !resp.title.is_empty() {
                write_stdout_line(&format!("   Title: {}", resp.title))?;
            }
            write_stdout_line(&format!(
                "   Time: {:.2}ms",
                resp.elapsed.as_secs_f64() * 1000.0
            ))?;
            write_stdout_line(&format!(
                "   Conversion: {:.1}ms",
                resp.conversion_elapsed_ms
            ))?;
            write_stdout_line(&format!("\n📄 Body: {} bytes", resp.html_bytes))?;
            output_body(resp.markdown, out_path, false, cfg.max_body)?;
        }
    }
    Ok(())
}

fn resolve_cdp_url(explicit: Option<&str>) -> Result<String> {
    if let Some(url) = explicit
        && !url.trim().is_empty()
    {
        return Ok(url.trim().to_string());
    }
    if let Ok(url) = std::env::var(DEFAULT_CDP_ENV)
        && !url.trim().is_empty()
    {
        return Ok(url.trim().to_string());
    }

    bail!(
        "browser rendering requires a CDP WebSocket endpoint. Set {DEFAULT_CDP_ENV}=wss://... or pass --cdp-url. nab fetch never auto-launches a browser or remote provider."
    );
}

fn load_header_overrides(env_name: &str) -> Result<Vec<(HeaderName, HeaderValue)>> {
    let Ok(raw) = std::env::var(env_name) else {
        return Ok(Vec::new());
    };
    parse_header_overrides(&raw)
}

fn parse_header_overrides(raw: &str) -> Result<Vec<(HeaderName, HeaderValue)>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }

    let pairs = if trimmed.starts_with('{') {
        let decoded: BTreeMap<String, String> =
            serde_json::from_str(trimmed).context("failed to parse CDP header JSON object")?;
        decoded.into_iter().collect()
    } else {
        trimmed
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| {
                line.split_once(':')
                    .map(|(name, value)| (name.trim().to_string(), value.trim().to_string()))
                    .ok_or_else(|| anyhow!("invalid CDP header override; expected `Name: value`"))
            })
            .collect::<Result<Vec<_>>>()?
    };

    pairs
        .into_iter()
        .map(|(name, value)| {
            let name = HeaderName::from_bytes(name.as_bytes())
                .with_context(|| format!("invalid CDP header name `{name}`"))?;
            let value = HeaderValue::from_str(&value)
                .with_context(|| format!("invalid CDP header value for `{name}`"))?;
            Ok((name, value))
        })
        .collect()
}

fn apply_browser_output_token_budget(markdown: &str, max_output_tokens: Option<usize>) -> String {
    let Some(max_tokens) = max_output_tokens else {
        return markdown.to_string();
    };
    let content_budget = max_tokens_with_output_headroom(max_tokens);
    truncate_to_budget(markdown, Some(content_budget)).markdown
}

type CdpStream = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

struct CdpClient {
    stream: CdpStream,
    next_id: u64,
    buffered_events: Vec<Value>,
    guard: Option<RequestGuard>,
    /// Settlement commands sent without waiting, by id, until their replies
    /// arrive; a rejected one fails the render.
    settlements: HashMap<u64, String>,
    /// A `Target.createTarget` sent but not yet answered; cleanup closes the
    /// target if the reply turns up late.
    pending_create: Option<u64>,
    /// Reads, writes and request checks past this fail with the timeout error.
    deadline: tokio::time::Instant,
}

/// SSRF state for the render page once `Fetch.enable` is on: every paused
/// request is settled inline, wherever the client happens to be reading.
struct RequestGuard {
    policy: nab::ssrf::SsrfPolicy,
    session_id: String,
    /// The page's main frame id, from `Page.getFrameTree`.
    main_frame: String,
}

impl CdpClient {
    fn new(stream: CdpStream, deadline: tokio::time::Instant) -> Self {
        Self {
            stream,
            next_id: 1,
            buffered_events: Vec::new(),
            guard: None,
            settlements: HashMap::new(),
            pending_create: None,
            deadline,
        }
    }

    /// Writes one command frame, bounded by the deadline so a stalled socket
    /// cannot hold the render (or its cleanup) past it.
    async fn write(&mut self, method: &str, frame: &Value) -> Result<()> {
        let message = Message::Text(frame.to_string().into());
        within(self.deadline, self.stream.send(message))
            .await?
            .with_context(|| format!("failed to send CDP command {method}"))
    }

    /// Sends a settlement command without waiting; its reply is checked by
    /// whichever read meets it (see [`Self::handle_frame`]).
    async fn send_only(&mut self, method: &str, params: Value, session_id: &str) -> Result<()> {
        let id = self.next_id;
        self.next_id += 1;
        let frame =
            json!({ "id": id, "method": method, "params": params, "sessionId": session_id });
        self.write(method, &frame).await?;
        self.settlements.insert(id, method.to_string());
        Ok(())
    }

    /// Settles `event` if it is a paused request; `Ok(false)` for any other
    /// frame. A refused request is failed inside Chrome; a refused top-level
    /// document also fails the render with the SSRF error.
    async fn settle_paused(&mut self, event: &Value) -> Result<bool> {
        use nab::ssrf::{PausedFrame, PausedStage, PausedStep};
        let Some(guard) = &self.guard else {
            return Ok(false);
        };
        if event.get("method").and_then(Value::as_str) != Some("Fetch.requestPaused") {
            return Ok(false);
        }
        let params = &event["params"];
        let session = guard.session_id.clone();
        let policy = guard.policy.clone();
        let frame = if params["frameId"] == guard.main_frame.as_str() {
            PausedFrame::RenderTop
        } else {
            PausedFrame::RenderChild
        };
        let document = params["resourceType"] == "Document";
        let top = document && frame == PausedFrame::RenderTop;
        let id = params["requestId"].clone();
        let url = params["request"]["url"].as_str().unwrap_or_default();
        let stage = match params["responseStatusCode"].as_u64() {
            _ if params.get("responseErrorReason").is_some() => PausedStage::ResponseError,
            Some(code) => PausedStage::Response {
                status: u16::try_from(code).unwrap_or_default(),
                location: header_value(params, "location"),
            },
            None => PausedStage::Request,
        };
        let refuse = json!({ "requestId": id, "errorReason": "BlockedByClient" });

        let step = nab::ssrf::paused_step(url, document, frame, stage);
        let (target, resume) = match step {
            PausedStep::Refuse => {
                self.send_only("Fetch.failRequest", refuse, &session)
                    .await?;
                return Ok(true);
            }
            PausedStep::Resume => {
                let resume = json!({ "requestId": id });
                self.send_only("Fetch.continueResponse", resume, &session)
                    .await?;
                return Ok(true);
            }
            PausedStep::ResumeSandboxed => {
                let resume = sandboxed_resume(params);
                self.send_only("Fetch.continueResponse", resume, &session)
                    .await?;
                return Ok(true);
            }
            PausedStep::CheckRequest(target) => (target, "Fetch.continueRequest"),
            PausedStep::CheckRedirect(target) => (target, "Fetch.continueResponse"),
        };
        // DNS may hang; a check still running at the deadline refuses the
        // request instead of holding the render past it.
        let check = check_off_thread(target.clone(), policy, nab::ssrf::validate_browser_request);
        let checked = tokio::time::timeout_at(self.deadline, check)
            .await
            .unwrap_or_else(|_| {
                Err(NabError::SsrfBlocked(format!(
                    "request check for {target} did not finish before the render deadline"
                )))
            });
        match checked {
            Ok(()) => {
                self.send_only(resume, json!({ "requestId": id }), &session)
                    .await?;
            }
            Err(refusal) => {
                // The refusal goes out even past the render deadline, under a
                // short bound of its own, so Chrome is not left holding the
                // request; the render deadline itself does not move.
                let render_deadline = self.deadline;
                let now = tokio::time::Instant::now();
                if now >= render_deadline {
                    self.deadline = now + SETTLE_TIMEOUT;
                }
                let sent = self.send_only("Fetch.failRequest", refuse, &session).await;
                self.deadline = render_deadline;
                sent?;
                if top {
                    return Err(anyhow::Error::new(refusal)
                        .context(format!("browser navigation refused for {target}")));
                }
            }
        }
        Ok(true)
    }

    /// Takes one frame off the wire for its side effects: a settlement reply
    /// is checked (a rejection fails the render) and a paused request is
    /// settled. Returns the frame when it is neither.
    async fn handle_frame(&mut self, frame: Value) -> Result<Option<Value>> {
        if let Some(id) = frame.get("id").and_then(Value::as_u64)
            && let Some(method) = self.settlements.remove(&id)
        {
            if let Some(error) = frame.get("error") {
                bail!("CDP command {method} failed: {error}");
            }
            return Ok(None);
        }
        if self.settle_paused(&frame).await? {
            return Ok(None);
        }
        Ok(Some(frame))
    }

    /// Keeps an unclaimed event for a later [`Self::wait_event`].
    fn buffer(&mut self, frame: Value) {
        if frame.get("method").is_some() {
            self.buffered_events.push(frame);
        }
    }

    /// Reads one frame, or `None` once `until` passes. Only the read is cut
    /// off, never the handling of a frame already read, so a paused request
    /// is never dropped half-settled. Passing the client deadline is an error.
    async fn read_before(&mut self, until: tokio::time::Instant) -> Result<Option<Value>> {
        let stop = until.min(self.deadline);
        match tokio::time::timeout_at(stop, self.next_json()).await {
            Ok(frame) => frame.map(Some),
            Err(_) if stop < self.deadline => Ok(None),
            Err(_) => Err(timed_out()),
        }
    }

    /// Reads frames until `until`, settling paused requests as they arrive (a
    /// plain sleep would leave them hanging) and buffering other events.
    async fn drain_until(&mut self, until: tokio::time::Instant) -> Result<()> {
        while let Some(frame) = self.read_before(until).await? {
            if let Some(frame) = self.handle_frame(frame).await? {
                self.buffer(frame);
            }
        }
        Ok(())
    }

    /// Waits, bounded, for the reply to every settlement sent so far, so a
    /// rejected one cannot go unnoticed before the DOM is read.
    async fn await_settlements(&mut self) -> Result<()> {
        let until = tokio::time::Instant::now() + SETTLE_TIMEOUT;
        while !self.settlements.is_empty() {
            let Some(frame) = self.read_before(until).await? else {
                bail!(
                    "{} Fetch settlement replies missing after {}s",
                    self.settlements.len(),
                    SETTLE_TIMEOUT.as_secs()
                );
            };
            if let Some(frame) = self.handle_frame(frame).await? {
                self.buffer(frame);
            }
        }
        Ok(())
    }

    /// Closes the render target under a fresh bound, so a render that ran out
    /// of time still cleans up. A target whose create reply never came in
    /// time is waited for (same bound) and closed if it appears; if it does
    /// not, the outcome is reported as unknown. Close errors are kept.
    async fn close(&mut self, target_id: Option<&str>) -> Result<()> {
        // The target is going away: its pauses and late replies no longer matter.
        self.guard = None;
        self.settlements.clear();
        self.deadline = tokio::time::Instant::now() + SETTLE_TIMEOUT;
        let late_target;
        let target_id = match (target_id, self.pending_create.take()) {
            (Some(id), _) => id,
            (None, None) => return Ok(()),
            (None, Some(create_id)) => {
                let created = self.reply_to(create_id, "Target.createTarget").await;
                let created = created.with_context(|| {
                    "render target state unknown: Target.createTarget got no reply in time, \
                     so a blank tab may be left open"
                })?;
                late_target = created["targetId"]
                    .as_str()
                    .context("late Target.createTarget reply did not include targetId")?
                    .to_string();
                &late_target
            }
        };
        let params = json!({ "targetId": target_id });
        self.command("Target.closeTarget", params, None).await?;
        Ok(())
    }

    async fn command(
        &mut self,
        method: &str,
        params: Value,
        session_id: Option<&str>,
    ) -> Result<Value> {
        let id = self.send_command(method, params, session_id).await?;
        self.reply_to(id, method).await
    }

    /// Sends a command and returns its id; [`Self::reply_to`] waits for the reply.
    async fn send_command(
        &mut self,
        method: &str,
        params: Value,
        session_id: Option<&str>,
    ) -> Result<u64> {
        let id = self.next_id;
        self.next_id += 1;
        let mut message = json!({
            "id": id,
            "method": method,
            "params": params
        });
        if let Some(session_id) = session_id {
            message["sessionId"] = json!(session_id);
        }
        self.write(method, &message).await?;
        Ok(id)
    }

    /// Reads until the reply to command `id` arrives, handling everything
    /// else on the way; fails at the deadline.
    async fn reply_to(&mut self, id: u64, method: &str) -> Result<Value> {
        loop {
            let frame = self
                .read_before(self.deadline)
                .await?
                .ok_or_else(timed_out)?;
            if frame.get("id").and_then(Value::as_u64) == Some(id) {
                if self.pending_create == Some(id) {
                    self.pending_create = None;
                }
                if let Some(error) = frame.get("error") {
                    bail!("CDP command {method} failed: {error}");
                }
                return Ok(frame.get("result").cloned().unwrap_or_else(|| json!({})));
            }
            if let Some(frame) = self.handle_frame(frame).await? {
                self.buffer(frame);
            }
        }
    }

    /// The first event `method` (on `session_id`, when given), or `None` once
    /// `until` passes.
    async fn wait_event(
        &mut self,
        method: &str,
        session_id: Option<&str>,
        until: tokio::time::Instant,
    ) -> Result<Option<Value>> {
        if let Some(index) = self
            .buffered_events
            .iter()
            .position(|event| event_matches(event, method, session_id))
        {
            return Ok(Some(self.buffered_events.remove(index)));
        }

        while let Some(frame) = self.read_before(until).await? {
            let Some(frame) = self.handle_frame(frame).await? else {
                continue;
            };
            if event_matches(&frame, method, session_id) {
                return Ok(Some(frame));
            }
            self.buffer(frame);
        }
        Ok(None)
    }

    async fn next_json(&mut self) -> Result<Value> {
        loop {
            let message = self
                .stream
                .next()
                .await
                .context("CDP WebSocket closed")?
                .context("failed to read CDP WebSocket frame")?;
            match message {
                Message::Text(text) => {
                    return serde_json::from_str(&text).context("failed to parse CDP JSON frame");
                }
                Message::Binary(bytes) => {
                    return serde_json::from_slice(&bytes)
                        .context("failed to parse binary CDP JSON frame");
                }
                Message::Ping(payload) => {
                    self.stream
                        .send(Message::Pong(payload))
                        .await
                        .context("failed to respond to CDP ping")?;
                }
                Message::Close(frame) => {
                    bail!("CDP WebSocket closed: {frame:?}");
                }
                Message::Pong(_) | Message::Frame(_) => {}
            }
        }
    }
}

fn event_matches(event: &Value, method: &str, session_id: Option<&str>) -> bool {
    event.get("method").and_then(Value::as_str) == Some(method)
        && session_id
            .is_none_or(|expected| event.get("sessionId").and_then(Value::as_str) == Some(expected))
}

/// Value of the response header `name` (any case) in a paused-request event.
fn header_value<'a>(params: &'a Value, name: &str) -> Option<&'a str> {
    params["responseHeaders"]
        .as_array()?
        .iter()
        .find(|h| {
            h["name"]
                .as_str()
                .is_some_and(|n| n.eq_ignore_ascii_case(name))
        })
        .and_then(|h| h["value"].as_str())
}

/// The paused response's headers plus the render CSP sandbox, so the page
/// cannot open a window, a frame or a worker the guard would not see.
fn sandboxed_headers(params: &Value) -> Value {
    let mut headers = params["responseHeaders"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    headers.push(json!({
        "name": "Content-Security-Policy",
        "value": nab::ssrf::RENDER_CSP_SANDBOX,
    }));
    Value::Array(headers)
}

/// `Fetch.continueResponse` params for the top document: its own status (and
/// status text, when Chrome gave one) with the sandboxed header set.
fn sandboxed_resume(params: &Value) -> Value {
    let mut resume = json!({
        "requestId": params["requestId"],
        "responseCode": params["responseStatusCode"],
        "responseHeaders": sandboxed_headers(params),
    });
    if let Some(text) = params["responseStatusText"].as_str()
        && !text.is_empty()
    {
        resume["responsePhrase"] = json!(text);
    }
    resume
}

fn timed_out() -> anyhow::Error {
    anyhow!("browser rendering timed out")
}

/// Runs an SSRF `check` on `url` off the async workers (it may resolve DNS).
async fn check_off_thread(
    url: String,
    policy: nab::ssrf::SsrfPolicy,
    check: fn(&url::Url, &nab::ssrf::SsrfPolicy) -> Result<(), NabError>,
) -> Result<(), NabError> {
    tokio::task::spawn_blocking(move || {
        let parsed = url::Url::parse(&url).map_err(|e| NabError::InvalidUrl(e.to_string()))?;
        check(&parsed, &policy)
    })
    .await
    .unwrap_or_else(|e| Err(NabError::SsrfBlocked(format!("request check failed: {e}"))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_json_header_overrides() {
        let headers =
            parse_header_overrides(r#"{"Authorization":"Bearer token","X-Test":"yes"}"#).unwrap();

        assert_eq!(headers.len(), 2);
        assert_eq!(headers[0].0.as_str(), "authorization");
        assert_eq!(headers[0].1.to_str().unwrap(), "Bearer token");
        assert_eq!(headers[1].0.as_str(), "x-test");
        assert_eq!(headers[1].1.to_str().unwrap(), "yes");
    }

    #[test]
    fn parses_line_header_overrides() {
        let headers = parse_header_overrides("Authorization: Bearer token\nX-Test: yes").unwrap();

        assert_eq!(headers.len(), 2);
        assert_eq!(headers[0].0.as_str(), "authorization");
        assert_eq!(headers[0].1.to_str().unwrap(), "Bearer token");
        assert_eq!(headers[1].0.as_str(), "x-test");
        assert_eq!(headers[1].1.to_str().unwrap(), "yes");
    }

    #[test]
    fn rejects_invalid_line_header_override() {
        let error = parse_header_overrides("Authorization").unwrap_err();

        assert!(error.to_string().contains("Name: value"));
    }

    #[tokio::test]
    async fn render_with_browser_extracts_dom_from_configured_cdp_endpoint() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            while let Some(Ok(message)) = socket.next().await {
                let Message::Text(text) = message else {
                    continue;
                };
                let request: Value = serde_json::from_str(&text).unwrap();
                let id = request.get("id").and_then(Value::as_u64).unwrap();
                let method = request.get("method").and_then(Value::as_str).unwrap();
                let mut response = json!({
                    "id": id,
                    "result": cdp_mock_result(method)
                });
                if let Some(session_id) = request.get("sessionId") {
                    response["sessionId"] = session_id.clone();
                }

                socket
                    .send(Message::Text(response.to_string().into()))
                    .await
                    .unwrap();

                if method == "Page.navigate" {
                    socket
                        .send(Message::Text(
                            json!({
                                "method": "Page.loadEventFired",
                                "sessionId": "session-1",
                                "params": {}
                            })
                            .to_string()
                            .into(),
                        ))
                        .await
                        .unwrap();
                }
            }
        });

        let rendered = render_with_browser(BrowserRenderOptions {
            // A public IP literal: the target check resolves names, and a
            // reserved test domain would fail DNS.
            url: "https://1.1.1.1/app".to_string(),
            cdp_url: format!("ws://{addr}"),
            headers: Vec::new(),
            wait_ms: 0,
            policy: nab::ssrf::SsrfPolicy::deny_all(),
            page_load_timeout: TEST_LOAD_TIMEOUT,
            render_timeout: TEST_RENDER_TIMEOUT,
        })
        .await
        .unwrap();

        assert_eq!(rendered.final_url, "https://example.test/rendered");
        assert_eq!(rendered.title, "Rendered");
        assert!(rendered.html.contains("Hello rendered DOM"));
        server.await.unwrap();
    }

    fn cdp_mock_result(method: &str) -> Value {
        match method {
            "Target.createTarget" => json!({ "targetId": "target-1" }),
            "Target.attachToTarget" => json!({ "sessionId": "session-1" }),
            "Page.getFrameTree" => json!({ "frameTree": { "frame": { "id": "frame-main" } } }),
            "Runtime.evaluate" => json!({
                "result": {
                    "type": "object",
                    "value": {
                        "url": "https://example.test/rendered",
                        "title": "Rendered",
                        "html": "<html><head><title>Rendered</title></head><body><main>Hello rendered DOM</main></body></html>"
                    }
                }
            }),
            _ => json!({}),
        }
    }

    // ── render SSRF guard ────────────────────────────────────────────────
    // Scripted CDP peer: logs every command it receives, answers each one via
    // `cdp_mock_result`, and after `Page.navigate` replays the scripted events
    // followed by `Page.loadEventFired`. Commands never wait on the script, so
    // a client that ignores the Fetch domain still finishes its render.

    type CommandLog = std::sync::Arc<std::sync::Mutex<Vec<Value>>>;

    /// Page-load deadline for test renders.
    const TEST_LOAD_TIMEOUT: Duration = Duration::from_millis(200);

    /// Render deadline for test renders that do not set their own.
    const TEST_RENDER_TIMEOUT: Duration = Duration::from_secs(10);

    /// Longer than the page-load deadline the render runs under.
    const LOAD_DEADLINE_STALL: Duration = Duration::from_secs(1);

    fn mock_cdp_event(method: &str, params: &Value) -> Value {
        json!({ "method": method, "sessionId": "session-1", "params": params })
    }

    /// A `Fetch.requestPaused` event for the main frame. `status` set means
    /// the response stage; `location` becomes its `Location` header.
    fn paused_request(
        id: &str,
        url: &str,
        resource_type: &str,
        status: Option<u16>,
        location: Option<&str>,
    ) -> Value {
        let mut params = json!({
            "requestId": id,
            // Not the target id, so a guard that assumes they match is caught.
            "frameId": "frame-main",
            "resourceType": resource_type,
            "request": { "url": url, "method": "GET", "headers": {} },
        });
        if let Some(code) = status {
            params["responseStatusCode"] = json!(code);
            params["responseHeaders"] = location.map_or_else(
                || json!([]),
                |to| json!([{ "name": "Location", "value": to }]),
            );
        }
        mock_cdp_event("Fetch.requestPaused", &params)
    }

    /// What the scripted peer does beyond answering every command.
    #[derive(Clone, Default)]
    struct Peer {
        /// Events sent after the `Page.navigate` reply.
        after_navigate: Vec<Value>,
        /// Methods answered with a CDP error.
        reject: Vec<&'static str>,
        /// Commands carrying any of these params are answered with an error.
        reject_params: Vec<&'static str>,
        /// On `Page.navigate`, occupy the runtime's blocking pool for this long.
        stall: Option<Duration>,
        /// Events sent just before the `Runtime.evaluate` reply.
        before_dom: Vec<Value>,
        /// `errorText` in the `Page.navigate` result.
        navigate_error: Option<&'static str>,
        /// Hold the `Target.createTarget` reply this long.
        create_delay: Option<Duration>,
        /// Overall render deadline for this test, when not the default.
        render_timeout: Option<Duration>,
    }

    fn peer(after_navigate: Vec<Value>) -> Peer {
        Peer {
            after_navigate,
            ..Peer::default()
        }
    }

    /// Whether the peer refuses `cmd`: a method the test rejects, a
    /// `continueResponse` that sets headers without a status code (the
    /// protocol requires all of them together) or that answers a
    /// request-stage pause, request overrides sent at the response stage
    /// (Chrome would silently drop them), or a `setBlockedURLs` with no list.
    fn chrome_rejects(peer: &Peer, cmd: &Value) -> bool {
        let method = cmd["method"].as_str().unwrap_or_default();
        let params = &cmd["params"];
        let mut scripted = peer.after_navigate.iter().chain(&peer.before_dom);
        let paused = scripted.find(|event| event["params"]["requestId"] == params["requestId"]);
        let at_response_stage = paused.is_some_and(|event| {
            let event_params = &event["params"];
            let status = event_params.get("responseStatusCode");
            status.is_some() || event_params.get("responseErrorReason").is_some()
        });
        let at_request_stage = paused.is_some() && !at_response_stage;
        let blocks_nothing = params.get("urls").is_none() && params.get("urlPatterns").is_none();
        let overrides = ["url", "method", "postData", "headers"];
        let overridden = overrides.iter().any(|key| params.get(*key).is_some());
        let headers = params.get("responseHeaders");
        let binary_headers = params.get("binaryResponseHeaders");
        let sets_headers = headers.is_some() || binary_headers.is_some();
        let code_missing = params.get("responseCode").is_none();
        let unknown_param = peer
            .reject_params
            .iter()
            .any(|key| params.get(*key).is_some());
        peer.reject.contains(&method)
            || unknown_param
            || (method == "Fetch.continueResponse" && sets_headers && code_missing)
            || (method == "Fetch.continueRequest" && at_response_stage && overridden)
            || (method == "Fetch.continueResponse" && at_request_stage)
            || (method == "Network.setBlockedURLs" && blocks_nothing)
    }

    async fn spawn_scripted_cdp(script: Peer) -> (String, CommandLog) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("ws://{}", listener.local_addr().unwrap());
        let log = CommandLog::default();
        let seen = log.clone();
        let after_navigate = script.after_navigate.clone();
        tokio::spawn(async move {
            let Ok((tcp, _)) = listener.accept().await else {
                return;
            };
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let mut unsettled: std::collections::HashSet<String> = after_navigate
                .iter()
                .filter_map(|event| event["params"]["requestId"].as_str().map(String::from))
                .collect();
            let mut load_due = false;
            while let Some(Ok(frame)) = ws.next().await {
                let Message::Text(body) = frame else {
                    continue;
                };
                let cmd: Value = serde_json::from_str(&body).unwrap();
                seen.lock().unwrap().push(cmd.clone());
                let method = cmd["method"].as_str().unwrap_or_default().to_string();
                let mut result = cdp_mock_result(&method);
                if method == "Page.navigate"
                    && let Some(error) = script.navigate_error
                {
                    result["errorText"] = json!(error);
                }
                if method == "Target.createTarget"
                    && let Some(delay) = script.create_delay
                {
                    tokio::time::sleep(delay).await;
                }
                let reply = if chrome_rejects(&script, &cmd) {
                    let error = json!({ "code": -32000, "message": "rejected by the peer" });
                    json!({ "id": cmd["id"], "error": error })
                } else {
                    json!({ "id": cmd["id"], "result": result })
                };
                if method.starts_with("Fetch.")
                    && let Some(id) = cmd["params"]["requestId"].as_str()
                {
                    unsettled.remove(id);
                }
                let mut outgoing = Vec::new();
                if method == "Runtime.evaluate" {
                    outgoing.extend(script.before_dom.iter().cloned());
                }
                outgoing.push(reply);
                if method == "Page.navigate" {
                    if let Some(stall) = script.stall {
                        // Queued ahead of the client's request check.
                        let _blocker =
                            tokio::task::spawn_blocking(move || std::thread::sleep(stall));
                    }
                    outgoing.extend(after_navigate.iter().cloned());
                    load_due = true;
                }
                // Like Chrome, the page loads only once its paused requests
                // are settled.
                if load_due && unsettled.is_empty() {
                    outgoing.push(mock_cdp_event("Page.loadEventFired", &json!({})));
                    load_due = false;
                }
                for value in outgoing {
                    if ws
                        .send(Message::Text(value.to_string().into()))
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
            }
        });
        (endpoint, log)
    }

    /// Renders `url` against a scripted peer; returns the outcome (error text
    /// on failure) and every command the client sent.
    async fn guarded_render(url: &str, script: Peer) -> (Result<(), String>, Vec<Value>) {
        let render_timeout = script.render_timeout.unwrap_or(TEST_RENDER_TIMEOUT);
        let (cdp_url, log) = spawn_scripted_cdp(script).await;
        let outcome = render_with_browser(BrowserRenderOptions {
            url: url.to_string(),
            cdp_url,
            headers: Vec::new(),
            wait_ms: 0,
            // Never the caller's environment: a test opt-out must not leak in.
            policy: nab::ssrf::SsrfPolicy::deny_all(),
            page_load_timeout: TEST_LOAD_TIMEOUT,
            render_timeout,
        })
        .await
        .map(|_| ())
        .map_err(|e| format!("{e:#}"));
        let sent = log.lock().unwrap().clone();
        (outcome, sent)
    }

    fn sent_for(sent: &[Value], method: &str, request_id: &str) -> bool {
        sent.iter()
            .any(|cmd| cmd["method"] == method && cmd["params"]["requestId"] == request_id)
    }

    fn sent_method(sent: &[Value], method: &str) -> bool {
        sent.iter().any(|c| c["method"] == method)
    }

    #[tokio::test]
    async fn render_guard_control_plain_render_ok() {
        let (outcome, sent) = guarded_render("http://1.1.1.1/page", peer(Vec::new())).await;
        assert_eq!(outcome, Ok(()));
        assert!(sent_method(&sent, "Page.navigate"));
    }

    #[tokio::test]
    async fn render_guard_red_loopback_target_refused_before_navigate() {
        let (outcome, sent) = guarded_render("http://127.0.0.1:9/admin", peer(Vec::new())).await;
        let error = outcome.err().unwrap_or_default();
        assert!(
            error.contains("SSRF blocked"),
            "GUARD-RED-1 loopback target not refused with an SSRF error: {error:?}"
        );
        assert!(
            !sent_method(&sent, "Page.navigate"),
            "GUARD-RED-1 Page.navigate sent for a loopback target"
        );
    }

    #[tokio::test]
    async fn render_guard_red_redirect_hop_to_loopback_failed() {
        let hop = paused_request(
            "doc-1",
            "http://1.1.1.1/start",
            "Document",
            Some(302),
            Some("http://127.0.0.1/"),
        );
        let (outcome, sent) = guarded_render("http://1.1.1.1/start", peer(vec![hop])).await;
        assert!(
            sent_for(&sent, "Fetch.failRequest", "doc-1"),
            "GUARD-RED-2 302 hop to loopback was not failed"
        );
        let error = outcome.err().unwrap_or_default();
        assert!(
            error.contains("SSRF blocked"),
            "GUARD-RED-2 render did not fail with an SSRF error: {error:?}"
        );
    }

    #[tokio::test]
    async fn render_guard_red_subrequests_checked_render_ok() {
        let events = vec![
            paused_request(
                "img-private",
                "http://10.0.0.5/pixel.png",
                "Image",
                None,
                None,
            ),
            paused_request(
                "img-public",
                "http://1.1.1.1/pixel.png",
                "Image",
                None,
                None,
            ),
        ];
        let (outcome, sent) = guarded_render("http://1.1.1.1/page", peer(events)).await;
        assert_eq!(
            outcome,
            Ok(()),
            "GUARD-RED-3 render must survive a blocked sub-request"
        );
        assert!(
            sent_for(&sent, "Fetch.failRequest", "img-private"),
            "GUARD-RED-3 private sub-request was not failed"
        );
        assert!(
            sent_for(&sent, "Fetch.continueRequest", "img-public"),
            "GUARD-RED-3 public sub-request was not continued"
        );
    }

    fn position(sent: &[Value], method: &str) -> Option<usize> {
        sent.iter().position(|c| c["method"] == method)
    }

    fn command<'a>(sent: &'a [Value], method: &str, request_id: &str) -> Option<&'a Value> {
        sent.iter()
            .find(|c| c["method"] == method && c["params"]["requestId"] == request_id)
    }

    #[tokio::test]
    async fn render_guard_red_top_document_resumed_with_its_status_and_sandbox() {
        let top = paused_request("top", "http://1.1.1.1/page", "Document", Some(200), None);
        let (outcome, sent) = guarded_render("http://1.1.1.1/page", peer(vec![top])).await;
        let resume = command(&sent, "Fetch.continueResponse", "top")
            .expect("GUARD-RED-4 top document was not resumed with continueResponse");
        assert_eq!(
            resume["params"]["responseCode"], 200,
            "GUARD-RED-4 continueResponse dropped the response code: {resume}"
        );
        assert!(
            resume["params"]["responseHeaders"]
                .to_string()
                .contains("Content-Security-Policy"),
            "GUARD-RED-4 continueResponse lost the CSP sandbox: {resume}"
        );
        assert_eq!(outcome, Ok(()));
    }

    // Chrome accepts continueRequest here too (it continues the response);
    // continueResponse states the intent and is what both paths now send.
    #[tokio::test]
    async fn render_guard_allowed_redirect_resumed_as_a_response() {
        let hop = paused_request(
            "doc-1",
            "http://1.1.1.1/start",
            "Document",
            Some(302),
            Some("http://1.1.1.1/next"),
        );
        let (outcome, sent) = guarded_render("http://1.1.1.1/start", peer(vec![hop])).await;
        assert!(
            sent_for(&sent, "Fetch.continueResponse", "doc-1"),
            "allowed 302 not resumed with continueResponse"
        );
        assert!(
            !sent_for(&sent, "Fetch.continueRequest", "doc-1"),
            "continueRequest sent for a response-stage pause"
        );
        assert_eq!(outcome, Ok(()));
    }

    #[tokio::test]
    async fn render_guard_red_rejected_settlement_fails_the_render() {
        let image = paused_request("img-1", "http://1.1.1.1/a.png", "Image", None, None);
        let script = Peer {
            reject: vec!["Fetch.continueRequest"],
            ..peer(vec![image])
        };
        let (outcome, _) = guarded_render("http://1.1.1.1/page", script).await;
        let error = outcome.err().unwrap_or_default();
        assert!(
            error.contains("Fetch.continueRequest"),
            "GUARD-RED-5 a rejected settlement did not fail the render: {error:?}"
        );
    }

    // One blocking thread, held by the peer from Page.navigate, so the
    // request check is still waiting when the page-load deadline passes.
    #[test]
    fn render_guard_red_pause_in_flight_at_load_deadline_still_settled() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let image = paused_request("img-1", "http://1.1.1.1/a.png", "Image", None, None);
        let script = Peer {
            stall: Some(LOAD_DEADLINE_STALL),
            ..peer(vec![image])
        };
        let (_, sent) = runtime.block_on(guarded_render("http://1.1.1.1/page", script));
        assert!(
            sent_for(&sent, "Fetch.continueRequest", "img-1"),
            "GUARD-RED-6 a pause taken before the load deadline was never settled"
        );
    }

    #[tokio::test]
    async fn render_guard_red_attach_failure_still_closes_the_target() {
        let script = Peer {
            reject: vec!["Target.attachToTarget"],
            ..Peer::default()
        };
        let (outcome, sent) = guarded_render("http://1.1.1.1/page", script).await;
        assert!(outcome.is_err());
        assert!(
            sent_method(&sent, "Target.closeTarget"),
            "GUARD-RED-7 target left open after attach failed"
        );
    }

    #[tokio::test]
    async fn render_guard_red_close_error_kept_with_render_error() {
        let hop = paused_request(
            "doc-1",
            "http://1.1.1.1/start",
            "Document",
            Some(302),
            Some("http://127.0.0.1/"),
        );
        let script = Peer {
            reject: vec!["Target.closeTarget"],
            ..peer(vec![hop])
        };
        let (outcome, _) = guarded_render("http://1.1.1.1/start", script).await;
        let error = outcome.err().unwrap_or_default();
        assert!(error.contains("SSRF blocked"), "{error:?}");
        assert!(
            error.contains("Target.closeTarget"),
            "GUARD-RED-7 close error discarded: {error:?}"
        );
    }

    /// Set only in the child process of the env-isolation test.
    const ENV_CHILD: &str = "NAB_TEST_RENDER_ENV_CHILD";

    // The opt-out env var is set only in a child process running this one
    // test, so no other test can read it.
    #[test]
    fn render_guard_red_env_opt_out_not_used_by_test_render() {
        let name = "cmd::browser::tests::render_guard_red_env_opt_out_not_used_by_test_render";
        if std::env::var_os(ENV_CHILD).is_some() {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let render = guarded_render("http://10.77.0.9/", peer(Vec::new()));
            let (outcome, sent) = runtime.block_on(render);
            let error = outcome.err().unwrap_or_default();
            assert!(
                error.contains("SSRF blocked"),
                "GUARD-RED-8 test render followed the env opt-out: {error:?}"
            );
            assert!(!sent_method(&sent, "Page.navigate"));
            return;
        }
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--test-threads=1"])
            .env(ENV_CHILD, "1")
            .env(nab::ssrf::ALLOWLIST_ENV, "10.77.0.0/16")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&child.stdout);
        assert!(
            child.status.success() && stdout.contains("1 passed"),
            "GUARD-RED-8 child run failed or ran no test: {stdout}"
        );
    }

    #[tokio::test]
    async fn render_guard_red_websockets_blocked_before_navigate() {
        let (outcome, sent) = guarded_render("http://1.1.1.1/page", peer(Vec::new())).await;
        assert_eq!(outcome, Ok(()));
        let navigate = position(&sent, "Page.navigate").unwrap();
        let blocked = position(&sent, "Network.setBlockedURLs")
            .expect("GUARD-RED-b no Network.setBlockedURLs");
        assert!(
            blocked < navigate,
            "GUARD-RED-b WebSockets blocked after navigate"
        );
        let patterns = sent[blocked]["params"].to_string();
        assert!(
            patterns.contains("ws://") && patterns.contains("wss://"),
            "GUARD-RED-b missing ws/wss patterns: {patterns}"
        );
    }

    // An inline document never reaches a response-stage pause, so it would
    // run without the CSP sandbox: only http(s) may start a render.
    #[tokio::test]
    async fn render_guard_non_http_entry_urls_refused_before_navigate() {
        let entries = [
            "data:text/html,<p>hi</p>",
            "file:///etc/passwd",
            "blob:https://1.1.1.1/0b1c",
            "javascript:alert(1)",
            "about:blank",
        ];
        for entry in entries {
            let (outcome, sent) = guarded_render(entry, peer(Vec::new())).await;
            let error = outcome.err().unwrap_or_default();
            assert!(
                error.contains("SSRF blocked"),
                "{entry} not refused: {error:?}"
            );
            assert!(!sent_method(&sent, "Page.navigate"), "{entry} navigated");
        }
    }

    /// Longer than the short render deadline the tests below set: the create
    /// reply arrives only once the render has timed out.
    const CREATE_REPLY_DELAY: Duration = Duration::from_millis(600);

    /// Longer than the short render deadline the tests below set: the request
    /// check is still blocked when it passes.
    const REQUEST_CHECK_STALL: Duration = Duration::from_secs(1);

    /// A render deadline shorter than the delays above.
    const SHORT_RENDER_TIMEOUT: Duration = Duration::from_millis(300);

    #[tokio::test]
    async fn render_guard_red_settlement_during_dom_read_still_checked() {
        let image = paused_request("img-late", "http://1.1.1.1/a.png", "Image", None, None);
        let script = Peer {
            before_dom: vec![image],
            reject: vec!["Fetch.continueRequest"],
            ..Peer::default()
        };
        let (outcome, _) = guarded_render("http://1.1.1.1/page", script).await;
        let error = outcome.err().unwrap_or_default();
        assert!(
            error.contains("Fetch.continueRequest"),
            "GUARD-RED-C a settlement rejected after the DOM read went unnoticed: {error:?}"
        );
    }

    #[tokio::test]
    async fn render_guard_red_target_created_after_deadline_still_closed() {
        let script = Peer {
            create_delay: Some(CREATE_REPLY_DELAY),
            render_timeout: Some(SHORT_RENDER_TIMEOUT),
            ..Peer::default()
        };
        let (outcome, sent) = guarded_render("http://1.1.1.1/page", script).await;
        assert!(outcome.is_err());
        let closed = sent
            .iter()
            .any(|c| c["method"] == "Target.closeTarget" && c["params"]["targetId"] == "target-1");
        assert!(
            closed,
            "GUARD-RED-D a target created after the deadline was left open",
        );
    }

    #[tokio::test]
    async fn render_guard_red_navigation_error_fails_the_render() {
        let script = Peer {
            navigate_error: Some("net::ERR_NAME_NOT_RESOLVED"),
            ..Peer::default()
        };
        let (outcome, sent) = guarded_render("http://1.1.1.1/page", script).await;
        let error = outcome.err().unwrap_or_default();
        assert!(
            error.contains("net::ERR_NAME_NOT_RESOLVED"),
            "GUARD-RED-E navigation error ignored: {error:?}"
        );
        assert!(!sent_method(&sent, "Runtime.evaluate"));
    }

    #[tokio::test]
    async fn render_guard_red_response_error_resumed_not_rechecked() {
        let params = json!({
            "requestId": "img-err",
            "frameId": "frame-main",
            "resourceType": "Image",
            "request": { "url": "http://1.1.1.1/a.png", "method": "GET", "headers": {} },
            "responseErrorReason": "Failed",
        });
        let failed = mock_cdp_event("Fetch.requestPaused", &params);
        let (outcome, sent) = guarded_render("http://1.1.1.1/page", peer(vec![failed])).await;
        assert!(
            sent_for(&sent, "Fetch.continueResponse", "img-err"),
            "GUARD-RED-F a failed response was not resumed at the response stage"
        );
        assert!(
            !sent_for(&sent, "Fetch.continueRequest", "img-err"),
            "GUARD-RED-F a failed response was treated as a new request"
        );
        assert_eq!(outcome, Ok(()));
    }

    // One blocking thread, held by the peer from Page.navigate, so the
    // request check cannot finish before the render deadline.
    #[test]
    fn render_guard_red_request_check_bounded_by_render_deadline() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let image = paused_request("img-1", "http://1.1.1.1/a.png", "Image", None, None);
        let script = Peer {
            stall: Some(REQUEST_CHECK_STALL),
            render_timeout: Some(SHORT_RENDER_TIMEOUT),
            ..peer(vec![image])
        };
        let (_, sent) = runtime.block_on(guarded_render("http://1.1.1.1/page", script));
        assert!(
            sent_for(&sent, "Fetch.failRequest", "img-1"),
            "GUARD-RED-A a request check past the render deadline was not failed"
        );
    }

    #[tokio::test]
    async fn websocket_block_falls_back_to_urls_when_patterns_rejected() {
        let script = Peer {
            reject_params: vec!["urlPatterns"],
            ..Peer::default()
        };
        let (outcome, sent) = guarded_render("http://1.1.1.1/page", script).await;
        assert_eq!(outcome, Ok(()));
        let legacy = sent
            .iter()
            .find(|c| c["method"] == "Network.setBlockedURLs" && c["params"].get("urls").is_some())
            .expect("no urls fallback after urlPatterns was rejected");
        assert_eq!(legacy["params"]["urls"], json!(["ws://*", "wss://*"]));
    }

    #[tokio::test]
    async fn render_guard_red_service_workers_bypassed_before_navigate() {
        let (outcome, sent) = guarded_render("http://1.1.1.1/page", peer(Vec::new())).await;
        assert_eq!(outcome, Ok(()));
        let navigate = position(&sent, "Page.navigate").unwrap();
        let bypass = position(&sent, "Network.setBypassServiceWorker")
            .expect("GUARD-RED-c service workers not bypassed");
        assert!(bypass < navigate);
        assert_eq!(sent[bypass]["params"]["bypass"], true);
    }
}
