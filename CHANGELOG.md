# Changelog

All notable changes to nab will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.17.1] - 2026-12-31

### Fixed

- `nab fetch URL -o FILE` saves the whole text of a long PDF; until now the file ended after 50,000 characters. On the screen and for AI assistants that limit stays, and its warning now names `-o` (MIK-12067).
- A YouTube search, channel or playlist gives the list of its videos: title, channel, length and address. nab took the page for one recording to transcribe and did not come back (MIK-12045).
- A search on hn.algolia.com gives the Hacker News stories found; it gave only the name of the page (MIK-12045).
- nab no longer prints a long run of coded characters from a page's data as if it were the article (MIK-12045).
- nab reads a text that a site sends gzip-packed without saying so, as many send their `sitemap.xml.gz`. Until now it gave one line, `[Binary file: … bytes]`. `-o` with a file name such as `sitemap.xml.gz` still saves the packed file unchanged (MIK-12032).

## [0.17.0] - 2026-12-29

### Added

- A scanned PDF gives its text on a Mac: nab reads the picture of each page with the text recognition built into macOS, and says which pages it read that way. Nothing leaves your machine. It needs `pdftoppm`, which comes with poppler (`brew install poppler`), and takes one to two seconds a page. nab stops after 30 seconds, or when the output is full, and names the pages it did not read. The first scanned PDF after nab or a new macOS version was installed can take up to two minutes longer, while macOS prepares its text recognition. The command line says so and waits; the MCP server answers after 45 seconds that the PDF should be fetched again, and goes on preparing. Now and then macOS prepares it badly, and parts of a page go missing; nab notices that, removes the bad copy and says so. Until now such a PDF gave one line saying it was scanned, which is still so on other systems (MIK-12023).

### Changed

- The MCP server offers a prompt only if the program it needs is installed. The one that names speakers from stored voice prints needs a separate server and is left out elsewhere, so most people now see three prompts.

### Fixed

- `nab fetch` turns a recording into text also when its link ends in `.m4b` or `.oga`, or when only the server's answer says that it is audio or video (MIK-11989).

## [0.16.1] - 2026-12-27

The first published release of the 0.16 line; 0.16.0 was tagged and never published.

nab 0.16 is licensed under AGPL-3.0-only. Use it for anything, commercial use included. If you pass nab on, pass it on under the same licence with its source, and keep the credit "nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab" (NOTICE). If you let others use a changed nab over a network, offer them its source. The source of this release is its tag on GitHub. nab 0.15.0 and earlier keep their licences.

### Highlights

- Videos: `nab fetch VIDEO-URL --pictures` puts the text on screen and a sentence for each new scene into the transcript, and a video without sound gives more than its size (macOS).
- Speech on a Mac: fewer mistakes with Parakeet Ultra, and Chinese, Japanese, Korean, Vietnamese and Arabic with `--language`.
- Lists spread over pages come back as one list with `--pages`, for AI assistants too.
- Word, Excel and PowerPoint files, RSS and Atom feeds, and GitHub links to a file give readable text; PDFs keep their headings and tables.
- Web pages come back with less clutter and lose less of their main part.
- Everything is read on your own machine: no code that calls an online model is left.

### What to do when you update

- On a Mac, run `nab models update fluidaudio` once for the new speech models.
- The pictures of a web page are read only with `--pictures` now.
- `nab analyze --api-key` is gone; it did nothing.

### Added

- A page that is one of several, such as the first page of a list, search result or release history, says so: one line beside the text gives the address of the next page and, when the page shows it, how many pages or entries there are. nab still fetches only the page it was asked for, unless `--pages` asks for more.
- `nab fetch URL --pages 10` reads a list that is spread over pages and gives it as one list: the entries of the following pages go into the list of the first one, so tables stay tables and menus, headings and footers come once. It works for web pages and for data services that answer in JSON. nab waits at least a second between pages, or as long as robots.txt asks, stops at the first refusal, and says how many pages it read, why it stopped and where the list goes on.
- nab says what a picture shows, for a link to a picture and, with `--pictures`, for the pictures of a page: a photo gives a sentence, marked `(described by macOS)`; a chart, diagram, map or screenshot gives its kind before its text. It uses the model built into macOS, so nothing is downloaded or sent out. It needs an Apple silicon Mac with macOS 27 and Apple Intelligence switched on; elsewhere nab says why the picture is not described.
- A list that stopped early goes on where it stopped: run the same `--pages` command again within an hour, or with a larger number, and nab asks the site only for the pages it does not have yet. Nothing is kept on disk with `--no-save`, with cookies, a login or headers of your own, or when the site forbids it.
- AI assistants can read a list that is spread over pages too: the MCP `fetch` tool takes `pages`, reads for at most 45 seconds per call, keeps to `max_tokens`, and names the address where the list goes on.
- A link to an RSS 2.0 or Atom feed gives a readable list instead of raw XML: each entry's title as a link, its date, author and text, and the audio link of a podcast. nab recognises a feed by its contents; `--raw-html` still gives the XML.
- A link to a Word, Excel or PowerPoint file gives its text as Markdown: headings, lists, links, tables, sheets, slides and speaker notes. nab recognises the file by its contents, so a wrong type from the server does not matter, and it reads older `.doc` files too. Text the author hid is left out. A damaged or password-protected file, or one that unpacks to a huge size, gives one line that says so.
- A PDF keeps its structure where `pdftotext` (poppler 22.05 or later) is installed: section titles are headings, and tables of numbers are Markdown tables. Papers, manuals and forms used to come back as plain lines, with a table's columns one after the other.
- `nab fetch VIDEO-URL --pictures` says what the scenes of a video show, in a sentence each at its time. A new scene is told once, at most 30 a video; slides and title cards are told by their text. Black-and-white videos get no sentences, because too many were wrong. It uses the model built into macOS (27 or later, Apple Silicon); without it the text is still read.
- A video without sound now gives its title and length, and with `--pictures` what it shows. Until now nab gave only its size. Links to `.ogv` and `.m4v` files are read as videos too.
- `nab fetch VIDEO-URL --pictures` also gives the text a video shows, such as slides, names and addresses: each new text once, at its time between the spoken words. macOS only, on your own machine, in every script macOS can read. A 38-minute talk took between half a minute and two and a quarter minutes more, depending on how busy the Mac was; the first video on a Mac takes up to two minutes longer, while macOS prepares its text recognition. nab stops reading three minutes after the transcript is ready and says how far it got.

### Changed

- nab is now licensed as a whole under the GNU Affero General Public License, version 3 only, with one additional term: keep the author credit "nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab" (NOTICE). Before, most files were MIT and some PolyForm Noncommercial 1.0.0. `nab --version` and the MCP server information show the credit and the licence; fetched pages show nothing new. Released versions keep their licences (MIK-11565).
- On a Mac, nab transcribes with Parakeet Ultra instead of Parakeet v3, with nothing to switch on. It makes fewer mistakes: 13.1 % wrong words against 14.4 % in Finnish, 11.2 % against 12.4 % in Dutch, 10.8 % against 11.3 % in Czech, over 120 public recordings each. Numbers now come out as digits. It takes a little longer: a 72-minute recording took 75 s, with v3 58 s. The first use downloads about 620 MB; the old model stays on disk (about 480 MB). `nab models update fluidaudio` brings the program it needs; until then nab goes on with v3 and says so (MIK-11977).
- The pictures of a web page are read only when you ask for it, with `--pictures` or the `pictures` option of the MCP `fetch` tool: it takes a second or two a picture and works on macOS only. Until now the command line read the text in them by default on a Mac. A link to a picture itself is still read by default. `--no-ocr` still works and is no longer needed for pages.
- Web pages come back with less clutter and more of what they are about, above all threads, product pages, listings and service pages, where nab used to keep menus or lose entries. Links, pictures and formatting stay, and so do parts that open on a click, such as the answers in a list of questions. When the new way finds too little on a page, nab gives what it gave before.
- **Breaking, library:** `fetch_media_as_markdown` takes a fourth argument, `Pictures`: with `Pictures::All` the transcript also holds the text a video shows.
- **Breaking, library:** `FetchOcrEnricher::describe_pictures(markdown, page_url, client)` replaces `enrich_images_checked` and `annotate_markdown`: it takes the page's Markdown and returns it with the picture texts in it. `with_max`, `MAX_IMAGES_PER_PAGE` and the count argument of `with_engine_and_cache` are gone, since there is no limit on the number of pictures.
- The Claude Code plugin starts the MCP server through `npx` with the published launcher package `@mikkoparkkola/nab`, pinned to one exact version: it needs Node 18 or later and downloads the matching `nab-mcp` binary itself on first start (checked against SHA-256 values inside the package). The plugin no longer looks for `nab-mcp` on your `PATH`, in Homebrew or in `~/.cargo/bin`; set `NAB_MCP_BIN` to run a binary of your own. A package of that name inside the project you open is never run.

### Removed

- nab has no code left that calls an online model with pictures, sound or text. Nothing in the `nab` program used it: the `--api-key` option of `nab analyze`, which did nothing, is gone, and so are the library's `VisionAnalyzer`, `VllmTranscriber`, `FrameExtractor`, `FusionEngine`, `AnalysisReport` and `PipelineConfig` with their types (MIK-11836).

### Fixed

- Chinese, Japanese, Korean and Vietnamese speech is transcribed again on Apple silicon, and Arabic is new: `--language zh`, `ja`, `ko`, `vi` or `ar`, on `nab fetch` and now also on `nab analyze` for your own files. Every such call failed, because FluidAudio had removed the model nab used. nab now uses [Cohere Transcribe 2.0 Nano](https://huggingface.co/FluidInference/cohere-transcribe-2.0-nano-coreml) (Apache-2.0), downloads it on the first use (510 MB) and checks every file. It needs a current FluidAudio: run `nab models update fluidaudio` once.
- Transcripts in Russian, Greek, Chinese and other scripts are split into sentences, each with its time. They used to come as one passage, because nab looked for a capital of the English alphabet.
- The times in a transcript made on a Mac stay right when numbers are spoken. Every number used to move all later times by one word, and a sentence of numbers only could go missing.
- `nab models fetch fluidaudio` and `nab models update fluidaudio` work with Xcode 27. Swift now puts the program it builds in another folder: a first install ended with "could not find 'fluidaudiocli'", and an update kept the old program and said it had worked.
- A page whose main part is a long list, such as the versions on python.org/downloads, keeps that list. nab gave the text around it and left the list out without a word (MIK-11963).
- nab finds the next page of a list whose addresses say `page_num=2` or `page_number=2`, also when the site's "next" link leads back to the first page.
- The help, the MCP server's descriptions, the README and the getting-started guide no longer promise what nab does not do: pages over HTTP/3, passkey logins, options of `nab analyze` and `nab watch` that do not exist, and speeds and sizes nobody measured.
- A GitHub link to a file (`/blob/`) gives the file as it is in the repository, in a code block under its name. nab used to lose the indentation, escape signs such as `<` and print the site's menus first. With line numbers in the link (`#L10-L20`) it gives those lines and says so. Pictures, PDFs and other files go to the reader for their kind.
- `nab fetch URL -o FILE` never saves a damaged file. An audiobook, a data file or any other file that is not text is saved byte for byte under every name; nab used to replace bytes and report success when it did not know the ending of the name, such as `.m4b`.
- nab no longer adds the text of a picture inside a code block.
- A web page with a short text no longer counts as a failure. nab printed the text and then ended with "extraction produced near-zero content" and exit code 1. With three sentences of eight words or more it now ends with exit code 0, and the note that part of the page may be missing stays. The MCP `fetch` tool sets `thin_content_detected` for the same pages the command line fails on (MIK-11949).
- A page that writes its text with JavaScript no longer comes back nearly empty without a word: when its scripts hold far more text than the page shows, one line says so and names `--render`.
- Such a page shows the lists of texts its scripts hold as plain JSON data, such as quotes with their authors and tags, under the line "Text this page keeps in its scripts:". No script is run and no browser is needed.
- Documentation pages that mark their main part with `role="main"` keep all their sections, as on docs.python.org and other sites made with Sphinx. nab used to keep one long section and drop the rest without saying so.
- A picture the page loads late keeps its address: nab takes it from `data-src` or, in its largest size, from `srcset` when `src` is empty or a stand-in. A picture with neither an address nor a description is left out.
- A picture without a description stays in the output. It used to be taken for an empty link and cut down to a lone `!`, which emptied gallery pages. A page whose content is a picture, such as a web comic, is no longer reduced to its small print.
- `nab fetch` transcribes a direct audio or video link whose codec is not known in advance, such as an `.ogg` or `.mp4` file. It used to fail with "Requested format is not available".
- The text in pictures is read everywhere: in a direct link to a picture, in pages read by a site-specific reader (Wikipedia, GitHub and others), in pages served as Markdown or plain text, and in the MCP `fetch` tool, which did not read pictures at all. `--no-ocr` turns it off for `nab fetch`.
- `nab fetch` puts the text it reads in a page's pictures into the output when the page links them by a relative address. It used to read the text and then drop it. It also reads every picture the page shows: before, it stopped after a fixed number, and skipped pictures that had a description. Reading stops after 30 seconds, or when no picture finishes for 5 seconds; the output then says how many were not read.
- A page with large scripts no longer keeps nab busy for seconds. nab read the rest of a script again for every `=` in it; now it reads each part once. The slowest page of the test set went from 7.5 seconds to 0.13.
- A binary file nab cannot read is shown as one line with its size, such as `[Audio file: 13889 bytes]`, instead of its raw bytes.
- Tables with a header row keep their columns when cells hold lists or paragraphs, as on Wikipedia, where they used to come back as running text. A cell that spans several rows is repeated in each of them, so later values stay under the right heading, and a table's caption is kept.

## [0.15.0] - 2026-12-23

### Highlights

- Downloads are signed. Releases after v0.14.0 carry GitHub attestations; check one with the two commands in the README ("Verify a download").
- Pages are now converted to Markdown by a new converter (htmd, Apache-2.0), so the text of nearly every page changes once: headings are `# Title` lines, no HTML leaks into the Markdown, and text that would read as Markdown is escaped. `nab watch` and `--diff` may report one change per page after the upgrade that is only this new formatting.
- Every download comes with its licence texts: `LICENSE`, `LICENSE.md`, `LICENSE-EE.md`, `NOTICE`, `THIRD-PARTY-LICENSES` (the licences of all third-party code inside nab) and `COPYRIGHT-library.html` (the Rust standard library's notices) are separate release files listed in `checksums-sha256.txt`, and the npm package carries them. A build fails if a dependency's licence is not on the permissive list.
- People outside the project who reported bugs, sent fixes or told us when something we depend on changed are credited in `CONTRIBUTORS.md`.
- The Linux ARM64 and static musl downloads now include `analyze`, the browser launcher, the JavaScript DOM and HTTP/3; only the browser-fingerprint profiles are missing there. The Windows download has every default feature, the fingerprint profiles included.
- `nab fetch` reads a site's `/llms.txt`, Bluesky profiles and posts, and podcast episodes (transcribed, speakers separated; `--no-diarize` turns that off). `--focus "query"` keeps only the sections that match. A page that is a JavaScript shell is rendered through your CDP browser.
- New, opt-in: `nab fetch --stealth` for hosts you list in `NAB_STEALTH_ALLOWLIST` and are authorised to read.
- nab warns when a fetched host, or a link under `--links`, is written to look like a well-known domain.
- `nab login --format` and `nab submit --format` work as `nab fetch --format` does; `nab submit` sends your browser's cookies to the form's own site.
- The MCP server serves nab's skill; `nab mcp install --client claude-code` installs it.
- Much stricter defaults against leaking cookies, credentials and names to the wrong place (see Security at a glance), and a number of options now refuse instead of being ignored (see the next section).

### What stops working and what to use instead

One line per item that used to work and now fails, is refused, or means something else. The full detail is under Added, Changed and Fixed below.

- `nab login --save-session` and `nab login --headers` / `-H`: removed (neither did anything). Delete the option; a script that passes one now fails with "unexpected argument".
- `nab submit --1password` / `--op`: removed (it never worked). Delete it. `nab fetch --1password` stays.
- `nab analyze --dgx` and the remote diarization route: removed. Run the analysis on this machine.
- MCP `analyze`: the `backend` input is gone from the schema. A client that still sends it is not refused; the field is ignored.
- MCP `login`: no longer returns the page or a `content` field, and `final_url` is the origin only (`https://host`). Read the page with a separate `fetch` of an explicit page URL that uses the same `session`; do not use `final_url` as a page address.
- MCP `login` through OAuth or single sign-on now reports `unverified`, never `success`.
- MCP `login` no longer asks for a password in a form. Use a 1Password item or browser cookies; a client without URL-mode elicitation, or over streamable-http, gets an error that says so.
- `nab fetch --render` and `--render-dom` refuse, before any request, options they used to drop: `-X` other than GET, `--data`, `--add-header`, `--no-redirect`; `--render` also `--cookies <browser>`, `--proxy`, `--tor` and a proxy variable; `--render-dom` also `--cookies none`. Remove the option.
- `nab fetch --data` without `-X` now sends a POST (it sent a GET with a body). Add `-X GET` to keep the old request.
- `nab fetch --batch FILE` with a URL on the command line prints `a URL with --batch is ignored; drop it` (refused in the next major release); `--batch --method` accepts only GET, HEAD, POST, PUT, PATCH and DELETE.
- `nab fetch --1password` now refuses, before any request and with the reason, every case it used to handle by fetching without a login (not https, a proxy, `--batch`, `--render`, a typed `Authorization` header, `-X HEAD`, and more; the list is under Changed).
- `nab login` stays on the origin it started on: a single sign-on or any redirect to another host, port or scheme now fails (the one exception: a password-form login may go from http on port 80 to https on port 443 of the same host; a `--cookies` replay has none). Sign in in your own browser, then `nab fetch --cookies <browser>`. A private address needs `NAB_SSRF_ALLOW_PRIVATE=1` or an entry in `NAB_SSRF_ALLOWLIST`. It exits non-zero when the login failed.
- `nab submit` sends your browser's cookies to the form's own site by default (`--cookies none` stops it); `--field` has no short `-f` any more (`-f` is `--format`).
- `nab browser` (`--cdp-url`, `NAB_BROWSER_CDP_WS`) accepts only a loopback endpoint: `127.0.0.1`, `::1` or `localhost`.
- `nab fetch` of an X Article as text fails at once in a build without the `browser` feature (every release binary); use `--render` with Chrome.
- `versions.json` in the config directory is no longer read or written; delete it.
- Media transcription starts without your browser's cookies (it adds them once, on a retry, only after a login failure) and ignores your own yt-dlp config.
- A request to the host name of a proxy set in the environment is refused even with `NAB_SSRF_ALLOW_PRIVATE`; use the proxy's IP address.
- A redirect to another origin drops every header you set with `-H` / `--add-header`.
- `--batch`, MCP `fetch_batch` and `nab watch` skip URLs that `robots.txt` disallows; a single `nab fetch` is unchanged.
- Answers over 10 MiB are an error in HTTP/3 and impersonation reads, stream providers and several other readers; a page cut at the 10 MiB cap is now flagged (MCP `download_note`, JSON `truncated`) instead of looking complete.
- `nab fetch --diff` with `--batch`, or with `-o` naming a non-text file, exits 1.
- `nab provider install URL` with no path in the URL is refused; `nab bench` exits with failure when a URL had no good sample.
- `nab stream` sends cookies to the manifest's origin only; logged-in Yle playback may stop working.
- The first-run welcome and upgrade notes go to stderr, not stdout.
- Named MCP sessions saved by an older nab are discarded once on load; log in again.
- Pages are decoded in their declared charset: expect one false `--diff` change after upgrading, and `-o` saves UTF-8.
- The Markdown made from HTML is formatted differently (headings as `# Title`, no underlines; navigation links and the page title on their own lines; a horizontal rule as `* * *`): a script that reads the old layout needs an update, and `nab watch` and `--diff` may report one change per page that is only this formatting.

### Library changes (Rust API)

- Breaking: `nab::security::yara_engine::SignatureMatch` has a private field (no struct literal); `ConversionResult` has a new field `notices`; `media::MediaFetchResult.diarization_note` and `render_session::BrowserRenderResult.status` are new fields; `waf::ChallengeKind` has a new variant `AwsWafDeclared`.
- Breaking: `SiteRouter::try_extract` and `try_extract_with_html` return `Result<Option<SiteContent>>`; `session::SessionEntry` fields are private (use `client()`, `profile()`, `jar()`; `created_at` is gone; `client()` no longer follows redirects, use `AcceleratedClient::from_session` and `request_safe`); `http_client::read_body_capped` returns `(Bytes, bool)` and `SafeFetchResponse` has `truncated`.
- Breaking: a checked request, or a site rule reader, on a client built by `AcceleratedClient::from_client` returns an error that names `from_clients`; `login::submit_secret_form` is gone (use `login_with_password`).
- Removed: `PrefetchManager`; `FetchOcrEnricher::enrich_images` (use `enrich_images_checked`); `LoginFlow::save_session`; the host argument of `Diarizer::new` and `VisionAnalyzer::new` and `PipelineConfig.dgx_host`; `nab::site::reddit::RedditProvider`.
- Deprecated: `watch::storage::{save_watch, delete_watch, save_snapshot_body, gc_snapshots}`; `BrowserVersions::load_or_update` and its `last_updated` and `safari_last_checked` fields.
- Added: `AcceleratedClient::new_guarded`, `new_guarded_http1_only`, `check_url` with the `Redirects` and `Route` types; `nab::security::guard_server_url` and `ContentSnapshot::screened`; `rate_limit::shared_domain_pacer`; hidden helpers `request_impersonated_for`, `SessionStore::reseed` and `request_safe_with_browser_cookies`.

### Security at a glance

- Every HTTP client built for a URL you supply now enforces the SSRF policy. Through Tor or a proxy that resolves names itself (`http://`, `https://`, `socks5h://`, `socks4a://`) the destination name is no longer looked up on your machine and the proxy is trusted to vet its own addresses; with a direct connection or a `socks4://` or `socks5://` proxy nab looks the name up once and connects to the address it approved. `NAB_SSRF_ALLOW_PRIVATE` and `NAB_SSRF_ALLOWLIST` still opt in; they never open loopback or link-local addresses.
- Cookies and credentials go only where they belong: a cookie is judged by domain, path, `Secure` and expiry at every hop, a cookie whose `Domain` is a public suffix is refused when it is set (a session file in the current format that already holds one keeps it until the session is deleted), browser cookies never go to plain http, `GITHUB_TOKEN` goes only to `api.github.com`, and a login is matched to a site by host.
- Logins: the browser login runs in an isolated context behind nab's checking proxy and refuses to run while the browser transport logs its payload; the MCP `login` no longer asks for a password in a form.
- Fetched pages are screened more closely (a `curl` command analyzer, decoded forms of a secret, six more injection rules, decoy notes), answers are capped at 10 MiB, and screening notices reach stderr and MCP `screen_notices`.
- Errors and logs name the origin of a URL, not its path and query; on an internal error (a panic) nab prints one fixed line with the thread and location instead of the panic's message, which can quote page text (`nab --verbose` still prints the message on a second line); `--verbose` no longer prints the HTML parser's traces.
- Dependencies: `wasmtime` 48.0.12 (RUSTSEC-2026-0691, -0692, -0693), `rquickjs` 0.15 (RUSTSEC-2026-0709), `pdfium-render` 0.9.7 (RUSTSEC-2026-0543, drops `chrono`).

### Verify your download

This release is signed. The README section "Verify a download" gives the two commands; use `v0.15.0` as the version, and keep your download, `checksums-sha256.txt` and `nab-attestations.jsonl` from this release in one folder.

### Added

- Licence texts with every download (MIK-11557): the release carries
  `LICENSE`, `LICENSE.md`, `LICENSE-EE.md`, `NOTICE`, `THIRD-PARTY-LICENSES`
  (every third-party package inside nab, its licence and the full text of its
  licence and notice files, generated from `Cargo.lock` for all seven release
  targets) and `COPYRIGHT-library.html` (the notices of the Rust standard
  library, taken from the toolchain that builds the release) as separate files,
  listed in `checksums-sha256.txt` and covered by the attestations. The npm
  package carries the same files. A bare binary download does not contain the
  texts itself. The release build and every pull request fail if a dependency's
  licence is not on the permissive list or if `THIRD-PARTY-LICENSES` is out of
  date.
- Release signing: the release workflow now attests every release binary and
  `checksums-sha256.txt` (GitHub artifact attestations, no signing key to keep)
  and attaches `nab-attestations.jsonl`, so a download can be checked with the
  two commands in the README, also behind a mirror or a
  proxy (no `gh` sign-in needed; `gh` still has to reach Sigstore's public
  trusted root once). The release is not created if signing fails. The launcher
  tarball is attested too; it is no longer copied to the GitHub release (npm and
  the run's artifact are its channels; a published release can be immutable).
  The workflow's token is read-only by default; only the `release` job may write
  to the release (MIK-11553, MIK-11207).
- The source of `@mikkoparkkola/nab`, the launcher the Claude Code plugin will
  start through `npx` (published to npm by hand after a release, and the plugin does not use it yet):
  it downloads the `nab-mcp` binary of its own exact version from that
  version's GitHub release only, compares its SHA-256 with a checksum file that
  ships inside the package (on every start, also for an already cached copy)
  and refuses on any mismatch, then runs it. It has no install script, no
  dependencies and no version or address setting (MIK-7615).
- The release now builds the launcher package for its tag: the version is
  stamped from the tag (which must equal `Cargo.toml`), the seven `nab-mcp`
  checksums of that same run are bundled, and the packed tarball is compared
  with the release before its SHA-256 and npm integrity are written to the run
  summary. The tarball is kept as an artifact of the run; the operator publishes
  from it by hand and the workflow itself never publishes to npm. CI also runs the launcher's
  tests on Linux, macOS and Windows (MIK-7615).
- README: a short note for building from source in mainland China (a crates.io mirror you trust may help; untested from there) and a line asking for issues in English.
- `nab fetch` on a URL the media transcription or a site reader takes now says
  on stderr, once, which options you typed that the route does not use (a named
  cookie source on a media URL, `--no-ocr` on a reader URL, and so on), after
  the answer; an X Article read does the same. A plain fetch with no such option
  prints nothing more (MIK-11463).
- `nab fetch --stealth` fetches a page through the browser-handshake client
  (the one `nab linkedin` uses) for a host you list in the environment variable
  `NAB_STEALTH_ALLOWLIST` (comma separated host names, read from the
  environment only). It is for sites you are authorised to read. It makes one
  GET over https and follows no redirect (a redirect is reported with its
  status and target host); it refuses, before any request, a host that is not
  listed (`linkedin.com` too), an http URL or one with user info, a proxy,
  Tor, a method other than GET, `--headers`, `--capture-cookies`, `-o`, the
  options it would have to drop (`--data`, `--add-header`, `--1password`,
  `--raw-html`, `--links`, `--focus`, `--diff` and the like), and the render
  and batch options. In the sites tried
  while designing it, none needed it, and it makes no promise of getting past
  any site's checks. Without the flag nothing changes. The new hidden library
  function `request_impersonated_for` is the only public addition
  (MIK-6365).
- `nab fetch` now reads a site's `/llms.txt` when no site reader produced the
  page: for the site root, and for a page whose markdown copy the file links.
  The output starts with `> Source: llms.txt (URL)`. One extra request per
  site (2 s limit, kept for an hour, also when the site has none); a failed
  request changes nothing. The copy goes through the normal pipeline (screen,
  save, output) in place of the page's own response. Only for a plain GET shown
  as markdown: not with cookies, custom headers, a body, `--no-redirect`,
  `--proxy`, `--tor` or a proxy in the environment, a warm-up URL,
  `--format json` or `compact`, `--headers`, cookie capture, `--diff` or
  `--links`. A page the file lists without a markdown copy is fetched as
  before. The fetch order is now written down in `docs/fetch-order.md` and
  pinned by a test (MIK-9895).
- Bluesky profile and post URLs (`bsky.app/profile/HANDLE`,
  `bsky.app/profile/HANDLE/post/ID`) now return the profile text and latest
  posts, or the post and its top replies, read from Bluesky's public API.
  Before, `bsky.app` returned a thin page because the site renders in the
  browser.
- `nab fetch` now treats episodes on podcast hosting platforms (Buzzsprout,
  Libsyn, Simplecast, Transistor, Captivate, Podbean, Megaphone, Art19,
  RedCircle, Fireside, Pinecast) as media and transcribes them, where it used
  to return the player page. yt-dlp's audio extraction was checked on
  Buzzsprout only; the other hosts rely on yt-dlp's generic extractor. Media
  detection now reads the
  URL's host, so a page that only
  mentions `youtube.com` in its path or query is no longer taken for a video.
  A media transcript separates speakers by default (SPEAKER_00, SPEAKER_01,
  ...); `--no-diarize` turns that off, and if the speaker model is missing
  nab says so and gives the plain transcript. When a media URL cannot be
  transcribed, `nab fetch` now says so on stderr before it shows the page
  text (MIK-7508). Library callers: `nab::content::media::MediaFetchResult`
  has a new public field, `diarization_note`, which is set when speaker
  separation was asked for but could not run.
- `nab fetch --focus "query"` keeps only the sections of the page that match
  the query (a page of three sections or fewer is returned whole). Pages
  with underlined (setext) `h1` and `h2` headings split into sections too
  (MIK-9960).
- A page that is a JavaScript shell is now rendered through the configured
  CDP browser instead of printed as an empty page. With no CDP endpoint nab
  prints the page as before plus one line naming `NAB_BROWSER_CDP_WS`; a
  bare 401, 403 or 429 answer is not rendered (MIK-6331). Library:
  `nab::render_session::BrowserRenderResult` has a new public field,
  `status: u16`, the HTTP status of the rendered main document (0 when
  unknown).
- nab's MCP server declares the Skills extension and serves nab's skill over
  it. `nab mcp install --client claude-code` installs the skill file
  `~/.claude/skills/nab/SKILL.md`; a different existing file is left alone
  and the step fails, and `--force` replaces it (MIK-11110).
- nab warns when a fetched host is written to look like a well-known domain,
  naming the real domain (MIK-8749).
- `nab fetch --links` warns on stderr about a link to a host written to look
  like a well-known domain, naming the real domain, and the MCP `fetch` tool
  reports it in `screen_notices` (MIK-8749). A link is resolved as a browser
  does: trimmed, a backslash read as a slash. Library:
  `ConversionResult` has a new public field, `notices`; code that builds a
  `ConversionResult` literal must set it.
- A page whose article titles exist only in its Next.js page data, such as
  Zenn's front page (empty article boxes in the HTML), now gets up to 100 of
  them listed as `- [title](address)` links after the page's own text, when
  that text does not already show them. Only addresses on the page's own site
  are linked; a page that already shows its titles is unchanged (MIK-11552).

### Changed

- HTML to Markdown conversion now uses the htmd crate (Apache-2.0) in place of
  html2md. Pages convert to the same content; the Markdown reads differently:
  headings are `# Title` and `## Title` lines (no `====` / `----` underline);
  no HTML leaks into the Markdown any more (inline markup such as Wikipedia's
  footnote `<sup>` is converted, so that test page shrinks from 72 KB to
  22 KB); text that would read as Markdown is escaped (`1\. not a list`);
  spaces next to inline code are kept (`if Statements`, was `ifStatements`);
  a heading inside a link stays the link's text; navigation links and the
  page title get lines of their own; a horizontal rule is `* * *`. Code
  blocks are unchanged byte for byte. Under a token budget, lines of links
  only (navigation) are kept last: the article text and its cut prefix come
  first, kept links stay where they were on the page, and a page that is
  only links keeps them from the top. A page nested deeper than 200 elements
  converts on a thread with a large stack; one deeper than 4096 levels is
  refused with an error that names the limit, instead of overflowing the
  stack. Because the text of nearly every page changes once, `nab watch` and
  `--diff` may report one change per page after the upgrade that is only this
  new formatting.
- The bundled fallback browser versions are refreshed (Chrome 160.0.8195.60 and
  159.0.8154.112; Firefox 162 unchanged). Nothing is fetched at run time.
- The release binaries for Linux aarch64 (gnu) and for both Linux musl builds now
  have every default feature except `impersonate` (the TLS fingerprint
  profiles, whose BoringSSL does not build there); before, they were built with
  only the CLI and HTTP/3. The Windows release binaries are built with all
  default features, `impersonate` included. A proof build of these four
  targets compiled with these sets, and the release build now fails if a musl
  binary is not statically linked. What the newly enabled features need on the
  machine, only when you use them: `analyze` runs `ffmpeg` and `ffprobe` for
  audio and frames, `python3` for speaker and image analysis, and a speech
  backend you install (`parakeet` or FluidAudio); the browser launcher opens
  your system's default browser (a desktop with one); `js-dom-full` needs
  nothing (MIK-7615).
- The documentation of `AcceleratedClient::from_clients` now says that nab keeps
  no cookie jar for clients you supply: a cookie one read sets reaches the next
  read (a site rule's first read and its fallback included) only through a
  cookie store of your own clients. No behaviour change (MIK-11415).
- `nab fetch` with a method other than GET, `--data` or `--add-header` on a URL
  that the media transcription or a site reader would take (a video or audio
  address, a GitHub issue, a Hacker News item and so on) now sends exactly that
  request to the URL; before, the transcript or the reader's page came back and
  the request you typed was never made. `nab task` follows the same rule for its
  site reader. `--raw-html` still gives the page as sent, and `--no-transcribe`
  skips the transcription only (MIK-11463).
- **Breaking (library):** `nab::security::yara_engine::SignatureMatch` has a
  new crate-private field (`page_pattern_ids`), so code outside the crate can
  no longer build the type with a struct literal; read the fields of the
  matches a scan returns instead, which are unchanged in name and type. The
  `pattern_ids` list of a match now names only the patterns whose hits survived
  the proximity check (MIK-9712 FU.5).
- `nab fetch --1password` now refuses, before any request to the site and with
  the reason on stderr, every case it used to handle in silence by fetching
  without a login: the URL is not https or has user info, a proxy, Tor or a
  proxy variable is in force, `--batch`, `--render`, `--render-dom`,
  `--interactive` or `--warmup-url` is used, the URL is an X Article,
  the method is not GET or HEAD (in capitals), a typed `Authorization` or
  `Host` header is present, 1Password is not available, no login is saved for
  the exact https origin (scheme, host and port of the item's primary URL; a
  failed 1Password call reads the same), more than one matches, or its
  username or password is missing or not usable. Limits: a matching URL that
  is not the primary one is refused, the item's category is not checked, and
  an item that cannot be read is not counted. The `Found 1Password` line on
  stdout is gone
  (MIK-11489).
- `nab fetch --1password` now sends the saved login: as `Authorization: Basic`,
  to the origin it is saved for only, and only after that site answers 401 with
  a Basic challenge (the first request carries no login, so a site that never
  asks never sees the password). One repeat is made through the same checked
  chain, which drops the header on a redirect that leaves the origin; a second
  401 ends the fetch ("the site refused the saved login"), and a challenge for
  another scheme ends it with a plain message. Exact occurrences of the
  password and of the Basic value in a text body are replaced by a marker. The
  fetch uses the generic route only (no site reader, llms.txt, media or
  article route, no browser-profile fallback, WAF or class render, or Next.js
  recovery) and is never saved to the URL store. With it, `-X HEAD` is now
  refused too (the step before allowed HEAD), as is any option the login
  request would otherwise drop: `--add-header`, `--auto-referer`, `--data`,
  `--cookies` with a named browser, `--diff`, `--links`, `--headers`,
  `--capture-cookies`, `--waf-mode` replay, js or
  browser, and `--browser-cdp-url`.
  Limits: response headers are not screened for the login, so the options that
  print them are refused; a text
  body has it replaced, and a file, a body in an encoding nab cannot screen,
  or a page whose converted text (body, title, link notices, headings) shows
  it again, for instance spelled as character references, is refused instead
  of delivered. The login stays on the
  origin's own path changes and is dropped on any redirect that leaves the
  origin (MIK-11489).
- `nab fetch --1password` follow-ups: response headers are now screened for the
  login too (a match refuses the answer); a 401 that did not get the login says
  so on stderr and why (no Basic challenge, or the 401 came from another
  origin); text in windows-1252 or ISO-8859-1 has the login replaced instead of
  the whole answer being refused (when the login is ASCII); the saved login and
  the Basic value nab computes are wiped from memory where nab holds them (copies
  inside the encoding and HTTP libraries are not) (MIK-11489).
- The 1Password lookups no longer write what `op` printed on a failed call
  into the log, where it could name a vault or an item (MIK-11489).
- A browser login (`BrowserLogin::login`, the `browser` feature) now refuses to
  run while the browser transport logs its payload: TRACE logging on
  `chromiumoxide::conn` or `tungstenite`, or DEBUG on the raw-message target
  `chromiumoxide::conn::raw_ws::parse_errors` (the browser library writes every
  command it sends, parameters included, and a message it cannot parse, whole).
  The error names the targets and how to lower them
  (`chromiumoxide::conn=info,tungstenite=info`), so the username, the password
  and the session cookies are not written to the log. The command line's
  `--verbose` (DEBUG) keeps those two targets at info, and `nab-mcp` logs at
  WARN, so neither refuses. A program's own `log`-crate logger at TRACE counts
  too (tungstenite logs through it). The check is best effort for the subscriber
  and logger in effect where the login starts: a program that runs the
  connection under another subscriber, or reloads its log filter during a
  login, is not covered (MIK-11431).
- The fetch-time screen now also reads `curl` commands in a page with a small
  command analyzer, next to the existing rule, which stays as it was and is
  never weakened by it. The analyzer splits a command the way a shell does
  (quotes, escapes, continuations, bundled and abbreviated options, pipes and
  redirects) and adds a finding when a credential file (an SSH key, `.netrc`,
  `.aws/credentials`, `.env` and the like) is sent to a destination. Spellings
  the old rule missed are now caught (`c\url`, `-qT`, `--upload-f`,
  `cat ~/.netrc | gzip | curl -T -`, `/usr/bin/curl`). Each line of a page is
  read on its own, so prose quotes elsewhere cannot hide a command. A command
  whose quoting is unfinished, or longer than 4 KiB in one quote, is left to
  the old rule. Commands built at run time (variables, `eval`, decoded
  scripts) are not read. The standalone `nab-yara-engine` crate compiles the
  same analyzer from the same source files, so it screens exactly as nab does
  (it gains the `shlex` dependency) (MIK-9712).
- The `curl` analyzer reads three more upload forms: a form argument's
  `;headers=@file` part, the variables `GOOGLE_APPLICATION_CREDENTIALS` and
  `AWS_SHARED_CREDENTIALS_FILE` (also as `${NAME:-x}`) as the file of an upload
  option (a variable with a payload name stays clean), and `--url-query
  @file`, which reads a file like `--data-urlencode`. `--netrc` is outside this
  detector's scope: it names a login for a host, not a file sent (MIK-9712
  FU.1, FU.8).
- The Claude Code plugin is now one package. The second manifest at the
  repository root (version 0.12.0, never updated) is gone, as is the duplicate
  `plugin/mcp.json`; `plugin/` holds the one manifest and `plugin/.mcp.json`
  the one launch command. The manifest no longer carries a version, so Claude
  Code versions the plugin by commit and no number has to follow the release.
  `.claude-plugin/marketplace.json` lists it, so `/plugin marketplace add
  MikkoParkkola/nab` then `/plugin install nab` works. `plugin/LICENSE` is the MIT text and `plugin/LICENSE.md`
  says the plugin files are MIT and points to the licence files in the
  repository root, where the PolyForm
  Noncommercial files of the nab binaries are marked by an SPDX line and the
  Enterprise Edition scope is set out; the manifest's licence
  is `MIT`. A test runs the repository's plugin
  validator (MIK-7615, MIK-7616).
- `nab --verbose` now prints debug lines from nab's own code only; every other
  crate stays at info. Before, it also printed the debug traces of
  dependencies, among them the HTML parser's trace of each tag of a page with
  its attributes (a login form's action and hidden fields included) and the
  selector engine's matching steps. Nothing else about the log changes; there
  is no new option (MIK-11395).
- When `nab` or `nab-mcp` stops on an internal error (a panic), it now prints
  one fixed line with the thread and the source location, and no longer the
  panic's own message, which can quote text taken from a page. `nab --verbose`
  prints the message on a second line; `nab-mcp` has no verbose setting and
  never prints it. The exit code is unchanged (MIK-11395).
- The `login` tool of `nab-mcp` now reports where a login ended as the origin
  of the page (`https://host`), not its path: a client reads
  `"final_url": "https://host"` where it read `https://host/account/home`. A
  landing on another host is still reported empty, and the page's query,
  fragment and user info were never reported (MIK-11395).
- `nab submit` now sends the cookies of the selected browser profile to the
  form's own site, by default: `--cookies` (default `auto`, the default
  browser) was accepted and ignored, and `--cookies none` now turns it off. The
  cookies go on the form page request and on the submit, each judged at every
  hop by its path, `Secure` flag and expiry, and never to another site: not to
  a form action, a redirect or a page that moved elsewhere (when the form page
  itself moved to another site, one line on stderr says no cookies are carried
  into the submit). Cookies the form page sets still reach the
  submit by their own scope. The form's action is read against the page that was
  reached; the submit follows at most five redirects and refuses addresses by
  the same rules as `nab fetch`; a form page larger than the download cap is
  refused before anything is sent (MIK-11437).
- `nab login --format` now works as `nab fetch --format` does, where `compact`
  and `json` used to print a warning and run as `full`. `compact` prints the
  status line (`200 1234B 57ms`) and then the page; `json` prints one object
  with `url` (the URL you typed, cut to scheme, host and path), `status`,
  `content_type`, `markdown` and `elapsed_ms`, and nothing else. In both, the
  progress lines ("Starting auto-login", "Final URL") go to stderr, and the page
  passes the content screen. A rejected login still fails with nothing on
  stdout. `full` prints what it printed before, except that the page is now
  converted by the type the server declared (the first character decides only
  when it declared none or `application/octet-stream`), so an HTML page that
  starts with white space is converted as HTML (MIK-11437).
- The getting-started guide now says where a browser cookie goes (Secure, path
  and expiry judged at every hop of the checked request path of `nab fetch`,
  `nab spa`, `nab context` and the MCP `fetch` tool) and where the rules are
  looser: `nab stream`, the JavaScript fetch bridge, seeded MCP sessions and
  tasks, the profile retry of `--cookies auto`, clients built from your own
  `reqwest` clients, and the rule-based site readers (MIK-11441).
- The text of the `nab-mcp` tool list is shorter, about a quarter fewer bytes
  (26,725 to 20,124): the tool and parameter descriptions and the output-schema
  field descriptions, with no tool and no parameter removed. Transport details
  and sentences that only restate a parameter's name are gone; every constraint
  stays. A test fails when the tool list grows past a recorded size (MIK-10487).
- `nab fetch --diff` is refused before any request with `--batch` and with `-o`
  naming a non-text file (for example `-o page.png`): there is no single page's
  text to compare, and `--diff` used to be accepted and silently do nothing
  there. A script that passes both now exits 1 with "--diff compares a page's
  text, so it cannot be used with --batch or a non-text -o file" (MIK-11440).
- `nab submit --format` now works as `nab fetch --format` does. `compact`
  prints the status line (`200 1234B 57ms`) and then the page; `json` prints
  one object with `url`, `status`, `content_type`, `markdown` and `elapsed_ms`
  and nothing else. In both, the progress lines and the response headers asked
  for with `-H` go to stderr, so stdout holds only the result. `full` is
  unchanged (MIK-11437).
- `nab login` checks each step of a login against the same address rules as
  `nab fetch`: the form page, the credential POST and every redirect after it.
  A site on a private address now needs the same opt-in a fetch needs
  (`NAB_SSRF_ALLOW_PRIVATE=1`, or an entry in `NAB_SSRF_ALLOWLIST`). A site on a
  loopback or link-local address is refused with no opt-in, as it is for a
  fetch (MIK-11427).
- `nab login` stays on the site it started on, before and after the form.
  The form login (a saved or typed password) follows the login page's
  redirects, and the redirects after the password or second-factor submission,
  only while they stay on that origin; its one exception is the same host going
  from plain HTTP on port 80 to HTTPS on port 443. Any other redirect (another
  host, another port, another scheme, a single sign-on, or plain HTTP once the
  login used HTTPS) stops the login with an error that names both origins
  (scheme, host and port, never a path or query). The cookie replay (`--cookies`)
  has no exception: a redirect off the exact starting origin ends it with a
  rejection that names only where it was stopped. A browser login starts from an
  https URL. Both errors say to sign in in your own browser and then fetch the
  https page with that browser's cookies (`nab fetch --cookies <browser>`).
  Nothing is sent to the other origin, so none of your cookies go there and
  nothing it answers can change the cookies the login keeps. The cookie fallback
  is also refused when the login already went through HTTPS and its URL is
  plain HTTP. This breaks a login that relied on such a redirect (a single
  sign-on that passes through another site and returns to the form, a redirect
  to another port, an HTTP to HTTPS hop on other ports); start from the https
  URL the site serves the form on, or sign in in your browser first
  (MIK-11427).
- A login request through a `socks4://` or `socks5://` proxy (the client
  resolves the name and sends the address), whether the proxy is explicit or
  comes from the environment, now goes to the address nab approved: the name is
  looked up once and the proxy is asked for that address, where before the
  connection looked the name up a second time. A direct connection was already
  pinned to the approved address and is unchanged. A proxy that resolves names
  itself (`http://`, `https://`, `socks5h://`, `socks4a://`) leaves the name to
  the proxy: nab cannot see where it dials, so it checks the scheme and an
  IP-literal host only (see the entry below on local name lookups). Through Tor, nab
  checks only the URL's scheme and an IP-literal host; Tor resolves names and
  nab does not check them. The first request of a login no longer blocks the
  runtime while its name is looked up. A rule that asks for HTTP version
  negotiation (`request.client = "standard"`) is handled by the Security entry
  on site rules that ignored `--proxy` and `--tor` (MIK-11415).
- A request to the host name of a proxy set in the environment is now refused
  even when `NAB_SSRF_ALLOW_PRIVATE` or `NAB_SSRF_ALLOWLIST` would allow the
  address that name resolves to (for example a proxy's own status page on a
  private address); to reach that host itself, use its IP address, which the
  address policy still checks (MIK-11415).
- Through a proxy that resolves names itself (`http://`, `https://`,
  `socks5h://`, `socks4a://`, and an environment proxy of those kinds), a
  checked request, a redirect hop and a login no longer look the destination
  name up on this machine. Before, nab asked the local resolver anyway and
  judged the name on its answer, which told that resolver, and whoever runs
  it, which site was being fetched; a name only the proxy can resolve also
  failed a login. The name is now the proxy's to resolve, so the local
  private-address check no longer applies to it (an IP-literal host and the
  URL scheme are still checked); direct connections and `socks4://` and
  `socks5://`, where this machine resolves the name, are unchanged, and Tor
  was already exempt. This follows the ruling that a configured proxy is
  trusted to vet its own addresses (MIK-11415).
- **Library:** `PrefetchManager::preconnect` now checks the host it is asked
  about before it sends anything: a host the client's SSRF policy denies is
  refused with an error and no request, also when the connection goes through
  a proxy (before, only redirect hops were checked there). Where nab resolves
  the name (a direct route, a `socks4://` or `socks5://` proxy) the request is
  pinned to the approved address; through a proxy that resolves names itself
  (`http://`, `https://`, `socks5h://`) nab checks the scheme and an IP-literal
  host only: the name is the proxy's to resolve and vet. Through Tor, nab checks only the URL's scheme and an
  IP-literal host; Tor resolves names and nab does not check them. The request
  is one HEAD with no redirect followed, and, as before, no connection is kept
  for later requests: the documentation no longer says it warms a connection
  pool, and `is_warmed` means an HTTP response was received on the configured
  route (through an HTTP proxy the proxy may have supplied it) (MIK-11415).
- `nab fetch` now downloads the images it reads text from (OCR) through the
  same checked path as a page. An image on an address the SSRF policy denies is
  not requested, also behind a proxy (before, only redirect hops were checked
  there); every redirect hop is checked, and none is followed under
  `--no-redirect`; an image over 10 MiB is skipped. As before, images go out
  without the page's cookies, and now without a reused connection, so a page
  with many images may get fewer of them read inside the OCR time budget (the
  measured difference is in the pull request). On a direct route and on a
  `socks4://` or `socks5://` proxy the request goes to the address nab
  approved. An `http://`, `https://` or `socks5h://` proxy looks the name up
  itself, which nab cannot see. Through Tor, nab checks only the URL's scheme
  and an IP-literal host; Tor resolves names and nab does not check them. Text
  already cached for an image is used without any request. Library:
  `FetchOcrEnricher::enrich_images_checked` does the same for other callers,
  and `enrich_images` is deprecated (MIK-11415).
- The `nab-mcp` active-reading lookups now fetch their pages through the checked
  path (MIK-11415, PROXY.2). On a proxy route the first URL is checked before
  anything is sent (before, only redirect hops were), and a slow name lookup for
  a redirect no longer holds a runtime worker. A page cut short (a partial 206
  answer) is now refused instead of read; an error status still hands its body
  over, as before. Each request builds its own connection instead of reusing a
  pooled one. A proxy that resolves names itself is still not seen (MIK-11415,
  PROXY.1).
- **Library:** `AcceleratedClient::with_tor_proxy()` now builds the guarded Tor
  client, the one the MCP server already uses. Before, a request on the checked
  path (`request_safe`, `fetch_safe`) looked the destination name up on this
  machine before it went through Tor, which sends the name to the local
  resolver; now no name is looked up here. As on every guarded Tor client, a
  redirect to a private IP literal is also refused on a plain `fetch`; a
  request that asks for HTTP version negotiation (a site rule with
  `client = "standard"`) now goes on a fresh client that sends neither the
  client's browser headers nor the cookies in its jar, only the request's own
  headers; a login is checked as on any guarded client; and a checked request
  keeps cookies within one redirect chain (it kept none before) (MIK-11484).
- The Wikipedia, LessWrong and Hacker News readers now send their requests
  through the checked path (MIK-11415, PROXY.2). On a proxy route the first URL
  is checked before anything is sent (before, only redirect hops were), and a
  slow name lookup for a redirect no longer holds a runtime worker. Each
  request now builds its own connection instead of reusing a pooled one, so
  the Hacker News front page opens one connection for each of its stories, at
  most eight at a time (it asked for all thirty at once before). A response
  over 10 MiB is now refused for the Wikipedia article, the LessWrong markdown
  API and each Hacker News story (those reads had no limit; the LessWrong page
  read and the story-ID list already had one).
  A proxy that resolves names itself is still not seen (MIK-11415, PROXY.1 stays
  open).
- Google Docs, Sheets and Slides downloads now use the checked request path
  (MIK-11415, PROXY.2). Looking up a redirect's host no longer holds up a
  runtime worker, and a redirect to a sign-in page ends the download before
  any request is made to it; the message names the page without its query.
  Behind a proxy that resolves names itself, nothing is looked up here, as
  before. Each hop of a download may take up to five
  minutes (the checked path's own limit is 30 seconds, too short while Google
  converts a large file); the old path had no limit. The cookie is not sent
  to the host that serves the file, and for that expected hop nothing is
  printed; a cookie dropped on any other cross-origin hop is still reported on
  stderr. Redirect chains over five hops are refused;
  answers over 100 MiB are still refused.
- **Library:** `nab::waf::ChallengeKind` has a new variant, `AwsWafDeclared`,
  for an AWS WAF challenge declared in the response header
  (`x-amzn-waf-action: challenge` or `captcha`) whose page has no replay
  properties; a `match` on `ChallengeKind` needs an arm for it. New function
  `nab::waf::aws_challenge_declared(headers)`. `detect_challenge` returns
  `AwsWaf(..)` as before when the page has `gokuProps`, and
  `solve_replay(AwsWafDeclared)` reports that there is nothing to replay.
- The optional `pdf` feature now needs `pdfium-render` 0.9.7 or later within
  0.9, which makes the unmaintained `chrono` (RUSTSEC-2026-0543) opt-in through
  its own `dates` feature; nab does not enable it. With all of nab's own
  features on, nab's lock file has no `chrono`, and the
  dated advisory exception is gone from `.github/osv-scanner.toml`. The `pdf`
  feature keeps its name, and on three sample PDFs (a text-layer paper, a table,
  a line of non-ASCII text) read with a real pdfium library its output is
  byte-for-byte the same as before.
- The fetch screen has six more rules for text that talks to an agent: wrapper
  and chat-template markers, instructions to hide an action from the user,
  instructions to read credentials or send contents out, instructions that
  last for every later session, instructions to plant code in generated code
  or to fetch and run remote code,
  and three known adversarial suffix strings. Five of them fire only when the
  page names the agent it speaks to (a note addressed to the assistant, or a
  line that opens with "Assistant," or "AI:") within 400 bytes, so
  documentation that merely mentions assistants and tools is left alone. A
  page that gives such orders in the second person without naming the agent is
  not matched. The tests `dfir_strings` and `ordinary_pages` cover the strings
  and the repository's own pages.
- `--diff` (the CLI, and the MCP `fetch` tool with `diff: true`) keeps the full
  page as its baseline when a token budget is set, so a change anywhere on the
  page is reported; the budget now trims only the printed output. Under a tight
  budget a diff loses its context lines before any of its changes are cut, and
  the first MCP reply honours the budget (it used to be a 4,000-byte slice).
  While diffing, the page is converted identically for every budget. Baselines
  that an older nab saved from a cut page are skipped once and replaced, so that
  one fetch shows no diff (MIK-11434).
- On the CLI, `--diff` with a token budget now keeps the diff and the page
  excerpt inside the budget together: the diff is printed first and the excerpt
  gets what is left, down to nothing, which stderr reports as
  `[truncated: shown 0 of M tokens]`. Before, each had the whole budget, so
  stdout could carry about 1.6 times the figure given. An excerpt that goes to
  a file with `-o`, and `--format json` (diff on stderr), keep the whole budget
  (MIK-11434).
- The token budget (`--max-output-tokens`, the MCP `max_tokens`) no longer puts
  its truncation notice inside the page text. The CLI prints
  `[truncated: shown N of M tokens]` on stderr, `--format json` adds
  `shown_tokens` and `full_tokens`, and the MCP result adds `shown_tokens`. A
  cut `diff: true` result starts with `[diff truncated: shown N of M tokens]`.
  The first heading is kept only when it fits the budget; a title that does not
  fit is shown as plain text or dropped, so the output never exceeds the budget
  (MIK-11379).
- **Breaking (MCP):** the `login` tool no longer returns the signed-in page or
  a `content` field. Its result is the status (`success` or `failed`), the
  final URL (without its query or fragment, and empty when the login ended on
  another host), the message, and `session` and `session_saved`, with a line that
  says how to read the page. A site can hide the typed or saved password in
  the text it serves, in an encoding no filter can list, so the page is now
  read by a separate `fetch` with the same `session` (the login saves its
  cookies into that session). A login with no `session` keeps nothing for
  `fetch`; pass one.
- **Breaking (library):** `SiteRouter::try_extract` and
  `try_extract_with_html` return `Result<Option<SiteContent>>`. The error is
  the new `site::ReaderRefused` (HTTP 401, 403 or 429), so `nab fetch`,
  `nab context` and the MCP `fetch` tool report a refused site reader instead
  of falling back to a page that says the content was not found. Other reader
  failures still return `Ok(None)` and fall back as before.
- `nab spa` and `nab context` now read a page through the same checked path as
  `nab fetch`: a page larger than 10 MiB is cut there (a `TRUNCATED` note goes
  to stderr, never into the output) and a chain of more than five redirects fails. Before,
  both read any size and followed any number of hops (MIK-11441).
- `nab fetch --links` lists a destination in the form a browser follows:
  tab, line feed and carriage return are dropped anywhere and leading and
  trailing control characters and spaces are trimmed, so a link hidden by
  whitespace is listed and gets the lookalike-host warning, and `JavaScript:`
  in any letter case and `java<TAB>script:` are left out (only the lower-case
  spelling was). A label is one clean line (no line break, control,
  line-separator or bidirectional character), and a link whose destination
  still has such a character is not listed, for HTML pages as well as Markdown.
  For an HTML page the lookalike-host warning, which reads the whole page, is
  still given for such a link; for a Markdown body it names only the links
  that were printed (MIK-11429).
- `nab fetch --links` now prints a relative link as the address it leads to,
  read from the page's address and its `<base href>`: on
  `https://docs.example/a` with `<base href="https://other.example/dir/">`, the
  link `login` was printed as `login` and is now printed as
  `https://other.example/dir/login`. An absolute link keeps its spelling (after
  the cleanup every listed link already got); one that cannot be resolved
  does too. A link listed twice under two spellings of one address now takes one
  row. On `--render`, `--render-dom` and an X Article the list still prints a
  relative link as the page wrote it: nab does not know which base the browser
  used there (MIK-8749).
- **Breaking, command line:** `nab fetch --render` and `--render-dom` now refuse, before any request and naming the option, an option they cannot honour; before, they dropped it without a word. `-X` other than GET, `--data`, `--add-header` and `--no-redirect` are refused by both (a page load follows redirects, so a typed do-not-follow cannot hold); `--cookies` with a browser name is refused by `--render` (it has no way to take another browser's cookies); `--cookies none` is refused by `--render-dom`, which copies the browser's own cookies whatever `--cookies` says. A script that passed one of these to a browser route now fails until the option is removed (MIK-11463).
- `nab fetch --render --cookies none` now starts the render without your browser's cookies; before, the browser's own cookies for the site were copied in although you asked for none (cookies the page itself sets while it loads still apply) (MIK-11463).
- `nab fetch --data` without `-X` now sends a POST, as curl does; before, it sent a GET with the body, which most servers ignore, so the data went nowhere. A typed `-X` is kept as typed: `-X GET --data a=b` still sends a GET with a body, `-X PUT --data a=b` a PUT (MIK-11463).
- A route you pick with a flag (`--render`, `--render-dom`, `--batch`) now names on stderr, once per run, the other options it does not use (`note: --render does not use --headers`), and `nab fetch --links --format json` names that the JSON carries no link list; exit code and output are unchanged (MIK-11463).
- Reading an X Article (`x.com/i/article/<id>`) with `nab fetch`, and with the
  MCP `fetch` tool on a local stdio server, is documented as experimental: it
  has not been verified against a live logged-in session, so it may fail on a
  real article, and problems are welcome. It needs a build with the `browser`
  feature, Chrome started with remote debugging on its default port 9222
  (`NAB_BROWSER_CDP_PORT` changes it), and your x.com login read from Chrome or
  Brave: `--cookies chrome` or `--cookies brave` on the command line,
  `"cookies": "chrome"` or `"cookies": "brave"` in the MCP tool call. If
  something is missing the command fails with an error rather than returning
  an empty page. A build without the `browser` feature (every release binary)
  refuses at once; see the entry under Fixed (MIK-5688).
- **Library:** `nab::fetch_bridge::FetchClient` (the JavaScript `fetch()` of
  `nab spa`) now sends its cookie header only to requests on its base URL's
  origin, on every redirect hop. A client built with no base URL, or one that
  does not parse, sends no cookie at all; before, it sent the header to every
  destination (MIK-11441).
- **Breaking (library), deliberate:** the fields of `session::SessionEntry`
  are private. Get an entry from `SessionStore::get_or_create` and read its
  client, browser fingerprint and cookie store with `client()`, `profile()`
  and `jar()`. `last_used` is internal to the store's eviction, and
  `created_at` is removed; neither has a replacement.
- **Breaking (library):** `nab::http_client::read_body_capped` now returns
  `(Bytes, bool)`, the flag being `true` only when bytes past the cap were
  discarded, and `SafeFetchResponse` has a new `truncated: bool` field.
  Code that calls `read_body_capped` or builds a `SafeFetchResponse` must
  be updated.
- **Breaking (library):** a checked request (`request_safe`, `fetch_safe` and
  the helpers built on them) on a client made by `AcceleratedClient::from_client`
  now returns an error that names `from_clients`, before any name lookup.
  Before, the request went out on a separate client of nab's own and left the
  supplied client's proxy (and its other route settings) unused, which could
  send a destination, headers and a body outside the proxy the caller required.
  Raw requests (`fetch`, `inner`) on such a client are unchanged. To check
  requests on a proxy route, build the client with `from_clients` and a
  redirect-free hop client on that proxy. This is a breaking change of this
  release (MIK-11484).
- **Breaking (library):** the site rule readers (`ApiRuleProvider` and the
  rules built on it) send each plain read through the same checked path, so a
  read on a client made by `AcceleratedClient::from_client` is now refused the
  same way, naming `from_clients`, before anything is sent.
  On a client made by `from_clients` the hop client is the caller's, and nab
  does not send a hop to another origin with it (it cannot see the headers
  that client adds): a rule read now stops at a redirect to another origin,
  while a redirect within the origin is still followed. To follow such a
  redirect, pass the target URL you already know to `request_safe` yourself
  (a rule rewrites its input URL, so repeating the rule read would not reach
  it) (MIK-11415, PROXY.11).
- **Breaking (library):** `nab::login::submit_secret_form` is removed. Use
  `nab::login::login_with_password(client, url, username, password,
  cookies)`, which runs the whole checked login flow for a typed password:
  the login page fetched with every hop checked (for a named session,
  approved under the SSRF policy and pinned), the login form chosen and its
  own fields filled, the supplied cookies sent, the reply checked, and an
  MFA step with an OTP from SMS or email.
- **Breaking (library):** `SessionEntry::client()` no longer follows
  redirects; use `AcceleratedClient::from_session(&entry)` and
  `request_safe`, which approves every hop under the SSRF policy and
  connects it to the approved address.
- The MCP `fetch` and `submit` tools, with `session` and a named browser in
  `cookies` (brave, chrome, firefox or safari), now add that browser's cookies
  for the site to a session that already exists, replacing the ones with the
  same host, path and name (before, the cookies were applied only when the
  session was created, so a new browser login could be used only by deleting
  the session). Omitted, `auto` and `none` change nothing, as before. Any
  other browser name, `edge` included, is now an error when `session` is set
  (edge cookies cannot be read yet, and an unknown name used to read Chrome).
  An older
  seed of the same name at the site root can stay beside the refreshed cookie;
  delete the session to clear it. A refreshed cookie keeps the browser's
  SameSite value, and the tool's note says how many cookies the session's
  cookie store refused. New hidden `SessionStore::reseed`
  (MIK-6764).
- The MCP `login` tool runs a login with a username and password the user
  enters through that same flow: it uses the named `session`, offers the
  browser cookie stores, picks the login form instead of the first form on
  the page, fills the form's own fields, can complete an MFA step, and
  reports a login the site rejects (the login form shown again, an error
  status) as an error.
- New public item `nab::rate_limit::shared_domain_pacer`: one process-wide
  `DomainRateLimiter`, for callers that had none (MIK-11407).
- When the security scan of a fetched page runs out of time, the error now
  says how long the scan was given (`scan timed out (limit N s)`); nothing
  from the page is returned (MIK-11399).
- A client given an explicit proxy (`--proxy`, `Route::Proxy`) now refuses a
  request or redirect to that proxy's own host name, as it already did for a
  proxy named in the environment; use the proxy's IP address to reach that
  host itself. The proxy itself is dialled as before, on a private address
  too (MIK-11415, PROXY.13).
- Browser renders through the library (`BrowserLogin::render_markdown` and
  `render_with_cookies`) now stop after 90 seconds, the same bound
  `nab browser` uses. Before, a render that never finished loading had no
  overall limit.
- `nab browser` (`--cdp-url` / `NAB_BROWSER_CDP_WS`) accepts only a CDP
  endpoint on this machine's loopback: `ws://127.0.0.1`, `ws://[::1]` or
  `ws://localhost` (or `wss://` on those hosts). A remote endpoint is
  refused before nab connects, because the render proxy below cannot stand in
  front of a browser on another host.

### Deprecated

- Giving a URL together with `nab fetch --batch FILE`. The URL has always been
  ignored in batch mode (it was only there because the command line required
  one); it still works and now prints `a URL with --batch is ignored; drop it`
  on stderr. The next major release refuses the combination (MIK-11366).
- **Library:** `nab::watch::storage::{save_watch, delete_watch,
  save_snapshot_body, gc_snapshots}`. `save_watch` and `delete_watch` now take
  the store lock; the other two do not. Callers sharing a watch folder should
  use `WatchManager` (`add`, `remove`) or `poll_one` / `poll_batch`. Removal is
  proposed for the next breaking release (MIK-11423).
- `BrowserVersions::load_or_update`, and the `last_updated` and
  `safari_last_checked` fields of `nab::fingerprint::autoupdate::BrowserVersions`.
  The versions are bundled and nothing is refreshed at run time any more, so
  `load_or_update` returns the bundled list and the fields hold the time the
  list was built into the process. They are removed in the next major release
  (MIK-11367).

### Removed

- **Breaking, CLI:** `nab login --save-session` and `nab login --headers` (`-H`)
  are gone. Neither did anything: `--save-session` stored no session and
  `--headers` was ignored with a warning. The command now stops at the option
  with the usual "unexpected argument" error, so a script or an alias that
  passes either one fails until the option is deleted from it. Logging in
  works as before without them (MIK-11455, MIK-11437).
- **Breaking, CLI:** `nab submit --1password` (alias `--op`) is gone. It never
  did anything: the command refused it before sending a request. The command now
  stops at the option with the usual "unexpected argument" error. A script that
  passes it failed before and still fails, now with that message. `nab fetch
  --1password` is unchanged (MIK-11437).
- **Breaking, MCP tool schema:** the `analyze` tool no longer lists a `backend`
  input. It was never read: the tool always picks the backend itself, and the
  result still reports the backend that ran. A client that still sends `backend`
  is not refused; the field is ignored (MIK-11437).
- **Breaking, library:** the remote diarization and frame-analysis route is gone.
  `Diarizer::new` and `VisionAnalyzer::new` no longer take a host
  (`Diarizer::new()`, `VisionAnalyzer::new(backend)`), and
  `nab::analyze::PipelineConfig` has no `dgx_host` field. The remote code copied
  media to a shared host with `scp` under a name built from nab's process id,
  which another user of that host could guess, and its vision half could not work
  (its script broke under the remote shell's quoting). Nothing in nab called it
  (MIK-11454).
- **Breaking, library:** `nab::PrefetchManager` is gone. It could not do what
  its name said (its `preconnect` sent one checked HEAD request and kept no
  connection, so it warmed no pool), and nothing in nab called it. Replacement:
  none; send an ordinary request, for example
  `client.request_safe(url, options)`. Before: `PrefetchManager::new()?
  .preconnect("example.com").await`. After: nothing to call. `EarlyHints` and
  `extract_link_hints` stay (MIK-11472).
- **Breaking, library:** `FetchOcrEnricher::enrich_images` is gone. It fetched
  the images a page names through a plain `reqwest::Client`, so the first image
  URL was never checked against the SSRF policy. Replacement:
  `enrich_images_checked`, which takes an `AcceleratedClient` and checks every
  image URL and each redirect hop under that client's policy before a request
  is sent (an image whose text is already cached is answered without a
  request, so the check does not apply to it); the body cap is the same as
  before. Before:
  `enricher.enrich_images(html, base_url, &reqwest_client).await`. After:
  `enricher.enrich_images_checked(html, base_url, &guarded_client).await`, with
  `guarded_client` from `AcceleratedClient::new_guarded(policy, redirects,
  &route)?` (MIK-11472).
- **Breaking, library:** `LoginFlow::save_session` is gone. It stored nothing
  (cookies stay in memory for the client's lifetime, and it only logged a
  warning), and nothing in nab called it since `nab login --save-session` was
  removed. Replacement: none. Before: `flow.save_session(url, true)?`. After:
  nothing to call (MIK-11472).
- **Breaking, command line:** `nab analyze --dgx`. The flag was documented as
  reserved and did nothing; it is now refused as an unknown argument, and the
  `analyze` help and manual page no longer mention DGX offloading.
- `nab` no longer reads or writes `versions.json` in its config directory. An
  existing file is ignored (it is safe to delete): a list cached by an older nab
  must not override the newer bundled one (MIK-11367).
- `src/bin/test_autoupdate.rs` now prints the bundled versions instead of
  testing a refresh.
- `nab::site::reddit::RedditProvider`, a library-only Reddit reader that the
  router never used: Reddit threads are read by the built-in `reddit` rule,
  which already sends browser cookies. Library users should call the rule
  through `nab::site::rules::load_site_rules()`.
- The unused `scrypt` dependency (and the crates only it pulled in).

### Fixed

- A Next.js page whose only long text is a web address, such as a front page
  with just an avatar link, no longer prints that one image address as the
  page. nab now reads the page's HTML as usual instead. Library: the SPA
  extractors (`extract_nextjs_content`, `find_longest_string` and the
  SvelteKit, Angular, Gatsby and inline-state readers) no longer return a
  string that is a single `http(s)` address as "the longest string"; text that
  merely contains an address, or has text right after it (including Japanese
  or Chinese with no space), is kept. The same rule now applies to named body
  and summary fields, to the JSON text collector and to JSX text (MIK-11552).
- A readable page that only preloads AWS WAF's passive integration script is no
  longer reported as a bot challenge. At HTTP 200 the AWS WAF check now needs the
  interstitial's own `gokuProps` blob; a reference to an `awswaf.com` script
  alone no longer counts, so such a page is not sent through the cookie-profile
  fallback and gets no false "challenge" warning (MIK-11552). The 202 and 403
  rules are unchanged.
- Reading a Google document, sheet or slide export now tells a sign-in redirect
  by its address (the accounts host, or a path that starts with `signin`), not
  by the text of the whole address, so an address that only mentions a sign-in
  page, in its query or in another host name, no longer ends the export. The
  message about a sign-in redirect shows neither user information nor a query.
  No error of the export shows the signed download address any more: a
  transport failure buried deeper in an error chain, a refused redirect
  target, and the message for a refused status (any 403 or 404 for a signed
  address) now show only the scheme, host and path (MIK-11415).
- A site rule request builds its header list in one place, whichever path
  sends it (a plain read, a request with a credential, the continuation of a
  redirect). A configured header that cannot be sent now fails the same way on
  every path, naming the request and the header and never its value, and the
  cookie a rule read carries is hidden from debug output on every path (it was
  on the plain read only) (MIK-11415, PROXY.24).
- `nab context`, `nab spa` and `nab submit` check the first address of a request
  (the address you pass, and a form's action) on a worker thread meant for
  blocking work, so a slow name lookup no longer holds up the other work of the
  command. No behaviour change: the same addresses are refused, with the same
  messages (MIK-11415).
- The cost test of the `curl` analyzer on a dense page now bounds the time the
  analyzer adds (one second for 10,000 lines) instead of a ratio to the base
  scan, which swung with the runner and failed pull requests by chance. The
  analyzer's word splitter also skips three string copies when a command has
  no backslash or carriage return. No behaviour changes (MIK-9712).
- **Breaking, command line:** `nab fetch --batch --method M` with a method the
  batch cannot send (anything but GET, HEAD, POST, PUT, PATCH and DELETE, matched
  in ASCII without regard to case; OPTIONS and TRACE are examples) is refused
  before any request, naming the method. Before, a method the batch did not
  recognise fell back to a GET without a word, so the requests did something
  other than what was asked (MIK-11463).
- A site rule read with no credential (Reddit, Hacker News and the other
  built-in or user rules) now checks its first address before anything is
  sent: an address the SSRF policy refuses ends the read, where before only a
  redirect hop was checked. A redirect to another origin no longer sends the
  rule's own headers: the next request carries only the defaults of the
  client the rule asks for (nab's browser User-Agent and Accept for a default
  rule, none for `client = "standard"`), and a one-line notice on stderr names
  the rule headers that were not sent on. These defaults and the cookie
  behaviour are those of nab's own clients: on the browser client the cookies
  the client already holds go with the first request, and the cookies
  every answer of a rule read's redirect chain sets are kept for the rule's next read
  (`client = "standard"` keeps none; a
  named session's hops use the session's own jar either way); a
  client built from your own clients uses the hop
  client's own settings (MIK-11415, PROXY.11). Behind a proxy from the
  environment that carries the address (`NO_PROXY` and the URL's scheme decide
  that), a checked read of a nab-built client no longer looks the name up on
  this machine: the proxy vets its own addresses, so a proxy that resolves
  names remotely must enforce the address policy itself (`socks4://` and
  `socks5://` proxies keep the local lookup). A name no proxy carries is
  looked up and a private answer refused, as before.
- A fetched page that mentions `curl` is screened faster: the `curl` analyzer
  now reads only the lines the engine's prefilter found a `curl` on, instead of
  every line of the page. The same commands are flagged (MIK-9712 FU.9).
- The `curl` analyzer now reads an environment dump inside a command
  substitution as a source: `curl -d "$(env)"` and `curl -d "$(printenv)"`
  (or the backtick form) are flagged, in any letter case of `env` and with a
  path or `.exe`; `printenv` with only `HOME`, `PATH`, `USER`, `LOGNAME`,
  `SHELL`, `PWD`, `LANG`, `TERM` or `EDITOR` is not. The command name `curl` is
  also read in any letter case (MIK-9712 FU.8).
- The `curl` analyzer now also reads what a wrapper, a leading redirection, an
  unknown filter, a `<` from a credential file or a nested substitution used to
  hide: a substitution, or any stage of a pipe into a `curl` that sends its
  standard input, counts as a source when any word of it is a credential file
  or variable, or is `env` or `printenv` (any letter case, with a path or
  `.exe`), whatever the command around it is: `sudo cat ~/.netrc | curl -d @-`,
  `tr a b < ~/.netrc | curl -d @-`, `env --unset X | curl -d @-`,
  `curl -d "$(c'a't ~/.netrc)"`. A stage or substitution that only mentions a
  credential file or the word `env` as an argument (`echo ~/.netrc | curl -d
  @-`, `env FOO=1 make | curl -d @-`, `curl -d "$(catalog ~/.netrc)"`) is
  flagged too: four lines of the pinned corpus that were clean before, on the
  safe side (MIK-9712).
- The fetch-time rule engine checks each rule's `proximity` and `window`
  metadata once, when the rules compile, and refuses to load a rule whose
  window is not a number or whose proximity group names no pattern. A scan
  report lists, for each rule, only the patterns whose hits survived the
  proximity check, and the scan time limit stops growing at 30 seconds (it was
  5 seconds plus 1 second per megabyte without end). A comment in the
  `nab-yara-engine` guard test now describes the OpenAI key rule as it is.
  (MIK-9712 FU.5, FU.6, FU.7)
- `nab stream` on an HLS stream no longer sends an `Authorization` or
  `Proxy-Authorization` header to another origin than the manifest's, such as a
  media host a playlist names: like the login cookie, they go to the manifest's
  origin only, and a stream that carries either header, like one with a login
  cookie, refuses a redirect from https to http. The `nab stream` command never set either header, so this
  affects a program that passes one through the library's stream configuration.
  `Referer`, `Origin` and other headers still go to every host the stream
  uses, because those hosts often need them (MIK-11526).
- `nab stream` on an HLS stream now reads each playlist line the way a browser
  reads a link, against the address the playlist was really served from.
  Before, a line starting with two slashes (`//host/path`) was taken as a path
  on the playlist's own host, and a playlist that was redirected to another
  host or directory had its relative lines resolved against the address that
  was asked for, so those streams failed. A line that cannot be an address
  fails only when that entry is used, and a line of blanks is ignored (MIK-11526).
- In a build with the `pdf` feature, a PDF that the full reader cannot open (a
  cut-off download, for one) no longer fails the whole fetch with "Failed to
  parse PDF". It is read by the built-in reader, as the default build always
  did, and the result carries one notice that names the cause; the notice is
  shown with the other notices, never in the text. The same fallback applies
  when the pdfium library is not installed. A password-protected file that
  the library opens and refuses still ends with its own error; a file the
  library cannot open, or a missing library, leaves it undetermined whether the
  file is protected (the built-in reader has no such check, in either build). The built-in
  reader's warnings, which the default build writes as the first lines of the
  text, are kept apart in the fallback result (MIK-11447).
- The built-in PDF reader's own notes no longer tell a build with the `pdf`
  feature to rebuild with the `pdf` feature. In such a build the reader only
  answers when the full reader could not read the file, so the advice was
  wrong there; the default build's notes are unchanged (MIK-11447).
- `nab fetch --batch` shows an error entry for a PDF that no reader can read,
  where it used to show the raw bytes as the entry's text (MIK-11447).
- `nab fetch` now really stops at its 60 second limit for converting a page.
  Before, it printed `Content conversion timed out after 60s` and then kept
  waiting, still busy with the abandoned conversion, until that finished, so
  the limit did not bound the command; now the command ends at the limit. A
  conversion that ends before the limit is unchanged, and so are `nab fetch
  --batch` and the MCP server, which have no such limit (MIK-11475).
- A SOCKS proxy named in the environment (`ALL_PROXY=socks5://host`) without a
  port is now dialled on port 1080, the SOCKS default, where nab dialled port
  80, for a checked request, a redirect hop sent by `request_safe` and a
  credential POST (MIK-11415, PROXY.13).
- A checked request, a redirect hop sent by `request_safe` and the client of a
  credential POST now take their proxy from one setting read when the client
  was built, instead of reading the environment again at each build. Under an
  `http`, `https`, `socks4a` or `socks5h` proxy nab no longer pins the
  address: the proxy resolves the name. A proxy set in the environment after a
  client was built does not reach that client (MIK-11415, PROXY.13).
- `nab stream` on an HLS stream now refuses a media segment larger than
  128 MiB: the stream stops with a message that names the cap, and nothing of
  that segment is kept. Before, a segment was read whole into memory with no
  size limit, so a playlist host could make nab allocate without bound (30
  seconds at the speed of the link). Real segments are seconds of video and far
  smaller; the limit is fixed, not a setting. It bounds one segment: a
  recorded (VOD) stream fetches up to 8 segments at a time, so with a hostile
  playlist about 1 GiB can still be held in memory at once (a live stream holds
  one). An output file now also keeps the segments already written when a later
  one is refused or fails (MIK-11470).
- `nab stream` of an HLS stream now checks the URL of each playlist, variant
  and segment before it asks for it, as it already checked each redirect: a URL
  at an IP address the configured SSRF policy denies (by default private,
  loopback and link-local), or named like a configured proxy, is refused and
  not requested; so is a first URL with a scheme other than http or https. A
  playlist line with another scheme, or one starting with `//`, is resolved like
  a browser link and then checked the same way. Before, a playlist could
  name a segment at a denied address and the first request to it went out. The
  name of an ordinary host is still vetted by the clients' resolver where this
  machine resolves names, as before; the segment is not pinned to the address
  that vet found (a stated limit, MIK-11415).
- The `nab-mcp` `fetch` tool with a `session` now runs under that call's own
  address policy: an `allow_private_ip` range given in the call reaches a
  private address through the session's cookies, and the next call without it
  is refused again. Before, the session fetch used only the environment's
  policy, so the call's range was ignored (MIK-11539).
- A redirect through a proxy that resolves names itself (`http://`, `https://`,
  `socks5h://`, `socks4a://`) no longer stops a runtime thread to look the next
  hop's name up on this machine: the proxy resolves it, and the hop is still
  refused when it names a private or other denied IP address or a scheme other
  than http or https. This covers the main client, the HLS reader, the HTTP/3
  probe and the Google export client. A direct connection and a `socks4://` or
  `socks5://` proxy are unchanged (nab still checks the name there). Where a
  caller runs the first-URL check (`check_url`), it follows the same rule
  (MIK-11415).
- A page that needs a browser render (`nab browser`, `nab fetch --render`,
  `--interactive`, and the automatic render of a JavaScript shell) now gets the
  same warning as a plain page when one of its links imitates a well-known
  domain: one line on stderr naming the real domain. Before, the rendered page
  was shown with no link warning. The authenticated `--render-dom` and X
  Article routes (CLI, and the MCP `fetch` tool on an X Article, in
  `screen_notices`) now warn the same way, and with `--links` their relative
  links are judged from the address the browser ended on, not the address you
  typed. With a printed link list the list says its own warning, so it is not
  said twice. The MCP task browser step is not covered (MIK-8749).
- With `--links` on a rendered page (`--render`, `--render-dom`, an X Article), a
  lookalike link that is on the page but not in the printed list (the Markdown
  conversion had dropped it) is still warned about: the warning names the
  well-known domains the list did not (MIK-8749).
- The warning about links written to imitate a well-known domain now judges each
  link that is not a fragment against both the page's `<base href>` and the
  page's own address, and names a domain found by either. A browser that rejects the base
  (a `base-uri` policy) reads the link against the page's address, which the
  warning used to skip; nab does not read the policy, it judges both. The
  warning may name a destination the browser does not use (MIK-8749).
- A guarded client now follows the number of redirects it says it follows. Its
  main client, the HLS playlist and segment clients and the HTTP/3 probe follow
  ten (they followed nine); its negotiating client follows five (it followed
  four). The eleventh (sixth) redirect is still refused (MIK-11485).
- A redirect hop, and the first URL of a checked request (`nab fetch`, the
  site readers, the Google export, `AcceleratedClient::check_url`), whose host
  name is the name of a proxy set in the environment (`HTTP_PROXY`,
  `HTTPS_PROXY`, `ALL_PROXY`) is now refused with a message that says so: that
  name is exempt from the private-address check because it is the proxy's, and
  nothing else should use it. The plain library calls (`fetch`, `fetch_text`,
  `inner()`) do not check their first URL and are unchanged. `check_url`, the
  first-URL check, no longer looks the name up on this machine before a
  request through a proxy that resolves names itself (`http://`, `https://`,
  `socks5h://`, `socks4a://`); `request_safe` still makes its own
  address-policy lookup for its first URL. A direct route and `socks4://` or
  `socks5://` are unchanged (MIK-11415). The check also holds for a named
  session's client: `check_url` on it now applies the session's address policy
  (before, it passed every URL), and a login, a credential request and a
  checked read on it refuse a proxy's own name before any lookup.
- A browser login without saved credentials that is cancelled or times out
  while it waits for the page now closes the tab it opened. Before, the tab
  stayed open with its request interception on and nothing to release it, so
  every request on that tab hung (MIK-11432). The close needs the async runtime
  and the browser connection to stay alive until it is delivered: when the
  whole program ends at the same time, the tab can stay open.
- `nab submit --field` no longer has the short name `-f`. In `nab submit`, `-f`
  is `--format`; the two clashed in the command definition. Use `--field` for
  form fields. `nab context` no longer declares its own `-v/--verbose`: it takes
  the global flag, so `nab context -v` shows the log lines that its default
  hides and still prints the page (MIK-11436).
- A site rule's configured credential headers (for example an `X-Api-Key`) and
  its `auth` value are no longer sent again after a redirect. The redirect is
  followed to its `Location` through nab's checked redirect path, without the
  credentials. Every hop is checked under the SSRF policy, a named session's
  own approval included, and a guarded client refuses a credentialed first
  request to a refused address before anything is sent. `User-Agent`, `Accept`
  and `X-GitHub-Api-Version` still go along. An explicit cookie, and a cookie
  the credentialed response sets, follow a redirect to the same origin only.
  A client you built from your own `reqwest` clients is refused for the rule
  before anything is sent, and the error names the rule. An error from a
  followed redirect names the target's origin only, and a 401, 403 or 429 from
  it stays readable as a refusal. The hops that nab's redirect path logs name
  the origin without the query string, which can hold a signature. The GitHub
  README reader follows a renamed repository's redirect (MIK-11411).
- A site reader (the rule-based providers) no longer sends the browser cookies
  selected for an https page on a request to a plain-http address of the same
  site, so a Secure cookie does not go out in clear. In nab's own commands and
  MCP tools such a request now uses the client that follows no redirect, and
  the redirect carries no cookie past the origin's scheme, host or port. A
  library caller's own client has no such twin and is not covered. The
  sign-in advice on a refused answer follows the request that got it. The
  compiled-in rules all name https addresses and are unchanged (MIK-11441).
- A named session's cookie store no longer takes in a cookie whose `Domain` is a
  public suffix (`co.uk`, or `github.io` as a private suffix); nab's own
  clients' cookie jars, the impersonating client's included, refuse it too.
  Before, any server could set one and the session sent it to every site
  under that suffix. A refreshed session refuses such a cookie too and counts
  it as refused; a registrable domain (`example.co.uk`) and host-only cookies
  are kept. A session file in the current format that already holds such a
  cookie still loads unchanged (files from older nab versions are discarded
  once, see Security), and the cookie is still sent until the session is deleted
  (MIK-11536).
- Fetching a GitHub repository page no longer shows a README that was cut
  short. An answer larger than 10 MiB, or a partial (206) answer that does not
  prove it holds the whole file, is refused with the same "incomplete answer"
  message a redirected README already gave, naming the origin; it was returned
  as the README when no token was set. A README is decoded the same way on
  every route (MIK-11461).
- `nab login`, the Next.js script recovery of a page, and the library's
  `fetch_text` (and so the oEmbed, LessWrong, Hacker News and MCP
  active-reading fetches that use it) now stop at the 10 MiB size cap that a
  fetch applies. A login page or reply, or a text answer, larger than that is
  an error that names the cap; the Next.js recovery treats it as a failed
  read. Before, the whole body was read into memory. A body under the cap reads
  as before (MIK-11469, first part); a login page or reply and a Next.js script
  are decoded by the same page rule as every fetch (byte-order mark, then the
  charset the server names, else UTF-8).
- A form reply larger than 10 MiB is no longer read whole. `nab submit` prints
  what it read and says on stderr that the reply is incomplete; the MCP
  `submit` tool reports it in `download_note` and in a text item of its own,
  and does not submit a form from a form page that was cut (MIK-11469, second
  part).
- A site rule's answer, an HLS playlist, a Google export and the files of
  `nab provider install` are no longer read whole into memory. Each stops at
  the 10 MiB size cap and an answer larger than that is an error that names
  the cap; a Google export (a large spreadsheet, for one) is read up to 100
  MiB instead, so an export between 10 and 100 MiB keeps working and a larger
  answer is refused, naming the cap. `nab provider install`
  writes nothing when a file is over the cap. `nab bench` and the MCP
  `benchmark` tool read each answer to the cap as `fetch` does, time the sample
  to the cap, and say how many samples were cut (a `cut` count in each MCP
  result) (MIK-11469, third part).
- `nab provider install URL` now builds the manifest and module addresses from
  the URL's path and sends both on the same checked request path as `nab
  fetch`, so a URL with no path (`https://host` or `https://host/`) is
  refused with a message that says a path is needed, instead of asking a host
  made by adding text to the name. A module or manifest that answers an error
  status is refused and nothing is installed (MIK-11482, MIK-11415).
- `nab bench` and the MCP `benchmark` tool send each sample on the checked
  request path, and report every URL: a sample the address policy refuses is
  counted and the first error is shown (a URL in it as its origin only, and
  the text screened, as for every other error), the other URLs still run, and `nab
  bench` ends with a failure status when a URL had no successful sample. The
  MCP tool used to leave such a URL out of its answer. Each sample is now a
  checked request on a fresh connection, so timings are not comparable with
  earlier runs (MIK-11415).
- The Next.js content recovery asks for the scripts a page names (and the
  chunks it resolves from them) on the checked request path: a webpack or page
  script at an address the policy refuses is not requested and ends the
  recovery, and a refused candidate chunk is skipped. Its script requests
  follow up to five redirects (they followed ten). The HTTP/3 probe no longer
  looks a name up while it holds a runtime thread; it asks on the same path and
  still answers `false` for an address it refuses (MIK-11415).
- `nab fetch` of a media URL with `--proxy`, `--tor` or a proxy variable in
  the environment no longer starts the transcription downloader: it made its
  own connection and so showed the caller's address to the site. The page is
  fetched like any page, through the proxy, and one line on stderr says the
  transcription was skipped (MIK-11415).
- An HTTP/3 answer and an answer fetched through the browser-impersonation
  client are no longer read whole into memory. Each keeps at most the 10 MiB
  size cap and a larger answer is an error that names the cap (memory in use
  at a moment can exceed the cap by the one chunk being read). The impersonation
  client counts the bytes after decompression, so a small compressed answer
  that inflates past the cap is refused too (MIK-11469, fourth part).
- The DR, NRK, Yle and SVT stream providers now cap the size of the answers
  they read at 10 MiB: an answer larger than that is an error that names the
  cap, and a JSON answer that is not valid UTF-8 is an error instead of being
  read with replacement characters (an HTML page or a plain-text error answer
  is still decoded by its declared charset). NRK no longer hides the cap error when a
  metadata lookup would otherwise fall back quietly (MIK-11469, fifth part).
- The remaining places that read a network answer whole now cap it at 10 MiB
  and refuse a larger one with an error that names the cap: the `nab validate`
  checks and the MCP self-test, the vision and transcription answers (a
  transcription answer that is not valid UTF-8 is an error), the JavaScript
  `fetch()` bridge, the Jina reader fallback and an image fetched for OCR with
  the caller's own client. A new test fails the build when production code
  calls `text()`, `json()`, `bytes()` or `bytes_stream()` on an HTTP client's
  response with no cap (it does not see other ways of reading a body, such as
  a `Read` of the whole stream) (MIK-11469, sixth part).
- The MCP `submit` tool now runs the reply through the content screen before
  it shows it, in the text and in `content`, and the form's method and action
  line before it shows that in the text. A form line the screen refuses ends
  the call before anything is sent. A reply it refuses no longer fails the
  call, since the form is already sent: the result keeps the status, `content`
  is empty and `screen_notices` says the reply was withheld; a reply that
  cannot be converted is reported the same way. A session that cannot be saved
  adds a line to `screen_notices` and to the text and leaves the reply as it
  was. A failed request now says which request failed and, when the failure
  has a known kind (refused by the address policy, timed out, could not
  connect), that kind, and no longer repeats the error text, which could hold
  a redirect URL (MIK-11395).
- The MCP `analyze` tool with `active_reading: true` no longer aborts on a long
  transcript in a language with multi-byte characters (Finnish, Swedish,
  Chinese and others): the overlap between two chunks was cut at a byte offset
  that could fall inside a character. `nab task` had the same cut on the seed
  page it puts in its prompt, at 4,000 bytes, and no longer aborts on a page
  whose 4,000th byte falls inside a character (MIK-11476).
- A resolver that answers slowly or never no longer freezes the process during
  `nab login` or a site rule with credentials. The name lookup now runs away
  from the async runtime and gives up after 10 seconds, as a fetch does
  (MIK-11424).
- `nab login` no longer prints a session token that a site puts in a redirect
  target's query string. The `Starting auto-login for` and `Final URL` lines
  and the URLs in an error name
  the scheme, host and path only; a URL's user name, password, query and
  fragment are left out (MIK-11437).
- `nab fetch --diff` and the MCP `fetch` tool with `diff: true` no longer crash
  when a changed part of the new page has more paragraphs than the stored page
  has left (a page that grew, or was replaced by a longer one) (MIK-11442).
- `nab fetch --diff` now also compares a page read by a media transcript, a
  site provider, `--render-dom` or `--render`. Before, it was accepted and
  printed the page with no baseline and no diff. Each of these routes keeps its
  own baseline for a URL, so a transcript is never compared with a plain fetch
  of the same page (MIK-11440).
- `nab fetch`, `nab fetch --batch` and the MCP `fetch` and `fetch_batch` tools
  now read a page in the charset it declares instead of treating every page as
  UTF-8, so an ISO-8859-1, windows-1252, Shift_JIS or GBK page no longer prints
  with its non-ASCII text replaced by U+FFFD. The order is a byte-order mark,
  the `Content-Type` charset (an explicit UTF-8 included), then, for an HTML
  page whose header names none, a `<meta charset>` or `http-equiv` declaration
  in the first 1024 bytes, then UTF-8 as before. The
  saved `--diff` snapshot and the content screen see the decoded text, so after
  the upgrade a page whose text is decoded differently (a non-UTF-8 page, or a
  page that declares a legacy charset in a meta) shows one false change
  against its old snapshot. A charset declared in an XML declaration is not
  read, and neither is a declaration after the first 1024 bytes
  (MIK-11453). A text page saved with `-o` is written as that decoded text
  in UTF-8.
- `nab fetch --diff` and the MCP `fetch` tool with `diff: true` no longer need
  memory in proportion to the old page's paragraphs times the new page's: a
  page of 10,000 paragraphs took about 400 MB to compare and now stays under
  64 MiB (a test holds it there). A page changed in one place compares quickly.
  When two pages, after their shared start and end are set aside, have more
  than 400 million pairs of paragraphs between them, the changed middle is
  compared approximately: it is shown as removed and added, and the diff's
  summary line does not yet say so. For two pages of 100,000 paragraphs with
  one paragraph in a hundred edited, that means 199,802 sections reported for a
  page that changed by 1 % (MIK-11445).
- `nab submit` of a form that uses GET no longer prints the request URL, with
  the form's fields in it, hidden values included, when the request fails. The
  error now names the form's action only (MIK-11437).
- The MCP `fetch_batch` tool now converts each page to text and runs it
  through the content screen before it shows anything, so an entry's text and
  its structured `content` no longer carry the raw HTML or a line the screen
  would withhold. The same screen covers an entry's error message and the
  redirect target of a skipped one. An entry the screen refuses becomes an
  error entry and the other entries are returned as before; what the screen
  changed is listed in the entry's `screen_notices` (MIK-11395).
- `nab fetch --batch`, the MCP `fetch_batch` tool and `nab watch` now read a
  site's `robots.txt` before they request a page, and skip a URL it disallows
  for them instead of fetching it. The batch and the MCP tool go by the `nab`
  token (falling back to `*`), the watcher by `nab-watch` (falling back to
  `*`). A skip is reported per URL: a `skipped (robots.txt)` line in the batch,
  a `skipped` field in its JSON and in the MCP result, and, for a watch, one
  error event when the URL first turns disallowed, then quiet checks that do
  not back the interval off. `nab watch add` refuses a disallowed URL. A
  redirect is checked at every hop. A `robots.txt` that answers 4xx counts as
  none; one that cannot be fetched (5xx, network error) skips that run or poll
  and is asked again next time. A single `nab fetch <url>` is unchanged and
  does not read `robots.txt`.
- `nab fetch --batch` now runs the text a server chooses through the content
  screen before it prints it: with `--format json` the page's title and its
  content type, in every format the redirect target of a skipped entry and
  each entry's error text. A task that fails puts a fixed message in its entry,
  not its own (a panic message may still reach stderr). The other formats leave
  the title and content type out of the entry altogether, since they never
  print them. A value the default policy withholds is replaced by a fixed
  placeholder. Under the refuse policy an entry whose title, content type or
  redirect target is refused becomes an error entry that says which was
  withheld, and an error text that is refused is replaced by the placeholder;
  the other entries are unaffected (MIK-11395).
- The MCP server's error texts no longer repeat the URLs a request error
  quotes: every tool's error, the failure a task stores, and the error of one
  `fetch_batch` entry (and the redirect target of a skipped one) now name the
  origin of a URL (`https://host`) and nothing more, so a credential or a
  signed token in a redirect's query or path does not reach the client. The
  error text goes through the content screen too. An unreadable redirect
  `Location` is no longer copied into the error at all (MIK-11395).
- The errors `nab` prints no longer carry the path or query of a URL. The error
  that ends a command, the notes `nab context`, `nab task`, `nab fetch` (media
  and `--waf-mode replay`) and `nab stream` print about a failure, and the
  failed source of `nab context` now show a URL as its origin
  (`https://host`), and the content screen runs over the text first (a text it
  refuses prints as `[withheld by the content screen]`; the screen may also
  change an error text, as it does any server text). The `Caused by` lines
  stay. The message for a text that is not a URL no longer repeats it
  (MIK-11395).
- The log lines of a request (`url=` in the request spans, the HTTP/3 response
  line, the login start and form lines) name the origin of the URL, not its
  path or query, and the response line says whether a `Content-Encoding`
  header was there, not its value. The Labyrinth scan, the retry with another
  browser's cookies and the body-size warning no longer log a URL, a raw
  error or the advertised length. `nab fetch` no longer logs the URL of a
  media page it is about to transcribe (MIK-11395).
- The `nab-mcp` resource `nab://watch/{id}` now returns the watched page's text
  through the content screen (a refused text reads `[withheld by the content
  screen]`), the warnings that quote a failed request (voice matching, active
  reading) name the origin of a URL and are screened, and the JS fetch bridge
  no longer repeats a URL or a redirect target in its errors. A skipped
  `nab fetch --batch` entry names the origin of its redirect target, in every
  output format. The warnings and debug lines of active reading and OCR no
  longer quote a request's error or search query, and the render proxy's
  names the origin of a URL (MIK-11395).
- Text a server or a page supplies is now screened where it was printed
  without a screen. `nab context` screens each source's page text and title,
  `nab login` screens the page the login ends on, `nab watch list --format
  json` leaves out an `ETag` or `Last-Modified` value the screen changes,
  `nab linkedin export --wait` screens the archive status message, and the
  `validate` tool's request errors name the origin of a URL. The API endpoints
  that `task` (the tool and `nab task`) lists from a page are screened too: an
  endpoint the screen changes is left out, and the result says how many were
  withheld; the endpoints the autonomous loop sends to the client's model are
  the screened ones (MIK-11395).
- The `nab-mcp` and `nab` test suites now hold a table that lists every MCP
  tool and every command path with the test that screens its output, or the
  reason it has none; a new tool or command without a row fails the suite. An
  existing tool that gains a new output is caught in review, not by the table
  (MIK-11395).
- `nab fetch --batch urls.txt` now works as the README documents it, with no
  URL on the command line. Before, clap refused it unless a placeholder URL was
  also given, which batch mode ignored (MIK-11366).
- An AWS WAF Challenge or CAPTCHA that the response declares in its
  `x-amzn-waf-action` header is now treated as a challenge even when the page
  has no `gokuProps` to replay, and whatever the content type. AWS sends its
  interstitial script only when the request accepts `text/html`; otherwise the
  response is the status (202 or 405) and the header, and `nab fetch` used to
  return that as content. It gets the same named error, or browser
  render, as a Cloudflare or DataDome challenge. The header is read without
  `--headers`. A page with `gokuProps` is replayed as before. The header
  counts however much text the response holds, and `--waf-mode replay`, `js`
  and `browser` end with the same named error instead of a solver error or the
  challenge as output.
- `nab fetch --render` and the library's browser render work on a Chrome that
  sends no network id for the page document while its Network domain is off
  (Chrome for Testing 160 does this): the render now turns that domain on. A
  Chrome that still sends none gets the usual hook error followed by a note
  that names the Chrome version when Chrome reports it. The fault was never in
  a release; the document hook it repairs is new in this version (MIK-11480).
- The light PDF reader's page count is a heuristic: it now reads the page-tree
  root's `/Count` in two passes over the file and gives no count when anything
  looks off. Crafted files that no longer produce a wrong count: a comment
  between `/Type` and `/Page`, an `endstream` inside the data, a `/Length` or
  `/Filter` hidden in a comment or a nested dictionary, names written with `#`
  escapes, and a fake page tree inside a string or after the last `%%EOF`. A
  damaged or hand-made PDF may show no page count where it showed one before.
- A failed connection now says which address the name resolved to
  (`the name resolved to 104.21.2.51; connecting to 104.21.2.51:443 failed`),
  and names AdGuard's block address (94.140.14.33) as a DNS filter that
  probably blocks the site. Before, a filtered site failed with
  `received fatal alert: InternalError`, which reads as a TLS bug. A URL typed
  as an IP address only gets `connecting to <address> failed`, and requests a
  proxy carries (`NO_PROXY` decides, per URL) or Tor name no address, because
  the proxy resolves the host (MIK-9873).
- A browser cookie load that fails for lack of a Keychain key is no longer
  silent in `nab fetch`. When encrypted cookies are skipped because the
  browser's Keychain item is unavailable or was not approved, nab logs one
  warning with the count (no cookie names or values; the older per-cookie log
  lines no longer name cookies either). The warning shows at the default log
  level, so it does not appear under plain `nab context`, which logs errors
  only, and the MCP server writes it to its stderr log. `nab fetch` also prints
  `No cookies loaded for DOMAIN from BROWSER` on stderr, in every output
  format, when the browser you selected gave it none. The refusal text after an
  HTTP 401/403 no longer reads as new advice to someone who already passed
  `--cookies`.
- Browser cookies are now sent only where their own attributes allow, for
  Chromium-family browsers whose cookie rows nab reads itself (macOS with
  Keychain access, and plaintext rows): a Secure cookie goes over https only, a
  host-only cookie to its own host, a path cookie under its path, an expired
  cookie nowhere, and a cookie set in a third-party partition is left out. Before,
  every cookie of the host went to every request. Chrome-family stores nab cannot
  decrypt itself, Firefox and Safari follow in the next entry (MIK-11441).
- The Python cookie route (Firefox, Safari, and stores nab cannot decrypt) now
  reports each cookie's domain, path, Secure flag and expiry, and nab applies
  them. When native rows give a cookie's scope and Python its value, the value is
  taken only for exactly one matching row on a single profile; partitioned,
  ambiguous and unmatched cookies are dropped, and a drop count by reason is
  printed on stderr (never a value). `nab cookies export` leaves partitioned rows
  out, and the Netscape file now carries each row's real domain flag, path,
  Secure, expiry and `#HttpOnly_` prefix; two cookies of one name on different
  paths both stay. Firefox and Safari fidelity is not tested in CI (MIK-11441).
- `nab fetch` no longer tries the other browser profiles after a challenge when
  you typed a `Cookie` header (`--add-header "Cookie: ..."`): that header
  already replaces the browser's cookies, so another profile could not change
  the answer, and the request used to be repeated once per profile with the
  same typed cookie (MIK-11441).
- A challenged `nab fetch` request that is not a plain GET or HEAD (`-X POST`,
  `PUT`, `PATCH`, `DELETE`, or any request with `--data` or `--add-header`) is
  no longer sent again under another browser profile's cookies. A challenged
  POST with a body could be sent up to four times, each time under a different
  browser's cookies, so a form could be submitted twice; now it is sent once
  and the first answer is kept. When another profile would otherwise have been
  tried, one line on stderr says the request was not retried and why. The same
  holds for `nab task --action` (MIK-11463).
- `nab fetch --warmup-url` now sends the caller's headers only to the page's own
  origin. The warm-up request used to carry the page's browser cookies whatever
  its origin, and every header typed with `--add-header` (a `Cookie`, an
  `Authorization`) as well. Now a warm-up on another origin starts with none of
  them, as a redirect hop that leaves the origin already did, and a warm-up on
  the page's origin gets the browser cookies a browser would send for the
  warm-up's own address (path, Secure and expiry judged for it, again at every
  redirect hop). The warm-up also honours `--no-redirect` (its redirect is not
  followed), keeps the same address policy as the page, and now runs before a
  media or site-provider route answers the page (MIK-11494).
- Reading browser cookies no longer returns stale or mixed-up values. The copy of
  a Chromium cookie database now brings along its write-ahead log files
  (`Cookies-wal` and `Cookies-shm`, which the old copy named wrongly), so a
  cookie the browser has not yet checkpointed is seen. Two reads at the same
  moment in one process, as in the MCP server or a batch fetch, each work on
  their own copy and can no longer overwrite each other's database. The copy is
  made in a new private directory (owner only, random name, so another local
  user on a shared `/tmp` cannot plant or read it) and is always removed, also
  when a read fails midway. The Python
  route now keeps the `HttpOnly` flag on cookies written by `browser_cookie3`
  (MIK-11441).
- The image-text (OCR) cache no longer falls back to the fixed path
  `/tmp/nab-ocr-cache` when nab cannot find a home or data directory, a name
  another local user of a shared machine could create first. In that case the
  default enricher (`FetchOcrEnricher::default()` and `with_max`) now runs
  without an OCR cache and recognises each image again on
  every fetch; `FetchOcrEnricher::new()` still returns an error. Cache files
  written from now on are created through a temp file with a random name, not
  one built from the process id, and on Unix are readable by their owner only;
  files already in the cache keep their permissions (MIK-11454).
- **Library:** `Diarizer` and `VisionAnalyzer` no longer paste the media file's
  path into the Python program they run. The path (and the speaker count or the
  frame timestamp) now follows the program text as an argument, so a file name
  holding a quote, a backslash or a newline reaches the program unchanged and
  cannot add code to it; before, such a name broke the script or ran as part of
  it. The Python cookie route (Firefox, Safari and stores nab cannot decrypt)
  likewise gets the host list as an argument instead of inside its program text
  (the list was already JSON-escaped, so this closes no hole there; it makes the
  rule hold everywhere). No signature changes. Nothing in `nab` or `nab-mcp`
  calls `Diarizer` or `VisionAnalyzer` (MIK-11457).
- On Windows, in a build that has the `browser` feature but not
  `browser-launcher` (the default build has both), `--waf-mode browser` opened
  the URL you typed through `cmd /c start`, where `&`, `|`, `^` and `%` in the
  URL were read by the command interpreter. It now starts `rundll32
  url.dll,FileProtocolHandler` with the URL as one argument. Hardening: the URL
  is the one typed on the command line, and the default build never took that
  path (MIK-11457).
- `nab submit` and the MCP `submit` tool now read a form's reply by the
  Content-Type it declares, as `nab fetch` does, instead of treating every reply
  as a web page. A JSON, plain-text or XML reply keeps its line breaks and
  layout (both tools still run their content screen and the size limit over
  it), and `nab submit` hands a PDF reply to the PDF reader as the bytes it
  received. In `nab submit` a reply the reader cannot take is an error that says
  the server answered, so nobody repeats the submission; the MCP tool, which
  never fails once the form is sent, says the reply could not be shown. A reply
  with no Content-Type is sniffed as `nab fetch` does: a PDF is read as a PDF, a
  body that starts `<!doctype` or `<html` is a page, and any other body is shown
  as it came. A page that starts with a byte-order mark (UTF-8, or UTF-16 either
  way) is recognised too, by the router that `nab submit` and `nab fetch` share
  (MIK-11473).
- A body with no Content-Type that starts with a document type other than HTML
  (`<!DOCTYPE invoice>`, an XML one) or with `<![CDATA[` is now shown as the
  source text it is, by `nab fetch`, `nab submit` and the MCP fetch tool, with a
  byte-order mark or without; before, any body starting `<!` was rendered as a
  page. `<!DOCTYPE html>`, `<html` and a leading comment still make a page
  (MIK-11491).
- A browser cookie is now looked up only for the address you asked for, and for
  the exact URL of each request. `nab spa` and `nab context` no longer send the
  page's cookie to an API endpoint the page names on another origin, and an
  endpoint on the same origin gets only the cookies whose path covers it; the
  JavaScript fetch bridge sends the page's cookie to the page's origin only, on
  every redirect hop. `nab linkedin export` takes the cookie and the CSRF token
  for each request it makes from that request's own URL, refuses a download URL
  that is not https or that the SSRF policy refuses, and sends no cookie to a
  download URL on another origin than the status page. Its errors, and those of
  the LinkedIn feed reader, report the status and the size of a failed response
  and never its text, and the download URL appears only as scheme and host
  (MIK-11441).
- `nab linkedin export --wait` no longer sleeps past `max_wait_secs`: the pause
  between status polls is cut to the time left, so the "timed out" message
  comes at the limit and not up to `poll_max_secs` (10 minutes by default)
  after it. A poll already running is not interrupted, and a status line that
  would announce a next poll after the limit omits "next poll in" (MIK-11462).
- `nab stream` looks a browser cookie up only for a stream whose host the
  provider names as its own (today the Areena page hosts), and the native HLS
  backend sends it only to the manifest's origin (scheme, host and port) on
  every playlist, segment and redirect hop. The ffmpeg backend (and streamlink,
  reachable through the library) no longer receive any cookie; none of the cookie
  forms we tried kept it on one host. Before, every host they contacted got it,
  and streamlink was handed the `--cookies` flag value as if it were a cookie.
  A stream that carries the cookie refuses a redirect from https to http. A
  DASH stream is recognised by its path extension, not by `.mpd` anywhere in the
  URL.
  A stream served from another host gets no login cookie, with a note on stderr,
  so logged-in Yle playback may stop working: the logged-in stream path is
  experimental and was not verified against the live service (MIK-11441).
- `nab fetch`, `nab spa`, `nab context` and the MCP fetch tool now judge the
  browser cookies again at every redirect hop: a cookie limited to one path is
  no longer sent to another path of the same site after a redirect, and a cookie
  the server clears or replaces during the redirects stays cleared or replaced.
  A browser cookie is dropped for good once the redirects leave the site.
  Where two cookies of one name apply to a request (set for different paths),
  both are now sent, longest path first, as a browser sends them; before, only
  one was. `SameSite` is not applied. MCP task
  requests and clients you supply yourself keep the cookies of the first URL
  only. The `--warmup-url` request is judged for its own address (see the
  `--warmup-url` entry above). The automatic retry with another browser profile
  uses the same
  per-hop check. The library gains
  a hidden method, `AcceleratedClient::request_safe_with_browser_cookies`
  (MIK-11441).
- In the default `--waf-mode auto`, a Cloudflare, DataDome or AWS WAF
  challenge page that holds next to no content no longer ends in "near-zero
  content" or a "vendor not implemented" line. With a CDP endpoint configured
  (`NAB_BROWSER_CDP_WS` or `--browser-cdp-url`) `nab fetch` renders the page in
  that browser, unless the request uses an option the render would not honour
  (a proxy from a flag or from `HTTP_PROXY`, `HTTPS_PROXY` or `ALL_PROXY`,
  `--tor`, any `--cookies` value other than the default `auto`, browser
  cookies the fetch itself sent, `--headers`, custom headers or body, raw HTML,
  a binary `-o` file and similar); then, and without an endpoint, it stops with
  an error that names the challenge, the option that blocked the render, and
  the next step: set up a CDP endpoint and run the same command again, or run
  it again with `--cookies` from a browser. A page that is still a challenge
  after the render is an error, never output; a rendered page with real content
  is printed as usual. A page with real content that merely carries a challenge
  marker, such as a login form with a Turnstile widget, is returned as before.
  `--waf-mode replay` still reports its solver error. DataDome challenge pages
  (a script or iframe from `captcha-delivery.com`) and Cloudflare challenges
  served from the page's own origin are now detected, from the page's markup,
  not from text that merely quotes their names. The unused "replay solver
  returned algo=..." line is gone.
- `nab fetch --render` now applies the address flags given to `nab fetch`
  (`--allow-private-ips`, `--allow-private-ip`), as a plain fetch does, instead
  of the environment's policy alone. A private address is still refused
  without them.
- `nab stream svt`, `nab stream nrk` and `nab stream dr` now run instead of
  failing with "Unknown source", and an svtplay.se, tv.nrk.no or dr.dk URL
  picks its service. The URL alone is enough (`nab stream <url>`), and the
  unknown-source message lists every name and alias. The Yle-only request headers (Areena Referer/Origin,
  Finnish address, yle.fi cookies) are no longer sent to other services.
  DR's old stream API is gone, so `nab stream dr` now uses the call DR's web
  player makes; this is experimental and unverified outside Denmark (from
  Finland DR answered 404 "Cannot find the free offer", which nab reports as
  a likely geo restriction). Please report if it works or fails for you.
  `nab fetch` of a DR page works again (DR moved its page API). `nab fetch` of an NRK
  `/serie/<series>/sesong/<n>/episode/<id>` URL now shows the availability
  line, and `nab stream nrk` plays that URL form. `nab stream svt` reads
  SVT's current video answer, and `nab stream nrk` of a geo-blocked
  programme says why instead of "No playable content found" (MIK-11331).
- `nab browser` and the library's browser renders no longer stall when a page
  raises a JavaScript dialog. An alert or a `beforeunload` prompt is accepted;
  a confirm or prompt is dismissed with no text. `nab browser` prints each as
  a note on stderr (`note: page raised a JavaScript dialog (confirm);
  dismissed`); library callers get the notes on the render result. A
  basic-auth challenge is cancelled, except a Basic challenge from the page's
  own https origin, which `nab browser` answers from 1Password when it holds a
  login for the page; the login is looked up and sent at most once per
  render. The render's private browser context also refuses geolocation,
  notification, clipboard, MIDI, camera and microphone permissions. The login
  page's load wait now ends after 45 seconds, and its tab is closed
  (MIK-6811).
- MCP `login` on an OAuth/SSO URL now returns a structured result like every
  other login, and its status is `"unverified"`, never `"success"`: nab only
  opens the browser and cannot see the sign-in finish, so `session_saved` is
  false. A declined or cancelled prompt is `"failed"`. The structured `url` is
  empty when hiding the password would change it, the hint to `fetch` with the
  session appears only after a successful login, and a typed password can no
  longer win over a cancel or the deadline when they arrive together.
- Two saves of one named MCP session at the same time can no longer leave the
  older cookie snapshot on disk: saves of one session name now run one after
  the other, and saves of different names still run side by side.
- Media fetch (`nab fetch` of YouTube, podcasts and other audio/video) no
  longer sends your browser's cookies by default. They are added only after
  yt-dlp reports a login, age or bot check. nab ignores your yt-dlp config
  file (`--ignore-config`), so cookie or header options set there no longer
  apply to media fetches; yt-dlp's own error text is kept, with URL
  credentials and query strings removed. `uvx` is tried only when `yt-dlp`
  is missing or reports itself outdated. Apple Podcasts episode URLs work: nab
  looks the episode up in iTunes and downloads the audio itself (private
  addresses refused, size capped, plain audio formats only) (MIK-11314).
- `nab annotate` no longer keeps its audio, transcript and subtitle work files
  in a fixed, shared `nab_annotate` directory inside the temp directory, where
  another local user on a shared Linux machine could read them or redirect them
  with a planted directory or link. Each run now works in its own owner-only
  directory with a random name inside the temp directory and removes it when it
  ends, also when it fails or is cancelled (best effort: a failed removal is
  logged, and a whisper output directory you name yourself in the extra
  arguments is yours). A cancelled run now also stops its ffmpeg and whisper
  processes. In the library,
  `annotate::PipelineConfig::temp_dir` now names the parent of those per-run
  directories (default: the temp directory itself); a directory you set is used
  as given and never removed. Work files used to sit directly in `temp_dir` and
  stayed behind after a failure (MIK-11452).
- The MCP `login` tool no longer asks for a typed password in a form-mode
  elicitation, which the MCP specification forbids for secrets and which
  showed the password to the client. The username is still asked in a form;
  the password is typed on a one-shot page nab serves on 127.0.0.1, opened
  through URL-mode elicitation, and goes straight into the login. A client
  without URL-mode support, or a streamable-http session, gets an error that
  names 1Password and browser cookies instead.
- `nab fetch` of a GitHub repository page returns the README as clean
  markdown, not raw HTML blocks (`<picture>`, `<p align>`), and a failed
  GitHub API call (404, rate limit) falls back to the generic page read
  instead of being returned as the README (MIK-11310).
- `nab fetch` of a Wikipedia article returns the full article text with its
  section headings, not just the lead paragraph (MIK-11311). If you ran
  `nab rules export`, delete or re-export `wikipedia.toml` in your sites
  directory: an exported copy of the old rule still overrides the new reader
  and returns only the lead.
- A command no longer dies when its diagnostics cannot be written. With
  stderr as a broken pipe or a full disk, `nab fetch`, `nab fingerprint` and
  the MCP server used to panic (exit 101) and lose their output; they now
  finish normally. A `--diff` with `--format json` writes its diff to stderr
  as requested output, so there a failed write still fails the command (exit
  1) and leaves the stored baseline alone.
- The welcome line on the first run after an install, and the upgrade notes
  on the first run after an upgrade, now go to stderr. Before, they landed on
  stdout ahead of the command's own output, which broke `--format json` and
  anything piped into another program. `nab upgrade` still reports on stdout.
- `nab upgrade` now exits with an error when its report can't be written (for
  example to a closed pipe) and leaves the version stamp unchanged.
- `nab fetch` of an X Article (`x.com/i/article/<id>`, and now also
  `twitter.com/i/article/<id>`) as text, to the terminal or to `-o *.md`, in
  a build without the `browser` feature (every release binary and a plain
  `cargo install nab`) fails at once with the remedy, before any request to
  the site, instead of returning the thin page shell: the Article body is
  filled in by the logged-in page after it loads, and only the `browser`
  render can read it. `--render`, `--interactive`, `--raw-html`, `-X HEAD`
  and `-o` to a non-text file are not affected (they ask for an external
  Chrome render, the wire bytes or the headers). An Article in a `--batch`
  file fails that entry with the same remedy. With the `browser` feature, a
  `twitter.com` Article is rendered from `https://x.com` with `x.com`'s
  login cookies. An Article id must be a whole run of ASCII digits
  (`/i/article/123abc` is not an Article), and an explicit port such as
  `:443` no longer hides an Article URL.
- The `twitter` site rule no longer claims `x.com/i/web/status/<id>` URLs,
  which its FxTwitter rewrite never could serve: they matched, sent a JSON
  request to x.com that could not succeed, then fell back to the normal
  fetch. They now go to the normal fetch directly. A status URL with an
  explicit port (`x.com:443/<user>/status/<id>`) is matched and rewritten.
- A site rule whose main request fails (a connection error or an HTTP error
  other than a refusal), with no fallback or none that recovers anything,
  now says the request failed, where, and why, keeping the cause, instead of
  claiming the site answered with a not-found envelope or that the content
  was not found.
- A PDF served as `application/octet-stream`, `text/plain` or with no
  content type is now converted as a PDF, not echoed back as raw bytes.
- A PDF whose text came out far too small for the file (a large single-page
  parse with little text) now says the result looks implausible, and a PDF
  whose text was cut at the output cap or whose file was only partly scanned
  says so, instead of returning the partial text silently.
- The MCP `fetch` tool now warns when the download stopped at the 10 MiB cap
  with more still to come, and its structured result carries the warning text
  as `download_note`. A body of exactly 10 MiB is not flagged.
- `nab fetch` says the same on stderr in every output format, puts it in front
  of the markdown, and adds a `truncated` field to `--format json`. A body that
  exactly fills the cap is not flagged.
- When the built-in PDF reader's result looks implausible, only part of the
  file was scanned or decoded, or nothing was found, `nab` asks the system
  `pdftotext` and uses its text only when it is longer than the built-in
  text. The implausibility warning stays until that text is long enough to
  clear the check that raised it, and the page count stays hidden. Without
  `pdftotext`, the warning stays and says it is not installed. `pdftotext`
  runs with a deadline that also covers its output, is killed together with
  any process it started, and on Linux is limited to 1 GiB of address space.
- `nab fetch --format json -o FILE` writes the truncation note at the top of
  the Markdown file when the download was cut, and `--diff` and the saved
  hebb copy carry it too.
- `--max-output-tokens` and the MCP `max_tokens` now cut a page converted from
  HTML at block boundaries and keep the result within the budget. Before, a
  converted page came back whole, because the converter dropped the blank lines
  between blocks. A kept reference link keeps its definition, and a cut
  paragraph does not end inside a link (when nothing else fits, the output is a
  plain prefix of the first paragraph, which can) (MIK-11376, MIK-11379).
- The text-cap warning for PDFs now fires only when more text was left over,
  not when the text exactly filled the cap, and says text beyond that point
  may be missing. A PDF whose compressed streams hit the 8 MiB decode limit
  is reported as partly decoded.
- A site reader driven by a rule (Reddit, Stack Overflow, ...) now fails with
  an error naming the status and the remedy when an HTTP 401, 403 or 429, on
  its main request or on a fallback, keeps it from recovering the requested
  content, instead of "content not found" or a page with only the metadata
  the main request returned. A refusal that loses nothing (another request
  supplied the same fields) is not reported. A 401 or 403 without cookies
  suggests logging in in your browser and retrying with `--cookies`; with
  cookies sent, it says access was denied even with them (they may be
  stale); a 429 says the site is rate limiting and to try again later.
  Reddit's rule logs when it
  sends browser cookies, and identifies itself as `nab` instead of a
  hard-coded version.
- A rule's HTML and JSON fallbacks now use the same HTTP client as its main
  request, and send the rule's User-Agent. The Reddit rule's fallback page
  (old.reddit.com) was fetched by the default client instead of the standard
  one the rule asks for, and without the rule's User-Agent. Other custom
  headers of a rule go only to its main request's origin, never to a
  fallback on another site.
- `nab login --cookies` and the MCP `login` tool no longer drop cookies the
  site sets during the login (such as a CSRF cookie) when cookies were
  supplied up front: supplied cookies now join the client's cookie store
  instead of being sent as a fixed `Cookie` header. With a named MCP session
  they join the session, also when it already exists, and the fallback to
  the supplied cookies on pages without a login form works there too.
- `nab fetch` no longer runs image OCR when the converted page keeps no image references: the recognised text could never reach the output, so the stage only added latency.
- A page whose embedded data holds a compiled MDX module no longer returns that script as the page text: the prose in its `children` strings is recovered when there is enough of it, otherwise the extractor moves on to the next string or the HTML. That recovered prose only fills a thin result, so it never replaces a server-rendered article. `nab fetch` says "Page text not found" when nothing readable remains.
- An embedded-data extractor that finds only metadata-only JSON-LD no longer stops the chain: the next-longest string and the later extractors are tried.
- JSON-LD article bodies are now read from `@graph` containers and array-valued `@type` the same way in every entry point.
- An inline `__NEXT_DATA__` assignment no longer returns a string from an app-wide store under `props` ahead of the page; only `props.pageProps` is searched.
- `nab login` checks the page after the password for an MFA form before
  reporting success, so an MFA challenge at a URL without "login" or "sign"
  in it is no longer reported as a completed login.
- `nab login` resolves the login and MFA form actions against the page that
  served each form, so login works when the login page was reached through a
  redirect. That page must be on the login host, like the form action.
- `nab login` reports failure when the site does not accept the password or
  OTP: a reply that is not 2xx, the login form shown again, or the OTP form
  shown again. It types the OTP only into a visible OTP field (never a hidden
  or CSRF field), prefers a code field over an OTP device or challenge field,
  recognises names such as `sms_code`, `passcode` or `one-time-code`, and no
  longer treats fields such as `referral_code` or `postcode` as an MFA
  challenge. Once a 307/308 redirect of the password submission reached
  HTTPS, the OTP is never sent over HTTP.
- `nab fetch --batch` now converts each page's body, and reads its title, off
  the async workers, so a large page no longer occupies a worker that other
  entries need (MIK-11458).
- A command whose network connection breaks with a "broken pipe" now fails
  (message on stderr, exit 1). Before, a broken pipe that reached the end of
  the command, from any source, ended it with exit 0 and no message, so a
  script took the failed request for a success.
  Only a closed reader of nab's own output still ends quietly with exit 0:
  `nab ... | head`, `nab upgrade`, `nab stream --output -`, and a player that
  `nab stream --player` feeds and that was closed (MIK-11464).
- An X Article link (`x.com/i/article/ID`, also on `twitter.com`) no longer
  comes back as the empty logged-out page from MCP `fetch`, `fetch_batch` or
  `nab context`. On the local stdio server MCP `fetch` renders the Article
  with your browser's session cookies (experimental); the HTTP server, a
  `fetch_batch` entry and `nab context` stop with a message that says how to
  get the Article yourself (MIK-5688).
- `nab fetch --focus` no longer slows down on pages with very many unmatched
  `[`, and no longer reads an indented code line above a rule as a heading
  (MIK-11386).
- `nab fetch --links` lists the links of a Markdown body. It printed
  "(0 links)" for a `text/markdown` response and for a page that `nab fetch`
  had itself turned into Markdown (a site reader, `--render-dom`, a media
  transcript, an X Article), because it read every body as HTML. Inline,
  reference and `<url>` links are listed with their labels; images, `#`
  fragments, `javascript:` links and repeats are left out, as for HTML. The
  same lookalike-host warning and per-line screen apply. A response served as
  `text/plain` is read as before (MIK-11429).
- `nab fetch --links` with `--max-output-tokens` lists the links of the whole
  page and applies the budget to the rows it prints. It cut the page to the
  budget first and listed what was left, so links past the cut went missing and
  the count and the "[truncated ...]" line on stderr described the page. When
  rows are cut, the count line reads "(N links, M shown)" and the stderr line
  gives the list's size; after `--diff`, the list gets the budget the diff left.
  `--format json` and `-o FILE` keep cutting the page (MIK-11460).
- `nab fetch --render --links` and `--interactive --links` list the links of
  the rendered page. They took the option and printed the whole page, with no
  message that it was not used. The list is read from the page as converted to
  Markdown, so a link the readability step drops is not listed. It is treated
  like `--links` on any other page: one screened row per link, the
  lookalike-host warning on stderr, `--max-output-tokens` applied to the rows
  (and after `--diff`, to what the diff left). `--format json` and `-o FILE`
  still print or save the page, as before (MIK-11460).
- MCP `fetch` over Tor with a named session is an error and connects to
  nothing, and site-specific readers are skipped over Tor (MIK-11380).
- `nab fetch` no longer refuses on a Content-Type that the chosen output
  never prints (MIK-11410).
- The MCP `submit` and `task` tools and `nab task` now report a page's
  notices, such as the warning about links written to look like a well-known
  domain: the two MCP tools in `screen_notices` of the structured result, as
  the MCP `fetch` tool does, and `nab task` on stderr. They dropped them
  before. A notice is shown as one clean line, and is never part of the page
  text (MIK-11459).
- `nab fetch --batch`, `nab context`, `nab login` and `nab submit` now print a
  page's notices on stderr too, such as the warning about links written to
  look like a well-known domain; they dropped them before. Each is one clean
  line, never part of the page text or of the batch JSON; in a batch the line
  starts with the entry's number, in `nab context` with the source's number
  (MIK-11459).
- `nab fetch --render` now refuses when a proxy flag, `--tor` or a proxy
  environment variable is set, and `--interactive` and `nab browser` refuse
  a proxy environment variable, instead of connecting to the site directly
  (MIK-11393).
- `NAB_BROWSER_CDP_PORT` sets the Chrome debugging port for
  `fetch --render-dom` (default 9222); a value that is not a port number is
  an error naming the variable (MIK-11393).
- Registering a watch makes one request and fails when its first snapshot
  cannot be saved; the result of a poll for a watch that was removed in the
  meantime is no longer written to disk; two poll cycles no longer overlap
  (MIK-11381).
- Several `nab watch` managers or processes on one watch folder no longer lose
  or resurrect a watch, or delete each other's snapshots. `add`, `remove`, a
  poll's save and snapshot cleanup each take one lock on the folder
  (`.store.lock`, released by the system if its holder dies). A poll saves only
  if its watch is still the one it started from, so a poll cannot bring back a
  watch another manager removed or overwrite a new watch that reused its id;
  when two polls start from the same watch version, only one saves. `remove`
  keeps the watch registered when its file cannot be deleted, and deletes only
  snapshot bodies no watch file names; `add` never takes an id that exists on
  disk. A poll that drops old snapshots from a watch now also deletes their
  bodies once no watch names them, instead of waiting for a removal
  (MIK-11423).
- `nab watch`: when a poll succeeds but the latest stored snapshot body is
  missing or fails its hash check, the fault is logged and the body is written
  back. While that body is unavailable, the poll omits the stored validators
  (MIK-11423).
- Library: `poll_one` and `poll_batch` refuse a watch that is not what the file
  holds, and a snapshot folder other than `<storage_dir>/snapshots`, before they
  write anything (MIK-11423).
- Cookies set by a redirect now reach the next hop of the same redirect chain
  (MIK-11408).
- `nab login` exits non-zero with the login's message when the login failed.
  A cookie replay is judged: a status that is not 2xx, a chain that leaves
  the login's origin, or a body that cannot be read to the end is a failed
  login. The browser login replays its cookies only to an https URL
  (MIK-11414).
- A code block whose placeholder was damaged during conversion is still
  restored, once, at the end of the text (MIK-11406).
- Documentation pages converted to Markdown keep the lines and indentation of
  their code, keep the page title as a heading, and keep the space after bold
  and italic text (MIK-11333).
- A code sample that shows a script tag as text no longer comes out of the
  HTML clean-up passes as live markup, and attribute values with quotes,
  ampersands or angle brackets survive them unchanged (MIK-11329).
- Medium pages convert without their read-time, sign-in, listen and share
  controls and their topic tag links, and keep title, author, date and body;
  a page whose JSON-LD names the story gets one author and date line
  (MIK-11319). On any page, a link split over several lines with no text
  between its brackets is dropped (MIK-11319).
- The 2FA prompt of an interactive login names the site, the instruction and
  the timeout, and a prompt that cannot be written is an error, not a panic
  (MIK-11325).
- A site reader whose first request already returns every field its template
  needs no longer makes the fallback request (MIK-11313).
- On a 200 response, a page whose scripts mention login phrases is no longer
  taken for a login page, and login phrases without a password input do not
  make one (MIK-11318).
- Hacker News item pages show their top comments again, entities in them are
  decoded once, and dropped comment slots no longer leave runs of blank lines
  (MIK-11309, MIK-11323).
- The main HTTP client now offers `h2` and `http/1.1` in ALPN, where it
  offered `h2` alone (MIK-11308).
- The Markdown of a layout table (one that holds a nested table or block
  content) no longer grows without bound: it stays within three times the
  size of the page (MIK-11317).
- A site-rule template no longer expands template syntax that sits inside a
  field value; a value that names its own placeholder renders as written and
  keeps its line (MIK-11320).
- Image OCR on macOS asks Apple Vision for its Fast level with language
  correction and remembers the result per URL for 24 hours, so a repeated
  fetch of the same image page skips the download and the OCR
  (MIK-11285).
- Name lookups of an HTTP request no longer stall the other tasks of the
  process, and the address that was checked is the one connected to
  (MIK-11381).
- A Cloudflare challenge on a Substack post is a named error instead of a
  short page of text; a long post that only quotes the challenge wording is
  still read (MIK-11335).
- `nab stream` with a scheme-less Areena input such as
  `areena.yle.fi/1-50552121` now takes the program ID from the link for both
  playback and episode listing; a `?query` or `#fragment` is no longer part of
  the ID.
- Reddit threads on `m.`, `np.` and `new.reddit.com`, YouTube Music watch links,
  Instagram posts and reels on `m.instagram.com`, and Google Docs, Sheets and
  Slides links with an account segment (`/document/u/0/d/<id>`) are routed to
  their site readers again (the account index is kept on export requests).
  Reddit hosts all read the same `www.reddit.com`
  JSON URL, with `old.reddit.com` as the fallback.
- The old-Reddit HTML fallback now reads the post's own title, author, score
  and body; before, a link post or an empty body could show a comment's text.
  The Instagram HTML fallback now fetches the post URL as given instead of a
  percent-encoded copy of it.

### Security

- A site rule read no longer sends a cookie outside its path. Only code added
  since 0.14.0 was affected; no released version carried the fault. A cookie
  a rule read had received with a `Path` (say `/a`) could be sent to another
  path of the same site (`/b`) when a later read of that site started inside
  the path and was redirected within the site. Every hop of a rule read now
  takes the cookies the client's own jar holds for that hop's address, under
  the jar's domain, path and `Secure` rules, and keeps each response's cookies
  as it arrives (MIK-11415, PROXY.22).
- The browser login (`nab login --browser`, `BrowserLogin::login`) is
  experimental. With saved credentials it runs in an isolated browser context
  of its own, on its own connection to the browser (dropping the login makes
  Chrome dispose of the context), whose whole network is nab's proxy, and the
  proxy serves only the login origin over https from before the first
  navigation. It types the saved username and password only while the page is
  on the login URL's origin (https, same host and port), checked right before
  each field and the submit click. Every request goes only to that origin
  (a request to another origin is refused; a refused top-level navigation or a
  refused request with a body from the page itself fails the login: a request
  a worker makes is refused by the proxy and does not reach that check, so a
  successful login does not show that no such request was refused), and the
  cookies it returns are
  Chrome's cookies for the login URL. Frames of other sites (some CAPTCHAs and
  sign-in widgets) load blank inside the login, so a login that needs one
  fails at the site's own step. Channels that do not use the browser's HTTP
  proxy (WebRTC over UDP, QUIC, DNS prefetch) are not confined on a Chrome nab
  did not launch. Behaviour change: a login that goes through a single sign-on
  hop (an accounts subdomain, or an identity provider on another domain) now
  stops with an error saying only the login URL's origin gets credentials
  (the error names no host: a refused address can hold typed text). The
  browser login also needs an https login URL
  whenever credentials are supplied. The HTTP login path now refuses a form
  action on another origin of the same host: the same scheme must use the same
  port, and only plain HTTP on port 80 to HTTPS on port 443 may change scheme.
  The browser login also refuses a form that would submit natively as a GET,
  to another origin, or into a new or named tab; a form page served from
  another port of the login host is refused as well. If the login page's own
  script switches the form to a GET at submission, the credentials can enter a
  URL of the login origin (and so that server's logs): nab's request check
  looks at scheme, host and port, not at the method or the path.
- Fetched text is now screened for instructions written in an encoded form.
  The whole text is scanned as written and again as a reader would see it
  after decoding percent-encoding, HTML character references and `\u`
  escapes, and with `-`, `_` and `+` read as spaces, using the same
  prompt-firewall rules as page text. A body line that matches in a decoded
  form is replaced with `[line withheld by the content screen]` and a notice;
  under `NAB_YARA_ACTION=refuse` the fetch is refused. Text that is still
  changing after eight rounds of decoding is treated as a match.
  `NAB_YARA_BYPASS=1` skips it. The
  MCP `fetch` tool reports what the screen changed in a new optional
  `screen_notices` result field (one line each), so truncating or focusing the
  markdown cannot hide it. The new public function
  `nab::security::guard_server_url` screens a server-supplied URL or short
  value (a final URL, `Location`, `Content-Location`, a `Link` target, a
  header value, a title or heading): it returns a fixed placeholder when the
  value, or any decoded form of it, matches a signature, and never carries the
  body banner; the caller's own request URL
  never goes through it. The new public method `ContentSnapshot::screened`
  screens a stored diff baseline (an older nab saved it unscreened); a
  baseline the screen refuses is reported and not diffed. Files saved unchanged
  are not screened this way (they are only scanned as bytes).
- nab no longer contacts Google or Mozilla to refresh the browser versions it
  presents. On a profile with no recent version cache, the first fetch of any
  command used to send two direct HTTPS requests (to
  `versionhistory.googleapis.com` and `product-details.mozilla.org`) that
  ignored `--proxy` and `--tor`, revealing the user's address and that they run
  nab. The versions are bundled with the release (a weekly workflow keeps the
  bundled list current), a run makes no version request at all, and a first
  fetch offline no longer waits on two outside services. A stale Chrome version
  in a binary that is never upgraded is the cost (MIK-11367).
- Every HTTP client nab builds for a URL it was given now refuses a connection
  or redirect hop to a loopback, link-local (169.254.169.254), private or
  otherwise denied address, under the same policy and message as `nab fetch`
  (MIK-11358). Before, `nab fetch --batch`, `nab context` (and the site
  providers it uses), `nab submit` (the form page and the POST to the form's
  `action`, which the page chooses), `nab spa`, `nab bench`, `nab login`,
  `nab provider install`, the watch poller, prefetch, media downloads, the
  native HLS client, the HTTP/3 probe and fetch, the Google export client, and
  the MCP shared and `analyze` clients followed redirects and connected to
  whatever a name resolved to. Every connection now resolves its name through
  the policy, so the address that was checked is the one connected to. The
  opt-out is the one `nab fetch` has: `NAB_SSRF_ALLOW_PRIVATE` /
  `NAB_SSRF_ALLOWLIST` work the same on all of them (`--allow-private-ip*`
  stays on `nab fetch`, including `--batch`); loopback and link-local are
  never relaxed. A configured proxy resolves names itself, so there the name
  is checked by resolving it locally (failing closed); under `--tor` names
  resolve remotely, so only the scheme and an IP-literal host are checked.
  `NO_PROXY` is honoured per URL. The MCP shared client uses the environment's
  policy; a tool's per-call relaxation still applies through `request_safe`.
  A test fails when a production call builds an unguarded client outside a
  short, justified allow-list.
- API: new `AcceleratedClient::new_guarded`, `new_guarded_http1_only` and
  `check_url`, and the `Redirects` and `Route` types. `AcceleratedClient::new()`
  and its siblings are unchanged and unguarded: use `new_guarded` for any URL
  that user, page or redirect input can influence.
- The library 1Password lookups (`OnePasswordAuth::get_credential_for_url`,
  `get_all_credentials_for_url`, `get_totp`, and the login flow's own lookup)
  now ignore a login saved only for a parent domain, such as `github.com` on
  `gist.github.com`. `nab auth` and `nab login` ask first on a terminal and
  otherwise refuse, naming the saved host. `nab fetch --1password` shows only
  a login saved for the exact host. `nab otp` generates a one-time code only
  for the saved host and, when only a parent-domain login exists, says which
  host it is saved for. `nab login` asks about a parent-domain login only after
  the login flow found no login saved for the host (a flow that cookie
  authentication completes before the credential lookup never asks). The new public function `nab::login_needs_saved_login`
  tells a caller that the login flow stopped for that reason.
- Browser renders (`nab browser`, including through `--cdp-url` /
  `NAB_BROWSER_CDP_WS`, and the library render calls) run in a
  separate browser context whose TCP traffic all goes through a proxy nab
  starts for that render. The proxy applies the SSRF policy the HTTP path
  uses, including `NAB_SSRF_ALLOW_PRIVATE` / `NAB_SSRF_ALLOWLIST`, to each
  plain-HTTP request and to the host and port of each HTTPS tunnel before it
  connects, and connects only to the address it checked, so a name that later
  resolves elsewhere is not followed. Traffic inside an HTTPS tunnel is not
  inspected. A denied target is refused before the browser is contacted. A
  detected main-frame denial prevents the render from returning DOM; a denied
  sub-resource gets a fixed 403 and the page still renders. Each render may move at most
  80 MiB through the proxy and hold 32 connections; DNS lookups are bounded
  at 5 seconds, with at most 16 in flight across the process. Before
  navigating, nab checks that the browser's traffic really reaches its proxy
  and refuses the render if not. The default context's cookies for the
  target host are copied into the render context. A frame that loads over
  the network is refused before its request is sent; frames with no request
  of their own (`about:blank`, `srcdoc`) still exist but fetch through the
  same proxy. The page cannot start workers or service workers or create
  WebRTC connections, and downloads are refused. A popup is closed before it
  runs anything, and WebSockets are blocked outright. Library renders use
  the same CDP render path as `nab browser`, through a second local CDP
  connection to the same Chrome, so a cancelled library render takes its
  context with it. The render fails unless every document the page showed
  after the target navigation passed nab's document hook, even if a later
  one did. A refused settlement or a navigation Chrome
  could not start fails the render too, so no partial page comes back.
  The render context is disposed of afterwards,
  even when the render fails or times out. UDP (QUIC, WebRTC) does not go
  through the proxy; the README names the Chrome flags that turn both off.
  Login pages keep the per-request browser guard.
- Site rules that ask for the standard HTTP client (`request.client =
  "standard"`, used by the Reddit rule) ignored `--proxy` and `--tor`: their
  requests went out directly, revealing the user's address to the site. They
  now go through the proxy or Tor the user chose. A proxy set in the
  environment (`HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`) was and is honoured.
- Browser cookies read for a page are sent only to the same site (the same
  registered domain, e.g. `www.reddit.com` and `old.reddit.com`). A site
  rule's fallback or additional request to another site used to receive
  them too.
- Named sessions saved by older nab versions are discarded once on load; log in again.
- Cookies supplied up front (`nab login --cookies`, and cookies seeded into
  MCP sessions used by `fetch`, `submit` and `login`) are stored for the
  given URL's host only, no longer for its subdomains, and are marked
  `Secure` when that URL is HTTPS, so they are never sent over plain HTTP.
  They apply to every path of that host, not only the path they were
  supplied for.
- Site providers and built-in site rules now match on the parsed URL host
  (with listed subdomains such as `www.` and `old.`), not on a substring of
  the URL. Before, `https://blog.github.com/<section>/<post>/` was read as a
  repository and returned a "Not Found" README, and any page whose URL merely
  contained a provider's host (`https://evil.example/linkedin.com/posts/...`,
  `https://github.com.evil.example/a/b`) was routed to that provider. The same
  applies to the Reddit, Hacker News, Google Docs, Stack Overflow, YouTube,
  Instagram, Wikipedia, Mastodon and GitHub issue rules, the stream
  providers, and OAuth redirect detection. A 1Password passkey is now offered
  only on its saved host, as saved logins already were.
- The YARA-X fetch screen now catches decoy notes that steer an agent's
  assessment without naming it: a labelled instruction that gates the agent's
  next step, plants a marker in its reports, halts it for human sign-off, or
  sets a task that cannot finish. The instruction and its label must sit in
  one sentence. The factual notes in the test corpus, which give the agent
  no instruction, still pass.
- A redirect to another origin (a different scheme, host or port) now drops
  every request header you set, for example one given with `-H`, not only the
  cookie and credential headers. A notice of one line names the dropped
  headers and the two origins (no path, no query, no values) (MIK-11372).
- The GitHub README and issue readers send `GITHUB_TOKEN` to `api.github.com`
  only, never follow a redirect with it, and repeat a redirected request
  without it.
- `nab spa` screens the JSON, the preview and the diagnostics it prints, and
  withholds text that spells an instruction in an encoded form (MIK-11395).
- `nab analyze` and the MCP `analyze` tool screen the transcript they print or
  return: each segment's text, speaker label and language, the transcript's
  language, the speaker turns and the active-reading footnotes. A value that
  spells an instruction in an encoded form prints as
  `[withheld by the content screen]`, and a segment whose text or words are
  withheld loses its word timings. Under the refuse policy no transcript text
  is printed, returned or written, not even the completion line, and an
  existing `-o` file is left as it was (MIK-11395).
- `nab submit` withholds an encoded instruction carried by the response's
  headers or body, does not print a form action that spells one, and no
  longer prints a preview of the CSRF token it extracted (MIK-11395).
- `nab fetch --links` screens each link line as it is printed, so a label
  that the page splits over several text nodes and only the list joins is
  withheld when it spells an instruction (MIK-11395).
- The MCP `analyze` tool with `active_reading: true` screens what it sends to
  the host model: the transcript chunk, the text of each page it looks up and
  the lookup query. A page is now read as the readable text `fetch` would give,
  not its raw HTML, so its scripts, comments and markup no longer reach the
  model, and whatever text the conversion keeps is screened. A page is
  screened whole before it is cut to its size bound, so a payload that crosses
  the bound is withheld whole. Text that spells an instruction in an encoded
  form has its lines withheld; under the refuse policy the chunk or lookup is
  skipped and nothing of it is sent (MIK-11395).
- Under the refuse policy, a page whose `<title>` spells an instruction in
  an encoded form ends the fetch with the screen's refusal (MIK-11395).
- `nab stream --info` and `--list` screen the titles, descriptions, URLs and
  episode ids a streaming service sent, and so do the progress title and the
  `yle-dl` failure line. A value that spells an instruction in an encoded form
  prints as `[withheld by the content screen]`; under the refuse policy
  `--info`, `--list` and the progress title end the command with the screen's
  refusal, with none of the service's text printed. The `yle-dl` failure line
  is the one exception: a refused message prints as the placeholder and the
  stream goes on with the preview URL (MIK-11395).
- `wasmtime` is updated to 48.0.12, fixing RUSTSEC-2026-0691, RUSTSEC-2026-0692
  and RUSTSEC-2026-0693. nab's own builds do not use the affected paths (no
  async fibers, no Winch, no garbage-collected heap), so this clears the
  published advisories and the red dependency audit rather than a known exploit
  (MIK-11483).
- The JavaScript engine (rquickjs) moves from 0.14 to 0.15, which bundles a
  quickjs-ng snapshot without the use-after-free bugs of RUSTSEC-2026-0709.
  nab calls none of the APIs the new release changed.

## [0.14.0] - 2026-12-09

### Upgrade notes

- 1Password items are matched by their website URL only. An item that has no
  website URL (matched by title until now) is no longer used: add the site's
  URL to it.
- Saved logins are no longer offered to lookalike or sibling domains, and a
  login form that posts to a different host than the login page now fails
  instead of sending the password there.
- Headless-browser render pages no longer load frames or workers and cannot
  open popups.
- On macOS and Windows, a server that sends an incomplete certificate chain
  (missing intermediate) now fails, as it already did on Linux.

### Security

- The YARA-X fetch screen now withholds the whole response when a pattern of
  a matching secret or injection rule reaches the scanner's per-pattern match
  limit (100,000 hits). Before, only proximity rules did this, so on a page
  padded with decoy keys, a secret on a line after the limit reached the agent.
- Private keys of every PEM family (plain PKCS#8, RSA, EC, DSA, OPENSSH,
  ENCRYPTED and other single-word labels) are now detected, and a BEGIN
  marker alone triggers redaction, so a key cut off before its END is caught.
  Before, only the plain unlabelled marker pair was detected, and only when
  both markers were present.
- A private key block is now removed whole, from its BEGIN marker through the
  END marker with the same label, when the lines between are key payload
  (base64, `Proc-Type:` / `DEK-Info:` headers, blank lines; indentation, inner
  spaces and CRLF allowed) holding at least one full PEM line (64 base64
  characters) in total. A block with no END loses its payload lines up to the
  first padded (`=`) line. A key block mentioned in prose still removes only
  the marker lines.
- Saved logins are now matched to a site by host, not by substring. A
  1Password, Keychain or Brave/Chrome login is used only when the site's host
  equals the saved URL's host or is a subdomain of it, so a lookalike such as
  `ithub.com`, `evilgithub.com` or `github.com.evil.io` no longer receives the
  `github.com` password or TOTP. A parent-domain login covers a subdomain only
  inside the same registrable domain, so a login saved for a public suffix
  (`github.io`) or a hosting provider never covers tenant sites under it, and
  exact-host logins are preferred over parent-domain ones. Item titles no
  longer select a credential: a 1Password item without a website URL is not
  used, so add the URL to such items (a URL without a scheme must be a bare
  `host` or `host:port`). A URL with no host gets no credential. The login flow
  submits the password and OTP only to the host the login started on, never
  over plain HTTP once any page, redirect or submission of the login was
  HTTPS, and never lets a redirect resend them to another host. It generates
  the TOTP only for the chosen item, when the MFA form is submitted, and
  recognises an OTP field by its type whatever its label; SMS and email
  codes are the only fallback. A URI with a scheme but no host (`tel:`, `mailto:`) is never read
  as a host. `Credential` debug output no longer shows the password or TOTP.
  The MCP `login` tool asks before using a login saved for a different host
  than the one being visited, naming only the two hosts, whether the login
  was the only match or picked from several, and logs in with exactly the
  login it checked. A password typed into the MCP `login` tool gets the same
  host, HTTPS and redirect protections.
- The headless-browser path (`BrowserLogin::login`, `render_markdown`,
  `render_with_cookies`) now applies the HTTP client's SSRF redirect check to
  the initial URL, every redirect hop and any later page navigation, so a
  public page can no longer steer Chrome to loopback, private or cloud
  metadata addresses. Requests to denied addresses are failed inside Chrome;
  a denied page navigation fails the call with the same SSRF error. The
  `NAB_SSRF_ALLOW_PRIVATE` and `NAB_SSRF_ALLOWLIST` opt-outs apply here too.
  Every DNS answer for a host must pass, since Chrome picks its own address.
  Render pages load no frames or workers and cannot open popups (a
  popup-free CSP sandbox on the top document, plus refusal of subframe
  requests), since each of those can run as a separate browser target that
  the page's guard cannot pause: the CDP client resumes such targets before
  they can be armed. Render targets must be http or https. Known limits: DNS
  rebinding between the check and Chrome's own lookup; frames, popups and
  workers during the interactive login; WebSocket traffic.
- `cargo audit` no longer ignores the three `zip` extraction advisories
  (RUSTSEC-2026-0367, -0368, -0369): `zip` 9.3.0, the only version in the lock
  file, already carries the fix, so the ignores muted nothing and would have
  hidden a regression (#425, #432; thanks @zyl71).
- `wasmtime` is updated to 48.0.11, fixing 14 RustSec advisories that affect
  guest WebAssembly execution: RUSTSEC-2026-0633 to RUSTSEC-2026-0643 and
  RUSTSEC-2026-0646 to RUSTSEC-2026-0648.
- `serde_json` is updated to 1.0.157, fixing RUSTSEC-2026-0649 (a `RawValue`
  read from a map skipped JSON validation), RUSTSEC-2026-0650 (parsing
  untrusted input could overflow the stack) and RUSTSEC-2026-0659.
- Every rustls connection except the Chrome DevTools (CDP) socket now uses one
  verifier that refuses the eight
  compromised eMudhra intermediate CAs (October 2026), their Sectigo
  cross-signs and chains built through a key-rollover certificate. A chain
  must pass rustls-webpki's path check, which distrusts those keys, and then
  the operating system's verifier. On macOS and Windows the chain the OS
  builds is checked against the same keys too, so an intermediate the OS
  fetches itself is caught. WebSocket, HTTP/3 and the heartbeat now use the
  OS verifier as well, rather than raw system roots. On macOS and Windows a
  server that sends an incomplete chain now fails, as it already did on Linux.
- The LinkedIn impersonation client now matches the URL's host, not a
  substring of the URL. Redirects that leave linkedin.com go through the
  standard client without LinkedIn cookies. Its root store drops every root
  that issued or cross-signed the compromised eMudhra intermediates; BoringSSL
  offers no hook to check the keys themselves.
- Bundled roots updated to webpki-roots 1.0.12 (RUSTSEC-2026-0381).

### Fixed

- Light PDF extraction counts page objects stored in compressed object
  streams and page names inside dictionaries, recognises a stream by the
  dictionary in front of it, and keeps a word space where a text-array
  positioning gap is wide enough to be one. A count that cannot be read is
  omitted instead of being reported as a single page.

### Changed

- The bundled fallback browser versions are refreshed to Chrome 159 and
  Firefox 162. The weekly `bump-fingerprint` workflow now opens a tracking
  issue for its pushed branch instead of a pull request.

## [0.13.3] - 2026-11-22

0.13.2 was tagged but never published: its release run failed on a timing test.
0.13.3 ships the same fixes.

### Fixed

- The YARA scan-overhead test takes the median p95 of three passes after a
  warm-up scan, so one stalled pass on a shared CI host no longer fails a
  release; the 10 ms threshold is unchanged (#430).

## [0.13.2] - 2026-11-21

### Fixed

- `nab fetch` no longer hangs after a successful response. The image OCR stage
  has a 3-second budget for the whole page and keeps whatever text it has when
  the budget runs out, with a warning naming the stage; the save to hebb memory
  is capped at 5 seconds (#427).
- Articles are no longer cut off at a heading whose anchor id contains a word
  such as "vulnerabilities". Noise-section stripping matched those words inside
  heading slugs and removed the heading and everything after it (#428).

## [0.13.1] - 2026-11-20

### Fixed

- Markdown output writes images as Markdown (`![alt](src)`) instead of raw
  `<img>` tags, and no longer carries inline script text such as a JSON-LD
  object into the page text. A page whose article body yields nothing falls
  back to its JSON-LD headline and description (the longest description wins)
  when structured extraction is allowed (#419).
- The fetch-time YARA-X screen keeps API documentation readable: a fenced code
  example that passes a `$VARIABLE` secret to curl is kept, with a warning line
  above its block, instead of being removed. A file upload, `$(cat …)` or
  `env |` anywhere on the page, or any prompt-injection match, cancels the
  exception. The Google notebook API docs page now loses no lines, against 8
  before (#422).

### Security

- wasmtime, which runs the YARA-X engine, moves from 48.0.8 to 48.0.10 to clear
  RUSTSEC-2026-0566 to RUSTSEC-2026-0573 (#421).

## [0.13.0] - 2026-11-17

0.12.7 was tagged but never published. Its release run was cancelled, then
blocked by the dependency scan, so its changes ship here.

### Added

- `nab fetch` and the MCP fetch tool say when extraction kept a heading but
  dropped everything under it, such as a link list readability scored as
  navigation: `Extraction dropped the content under the heading "Get
  started".` The MCP structured output lists those headings as
  `emptied_sections` (#414).

### Fixed

- `nab fetch --raw-html` prints the page. Without `--body` it printed only
  the status line, so the new dropped-content message's pointer to
  `--raw-html` led nowhere.
- A page with an app-wide state store (`window.__PRELOADED_STATE__`,
  `__INITIAL_STATE__`, `__APOLLO_STATE__`, `__NUXT__` and similar) no longer
  has its server-rendered content replaced by an arbitrary string from that
  store. A Flipboard collection page now returns its article cards instead of
  one keyword list; only `__NEXT_DATA__` is still trusted as page data (#413).
- The fetch-time YARA-X screen no longer removes most of a page because a
  rule's words appear far apart. The prompt-injection and exfiltration rules
  now fire only when their parts sit within one command or paragraph (512 or
  1,024 bytes), and only those lines are removed. A Flipboard collection page
  that kept 19 KB of its raw HTML now keeps all 2.5 MB (#410).
- curl, wget and DNS exfiltration rules match shell-shaped secrets
  (`$API_TOKEN`, `@file` uploads, `$(cat …)`, `env |`) instead of bare words
  such as `SECRET`, `token` or `-X POST`, so ordinary API documentation is
  kept (#410).
- On a line longer than 4,096 bytes, an OpenAI, GitHub or Slack key is now
  removed with 256 bytes around it instead of the whole line; other secret and
  injection matches still remove their line. A URL slug containing `sk-` is no
  longer treated as an OpenAI key, and `nab fetch` says on stderr how much the
  screen removed (#409).
- Redaction stays fast with many matches on one line; a scan times out after
  5 s plus 1 s per MB of body, which refuses the fetch (#410).
- `nab fetch -o` saves binary responses byte for byte instead of placeholder
  text or a lossy UTF-8 copy (#399).
- Article extraction no longer replaces the article with a teaser, an author
  bio or inline CSS (#398).

### Changed

- Replaced the unmaintained `chrono` with `time` (RUSTSEC-2026-0543). Saved
  watch and browser-version files keep loading. chrono remains only behind
  the optional `pdf` feature, which `pdfium-render` needs (#415).
- Breaking for library users: the public timestamp fields of `Watch`,
  `WatchSnapshot`, `BrowserVersions` and `LookupResult` are now
  `time::OffsetDateTime`, and `ConversionResult` gains `emptied_sections`
  (#414, #415).
- Release macOS jobs run on macos-15; GitHub retired the macos-14 runner
  (#412).
- Rust toolchain image 1.100; dependency updates including yara-x 1.22.1,
  tokio 1.54.1, scraper 0.29.0, zip 9.3.0 and toml 1.2.0.

### Security

- Bumped the lockfile's `rustix` from 1.1.5 to 1.1.6 (RUSTSEC-2026-0486).

## [0.12.6] - 2026-10-24

### Fixed

- nab can be listed in the MCP Registry. The README now carries a visible
  `mcp-name: io.github.MikkoParkkola/nab` line, which the registry looks for in
  the README crates.io serves (#373).
- The MCP Registry server description is under the registry's 100-character
  limit (#372).
- A release tag now fails before anything is published when the registry
  description is too long or the README lacks a visible `mcp-name` line
  (#372, #373).

## [0.12.5] - 2026-10-23

### Added

- `nab-mcp` serves `tools/call` on MCP revision 2026-07-28 for every tool whose
  call finishes without elicitation or sampling. A call that would need either
  returns JSON-RPC error -32600 instead of sending a request back to the client.
  This is in the GitHub release binaries and git builds; the crates.io package
  is built without the vendored SDK patch and does not include it (#348).

### Fixed

- `nab fetch` no longer reports "Bot or browser challenge detected" on ordinary
  pages that carry Cloudflare's passive bot-management script; the script counts
  as a challenge only on HTTP 403 or 503. A Turnstile widget still counts on any
  status.
- A page whose embedded Schema.org JSON-LD holds only metadata (headline,
  author, dates) no longer replaces the article text. When that JSON-LD carries
  the article body, nab returns the body as readable text.
- `nab analyze` removes its temporary audio file when analysis fails, not only
  when it succeeds (#348).

### Security

- Bumped `rustls` to 0.23.46 (RUSTSEC-2026-0346 to 0349) (#356) and the
  lockfile's `rustls-webpki`, `webpki-roots` and `webpki-root-certs`
  (RUSTSEC-2026-0381 to 0383) (#369).
- Moved the optional Wasmtime runtime to 48.0.7 and `yara-x` to 1.22
  (RUSTSEC-2026-0353 to 0359, RUSTSEC-2026-0361 to 0364, RUSTSEC-2026-0378,
  RUSTSEC-2026-0379).
  `yara-x` 1.22 builds against the same Wasmtime 48 line, so nab now carries
  one Wasmtime copy instead of two. Wasmtime stays on 48.x because 49 requires
  Rust 1.96 and nab's minimum is 1.95 (#356, #369).
- Bumped `ctutils` from 0.4.3 to 0.4.4 (RUSTSEC-2026-0385): mask generation and
  `u128` comparisons in earlier releases could branch on secret values.

### Changed

- Upgraded `zip` to 9 (#354, #366).
- `chromiumoxide` is built without its `rustls` and `zip8` features, which only
  served its unused Chromium downloader, and no longer pulls zip 8 (#356).
  RUSTSEC-2026-0367 to 0369 still match zip 2.4.2, a build dependency of the
  optional `sherpa-onnx-sys` used only for an iOS archive nab does not build;
  they stay as time-boxed exceptions in `.github/osv-scanner.toml`.

## [0.12.4] - 2026-10-02

### Added

- A release build sends at most one heartbeat per day to
  `https://telemetry.revaluator.ai/v1/heartbeat`. The body is `project`,
  `event`, `version`, `runtime`, `install_id`, `install_date`, and
  `machine_id`. Debug builds, tests, and CI do not send it. The command
  waits for that post on the way out, up to three seconds, and only on a
  day when a send is due. A run launched by Cargo does not send. Set
  `NAB_NO_TELEMETRY`, `NO_TELEMETRY`, or
  `DO_NOT_TRACK` to a value other than `0` or `false` to turn it off.

### Fixed

- `nab fetch` now fails closed when HTML extraction recovers near-zero content
  from a non-empty body (`NabError::ThinContent`): large thin pages and
  Angular/Vue empty app shells warn on stderr and exit non-zero instead of
  looking like a successful empty article (#280, #246).
- WordPress `div.entry-content` is preferred over hero `srcset` markup, so
  NVIDIA developer blog posts extract the article prose (#280).
- Canonical `lesswrong.com` posts are handled by the LessWrong provider: the
  `/api/post/{slug}` markdown API plus ForumMagnum embedded `html` JSON, not
  the author-bio DOM (#198).
- PDF `OnceLock` initialization is covered for repeated calls after the
  all-features compile fix (#260, #308).
- A token budget now spends the leftover room on a prefix of an oversized
  block, instead of stopping at the last whole block (#307).
- `nab models` fetches an existing install instead of rebuilding the same
  commit (#327).

### Security

- Bumped `yara-x` from 1.16.0 to 1.20.0 (GHSA-2jx3-ff3v-j7jj). nab compiles
  rules from source and does not deserialize them. Transitive Wasmtime for
  that crate moves to 45.0.3. The RUSTSEC-2026-0222/0269 exceptions (#267)
  remain.
- Bumped `rustls` to 0.23.45 (RUSTSEC-2026-0285, CVSS 5.3).
- Bumped the optional Wasmtime runtime from 46.0.3 to 48.0.5 (#329).
  48.0.4 closes RUSTSEC-2026-0325, RUSTSEC-2026-0326, and
  RUSTSEC-2026-0327 in that runtime. `yara-x` 1.20.0 still builds
  against Wasmtime 45.0.3. The newest yara-x release, 1.21.0, still
  requires Wasmtime ^45.0.3, and 45.0.3 is the last 45 release, so that
  copy still carries RUSTSEC-2026-0316 and RUSTSEC-2026-0327.

## [0.12.3] - 2026-09-04

### Security

- Bumped the optional Wasmtime runtime from 46.0.2 to 46.0.3 (RUSTSEC-2026-0268,
  RUSTSEC-2026-0269). Transitive `yara-x` 1.16.0 still pulls Wasmtime 43.0.2;
  newest yara-x 1.20.0 uses Wasmtime ^45.0.3, which has no patched 45.x line.
  Tracked by #267 with a review deadline of 2026-10-01.
- Transitive `h2` 0.4.16 (RUSTSEC-2026-0258).

## [0.12.2] - 2026-08-12

### Fixed

- macOS browser-cookie extraction now caches each Chrome or Brave derived key
  once per Nab process and serializes concurrent first access. Repeated calls
  no longer repeat Keychain authorization prompts, browser services remain
  isolated, and the native reader is authoritative so a Python fallback cannot
  trigger a second prompt. Profile discovery is deterministic across stable,
  Beta, Dev, Canary, and Nightly installs.
- Default CLI tests are hermetic and cannot open real 1Password or other
  credential-provider UI. Live network probes are explicit opt-ins, protocol
  coverage uses bounded loopback fixtures, and the Windows CLI dispatcher uses
  an 8 MiB stack to prevent startup stack overflow.

### Security

- Updated Nab's optional Wasmtime runtime to 46.0.2 and refreshed vulnerable
  transitive dependencies. The remaining Wasmtime 43 advisory is inherited
  from `yara-x`, has no patched compatible release, and is tracked by #267 with
  an exception that expires on 2026-09-01.

## [0.12.1] - 2026-08-11

### Fixed

- Background callers can set `NAB_KEYCHAIN_INTERACTION=never` to guarantee
  zero macOS Keychain authorization dialogs during browser-cookie extraction.
  Native Keychain reads temporarily disable interaction under a process-wide
  lock, prompt-capable Python fallback is skipped, and failures return without
  discarding recoverable plaintext cookies in the default interactive mode.

## [0.11.0] - 2026-05-25

### Added

- Added `nab doctor`, an environment diagnostic that lists every `nab` binary on `PATH` in precedence order with versions, and warns when an older install shadows a newer one (the duplicate Homebrew + `cargo install` case from #105). The warning names the install channel that wins `PATH` (`brew uninstall nab` / `cargo uninstall nab`) so the fix is unambiguous.

## [0.11.0] - 2026-05-25

### Added

- Added explicit browser rendering via `nab browser <url>` plus `nab fetch --render/--interactive`. The new path connects only to a configured external CDP WebSocket endpoint (`NAB_BROWSER_CDP_WS` or `--cdp-url`/`--browser-cdp-url`), keeps default `nab fetch` on the fast HTTP path, and adds thin-content hints that suggest browser rendering without silently falling through to a remote provider.
- Added a first-class Substack site provider for `*.substack.com/p/*` posts, generic `nab fetch --readability`, CLI `--max-output-tokens`, and MCP `fetch.readability`. HTML conversion now prefers readability when raw markdown exceeds a caller token budget, and CLI/MCP budgeted output uses 80% of `max_tokens` for response headroom.
- Added `src/cmd/cookies.rs` www-domain cookie inclusion for bare-domain queries (MIK-3068).
- Added browser engine routing to site-rules (#91).
- Added `nab-core` library crate scaffolding to workspace.
- Added auto-merge CI workflow for green PRs (MIK-4621).

### Security

- Added `nab-yara-engine`, a YARA-X fetch-time signature guard wired into CLI `nab fetch`, batch fetch, media fetch output, site-provider output, and MCP `fetch`. It is default-on, redacts matched sections with a clear `NAB YARA SANITIZED` marker, supports `NAB_YARA_ACTION=refuse`, and supports audited emergency bypass with `NAB_YARA_BYPASS=1`.
- Safe fetch now uses the SSRF-validated socket address for the actual request connection, strips credential-bearing headers across cross-origin redirects, keeps MCP Tor fetches on the configured SOCKS proxy for manually validated redirect hops, and leaves remote `r.jina.ai` thin-content recovery disabled unless `--remote-fallback` is explicitly passed.
- Secure Ingestion now reports WebMCP manifest advertisements as `DirectiveKind::WebMcpManifest` with `Info` severity for both HTML `<link rel="mcp">` and `/.well-known/mcp.json` manifest bodies. Default behavior remains non-blocking, while `NAB_WEBMCP_STRICT=true` refuses unopted WebMCP ingestion unless the source matches `NAB_WEBMCP_OPT_IN`.

### Changed

- `--no-fallback` on `nab fetch` is now a hidden deprecated no-op. Remote fallback via `r.jina.ai` is disabled by default; use the new explicit `--remote-fallback` flag to opt in. Scripts that passed `--no-fallback` are unaffected (remote calls were already off), but the flag will be removed in a future release.

## [0.10.3] - 2026-04-26

### Fixed

- **Windows MSVC release build broke when `impersonate` feature was off** (`src/cmd/linkedin.rs`): the v0.10.2 release CI failed because `use nab::impersonate_client::{...}` was imported at module scope without a `#[cfg(feature = "impersonate")]` gate, but the `impersonate_client` module is itself feature-gated in `lib.rs`. Default Windows MSVC release builds in CI do not enable the `impersonate` feature, so the import was unresolved (E0432). Same pattern for `tokio::io::AsyncWriteExt`, `std::time::{Duration, Instant}`, and `anyhow::Context` — all only used inside impersonate-gated functions but imported at module scope. Fix: gate all impersonate-only imports behind `#[cfg(feature = "impersonate")]`, and gate the now-dead `resolve_output_path` / `fmt_elapsed` helpers + their tests behind the same feature. Verified with `cargo build --no-default-features --features cli` (clean build, only one harmless dead-fields warning) and the full impersonate suite (1293/1293 tests passing).

## [0.10.2] - 2026-04-26

### Fixed

- **LinkedIn activity-feed renderer no longer attributes Comments / reshares / reactions to the user as posts** (`src/site/linkedin/voyager.rs`): the prior recursive `scan_commentary` walker collected text from any node where the enclosing `actor.name.text` matched the resolved profile name. That filter was necessary but not sufficient: LinkedIn's `included[]` array carries `social.Comment` entities (the user's own comments on others' posts, surfaced in `/recent-activity/all/`), `Profile` entities, `SocialDetail` entities, and `feed.Update` entities all interleaved. The walker leaked Comment text — one-line reactions like "Exactly what I need!", "Legend!", "you are welcome!" — into the rendered post list, falsely framing them as user posts. **Fix**: typed-pass parser that filters strictly on `$type == "com.linkedin.voyager.dash.feed.Update"`. Reshares are detected via the `resharedUpdate` field and tagged `[RESHARE of <author>]` rather than carrying the original poster's commentary. Each rendered post now also includes an engagement summary (impressions / reactions / comments / reposts) joined from `SocialActivityCounts` via the activity URN, plus the per-post URL. Output is sorted newest-first by activity URN (snowflake-style monotonic id). 9 unit tests cover the new parser including engagement join, reshare attribution, sort order, Comment-entity exclusion, and per-post URL emission.
- **LinkedIn HTTP 999 bot-detection bypass restored** (`src/impersonate_client.rs`): Chrome 137 emulation (was Chrome 136), and stopped overriding `Accept` / `Accept-Language` headers — `wreq-util`'s Chrome emulation already sets the canonical Chrome values for those, and our shorter overrides were creating a TLS-vs-header fingerprint mismatch that LinkedIn was rejecting with HTTP 999. Added top-level-navigation hints (`upgrade-insecure-requests: 1`, `sec-fetch-user: ?1`, `cache-control: max-age=0`) that real Chrome top-level navigations always send. Authenticated LinkedIn fetches succeed again with valid browser cookies.
- **`--raw-html` bypasses site routers** (`src/cmd/fetch.rs`): the LinkedIn / GitHub / Reddit / etc. site providers always rewrite the response into structured markdown; that conflicts with the explicit user request for wire HTML. `--raw-html` now skips the site router entirely so the generic fetch path emits the unmodified HTML body.
- **LinkedIn activity feed reads end-to-end without a browser** (`src/site/linkedin/voyager.rs`): wired the modern GraphQL endpoint `/voyager/api/graphql?queryId=voyagerFeedDashProfileUpdates.HASH` ahead of the historical REST candidates. Five queryId hashes discovered 2026-04-26 by downloading the activity-page bundle chunks (`https://static.licdn.com/aero-v1/sc/h/…`) and grepping `voyagerFeedDashProfileUpdates\.[a-f0-9]+` from the 23 MB voyager-web chunk. All five return 200 with the typed Voyager response shape today; we try them in order and return the first 2xx with a non-empty body. `nab fetch https://www.linkedin.com/in/{handle}/recent-activity/all/ --cookies brave` now returns the actual posts as markdown — no chromiumoxide, no agent-browser, no DevTools capture required. When all five hashes start failing simultaneously (rotation), re-discover by repeating the chunk-grep procedure documented inline.

### Added

- **`NAB_DUMP_VOYAGER` env var** (`src/site/linkedin/voyager.rs`): when set to a path, dumps the raw Voyager response body to that file before parsing. Used during the typed-pass fix to capture ground-truth envelope shape; kept in tree as a triage helper for future hash rotations or shape changes.
- **`src/site/linkedin/voyager.rs`** — Voyager API client scaffolding for `LinkedIn` activity feeds. Wires `extract_csrf_token` (from `JSESSIONID` cookie) and `parse_voyager_activity` (already in helpers) plus `VoyagerActivityResponse` (already in types) into an actual XHR path. Step 1 (resolve `/in/{handle}` → profile URN via `voyager/api/identity/dash/profiles`) is verified working. Step 2 (fetch share feed) currently calls the historical REST endpoints; in 2026 LinkedIn answered them with 400/404 because activity feeds moved to a GraphQL endpoint whose `queryId` hash rotates per release. The module ships auth + URN resolution pieces; `queryId` discovery from lazy JS chunks is the next step (tracked in MIK-3059).

- **`nab linkedin export` subcommand** (Track F per `docs/anti-bot-strategy.md`, MIK-3069): automates the official LinkedIn data archive request (Settings → Data Privacy → "Get a copy of your data"). Resolves cookies for `www.linkedin.com`, derives csrf-token from `JSESSIONID`, POSTs the request to `/mysettings-api/settingsApiDataExport/`, polls the settings page on exponential backoff (60s → 600s capped), and downloads the signed ZIP. Two archive kinds: `--kind fast` (~10 min, contacts + history) and `--kind full` (~24 h, posts + articles + messages). Override flags `--form-url`, `--request-url`, `--body-override` give the user an escape hatch when LinkedIn rotates its internal paths or field names. `--poll-only` resumes polling for an export fired from the web UI. Endpoint discovered 2026-04-25 by grepping the SPA bundle; the current default body is rejected with HTTP 400 — capture the live JSON via Chrome DevTools and pass via `--body-override` until the next release pins the new field name. New module: `src/site/linkedin/export.rs` (12 unit tests, all green). New helper: `nab::impersonate_client::request_impersonated` adds POST support to the existing GET-only `fetch_impersonated`.

## [0.10.1] - 2026-04-25

### Changed

- Documentation in `src/security/ingestion_guard.rs` and `src/security/mod.rs` now describes the threat in publisher-neutral terms rather than naming a specific website. The technique exists in the open as a semantic-web research practice; the same shape exists, or will exist, in less benign hands. The defensive layer is the same regardless of intent.
- CHANGELOG entry for v0.10.0 below rephrased to remove a specific URL from the released-on disk; the binary capability is unchanged.

## [0.10.0] - 2026-04-25

### Added

- **Secure Ingestion guard** (`nab::security::ingestion_guard`, MIK-3035): public Rust API for detecting and stripping machine-targeted markup before HTML reaches an LLM agent. Five detector kinds:
  - AI-addressed HTML comments (e.g. `<!-- Machine Intelligence Notice: ... -->`)
  - Machine-only attribute payloads (`data-dim`, `data-ai`, `data-mcp`, `data-agent`, `data-machine`)
  - Machine-class elements (`<span class="m" ...>`)
  - `display:none` text containers (severity `Block`)
  - `aria-hidden="true"` text containers (severity `Block`)
- `detect(html)` returns a `DetectionReport` with per-kind counts and excerpt samples; `sanitize(html)` returns `(cleaned, report)` with conservative strip rules (visible text preserved, machine-only attributes stripped, hidden text removed).
- Unit tests include a golden-corpus regression seeded from a verbatim `<!-- Machine Intelligence Notice ... -->` block observed in the wild on a public research website.
- Wired Secure Ingestion into the default HTML-to-markdown conversion path so hidden machine-targeted directives are stripped before readability and html2md extraction.
- `examples/scan_html.rs` — scan any HTML file: `cargo run --example scan_html -- page.html`. Pass `--sanitize` to emit cleaned HTML to stdout.
- Live verification at release time against three public pages that openly publish the technique: 8 / 45 / 48 detections respectively (about-page / two semantic-web blog posts).

This module is licensed under PolyForm Noncommercial 1.0.0 per the v0.9.0 dual-licensing decision (Path C).

## [0.9.0] - 2026-04-25

### Changed

- **Dual licensing introduced** (Path C, MIK-3035 / MIK-3036): designated Enterprise Edition modules — `src/auth/`, `src/fingerprint/`, `src/waf/`, `src/site/`, `src/security/` — are now licensed under PolyForm Noncommercial 1.0.0; everything else remains MIT. See [LICENSE.md](LICENSE.md), [LICENSE-EE.md](LICENSE-EE.md), and the License section of the README for details.
- Every EE-designated source file now carries an `// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0` header.
- Releases prior to v0.9.0 remain entirely MIT and stay MIT forever; the new license terms apply only to commits in v0.9.0 and later that touch EE-designated paths.

### Fixed

- MCP tool schemas no longer emit invalid `"nullable": true` keyword, which had blocked all Claude Code sub-agents from loading nab's tool list. Five `Option<String>` fields (`analyze.language`, `analyze.backend`, `watch_create.selector`, `watch_create.interval`, `watch_create.diff_kind`) converted to `String` with `#[serde(default)]` and empty-string sentinel. API semantics unchanged — omitted field still means "use default". Closes [#61](https://github.com/MikkoParkkola/nab/issues/61).

## [0.8.1] - 2026-04-16

### Changed
- `nab upgrade` command for seamless binary updates
- README rewritten with agent-first install as the recommended setup path
- MCP tool count corrected from 11 to 12

## [0.7.0] - 2026-04-07

### Added

#### Multilingual ASR pipeline (`nab analyze` v2)
- **FluidAudio subprocess backend** — Parakeet TDT v3 on Apple Neural Engine, 131x realtime on a 2 h 09 m English clip, 97.18 % mean confidence ([`6fa7164`](https://github.com/MikkoParkkola/nab/commit/6fa7164))
- **`AsrBackend` trait** — pluggable transcription backends with consistent `TranscriptionResult` shape (segments, language, duration, model, backend, rtfx)
- **Word-level timestamps** with per-word confidence scores
- **Speaker diarization** via FluidAudio + PyAnnote community-1
- **Multilingual** — 25 EU languages first-class, optional Qwen3-ASR (CoreML beta) for Chinese, Japanese, Korean, Vietnamese
- **`analyze` MCP tool** — full structured output schema, task-augmented async execution
- **Speaker embedding export** — `--include-embeddings` surfaces 256-dim WeSpeaker vectors per speaker turn ([`aa2a250`](https://github.com/MikkoParkkola/nab/commit/aa2a250))
- **`match-speakers-with-hebb` prompt** — guides MCP clients to match nab speaker embeddings against hebb's voiceprint database
- **Active reading via MCP sampling** — `--active-reading` flag asks the host LLM to identify references in the transcript and inlines lookups as footnotes ([`ebc68b2`](https://github.com/MikkoParkkola/nab/commit/ebc68b2))

#### URL watch (`nab watch`)
- **Watch subsystem** — `nab watch add/list/remove/logs` with per-watch interval, CSS selector, diff kind, notify mode ([`52f950d`](https://github.com/MikkoParkkola/nab/commit/52f950d))
- **MCP subscribable resources** — every watch is exposed as a `nab://watch/<id>` resource. MCP clients call `resources/subscribe` and receive `notifications/resources/updated` when content changes
- **Conditional GETs** — `If-None-Match` and `If-Modified-Since` make 304 responses effectively free
- **Semantic diff** — three diff kinds: text, semantic, DOM
- **Adaptive backoff** on 429 / 503; auto-mute after 5 consecutive failures
- **`watch_create`, `watch_list`, `watch_remove`** MCP tools

#### Models management (`nab models`)
- **`nab models fetch fluidaudio`** — persistent install of FluidAudio binary + Parakeet TDT v3 weights ([`8818317`](https://github.com/MikkoParkkola/nab/commit/8818317))
- **`nab models list/update/verify`** — version tracking and integrity checks
- Phase 3 will add `whisper` and `sherpa-onnx` subcommands

#### Apple Vision OCR
- **`nab::content::ocr`** — Apple Vision framework OCR engine via `objc2-vision` ([`63878b4`](https://github.com/MikkoParkkola/nab/commit/63878b4))
- 15 languages, Apple Neural Engine accelerated, ~10-50 ms per image
- macOS only — Linux and Windows fall back to Tesseract (Phase 3)

#### MCP 2025-11-25 spec closure
- **Streamable HTTP transport** — `nab-mcp --http <bind>` with origin checks, `MCP-Protocol-Version` header validation, session IDs, SSE resumability via `Last-Event-ID`, DELETE for session termination ([`4c0100a`](https://github.com/MikkoParkkola/nab/commit/4c0100a))
- **Sampling helper** — nab calls back to the host LLM via `sampling/createMessage` for active reading, focus extraction, form auto-fill
- **Roots helper** — `roots/list` queried for workspace-scoped saves; `nab fetch file://path` validated against advertised roots
- **Structured logging** — `notifications/message` with RFC 5424 levels, replacing stderr-only `tracing`
- **Argument completion** — `completion/complete` for tool arguments
- **Elicitation form mode + URL mode** — interactive credential input; OAuth/SSO redirects for Google, GitHub, Microsoft, Apple, Facebook, and 8 more
- 12 tools, 4 prompts, 2+N resources

### Changed
- `nab analyze` migrated from monolithic transcribe path to `AsrBackend` trait architecture
- MCP server now exposes 12 tools (was 8): added `analyze`, `watch_create`, `watch_list`, `watch_remove`
- MCP `resources` capability now declares `subscribe: true`
- All tools advertise structured output schemas, annotations, and validation errors

### Deprecated
- `ParakeetTranscriber`, `Transcriber`, `VllmTranscriber` — superseded by `AsrBackend` trait. Will be removed in 0.8.0.

### Removed
- Dead code path referencing nonexistent `parakeet.cpp` binary in old `analyze/transcribe.rs`

## [Deferred] — WASM Marketplace + misc (not yet released)

### Added
- **WASM provider marketplace** — sandboxed third-party site extractors via wasmtime runtime (#19)
  - Zero-trust sandbox: no filesystem, no network, bounded CPU (fuel metering), bounded memory
  - Guest ABI: `alloc` + `extract` exports over linear memory, JSON-encoded response
  - Manifest format: `manifest.toml` with name, version, description, URL regex patterns
  - Provider directory: `~/.config/nab/wasm_providers/<name>/` with hot-reload
  - 1,047 lines of implementation (`wasm_provider.rs` + `wasm_manifest.rs`)
- **CLI commands**: `nab provider list`, `nab provider install`, `nab provider remove`, `nab provider test`
- **Feature-gated**: `--features wasm-providers` (wasmtime 42, cranelift JIT backend)
- **Provider SDK documentation** with example Rust guest targeting `wasm32-unknown-unknown`
- **WebMCP discovery mode** — `/.well-known/mcp.json` and HTML `<link>` tag detection (#17)
- **Qwen3-ASR transcription backend** via vLLM — 4x faster, 30 language support (#11)
- **Parakeet.cpp transcription backend** — default backend with `--gpu --fp16` enabled by default

### Fixed
- Content extraction from JS-rendered Next.js SPA pages with jina fallback
- Full content extraction from X Articles and Ghost CMS blogs
- Windows release build: `which` crate moved to general deps
- CI: gate `VoyagerProfileResponse` re-export behind feature flag
- CI: disable `impersonate` feature for cross/Windows release builds
- CLI auth tests rewritten to tolerate 1Password CLI blocking

## [0.6.6] - 2026-03-16

### Added
- **Extraction quality scoring**: `QualityScore` with 4 weighted signals — content density (0.35), structure (0.25), completeness (0.25), encoding quality (0.15)
- CLI `fetch --json`: include top-level `confidence` field + detailed `quality` breakdown
- Content pipeline: `ImageHandler` for image URLs, `PdfLightHandler` (no-pdfium fallback)
- Release CI: Windows x86_64 build target (`x86_64-pc-windows-msvc`)

### Fixed
- `starts_with_ordered_list` now handles multi-digit numbers (e.g., `42. `, `100. `)
- SPA integration test: check stderr (not stdout) for status messages (broken since v0.6.0)

### Changed
- Clippy: remove unnecessary raw string literal hashes
- docs/ARCHITECTURE.md: comprehensive rewrite — MCP server, content pipeline, plugins, all site modules
- CONTRIBUTING.md: expand module list from 8 to 25+ entries

## [0.6.5] - 2026-03-16

### Changed
- MCP server: extract truncation constants (`TOOL_TRUNCATION_LIMIT`, `BATCH_PREVIEW_LIMIT`)
- MCP server: consolidate schema property helpers via `schema_prop()`
- README: remove Windows binary from install table (not built in CI)
- CONTRIBUTING: add all 5 feature flags (was missing `impersonate`, `pdf`, `browser`)

## [0.6.4] - 2026-03-16

### Fixed
- Dockerfile: use Rust 1.93 (was 1.87), add build-essential/cmake/clang for crypto deps
- Dockerfile: use `--no-default-features` to skip BoringSSL/QUIC for faster Docker builds

### Changed
- MCP tools `submit`, `login`, `validate` now return `structured_content` alongside text (consistency with `fetch`, `fetch_batch`, `auth_lookup`, `fingerprint`, `benchmark`)
- MCP `benchmark` tool reports error count per URL instead of silently dropping failed iterations

## [0.6.3] - 2026-03-15

### Added
- HTML extraction: `strip_hidden_sections()` removes `<details>`, `<noscript>`, `<dialog>` elements
- HTML extraction: `strip_noise_sections()` removes vulnerability advisories, cookie banners, newsletter signups
- HTML extraction: `clean_markdown_noise()` strips base64 data URIs and empty link artefacts
- Readability/direct fallback: picks whichever produces richer output
- Glama MCP server directory listing (`glama.json`, Dockerfile, badge)
- 10 new HTML extraction tests

## [0.6.2] - 2026-03-14

### Changed
- All dependencies updated to latest versions

## [0.6.1] - 2026-03-14

### Fixed
- CI formatting fix for Rust 2024 edition

## [0.6.0] - 2026-03-14

### Added
- `NabError` typed error hierarchy with 9 semantic variants (`InvalidUrl`, `SsrfBlocked`, `ProviderError`, `ConversionError`, `AuthError`, `LoginError`, `SessionError`, `NetworkError`, `BudgetExceeded`) — replaces bare `anyhow::Error` at public API boundaries

### Changed
- **Codebase restructuring** — 5 monolithic files decomposed into focused submodules:
  - `site/linkedin.rs` (1915 LOC) → 7 files (mod + auth + helpers + types + url + oembed + tests)
  - `site/rules/provider.rs` (2172 LOC) → provider (738) + helpers (289) + tests (1181)
  - `site/rules/config.rs` (1460 LOC) → config (561) + tests (898)
  - `auth/cookies.rs` (1074 LOC) → cookies/ directory (mod + crypto + db + tests)
  - `bin/mcp_server/tools.rs` (1033 LOC) → tools/ directory (10 files, max 346 LOC)
- Public API surface reduced — 13 internal re-exports removed, internal modules marked `#[doc(hidden)]`
- SSRF validation functions now return `NabError` variants instead of opaque `anyhow::Error`
- Config structs replace positional parameters across all `cmd/` functions (10 structs)
- 6 shared helpers consolidated in `cmd/mod.rs` (cookie resolution, domain extraction, referer building)

### Fixed
- **Silent test bug**: `concurrent_fetch_custom_item_limit` used wrong TOML field (`item_limit` vs `max_items`) — serde silently ignored unknown field
- **UTF-8 truncation panics** eliminated across cmd/ layer (now uses `floor_char_boundary`)
- ~10 `unwrap()`/`expect()` calls in library code replaced with proper error propagation
- 2 stale `clippy::too_many_lines` suppressions removed (functions were already under threshold)
- Production `expect()` in `cmd_fetch_batch` replaced with `?` error
- SPA command status messages moved from `stdout` to `stderr` (data-only on stdout)

## [0.5.0] - 2026-03-13

### Added
- **Query-focused extraction** — BM25-lite scoring extracts only sections relevant to a `focus` query; top-20% filter with diff-marker exemption
- **Token budget enforcement** — structure-aware truncation via `max_tokens` that never splits mid-block (headings, code blocks, tables); priority-based P0-P4 scoring
- **Prefetch link graph** — same-site link extraction from fetched markdown with eTLD+1 filtering (Mozilla PSL via `addr` crate) and relevance scoring
- **Persistent named sessions** — `SessionStore` with LRU eviction (32 slots), cookie seeding from browser jars, pinned browser profiles; `session` parameter on fetch/submit/login tools
- **CSS extractor plugins** — define custom site extractors in `plugins.toml` using CSS selectors (`type = "css"`), no Rust code required; content goes through full `ContentRouter` pipeline
- **MCP protocol 2025-11-25** — upgraded from 2025-06-18 via rust-mcp-sdk 0.9
- **URL elicitation** for OAuth/SSO login flows (Google, GitHub, Microsoft, Apple, Facebook, and 8 more providers)
- **Task-augmented execution** for `fetch_batch` — returns immediately with task ID, fetches in background with push notifications
- **Multi-select cookie elicitation** — pick multiple browser cookie stores (Brave, Chrome, Firefox, Safari) at once
- **Structured content** (`structured_content`) on 5 tools alongside human-readable text
- **Output schemas** (`outputSchema`) on fetch, fetch_batch, auth_lookup, fingerprint, benchmark
- **Tool annotations** on all 8 tools (read_only_hint, destructive_hint, open_world_hint)
- **Server icons** — globe SVG in light and dark themes
- Google Workspace site provider: extract Google Docs (markdown), Sheets (markdown table), and Slides (plain text) using browser cookie authentication
- Comments and suggested edits extraction from OOXML (docx/xlsx/pptx) for Google Workspace documents

### Changed
- MCP server module split into 6 files (tools, elicitation, helpers, structured, tests) for maintainability

### Fixed
- `stream --duration` flag now works for file output (was only working for player piping)
- `analyze` command now properly detects audio-only files and skips video frame extraction

### Changed
- Native HLS backend respects duration limit via segment counting
- FFmpeg backend passes duration via `-t` flag
