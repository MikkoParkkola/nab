# Anti-Bot Strategy

Status: 2026-04-25 · production fetch ladder + three-track innovation roadmap.
Trigger: LinkedIn activity-feed dead-end (HTTP 999 + behavioural fingerprinting at the application layer).

## TL;DR

- **Production now**: Chrome-137 emulation in `impersonate_client.rs` (commit ca7616e). Voyager XHR scaffold in `src/site/linkedin/voyager.rs` (commit b302a64). Both ship today.
- **Production next**: a five-tier escalation ladder (HTTP → site-provider → embedded-blob → rquickjs → bundled-chromium). MIK-3060.
- **Innovation tracks**: F (data export) ships first. A (browser-fingerprint clone) ships second. C (MV3 extension piggyback) ships third. B (static GraphQL queryId extraction) is dead.

## Production fetch ladder (target: MIK-3060)

```
Tier 1.  HTTP fetch  — wreq Chrome-137 emulation (impersonate_client.rs)
Tier 2.  Site-provider extraction — linkedin/twitter/youtube/spotify/...
Tier 3.  Embedded-blob extractor — __NEXT_DATA__, __NUXT__, __INITIAL_STATE__, __PRELOADED_STATE__
Tier 4.  rquickjs JS engine — inline-script execution; today's `nab spa` engine
Tier 5.  chromiumoxide CDP — full Chrome; gated --features browser; opt-in via flag and site-rule
```

**Auto-elect to Tier 5** when ALL of the following heuristics match the Tier-1 response:

- Body < 5 KB of meaningful text (after stripping `<script>` and `<style>`).
- Hydration root is empty: `<div id="root"></div>`. `<div id="app"></div>`. `<noscript>` block says JS required.
- No embedded blob (`__NEXT_DATA__`, `__NUXT__`, `__INITIAL_STATE__`, `__PRELOADED_STATE__`).
- HTML contains `data-react-helmet`, `<script type="module">`, `data-sveltekit-` markers — strong SPA signal.

**Force Tier 5** via site rule (`engine = "browser"` in `linkedin.toml`). MIK-3061 adds the schema field.

## Shipped alongside the ladder: WAF challenges and bot traps

Two checks run on the ordinary `nab fetch` path, independent of the tiers above.

**WAF challenge handling, on by default.** Every HTML response is inspected for an AWS WAF, Cloudflare Turnstile, or DataDome challenge page (`src/waf/mod.rs:70-93`). On a hit, nab prints the vendor. In the default `auto` mode, a challenge page that extracts to almost nothing is rendered through the external CDP browser when `NAB_BROWSER_CDP_WS` (or `--browser-cdp-url`) is set and the request is one the render honours (not a proxy from a flag or `HTTP_PROXY`/`HTTPS_PROXY`/`ALL_PROXY`, `--tor`, any `--cookies` value but `auto`, browser cookies the fetch itself sent, `--headers`, custom headers or body, raw HTML, a binary `-o` file); otherwise nab stops with an error naming the challenge, the blocking option and the next step (set up a CDP endpoint and run the same command again, or run it again with `--cookies` from a browser). The markers are read from the page's markup (a script or iframe from `captcha-delivery.com`, Cloudflare's `_cf_chl_opt` / `orchestrate/chl_page` / `cf-chl-`), not from text that quotes them. A challenge marker on a page with real content keeps the normal result. Only AWS WAF has a replay solver, used by `--waf-mode replay`; Cloudflare and DataDome are detected only, and their replay path returns `NotImplemented` (`src/waf/mod.rs:127-133`). `--waf-mode browser` opens the system browser for a manual solve; `--waf-mode off` skips the check.

**Bot-trap scoring, opt-in.** `--detect-labyrinth` scores the body for Cloudflare AI Labyrinth-style traps: hidden-link density, topic drift between title and body, `noindex` on a heavy page, sentence-length variance, and link-graph fanout to auto-generated-looking targets (`src/detect/labyrinth.rs`). A page classified as a trap is not returned or saved; the fetch exits with `NabError::LabyrinthDetected`. Off by default because it costs a few milliseconds per fetch.

## Where nab runs JavaScript, and the fingerprint rule (MIK-6957)

nab's own HTTP transport runs no page JavaScript: the ordinary client (`src/cmd/fetch.rs:286`) fetches and parses, and TLS impersonation (`src/impersonate_client.rs`) applies only to the few HTTPS domains in `IMPERSONATION_DOMAINS` (`:102`) and, for `nab fetch --stealth`, to the hosts the operator lists in `NAB_STEALTH_ALLOWLIST` (see `docs/stealth-fetch.md`). nab as a whole does run page JavaScript, so "nab renders no JS" is not true and is not claimed. The live routes:

| Route | Trigger | What runs the JS | Identity it presents |
|-------|---------|------------------|----------------------|
| `nab browser` (`src/cmd/browser.rs`); `nab fetch --render` and its alias `--interactive` (`src/cmd/fetch.rs:261`) | the command or flag | A Chrome you point nab at over CDP (`src/render_session.rs`, loopback only) | That Chrome's own user agent and OS: nab sends no override (no `Network.setUserAgentOverride` or `Emulation.*` call in `src/`). The render guard does change what the page can see: it blocks WebSockets, bypasses service workers, and disables `window.open`, WebRTC and workers (`src/render_session.rs:205-221`, `RENDER_PAGE_LOCKDOWN` in `src/ssrf.rs`). |
| `nab fetch --render-dom`, and automatically an X Article URL (`src/cmd/fetch.rs:245-252`) | the flag, or the URL | The same render session, through `BrowserLogin`, in a build with `--features browser`; without it the call stops with a message before any request | Same as above |
| `nab spa` (`src/cmd/spa.rs:257`) and login form extraction (`src/js_engine.rs:304`) | the command, or a login | The embedded QuickJS engine, with `inject_minimal_dom` (`src/js_engine.rs:131`) | `window.navigator.userAgent` is `MicroFetch/1.0` (`src/js_engine.rs:202`): no OS or browser claimed |

Not a live route: `inject_full_dom` (`src/js_engine.rs:121`, feature `js-dom-full`, on by default) is meant for vendor WAF challenge scripts and claims macOS Chrome/131, but nothing in production calls it. `--waf-mode js` prints "js solver not yet wired in CLI" (`src/cmd/fetch.rs:475`); only tests call it.

### Why a claimed OS must match the machine that runs the JS

A page's JavaScript can read how the host's C maths library rounds, and the OSes differ. Scrapfly Engineering measured this in July 2026 on Chrome 150 over Linux (glibc), macOS 26 on Apple Silicon and Windows 11: "Your Browser Does Math Differently on Every OS, and Anti-Bot Systems Read the Bits", 12 July 2026, read from the Internet Archive copy [web.archive.org/web/20261114211029/https://scrapfly.dev/posts/browser-math-os-fingerprint/](https://web.archive.org/web/20261114211029/https://scrapfly.dev/posts/browser-math-os-fingerprint/). They report that `Math.tanh`, the CSS trigonometric functions and parts of Web Audio take their last bits from the host library; that Linux and macOS differ on about a quarter of `Math.tanh` inputs and Windows differs from both on a few percent; and so a single call can contradict a user agent that claims another OS. They date the `Math.tanh` change to Chrome 148 and say earlier versions do not leak it.

Which calls leak changes between Chrome versions, so this document keeps no per-function list: re-read the source and check the Chrome version before relying on one. nab has not verified these findings itself and has not measured QuickJS's own `Math.*`.

### Rule NAB-FP.2

No route may present a user agent or OS other than the one its engine really runs on. Banned outright:

1. Setting a user agent, platform or `userAgentData` on a CDP render: no `Network.setUserAgentOverride` and no `Emulation.*` identity call.
2. Giving QuickJS (`inject_minimal_dom`, `inject_full_dom`) a user agent that claims an OS or browser version it is not. `inject_minimal_dom` stays `MicroFetch/1.0`.

One exception, and only one: a change that claims another OS may ship if it carries evidence that the claimed OS's outputs are reproduced. The evidence is a measurement on the engine in question, compared with a genuine machine of the claimed OS, covering JavaScript maths, CSS trigonometry, Web Audio, canvas and WebGL, for each Chrome version the change targets. A change without that evidence in its description is rejected.

`inject_full_dom` is the code most likely to need the exception: its hard-coded macOS Chrome/131 identity would also have to follow the active `BrowserProfile`. Wiring it into a production path is a design decision this rule does not make.

A review of any change to a render session, `src/js_engine.rs` or `src/fingerprint/` checks the rule.

## Three-track innovation roadmap


### Track F — official data export (ships first; ~1 day)

LinkedIn Settings → Data Privacy → Get a copy of your data. Authoritative. ~24 h latency.

- New subcommand: `nab linkedin export`.
- Automates the request via the user's authenticated session (cookies path).
- Polls the export-ready endpoint. Downloads the ZIP. Ingests into the same `SiteContent` shape used elsewhere.
- Acceptable for monthly post-engagement tracking. Not acceptable for real-time feed scraping.
- Why first: zero anti-bot exposure, deterministic, no behavioural fingerprinting concerns.

### Track A — fingerprint clone from running real browser (ships second; ~3 days)

Detect the user's running Brave/Chrome via process list. Read its runtime fingerprint:

- UA, plugins, WebGL renderer, Canvas hash, Audio fingerprint.
- Screen geometry, timezone, Sec-CH-UA-* claims.

Two paths to read the fingerprint:

1. CDP read-only attach (when the user's browser has remote-debugging enabled).
2. Parse the browser's `Local State` and `Preferences` files on disk.

nab's HTTP fetcher then replays this exact fingerprint via wreq custom emulation. Indistinguishable from the real browser at the wire level. Limit: still HTTP-only; cannot fire JS-XHR-only endpoints. Combine with Track C for full coverage.

### Track C — MV3 browser extension piggyback (ships third; ~3 days)

User installs a small Manifest V3 extension. Extension exposes `localhost:NNNN` API. nab calls the localhost API. Extension fetches from inside the user's authenticated tab context. Response streams back to nab.

- Inherits the trusted profile's behavioural history. The user's browser does the work.
- Cross-browser: Chrome, Brave, Edge.
- One-time install, signed.
- Cleanest pure-architecture answer to behavioural fingerprinting. No external browser launched by nab.

## Killed track REVIVED — B (static GraphQL queryId extraction)

Original verdict (2026-04-25): killed because "chunks not reachable from SSR via BFS". That framing was wrong. **Re-tested 2026-04-26 and it works.**

The 14 `<script src="https://static.licdn.com/aero-v1/sc/h/...">` chunks loaded by `/in/{handle}/recent-activity/all/` are reachable via direct GET (no auth on the static CDN). Downloading them and grepping for `voyagerFeedDashProfileUpdates\.[a-f0-9]+` surfaces 5 queryId hashes today; all 5 hit the GraphQL endpoint with HTTP 200 and return the typed activity-feed response (300+ KB each).

Wired into `src/site/linkedin/voyager.rs` ahead of the historical REST fallbacks. End-to-end test confirmed: `nab fetch https://www.linkedin.com/in/mikko-parkkola/recent-activity/all/ --cookies brave` now returns the live activity feed as markdown — no browser, no DevTools capture.

When all 5 hashes start failing simultaneously (LinkedIn rotates queryIds every ~2-3 weeks), re-discover by repeating the chunk-grep procedure. A future iteration auto-discovers on demand and caches.

## Why behavioural fingerprinting beats feature spoofing

Fresh `--user-data-dir`. No scroll/click history. No warmup browsing. Unfamiliar TLS+JS combination. LinkedIn classifies the session as suspicious **at the application layer** (server-side risk score). Bypassing browser-level checks (webdriver flag, headless UA) is necessary but not sufficient. Tracks A and C address the application layer by either (1) cloning the trusted browser's wire-level fingerprint exactly, (2) running the fetch from inside the trusted browser itself.

## Cross-references

- MIK-3057: LinkedIn marketing tracking (downstream consumer).
- MIK-3058: nab fingerprint auto-maintenance.
- MIK-3059: LinkedIn activity-feed parser (Track F + Voyager scaffold satisfy this).
- MIK-3060: auto-SPA-escalation ladder (Tier 5 entry).
- MIK-3061: site-rules `engine` field schema.
- MIK-3068: cookies export `www.` host_key bug.
- MIK-3069: no-browser innovation research (parent of A/C/F).

## Build order

1. F — `nab linkedin export` subcommand. ✅ **Infrastructure shipped 2026-04-26**. CLI, csrf extraction, cookies resolution, JSON POST + GET via Chrome-137 impersonation, exponential-backoff polling state machine, ZIP download path, 12 unit tests. Endpoint pinned to `/mysettings-api/settingsApiDataExport/` (discovered 2026-04-25 by grepping the SPA bundle). The current default JSON body is rejected with HTTP 400; the field name has rotated. Pin via Chrome DevTools → `--body-override` flag. Block: live body capture; the rest of the pipeline is stable.
2. A — fingerprint-clone wired into `impersonate_client.rs`.
3. C — MV3 extension + localhost bridge.

## Rollback

Each track ships independently behind its own feature flag. Tier 5 stays gated behind `--features browser` so default builds remain ~20 MB. Reverting any single track does not affect the others.

---

v2026.04.25 · nab v0.10.1 · ladder target MIK-3060 · innovation parent MIK-3069
