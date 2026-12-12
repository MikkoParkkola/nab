# The order `nab fetch` tries its content sources in

One fixed sequence. The first step that applies and succeeds answers; a step
that does not apply, or fails in a way that allows it, hands over to the next.
`tests/fetch_order.rs` pins this table to the `// FETCH-STEP:` markers in
`src/cmd/fetch.rs`: moving a step in the code, or editing this table without
the code, fails that test.

| # | Step | What it does |
|---|------|--------------|
| 1 | render-dom | `--render-dom`, and an X Article URL when built with the `browser` feature: an authenticated DOM render. |
| 2 | render | `--render` or `--interactive`: a render in the browser you point nab at (`nab browser`). |
| 3 | batch | `--batch`: one fetch per listed URL. |
| 4 | media | A media URL: transcription; on failure the fetch carries on. |
| 5 | site-provider | The site reader that matches the URL. When no reader matches and the request has no cookies, the site's own `/llms.txt` can answer: it is used for the site root, or when it links a markdown copy of the page. A page it lists without a markdown copy is fetched in step 6. |
| 6 | generic-fetch | The HTTP fetch with browser impersonation, then the WAF ladder: replay, then JS, then a browser. |

## llms.txt (inside step 5)

- Automatic, no flag. One request to `<site>/llms.txt` per new site and
  process (2 s limit, 512 KiB cap, SSRF-checked); a site without one costs
  that single request until the verdict expires after an hour.
- Used only for a text file that starts with a `# Title` line, from the same
  host after redirects.
- Skipped when the request carries cookies, when the page was already
  fetched, and with `--raw-html`, `-X HEAD` or a file destination.
- The output starts with `> Source: llms.txt (<url>)`, so the source is
  always shown.
