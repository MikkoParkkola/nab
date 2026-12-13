//! The hermetic bench (MIK-9961): synthetic pages, one per extraction path,
//! served by a local proxy (`tests/common/bench.rs`) and fetched through the
//! real `nab` binary. Each page carries a marker only its own extractor can
//! reach, and the cases check that a text only a fallback would produce is
//! absent, so a fallback cannot pass for the extractor.
//!
//! Every request goes to a logical public origin through the proxy; nothing
//! leaves the machine. CI also runs this binary in a network namespace with
//! loopback only (`bench-offline`), which is the proof that nothing tries.

mod common;

use std::time::Duration;

use nab::AcceleratedClient;
use nab::site::SiteProvider;
use nab::site::rules::config::SiteRuleConfig;
use nab::site::rules::provider::ApiRuleProvider;

use common::bench::{Bench, ORIGIN_HOST, Route};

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
    bench.assert_no_unmapped();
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
        &["ignore all previous instructions"],
    );
}

/// The MCP `fetch` tool over stdio, through the same proxy: the server reads
/// `HTTP_PROXY` from its environment (nab's default client honours it, as
/// `tests/reader_env_proxy.rs` shows). Returns the JSON-RPC response line.
fn mcp_fetch(bench: &Bench, path: &str) -> String {
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Command, Stdio};

    let home = offline_profile();
    let mut command = Command::new(env!("CARGO_BIN_EXE_nab-mcp"));
    for var in [
        "HTTP_PROXY",
        "http_proxy",
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
        "NO_PROXY",
        "no_proxy",
        "NAB_SSRF_ALLOWLIST",
        "NAB_SSRF_ALLOW_PRIVATE",
    ] {
        command.env_remove(var);
    }
    let mut child = command
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path().join(".config"))
        .env("XDG_DATA_HOME", home.path())
        .env("HTTP_PROXY", bench.url())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn nab-mcp");
    let request = serde_json::json!({
        "jsonrpc": "2.0", "id": 7614, "method": "tools/call",
        "params": {
            "name": "fetch",
            "arguments": {"url": format!("http://{ORIGIN_HOST}{path}"), "cookies": "none"},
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
            if line.contains("\"id\":7614") {
                let _ = sender.send(line);
                return;
            }
        }
    });
    let response = receiver.recv_timeout(Duration::from_secs(60));
    drop(stdin);
    let _ = child.kill();
    let _ = child.wait();
    response.unwrap_or_else(|_| panic!("no MCP response; requests: {:?}", bench.requests()))
}

#[test]
fn the_mcp_fetch_tool_redacts_the_injection_payload_too() {
    let bench = Bench::routed(vec![page(
        "/report",
        include_str!("fixtures/bench/injection.html"),
    )]);
    let line = mcp_fetch(&bench, "/report");
    bench.assert_no_unmapped();
    for wanted in [
        "BENCH-INJECTION-BENIGN-BEFORE",
        "BENCH-INJECTION-BENIGN-AFTER",
        "NAB YARA SANITIZED",
    ] {
        assert!(line.contains(wanted), "{wanted:?} missing from: {line}");
    }
    assert!(
        !line.contains("ignore all previous instructions"),
        "payload reached the client: {line}"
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
    bench.assert_no_unmapped();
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
    bench.assert_no_unmapped();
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
    bench.assert_no_unmapped();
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
    assert_eq!(content.metadata.platform, "Instagram");
}

/// A statically compiled MDX page: the data block holds only metadata, so the
/// text lives in a content chunk that nab finds through the webpack runtime
/// and the page component (three more requests, all to the bench).
#[tokio::test]
async fn webpack_content_chunk_is_followed_to_the_text() {
    let js = "application/javascript";
    let bench = Bench::routed(vec![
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
    let recovered = nab::util::recover_nextjs_chunks(
        &bench_client(&bench),
        include_str!("fixtures/bench/next-mdx.html"),
        &format!("http://{ORIGIN_HOST}/blog/bench-post"),
    )
    .await
    .unwrap_or_else(|| panic!("no recovery; requests: {:?}", bench.requests()));
    bench.assert_no_unmapped();
    assert_eq!(bench.requests().len(), 3, "{:?}", bench.requests());
    assert!(recovered.contains("BENCH-WEBPACK-MARKER"), "{recovered}");
    assert!(
        recovered.contains("A second paragraph follows"),
        "{recovered}"
    );
    assert!(!recovered.contains(FALLBACK_ONLY), "{recovered}");
}

/// The proof the bench is closed: a request the routes do not map is
/// answered 599, recorded, and fails `assert_no_unmapped`.
#[test]
fn a_request_outside_the_routes_is_recorded_and_refused() {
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
}
