# nab

[![CI](https://github.com/MikkoParkkola/nab/actions/workflows/ci.yml/badge.svg)](https://github.com/MikkoParkkola/nab/actions/workflows/ci.yml)
[![Crates.io](https://img.shields.io/crates/v/nab.svg)](https://crates.io/crates/nab)
[![Downloads](https://img.shields.io/crates/d/nab.svg)](https://crates.io/crates/nab)
[![docs.rs](https://img.shields.io/docsrs/nab)](https://docs.rs/nab)
[![Rust](https://img.shields.io/badge/Rust-1.95+-orange.svg?logo=rust)](https://www.rust-lang.org)
[![License: MIT + PolyForm NC](https://img.shields.io/badge/License-MIT%20%2B%20PolyForm%20NC-yellow.svg)](LICENSE.md)
[![MCP Protocol](https://img.shields.io/badge/MCP-2025--11--25-blueviolet.svg)](https://modelcontextprotocol.io) [![MCP 2026-07-28](https://img.shields.io/badge/MCP-2026--07--28-blue.svg)](https://modelcontextprotocol.io)
[![nab MCP server](https://glama.ai/mcp/servers/MikkoParkkola/nab/badges/score.svg)](https://glama.ai/mcp/servers/MikkoParkkola/nab)
[![Install in VS Code](https://img.shields.io/badge/VS_Code-Install_MCP-0078d4?logo=visualstudiocode)](https://insiders.vscode.dev/redirect/mcp/install?name=nab&config=%7B%22command%22%3A%22nab-mcp%22%7D)
[![Install in Cursor](https://img.shields.io/badge/Cursor-Install_MCP-black?logo=cursor)](cursor://anysphere.cursor-deeplink/mcp/install?name=nab&config=%7B%22command%22%3A%22nab-mcp%22%7D)

Give nab a URL and it gives back the content as structured text that an LLM can easily read: web pages, documents, feeds, pictures, audio and video, in few tokens, on your own machine. See the [vision](docs/vision.md).

MCP 2025-11-25 and 2026-07-28 (partial: a call that does not wait). Rust. macOS arm64 first, cross-platform.

![demo](demo.gif)

nab is a single Rust binary that does three things very well: it **fetches** any URL as clean markdown (with your real browser cookies and anti-bot evasion), it **analyzes** any audio or video file with on-device multilingual ASR and speaker diarization, and it **watches** any URL for changes and pushes notifications when content moves. Everything runs locally. There are no API keys to set up, and nab itself never calls an online model. The output is shaped for LLM context windows.

## Why nab

- **Token-lean by design.** nab returns only what an LLM actually needs — clean markdown, BM25-lite query-focused extraction, and structure-aware token budgets — cutting the token cost of web research instead of dumping raw HTML into your context window.
- **Multimodal, fully on-device.** Transcribe and diarize any audio or video (FluidAudio / Parakeet Ultra on the Apple Neural Engine — a 72-minute recording in 75 seconds, 25 EU languages, word-level timestamps, and Chinese, Japanese, Korean, Vietnamese and Arabic with Cohere Transcribe) and read the text in pictures via Apple Vision (6 languages, macOS only). On Apple silicon with macOS 27 and Apple Intelligence on, nab also says what a picture shows, with the model built into macOS. A link to a picture is read by itself, the pictures of a web page with `--pictures`; where a computer cannot do it, nab says why. No cloud, no API keys.
- **Authenticated reach.** Real browser cookies, 1Password auto-login with TOTP/MFA, fingerprint spoofing and WAF evasion — reach internal dashboards, SaaS apps, and paywalled research with the same command as a public URL.
- **Watch the web.** Subscribe to any URL via MCP resources — conditional GETs, change detection, adaptive backoff. RSS for the entire web.
- **Prompt-injection defense, on by default.** Hidden instructions addressed to your AI are surfaced to you, not silently executed by your model — see [Security](#security-prompt-injection-defense).

Everything is a single local Rust binary. No cloud backend, no online model, no API keys, output shaped for LLM context windows.

## Quick start

**Tell your AI assistant** (recommended):

> Read https://github.com/MikkoParkkola/nab and install nab as my web fetching and audio analysis MCP server

Your agent will install the binary, wire itself up, and start fetching. Works in Claude Code, Cursor, Windsurf, and any AI with terminal access.

**Or install and try manually:**

```bash
brew trust --tap MikkoParkkola/tap   # Homebrew 6.0+
brew install MikkoParkkola/tap/nab                            # install
nab fetch https://news.ycombinator.com                        # fetch as markdown
nab models fetch fluidaudio                                   # download ASR model
nab analyze interview.mp4 --diarize                           # transcribe + identify speakers
nab watch add https://status.openai.com --interval 5m         # subscribe to changes
```

## Features

| Command | What it does |
|---------|--------------|
| `nab fetch <url>` | Fetch any URL as clean markdown. Browser cookie injection (Brave / Chrome / Firefox / Safari), 1Password auto-login, fingerprint spoofing, fetch-time YARA-X redaction for prompt-injection/exfil signatures, site providers. MCP fetch also supports query-focused extraction, readability, and token budgets. |
| `nab browser <url>` | Explicit opt-in browser rendering for JS-heavy pages, driving a Chrome you run on this machine through its local DevTools Protocol WebSocket (`ws://127.0.0.1`, `[::1]` or `localhost`; remote endpoints are refused). Every TCP connection the page makes goes through a per-render nab proxy that applies the SSRF policy: to each plain-HTTP request, and to the host and port of each HTTPS tunnel (the traffic inside a tunnel is not inspected). No Chromium is bundled and default `nab fetch` never auto-launches a browser or remote provider. |
| `nab analyze <video\|audio>` | Transcribe and diarize. FluidAudio (Parakeet Ultra) on Apple Neural Engine, a 72-minute recording in 75 seconds, word-level timestamps, 25 EU languages, plus Chinese, Japanese, Korean, Vietnamese and Arabic with `--language`, optional active reading via MCP sampling. |
| `nab watch add <url>` | Monitor a URL and push notifications via subscribable MCP resources. RSS for the entire web. Conditional GETs, change detection, adaptive backoff. |
| `nab models fetch <name>` | Persistent install of inference model binaries. Supports `fluidaudio` (default on macOS Apple Silicon), `sherpa-onnx` (cross-platform Parakeet TDT, ~30× realtime CPU), and `whisper` (universal fallback, whisper-large-v3-turbo, 99 langs). |
| `nab-mcp` | MCP 2025-11-25 and 2026-07-28 server. stdio + Streamable HTTP. 12 tools, 4 prompts, 2+N resources, structured logging, sampling, roots, elicitation. |
| `nab::content::ocr` | Apple Vision OCR engine. 6 languages (English, French, Italian, German, Spanish, Portuguese). macOS only. |

## Security: prompt-injection defense

Web pages increasingly carry instructions written **for the AI, not for you** — concealed in HTML comments, `display:none` / `aria-hidden` text, `data-ai` / `data-mcp` / `data-agent` attribute payloads, or WebMCP manifests. Fetch such a page with a naive tool and those hidden instructions land straight in your model's context, where they can be acted on. This is the [prompt-injection-as-phishing](https://www.theregister.com/research/2026/05/29/chatgpt-prompt-injection-turns-web-pages-into-phishing-lures/5248137) class of attack.

nab treats every fetched page as hostile input and runs two local, non-networked guards **before any content reaches your agent** — on by default, no flag, no setup:

- **Secure Ingestion guard** — detects and strips machine-targeted markup that is invisible to humans (AI-addressed comments, hidden `display:none` / `aria-hidden` text, agent-only `data-*` payloads, WebMCP advertisements) and **reports** each detection at `Info` / `Warn` / `Block` severity, so you see what a page *tried* to tell your agent instead of it being silently executed.
- **YARA-X signature guard** — scans every returned body for prompt-injection, exfiltration, secret-leak, and obfuscation signatures, redacting matched sections by default. Set `NAB_YARA_ACTION=refuse` to block the fetch outright (or `NAB_YARA_BYPASS=1` as an audited emergency opt-out).

The net effect: hidden instructions become **visible to you, not executed by your model** — a strong reason to point your agent at `nab fetch` instead of a built-in web-fetch tool.

> **Licensing:** both guards are Enterprise Edition modules — **free for nonprofit and other permitted noncommercial use** under [PolyForm Noncommercial 1.0.0](LICENSE-EE.md) and the additional nonprofit permission in [COMMERCIAL.md](COMMERCIAL.md). Commercial use outside those permissions requires a commercial license (see the [License](#license) section).

## Installation

### Homebrew (macOS, recommended)

```bash
brew tap MikkoParkkola/tap
brew install nab
```

### Pre-built binary (no Rust toolchain required)

**Most users want this path** — these are ready-to-run binaries; nothing is compiled on your machine.

If you have `cargo-binstall`, it fetches the right pre-built binary automatically:

```bash
cargo binstall nab
```

Otherwise download directly from [GitHub Releases](https://github.com/MikkoParkkola/nab/releases/latest). Both the `nab` CLI and the `nab-mcp` server ship for every platform below, alongside `checksums-sha256.txt`:

| Platform | CLI binary | MCP server binary |
|----------|------------|-------------------|
| macOS Apple Silicon | `nab-aarch64-apple-darwin` | `nab-mcp-aarch64-apple-darwin` |
| macOS Intel | `nab-x86_64-apple-darwin` | `nab-mcp-x86_64-apple-darwin` |
| Linux x86_64 (glibc) | `nab-x86_64-unknown-linux-gnu` | `nab-mcp-x86_64-unknown-linux-gnu` |
| Linux x86_64 (static musl) | `nab-x86_64-unknown-linux-musl` | `nab-mcp-x86_64-unknown-linux-musl` |
| Linux ARM64 (glibc) | `nab-aarch64-unknown-linux-gnu` | `nab-mcp-aarch64-unknown-linux-gnu` |
| Linux ARM64 (static musl) | `nab-aarch64-unknown-linux-musl` | `nab-mcp-aarch64-unknown-linux-musl` |
| Windows x64 | `nab-x86_64-pc-windows-msvc.exe` | `nab-mcp-x86_64-pc-windows-msvc.exe` |

The Linux ARM64 (glibc) and both static musl builds have every default feature except the TLS browser-fingerprint profiles (`impersonate`), whose BoringSSL does not build there. Every other platform above has them.

**Verify a download.** Releases after v0.14.0 are signed. Put your download, `checksums-sha256.txt` and `nab-attestations.jsonl` from the same release in one folder, install the [GitHub CLI](https://cli.github.com/), and run this, with `vX.Y.Z` replaced by the version you meant to install and `FILE` by your download's exact name:

```bash
gh attestation verify checksums-sha256.txt --bundle nab-attestations.jsonl --repo MikkoParkkola/nab --signer-workflow MikkoParkkola/nab/.github/workflows/release.yml --source-ref refs/tags/vX.Y.Z
grep ' FILE$' checksums-sha256.txt | shasum -a 256 -c -
```

Both must succeed; the second prints `FILE: OK`. Otherwise do not run the file. On Windows, run the first command, then compare `Get-FileHash -Algorithm SHA256 FILE` with your file's line in `checksums-sha256.txt`.

The first command checks the downloaded bundle, so it does not need `api.github.com`. It does need the Sigstore trust root, which `gh` fetches from `tuf-repo-cdn.sigstore.dev`. On a machine that cannot reach that host, save the root once from one that can, with `gh attestation trusted-root > trusted_root.jsonl`, and add `--custom-trusted-root trusted_root.jsonl` to the first command. Save the root again if a later release stops verifying.

Then install it, for example on macOS Apple Silicon (substitute the filename for your platform):

```bash
grep ' nab-aarch64-apple-darwin$' checksums-sha256.txt | shasum -a 256 -c - &&
chmod +x nab-aarch64-apple-darwin &&
mv nab-aarch64-apple-darwin /usr/local/bin/nab &&
(xattr -d com.apple.quarantine /usr/local/bin/nab 2>/dev/null || true)
```

### From crates.io (compiles from source)

Builds nab locally — requires the Rust toolchain (1.95 or newer) and takes a few minutes:

```bash
cargo install nab
```

**Building from source in mainland China?** Cargo's default registry can be slow or blocked from there. A crates.io mirror you trust, set as a source replacement in `~/.cargo/config.toml` ([Cargo's guide](https://doc.rust-lang.org/cargo/reference/source-replacement.html)), may help. Whoever runs a mirror becomes a party you trust for the download, and we run none. We have not tried this from mainland China.

### From source

```bash
git clone https://github.com/MikkoParkkola/nab.git
cd nab
cargo install --path .
```

### Avoiding duplicate installs

If you install `nab` through more than one channel (for example a Homebrew tap
**and** `cargo install`), the copy that wins depends on `PATH` order. On many
setups `/opt/homebrew/bin` comes before `~/.cargo/bin`, so a Homebrew binary can
shadow a newer cargo-installed one — and `nab --version` then reports the older
version.

Run the built-in diagnostic to see every `nab` on your `PATH`, which one wins,
and their versions:

```bash
nab doctor
```

If the binary on your `PATH` is the stale one, its `doctor` may predate this
command; invoke the newer install by full path to diagnose, e.g.
`~/.cargo/bin/nab doctor`. To resolve, keep a single install channel
(`brew uninstall nab` or `cargo uninstall nab`), or reorder `PATH` so the
directory of the install you want comes first.

## MCP Configuration

MCP Registry name: `mcp-name: io.github.MikkoParkkola/nab`

Add to your MCP client config (Claude Desktop, Cursor, Windsurf, etc.):

```json
{
  "mcpServers": {
    "nab": {
      "command": "nab-mcp",
      "args": []
    }
  }
}
```

Or use the auto-installer:

```bash
nab mcp install                        # Claude Desktop (default)
nab mcp install --client claude-code   # Claude Code
nab mcp install --client cursor        # Cursor
nab mcp install --client windsurf      # Windsurf
nab mcp install --client codex         # OpenAI Codex CLI
nab mcp install --client vscode        # VS Code Copilot
nab mcp install --client zed           # Zed
nab mcp install --dry-run              # preview without writing
```

Also supported: `gemini`, `amazon-q`, `lm-studio`.

See [Tools](#tools) for the full tool list and [MCP integration](#mcp-integration) for capabilities and HTTP transport.

## Claude Code plugin

This repository includes a local Claude Code plugin in [plugin/](plugin/README.md). It bundles nab MCP auto-registration with the Claude Elite `research`, `url-insight`, `wayback`, `ia`, and `oreilly` skills.

```bash
claude --plugin-dir ./plugin
```

The plugin exposes the `/nab` workflow shape for `fetch`, authenticated Brave-cookie fetches, archive retrieval, and multi-source research. It keeps nab's auth-aware path front and center: `nab fetch --cookies brave <url>` for existing browser sessions and `nab fetch --1password <url>` for 1Password/TOTP flows.

## Usage

### Fetch

```bash
# Basic fetch — auto-detects browser, returns markdown
nab fetch https://example.com

# Use cookies from a specific browser
nab fetch https://github.com/notifications --cookies brave

# 1Password auto-login (TOTP/MFA supported)
nab fetch https://internal.company.com --1password

# `nab login` never leaves the site it began on: a redirect to another site,
# port or scheme ends it with an error naming the hop. The form login has one
# exception: plain HTTP on port 80 may move to HTTPS on port 443 of the same
# host (a browser login begins from an https URL). When a sign-on runs through
# another site, sign in with your own browser, then fetch the https page you
# want using that browser's cookies:
#   nab fetch --cookies brave https://example.com/the-page

# Google Workspace (Docs, Sheets, Slides) with comments
nab fetch --cookies brave "https://docs.google.com/document/d/DOCID/edit"

# Output JSON with confidence scores
nab fetch https://example.com --format json

# Read a list that is spread over pages, up to 10 of them, as one list
nab fetch https://books.toscrape.com --pages 10

# Read the pictures of a page too (macOS)
nab fetch https://en.wikipedia.org/wiki/Green_heron --pictures

# A video's transcript with the text it shows, such as slides (macOS)
nab fetch https://www.youtube.com/watch?v=VIDEO_ID --pictures

# Batch fetch with parallelism
nab fetch --batch urls.txt --parallel 8

# Explicit browser rendering for JS-heavy pages (a Chrome on this machine,
# started with --remote-debugging-port=9222)
NAB_BROWSER_CDP_WS='ws://127.0.0.1:9222/devtools/browser/<id>' nab browser https://example.com
nab fetch https://example.com --render --browser-cdp-url 'ws://127.0.0.1:9222/devtools/browser/<id>'
```

Common flags for `fetch`:

| Flag | Description |
|------|-------------|
| `--cookies <browser>` | `auto`, `brave`, `chrome`, `firefox`, `safari`, `none`. `edge` and `dia` are accepted but read Chrome's cookies |
| `--1password` / `--op` | Send the saved 1Password login as Basic auth to its own https origin, after the site's 401 Basic challenge; refused when it cannot be sent (`nab login` for form sites) |
| `--proxy <url>` | HTTP or SOCKS5 proxy |
| `--format <fmt>` | `full` (default), `compact`, `json` |
| `--raw-html` | Skip markdown conversion |
| `--readability` | Force readability extraction for generic HTML pages |
| `--max-output-tokens <n>` | Apply an output token envelope; returned markdown uses 80% for headroom |
| `--remote-fallback` | Opt in to remote thin-content recovery via `r.jina.ai`; avoid for internal, authenticated, or sensitive URLs |
| `--render` / `--interactive` | Opt in to configured CDP browser rendering for JS-heavy pages; requires `NAB_BROWSER_CDP_WS` or `--browser-cdp-url` |
| `--diff` | Show what changed since the last fetch |
| `--links` / `-l` | List the page's links, one per line as `[label](address)` (a link with no label prints as the bare address), instead of printing the page; with `-o FILE` or `--format json` the page is written, not the list. In a plain fetch a relative link shows the address it leads to, read from the page's address and its `<base href>` (applied even where a browser would refuse it under a Content-Security-Policy `base-uri`; the lookalike-domain warning judges both that base and the page's own address, so it may name a destination the browser does not use). On `--render`, `--render-dom` and an X Article a relative link is printed as the page wrote it; where it leads depends on the page's address, which the output names (nab does not know which base the browser used there) |
| `-X <method>` `-d <data>` | HTTP method + body |
| `-o <path>` | Write body to file |

MCP `fetch` additionally supports `focus`, `readability`, `max_tokens`, `pages`, and `session` parameters for query-focused extraction, readability extraction, structure-aware token budgets, lists spread over several pages, and persistent encrypted cookie sessions.

### Analyze

`nab analyze` transcribes audio and video files locally. The default backend on macOS arm64 is FluidAudio, which runs [Parakeet Ultra](https://huggingface.co/moondream/parakeet-ultra) on the Apple Neural Engine: Moondream's further training of NVIDIA's Parakeet TDT 0.6B v3, licensed CC-BY-4.0. With a FluidAudio too old for it, nab uses v3 and tells you how to update. Chinese, Japanese, Korean, Vietnamese and Arabic use [Cohere Transcribe 2.0 Nano](https://huggingface.co/FluidInference/cohere-transcribe-2.0-nano-coreml), licensed Apache-2.0.

```bash
# Install the ASR backend (one-time; clones FluidAudio and builds it, needs git and Swift)
nab models fetch fluidaudio

# Transcribe a video
nab analyze interview.mp4

# Add speaker diarization (PyAnnote community-1)
nab analyze interview.mp4 --diarize

# Give a language hint (BCP-47), for your own file or a media URL
nab analyze interview.mp4 --language fi
nab fetch https://example.com/podcast.mp3 --language fi

# Chinese, Japanese, Korean, Vietnamese and Arabic need the hint: they use a model
# of their own (macOS arm64), which nab downloads the first time (510 MB)
nab fetch https://example.com/podcast.mp3 --language ja

# Output JSON (the default), with word-level timestamps
nab analyze podcast.mp3 --format json
```

The MCP `analyze` tool also takes `language`, `active_reading` (uses MCP sampling to look up references mentioned in the audio) and `include_embeddings` (speaker embeddings for matching against hebb's voiceprint database).

Measured with a 72-minute English audiobook on a MacBook Pro M-series that was busy with other work:

| Metric | Value |
|--------|-------|
| Wall time, from file to transcript | 75.5 s |
| Realtime factor | 57x |
| FluidAudio mean confidence | 98.96 % |

| Backend | Platform | Languages | Diarization |
|---------|----------|-----------|-------------|
| `fluidaudio` (default on macOS arm64) | macOS arm64 | 25 EU languages, + zh, ja, ko, vi and ar with `--language` | PyAnnote community-1 |
| `sherpa-onnx` (build with `--features analyze-sherpa`) | Linux/x86, macOS, Windows | Parakeet ONNX, 25+ langs | sherpa-onnx pyannote-seg-3.0 |
| `whisper-rs` (build with `--features analyze-whisper`) | Universal fallback | whisper-large-v3-turbo, 99 langs | none |

### Watch

`nab watch` turns any URL into a subscribable resource. MCP clients receive `notifications/resources/updated` when the content changes.

```bash
nab watch add https://news.ycombinator.com --interval 10m
nab watch add https://example.com/pricing --interval 1h --selector "table.pricing"
nab watch list
nab watch logs <id>
nab watch remove <id>
```

Per-watch options:

| Flag | Default | Description |
|------|---------|-------------|
| `--interval <duration>` | 1h | Polling interval (`5m`, `1h`, `24h`) |
| `--selector <css>` | none | CSS selector to scope diff to one element |
| `--diff-kind <kind>` | `text` | `text`, `semantic`, `dom` (all three currently detect changes the same way) |

The poller uses conditional GETs (`If-None-Match`, `If-Modified-Since`), so 304 responses cost effectively nothing. Watches with five consecutive failures auto-mute. Adaptive backoff applies on 429 and 503.

### Models

```bash
nab models list                           # show installed model versions
nab models fetch fluidaudio               # clone FluidAudio and build it
nab models update fluidaudio              # check for upstream updates
nab models verify                         # check that every installed model is usable
```

`whisper` and `sherpa-onnx` are cross-platform fallbacks to the macOS-default `fluidaudio` backend. The standard builds leave them out; build with `--features analyze-whisper` or `--features analyze-sherpa` to use them.

## MCP integration

`nab-mcp` is a native Rust MCP server. It runs over stdio (default) or Streamable HTTP. It is not fully compliant with `2026-07-28`. A call that does not wait is served on that revision, including `fetch`, `fetch_batch`, `submit`, `auth_lookup`, `fingerprint`, `validate`, `benchmark`, `watch_create`, `watch_list`, and `watch_remove`. `login`, `analyze`, and `task` are served only when that call would not elicit or sample. A `2026-07-28` call that would elicit or sample returns a JSON-RPC error and does not wait. Sessions, elicitation, sampling, and tasks stay on `2025-11-25`. A `2026-07-28` request needs no `initialize` and no session id. On HTTP that call sends the matching `mcp-protocol-version` header. On stdio the success or the JSON-RPC error may be the first message. A crates.io build has no SDK patch, so that `nab-mcp` compiles without the 2026 hook and does not serve `2026-07-28`.

### Quick setup (recommended)

```bash
nab mcp install                        # Claude Desktop (default)
nab mcp install --client claude-code   # Claude Code
nab mcp install --client cursor        # Cursor
nab mcp install --client windsurf      # Windsurf
nab mcp install --client codex         # OpenAI Codex CLI
nab mcp install --client vscode        # VS Code Copilot
nab mcp install --client zed           # Zed
nab mcp install --dry-run              # preview what would change
```

Also supported: `gemini`, `amazon-q`, `lm-studio`. This auto-detects the `nab-mcp` binary path, backs up your existing config, and adds the `nab` entry. Restart your client after installing.

### Manual setup

Add to your MCP client configuration (`~/.claude.json` for Claude Code, or your client's equivalent):

```json
{
  "mcpServers": {
    "nab": {
      "command": "nab-mcp",
      "args": []
    }
  }
}
```

### HTTP transport

```bash
nab mcp serve --http 127.0.0.1:8765
# or directly:
nab-mcp --http 127.0.0.1:8765
```

Bind to localhost by default. Origin checks and `MCP-Protocol-Version` header validation are enforced per spec.

### MCP capabilities

| Capability | Status |
|-----------|--------|
| Tools | 12 tools with structured output schemas, annotations, validation errors |
| Prompts | 4 prompts (`fetch-and-extract`, `multi-page-research`, `authenticated-fetch`, `match-speakers-with-hebb`) |
| Resources | 2 static + N dynamic watch resources, all subscribable |
| Logging | `notifications/message` with RFC 5424 levels |
| Sampling | nab calls back to the host LLM for active reading, focus extraction, form auto-fill |
| Roots | `roots/list` queried for workspace-scoped saves |
| Elicitation | Form mode + URL mode for OAuth/SSO |
| Argument completion | `completion/complete` for tool args |
| Server icons | Light + dark SVG |
| Transports | stdio + Streamable HTTP (resumable, session-scoped) |

## Tools

`nab-mcp` exposes 12 MCP tools:

- `fetch` — Fetch a URL and convert it to clean markdown, with cookies, focus, token budget, and session
- `fetch_batch` — Fetch multiple URLs in parallel (HTTP/2 multiplexing, task-augmented async execution)
- `submit` — Submit a web form with CSRF handling and smart field extraction
- `login` — Auto-login to a website with a 1Password login (TOTP/MFA included) or a typed password entered on a one-shot local page. Returns the status, final URL and whether the `session` was saved; read the signed-in page with `fetch` and the same `session`
- `auth_lookup` — Look up 1Password credentials for a URL without exposing the password
- `fingerprint` — Generate realistic Chrome, Firefox, or Safari browser fingerprint profiles
- `validate` — Run the validation test suite against real websites (page fetch, compression, TLS) and check for the 1Password CLI
- `benchmark` — Time URL fetches over multiple iterations with min/avg/max stats
- `analyze` — Transcribe and diarize audio/video with multilingual ASR
- `watch_create` — Create a URL watch that emits MCP resource notifications when content changes
- `watch_list` — List active URL watches with their IDs, URLs, and polling status
- `watch_remove` — Remove a URL watch by ID

Builds compiled with the opt-in `task` Cargo feature also expose `task`, an experimental web-task entry that fetches and screens a seed URL and returns the API endpoints it discovers.

## Site providers

A request you shape yourself (`-X` other than GET, `--data` or `--add-header`) skips the providers below and the media transcription: that exact request is sent to the URL. An X Article keeps its own refusals of such options. `--raw-html` gives the page as sent; `--no-transcribe` skips the transcription only.

nab detects URLs for the platforms below, among others, and uses APIs or stable structured page data instead of broad HTML scraping.

| Provider | URL pattern | Method |
|----------|-------------|--------|
| Twitter / X | `x.com/*/status/*` | FxTwitter API |
| Reddit | `reddit.com/r/*/comments/*` | JSON API |
| Hacker News | `news.ycombinator.com/item?id=*` | Algolia API |
| GitHub | `github.com/*/*/issues/*`, `*/pull/*` | REST API |
| Google Workspace | Docs, Sheets, Slides | Export API + OOXML |
| YouTube | `youtube.com/watch?v=*`, `youtu.be/*` | oEmbed |
| Wikipedia | `*.wikipedia.org/wiki/*` | REST API (full article) |
| StackOverflow | `stackoverflow.com/questions/*` | API |
| Mastodon | `*/@*/<id>` on a built-in list of servers | REST API |
| LinkedIn | `linkedin.com/posts/*` | oEmbed |
| Instagram | `instagram.com/p/*`, `*/reel/*` | oEmbed |
| Substack | `*.substack.com/p/*`, `substack.com/*/p/*` | Article DOM (`.available-content`) |

If no provider matches, nab falls back to standard HTML fetch + markdown conversion.

**X Articles (experimental).** `nab fetch` and the MCP `fetch` tool (on a local stdio server) try to read an X Article (`x.com/i/article/<id>`) through your own logged-in browser, but nobody has yet checked this against a live logged-in session, so it may fail on a real article; please report what you see. To try it you need: a build with the `browser` feature, Chrome started with remote debugging on its default port 9222 (`NAB_BROWSER_CDP_PORT` changes the port), and an x.com login read from Chrome or Brave: `--cookies chrome` or `--cookies brave` on the command line, `"cookies": "chrome"` or `"cookies": "brave"` in the MCP tool call. If something is missing, the command fails with an error rather than printing an empty page.

## Architecture

nab is built around a small set of orthogonal subsystems: `cmd/` (CLI), `bin/mcp_server/` (MCP server), `content/` (HTML / PDF / OCR pipeline), `analyze/` (ASR + diarization), `watch/` (URL monitoring + subscriptions), `auth/` (cookies + 1Password + WebAuthn), `site/` (per-site providers), and the shared `AcceleratedClient` (HTTP/3 + connection pool + fingerprint store).

See:

- [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) — full module map and data flow
- [docs/sovereign-stack.md](docs/sovereign-stack.md) — how nab composes with hebb to form a local-first multimodal stack
- [docs/getting-started.md](docs/getting-started.md) — new user onboarding

### Design notes

The `docs/design/` directory tracks recent design proposals:

- [analyze-v2.md](docs/design/analyze-v2.md) — multilingual ASR and diarization
- [url-watch-resources.md](docs/design/url-watch-resources.md) — URL watch as MCP subscribable resources
- [active-reading.md](docs/design/active-reading.md) — active reading via MCP sampling
- [mcp-spec-closure.md](docs/design/mcp-spec-closure.md) — closing the last MCP 2025-11-25 spec gaps

## Companion tools

nab is half of a sovereign multimodal stack. The other half is [hebb](https://github.com/MikkoParkkola/hebb), a neuroscience-inspired memory MCP server. Composition examples:

- MCP `analyze` with `diarize` and `include_embeddings` → `hebb voice_match` → speakers labeled with names
- `nab fetch URL` → `hebb kv_set` → personal sovereign web memory
- `nab watch add URL` → `hebb kv_set` (on update) → time-series of changes to any web page

See [docs/sovereign-stack.md](docs/sovereign-stack.md) for the full composition story.

## Configuration

nab requires no configuration files. It uses smart defaults: auto-detected browser cookies, randomized fingerprints, and markdown output.

Persistent state lives in `~/.nab/`:

| Path | Purpose |
|------|---------|
| `~/.nab/snapshots/` | Page copies that `nab fetch --diff` compares with |
| `~/.nab/sessions/` | AES-256-GCM encrypted named-session jars (non-Windows) |
| `~/.nab/session-key` | Locally generated master key for session encryption (non-Windows) |
| `~/.local/share/nab/watches/` (macOS: `~/Library/Application Support/nab/watches/`) | URL watch state |
| `~/.local/share/nab/models/` (macOS: `~/Library/Application Support/nab/models/`) | Installed inference model binaries |
| `~/.nab/telemetry/` | Daily heartbeat stamp and this product's install id |
| `~/.revaluator/machine-id` | Random id shared by the products on this machine |

Optional plugin configuration at `~/.config/nab/plugins.toml`. See [docs/getting-started.md](docs/getting-started.md) for plugin examples.

### Environment variables

| Variable | Purpose |
|----------|---------|
| `HTTPS_PROXY` / `https_proxy` | HTTPS proxy URL |
| `HTTP_PROXY` / `http_proxy` | HTTP proxy URL |
| `ALL_PROXY` / `all_proxy` | Proxy for all protocols |
| `RUST_LOG` | Logging level (e.g., `nab=debug`) |
| `NAB_SSRF_ALLOW_PRIVATE` | Set to `1`/`true` to allow fetching private/internal addresses (RFC 1918, IPv6 ULA, CGN). Off by default. Loopback and cloud-metadata addresses stay blocked |
| `NAB_SSRF_ALLOWLIST` | Comma-separated CIDR/IP allowlist exempting only those private ranges (e.g. `10.252.0.0/16,192.168.1.5`). Empty by default; preferred over the blanket flag above |
| `NAB_KEYCHAIN_INTERACTION` | Set to `never` for background automation: macOS Keychain reads cannot open UI, and prompt-capable Python cookie fallback is disabled |
| `NAB_NO_TELEMETRY` | Set to anything other than `0` or `false` to skip the daily heartbeat. `NO_TELEMETRY` and `DO_NOT_TRACK` do the same |
| `NAB_TELEMETRY_ENDPOINT` | Replace the heartbeat URL. An empty value leaves the default |
| `PUSHOVER_USER` / `PUSHOVER_TOKEN` | Pushover notifications for MFA (library `MfaHandler` only, not used by the `nab` commands) |
| `TELEGRAM_BOT_TOKEN` / `TELEGRAM_CHAT_ID` | Telegram notifications for MFA (library `MfaHandler` only, not used by the `nab` commands) |

## Library usage

```rust
use nab::AcceleratedClient;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let client = AcceleratedClient::new()?;
    let html = client.fetch_text("https://example.com").await?;
    println!("Fetched {} bytes", html.len());
    Ok(())
}
```

## Requirements

- **Rust 1.95+** for building from source
- **ffmpeg** for `analyze` and `stream` commands: `brew install ffmpeg`
- **1Password CLI** (optional, for credential integration): see [1Password docs](https://developer.1password.com/docs/cli/get-started/)

## Contributing

Please write issues in English; machine translation is fine.

See [CONTRIBUTING.md](CONTRIBUTING.md) for development setup, code style guidelines, testing instructions, and pull request process. Outside contributors are listed in [CONTRIBUTORS.md](CONTRIBUTORS.md).

## Responsible use

This tool includes browser cookie extraction and fingerprint spoofing capabilities. They are intended for legitimate use cases — accessing your own authenticated content, automated testing, sites where you have authorization. Use responsibly.

## Troubleshooting

**MCP server not connecting?** Run `nab-mcp` directly in your terminal to see errors. Verify the binary exists with `which nab-mcp`. If installed via `cargo install nab`, both `nab` and `nab-mcp` should be on your `$PATH`.

**Cookie extraction failing?** Grant Full Disk Access to your terminal in **System Settings > Privacy & Security > Full Disk Access** (macOS). Browser cookies are stored in protected directories. Use `--cookies brave` to target a specific browser. Background tools that must never show a Keychain authorization dialog can run `NAB_KEYCHAIN_INTERACTION=never nab ...`. Plaintext cookies and credentials that macOS can provide silently still work; credentials that require approval are unavailable, and Nab fails closed instead of invoking a prompt-capable fallback.

**ASR model not found?** Run `nab models fetch fluidaudio` to install it. On macOS the model directory is `~/Library/Application Support/nab/models/`. Use `nab models list` to see what's installed.

**Fetch returning HTML instead of markdown?** Some sites block automated access. Try `nab fetch URL --cookies brave` to use your browser session, or `nab fetch URL --1password` for sites that need login.

**Fetch returning thin content from a JavaScript app?** Default `nab fetch` stays local-first and HTTP-only. For pages that need DOM execution, start Chrome on this machine with `--remote-debugging-port`, point `NAB_BROWSER_CDP_WS` or `--browser-cdp-url` at its loopback `ws://` endpoint, then run `nab browser URL` or `nab fetch URL --render`. Remote CDP endpoints are refused: nab routes the page's traffic through a local SSRF-checking proxy, which a browser on another host could not use. The default browser context's cookies for the target host are copied into the render. Library renders (`BrowserLogin::render_markdown`, `render_with_cookies`) use the same CDP render path as `nab browser`, through a second local CDP connection to the same Chrome.

What the proxy cannot carry: UDP. nab removes WebRTC from the rendered page, but QUIC traffic is outside the proxy, and nab attaches to your Chrome rather than launching it, so it cannot set Chrome's flags. To close that gap, start the Chrome nab attaches to with `--force-webrtc-ip-handling-policy=disable_non_proxied_udp` (WebRTC then sends no UDP that bypasses the proxy) and `--disable-quic`.

**YARA-X guard redacted a fetch?** `nab fetch` and MCP `fetch` scan returned bodies by default before saving or returning content. `NAB_YARA_ACTION=refuse` blocks instead of redacting. `NAB_YARA_BYPASS=1` is an audited emergency opt-out.

**"too many open files" on watch?** Increase your ulimit: `ulimit -n 4096`. The default macOS limit (256) is too low for many concurrent watches.

## Ecosystem

nab is part of a suite of MCP tools:

| Tool | Description |
|------|-------------|
| [mcp-gateway](https://github.com/MikkoParkkola/mcp-gateway) | Universal MCP gateway — compact 12-15 tool surface replaces 100+ registrations |
| [trvl](https://github.com/MikkoParkkola/trvl) | AI travel agent — 36 MCP tools for flights, hotels, ground transport |
| **[nab](https://github.com/MikkoParkkola/nab)** | **Web content extraction — fetch any URL with cookies + anti-bot bypass** |
| [axterminator](https://github.com/MikkoParkkola/axterminator) | macOS GUI automation — 34 MCP tools via Accessibility API |

## License

nab is **dual-licensed** as of v0.9.0:

| Scope | License | File |
|-------|---------|------|
| Core fetch / analyze / watch / MCP server / public web fetching | MIT | [LICENSE](LICENSE) |
| Designated Enterprise Edition modules (authenticated reach + anti-bot) | PolyForm Noncommercial 1.0.0 | [LICENSE-EE.md](LICENSE-EE.md) |

EE-designated paths (every file carries `// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0`):

- `src/auth/` — 1Password, WebAuthn, and browser-cookie injection (premium authenticated reach)
- `src/fingerprint/` — browser fingerprint spoofing (anti-bot evasion)
- `src/waf/` — WAF challenge handling
- `src/site/` — per-site provider integrations (proprietary domain knowledge)
- `src/security/` — Secure Ingestion guard for stripping machine-targeted HTML directives and hidden metadata
- `crates/nab-yara-engine/` — fetch-time YARA-X signature guard for prompt injection, exfiltration, secrets, and obfuscation

**What this means in practice**:
- The MIT core is free for commercial and noncommercial use under MIT. EE modules remain free for nonprofit and other permitted noncommercial/public-benefit uses; sponsorship is optional.
- Commercial use of EE modules outside those free-use permissions requires a separate commercial license for **one organization and one named Mikko Parkkola product** (`nab`), not each customer application or repository.
- [GitHub Sponsors](https://github.com/sponsors/MikkoParkkola?metadata_project=nab): **USD 100/month** for a small business with up to five people in the whole organization, counting working owners, employees, and regular contractors; **USD 500/month** without a headcount limit. Separate direct-invoice offers are **EUR 100/month** and **EUR 500/month**, not currency conversions.
- Both commercial tiers include internal use of the same published features with no per-tool, server, agent, or call charges. Support, SLA, unpublished repository access, resale, and third-party hosting rights are not included.
- Optional support: **Coffee USD 5 one-time**, **Supporter USD 5/month**, or **Sustainer USD 25/month**. These support tiers do not purchase commercial rights.
- Read [COMMERCIAL.md](COMMERCIAL.md) for the complete licensing, eligibility, registration, free-use, and custom-payment rules, or email **mikko.parkkola@iki.fi** for direct invoicing and custom terms.
- All releases prior to v0.9.0 remain entirely MIT and stay MIT forever.
