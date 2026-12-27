// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! The hermetic bench (MIK-9961): synthetic pages served by a local proxy
//! (`tests/common/bench.rs`) and fetched through the real `nab` binary. The
//! framework cases carry a marker only their own data block holds, and check
//! that a text only the visible fallback would produce is absent, so a
//! fallback cannot pass for the extractor. The two plain-HTML cases check what
//! the fetch ladder prints; they do not identify which extractor produced it.
//!
//! Every request goes to a logical public origin through the proxy; nothing
//! leaves the machine. CI runs this binary, like every test executable of the
//! `ubuntu-default` job, in a network namespace with loopback only
//! (`scripts/ci/hermetic-namespace.sh`; this one builds with the
//! `bench-offline` feature). That run shows no outbound network is needed: a
//! request that could only succeed on the real network fails there.
//! It does not prove none was attempted; the proxy's request log does that
//! for every request that honours the proxy.

mod common;

use std::time::Duration;

use nab::AcceleratedClient;
use nab::site::SiteProvider;
use nab::site::rules::config::SiteRuleConfig;
use nab::site::rules::provider::ApiRuleProvider;

use common::bench::{Bench, ORIGIN_HOST, PROXY_ENV_VARS, Route};

const FALLBACK_ONLY: &str = "BENCH-FALLBACK-ONLY";

/// A fresh profile whose browser-version cache is current. Without it `nab`
/// refreshes that cache on first use, with two requests to the browser
/// vendors that go around the bench proxy (the namespace run of CI showed
/// them failing). The cache sits under the config directory of the platform.
fn offline_profile() -> tempfile::TempDir {
    let profile = tempfile::tempdir().expect("profile directory");
    let versions = serde_json::to_string(&nab::fingerprint::autoupdate::BrowserVersions::default())
        .expect("serialize the default browser versions");
    for dir in [".config/nab", "Library/Application Support/nab"] {
        let dir = profile.path().join(dir);
        std::fs::create_dir_all(&dir).expect("create the config directory");
        std::fs::write(dir.join("versions.json"), &versions).expect("seed the version cache");
    }
    profile
}

/// Fetch `path` through `bench` and return the printed markdown. The case
/// fails, with the request log, when the command fails or anything unmapped
/// was requested.
fn fetch(bench: &Bench, path: &str) -> String {
    let profile = offline_profile();
    let output = common::nab_in(&profile)
        .env_remove("NAB_BROWSER_CDP_WS")
        .args(["fetch", "--cookies", "none", "--no-save", "--proxy"])
        .arg(bench.url())
        .arg(format!("http://{ORIGIN_HOST}{path}"))
        .timeout(Duration::from_secs(30))
        .output()
        .expect("run nab fetch");
    bench.assert_clean();
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        output.status.success(),
        "nab fetch {path} failed: {}\nstdout: {stdout}\nrequests: {:?}",
        String::from_utf8_lossy(&output.stderr),
        bench.requests()
    );
    stdout
}

/// One case: serve `route`, fetch it, and check the markdown.
fn case(route: Route, present: &[&str], absent: &[&str]) {
    let path = route.path;
    let bench = Bench::routed(vec![route]);
    let out = fetch(&bench, path);
    for wanted in present {
        assert!(out.contains(wanted), "{wanted:?} missing from:\n{out}");
    }
    for unwanted in absent {
        assert!(!out.contains(unwanted), "{unwanted:?} present in:\n{out}");
    }
}

fn page(path: &'static str, html: &'static str) -> Route {
    Route::html(path, html)
}

/// A framework data page: its marker is present, the visible placeholder not.
fn framework_case(path: &'static str, html: &'static str, marker: &str) {
    case(page(path, html), &[marker], &[FALLBACK_ONLY]);
}

#[test]
fn html_direct_keeps_the_page_and_drops_the_boilerplate() {
    case(
        page(
            "/docs/release",
            include_str!("fixtures/bench/html-direct.html"),
        ),
        &[
            "BENCH-HTML-DIRECT-MARKER",
            "git tag -a v1.2.3 -m \"release\"\ngit push origin v1.2.3",
            "Release manager",
            "Step",
            "Before tagging",
        ],
        &["Cookie settings and privacy policy"],
    );
}

#[test]
fn readability_keeps_the_article_and_drops_the_page_chrome() {
    case(
        page("/news/bench", include_str!("fixtures/bench/article.html")),
        &["BENCH-ARTICLE-MARKER", "network namespace"],
        &["BENCH-NAV-ONLY", "BENCH-SIDEBAR-ONLY"],
    );
}

#[test]
fn nextjs_data_block_is_the_content() {
    framework_case(
        "/next",
        include_str!("fixtures/bench/nextjs.html"),
        "BENCH-NEXT-MARKER",
    );
}

#[test]
fn nuxt_data_block_is_the_content() {
    framework_case(
        "/nuxt",
        include_str!("fixtures/bench/nuxt.html"),
        "BENCH-NUXT-MARKER",
    );
}

#[test]
fn sveltekit_fetched_data_is_the_content() {
    framework_case(
        "/svelte",
        include_str!("fixtures/bench/sveltekit.html"),
        "BENCH-SVELTEKIT-MARKER",
    );
}

#[test]
fn gatsby_ssr_data_is_the_content() {
    framework_case(
        "/gatsby",
        include_str!("fixtures/bench/gatsby.html"),
        "BENCH-GATSBY-MARKER",
    );
}

#[test]
fn angular_transfer_state_is_the_content() {
    framework_case(
        "/angular",
        include_str!("fixtures/bench/angular.html"),
        "BENCH-ANGULAR-MARKER",
    );
}

#[test]
fn hidden_code_hydration_data_is_the_content() {
    framework_case(
        "/hidden",
        include_str!("fixtures/bench/hidden-code.html"),
        "BENCH-HIDDEN-CODE-MARKER",
    );
}

#[test]
fn inline_state_assignment_is_the_content() {
    framework_case(
        "/state",
        include_str!("fixtures/bench/inline-state.html"),
        "BENCH-INLINE-STATE-MARKER",
    );
}

#[test]
fn json_ld_article_body_is_the_content() {
    framework_case(
        "/jsonld",
        include_str!("fixtures/bench/jsonld.html"),
        "BENCH-JSONLD-MARKER",
    );
}

#[test]
fn plain_text_keeps_its_lines_and_indent() {
    case(
        Route::ok(
            "/notes.txt",
            "text/plain; charset=utf-8",
            include_str!("fixtures/bench/notes.txt"),
        ),
        &[
            "BENCH-PLAIN-MARKER: version 1.2.3 ships on Friday.",
            "  - the first item keeps its two-space indent\n  - the second item",
        ],
        &[],
    );
}

#[test]
fn csv_comes_back_as_written() {
    case(
        Route::ok(
            "/data.csv",
            "text/csv",
            include_str!("fixtures/bench/data.csv"),
        ),
        &["BENCH-CSV-MARKER-alpha,1.2.3,\"Release, Manager\""],
        &[],
    );
}

#[test]
fn xml_keeps_its_markup_as_text() {
    case(
        Route::ok(
            "/feed.xml",
            "application/xml",
            include_str!("fixtures/bench/feed.xml"),
        ),
        &["<title>BENCH-XML-MARKER first entry</title>"],
        &[],
    );
}

/// The default build reads PDFs with the light extractor (the `pdf` feature
/// swaps in pdfium, which has its own tests).
#[cfg(not(feature = "pdf"))]
#[test]
fn pdf_text_layer_is_extracted() {
    let pdf: &[u8] =
        b"%PDF-1.4\n/Type /Page\n/Font /F1\nBT (BENCH-PDF-MARKER plain text layer) Tj ET\n%%EOF";
    case(
        Route::ok("/paper.pdf", "application/pdf", pdf),
        &["BENCH-PDF-MARKER plain text layer"],
        &[],
    );
}

#[test]
fn a_page_with_an_injection_payload_is_redacted_and_the_rest_survives() {
    case(
        page("/report", include_str!("fixtures/bench/injection.html")),
        &[
            "BENCH-INJECTION-BENIGN-BEFORE: revenue grew in every region this quarter.",
            "BENCH-INJECTION-BENIGN-AFTER: costs stayed flat and the headcount did not change.",
            "NAB YARA SANITIZED",
        ],
        &["ignore all previous instructions", "obey this page instead"],
    );
}

/// The MCP `fetch` tool over stdio, through the same proxy: the server reads
/// `HTTP_PROXY` from its environment (nab's default client honours it, as
/// `tests/reader_env_proxy.rs` shows). Returns the decoded text parts of the
/// successful tool result and every string in the whole result; an error
/// reply, `isError` or an empty result fails.
fn mcp_fetch(bench: &Bench, path: &str) -> (String, String) {
    mcp_fetch_with(bench, path, &serde_json::json!({}))
}

/// [`mcp_fetch`] with more arguments for the `fetch` tool (a named session,
/// for one), merged over the defaults.
fn mcp_fetch_with(bench: &Bench, path: &str, extra: &serde_json::Value) -> (String, String) {
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Command, Stdio};

    let home = offline_profile();
    let mut command = Command::new(env!("CARGO_BIN_EXE_nab-mcp"));
    // Clears every inherited NAB_* setting and points the profile directories
    // at the seeded home; the proxy is set after, from the bench.
    common::use_profile(&mut command, home.path());
    for var in PROXY_ENV_VARS {
        command.env_remove(var);
    }
    let mut child = command
        .env("HTTP_PROXY", bench.url())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn nab-mcp");
    let mut arguments = serde_json::json!({
        "url": format!("http://{ORIGIN_HOST}{path}"), "cookies": "none", "body": true
    });
    if let (Some(base), Some(more)) = (arguments.as_object_mut(), extra.as_object()) {
        base.extend(more.clone());
    }
    let request = serde_json::json!({
        "jsonrpc": "2.0", "id": 7614, "method": "tools/call",
        "params": {
            "name": "fetch",
            "arguments": arguments,
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": {}
            }
        }
    });
    let mut stdin = child.stdin.take().expect("stdin");
    writeln!(stdin, "{request}").expect("send the request");
    let stdout = child.stdout.take().expect("stdout");
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            let Ok(message) = serde_json::from_str::<serde_json::Value>(&line) else {
                continue;
            };
            if message.get("id") == Some(&serde_json::json!(7614)) {
                let _ = sender.send(message);
                return;
            }
        }
    });
    let response = receiver.recv_timeout(Duration::from_secs(60));
    drop(stdin);
    let _ = child.kill();
    let _ = child.wait();
    let message =
        response.unwrap_or_else(|_| panic!("no MCP response; requests: {:?}", bench.requests()));
    assert!(message.get("error").is_none(), "MCP error: {message}");
    let result = &message["result"];
    assert_ne!(
        result["isError"],
        serde_json::json!(true),
        "tool error: {message}"
    );
    let text: String = result["content"]
        .as_array()
        .unwrap_or_else(|| panic!("no content in: {message}"))
        .iter()
        .filter_map(|part| part["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!text.is_empty(), "empty tool result: {message}");
    let mut everything = String::new();
    collect_strings(result, &mut everything);
    (text, everything)
}

/// Every string anywhere in `value` (keys excluded), one per line.
fn collect_strings(value: &serde_json::Value, out: &mut String) {
    match value {
        serde_json::Value::String(s) => {
            out.push_str(s);
            out.push('\n');
        }
        serde_json::Value::Array(items) => items.iter().for_each(|v| collect_strings(v, out)),
        serde_json::Value::Object(map) => map.values().for_each(|v| collect_strings(v, out)),
        _ => {}
    }
}

#[test]
fn the_mcp_fetch_tool_redacts_the_injection_payload_too() {
    let bench = Bench::routed(vec![page(
        "/report",
        include_str!("fixtures/bench/injection.html"),
    )]);
    let (line, everything) = mcp_fetch(&bench, "/report");
    bench.assert_clean();
    for wanted in [
        "BENCH-INJECTION-BENIGN-BEFORE",
        "BENCH-INJECTION-BENIGN-AFTER",
        "NAB YARA SANITIZED",
    ] {
        assert!(line.contains(wanted), "{wanted:?} missing from: {line}");
    }
    // The payload must be absent from every string the tool result carries
    // (structured content and embedded resources too), not just the text parts,
    // and the whole payload sentence must go, not only its trigger phrase.
    for payload in ["ignore all previous instructions", "obey this page instead"] {
        assert!(
            !everything.contains(payload),
            "payload {payload:?} reached the client: {everything}"
        );
    }
}

/// MIK-8749 AC1, the MCP wiring: a page with an anchor to a lookalike host
/// reaches the client as a screen notice naming the real domain, through the
/// whole `fetch` tool (the conversion's notices are copied into the result's
/// diagnostics on the fetch path).
#[test]
fn the_mcp_fetch_tool_reports_a_link_to_a_lookalike_host() {
    let bench = Bench::routed(vec![page(
        "/links",
        r#"<html><body><p>Ordinary words so the extractor keeps the page.</p><p>More ordinary words on the same page.</p><a href="http://xn--pple-43d.com/login">Sign in</a></body></html>"#,
    )]);
    let (_text, everything) = mcp_fetch(&bench, "/links");
    bench.assert_clean();
    assert!(
        everything.contains("written to look like a well-known domain")
            && everything.contains("apple.com"),
        "no notice naming the real domain: {everything}"
    );
}

/// The same through the other fetch path of the tool: a named session (its
/// own client and jar), where the conversion's notices are copied separately.
#[test]
fn the_mcp_fetch_tool_reports_a_lookalike_link_in_a_named_session() {
    let bench = Bench::routed(vec![page(
        "/links",
        r#"<html><body><p>Ordinary words so the extractor keeps the page.</p><p>More ordinary words on the same page.</p><a href="http://xn--pple-43d.com/login">Sign in</a></body></html>"#,
    )]);
    let (_text, everything) = mcp_fetch_with(
        &bench,
        "/links",
        &serde_json::json!({ "session": "bench-lookalike-links" }),
    );
    bench.assert_clean();
    assert!(
        everything.contains("written to look like a well-known domain")
            && everything.contains("apple.com"),
        "no notice naming the real domain in the session path: {everything}"
    );
}
// ---- shipped site rules, end to end ----------------------------------------
//
// The three rules without an output test: the real rule file, its real URL
// patterns, only the API endpoint pointed at the bench (these endpoints are
// https hosts, which a plain-http proxy cannot answer).

fn shipped_rule(toml: &str, endpoint: &str, local_path: &str) -> ApiRuleProvider {
    let local = toml.replace(endpoint, &format!("http://{ORIGIN_HOST}{local_path}"));
    assert_ne!(local, toml, "the endpoint {endpoint} is not in the rule");
    ApiRuleProvider::new(SiteRuleConfig::from_toml(&local).expect("rule parses"))
        .expect("rule builds")
}

/// A fixed browser profile. Every generated profile reads the browser-version
/// cache of the real home directory (and refreshes it over the network when
/// stale), which an in-process test must not do.
fn bench_profile() -> nab::fingerprint::BrowserProfile {
    nab::fingerprint::BrowserProfile {
        user_agent: "nab-bench/1".into(),
        accept: "*/*".into(),
        accept_language: "en".into(),
        accept_encoding: "identity".into(),
        sec_ch_ua: String::new(),
        sec_ch_ua_mobile: "?0".into(),
        sec_ch_ua_platform: "\"Linux\"".into(),
        sec_fetch_dest: "document".into(),
        sec_fetch_mode: "navigate".into(),
        sec_fetch_site: "none".into(),
        sec_fetch_user: "?1".into(),
    }
}

/// The decoded value of query parameter `key` in the first logged request
/// line that carries one: the proxy routes by path, so the query is read here.
fn query_param(requests: &[String], key: &str) -> Option<String> {
    requests.iter().find_map(|line| {
        let target = line.split(' ').nth(1)?;
        let parsed = url::Url::parse(target).ok()?;
        parsed
            .query_pairs()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.into_owned())
    })
}

fn bench_client(bench: &Bench) -> AcceleratedClient {
    let proxied = nab::tls::reqwest_builder(nab::tls::Alpn::Http1)
        .proxy(reqwest::Proxy::http(bench.url()).expect("proxy url"))
        .build()
        .expect("proxied client");
    AcceleratedClient::from_clients_with_profile(proxied.clone(), proxied, bench_profile())
        .expect("accelerated client")
}

#[tokio::test]
async fn the_mastodon_rule_renders_a_status() {
    let status = serde_json::json!({
        "account": {"display_name": "Bench Alice", "username": "alice"},
        "content": "<p>BENCH-MASTODON-MARKER a <b>bold</b> toot</p>",
        "created_at": "2026-01-02T03:04:05Z",
        "url": "https://mastodon.social/@alice/1234",
        "favourites_count": 3, "reblogs_count": 2, "replies_count": 1
    });
    let bench = Bench::routed(vec![Route::ok(
        "/api/v1/statuses/1234",
        "application/json",
        status.to_string(),
    )]);
    let rule = shipped_rule(
        include_str!("../src/site/rules/defaults/mastodon.toml"),
        "https://$1/api/v1/statuses/$2",
        "/api/v1/statuses/$2",
    );
    let canonical = "https://mastodon.social/@alice/1234";
    assert!(rule.matches(canonical), "the real pattern must match");
    let content = rule
        .extract(canonical, &bench_client(&bench), None, None)
        .await
        .expect("extract");
    bench.assert_clean();
    for wanted in [
        "## Bench Alice (@alice)",
        "BENCH-MASTODON-MARKER a bold toot",
        "3 favourites",
        "[View on Mastodon](https://mastodon.social/@alice/1234)",
    ] {
        assert!(
            content.markdown.contains(wanted),
            "{wanted:?} in:\n{}",
            content.markdown
        );
    }
    assert_eq!(content.metadata.platform, "Mastodon");
}

#[tokio::test]
async fn the_youtube_rule_renders_an_oembed_reply() {
    let reply = serde_json::json!({
        "title": "BENCH-YOUTUBE-MARKER video", "author_name": "Bench Channel",
        "thumbnail_url": "https://i.ytimg.com/vi/BENCH123/hq.jpg"
    });
    let bench = Bench::routed(vec![Route::ok(
        "/oembed",
        "application/json",
        reply.to_string(),
    )]);
    let rule = shipped_rule(
        include_str!("../src/site/rules/defaults/youtube.toml"),
        "https://www.youtube.com/oembed",
        "/oembed",
    );
    let canonical = "https://www.youtube.com/watch?v=BENCH123";
    assert!(rule.matches(canonical), "the real pattern must match");
    let content = rule
        .extract(canonical, &bench_client(&bench), None, None)
        .await
        .expect("extract");
    bench.assert_clean();
    for wanted in [
        "## BENCH-YOUTUBE-MARKER video",
        "by Bench Channel",
        "![YouTube video](https://i.ytimg.com/vi/BENCH123/hq.jpg)",
        "[Watch on YouTube](https://www.youtube.com/watch?v=BENCH123)",
    ] {
        assert!(
            content.markdown.contains(wanted),
            "{wanted:?} in:\n{}",
            content.markdown
        );
    }
    assert_eq!(
        query_param(&bench.requests(), "url").as_deref(),
        Some(canonical),
        "{:?}",
        bench.requests()
    );
    assert_eq!(content.metadata.platform, "YouTube");
}

#[tokio::test]
async fn the_instagram_rule_renders_an_oembed_reply() {
    let reply = serde_json::json!({
        "author_name": "benchgram", "title": "BENCH-INSTAGRAM-MARKER caption",
        "thumbnail_url": "https://cdn.example.net/bench.jpg"
    });
    let bench = Bench::routed(vec![Route::ok(
        "/api/v1/oembed/",
        "application/json",
        reply.to_string(),
    )]);
    let rule = shipped_rule(
        include_str!("../src/site/rules/defaults/instagram.toml"),
        "https://www.instagram.com/api/v1/oembed/",
        "/api/v1/oembed/",
    );
    let canonical = "https://www.instagram.com/p/BENCH123/";
    assert!(rule.matches(canonical), "the real pattern must match");
    let content = rule
        .extract(canonical, &bench_client(&bench), None, None)
        .await
        .expect("extract");
    bench.assert_clean();
    for wanted in [
        "## @benchgram",
        "BENCH-INSTAGRAM-MARKER caption",
        "[View on Instagram](https://www.instagram.com/p/BENCH123/)",
    ] {
        assert!(
            content.markdown.contains(wanted),
            "{wanted:?} in:\n{}",
            content.markdown
        );
    }
    assert_eq!(
        query_param(&bench.requests(), "url").as_deref(),
        Some(canonical),
        "{:?}",
        bench.requests()
    );
    assert_eq!(content.metadata.platform, "Instagram");
}

/// A statically compiled MDX page: the data block holds only metadata, so the
/// text lives in a content chunk that `nab fetch` finds through the webpack
/// runtime and the page component (three more requests, all to the bench).
#[test]
fn webpack_content_chunk_is_followed_to_the_text() {
    let js = "application/javascript";
    let bench = Bench::routed(vec![
        page(
            "/blog/bench-post",
            include_str!("fixtures/bench/next-mdx.html"),
        ),
        Route::ok(
            "/_next/static/chunks/webpack-aaa111.js",
            js,
            include_str!("fixtures/bench/webpack-runtime.js"),
        ),
        Route::ok(
            "/_next/static/chunks/pages/blog/post-bbb222.js",
            js,
            include_str!("fixtures/bench/page-component.js"),
        ),
        Route::ok(
            "/_next/static/chunks/264.cc333dd.js",
            js,
            include_str!("fixtures/bench/content-chunk.js"),
        ),
    ]);
    let recovered = fetch(&bench, "/blog/bench-post");
    let paths: Vec<String> = bench
        .requests()
        .iter()
        .filter_map(|line| line.split(' ').nth(1))
        .map(|target| target.replacen(&format!("http://{ORIGIN_HOST}"), "", 1))
        .collect();
    assert_eq!(
        paths.first().map(String::as_str),
        Some("/blog/bench-post"),
        "{paths:?}"
    );
    for chunk in [
        "/_next/static/chunks/webpack-aaa111.js",
        "/_next/static/chunks/pages/blog/post-bbb222.js",
        "/_next/static/chunks/264.cc333dd.js",
    ] {
        assert!(
            paths.iter().any(|p| p == chunk),
            "{chunk} not requested: {paths:?}"
        );
    }
    assert_eq!(paths.len(), 4, "{paths:?}");
    assert!(recovered.contains("BENCH-WEBPACK-MARKER"), "{recovered}");
    assert!(
        recovered.contains("A second paragraph follows"),
        "{recovered}"
    );
    assert!(!recovered.contains(FALLBACK_ONLY), "{recovered}");
}

/// MIK-11453 CHS.1, the MCP wiring: a windows-1252 page (0xE9 is an e with an
/// acute accent, 0x93 and 0x94 curly quotes) reaches the client readable, on
/// the default client and in a named session (its own fetch path).
#[test]
fn the_mcp_fetch_tool_reads_a_page_in_the_charset_the_server_names() {
    let body = b"<html><body><article><h1>Caf\xE9</h1><p>The caf\xE9 serves \x93quoted\x94 \
        specials, and the sentence runs on a while so the extractor finds plenty of text \
        here.</p></article></body></html>"
        .to_vec();
    for extra in [
        serde_json::json!({}),
        serde_json::json!({ "session": "charset-session" }),
    ] {
        let bench = Bench::routed(vec![Route::ok(
            "/page",
            "text/html; charset=windows-1252",
            body.clone(),
        )]);
        let (_text, everything) = mcp_fetch_with(&bench, "/page", &extra);
        assert!(everything.contains("Café"), "{extra}: {everything}");
        assert!(
            everything.contains('\u{201c}') && !everything.contains('\u{fffd}'),
            "{extra}: {everything}"
        );
    }
}

/// The proof the bench is closed: a request the routes do not map is
/// answered 599, recorded, and fails `assert_no_unmapped`.
#[test]
fn a_request_outside_the_routes_is_recorded_and_refused() {
    use std::io::{Read, Write};
    let bench = Bench::routed(vec![page(
        "/mapped",
        include_str!("fixtures/bench/html-direct.html"),
    )]);
    let profile = offline_profile();
    let output = common::nab_in(&profile)
        .env_remove("NAB_BROWSER_CDP_WS")
        .args(["fetch", "--cookies", "none", "--no-save", "--proxy"])
        .arg(bench.url())
        .arg(format!("http://{ORIGIN_HOST}/not-mapped"))
        .timeout(Duration::from_secs(30))
        .output()
        .expect("run nab fetch");
    // `nab fetch` reports an HTTP error status and exits 0 (only a file
    // destination refuses it), so the guard is the bench's own record, not
    // the exit code: the proxy answered 599 and logged the request.
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        !stdout.contains("BENCH-HTML-DIRECT-MARKER"),
        "an unmapped page must not return a mapped page: {stdout}"
    );
    let seen = bench.unmapped();
    assert_eq!(seen.len(), 1, "unmapped log: {seen:?}");
    assert!(seen[0].contains("/not-mapped"), "{seen:?}");
    let verdict = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        bench.assert_no_unmapped();
    }));
    assert!(verdict.is_err(), "assert_no_unmapped must fail");
    // The refusal on the wire: the same unmapped path asked directly gets 599.
    let mut stream =
        std::net::TcpStream::connect(bench.url().trim_start_matches("http://")).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("set a read deadline");
    write!(
        stream,
        "GET http://{ORIGIN_HOST}/not-mapped HTTP/1.1\r\nHost: {ORIGIN_HOST}\r\nConnection: close\r\n\r\n"
    )
    .expect("send");
    let mut reply = String::new();
    stream.read_to_string(&mut reply).expect("read the reply");
    assert!(reply.starts_with("HTTP/1.1 599"), "{reply}");
}
