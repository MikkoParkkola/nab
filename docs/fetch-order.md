# The order `nab fetch` tries its content sources in

One fixed sequence. The first step that applies and succeeds answers; a step
that does not apply, or fails in a way that allows it, hands over to the next.
`tests/fetch_order.rs` checks that the `// FETCH-STEP:` comment markers in
`src/cmd/fetch.rs` appear in this order and that this table lists the same
names in the same order. It does not run a fetch.

| # | Step | What it does |
|---|------|--------------|
| 1 | render-dom | `--render-dom`, and an X Article URL: an authenticated DOM render in a Chrome you run. A build without the `browser` feature stops with an error that names the remedy, before any request to the site. |
| 2 | render | `--render` or `--interactive`: a render in the browser you point nab at (`nab browser`). |
| 3 | batch | `--batch`: one fetch per listed URL. |
| 4 | pages | `--pages N`: a list that is spread over pages, read page by page as robots.txt allows and joined into one. Pages that a stopped run left on disk within the last hour are not asked for again. |
| 5 | media | A media URL: transcription; on failure the fetch carries on. |
| 6 | site-provider | The site reader that matches the URL. When no reader produced the page, and the request qualifies (see below), the site's own `/llms.txt` can supply the page: it is used for the site root, or when it links a markdown copy of the page. A page it lists without a markdown copy is fetched in step 8. |
| 7 | video-list | A YouTube search, channel or playlist: its first 30 videos, listed by the downloader of step 5 and never past a proxy. For a plain fetch as markdown only; without a list one line says so and the page is fetched. |
| 8 | generic-fetch | The HTTP fetch with browser impersonation. When a successful response to an address that step 5 passed over says it is audio or video, its transcript takes the place of the body, unless `--no-transcribe`, `--raw-html`, a file name for `-o`, `--1password` or a typed method, body or header is given; on failure a note says why and the ordinary output of the response follows. nab transcribes its own download here, so cookies, proxy and address checks hold; the cap is 256 MB. Then, on an HTML response, the WAF check: `--waf-mode auto` and `replay` run the replay solver (AWS WAF only), `js` is not wired and falls through, `browser` opens your system browser for a manual solve, `off` skips the check. |

## llms.txt (inside step 6)

- Automatic, no flag, for `nab fetch` of one URL (not `--batch`, `nab
  context` or the MCP fetch tool). One request to `<site>/llms.txt` per site
  and process for lookups made one after another (one overall 2 s limit, 512
  KiB cap, SSRF-checked); a site without one costs that single request until
  the verdict expires after an hour. A failed, refused or slow lookup is
  silent and never changes how the page is fetched.
- Used only for a complete `200` text file that starts with a `# Title` line,
  from the same host after redirects. A markdown copy must be a complete `200`
  text file too.
- The copy is a substitute for the page's response: nothing is fetched from
  the page itself, and the normal pipeline then converts, screens, saves and
  prints it. A copy that fails the security screen is dropped and the page is
  fetched as usual.
- Only a plain `GET` shown as plain markdown that asks for nothing else:
  skipped when the request carries cookies, custom headers, a body or an
  automatic referer, with `--no-redirect`, `--proxy`, `--tor` or a proxy set in
  the environment, with a warm-up URL, with `--format json` or `compact`,
  `--headers`, cookie capture, `--diff` or `--links`, and with `--raw-html`,
  `-X HEAD` or a file destination. With those, nab sends exactly the request
  described.
- The output starts with `> Source: llms.txt (<url>)`, so the source is
  always shown.
