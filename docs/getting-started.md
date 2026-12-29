# Getting started with nab

This guide takes you from zero to a working nab install in five minutes, then walks through the four main commands (`fetch`, `analyze`, `watch`, `nab-mcp`) with real examples.

## Install

Pick one of the following.

### Homebrew (macOS, recommended)

```bash
brew tap MikkoParkkola/tap
brew install nab
```

### crates.io

```bash
cargo install nab
```

Requires Rust 1.95 or newer. Install Rust via [rustup.rs](https://rustup.rs/) if you don't already have it.

### Pre-built binary

```bash
cargo binstall nab
```

Or grab the binary for your platform from [GitHub Releases](https://github.com/MikkoParkkola/nab/releases).

### From source

```bash
git clone https://github.com/MikkoParkkola/nab.git
cd nab
cargo install --path .
```

### Verify the install

```bash
nab --version
```

You should see `nab` followed by its version number.

## First fetch

The simplest possible nab invocation:

```bash
nab fetch https://example.com
```

You will see clean markdown on stdout. No JavaScript was rendered, no headless browser was launched, and no API key was needed. nab requested the page over HTTP, parsed the HTML, removed boilerplate, and converted the body to markdown.

### Fetch with browser cookies

By default, `nab fetch` auto-detects your default browser and uses its session cookies for the request. If you are logged in to GitHub in Brave, this works:

```bash
nab fetch https://github.com/notifications --cookies brave
```

You stay logged in. nab does not run a browser — it reads the cookie store, inserts the cookies into its own request, and pulls the page. Supported browsers: `brave`, `chrome`, `firefox`, `safari`. The names `edge` and `dia` are accepted but read Chrome's cookies.

**Where a browser cookie goes.** A cookie is sent only where the browser would send it: a Secure cookie over https only, a host-only cookie to its own host, a cookie with a path under that path, an expired cookie nowhere. `nab fetch`, `nab spa`, `nab context` and the MCP `fetch` tool judge each cookie again at every redirect hop of their checked HTTP request path, and drop all of them for good once a redirect leaves the page's origin (scheme, host and port). The rule-based site readers (Reddit, X, Mastodon and the like) are not on that path: see the last item. The scope rules for Firefox and Safari (the Python route) are not tested in CI. Where the rules are looser, nab says so:

- `nab stream` (native HLS) sends the cookie only to the manifest's own host and port. A hop that changes host or port loses it, a hop from https to http is refused, and the one scheme change that keeps it is http to https on the same host and port. The JavaScript fetch bridge sends it only to the page's own origin. Neither judges the path inside that origin.
- An MCP session seeded with browser cookies stores each one for the whole host (path `/`) and for the life of the session, and marks it Secure when the page it was seeded from is https; the session's jar then judges each request and hop by host and Secure flag. MCP tasks judge the first URL only.
- With `--cookies auto`, when the default browser's profile gets a challenge, nab tries the other browser profiles that hold cookies for the site. It reads each profile twice: the first read decides whether the profile is tried, the second decides which cookies the request sends. If the profile changes in between, the request carries what the second read found (nothing, if that read failed), and the retry line still names the profile. A `Cookie` header you type yourself replaces the browser's cookies and turns this retry off.
- A client the library builds from your own `reqwest` clients (`AcceleratedClient::from_clients`) picks the cookies once for the first URL and sends that header on redirects to the same origin only; the path is not judged again, and a redirect to another origin is not followed. A client built from a single client (`from_client`) refuses checked requests. The render guard's cookie list is a separate read of the profile.
- The rule-based site readers receive the cookie header selected for the page's address and send it on each request they make to an address on the same registered domain, https only when the page was https (on nab's own commands and MCP tools, a header selected for an https page does not go out over plain http). Path and host-only rules are not checked again there. Only the first request's destination is fixed by the rule file (built in, or yours under `~/.config/nab/sites`); a redirect may name another one, and the cookies follow it only while the scheme, host and port stay the same. Some built-in rules read one subdomain and call another (`m.instagram.com` to `www.instagram.com`), and the cookies go there too: it is the same site. A library caller that hands the rule readers its own HTTP client, one with no no-redirect twin, is not covered: its redirects are not stopped at the origin. Stated limit, as for the other library-only paths above. (MIK-11441 SCOPE.15.)

### Fetch with a saved 1Password login

If you have the 1Password CLI installed and unlocked:

```bash
nab fetch https://internal.company.com --1password
```

nab looks for a login saved for exactly this https origin (scheme, host and port of its primary URL, not a parent domain). The first request goes out without it. Only if the site itself answers 401 and asks for Basic authorization does nab send the login, to this origin only. Before any request to the site the command refuses, naming the reason, when: the URL is not https or carries user info; a proxy, Tor or a proxy variable is in force; `--batch`, `--render`, `--render-dom`, `--interactive` or `--warmup-url` is used, or the URL is an X Article; the method is not GET (in capitals); you typed an `Authorization` or `Host` header; 1Password is not available or not signed in; no matching login was found (a failed 1Password call reads the same, nab cannot tell them apart); more than one login matches; or the login's username or password is missing or not usable (empty, a control character, or a colon in the username). Limits of this version: a login whose matching URL is not its primary one is refused; the item's category is not checked; an item that cannot be read is not counted, so it does not make a second match. To log in through a form, use `nab login URL`.

### Query-focused extraction

Use the MCP `fetch` tool with `focus` and `max_tokens` to get only the parts of the page relevant to your question:

```json
{
  "url": "https://docs.anthropic.com/en/api/messages",
  "focus": "what does the streaming response look like",
  "max_tokens": 2000
}
```

nab applies BM25-lite scoring to the extracted markdown, keeps the top sections, and respects a strict token budget that never splits mid-block (headings, code blocks, tables stay intact).

### Output formats

```bash
nab fetch https://example.com                  # markdown (default)
nab fetch https://example.com --format json    # JSON with confidence scores
nab fetch https://example.com --format compact # one-line summary
nab fetch https://example.com --raw-html       # bypass markdown conversion
```

## First analyze

`nab analyze` transcribes audio and video. It runs locally on your machine and never calls an online model.

### Install the model

The default backend on macOS arm64 is FluidAudio (Parakeet Ultra). Download it once:

```bash
nab models fetch fluidaudio
```

This clones FluidAudio into `~/Library/Application Support/nab/models/` and builds it, so it needs `git` and Apple's Swift tools. You only need to do this once.

### Transcribe

```bash
nab analyze interview.mp4
```

Output is a transcript with segment timestamps. On a 2-hour English audio file, this typically completes in about a minute on Apple Silicon.

### Add diarization

```bash
nab analyze interview.mp4 --diarize
```

Each segment now has a `speaker` field (`SPEAKER_00`, `SPEAKER_01`, ...). Diarization uses the FluidAudio offline VBx clustering with PyAnnote community-1 weights.

### Word-level timestamps

```bash
nab analyze talk.mp4 --format json
```

In the JSON output, each segment contains a `words` array with one entry per word, including start, end, and confidence.

### Give a language hint

```bash
nab fetch https://example.com/finnish_podcast.mp3 --language fi
```

`--language` takes a BCP-47 code as a hint when `nab fetch` transcribes a media URL. `nab analyze` has no such flag; the MCP `analyze` tool takes `language`.

### Active reading

Active reading works only through the MCP `analyze` tool, with `active_reading: true`, in a client that supports MCP sampling, so that nab can call back to the host LLM. On the command line, `--active-reading` only prints a notice. nab sends transcript chunks to the LLM via `sampling/createMessage`, asks it to identify references (papers, people, claims), looks up each reference via `nab fetch`, and inlines the result as a footnote in the transcript.

The transcript stops being a wall of text and starts being annotated with citations.

### Output JSON

```bash
nab analyze podcast.mp3 --format json > transcript.json
```

## First watch

`nab watch` is RSS for the entire web. Add a URL, set an interval, and nab will check it on schedule and notify you when it changes.

```bash
nab watch add https://news.ycombinator.com --interval 10m
```

You will see a watch ID. List your watches:

```bash
nab watch list
```

Inspect a watch's recent check log:

```bash
nab watch logs <id>
```

Remove a watch:

```bash
nab watch remove <id>
```

### Selectors

For pages with a lot of noise, scope the watch to a CSS selector:

```bash
nab watch add https://example.com/pricing \
  --interval 1h \
  --selector "table.pricing"
```

The watch then fires only when that element changes, not when an unrelated banner updates. If the selector matches nothing, nab compares the whole page.

### How it works

The watch poller iterates all watches every minute and fetches the ones whose interval has elapsed. It uses conditional GETs (`If-None-Match` and `If-Modified-Since`), so 304 responses cost effectively nothing — they don't even count as a check.

When a watch fires, the change is delivered two ways:

1. **Watch log** on disk (visible via `nab watch logs <id>`)
2. **MCP notification** if the watch was created from inside an MCP client — the client receives `notifications/resources/updated` for the `nab://watch/<id>` resource and reads the diff via `resources/read`

## MCP integration

`nab-mcp` is a Model Context Protocol server. It exposes everything nab can do as MCP tools, prompts, and resources.

### Claude Code

Add to `~/.claude.json`:

```json
{
  "mcpServers": {
    "nab": {
      "command": "nab-mcp"
    }
  }
}
```

Restart Claude Code. You should see nab's tools (`fetch`, `analyze`, `watch_create`, ...) appear in the tool palette.

### Continue, Zed, Cursor, Windsurf

Same shape. Each editor has its own MCP config file location, but the structure is identical: point `command` at the `nab-mcp` binary on your `PATH`.

### HTTP transport

For multi-client setups or when running nab on a server:

```bash
nab-mcp --http 127.0.0.1:8765
```

This starts a Streamable HTTP MCP endpoint on localhost. The transport is fully spec-compliant: origin checks, `MCP-Protocol-Version` header validation, session IDs via `MCP-Session-Id`, resumability via `Last-Event-ID`, DELETE for session termination.

### Available tools

Once nab-mcp is configured, your MCP client gets 12 tools:

| Tool | Use it for |
|------|-----------|
| `fetch` | Get a URL as markdown |
| `fetch_batch` | Fetch many URLs in parallel (async with progress) |
| `submit` | Submit a form |
| `login` | 1Password auto-login |
| `auth_lookup` | Check 1Password for a URL's credentials |
| `fingerprint` | Generate browser fingerprint profiles |
| `validate` | Run the test suite |
| `benchmark` | Time URL fetches |
| `analyze` | Transcribe audio or video |
| `watch_create` | Create a URL watch and subscribe |
| `watch_list` / `watch_remove` | Manage watches |

Plus 3 prompts: `fetch-and-extract`, `multi-page-research` and `authenticated-fetch`.

## Common recipes

### Fetch with browser cookies and a session

Use the MCP `fetch` tool with a named `session`:

```json
{
  "url": "https://app.example.com/dashboard",
  "cookies": "brave",
  "session": "work-app"
}
```

The session persists cookies across requests. Subsequent MCP fetches with the same `session` value reuse the saved jar.

### Analyze with diarization and export voice prints

Embeddings are available through the MCP `analyze` tool, not on the command line:

```json
{"input": "/path/to/interview.mp4", "diarize": true, "include_embeddings": true}
```

The output JSON contains 256-dim WeSpeaker embeddings per speaker turn. Compare them with stored ones to recognise the same speaker in another recording.

### Watch a price page

```bash
nab watch add "https://example.com/products/foo" \
  --interval 1h \
  --selector ".product-price"
```

### Batch fetch a list of URLs

```bash
echo "https://example.com" > urls.txt
echo "https://news.ycombinator.com" >> urls.txt
echo "https://en.wikipedia.org/wiki/Rust_(programming_language)" >> urls.txt

nab fetch --batch urls.txt --parallel 4
```

### Read a list that is spread over pages

```bash
nab fetch https://books.toscrape.com --pages 10
```

nab finds the next page itself and puts the entries of every page into one
list. It waits at least a second between pages, or as long as the site's
robots.txt asks, and stops at the first refusal. The last line says how many
pages it read, why it stopped, and where the list goes on. With `--format json`
the same is in `pages`: `read`, `from_disk`, `stopped`, `complete` and `next`.
`complete` is `null` when the site does not say how long the list is.

A list that stopped early goes on when you run the same command again within an
hour: nab keeps the pages it read on your disk and asks the site only for the
rest. A larger `--pages` continues the same way. The pages go when the list was
read to its end, or after an hour. Nothing is kept with `--no-save`, with
cookies, a login or headers of your own, or when the site forbids it. nab uses
your browser's cookies when it finds some, so add `--cookies none` for a public
list.

The MCP `fetch` tool does the same with `"pages": 10`, for at most 45 seconds
per call. Its `screen_notices` say where the list goes on; call the tool again
with that address for the rest.

### Fetch a Google Doc with comments

```bash
nab fetch --cookies brave \
  "https://docs.google.com/document/d/DOCID/edit"
```

nab uses the Google Workspace export API plus OOXML parsing, so you get markdown content with comments and suggested edits inline.

### Fetch a PDF

```bash
nab fetch https://arxiv.org/pdf/2301.00001 -o paper.md
```

The standard builds read the text with a built-in reader and, when the `pdftotext` program (from poppler) is installed, use it to find headings and tables. A build with `--features pdf` uses pdfium instead.

A scanned PDF has no text to extract. On a Mac with poppler installed (`brew install poppler`), nab reads the pictures of its pages with the text recognition built into macOS, for at most 30 seconds, and names any page it did not read. The first scanned PDF after nab or a new macOS version was installed can take up to two minutes longer, while macOS prepares its text recognition. The MCP server does not wait that long: it asks for the PDF to be fetched again and goes on preparing.

## Troubleshooting

### `nab models fetch fluidaudio` fails

FluidAudio runs on macOS only, and the command needs `git` and Apple's Swift tools to build it. Once those work, run the command again: it updates an existing clone and rebuilds.

### `nab analyze` says "model not installed"

Run `nab models fetch fluidaudio` first. Verify with `nab models list`.

### `nab fetch --cookies brave` returns an empty response

Brave (and Chrome) lock the cookie database while the browser is running. Try closing the browser, or use a different `--cookies` source. nab will print a warning when it detects a locked store.

### Active reading adds no footnotes

Active reading works only through the MCP `analyze` tool, in a client that supports MCP sampling. In a client without sampling, and always with `nab analyze` on the command line, you get the plain transcript. Over MCP 2026-07-28, a client with sampling gets an error, because nab cannot call back to it there.

### Watch poller seems idle

The poller iterates every minute, then picks watches whose `last_check_at + interval` is less than `now`. A 1-hour-interval watch will wait up to a minute past the hour before firing. Use shorter intervals for testing.

### MCP client doesn't see nab's tools

Verify the binary is on `PATH` and executable: `which nab-mcp && nab-mcp --help`. Restart the MCP client after editing its config.

## Where to go next

- [README.md](../README.md) — feature reference
- [docs/sovereign-stack.md](sovereign-stack.md) — what runs on your machine, and the exceptions
- [docs/ARCHITECTURE.md](ARCHITECTURE.md) — internal architecture
- [docs/design/](design/) — recent design proposals (analyze v2, URL watch resources, active reading, MCP spec closure)
