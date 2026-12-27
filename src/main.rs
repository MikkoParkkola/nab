// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! `MicroFetch` CLI - Token-optimized HTTP client with SPA extraction
//!
//! Designed for LLM consumption: minimal tokens, maximum information.

// Test code may print with `eprintln!`/`println!`; command code uses `diag!`
// for diagnostics and `outln!`/`out!` for output.
#![cfg_attr(test, allow(clippy::disallowed_macros))]
// `println!` panics when stdout cannot be written; see `out!` below.
#![cfg_attr(not(test), deny(clippy::print_stdout))]

use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand, ValueEnum};
use tracing::Level;
use tracing_subscriber::FmtSubscriber;

/// Write a diagnostic line to stderr and ignore a failed write: `eprintln!`
/// panics on one, which costs the command its output. One copy per crate (the
/// library has its own), unexported, so no public API is added.
macro_rules! diag {
    ($($arg:tt)*) => {{
        use ::std::io::Write as _;
        let _ = ::std::writeln!(::std::io::stderr(), $($arg)*);
    }};
}

/// `print!` for command output. A failed write is recorded once and later
/// output is dropped, so the command still finishes its work; `run_cli` reports
/// the failure at the end (a broken pipe is a quiet exit 0, anything else an
/// error). `print!` would panic instead.
macro_rules! out {
    ($($arg:tt)*) => {
        $crate::cmd::output::write_stdout_fmt(::std::format_args!($($arg)*))
    };
}

/// `println!` for command output; see `out!`.
macro_rules! outln {
    () => {
        $crate::cmd::output::write_stdout_fmt(::std::format_args!("\n"))
    };
    ($($arg:tt)*) => {
        $crate::cmd::output::write_stdout_fmt(::std::format_args!(
            "{}\n",
            ::std::format_args!($($arg)*)
        ))
    };
}

#[cfg(test)]
mod cli_sink_table_tests;
mod cmd;

#[derive(Parser)]
#[command(name = "nab")]
#[command(about = "Fetch any URL as clean markdown — optimized for LLM context windows")]
#[command(version, long_version = concat!(
    env!("CARGO_PKG_VERSION"),
    "\nCopyright (C) 2026 Mikko Parkkola. nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab",
    "\nLicense AGPL-3.0-only: no warranty; you may convey nab under this license. \
     Text: https://www.gnu.org/licenses/agpl-3.0.html, LICENSE in the source."
))]
#[command(after_help = "Examples:\n  \
    nab fetch https://example.com          Fetch as markdown\n  \
    nab fetch URL --cookies brave          Use browser cookies\n  \
    nab context URL1 URL2 URL3             Combine multiple URLs\n  \
    nab rules list                         Show active site rules")]
struct Cli {
    /// Enable verbose debug logging of nab itself (other crates stay at info)
    #[arg(short, long, global = true)]
    verbose: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Clone, Copy, Default, ValueEnum)]
enum OutputFormat {
    #[default]
    /// Human-friendly with emoji status indicators
    Full,
    /// Minimal one-line: STATUS SIZE TIME (pipe-friendly)
    Compact,
    /// Structured JSON with metadata and markdown body
    Json,
}

#[derive(Clone, Copy, Default, ValueEnum)]
enum AnalyzeOutputFormat {
    #[default]
    /// JSON with all analysis data
    Json,
    /// Markdown report
    Markdown,
    /// SRT subtitle format
    Srt,
}

#[derive(Clone, Copy, Debug, Default, ValueEnum)]
enum OverlayStyleArg {
    #[default]
    /// Clean subtitles only
    Minimal,
    /// Subtitles + speaker labels
    Detailed,
    /// All overlays including timestamps
    Debug,
}

#[derive(Subcommand)]
// `Commands` is a parse-once CLI singleton: built from argv, destructured
// immediately in `main`, never stored in a collection or hot path. The size
// disparity the lint guards against (small variants paying for a large sibling
// in a `Vec`/`Box`) does not apply here, and clippy's `Box<Vec<_>>` suggestion
// would add a pointless indirection over an already heap-backed `Vec`.
#[allow(clippy::large_enum_variant)]
enum Commands {
    /// Fetch a URL (token-optimized output available)
    Fetch {
        /// URL to fetch (not used with --batch)
        #[arg(required_unless_present = "batch")]
        url: Option<String>,

        /// Show response headers
        #[arg(short = 'H', long)]
        headers: bool,

        /// Show body content
        #[arg(short, long)]
        body: bool,

        /// Output format: full, compact, json
        #[arg(short, long, default_value = "full")]
        format: OutputFormat,

        /// Save body to file (bypasses truncation)
        #[arg(short, long)]
        output: Option<PathBuf>,

        /// Use cookies from browser (auto, brave, chrome, firefox, safari, edge). Use 'none' to disable.
        #[arg(short, long, default_value = "auto")]
        cookies: String,

        /// Send the 1Password login saved for this exact https origin (its
        /// primary URL is what is matched) as Basic authorization, to this
        /// origin only, and only after the site itself answers 401 with a Basic
        /// challenge; a site that never asks never sees it. The first request
        /// carries no login. Refused, before any request to the site, when
        /// there is no such login or the request cannot carry one (not https,
        /// a proxy, --batch, --render, --render-dom, --interactive,
        /// --warmup-url, an X Article, a method other than GET in capitals, a
        /// typed Authorization or Host header). The page is not saved to the
        /// URL store; use `nab login` for sites with a login form.
        #[arg(long = "1password", visible_alias = "op")]
        use_1password: bool,

        /// Output raw HTML instead of markdown
        #[arg(long)]
        raw_html: bool,

        /// Print the page's links, one `[label](address)` per line, instead of
        /// the page. A relative link is printed as the address it leads to
        /// (read from the page's address and its `<base href>`); an absolute
        /// one keeps its spelling
        #[arg(short, long)]
        links: bool,

        /// Maximum body chars to display (0=unlimited)
        #[arg(long, default_value = "0")]
        max_body: usize,

        /// Force readability extraction for HTML pages
        #[arg(long)]
        readability: bool,

        /// Maximum output token envelope; returned markdown uses 80% for headroom
        #[arg(long)]
        max_output_tokens: Option<usize>,

        /// Keep only the sections that match this query; the first section and any section that carries a diff marker always stay, and pages of three sections or fewer are shown whole
        #[arg(long)]
        focus: Option<String>,

        /// Add custom request headers (can be repeated: --add-header "Accept: application/json")
        #[arg(long = "add-header", action = clap::ArgAction::Append)]
        add_headers: Vec<String>,

        /// Automatically add Referer header based on URL origin
        #[arg(long)]
        auto_referer: bool,

        /// Warmup URL to fetch first (establishes session state for APIs)
        #[arg(long)]
        warmup_url: Option<String>,

        /// HTTP method (GET, POST, PUT, DELETE, PATCH)
        #[arg(short = 'X', long, default_value = "GET")]
        method: String,

        /// Request body data (for POST/PUT/PATCH). With no -X, a body makes the
        /// request a POST.
        #[arg(short = 'd', long)]
        data: Option<String>,

        /// Output Set-Cookie headers from response (for auth flows)
        #[arg(long)]
        capture_cookies: bool,

        /// Don't follow redirects (capture 302 response directly)
        #[arg(long)]
        no_redirect: bool,

        /// Disable automatic SPA data extraction (Next.js, Nuxt, Redux, etc.)
        #[arg(long)]
        no_spa: bool,

        /// Allow remote thin-content fallback via `r.jina.ai` (may disclose the URL to a third party)
        #[arg(long)]
        remote_fallback: bool,

        /// Deprecated no-op: remote fallback is disabled unless --remote-fallback is set
        #[arg(long, hide = true)]
        no_fallback: bool,

        /// Render through an explicitly configured external CDP browser endpoint.
        ///
        /// Disabled by default; set `NAB_BROWSER_CDP_WS` or pass `--browser-cdp-url`.
        #[arg(long)]
        render: bool,

        /// Render ANY URL through the authed DOM-read path: inject the user's
        /// existing browser session cookies into a CDP browser context before
        /// navigation, wait for the post-hydration XHR to paint, then convert the
        /// rendered DOM to markdown.
        ///
        /// X long-form Article URLs (`x.com/i/article/<id>`, and the same path on
        /// `twitter.com`) take this path automatically when their text is asked
        /// for, unless a proxy, `--tor` or a proxy variable is set: the browser
        /// would ignore it, so the article is then fetched like any page, and an
        /// explicit `--render-dom` refuses. Requires a build with the `browser`
        /// feature and a Chrome running on `--remote-debugging-port=9222`;
        /// without the feature, a request that takes this path (no proxy set)
        /// fails at once with that remedy.
        #[arg(long)]
        render_dom: bool,

        /// Alias for --render for JS-heavy pages that need browser interaction or DOM execution.
        #[arg(long)]
        interactive: bool,

        /// CDP WebSocket endpoint for --render/--interactive.
        #[arg(long)]
        browser_cdp_url: Option<String>,

        /// Environment variable containing CDP header overrides as JSON or `Name: value` lines.
        #[arg(long, default_value = "NAB_BROWSER_CDP_HEADERS")]
        browser_headers_env: String,

        /// Extra wait after browser load event before extracting DOM, in milliseconds.
        #[arg(long, default_value = "1000")]
        browser_wait_ms: u64,

        /// Batch fetch URLs from file (one per line, # comments allowed)
        #[arg(long)]
        batch: Option<String>,

        /// Read a list that is spread over pages: this page and the ones after
        /// it, at most N in all, as one list. nab finds the next page itself,
        /// waits between pages and says why it stopped.
        #[arg(long, value_name = "N", value_parser = clap::value_parser!(u8).range(1..=100))]
        pages: Option<u8>,

        /// Max concurrent requests for batch mode (default: 5)
        #[arg(long, default_value = "5")]
        parallel: usize,

        /// Proxy URL (SOCKS5 or HTTP). Also checks `HTTP_PROXY/HTTPS_PROXY/ALL_PROXY` env vars.
        #[arg(long)]
        proxy: Option<String>,

        /// Route through Tor (requires Tor daemon on localhost:9050).
        ///
        /// DNS resolution is also proxied (`socks5h://`) to prevent leaks.
        /// If the Tor client cannot be built, the fetch fails: it never falls
        /// back to a direct connection.
        #[arg(long)]
        tor: bool,

        /// Fetch through the browser-handshake client (Chrome 137 TLS), for a
        /// host listed in the environment variable `NAB_STEALTH_ALLOWLIST` only
        /// (comma separated host names; authorised use only; never read from a
        /// file or a page). GET over https, no redirect is followed, no proxy;
        /// anything else is refused before any request.
        #[arg(long)]
        stealth: bool,

        /// Show what changed since the last fetch (stores snapshots in ~/.nab/snapshots/)
        #[arg(long)]
        diff: bool,

        /// Do not store the result for continuing `--pages` later, nor in a
        /// memory server installed on this machine. A file you ask for with
        /// `-o` is still written
        #[arg(long)]
        no_save: bool,

        /// Also read the pictures of a page: the text in them and what they
        /// show. For a video, the text it shows goes into the transcript at its
        /// time. macOS only, and it takes a second or two a picture. A link to
        /// a picture itself is always read.
        #[arg(long, conflicts_with_all = ["no_ocr", "raw_html"])]
        pictures: bool,

        /// Do not read a picture that was fetched itself. Hidden: pages keep
        /// their pictures unread anyway unless `--pictures` asks for them.
        #[arg(long, hide = true)]
        no_ocr: bool,

        /// Do not auto-transcribe media URLs (`YouTube`, `SoundCloud`, direct
        /// `.mp3`/`.mp4`, etc.)
        ///
        /// By default, when nab detects a media URL it downloads the audio via
        /// `yt-dlp`, transcribes it via `FluidAudio`/`sherpa-onnx`, and returns
        /// the transcript as markdown.
        /// Pass this flag to disable that behaviour and fetch the page as plain HTML instead.
        #[arg(long)]
        no_transcribe: bool,

        /// Do not separate speakers in a media transcript.
        /// Speaker separation is on by default, so an interview comes out
        /// attributed (speaker 1, speaker 2, ...). If the speaker model is
        /// missing, nab prints a note and gives the transcript without
        /// speakers. Expected speed on Apple Silicon: transcription about
        /// 150x realtime (usually faster) and speaker separation about 120x
        /// realtime, so a one-hour episode takes roughly 25 seconds to
        /// transcribe and 30 more to separate speakers.
        #[arg(long)]
        no_diarize: bool,

        /// BCP-47 language hint for transcription (e.g. "fi", "en-US", "de").
        /// Defaults to auto-detection when omitted.
        #[arg(long)]
        language: Option<String>,

        /// Run the Cloudflare AI Labyrinth (and similar) bot-trap detector
        /// on the fetched HTML body. If the page is classified as a trap,
        /// nab logs a warning and exits with `NabError::LabyrinthDetected`
        /// instead of returning the content. See
        /// <https://blog.cloudflare.com/ai-labyrinth/>.
        #[arg(long)]
        detect_labyrinth: bool,

        /// WAF challenge handling strategy: off, auto, replay, js, browser.
        /// `auto` (default) detects a WAF challenge page that extracted to
        /// almost nothing and renders it when a CDP endpoint is configured,
        /// otherwise stops with the command to run next.
        #[arg(long, default_value = "auto")]
        waf_mode: String,

        /// DANGER — allow fetching private/internal IPs (RFC 1918, IPv6 ULA,
        /// CGN). OFF by default; SSRF protection stays on.
        ///
        /// nab blocks private/internal addresses by default to prevent
        /// Server-Side Request Forgery (SSRF). Enable this only on a trusted
        /// workstation where you legitimately need to reach a corporate
        /// intranet dashboard. Loopback (127.x) and cloud-metadata endpoints
        /// (169.254.169.254) stay blocked even with this flag. Prefer the
        /// scoped `--allow-private-ip <CIDR>` allowlist over this blanket flag.
        /// Can also be enabled via `NAB_SSRF_ALLOW_PRIVATE=1`.
        #[arg(long)]
        allow_private_ips: bool,

        /// Scoped allowlist entry permitting one private CIDR/IP
        /// (repeatable, e.g. `--allow-private-ip 10.252.0.0/16`).
        ///
        /// Preferred over `--allow-private-ips`: only addresses inside a listed
        /// range bypass the private-IP block. Listing a dangerous address
        /// (loopback, cloud metadata) has no effect. Can also be supplied via
        /// `NAB_SSRF_ALLOWLIST=10.252.0.0/16,192.168.1.5`.
        #[arg(long = "allow-private-ip", action = clap::ArgAction::Append)]
        allow_private_ip: Vec<String>,
    },

    /// Render a JavaScript-heavy URL through an explicitly configured CDP browser endpoint
    Browser {
        /// URL to render
        url: String,

        /// Output format: full, compact, json
        #[arg(short, long, default_value = "full")]
        format: OutputFormat,

        /// Save markdown body to file
        #[arg(short, long)]
        output: Option<PathBuf>,

        /// Maximum body chars to display (0=unlimited)
        #[arg(long, default_value = "0")]
        max_body: usize,

        /// Maximum output token envelope; returned markdown uses 80% for headroom
        #[arg(long)]
        max_output_tokens: Option<usize>,

        /// CDP WebSocket endpoint. If omitted, `NAB_BROWSER_CDP_WS` is used.
        #[arg(long)]
        cdp_url: Option<String>,

        /// Environment variable containing CDP header overrides as JSON or `Name: value` lines.
        #[arg(long, default_value = "NAB_BROWSER_CDP_HEADERS")]
        headers_env: String,

        /// Extra wait after browser load event before extracting DOM, in milliseconds.
        #[arg(long, default_value = "1000")]
        wait_ms: u64,

        /// Force readability extraction for HTML pages
        #[arg(long)]
        readability: bool,

        /// Disable automatic SPA data extraction (Next.js, Nuxt, Redux, etc.)
        #[arg(long)]
        no_spa: bool,
    },

    /// Extract data from JavaScript-heavy SPA pages
    Spa {
        /// URL to extract data from
        url: String,

        /// Use cookies from browser (auto, brave, chrome, firefox, safari, edge). Use 'none' to disable.
        #[arg(short, long, default_value = "auto")]
        cookies: String,

        /// Show raw HTML
        #[arg(long)]
        html: bool,

        /// Show console output from JS execution
        #[arg(long)]
        console: bool,

        /// Wait time in milliseconds after page load for AJAX/setTimeout to complete
        #[arg(long, default_value = "5000")]
        wait: u64,

        /// API endpoint URL fragments to look for (comma-separated)
        #[arg(short, long)]
        patterns: Option<String>,

        /// Output format: json or text
        #[arg(short, long, default_value = "text")]
        output: String,

        /// Extract specific JSON path (e.g., 'props.pageProps.session')
        #[arg(long)]
        extract: Option<String>,

        /// Show structure summary only (95%+ token savings)
        #[arg(long)]
        summary: bool,

        /// Minify JSON output (10-30% savings)
        #[arg(long)]
        minify: bool,

        /// Limit arrays to first N items
        #[arg(long)]
        max_array: Option<usize>,

        /// Limit nesting depth
        #[arg(long)]
        max_depth: Option<usize>,

        /// Force HTTP/1.1 (for servers with HTTP/2 issues)
        #[arg(long)]
        http1: bool,
    },

    /// Benchmark fetching multiple URLs
    Bench {
        /// URLs to benchmark (comma-separated)
        urls: String,

        /// Number of iterations per URL
        #[arg(short, long, default_value = "5")]
        iterations: usize,
    },

    /// Test browser fingerprint spoofing
    Fingerprint {
        /// Number of profiles to generate
        #[arg(short, long, default_value = "3")]
        count: usize,
    },

    /// Test 1Password integration
    Auth {
        /// URL to find credentials for
        url: String,
    },

    /// Run all validation tests against real websites
    Validate,

    /// Diagnose the environment (e.g. multiple nab installs shadowing each other on PATH)
    Doctor,

    /// Get OTP code from all available sources
    Otp {
        /// Domain or URL to get OTP for
        domain: String,
    },

    /// Stream media from various providers
    Stream {
        /// Provider or URL: yle, svt, nrk, dr (experimental), generic, or a direct stream URL
        source: String,

        /// Program/video ID or URL (optional when the first argument is a URL)
        id: Option<String>,

        /// Output destination (- for stdout, path for file)
        #[arg(short, long, default_value = "-")]
        output: String,

        /// Quality: best, worst, or height (720, 1080)
        #[arg(short, long, default_value = "best")]
        quality: String,

        /// Force native backend
        #[arg(long)]
        native: bool,

        /// Force ffmpeg backend
        #[arg(long)]
        ffmpeg: bool,

        /// Show stream info only (no download)
        #[arg(long)]
        info: bool,

        /// List episodes (for series URLs)
        #[arg(long)]
        list: bool,

        /// Use cookies from browser (auto, brave, chrome, firefox, safari, edge). Use 'none' to disable.
        #[arg(short, long, default_value = "auto")]
        cookies: String,

        /// Duration limit for live streams (e.g., "1h", "30m")
        #[arg(long)]
        duration: Option<String>,

        /// ffmpeg output options (e.g., "-c:v libx265")
        #[arg(long = "ffmpeg-opts")]
        ffmpeg_opts: Option<String>,

        /// Pipe output to media player (vlc, mpv, etc.)
        #[arg(long)]
        player: Option<String>,
    },

    /// Transcribe audio or video, with optional speaker diarization
    Analyze {
        /// Video file or URL to analyze
        video: String,

        /// Treat the input as audio: skip extracting the audio track
        #[arg(long)]
        audio_only: bool,

        /// Enable speaker diarization
        #[arg(long)]
        diarize: bool,

        /// Language spoken in the recording (e.g. "fi", "ja", "zh").
        /// Needed for Chinese, Japanese, Korean, Vietnamese and Arabic;
        /// other languages are detected when it is omitted.
        #[arg(long)]
        language: Option<String>,

        /// Output format
        #[arg(long, short, default_value = "json")]
        format: AnalyzeOutputFormat,

        /// Output file (default: stdout)
        #[arg(long, short)]
        output: Option<PathBuf>,

        /// Enable active reading — identify and look up references in the transcript.
        ///
        /// Only available via the nab MCP server (nab-mcp); the CLI will print a
        /// notice and continue with passive transcription.
        #[arg(long)]
        active_reading: bool,
    },

    /// Add overlays to video (subtitles, speaker labels, analysis)
    Annotate {
        /// Input video file
        video: String,

        /// Output video file
        output: String,

        /// Generate and burn subtitles
        #[arg(long)]
        subtitles: bool,

        /// Add speaker identification labels
        #[arg(long)]
        speaker_labels: bool,

        /// Add emotional/behavioral analysis overlay
        #[arg(long)]
        analysis: bool,

        /// Overlay style
        #[arg(long, default_value = "minimal")]
        style: OverlayStyleArg,

        /// Use hardware acceleration (`VideoToolbox` on macOS)
        #[arg(long)]
        hwaccel: bool,
    },

    /// Submit a form with smart field extraction (hidden fields, CSRF tokens)
    Submit {
        /// URL of the form page
        url: String,

        /// Form fields as "name=value" pairs (can be repeated)
        #[arg(long = "field", action = clap::ArgAction::Append)]
        fields: Vec<String>,

        /// Extract CSRF token from specific selector (e.g., "input[name=_token]")
        #[arg(long)]
        csrf_from: Option<String>,

        /// Browser whose cookies go to the form's own origin, never to another site (auto: the default browser; brave, chrome, firefox, safari, edge). Use 'none' to send no browser cookies.
        #[arg(short, long, default_value = "auto")]
        cookies: String,

        /// Show response headers
        #[arg(short = 'H', long)]
        headers: bool,

        /// Output format: full, compact, json
        #[arg(short = 'f', long, default_value = "full")]
        format: OutputFormat,
    },

    /// Auto-login to a website using 1Password credentials
    ///
    /// A login stays on the site it started on: any redirect to another site,
    /// port or scheme stops it with an error that names the hop (the one
    /// exception, for the form login only: plain HTTP on port 80 may move to
    /// HTTPS on port 443 of the same host; a browser login starts from an
    /// https URL). For a sign-on that passes through another site, sign in in
    /// your own browser, then fetch the https page you want with that
    /// browser's cookies (nab fetch --cookies BROWSER).
    Login {
        /// URL of the login page or target page (will find login form)
        url: String,

        /// Use 1Password credentials (required)
        #[arg(long = "1password", visible_alias = "op", default_value = "true")]
        use_1password: bool,

        /// Use cookies from browser (auto, brave, chrome, firefox, safari, edge). Use 'none' to disable.
        #[arg(short, long, default_value = "auto")]
        cookies: String,

        /// Output format: full, compact, json
        #[arg(short = 'f', long, default_value = "full")]
        format: OutputFormat,

        /// Use browser automation for SPA login and CAPTCHA handling (requires --features browser)
        #[cfg(feature = "browser")]
        #[arg(long)]
        browser: bool,
    },

    /// Fetch multiple URLs in parallel and combine into LLM-ready markdown
    ///
    /// Output goes to stdout; progress goes to stderr.  Pipe to a file or
    /// clipboard for use as LLM context.
    Context {
        /// One or more URLs to fetch
        #[arg(required = true)]
        urls: Vec<String>,

        /// Use cookies from browser (auto, brave, chrome, firefox, safari, edge). Use 'none' to disable.
        #[arg(short, long, default_value = "auto")]
        cookies: String,

        /// Approximate token budget for the combined output (default: 8000)
        #[arg(long, default_value = "8000")]
        max_tokens: usize,
    },

    /// Export or manage browser cookies
    Cookies {
        #[command(subcommand)]
        action: CookiesAction,
    },

    /// Export embedded default site rules to ~/.config/nab/sites/
    ///
    /// Writes each built-in TOML rule file to the user config directory so it
    /// can be inspected and customised.  Existing files are never overwritten.
    Rules {
        #[command(subcommand)]
        action: RulesAction,
    },

    /// Manage WASM provider marketplace (install, list, remove)
    ///
    /// WASM providers extend nab with custom site extractors compiled from any
    /// language (Rust, Go, `AssemblyScript`, etc.) and run in a sandboxed
    /// environment with no filesystem or network access.
    ///
    /// Requires the `wasm-providers` feature flag.
    Provider {
        #[command(subcommand)]
        action: ProviderAction,
    },

    /// Monitor URLs for content changes (RSS for the entire web)
    Watch {
        #[command(subcommand)]
        action: WatchAction,
    },

    /// Manage locally-built inference model binaries (`FluidAudio`, `Whisper`, …)
    ///
    /// Clones, builds, and symlinks model binaries into a persistent location so
    /// they survive reboots. Install location: `~/.local/share/nab/models/`
    /// Binary symlinks: `~/.local/share/nab/bin/`
    Models {
        #[command(subcommand)]
        action: ModelsAction,
    },

    /// Run post-install migrations and print what's new
    ///
    /// Compares the version stamp at `~/.nab/version.stamp` to the running
    /// binary and applies any pending data migrations.  Also hints at installed
    /// models that have newer versions available.
    Upgrade {
        /// Show what would happen without making any changes
        #[arg(long)]
        dry_run: bool,

        /// Suppress informational output
        #[arg(short, long)]
        quiet: bool,
    },

    /// LinkedIn-specific tooling. Currently: `nab linkedin export`
    /// initiates and downloads the official LinkedIn data archive
    /// (Settings → Data Privacy → Get a copy of your data).
    #[allow(clippy::doc_markdown)]
    Linkedin {
        #[command(subcommand)]
        action: LinkedinAction,
    },

    /// MCP server management (serve, install)
    ///
    /// `nab mcp` starts the MCP server on stdio (same as `nab-mcp`).
    /// `nab mcp install` auto-configures your AI client to use nab.
    Mcp {
        #[command(subcommand)]
        action: Option<McpAction>,

        /// Bind address for Streamable HTTP transport (e.g. "127.0.0.1:8765").
        /// Omit to run in stdio mode (default).
        #[arg(long, value_name = "HOST:PORT")]
        http: Option<String>,

        /// Allowed CORS origin for HTTP mode.
        #[arg(long, value_name = "ORIGIN")]
        http_allow_origin: Option<String>,
    },

    /// Complete a web task (experimental API-first web-task engine).
    ///
    /// `nab task "<goal>" <url>` fetches the seed URL through the moat
    /// (browser cookies, fingerprint), YARA-screens it, and returns the
    /// shaped markdown. Slice 1 implements rung 0 (fetch); build with
    /// `--features task`.
    #[cfg(feature = "task")]
    Task {
        /// Natural-language goal for the task.
        goal: String,
        /// Seed URL to start from.
        url: String,
        /// Execute one task action (JSON) instead of the seed fetch — the
        /// host-driven control turn. Currently supports rung-1 `api_call`, e.g.
        /// `--action '{"kind":"api_call","url":"https://api/x","method":"GET"}'`.
        #[arg(long)]
        action: Option<String>,
        /// Output format for the fetched content.
        #[arg(short, long, default_value = "full")]
        format: OutputFormat,
        /// Emit the full `TaskOutcome` as JSON instead of just the content.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
#[allow(clippy::doc_markdown)]
enum LinkedinAction {
    /// Request and download a LinkedIn data archive.
    ///
    /// LinkedIn lets every user request a ZIP of their own data
    /// (Settings → Data Privacy → "Get a copy of your data"). FAST archives
    /// (connections + account history) take ~10 minutes; FULL archives
    /// (posts, articles, messages, reactions) take up to 24 hours.
    ///
    ///   nab linkedin export --kind fast --wait
    ///   nab linkedin export --kind full           # request only, exit
    ///   nab linkedin export --poll-only --wait    # resume polling later
    Export {
        /// Browser to read cookies from (auto, brave, chrome, firefox, safari, edge).
        #[arg(short, long, default_value = "auto")]
        cookies: String,

        /// Archive kind: `fast` (~10 min, contacts/history) or `full` (~24 h, all content).
        #[arg(long, default_value = "full", value_parser = ["fast", "full"])]
        kind: String,

        /// Where to write the ZIP. Defaults to `~/Downloads/linkedin-export-<ts>.zip`.
        #[arg(short, long)]
        output: Option<PathBuf>,

        /// Block until the archive is ready and download it. Otherwise, just
        /// fire the request and exit.
        #[arg(long)]
        wait: bool,

        /// Skip the request POST. Useful when the request was fired earlier
        /// (web UI or prior `--no-wait` invocation) and you only want to poll.
        #[arg(long)]
        poll_only: bool,

        /// Initial poll interval in seconds (exponential backoff up to --poll-max).
        #[arg(long, default_value = "60")]
        poll_base: u64,

        /// Cap on the polling interval, in seconds.
        #[arg(long, default_value = "600")]
        poll_max: u64,

        /// Total wallclock cap in seconds. Default 26 h.
        #[arg(long, default_value = "93600")]
        max_wait: u64,

        /// Override the status-page URL (escape hatch when LinkedIn rotates the path).
        #[arg(long)]
        form_url: Option<String>,

        /// Override the JSON request URL (escape hatch when LinkedIn rotates
        /// the internal mysettings-api path).
        #[arg(long)]
        request_url: Option<String>,

        /// Override the JSON body (escape hatch when the field name rotates).
        /// Capture from Chrome DevTools → Network → click the "Get a copy of
        /// your data" button → Request Payload.
        #[arg(long)]
        body_override: Option<String>,
    },
}

#[derive(Subcommand)]
enum McpAction {
    /// Start the MCP server on stdio (default) or Streamable HTTP
    Serve {
        /// Bind address for Streamable HTTP transport (e.g. "127.0.0.1:8765").
        #[arg(long, value_name = "HOST:PORT")]
        http: Option<String>,

        /// Allowed CORS origin for HTTP mode.
        #[arg(long, value_name = "ORIGIN")]
        http_allow_origin: Option<String>,
    },

    /// Install nab as an MCP server in your AI client's config
    ///
    /// No JSON editing, no file-path hunting. Run this command and restart
    /// your client.
    ///
    ///   nab mcp install                        # Claude Desktop (default)
    ///   nab mcp install --client cursor         # Cursor
    ///   nab mcp install --client claude-code    # Claude Code
    ///   nab mcp install --client windsurf       # Windsurf
    ///   nab mcp install --dry-run               # show what would change
    ///
    /// `--client claude-code` also writes nab's skill to
    /// ~/.claude/skills/nab/SKILL.md (its own `skill:` line). An existing,
    /// different SKILL.md is left alone and the command exits with an error;
    /// `--force` replaces it. For the skill without an MCP entry, use the plugin
    /// that ships plugin/skills/nab.
    Install {
        /// MCP client to configure: claude-desktop, cursor, claude-code, windsurf
        #[arg(long, default_value = "claude-desktop")]
        client: String,

        /// Overwrite the existing nab entry, and for claude-code a differing skill file (never a symlink)
        #[arg(long)]
        force: bool,

        /// Print the planned change without writing the file
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Subcommand)]
enum CookiesAction {
    /// Export cookies for a domain (Netscape by default; Playwright `storage_state` with --format)
    Export {
        /// Domain to export cookies for (e.g., "github.com"). Bare domains also include www. variants.
        domain: String,

        /// Browser to export from (auto, brave, chrome, firefox, safari, edge)
        #[arg(short, long, default_value = "auto")]
        cookies: String,

        /// Output format: "netscape" (default) or "playwright" (CDP `storage_state` JSON)
        #[arg(long, default_value = "netscape")]
        format: String,

        /// Write to this path instead of stdout
        #[arg(short, long)]
        output: Option<std::path::PathBuf>,
    },
}

#[derive(Subcommand)]
enum RulesAction {
    /// Export all embedded default TOML rules to ~/.config/nab/sites/
    ///
    /// Existing files are skipped so user customisations are preserved.
    Export,

    /// List all active site rules and their sources
    ///
    /// Shows embedded rules, user overrides, and user-only rules in a table.
    /// Embedded rules appear first (in definition order); user-only rules
    /// follow alphabetically.
    List,
}

#[derive(Subcommand)]
enum ProviderAction {
    /// List all installed WASM providers
    List,

    /// Install a WASM provider from a local path or URL
    ///
    /// `src` may be:
    ///   - A local directory containing manifest.toml + provider.wasm
    ///   - A local .wasm file with a sidecar <name>.manifest.toml
    ///   - An HTTP/HTTPS URL pointing to a .wasm file
    Install {
        /// Local path (directory or .wasm file) or HTTP/HTTPS URL
        src: String,
    },

    /// Remove an installed WASM provider by name
    Remove {
        /// Provider name (as shown in `nab provider list`)
        name: String,
    },
}

#[derive(Subcommand)]
enum WatchAction {
    /// Add a new URL watch (does an initial fetch to seed the first snapshot)
    Add {
        /// URL to watch
        url: String,

        /// Polling interval: `30s`, `5m`, `1h`, `24h` (default: `1h`)
        #[arg(short, long)]
        interval: Option<String>,

        /// CSS selector — only the matched element is watched
        #[arg(short, long)]
        selector: Option<String>,

        /// Diff algorithm: `text` | `semantic` | `dom` (default: `text`)
        #[arg(long = "diff-kind", default_value = "text")]
        diff_kind: String,
    },

    /// List all active watches
    List {
        /// Output format: `table` | `json`
        #[arg(short, long, default_value = "table")]
        format: String,
    },

    /// Remove a watch by ID
    Remove {
        /// Watch ID (as shown in `nab watch list`)
        id: String,
    },

    /// Show snapshot history for a watch
    Logs {
        /// Watch ID
        id: String,
    },
}

#[derive(Subcommand)]
enum ModelsAction {
    /// Clone + build + symlink a model binary into a persistent location
    ///
    /// Supported: `fluidaudio` (macOS only). Phase 3: `whisper`, `sherpa-onnx`.
    Fetch {
        /// Model name: `fluidaudio`, `whisper`, `sherpa-onnx`
        name: String,
    },

    /// List all managed models with install status and version
    List,

    /// Pull latest changes and rebuild an installed model
    Update {
        /// Model name (must already be installed)
        name: String,
    },

    /// Verify every installed model binary runs without error
    Verify,
}

#[cfg(not(windows))]
#[tokio::main]
async fn main() -> Result<()> {
    run_cli().await
}

#[cfg(windows)]
fn main() -> Result<()> {
    const WINDOWS_CLI_STACK_SIZE: usize = 8 * 1024 * 1024;

    std::thread::Builder::new()
        .name("nab-cli".to_string())
        .stack_size(WINDOWS_CLI_STACK_SIZE)
        .spawn(|| {
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?
                .block_on(run_cli())
        })
        .map_err(|error| anyhow::anyhow!("Failed to start Nab CLI thread: {error}"))?
        .join()
        .map_err(|_| anyhow::anyhow!("Nab CLI thread panicked"))?
}

/// The CLI's maximum log level. It never reaches TRACE: chromiumoxide writes
/// every browser command, a login's credential included, at TRACE, and a
/// browser login refuses to run while that is on (MIK-11431). The test
/// `log_level_tests` holds this for every input.
fn cli_log_level(verbose: bool, quiet_context: bool) -> Level {
    if verbose {
        Level::DEBUG
    } else if quiet_context {
        Level::ERROR
    } else {
        Level::INFO
    }
}

/// The CLI's log filter for `level`. DEBUG and below apply to nab's own targets
/// only (`nab`, and by prefix `nab_core`, `nab_yara_engine` and `nab_mcp`);
/// every other target logs at INFO at most. A dependency's DEBUG output can
/// quote what it handles: the browser transport logs the raw websocket message
/// when one fails to parse (MIK-11431), and the HTML parser logs every tag of a
/// page with its attributes, a form's action and hidden fields included
/// (MIK-11395). The allow-list covers those two and the next one. A level below
/// INFO keeps its own, lower, setting for every target.
fn cli_env_filter(level: Level) -> tracing_subscriber::EnvFilter {
    let dependencies = level.min(Level::INFO);
    tracing_subscriber::EnvFilter::new(format!("{dependencies},nab={level}"))
}

/// The ids of the arguments the user set, on the command line or through an
/// environment variable (clap's value source); an argument left at its default
/// is not among them. `None` when the command was not run.
fn explicit_options(matches: Option<&clap::ArgMatches>) -> Vec<String> {
    use clap::parser::ValueSource;
    let Some(matches) = matches else {
        return Vec::new();
    };
    matches
        .ids()
        .filter(|id| {
            matches!(
                matches.value_source(id.as_str()),
                Some(ValueSource::CommandLine | ValueSource::EnvVariable)
            )
        })
        .map(|id| id.as_str().to_owned())
        .collect()
}

#[allow(clippy::too_many_lines)] // Main command dispatcher; splitting obscures exhaustive routing.
async fn run_cli() -> Result<()> {
    // The matches are kept (not just `Cli::parse()`): which options the user set
    // explicitly is read from their value source (MIK-11463).
    let matches = <Cli as clap::CommandFactory>::command().get_matches();
    let cli = <Cli as clap::FromArgMatches>::from_arg_matches(&matches)
        .unwrap_or_else(|error| error.exit());
    // First, before any page text can be handled: a panic prints a fixed line
    // and its message only with `--verbose` (MIK-11395 SNK.3).
    cmd::panic_hook::install(if cli.verbose {
        cmd::panic_hook::PanicText::Shown
    } else {
        cmd::panic_hook::PanicText::HiddenWithHint
    });
    cmd::panic_hook::plant_for_tests();
    let _heartbeat = nab::telemetry::maybe_send();

    // Initialize logging. `nab context` defaults to ERROR-only for clean
    // stdout piping; other commands use INFO. `--verbose` (the global flag,
    // which `nab context` shares) turns on DEBUG for every command.
    let is_context = matches!(&cli.command, Commands::Context { .. });
    let log_level = cli_log_level(cli.verbose, is_context);

    FmtSubscriber::builder()
        .with_env_filter(cli_env_filter(log_level))
        .with_target(false)
        .with_writer(std::io::stderr)
        // The builder defaults this on: tracing would then `eprintln!` its own
        // write error, which panics when stderr is the thing that failed.
        .log_internal_errors(false)
        .compact()
        .init();

    // Run silent migration check on every invocation except `nab upgrade`
    // (which manages the stamp itself via cmd_upgrade).
    if !matches!(&cli.command, Commands::Upgrade { .. })
        && let Err(e) = cmd::check_upgrade()
    {
        // Non-fatal: a broken stamp file must never prevent normal use.
        tracing::debug!("upgrade check failed (non-fatal): {e:#}");
    }

    let result: Result<()> = async {
        match cli.command {
            Commands::Fetch {
                url,
                headers,
                body,
                format,
                output,
                cookies,
                use_1password,
                raw_html,
                links,
                max_body,
                readability,
                max_output_tokens,
                focus,
                add_headers,
                auto_referer,
                warmup_url,
                method,
                data,
                capture_cookies,
                no_redirect,
                no_spa,
                remote_fallback,
                no_fallback,
                render,
                render_dom,
                interactive,
                browser_cdp_url,
                browser_headers_env,
                browser_wait_ms,
                batch,
                pages,
                parallel,
                proxy,
                tor,
                stealth,
                diff,
                no_save,
                pictures,
                no_ocr,
                no_transcribe,
                no_diarize,
                language,
                detect_labyrinth,
                waf_mode,
                allow_private_ips,
                allow_private_ip,
            } => {
                // Clap requires a URL unless --batch is given. A URL together
                // with --batch is ignored, as it always was, with a notice:
                // scripts had to pass one before this release.
                let url = match (url, &batch) {
                    (Some(_), Some(_)) => {
                        diag!("a URL with --batch is ignored; drop it");
                        String::new()
                    }
                    (Some(url), None) => url,
                    (None, _) => String::new(),
                };
                let ssrf_policy = nab::SsrfPolicy::from_env()
                    .with_allow_private(allow_private_ips)
                    .with_allowlist_entries(allow_private_ip.iter());
                let set_options = explicit_options(matches.subcommand_matches("fetch"));
                // A body with no explicit -X is a POST, as curl does; a typed
                // -X is kept as typed (MIK-11463 A1.9).
                let method_from_data =
                    data.is_some() && !set_options.iter().any(|id| id == "method");
                let method = if method_from_data {
                    "POST".to_owned()
                } else {
                    method
                };
                let cfg = cmd::FetchConfig {
                    url,
                    show_headers: headers,
                    show_body: body,
                    format,
                    output_file: output,
                    cookies,
                    use_1password,
                    raw_html,
                    links,
                    max_body,
                    max_output_tokens,
                    focus,
                    custom_headers: add_headers,
                    auto_referer,
                    warmup_url,
                    method,
                    data,
                    capture_cookies,
                    no_redirect,
                    render,
                    render_dom,
                    interactive,
                    browser_cdp_url,
                    browser_headers_env,
                    browser_wait_ms,
                    batch_file: batch,
                    pages,
                    parallel,
                    proxy,
                    tor,
                    stealth,
                    show_diff: diff,
                    no_save,
                    pictures,
                    no_ocr,
                    no_transcribe,
                    no_diarize,
                    language,
                    detect_labyrinth,
                    waf_mode: waf_mode.parse().unwrap_or_default(),
                    ssrf_policy,
                    html_options: nab::content::html::HtmlConversionOptions {
                        allow_spa_extraction: !no_spa,
                        allow_jina_fallback: remote_fallback && !no_fallback,
                        force_readability: readability,
                        // The page a diff stores is the same whatever the
                        // budget: the budget applies only when it is printed.
                        max_output_tokens: if diff { None } else { max_output_tokens },
                    },
                    set_options,
                    method_from_data,
                };
                cmd::cmd_fetch(&cfg).await?;
            }
            Commands::Browser {
                url,
                format,
                output,
                max_body,
                max_output_tokens,
                cdp_url,
                headers_env,
                wait_ms,
                readability,
                no_spa,
            } => {
                let cfg = cmd::BrowserConfig {
                    url,
                    format,
                    output_file: output,
                    max_body,
                    max_output_tokens,
                    focus: None,
                    cdp_url,
                    headers_env,
                    wait_ms,
                    html_options: nab::content::html::HtmlConversionOptions {
                        allow_spa_extraction: !no_spa,
                        allow_jina_fallback: false,
                        force_readability: readability,
                        max_output_tokens,
                    },
                    ssrf_policy: nab::SsrfPolicy::from_env(),
                    reject_challenge: false,
                    detect_labyrinth: false,
                    proxy_setting: cmd::proxy_setting(None, false, cmd::proxy_env_var()),
                    show_diff: false,
                    links: None,
                    cookie_source: nab::render_session::RenderCookies::BrowserDefault(Vec::new()),
                };
                cmd::cmd_browser(&cfg).await?;
            }
            Commands::Spa {
                url,
                cookies,
                html,
                console,
                wait,
                patterns,
                output,
                extract,
                summary,
                minify,
                max_array,
                max_depth,
                http1,
            } => {
                let cfg = cmd::SpaConfig {
                    url,
                    cookies,
                    show_html: html,
                    show_console: console,
                    wait_ms: wait,
                    endpoint_hints: patterns
                        .into_iter()
                        .flat_map(|value| {
                            value
                                .split(',')
                                .map(str::trim)
                                .filter(|part| !part.is_empty())
                                .map(ToOwned::to_owned)
                                .collect::<Vec<_>>()
                        })
                        .collect(),
                    output,
                    extract_path: extract,
                    summary,
                    minify,
                    max_array,
                    max_depth,
                    force_http1: http1,
                };
                cmd::cmd_spa(&cfg).await?;
            }
            Commands::Bench { urls, iterations } => {
                cmd::cmd_bench(&urls, iterations).await?;
            }
            Commands::Fingerprint { count } => {
                cmd::cmd_fingerprint(count);
            }
            Commands::Auth { url } => {
                cmd::cmd_auth(&url)?;
            }
            Commands::Validate => {
                cmd::cmd_validate().await?;
            }
            Commands::Doctor => {
                cmd::cmd_doctor()?;
            }
            Commands::Otp { domain } => {
                cmd::cmd_otp(&domain)?;
            }
            #[cfg(feature = "task")]
            Commands::Task {
                goal,
                url,
                action,
                format,
                json,
            } => {
                cmd::task::cmd_task(&goal, &url, action.as_deref(), format, json).await?;
            }
            Commands::Stream {
                source,
                id,
                output,
                quality,
                native,
                ffmpeg,
                info,
                list,
                cookies,
                duration,
                ffmpeg_opts,
                player,
            } => {
                let id = cmd::resolve_stream_id(&source, id)?;
                let cfg = cmd::StreamCmdConfig {
                    source,
                    id,
                    output,
                    quality,
                    force_native: native,
                    force_ffmpeg: ffmpeg,
                    info_only: info,
                    list_episodes: list,
                    cookies,
                    duration,
                    ffmpeg_opts,
                    player,
                };
                cmd::cmd_stream(&cfg).await?;
            }
            Commands::Analyze {
                video,
                audio_only,
                diarize,
                language,
                format,
                output,
                active_reading,
            } => {
                let cfg = cmd::AnalyzeConfig {
                    video,
                    audio_only,
                    diarize,
                    format,
                    output,
                    language,
                    active_reading,
                };
                cmd::cmd_analyze(&cfg).await?;
            }
            Commands::Annotate {
                video,
                output,
                subtitles,
                speaker_labels,
                analysis,
                style,
                hwaccel,
            } => {
                cmd::cmd_annotate(&cmd::AnnotateConfig {
                    video,
                    output,
                    subtitles,
                    speaker_labels,
                    analysis,
                    style,
                    hwaccel,
                })
                .await?;
            }
            Commands::Submit {
                url,
                fields,
                csrf_from,
                cookies,
                headers,
                format,
            } => {
                cmd::cmd_submit(&cmd::SubmitConfig {
                    url,
                    field_args: fields,
                    csrf_from,
                    show_headers: headers,
                    format,
                    cookies,
                })
                .await?;
            }
            Commands::Login {
                url,
                use_1password,
                cookies,
                format,
                #[cfg(feature = "browser")]
                browser,
            } => {
                cmd::cmd_login(&cmd::LoginConfig {
                    url,
                    use_1password,
                    cookies,
                    format,
                    #[cfg(feature = "browser")]
                    use_browser: browser,
                })
                .await?;
            }
            Commands::Context {
                urls,
                cookies,
                max_tokens,
            } => {
                cmd::cmd_context(&urls, &cookies, max_tokens).await?;
            }
            Commands::Cookies { action } => match action {
                CookiesAction::Export {
                    domain,
                    cookies,
                    format,
                    output,
                } => {
                    cmd::cmd_cookies_export(&domain, &cookies, &format, output.as_deref()).await?;
                }
            },
            Commands::Rules { action } => match action {
                RulesAction::Export => {
                    cmd::cmd_export_rules()?;
                }
                RulesAction::List => {
                    cmd::cmd_list_rules()?;
                }
            },
            Commands::Provider { action } => match action {
                ProviderAction::List => {
                    cmd::cmd_provider_list()?;
                }
                ProviderAction::Install { src } => {
                    cmd::cmd_provider_install(&src).await?;
                }
                ProviderAction::Remove { name } => {
                    cmd::cmd_provider_remove(&name)?;
                }
            },
            Commands::Watch { action } => match action {
                WatchAction::Add {
                    url,
                    interval,
                    selector,
                    diff_kind,
                } => {
                    cmd::cmd_watch_add(&cmd::WatchAddConfig {
                        url,
                        interval,
                        selector,
                        diff_kind: Some(diff_kind),
                    })
                    .await?;
                }
                WatchAction::List { format } => {
                    let fmt = if format.eq_ignore_ascii_case("json") {
                        cmd::WatchListFormat::Json
                    } else {
                        cmd::WatchListFormat::Table
                    };
                    cmd::cmd_watch_list(&cmd::WatchListConfig { format: fmt }).await?;
                }
                WatchAction::Remove { id } => {
                    cmd::cmd_watch_remove(&id).await?;
                }
                WatchAction::Logs { id } => {
                    cmd::cmd_watch_logs(&cmd::WatchLogsConfig { id }).await?;
                }
            },
            Commands::Models { action } => match action {
                ModelsAction::Fetch { name } => {
                    cmd::cmd_models_fetch(&name).await?;
                }
                ModelsAction::List => {
                    cmd::cmd_models_list().await?;
                }
                ModelsAction::Update { name } => {
                    cmd::cmd_models_update(&name).await?;
                }
                ModelsAction::Verify => {
                    cmd::cmd_models_verify().await?;
                }
            },
            Commands::Upgrade { dry_run, quiet } => {
                cmd::cmd_upgrade(&cmd::UpgradeConfig { dry_run, quiet })?;
            }
            Commands::Linkedin { action } => match action {
                LinkedinAction::Export {
                    cookies,
                    kind,
                    output,
                    wait,
                    poll_only,
                    poll_base,
                    poll_max,
                    max_wait,
                    form_url,
                    request_url,
                    body_override,
                } => {
                    let kind_arg = match kind.as_str() {
                        "fast" => cmd::ArchiveKindArg::Fast,
                        _ => cmd::ArchiveKindArg::Full,
                    };
                    cmd::cmd_linkedin_export(cmd::LinkedinExportConfig {
                        cookies,
                        kind: kind_arg,
                        output,
                        wait,
                        poll_only,
                        poll_base_secs: poll_base,
                        poll_max_secs: poll_max,
                        max_wait_secs: max_wait,
                        form_url,
                        request_url,
                        body_override,
                    })
                    .await?;
                }
            },
            Commands::Mcp {
                action,
                http,
                http_allow_origin,
            } => match action {
                Some(McpAction::Install {
                    client,
                    force,
                    dry_run,
                }) => {
                    cmd::cmd_mcp_install(&cmd::McpInstallConfig {
                        client,
                        force,
                        dry_run,
                    })?;
                }
                Some(McpAction::Serve {
                    http: sub_http,
                    http_allow_origin: sub_origin,
                }) => {
                    cmd::cmd_mcp_serve(&cmd::McpServeConfig {
                        http: sub_http,
                        http_allow_origin: sub_origin,
                    })?;
                }
                // `nab mcp` with no subcommand → serve (default behavior)
                None => {
                    cmd::cmd_mcp_serve(&cmd::McpServeConfig {
                        http,
                        http_allow_origin,
                    })?;
                }
            },
        }

        Ok(())
    }
    .await;

    // Output written with `out!`/`outln!` that failed was dropped, not fatal:
    // report it now that the command has done its work. The error that is left
    // is printed by `main`: shown with its URLs reduced and screened.
    settle(result, cmd::output::finish_stdout()).map_err(|e| cmd::cli_error::shown_cli_error(&e))
}

/// Combine the command's result with the recorded stdout failure. Only a closed
/// reader of our own output (`| head`, a player that was closed) ends the
/// command quietly. A recorded stdout failure is judged by its kind; a failure
/// a command returns is judged by the marker that
/// `cmd::output::ReaderWriter` sets on a `BrokenPipe` from such a sink. Any
/// other `BrokenPipe` (a socket) is an ordinary error, and so is any other
/// stdout failure; the command's own error wins over a stdout failure.
fn settle(result: Result<()>, stdout_failure: Option<std::io::Error>) -> Result<()> {
    match (result, stdout_failure) {
        (Ok(()), None) => Ok(()),
        (Ok(()), Some(error)) if error.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        (Ok(()), Some(error)) => {
            Err(anyhow::Error::new(error).context("Failed to write to stdout"))
        }
        (Err(err), Some(error)) if error.kind() != std::io::ErrorKind::BrokenPipe => {
            diag!("Failed to write to stdout: {error}");
            Err(err)
        }
        (Err(err), _) if cmd::output::is_closed_reader(&err) => Ok(()),
        (Err(err), _) => Err(err),
    }
}

/// MIK-11431: a browser login refuses to run while the CDP transport logs at
/// TRACE (chromiumoxide writes every command, credential included, there). The
/// CLI must never open that: whatever verbosity the user asks for, its level
/// stays below TRACE, so a new verbosity flag cannot open the leak unnoticed.
#[cfg(test)]
mod log_level_tests {
    use super::{cli_env_filter, cli_log_level};
    use tracing::Level;

    #[test]
    fn no_cli_verbosity_reaches_trace() {
        for verbose in [false, true] {
            for quiet_context in [false, true] {
                let level = cli_log_level(verbose, quiet_context);
                assert!(
                    level <= Level::DEBUG,
                    "verbose={verbose} quiet_context={quiet_context}: {level}"
                );
            }
        }
    }

    #[test]
    fn the_cli_levels_keep_their_meaning() {
        assert_eq!(cli_log_level(true, false), Level::DEBUG);
        assert_eq!(cli_log_level(false, true), Level::ERROR);
        assert_eq!(cli_log_level(false, false), Level::INFO);
    }

    /// Seat review: chromiumoxide logs the raw websocket message at DEBUG when
    /// one fails to parse, and the websocket layer logs frames at TRACE. The
    /// CLI's `--verbose` (DEBUG) must not enable them, or its own log would
    /// hold what a browser login sends and receives; other targets still log at
    /// DEBUG.
    #[test]
    fn the_cli_filter_keeps_the_payload_targets_quiet_even_at_debug() {
        let subscriber = tracing_subscriber::fmt()
            .with_env_filter(cli_env_filter(Level::DEBUG))
            .with_writer(std::io::sink)
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            assert!(
                !tracing::enabled!(target: "chromiumoxide::conn::raw_ws::parse_errors", Level::DEBUG)
            );
            assert!(!tracing::enabled!(target: "chromiumoxide::conn", Level::DEBUG));
            assert!(!tracing::enabled!(target: "tungstenite::protocol", Level::DEBUG));
            assert!(tracing::enabled!(target: "nab::fetch", Level::DEBUG));
        });
    }

    /// MIK-11395: with `--verbose` the debug level belongs to nab's own targets
    /// only; a parser, a selector engine or any other crate stays at INFO, so
    /// the log holds no markup a dependency traces.
    #[test]
    fn verbose_debug_applies_to_nab_targets_only() {
        let subscriber = tracing_subscriber::fmt()
            .with_env_filter(cli_env_filter(Level::DEBUG))
            .with_writer(std::io::sink)
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            // The target of `enabled!` must be a literal: one line per target.
            assert!(tracing::enabled!(target: "nab", Level::DEBUG));
            assert!(tracing::enabled!(target: "nab::login", Level::DEBUG));
            assert!(tracing::enabled!(target: "nab_core::scan", Level::DEBUG));
            assert!(tracing::enabled!(target: "nab_yara_engine", Level::DEBUG));
            assert!(tracing::enabled!(target: "nab_mcp", Level::DEBUG));
            assert!(!tracing::enabled!(target: "html5ever::tree_builder", Level::DEBUG));
            assert!(tracing::enabled!(target: "html5ever::tree_builder", Level::INFO));
            assert!(!tracing::enabled!(target: "selectors::matching", Level::DEBUG));
            assert!(tracing::enabled!(target: "selectors::matching", Level::INFO));
            assert!(!tracing::enabled!(target: "some_other_crate::module", Level::DEBUG));
            assert!(tracing::enabled!(target: "some_other_crate::module", Level::INFO));
        });
    }

    /// Without `--verbose` nothing changes: INFO everywhere, and the quiet
    /// level of `nab context` (ERROR) holds for every target.
    #[test]
    fn the_default_and_quiet_levels_hold_for_every_target() {
        for (level, own_info, other_info) in
            [(Level::INFO, true, true), (Level::ERROR, false, false)]
        {
            let subscriber = tracing_subscriber::fmt()
                .with_env_filter(cli_env_filter(level))
                .with_writer(std::io::sink)
                .finish();
            tracing::subscriber::with_default(subscriber, || {
                assert_eq!(
                    tracing::enabled!(target: "nab::fetch", Level::INFO),
                    own_info
                );
                assert_eq!(
                    tracing::enabled!(target: "html5ever", Level::INFO),
                    other_info
                );
                assert!(tracing::enabled!(target: "html5ever", Level::ERROR));
                assert!(!tracing::enabled!(target: "nab::fetch", Level::DEBUG));
            });
        }
    }
}

#[cfg(test)]
mod settle_tests {
    use super::settle;
    use std::io::{Error, ErrorKind};

    fn broken_pipe() -> Error {
        Error::from(ErrorKind::BrokenPipe)
    }

    fn disk_full() -> Error {
        Error::other("No space left on device")
    }

    #[test]
    fn a_closed_reader_is_a_quiet_success() {
        assert!(settle(Ok(()), Some(broken_pipe())).is_ok());
    }

    #[test]
    fn another_stdout_failure_is_an_error() {
        let err = settle(Ok(()), Some(disk_full())).expect_err("must fail");
        assert!(format!("{err:?}").contains("Failed to write to stdout"));
    }

    #[test]
    fn a_command_error_wins_over_a_stdout_failure() {
        let err = settle(
            Err(anyhow::anyhow!("the command failed")),
            Some(disk_full()),
        )
        .expect_err("must fail");
        assert!(err.to_string().contains("the command failed"));
    }

    /// A command's own `BrokenPipe` (a socket) is an error with a non-zero
    /// exit, whether or not stdout also failed; a stdout failure that is not a
    /// closed reader is still reported beside it.
    #[test]
    fn a_socket_broken_pipe_is_an_error() {
        let own = || anyhow::Error::new(broken_pipe()).context("sending the request");
        let err = settle(Err(own()), None).expect_err("a socket pipe must fail the command");
        assert!(err.to_string().contains("sending the request"), "{err:#}");
        let err = settle(Err(own()), Some(broken_pipe())).expect_err("must fail");
        assert!(err.to_string().contains("sending the request"), "{err:#}");
        assert!(settle(Err(own()), Some(disk_full())).is_err());
    }

    /// The marker the writer sets is what makes a closed reader quiet, for the
    /// blocking and the tokio writer alike.
    #[tokio::test]
    async fn a_write_a_closed_reader_refused_is_a_quiet_exit() {
        use crate::cmd::output::ReaderWriter;
        use tokio::io::AsyncWriteExt as _;

        struct Closed;
        impl std::io::Write for Closed {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(broken_pipe())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Err(broken_pipe())
            }
        }
        let blocking = std::io::Write::write_all(&mut ReaderWriter(Closed), b"x")
            .expect_err("a closed reader refuses the write");
        let blocking = anyhow::Error::new(blocking).context("writing the listing");
        assert!(settle(Err(blocking), None).is_ok());

        let (writer, reader) = tokio::io::duplex(8);
        drop(reader);
        let streamed = ReaderWriter(writer)
            .write_all(b"x")
            .await
            .expect_err("a closed reader refuses the write");
        let streamed = anyhow::Error::new(streamed).context("streaming");
        assert!(settle(Err(streamed), None).is_ok());
    }
}

/// clap's own check of the whole command definition. A conflict (two options
/// with one short name, a bad default) panics in a debug build the first time
/// the command line is built, so it must fail here, not in a user's shell.
#[cfg(test)]
mod definition_tests {
    use clap::CommandFactory as _;

    use super::Cli;

    #[test]
    fn the_whole_command_definition_passes_clap_self_check() {
        Cli::command().debug_assert();
    }
}
