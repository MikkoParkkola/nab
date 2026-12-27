// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Tests for [`ApiRuleProvider`] and related helpers.

use serde_json::json;

use super::*;
use crate::site::rules::config::{FallbackType, SiteRuleConfig};
use crate::site::rules::helpers::*;

fn make_provider(toml: &str) -> ApiRuleProvider {
    let cfg = SiteRuleConfig::from_toml(toml).expect("valid config");
    ApiRuleProvider::new(cfg).expect("valid provider")
}

fn twitter_provider() -> ApiRuleProvider {
    make_provider(include_str!("defaults/twitter.toml"))
}

fn youtube_provider() -> ApiRuleProvider {
    make_provider(include_str!("defaults/youtube.toml"))
}

// ── URL matching ──────────────────────────────────────────────────────────

#[test]
fn twitter_provider_matches_x_com_status() {
    let p = twitter_provider();
    assert!(p.matches("https://x.com/naval/status/1234567890"));
    assert!(p.matches("https://twitter.com/user/status/999"));
    assert!(p.matches("https://X.COM/User/status/123?ref=foo"));
}

#[test]
fn twitter_provider_does_not_match_profile_urls() {
    let p = twitter_provider();
    assert!(!p.matches("https://x.com/naval"));
    assert!(!p.matches("https://twitter.com/elonmusk"));
}

#[test]
fn twitter_provider_matches_www_and_mobile_subdomains() {
    // GIVEN: the twitter provider
    let p = twitter_provider();
    // THEN: www. and mobile. subdomains of the real hosts must match so the
    // FxTwitter rewrite applies to them too.
    assert!(p.matches("https://www.x.com/u/status/123"));
    assert!(p.matches("https://mobile.twitter.com/u/status/123"));
    assert!(p.matches("https://www.twitter.com/u/status/123"));
    assert!(p.matches("https://mobile.x.com/u/status/123"));
}

#[test]
fn twitter_provider_does_not_match_mirror_hosts() {
    // GIVEN: the twitter provider
    let p = twitter_provider();
    // THEN: mirror / proxy hosts that merely *contain* the substring
    // "twitter.com" or "x.com" must NOT match.  This is the host-self-match
    // guard: without a host anchor, nab re-applies the twitter rule to its own
    // rewritten FxTwitter URL (api.fxtwitter.com/.../status/...), causing an
    // infinite-rewrite / double-fetch.  See twitter.toml host-anchor comment.
    assert!(
        !p.matches("https://api.fxtwitter.com/u/status/123"),
        "FxTwitter mirror (nab's own rewrite target) must NOT re-match"
    );
    assert!(!p.matches("https://fxtwitter.com/u/status/123"));
    assert!(!p.matches("https://vxtwitter.com/u/status/123"));
    assert!(!p.matches("https://api.vxtwitter.com/u/status/123"));
    assert!(!p.matches("https://fixupx.com/u/status/123"));
    // A path segment that merely embeds the host string must not match either.
    assert!(!p.matches("https://evil.test/x.com/u/status/123"));
}

#[test]
fn twitter_provider_matches_direct_article_urls() {
    // GIVEN: the twitter provider
    let p = twitter_provider();
    // THEN: direct X Article URLs (x.com/i/article/<id>) are recognized as
    // Twitter/X-family so they are classified (not treated as generic).  These
    // have NO /status/<id>, so the FxTwitter rewrite is a no-op (article-id is
    // not a status-id); they are destined for the authenticated engine render
    // path keyed on the same regex.  See twitter.toml [site].patterns comment.
    assert!(p.matches("https://x.com/i/article/1234567890"));
    assert!(p.matches("https://www.x.com/i/article/1234567890"));
}

#[test]
fn twitter_rule_and_article_predicate_agree_on_article_urls() {
    // The twitter rule claims article URLs so they are classified as X, and
    // `url_class::is_x_article_url` routes them to the authed render. The
    // two must agree on every article-shaped URL (the TOML cannot call the
    // Rust predicate, so this test is what keeps them in step).
    let p = twitter_provider();
    // Every candidate host, scheme and article-shaped path, crossed: a host
    // or path form added to only one side shows up as a disagreement.
    let hosts = [
        "x.com",
        "twitter.com",
        "www.x.com",
        "www.twitter.com",
        "mobile.x.com",
        "mobile.twitter.com",
        "m.x.com",
        "m.twitter.com",
        "api.x.com",
        "api.twitter.com",
        "X.COM",
        "TWITTER.COM",
        "fxtwitter.com",
        "api.fxtwitter.com",
        "vxtwitter.com",
        "fixupx.com",
        "nitter.net",
        "xtwitter.com",
        "evil.test/x.com",
        "evil.test/twitter.com",
        "x.com:443",
        "twitter.com:80",
        "www.x.com:8443",
        "evil.test@x.com",
    ];
    let paths = [
        "/i/article/1",
        "/i/article/123?s=20",
        "/i/article/123#top",
        "/i/article/123/",
        "/i/article/123abc",
        "/i/article/123abc?next=/status/456",
        "/i/article/١٢٣",
        "/i/article/abc",
        "/i/article/",
        "/i/articles/1",
        "/I/ARTICLE/1",
    ];
    for scheme in ["https", "http", "HTTPS", "ftp"] {
        for host in hosts {
            for path in paths {
                let url = format!("{scheme}://{host}{path}");
                assert_eq!(
                    p.matches(&url),
                    crate::url_class::is_x_article_url(&url),
                    "rule and predicate disagree on {url}"
                );
            }
        }
    }
}

#[test]
fn twitter_rule_matches_only_status_urls_its_rewrite_can_serve() {
    // The rewrite captures one handle segment before /status/. A URL it
    // cannot rewrite (`/i/web/status/<id>`) used to match anyway and send a
    // doomed JSON request to x.com; it is now left to the normal fetch.
    let p = twitter_provider();
    assert!(!p.matches("https://x.com/i/web/status/123"));
    // A status URL with an explicit port is matched and rewritten.
    assert!(p.matches("https://x.com:443/naval/status/123"));
    assert_eq!(
        p.rewrite_url("https://x.com:443/naval/status/123"),
        "https://api.fxtwitter.com/naval/status/123"
    );
}

#[test]
fn twitter_provider_does_not_match_mirror_article_hosts() {
    // GIVEN: the twitter provider
    let p = twitter_provider();
    // THEN: the article pattern is host-anchored too — mirror hosts that embed
    // the substring must not match the article shape.
    assert!(!p.matches("https://api.fxtwitter.com/i/article/123"));
    assert!(!p.matches("https://fixupx.com/i/article/123"));
}

/// Old-Reddit thread page, reduced to the parts the selectors care about.
///
/// The score, title and author markup mirrors an archived capture of a real
/// self post (old.reddit.com/r/rust/comments/1001jiy/, Wayback Machine,
/// 2025-07-10): the post carries three score divs (dislikes, unvoted, likes)
/// and the sidebar shows a decoy `.score .number` before the post does.
fn reddit_fixture(post_body: &str) -> String {
    format!(
        r#"<html><body>
        <div class="side"><div class="titlebox">
          <div class="redditname"><a href="/r/rust/">rust</a></div>
          <div class="usertext-body"><div class="md"><p>Sidebar rules text.</p></div></div>
          <div class="linkinfo"><div class="score"><span class="number">1234</span> points</div></div>
        </div></div>
        <div id="siteTable" class="sitetable linklisting">
          <div class="thing link" data-score="9">
            <div class="midcol unvoted">
              <div class="score dislikes" title="8">8</div>
              <div class="score unvoted" title="9">9</div>
              <div class="score likes" title="10">10</div>
            </div>
            <div class="entry">
              <p class="title"><a class="title may-blank" href="/x">Fixture thread title</a></p>
              <p class="tagline">submitted by <a class="author may-blank">post_author</a></p>
              {post_body}
            </div>
          </div>
        </div>
        <div class="commentarea"><div class="sitetable nestedlisting">
          <div class="thing comment"><div class="entry">
            <p class="tagline"><a class="author">first_commenter</a>
              <span class="score unvoted" title="7">7 points</span></p>
            <div class="usertext-body"><div class="md"><p>First comment text.</p></div></div>
          </div></div>
          <div class="thing comment"><div class="entry">
            <p class="tagline"><a class="author">second_commenter</a></p>
            <div class="usertext-body"><div class="md"><p>Second comment text.</p></div></div>
          </div></div>
        </div></div></body></html>"#
    )
}

#[test]
fn reddit_old_frontend_fallback_reads_the_post_not_a_comment() {
    // When the JSON endpoint refuses us, the rule falls back to the
    // server-rendered old.reddit.com page. Comments reuse the post's class
    // names and the extractor takes the first match, so every selector must be
    // scoped to the post.
    let cfg = SiteRuleConfig::from_toml(include_str!("defaults/reddit.toml")).unwrap();
    let css = &cfg.fallback[0].css;

    let self_post = reddit_fixture(
        r#"<div class="usertext-body"><div class="md"><p>Own post text.</p></div></div>"#,
    );
    let fields = extract_css_fields(&self_post, css);
    assert_eq!(
        fields.get("title").map(String::as_str),
        Some("Fixture thread title")
    );
    assert_eq!(
        fields.get("author").map(String::as_str),
        Some("post_author")
    );
    assert_eq!(fields.get("subreddit").map(String::as_str), Some("rust"));
    let body = fields.get("selftext").cloned().unwrap_or_default();
    assert!(body.contains("Own post text."), "{body}");
    assert!(!body.contains("comment text"), "{body}");

    // A link post has no body of its own: it must not borrow a comment's.
    let link_post = reddit_fixture("");
    let fields = extract_css_fields(&link_post, css);
    assert_eq!(fields.get("selftext"), None);
    assert_eq!(
        fields.get("author").map(String::as_str),
        Some("post_author")
    );
    // The post's own score, not the sidebar's `.score .number` decoy.
    assert_eq!(fields.get("score").map(String::as_str), Some("9"));
}

#[test]
fn fallback_request_targets_keep_comment_ids_and_original_urls() {
    // Reddit: the JSON request and the old-Reddit HTML fallback must both keep
    // a comment id after the post slug.
    let reddit = make_provider(include_str!("defaults/reddit.toml"));
    let permalink = "https://np.reddit.com/r/rust/comments/abc/slug/def456/?context=3";
    assert_eq!(
        reddit.rewrite_url(permalink),
        "https://www.reddit.com/r/rust/comments/abc/slug/def456.json"
    );
    assert_eq!(
        rewrite_url_with(
            &reddit.fallback_rewrite_froms[0],
            &reddit.config.fallback[0].rewrite_to,
            permalink
        ),
        "https://old.reddit.com/r/rust/comments/abc/slug/def456"
    );

    // Instagram: the HTML fallback fetches the original URL as is (not
    // percent-encoded into a different target).
    let instagram = make_provider(include_str!("defaults/instagram.toml"));
    let post = "https://m.instagram.com/p/ABC123/?img_index=2";
    assert_eq!(
        rewrite_url_with(
            &instagram.fallback_rewrite_froms[0],
            &instagram.config.fallback[0].rewrite_to,
            post
        ),
        post
    );
}

#[test]
fn no_embedded_fallback_fetches_a_percent_encoded_url() {
    // A bare `{url}` fallback target is percent-encoded by the rewrite, which
    // is never a valid page to fetch.
    for (name, toml) in crate::site::rules::embedded_rules() {
        let cfg = SiteRuleConfig::from_toml(toml).unwrap();
        for fb in &cfg.fallback {
            assert_ne!(fb.rewrite_to, "{url}", "rule '{name}'");
        }
    }
}

/// Serve every request on a local port with `status` and an empty body.
async fn serve_status(status: u16) -> u16 {
    use tokio::io::AsyncWriteExt;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            read_request_head(&mut socket).await;
            let reply = format!(
                "HTTP/1.1 {status} Refused\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            let _ = socket.write_all(reply.as_bytes()).await;
        }
    });
    port
}

/// A server that sets `sid=abc` on its first answer and logs every request head.
async fn serve_setting_a_cookie() -> (u16, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    use tokio::io::AsyncWriteExt;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = std::sync::Arc::clone(&seen);
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let head = read_request_head(&mut socket).await;
            let first = {
                let mut log = log.lock().unwrap();
                log.push(head);
                log.len() == 1
            };
            let cookie = if first {
                "Set-Cookie: sid=abc; Path=/\r\n"
            } else {
                ""
            };
            let reply = format!(
                "HTTP/1.1 200 OK\r\n{cookie}Content-Length: 2\r\nConnection: close\r\n\r\nok"
            );
            let _ = socket.write_all(reply.as_bytes()).await;
        }
    });
    (port, seen)
}

#[tokio::test]
async fn a_cookie_one_rule_read_sets_goes_with_the_next_read() {
    // The raw client the readers used before kept the client's jar across
    // reads; the checked read must keep that.
    let (port, seen) = serve_setting_a_cookie().await;
    let client = AcceleratedClient::new().unwrap().admitting_fixture_hops();
    let provider = browser_fixture_provider();
    let first = format!("http://127.0.0.1:{port}/one");
    let second = format!("http://127.0.0.1:{port}/two");
    provider
        .send_rule_get(&client, &first, &first, None, None, None)
        .await
        .expect("the first read");
    provider
        .send_rule_get(&client, &second, &first, None, None, None)
        .await
        .expect("the second read");
    let log = seen.lock().unwrap();
    assert_eq!(log.len(), 2);
    let sent = |head: &str| head.to_ascii_lowercase().contains("sid=abc");
    assert!(!sent(&log[0]), "{}", log[0]);
    assert!(sent(&log[1]), "the second read lost the cookie: {}", log[1]);
}

#[tokio::test]
async fn a_body_in_a_declared_legacy_charset_is_decoded_by_it() {
    use tokio::io::AsyncWriteExt;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        read_request_head(&mut socket).await;
        let head = "HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=windows-1252\r\n\
                    Content-Length: 4\r\nConnection: close\r\n\r\n";
        let _ = socket.write_all(head.as_bytes()).await;
        let _ = socket.write_all(b"caf\xe9").await;
    });
    let client = AcceleratedClient::new().unwrap().admitting_fixture_hops();
    let url = format!("http://127.0.0.1:{port}/page");
    let text = refusal_fixture_provider()
        .send_rule_get(&client, &url, &url, None, None, None)
        .await
        .expect("the read");
    assert_eq!(text, "caf\u{e9}");
}

/// A rule on the default (browser) client: the one whose reads share the
/// client's cookie jar.
fn browser_fixture_provider() -> ApiRuleProvider {
    make_provider(
        r#"
[site]
name = "browser-fixture"
patterns = ["^http://127\\.0\\.0\\.1"]

[rewrite]
from = "^(http://127\\.0\\.0\\.1:[0-9]+)/.*"
to = "$1/api"

[request]
accept = "application/json"

[json]
title = ".title"

[template]
format = "{title}"
"#,
    )
}

fn refusal_fixture_provider() -> ApiRuleProvider {
    make_provider(
        r#"
[site]
name = "refusal-fixture"
patterns = ["^http://127\\.0\\.0\\.1"]

[rewrite]
from = "^(http://127\\.0\\.0\\.1:[0-9]+)/.*"
to = "$1/api"

[request]
client = "standard"
accept = "application/json"

[json]
title = ".title"

[template]
format = "{title}"
"#,
    )
}

#[tokio::test]
async fn refused_fetch_names_the_status_and_the_remedy() {
    for status in [401u16, 403, 429] {
        let port = serve_status(status).await;
        let url = format!("http://127.0.0.1:{port}/thread");
        let client = AcceleratedClient::new().unwrap().admitting_fixture_hops();
        let err = refusal_fixture_provider()
            .extract(&url, &client, None, None)
            .await
            .expect_err("a refused fetch must fail");
        let msg = err.to_string();
        assert!(msg.contains(&format!("HTTP {status}")), "{msg}");
        if status == 429 {
            // Rate limiting is not cured by logging in.
            assert!(msg.contains("rate limit"), "{msg}");
            assert!(!msg.contains("--cookies"), "{msg}");
        } else {
            assert!(msg.contains("--cookies"), "{msg}");
        }
    }
}

#[tokio::test]
async fn failed_primary_without_fallbacks_names_the_failure() {
    // A rule with no fallbacks whose primary request fails (here HTTP 500)
    // must say the request failed and why, not that the API answered with a
    // not-found envelope.
    let port = serve_status(500).await;
    let url = format!("http://127.0.0.1:{port}/thread");
    let client = AcceleratedClient::new().unwrap().admitting_fixture_hops();
    let err = refusal_fixture_provider()
        .extract(&url, &client, None, None)
        .await
        .expect_err("a failed primary request must fail");
    let top = err.to_string();
    assert!(top.contains("primary request failed"), "{top}");
    assert!(
        top.contains("/api"),
        "the top line names the request: {top}"
    );
    let full = format!("{err:#}");
    assert!(full.contains("500"), "{full}");
    assert!(!full.contains("not-found envelope"), "{full}");
    // The cause stays a typed source, not just text.
    assert!(
        err.chain().any(|cause| {
            cause.downcast_ref::<reqwest::Error>().is_some()
                || cause.downcast_ref::<StatusError>().is_some()
        }),
        "source chain lost: {full}"
    );
}

#[tokio::test]
async fn failed_primary_with_empty_fallbacks_keeps_the_primary_cause() {
    // The primary fails (HTTP 500) and the fallback recovers nothing without
    // a refusal: the error still names the failed primary request and keeps
    // its cause as a typed source.
    let port = serve_status(500).await;
    let provider = local_rule_with_fallbacks(
        r#"
[[fallback]]
rewrite_from = "^(BASE)/.*"
rewrite_to = "$1/page"
type = "html"

[fallback.css]
body = "article"
"#,
    );
    let client = AcceleratedClient::new().unwrap().admitting_fixture_hops();
    let url = format!("http://127.0.0.1:{port}/thread");
    let err = provider
        .extract(&url, &client, None, None)
        .await
        .expect_err("nothing was recovered");
    let full = format!("{err:#}");
    assert!(full.contains("primary request failed"), "{full}");
    assert!(full.contains("500"), "{full}");
    assert!(
        err.chain().any(|cause| {
            cause.downcast_ref::<reqwest::Error>().is_some()
                || cause.downcast_ref::<StatusError>().is_some()
        }),
        "primary cause lost: {full}"
    );
}

#[tokio::test]
async fn other_http_errors_are_not_reported_as_refusals() {
    let port = serve_status(500).await;
    let url = format!("http://127.0.0.1:{port}/thread");
    let client = AcceleratedClient::new().unwrap().admitting_fixture_hops();
    let err = refusal_fixture_provider()
        .extract(&url, &client, None, None)
        .await
        .expect_err("a server error must fail");
    let msg = err.to_string();
    assert!(!msg.contains("--cookies"), "{msg}");
}

#[tokio::test]
async fn refused_fetch_with_cookies_names_the_refused_cookies() {
    // A 403 is "access denied", not "login required". Cookies were sent, so
    // offering --cookies again is no remedy; they may be stale.
    let port = serve_status(403).await;
    let url = format!("http://127.0.0.1:{port}/thread");
    let client = AcceleratedClient::new().unwrap().admitting_fixture_hops();
    let err = refusal_fixture_provider()
        .extract(&url, &client, Some("session=abc"), None)
        .await
        .expect_err("a refused fetch must fail");
    let msg = err.to_string();
    assert!(msg.contains("access denied (HTTP 403)"), "{msg}");
    assert!(msg.contains("even with the cookies sent"), "{msg}");
    assert!(!msg.contains("--cookies"), "{msg}");
    assert!(!msg.contains("login required"), "{msg}");
}

#[tokio::test]
async fn rate_limit_with_cookies_makes_no_cookie_claim() {
    // 429 means rate limiting, whatever the cookies: it says nothing about
    // whether the site accepted them.
    let port = serve_status(429).await;
    let url = format!("http://127.0.0.1:{port}/thread");
    let client = AcceleratedClient::new().unwrap().admitting_fixture_hops();
    let err = refusal_fixture_provider()
        .extract(&url, &client, Some("session=abc"), None)
        .await
        .expect_err("a rate-limited fetch must fail");
    let msg = err.to_string();
    assert!(msg.contains("rate limit"), "{msg}");
    assert!(!msg.contains("cookies"), "{msg}");
}

/// Serve every request on a local port: a target ending in `/api` gets
/// `200 api_body`, every other target `status`. Returns the port and each
/// request seen, in order, as `"<target> ua=<User-Agent>"` (the target is an
/// absolute URL when the server is used as a proxy).
/// Read a request up to the end of its headers (`\r\n\r\n`), at most 16 KiB,
/// so a request split across TCP reads is seen whole.
async fn read_request_head(socket: &mut tokio::net::TcpStream) -> String {
    use tokio::io::AsyncReadExt;

    let mut head = Vec::new();
    let mut buf = [0u8; 1024];
    while head.len() < 16 * 1024 && !head.windows(4).any(|w| w == b"\r\n\r\n") {
        match socket.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => head.extend_from_slice(&buf[..n]),
        }
    }
    String::from_utf8_lossy(&head).into_owned()
}

async fn serve_api_else_status(
    api_body: &'static str,
    status: u16,
) -> (u16, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    use tokio::io::AsyncWriteExt;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = std::sync::Arc::clone(&seen);
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let request = read_request_head(&mut socket).await;
            let target = request.split(' ').nth(1).unwrap_or_default().to_string();
            let reply = if target.ends_with("/api") {
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{api_body}",
                    api_body.len()
                )
            } else {
                format!(
                    "HTTP/1.1 {status} Refused\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
            };
            let header = |wanted: &str| {
                request
                    .lines()
                    .filter_map(|line| line.split_once(':'))
                    .find(|(name, _)| name.eq_ignore_ascii_case(wanted))
                    .map(|(_, value)| value.trim().to_string())
            };
            let user_agent = header("user-agent").unwrap_or_default();
            let api_key = header("x-api-key")
                .map(|key| format!(" key={key}"))
                .unwrap_or_default();
            let cookie = header("cookie")
                .map(|cookie| format!(" cookie={cookie}"))
                .unwrap_or_default();
            log.lock()
                .unwrap()
                .push(format!("{target} ua={user_agent}{api_key}{cookie}"));
            let _ = socket.write_all(reply.as_bytes()).await;
        }
    });
    (port, seen)
}

/// Reddit's rule shape: a JSON primary (`BASE/api`) plus an HTML fallback
/// (`BASE/page`) that supplies `body`, on the standard client. `base` is a
/// regex for the scheme, host and port.
fn fallback_fixture_provider(base: &str) -> ApiRuleProvider {
    make_provider(
        &r#"
[site]
name = "fallback-refusal-fixture"
patterns = ["^BASE"]

[rewrite]
from = "^(BASE)/.*"
to = "$1/api"

[request]
client = "standard"
accept = "application/json"
headers = { "User-Agent" = "nab-fixture-agent" }

[json]
title = ".title"
body = ".body"

[template]
format = "{title} {body}"

[[fallback]]
rewrite_from = "^(BASE)/.*"
rewrite_to = "$1/page"
type = "html"

[fallback.css]
title = "h1"
body = "article"
"#
        .replace("BASE", base),
    )
}

const LOCAL_BASE: &str = r"http://127\\.0\\.0\\.1:[0-9]+";

#[tokio::test]
async fn fallback_refusal_is_named_when_primary_yields_no_fields() {
    // The primary answers with an empty success and the fallback is refused:
    // the refusal is the cause and must be named.
    let (port, seen) = serve_api_else_status("{}", 403).await;
    let url = format!("http://127.0.0.1:{port}/thread");
    let client = AcceleratedClient::new().unwrap().admitting_fixture_hops();
    let err = fallback_fixture_provider(LOCAL_BASE)
        .extract(&url, &client, None, None)
        .await
        .expect_err("a refused fallback with an empty primary must fail");
    let msg = err.to_string();
    assert!(msg.contains("HTTP 403"), "{msg}");
    assert!(msg.contains("--cookies"), "{msg}");
    // The 200 came from the primary, the 403 from the fallback, and both
    // carried the rule's User-Agent.
    assert_eq!(
        *seen.lock().unwrap(),
        ["/api ua=nab-fixture-agent", "/page ua=nab-fixture-agent"]
    );
}

#[tokio::test]
async fn fallback_refusal_is_named_when_primary_lacks_the_body() {
    // The primary recovers only metadata; the fallback that would supply the
    // body is refused. Metadata alone must not hide the refusal.
    let (port, _) = serve_api_else_status(r#"{"title":"Only a title"}"#, 403).await;
    let url = format!("http://127.0.0.1:{port}/thread");
    let client = AcceleratedClient::new().unwrap().admitting_fixture_hops();
    let err = fallback_fixture_provider(LOCAL_BASE)
        .extract(&url, &client, None, None)
        .await
        .expect_err("a refused fallback for a missing body must fail");
    assert!(err.to_string().contains("HTTP 403"), "{err}");
}

#[tokio::test]
async fn complete_primary_does_not_request_the_fallback() {
    // The primary supplies every field the template uses: the HTML fallback
    // must not be requested (a wasted round trip and a false warning).
    let (port, seen) = serve_api_else_status(r#"{"title":"T","body":"B"}"#, 403).await;
    let url = format!("http://127.0.0.1:{port}/thread");
    let client = AcceleratedClient::new().unwrap().admitting_fixture_hops();
    let content = fallback_fixture_provider(LOCAL_BASE)
        .extract(&url, &client, None, None)
        .await
        .expect("a complete primary succeeds");
    assert_eq!(content.markdown, "T B");
    assert_eq!(*seen.lock().unwrap(), ["/api ua=nab-fixture-agent"]);
}

#[tokio::test]
async fn incomplete_primary_still_requests_the_fallback() {
    let (port, seen) = serve_api_else_status(r#"{"title":"Only a title"}"#, 403).await;
    let url = format!("http://127.0.0.1:{port}/thread");
    let client = AcceleratedClient::new().unwrap().admitting_fixture_hops();
    let result = fallback_fixture_provider(LOCAL_BASE)
        .extract(&url, &client, None, None)
        .await;
    assert!(result.is_err(), "the refused fallback must still surface");
    assert_eq!(
        *seen.lock().unwrap(),
        ["/api ua=nab-fixture-agent", "/page ua=nab-fixture-agent"]
    );
}

/// Serve `api_body` at `/api` and `page_body` (HTML) at every other path.
async fn serve_api_and_page(api_body: &'static str, page_body: &'static str) -> u16 {
    use tokio::io::AsyncWriteExt;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let request = read_request_head(&mut socket).await;
            let (content_type, body) = if request.split(' ').nth(1).unwrap_or("").ends_with("/api")
            {
                ("application/json", api_body)
            } else {
                ("text/html", page_body)
            };
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(reply.as_bytes()).await;
        }
    });
    port
}

#[tokio::test]
async fn fallback_fills_a_field_the_primary_returned_empty() {
    let port = serve_api_and_page(
        r#"{"title":"T","body":""}"#,
        "<html><body><h1>Other</h1><article>Recovered</article></body></html>",
    )
    .await;
    let url = format!("http://127.0.0.1:{port}/thread");
    let client = AcceleratedClient::new().unwrap().admitting_fixture_hops();
    let content = fallback_fixture_provider(LOCAL_BASE)
        .extract(&url, &client, None, None)
        .await
        .expect("the fallback recovers the empty body");
    assert_eq!(content.markdown, "T Recovered");
}

#[tokio::test]
async fn additional_fetch_that_fills_the_field_makes_no_fallback_request() {
    // The fallback lists `ans_body`, which the additional fetch supplies:
    // nothing is missing after it, so the fallback is never requested.
    let (port, seen) = serve_api_else_status(r#"{"title":"T","body":"B"}"#, 403).await;
    let provider = make_provider(
        &r#"
[site]
name = "additional-fixture"
patterns = ["^BASE"]

[rewrite]
from = "^(BASE)/.*"
to = "$1/api"

[request]
client = "standard"
headers = { "User-Agent" = "nab-fixture-agent" }

[json]
title = ".title"
body = ".body"

[template]
format = "{title} {body} {ans_body}"

[[fallback]]
rewrite_from = "^(BASE)/.*"
rewrite_to = "$1/page"
type = "html"

[fallback.css]
ans_body = "article"

[[fetch_additional]]
prefix = "ans"
rewrite_from = "^(BASE)/.*"
rewrite_to = "$1/api"

[fetch_additional.json]
body = ".body"
"#
        .replace("BASE", LOCAL_BASE),
    );
    let url = format!("http://127.0.0.1:{port}/thread");
    let client = AcceleratedClient::new().unwrap().admitting_fixture_hops();
    let content = provider
        .extract(&url, &client, None, None)
        .await
        .expect("the additional fetch supplies ans_body");
    assert_eq!(content.markdown, "T B B");
    assert!(
        seen.lock().unwrap().iter().all(|r| r.starts_with("/api ")),
        "no fallback page request: {:?}",
        seen.lock().unwrap()
    );
}

/// Makes each name in `hosts` answer one public address, so the checked path
/// approves it (a test whose hosts are made up and reached through a fixture
/// proxy).
fn register_public_hosts(hosts: &[&str]) {
    let answer = std::net::IpAddr::V4(std::net::Ipv4Addr::new(93, 184, 216, 34));
    for host in hosts {
        crate::ssrf::test_lookup::register(host, std::time::Duration::ZERO, vec![answer]);
    }
}

#[tokio::test]
async fn standard_client_requests_keep_the_callers_proxy() {
    // A caller that routes through a proxy (or Tor) must have the primary and
    // the fallback request go through it, never direct.
    let (proxy_port, seen) = serve_api_else_status("{}", 403).await;
    let proxied = || {
        crate::tls::reqwest_builder(crate::tls::Alpn::Http1And2)
            .proxy(reqwest::Proxy::http(format!("http://127.0.0.1:{proxy_port}")).unwrap())
            .build()
            .unwrap()
    };
    let client = AcceleratedClient::from_clients(proxied(), proxied()).unwrap();
    // The checked path approves each name on its own lookup first; the proxy
    // fixture then answers for every host.
    register_public_hosts(&["reader.invalid"]);
    let err = fallback_fixture_provider(r"http://reader\\.invalid")
        .extract("http://reader.invalid/thread", &client, None, None)
        .await
        .expect_err("the proxy refuses every page");
    assert!(err.to_string().contains("HTTP 403"), "{err}");
    assert_eq!(
        *seen.lock().unwrap(),
        [
            "http://reader.invalid/api ua=nab-fixture-agent",
            "http://reader.invalid/page ua=nab-fixture-agent"
        ]
    );
}

#[tokio::test]
async fn custom_headers_stay_on_the_primary_origin() {
    // A secret header configured for the primary API must not reach a
    // fallback on another origin; the User-Agent does.
    let (api_port, api_seen) = serve_api_else_status(r#"{"title":"T"}"#, 403).await;
    let (page_port, page_seen) = serve_api_else_status("{}", 403).await;
    let provider = make_provider(
        &r#"
[site]
name = "origin-fixture"
patterns = ["^http://127\\.0\\.0\\.1:APIPORT/"]

[rewrite]
from = ".*"
to = "http://127.0.0.1:APIPORT/api"

[request]
client = "standard"
headers = { "User-Agent" = "nab-fixture-agent", "X-Api-Key" = "secret" }

[json]
title = ".title"
body = ".body"

[template]
format = "{title} {body}"

[[fallback]]
rewrite_from = ".*"
rewrite_to = "http://127.0.0.1:PAGEPORT/page"
type = "html"

[fallback.css]
body = "article"
"#
        .replace("APIPORT", &api_port.to_string())
        .replace("PAGEPORT", &page_port.to_string()),
    );
    let client = AcceleratedClient::new().unwrap().admitting_fixture_hops();
    let url = format!("http://127.0.0.1:{api_port}/thread");
    let _ = provider.extract(&url, &client, None, None).await;
    assert_eq!(
        *api_seen.lock().unwrap(),
        ["/api ua=nab-fixture-agent key=secret"]
    );
    assert_eq!(*page_seen.lock().unwrap(), ["/page ua=nab-fixture-agent"]);
}

/// A standard-client rule on `LOCAL_BASE` with `[json]` title and body,
/// template `"{title} {body}"`, and the given `[[fallback]]` tables (`BASE`
/// in them stands for the base regex).
fn local_rule_with_fallbacks(fallbacks: &str) -> ApiRuleProvider {
    let toml = format!(
        r#"
[site]
name = "fallbacks-fixture"
patterns = ["^BASE"]

[rewrite]
from = "^(BASE)/.*"
to = "$1/api"

[request]
client = "standard"
headers = {{ "User-Agent" = "nab-fixture-agent" }}

[json]
title = ".title"
body = ".body"

[template]
format = "{{title}} {{body}}"
{fallbacks}"#
    );
    make_provider(&toml.replace("BASE", LOCAL_BASE))
}

#[tokio::test]
async fn a_refused_fallback_whose_fields_are_present_keeps_the_content() {
    // Fallback 1 is refused, but the primary already supplied every field it
    // could add; fallback 2 finds nothing. The primary's content stands.
    let (port, _) = serve_api_else_status(r#"{"title":"T","body":"B"}"#, 403).await;
    let provider = local_rule_with_fallbacks(
        r#"
[[fallback]]
rewrite_from = "^(BASE)/.*"
rewrite_to = "$1/page"
type = "html"

[fallback.css]
title = "h1"
body = "article"

[[fallback]]
rewrite_from = "^(BASE)/.*"
rewrite_to = "$1/more/api"
type = "html"

[fallback.css]
extra = ".extra"
"#,
    );
    let client = AcceleratedClient::new().unwrap().admitting_fixture_hops();
    let url = format!("http://127.0.0.1:{port}/thread");
    let content = provider
        .extract(&url, &client, None, None)
        .await
        .expect("the primary's content stands");
    assert!(content.markdown.contains("T B"), "{}", content.markdown);
}

#[tokio::test]
async fn fallback_metadata_does_not_hide_a_refused_body_fallback() {
    // The primary fails (not JSON). Fallback 1, for the body, is refused;
    // fallback 2 recovers only the title. The body is missing, so the
    // refusal is the answer.
    let (port, _) = serve_api_else_status("<h1>Only a title</h1>", 403).await;
    let provider = local_rule_with_fallbacks(
        r#"
[[fallback]]
rewrite_from = "^(BASE)/.*"
rewrite_to = "$1/page"
type = "html"

[fallback.css]
body = "article"

[[fallback]]
rewrite_from = "^(BASE)/.*"
rewrite_to = "$1/more/api"
type = "html"

[fallback.css]
title = "h1"
"#,
    );
    let client = AcceleratedClient::new().unwrap().admitting_fixture_hops();
    let url = format!("http://127.0.0.1:{port}/thread");
    let err = provider
        .extract(&url, &client, None, None)
        .await
        .expect_err("a title alone must not hide the refused body");
    assert!(err.to_string().contains("HTTP 403"), "{err}");
}

#[tokio::test]
async fn json_fallback_uses_the_rule_request_settings() {
    // A JSON fallback goes out like an HTML one: the rule's client kind and
    // User-Agent.
    let (port, seen) = serve_api_else_status(r#"{"other":"B"}"#, 403).await;
    let provider = local_rule_with_fallbacks(
        r#"
[[fallback]]
rewrite_from = "^(BASE)/.*"
rewrite_to = "$1/more/api"
type = "json"

[fallback.json]
title = ".other"
body = ".other"
"#,
    );
    let client = AcceleratedClient::new().unwrap().admitting_fixture_hops();
    let url = format!("http://127.0.0.1:{port}/thread");
    let content = provider
        .extract(&url, &client, None, None)
        .await
        .expect("the JSON fallback supplies the fields");
    assert!(
        content.markdown.contains("B B"),
        "rendered markdown: {:?}",
        content.markdown
    );
    assert_eq!(
        *seen.lock().unwrap(),
        [
            "/api ua=nab-fixture-agent",
            "/more/api ua=nab-fixture-agent"
        ]
    );
}

#[tokio::test]
async fn refusal_without_cookies_does_not_claim_an_anonymous_request() {
    // The rule may have sent an auth header: no cookies does not mean the
    // request was anonymous.
    let port = serve_status(403).await;
    let url = format!("http://127.0.0.1:{port}/thread");
    let client = AcceleratedClient::new().unwrap().admitting_fixture_hops();
    let err = refusal_fixture_provider()
        .extract(&url, &client, None, None)
        .await
        .expect_err("a refused fetch must fail");
    let msg = err.to_string();
    assert!(!msg.contains("anonymous"), "{msg}");
    assert!(msg.contains("--cookies"), "{msg}");
}

#[tokio::test]
async fn browser_cookies_go_only_to_the_original_site() {
    // The cookies were read for the page's site. A fallback on a subdomain of
    // the same site gets them; a fallback on another site must not. A proxy
    // fixture stands in for every host.
    let (proxy_port, seen) = serve_api_else_status("{}", 403).await;
    let proxied = || {
        crate::tls::reqwest_builder(crate::tls::Alpn::Http1And2)
            .proxy(reqwest::Proxy::http(format!("http://127.0.0.1:{proxy_port}")).unwrap())
            .build()
            .unwrap()
    };
    let client = AcceleratedClient::from_clients(proxied(), proxied()).unwrap();
    register_public_hosts(&["www.reddit.com", "old.reddit.com", "mirror.github.com"]);
    let provider = make_provider(
        r#"
[site]
name = "cookie-fixture"
patterns = ["^http://www\\.reddit\\.com/"]

[rewrite]
from = ".*"
to = "http://www.reddit.com/api"

[request]
client = "standard"

[json]
title = ".title"
body = ".body"

[template]
format = "{title} {body}"

[[fallback]]
rewrite_from = ".*"
rewrite_to = "http://old.reddit.com/page"
type = "html"

[fallback.css]
title = "h1"

[[fallback]]
rewrite_from = ".*"
rewrite_to = "http://mirror.github.com/page"
type = "html"

[fallback.css]
body = "article"
"#,
    );
    let _ = provider
        .extract(
            "http://www.reddit.com/thread",
            &client,
            Some("session=abc"),
            None,
        )
        .await;
    assert_eq!(
        *seen.lock().unwrap(),
        [
            "http://www.reddit.com/api ua= cookie=session=abc",
            "http://old.reddit.com/page ua= cookie=session=abc",
            "http://mirror.github.com/page ua=",
        ]
    );
}

#[test]
fn youtube_provider_matches_watch_and_short_urls() {
    let p = youtube_provider();
    assert!(p.matches("https://youtube.com/watch?v=abc123"));
    assert!(p.matches("https://www.youtube.com/watch?v=XYZ"));
    assert!(p.matches("https://youtu.be/dQw4w9WgXcQ"));
}

#[test]
fn youtube_provider_does_not_match_channel_urls() {
    let p = youtube_provider();
    assert!(!p.matches("https://youtube.com/channel/UCxyz"));
    assert!(!p.matches("https://youtube.com/"));
}

// ── URL rewriting ──────────────────────────────────────────────────────────

#[test]
fn twitter_rewrite_constructs_fxtwitter_url() {
    let p = twitter_provider();
    let rewritten = p.rewrite_url("https://x.com/naval/status/1234567890");
    assert_eq!(
        rewritten,
        "https://api.fxtwitter.com/naval/status/1234567890"
    );
}

#[test]
fn twitter_rewrite_works_for_twitter_com() {
    let p = twitter_provider();
    let rewritten = p.rewrite_url("https://twitter.com/elonmusk/status/9876543210");
    assert_eq!(
        rewritten,
        "https://api.fxtwitter.com/elonmusk/status/9876543210"
    );
}

#[test]
fn twitter_rewrite_works_for_www_and_mobile_subdomains() {
    // GIVEN: the twitter provider
    let p = twitter_provider();
    // THEN: the host-anchored rewrite.from still captures handle + status-id
    // for www. / mobile. subdomains (the subdomain is dropped on the way to the
    // canonical FxTwitter API host).
    assert_eq!(
        p.rewrite_url("https://www.x.com/naval/status/123"),
        "https://api.fxtwitter.com/naval/status/123"
    );
    assert_eq!(
        p.rewrite_url("https://mobile.twitter.com/naval/status/123"),
        "https://api.fxtwitter.com/naval/status/123"
    );
}

#[test]
fn twitter_rewrite_is_noop_for_direct_article_urls() {
    // GIVEN: the twitter provider
    let p = twitter_provider();
    // WHEN: a direct X Article URL (no /status/<id>) is rewritten
    let article = "https://x.com/i/article/1234567890";
    let rewritten = p.rewrite_url(article);
    // THEN: rewrite.from does not match → Regex::replace is a no-op → the URL
    // is returned unchanged.  There is NO FxTwitter article endpoint
    // (article-id != status-id), so the rule must never fabricate one.  The
    // authenticated engine render path keys on this URL shape instead.
    assert_eq!(
        rewritten, article,
        "article URL must be left untouched, not rewritten to a bogus \
         FxTwitter status endpoint"
    );
}

#[test]
fn youtube_rewrite_uses_oembed_url_encoding() {
    let p = youtube_provider();
    let original = "https://youtube.com/watch?v=dQw4w9WgXcQ";
    let rewritten = p.rewrite_url(original);
    assert!(rewritten.starts_with("https://www.youtube.com/oembed?url="));
    assert!(rewritten.contains("youtube.com"));
    assert!(rewritten.ends_with("&format=json"));
}

// ── field extraction ───────────────────────────────────────────────────────

#[test]
fn twitter_extract_fields_from_json() {
    let p = twitter_provider();
    let json = json!({
        "tweet": {
            "author": {"name": "Naval", "screen_name": "naval"},
            "text": "Build wealth, not status.",
            "likes": 8800,
            "retweets": 1000,
            "replies": 344,
            "views": 3_800_000,
            "created_at": "Wed Feb 12 10:00:00 +0000 2025",
            "url": "https://x.com/naval/status/123"
        }
    });
    let fields = p.extract_fields(&json);
    assert_eq!(fields.get("author_name").map(String::as_str), Some("Naval"));
    assert_eq!(
        fields.get("author_handle").map(String::as_str),
        Some("naval")
    );
    assert_eq!(
        fields.get("text").map(String::as_str),
        Some("Build wealth, not status.")
    );
    assert_eq!(fields.get("likes").map(String::as_str), Some("8800"));
}

// ── metadata building ──────────────────────────────────────────────────────

#[test]
fn twitter_build_metadata_author_template() {
    let p = twitter_provider();
    let mut fields = HashMap::new();
    fields.insert("author_name".to_string(), "Naval".to_string());
    fields.insert("author_handle".to_string(), "naval".to_string());
    fields.insert(
        "url".to_string(),
        "https://x.com/naval/status/123".to_string(),
    );

    let meta = p.build_metadata(&fields, "https://x.com/naval/status/123");
    assert_eq!(meta.platform, "Twitter/X");
    assert_eq!(meta.author.as_deref(), Some("Naval (@naval)"));
    assert_eq!(meta.canonical_url, "https://x.com/naval/status/123");
}

// ── engagement building ────────────────────────────────────────────────────

#[test]
fn twitter_builds_engagement_from_fields() {
    let p = twitter_provider();
    let mut fields = HashMap::new();
    fields.insert("likes".to_string(), "8800".to_string());
    fields.insert("retweets".to_string(), "1000".to_string());
    fields.insert("replies".to_string(), "344".to_string());
    fields.insert("views".to_string(), "3800000".to_string());

    let meta = p.build_metadata(&fields, "https://x.com/u/status/1");
    let eng = meta.engagement.unwrap();
    assert_eq!(eng.likes, Some(8800));
    assert_eq!(eng.reposts, Some(1000));
    assert_eq!(eng.replies, Some(344));
    assert_eq!(eng.views, Some(3_800_000));
}

#[test]
fn youtube_has_no_engagement() {
    let p = youtube_provider();
    let fields = HashMap::new();
    let meta = p.build_metadata(&fields, "https://youtube.com/watch?v=xyz");
    assert!(meta.engagement.is_none());
}

// ── success_path (request.success_path guard) ─────────────────────────────

#[test]
fn twitter_success_path_is_configured() {
    // GIVEN: the twitter provider (loaded from embedded TOML)
    let p = twitter_provider();
    // THEN: success_path is set to ".tweet" to detect null-tweet envelopes
    assert_eq!(
        p.config.request.success_path.as_deref(),
        Some(".tweet"),
        "twitter rule must have success_path = \".tweet\" to handle FxTwitter \
             404 envelopes ({{\"tweet\":null}})"
    );
}

#[test]
fn twitter_extract_fields_returns_empty_for_null_tweet_envelope() {
    // GIVEN: FxTwitter error response — HTTP 200 but tweet is null
    let p = twitter_provider();
    let json = serde_json::json!({"code": 404, "message": "NOT_FOUND", "tweet": null});
    // WHEN: extracting fields directly (simulates what try_primary_json sees)
    let fields = p.extract_fields(&json);
    // THEN: empty — all paths start with .tweet which is null
    assert!(
        fields.is_empty(),
        "extract_fields must return empty map for null tweet; got: {fields:?}"
    );
}

#[test]
fn provider_with_success_path_skips_extraction_when_path_is_null() {
    // GIVEN: a provider config with success_path = ".data"
    let toml = r#"
[site]
name = "test_guard"
patterns = ["example\\.com/.*"]

[rewrite]
from = ".*"
to   = "https://api.example.com/data"

[request]
success_path = ".data"

[json]
title = ".data.title"

[template]
format = "{title}"
"#;
    let p = make_provider(toml);
    // THEN: success_path is set correctly
    assert_eq!(p.config.request.success_path.as_deref(), Some(".data"));
    // AND: extracting from a null-data envelope yields an empty map
    let json = serde_json::json!({"status": "error", "data": null});
    let fields = p.extract_fields(&json);
    assert!(fields.is_empty());
}

#[test]
fn provider_without_success_path_extracts_despite_sibling_nulls() {
    // GIVEN: a provider with NO success_path and a response where some fields are null
    let toml = r#"
[site]
name = "test_no_guard"
patterns = ["example\\.com/.*"]

[rewrite]
from = ".*"
to   = "https://api.example.com/"

[json]
title  = ".title"
author = ".author"

[template]
format = "{title} by {author}"
"#;
    let p = make_provider(toml);
    assert!(p.config.request.success_path.is_none());
    // WHEN: response has title but author is null
    let json = serde_json::json!({"title": "Hello", "author": null});
    let fields = p.extract_fields(&json);
    // THEN: title is extracted, author is absent (null → None in extract)
    assert_eq!(fields.get("title").map(String::as_str), Some("Hello"));
    assert!(!fields.contains_key("author"));
}

// ── parse_u64 ─────────────────────────────────────────────────────────────

#[test]
fn parse_u64_handles_integer_strings() {
    assert_eq!(parse_u64("42"), Some(42));
    assert_eq!(parse_u64("0"), Some(0));
    assert_eq!(parse_u64("1000000"), Some(1_000_000));
}

#[test]
fn parse_u64_handles_float_strings() {
    assert_eq!(parse_u64("42.0"), Some(42));
    assert_eq!(parse_u64("8800.0"), Some(8800));
}

#[test]
fn parse_u64_returns_none_for_non_numeric() {
    assert_eq!(parse_u64("n/a"), None);
    assert_eq!(parse_u64(""), None);
}

// ── Reddit provider ────────────────────────────────────────────────────────

fn reddit_provider() -> ApiRuleProvider {
    make_provider(include_str!("defaults/reddit.toml"))
}

#[test]
fn reddit_provider_matches_www_reddit_com_comments() {
    let p = reddit_provider();
    assert!(p.matches("https://www.reddit.com/r/rust/comments/abc123/some_title/"));
    assert!(p.matches("https://www.reddit.com/r/programming/comments/xyz789"));
}

#[test]
fn reddit_provider_matches_reddit_com_without_www() {
    let p = reddit_provider();
    assert!(p.matches("https://reddit.com/r/rust/comments/abc123"));
}

#[test]
fn reddit_provider_matches_old_reddit() {
    let p = reddit_provider();
    assert!(p.matches("https://old.reddit.com/r/rust/comments/abc123"));
    assert!(p.matches("https://OLD.REDDIT.COM/r/rust/COMMENTS/xyz"));
}

#[test]
fn reddit_provider_does_not_match_subreddit_listing() {
    let p = reddit_provider();
    assert!(!p.matches("https://reddit.com/r/rust"));
    assert!(!p.matches("https://reddit.com/r/rust/"));
    assert!(!p.matches("https://reddit.com/user/someone"));
}

#[test]
fn reddit_provider_does_not_match_other_sites() {
    let p = reddit_provider();
    assert!(!p.matches("https://x.com/user/status/123"));
    assert!(!p.matches("https://youtube.com/watch?v=abc"));
}

#[test]
fn reddit_rewrite_appends_json_suffix() {
    let p = reddit_provider();
    let rewritten = p.rewrite_url("https://www.reddit.com/r/rust/comments/abc123/some_title/");
    assert!(
        std::path::Path::new(&rewritten)
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("json")),
        "expected .json suffix, got: {rewritten}"
    );
    assert!(
        !rewritten.contains('?'),
        "query string should be stripped, got: {rewritten}"
    );
}

#[test]
fn reddit_rewrite_strips_query_string() {
    let p = reddit_provider();
    let rewritten = p.rewrite_url("https://reddit.com/r/rust/comments/abc123?utm_source=share");
    assert!(
        std::path::Path::new(&rewritten)
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("json")),
        "expected .json suffix, got: {rewritten}"
    );
    assert!(
        !rewritten.contains("utm_source"),
        "utm param should be gone, got: {rewritten}"
    );
}

#[test]
fn reddit_uses_standard_client_config() {
    use crate::site::rules::config::ClientKind;
    let p = reddit_provider();
    assert_eq!(p.config.request.client, ClientKind::Standard);
}

#[test]
fn reddit_extract_fields_from_api_array_response() {
    // GIVEN: a Reddit-style bare array JSON response
    let p = reddit_provider();
    let json = json!([
        {
            "data": {
                "children": [{
                    "data": {
                        "title": "Rust 2024 edition released",
                        "author": "rustacean42",
                        "score": 4200,
                        "num_comments": 350,
                        "selftext": "Big news for the Rust community.",
                        "url": "https://reddit.com/r/rust/comments/abc123",
                        "subreddit": "rust"
                    }
                }]
            }
        },
        {"data": {"children": []}}
    ]);
    // WHEN: extracting fields
    let fields = p.extract_fields(&json);
    // THEN: all key fields are present
    assert_eq!(
        fields.get("title").map(String::as_str),
        Some("Rust 2024 edition released")
    );
    assert_eq!(
        fields.get("author").map(String::as_str),
        Some("rustacean42")
    );
    assert_eq!(fields.get("score").map(String::as_str), Some("4200"));
    assert_eq!(fields.get("comments").map(String::as_str), Some("350"));
    assert_eq!(fields.get("subreddit").map(String::as_str), Some("rust"));
}

#[test]
fn reddit_build_metadata_sets_platform_and_author() {
    let p = reddit_provider();
    let mut fields = std::collections::HashMap::new();
    fields.insert("title".to_string(), "My Post".to_string());
    fields.insert("author".to_string(), "testuser".to_string());
    fields.insert(
        "url".to_string(),
        "https://reddit.com/r/rust/comments/x".to_string(),
    );
    fields.insert("subreddit".to_string(), "rust".to_string());

    let meta = p.build_metadata(&fields, "https://reddit.com/r/rust/comments/x");
    assert_eq!(meta.platform, "Reddit");
    assert_eq!(meta.author.as_deref(), Some("u/testuser"));
    assert_eq!(meta.title.as_deref(), Some("My Post"));
}

#[test]
fn parse_response_json_accepts_bare_array() {
    // GIVEN: Reddit-style bare array JSON body
    let body = r#"[{"data": {"children": []}}, {"data": {"children": []}}]"#;
    // WHEN: parsing
    let result = parse_response_json(body, "https://example.com");
    // THEN: parses as an array value without error
    assert!(result.is_ok());
    assert!(result.unwrap().is_array());
}

#[test]
fn parse_response_json_accepts_object() {
    let body = r#"{"tweet": {"text": "hello"}}"#;
    let result = parse_response_json(body, "https://example.com");
    assert!(result.is_ok());
    assert!(result.unwrap().is_object());
}

#[test]
fn parse_response_json_fails_on_invalid_json() {
    let body = "not json at all %%%";
    let result = parse_response_json(body, "https://example.com");
    assert!(result.is_err());
}

#[test]
fn parse_response_json_fails_on_html_body() {
    // GIVEN: HTML body — what Reddit returns when HTTP/2-without-ALPN is used
    let body = "<!DOCTYPE html><html><body>Just a moment...</body></html>";
    // WHEN: attempting to parse as JSON
    let result = parse_response_json(body, "https://www.reddit.com/r/rust.json");
    // THEN: error returned so the caller can surface it properly
    assert!(result.is_err());
    let msg = format!("{}", result.unwrap_err());
    assert!(msg.contains("failed to parse JSON"));
}

// ── reddit error-envelope and URL-rewrite edge cases ─────────────────────

#[test]
fn reddit_extract_fields_yields_empty_for_not_found_envelope() {
    // GIVEN: Reddit's error JSON (valid JSON but no listing structure).
    // Before error_for_status() was added, HTTP 404 responses were silently
    // treated as "no fields" rather than a hard error, making the diagnostic
    // message misleading ("check json paths" when the real issue is 404).
    let p = reddit_provider();
    let json = serde_json::json!({"message": "Not Found", "error": 404});
    // WHEN: extracting Reddit fields from the error envelope
    let fields = p.extract_fields(&json);
    // THEN: no fields extracted (the [0].data.children paths don't exist here)
    assert!(
        fields.is_empty(),
        "error envelope should yield no fields, got: {fields:?}"
    );
}

#[test]
fn reddit_rewrite_with_trailing_slash_produces_json_url() {
    // GIVEN: URL with trailing slash (common copy-paste from browser)
    let p = reddit_provider();
    let url = "https://www.reddit.com/r/rust/comments/1krtgr2/media_i_made_a_native_music_player_with_rust/";
    // WHEN: rewriting
    let rewritten = p.rewrite_url(url);
    // THEN: trailing slash consumed by regex, .json appended to slug
    assert_eq!(
        rewritten,
        "https://www.reddit.com/r/rust/comments/1krtgr2/media_i_made_a_native_music_player_with_rust.json"
    );
}

#[test]
fn reddit_rewrite_without_title_slug_produces_json_url() {
    // GIVEN: short URL with post ID but no title slug
    let p = reddit_provider();
    let url = "https://www.reddit.com/r/rust/comments/1krtgr2/";
    // WHEN: rewriting
    let rewritten = p.rewrite_url(url);
    // THEN: .json appended to post ID
    assert_eq!(
        rewritten,
        "https://www.reddit.com/r/rust/comments/1krtgr2.json"
    );
}

// ── json_path_is_non_null ─────────────────────────────────────────────────

#[test]
fn json_path_is_non_null_returns_true_for_existing_string() {
    // GIVEN: FxTwitter-style success response with a non-null tweet object
    let json = json!({"tweet": {"text": "hello", "likes": 42}});
    // WHEN/THEN: paths to real values return true
    assert!(json_path_is_non_null(&json, ".tweet.text"));
    assert!(json_path_is_non_null(&json, ".tweet.likes"));
}

#[test]
fn json_path_is_non_null_returns_false_for_null_value() {
    // GIVEN: FxTwitter-style error where tweet is null (tweet not found)
    let json = json!({"tweet": null, "code": 144});
    // WHEN/THEN: path to null returns false
    assert!(!json_path_is_non_null(&json, ".tweet"));
}

#[test]
fn json_path_is_non_null_returns_false_for_missing_path() {
    // GIVEN: JSON without the expected success field (Reddit 404 envelope)
    let json = json!({"message": "Not Found", "error": 404});
    // WHEN/THEN: paths that don't exist return false
    assert!(!json_path_is_non_null(&json, ".tweet"));
    assert!(!json_path_is_non_null(
        &json,
        "[0].data.children[0].data.title"
    ));
}

#[test]
fn json_path_is_non_null_returns_true_for_number_zero() {
    // GIVEN: JSON with a zero value — falsy in some langs, but not null in Rust
    let json = json!({"count": 0});
    // WHEN/THEN: zero is non-null
    assert!(json_path_is_non_null(&json, ".count"));
}

// ── stackoverflow provider (multi-fetch config) ───────────────────────────

fn stackoverflow_provider() -> ApiRuleProvider {
    make_provider(include_str!("defaults/stackoverflow.toml"))
}

#[test]
fn stackoverflow_provider_matches_question_urls() {
    let p = stackoverflow_provider();
    assert!(p.matches("https://stackoverflow.com/questions/12345/some-title"));
    assert!(p.matches("https://STACKOVERFLOW.COM/questions/99999/title"));
    assert!(p.matches("https://stackoverflow.com/questions/42/x?noredirect=1"));
}

#[test]
fn stackoverflow_provider_does_not_match_non_question_urls() {
    let p = stackoverflow_provider();
    assert!(!p.matches("https://stackoverflow.com/"));
    assert!(!p.matches("https://stackoverflow.com/tags/rust"));
    assert!(!p.matches("https://stackoverflow.com/questions/tagged/rust"));
    assert!(!p.matches("https://youtube.com/watch?v=abc"));
}

#[test]
fn stackoverflow_provider_rewrite_constructs_question_api_url() {
    let p = stackoverflow_provider();
    let url = "https://stackoverflow.com/questions/26946646/how-to-do-x";
    let rewritten = p.rewrite_url(url);
    assert!(rewritten.contains("api.stackexchange.com"));
    assert!(rewritten.contains("26946646"));
    assert!(rewritten.contains("site=stackoverflow"));
    assert!(rewritten.contains("filter=withbody"));
}

#[test]
fn stackoverflow_provider_has_one_additional_fetch() {
    let p = stackoverflow_provider();
    assert_eq!(p.config.additional_fetches.len(), 1);
    assert_eq!(p.additional_rewrite_froms.len(), 1);
}

#[test]
fn stackoverflow_additional_fetch_rewrite_constructs_answers_api_url() {
    let p = stackoverflow_provider();
    let url = "https://stackoverflow.com/questions/26946646/how-to-do-x";
    let af = &p.config.additional_fetches[0];
    let re = &p.additional_rewrite_froms[0];
    let api_url = re.replace(url, af.rewrite_to.as_str()).into_owned();
    assert!(api_url.contains("api.stackexchange.com"));
    assert!(api_url.contains("26946646"));
    assert!(api_url.contains("/answers"));
    assert!(api_url.contains("site=stackoverflow"));
}

#[test]
fn stackoverflow_extract_fields_from_question_json() {
    let p = stackoverflow_provider();
    let json = json!({
        "items": [{
            "title": "How to use Vec in Rust?",
            "body": "<p>I want a vector.</p>",
            "score": 42,
            "answer_count": 3,
            "view_count": 15000,
            "link": "https://stackoverflow.com/questions/12345",
            "creation_date": 1_700_000_000u64,
            "tags": ["rust", "vector"],
            "owner": {"display_name": "rustacean"}
        }]
    });
    let fields = p.extract_fields(&json);
    assert_eq!(
        fields.get("title").map(String::as_str),
        Some("How to use Vec in Rust?")
    );
    assert_eq!(fields.get("score").map(String::as_str), Some("42"));
    assert_eq!(fields.get("answer_count").map(String::as_str), Some("3"));
}

#[test]
fn stackoverflow_additional_fetch_prefix_applied() {
    // Verify that additional fetch fields are prefixed correctly
    // by exercising the apply_additional_fetches logic structurally.
    // We test prefix naming: if the additional fetch config has prefix "ans"
    // and field name "body", the merged key must be "ans_body".
    let p = stackoverflow_provider();
    let af = &p.config.additional_fetches[0];
    assert_eq!(af.prefix, "ans");
    // Confirm the json config has the expected fields
    assert!(af.json.0.contains_key("body"));
    assert!(af.json.0.contains_key("score"));
    assert!(af.json.0.contains_key("is_accepted"));
    assert!(af.json.0.contains_key("author"));
}

// ── auth config integration ───────────────────────────────────────────────

fn provider_with_auth(auth: &str) -> ApiRuleProvider {
    let toml = format!(
        r#"
[site]
name = "test-auth"
patterns = ["example\\.com"]

[rewrite]
from = ".*"
to = "https://api.example.com"

[request]
auth = "{auth}"

[json]
title = ".title"

[template]
format = "{{{{title}}}}"
"#
    );
    make_provider(&toml)
}

#[test]
fn provider_with_auth_config_parses_successfully() {
    // GIVEN: a rule with auth = "env:SOME_TOKEN"
    // WHEN: provider is built
    let p = provider_with_auth("env:SOME_TOKEN");
    // THEN: auth field is stored in config
    assert_eq!(p.config.request.auth.as_deref(), Some("env:SOME_TOKEN"));
}

#[test]
fn provider_with_auth_stores_env_var_name() {
    // GIVEN: auth pointing to a custom env var
    let p = provider_with_auth("env:GITHUB_TOKEN");
    // WHEN: the stored auth string is parsed
    let auth_cfg = AuthConfig::parse(p.config.request.auth.as_deref().unwrap()).unwrap();
    // THEN: correct env var name is stored
    assert_eq!(auth_cfg.env_var, "GITHUB_TOKEN");
    assert!(auth_cfg.bearer);
    assert_eq!(auth_cfg.header_name, "Authorization");
}

#[test]
fn provider_with_custom_header_auth_stores_header_name() {
    // GIVEN: auth with custom header
    let p = provider_with_auth("env:MY_KEY:header=X-Custom-Auth");
    let auth_cfg = AuthConfig::parse(p.config.request.auth.as_deref().unwrap()).unwrap();
    assert_eq!(auth_cfg.header_name, "X-Custom-Auth");
    assert!(!auth_cfg.bearer);
}

#[test]
fn github_issues_provider_parses_and_has_auth() {
    // GIVEN: the embedded github-issues TOML rule
    let p = make_provider(include_str!("defaults/github-issues.toml"));
    // THEN: provider name is correct, auth is set
    assert_eq!(p.config.site.name, "github-issues");
    assert_eq!(p.config.request.auth.as_deref(), Some("env:GITHUB_TOKEN"));
}

#[test]
fn github_issues_provider_matches_issue_and_pr_urls() {
    let p = make_provider(include_str!("defaults/github-issues.toml"));
    assert!(p.matches("https://github.com/rust-lang/rust/issues/12345"));
    assert!(p.matches("https://github.com/owner/repo/pull/999"));
    assert!(p.matches("https://GITHUB.COM/owner/repo/issues/1"));
}

#[test]
fn github_issues_provider_does_not_match_repo_root() {
    let p = make_provider(include_str!("defaults/github-issues.toml"));
    assert!(!p.matches("https://github.com/rust-lang/rust"));
    assert!(!p.matches("https://github.com/owner/repo/tree/main"));
}

#[test]
fn www_hosts_match_and_rewrite_like_the_apex_host() {
    let gh = make_provider(include_str!("defaults/github-issues.toml"));
    let url = "https://www.github.com/owner/repo/pull/7";
    assert!(gh.matches(url));
    assert_eq!(
        gh.rewrite_url(url),
        "https://api.github.com/repos/owner/repo/issues/7"
    );

    let so = stackoverflow_provider();
    let url = "https://www.stackoverflow.com/questions/26946646/how-to-do-x";
    assert!(so.matches(url));
    assert!(
        so.rewrite_url(url)
            .starts_with("https://api.stackexchange.com/2.3/questions/26946646?")
    );
}

#[test]
fn github_issues_rewrite_constructs_api_url() {
    let p = make_provider(include_str!("defaults/github-issues.toml"));
    let rewritten = p.rewrite_url("https://github.com/rust-lang/rust/issues/12345");
    assert_eq!(
        rewritten,
        "https://api.github.com/repos/rust-lang/rust/issues/12345"
    );
}

#[test]
fn github_issues_rewrite_works_for_pull_requests() {
    let p = make_provider(include_str!("defaults/github-issues.toml"));
    // GitHub API exposes PRs under /issues/ endpoint
    let rewritten = p.rewrite_url("https://github.com/owner/repo/pull/42");
    assert_eq!(
        rewritten,
        "https://api.github.com/repos/owner/repo/issues/42"
    );
}

#[test]
fn github_issues_extract_fields_from_api_json() {
    // GIVEN: a GitHub issue API response
    let p = make_provider(include_str!("defaults/github-issues.toml"));
    let json = json!({
        "html_url": "https://github.com/rust-lang/rust/issues/12345",
        "title": "Some bug",
        "state": "open",
        "user": {"login": "contributor"},
        "body": "This is the issue body.",
        "comments": 5,
        "created_at": "2025-01-01T00:00:00Z",
        "labels": [{"name": "bug"}, {"name": "help wanted"}]
    });
    // WHEN: extracting fields
    let fields = p.extract_fields(&json);
    // THEN: key fields are present
    assert_eq!(fields.get("title").map(String::as_str), Some("Some bug"));
    assert_eq!(
        fields.get("author").map(String::as_str),
        Some("contributor")
    );
    assert_eq!(fields.get("state").map(String::as_str), Some("open"));
    assert_eq!(fields.get("comments").map(String::as_str), Some("5"));
}

// ── parse_css_attr_suffix ────────────────────────────────────────────────

#[test]
fn parse_css_attr_suffix_detects_attr() {
    // GIVEN: selector with ::attr(content) suffix
    let (css, attr) = parse_css_attr_suffix("meta[property='og:title']::attr(content)");
    assert_eq!(css, "meta[property='og:title']");
    assert_eq!(attr, Some("content"));
}

#[test]
fn parse_css_attr_suffix_no_suffix_returns_none() {
    // GIVEN: plain selector without ::attr
    let (css, attr) = parse_css_attr_suffix("h1.title");
    assert_eq!(css, "h1.title");
    assert!(attr.is_none());
}

#[test]
fn parse_css_attr_suffix_handles_href_attribute() {
    let (css, attr) = parse_css_attr_suffix("a.link::attr(href)");
    assert_eq!(css, "a.link");
    assert_eq!(attr, Some("href"));
}

#[test]
fn parse_css_attr_suffix_handles_malformed_no_closing_paren() {
    // GIVEN: ::attr( without closing )
    let (css, attr) = parse_css_attr_suffix("meta::attr(content");
    // THEN: treated as no attr suffix
    assert_eq!(css, "meta::attr(content");
    assert!(attr.is_none());
}

// ── extract_css_fields ───────────────────────────────────────────────────

#[test]
fn extract_css_fields_attribute_extraction() {
    // GIVEN: HTML with og:meta tags and a CSS map using ::attr(content)
    let html = r#"<html><head>
            <meta property="og:title" content="Test Title" />
            <meta property="og:description" content="A description" />
            <meta property="og:image" content="https://example.com/img.jpg" />
        </head><body></body></html>"#;
    let mut css_map = HashMap::new();
    css_map.insert(
        "title".to_string(),
        "meta[property='og:title']::attr(content)".to_string(),
    );
    css_map.insert(
        "description".to_string(),
        "meta[property='og:description']::attr(content)".to_string(),
    );
    css_map.insert(
        "image".to_string(),
        "meta[property='og:image']::attr(content)".to_string(),
    );
    // WHEN: extracting
    let fields = extract_css_fields(html, &css_map);
    // THEN: all three fields present
    assert_eq!(fields.get("title").map(String::as_str), Some("Test Title"));
    assert_eq!(
        fields.get("description").map(String::as_str),
        Some("A description")
    );
    assert_eq!(
        fields.get("image").map(String::as_str),
        Some("https://example.com/img.jpg")
    );
}

#[test]
fn extract_css_fields_text_content_extraction() {
    // GIVEN: HTML with an h1 and CSS map using text content (no ::attr)
    let html = "<html><body><h1>Page Heading</h1></body></html>";
    let mut css_map = HashMap::new();
    css_map.insert("title".to_string(), "h1".to_string());
    // WHEN: extracting
    let fields = extract_css_fields(html, &css_map);
    // THEN: text content of h1 is used
    assert_eq!(
        fields.get("title").map(String::as_str),
        Some("Page Heading")
    );
}

#[test]
fn extract_css_fields_missing_element_omitted() {
    // GIVEN: HTML without the targeted element
    let html = "<html><body><p>No heading here</p></body></html>";
    let mut css_map = HashMap::new();
    css_map.insert("title".to_string(), "h1".to_string());
    // WHEN: extracting
    let fields = extract_css_fields(html, &css_map);
    // THEN: field absent (no element found)
    assert!(!fields.contains_key("title"));
}

#[test]
fn extract_css_fields_empty_attr_value_omitted() {
    // GIVEN: meta tag with empty content attribute
    let html = r#"<html><head><meta property="og:title" content="" /></head></html>"#;
    let mut css_map = HashMap::new();
    css_map.insert(
        "title".to_string(),
        "meta[property='og:title']::attr(content)".to_string(),
    );
    // WHEN: extracting
    let fields = extract_css_fields(html, &css_map);
    // THEN: empty attribute value is omitted
    assert!(!fields.contains_key("title"));
}

#[test]
fn extract_css_fields_invalid_selector_logs_and_skips() {
    // GIVEN: an invalid CSS selector
    let html = "<html><body></body></html>";
    let mut css_map = HashMap::new();
    css_map.insert("title".to_string(), "[[[invalid".to_string());
    // WHEN: extracting
    let fields = extract_css_fields(html, &css_map);
    // THEN: field absent, no panic
    assert!(fields.is_empty());
}

// ── rewrite_url_with ─────────────────────────────────────────────────────

#[test]
fn rewrite_url_with_url_placeholder() {
    // GIVEN: template with {url}
    let re = regex::Regex::new(".*").unwrap();
    let result = rewrite_url_with(
        &re,
        "https://api.example.com?url={url}",
        "https://orig.com/page",
    );
    assert!(result.contains("https%3A%2F%2Forig.com%2Fpage"));
}

#[test]
fn rewrite_url_with_capture_group() {
    // GIVEN: template with capture group $1
    let re = regex::Regex::new(r"https://example\.com/items/(\d+)").unwrap();
    let result = rewrite_url_with(
        &re,
        "https://api.example.com/items/$1",
        "https://example.com/items/42",
    );
    assert_eq!(result, "https://api.example.com/items/42");
}

#[test]
fn rewrite_url_with_identity_passthrough() {
    // GIVEN: {url} template that passes original URL through (url-encoded)
    let re = regex::Regex::new(".*").unwrap();
    let result = rewrite_url_with(&re, "{url}", "https://example.com/page");
    assert_eq!(result, "https%3A%2F%2Fexample.com%2Fpage");
}

// ── instagram provider ───────────────────────────────────────────────────

fn instagram_provider() -> ApiRuleProvider {
    make_provider(include_str!("defaults/instagram.toml"))
}

#[test]
fn instagram_provider_matches_post_urls() {
    let p = instagram_provider();
    assert!(p.matches("https://instagram.com/p/ABC123xyz"));
    assert!(p.matches("https://www.instagram.com/p/XYZ789abc"));
    assert!(p.matches("https://INSTAGRAM.COM/p/test123"));
}

#[test]
fn instagram_provider_matches_reel_urls() {
    let p = instagram_provider();
    assert!(p.matches("https://instagram.com/reel/ABC123xyz"));
    assert!(p.matches("https://www.instagram.com/reel/XYZ789"));
}

#[test]
fn instagram_provider_does_not_match_profile_urls() {
    let p = instagram_provider();
    assert!(!p.matches("https://instagram.com/username"));
    assert!(!p.matches("https://instagram.com/"));
    assert!(!p.matches("https://youtube.com/watch?v=abc"));
}

#[test]
fn instagram_provider_has_one_html_fallback() {
    let p = instagram_provider();
    assert_eq!(p.config.fallback.len(), 1);
    assert_eq!(p.fallback_rewrite_froms.len(), 1);
    assert_eq!(p.config.fallback[0].fallback_type, FallbackType::Html);
}

#[test]
fn instagram_provider_fallback_css_has_og_selectors() {
    let p = instagram_provider();
    let css = &p.config.fallback[0].css;
    assert!(css.contains_key("title"));
    assert!(css.contains_key("description"));
    assert!(css.contains_key("image"));
    assert!(css["title"].contains("og:title"));
    assert!(css["image"].contains("og:image"));
}

// ── Twitter template: views is optional ───────────────────────────────────

#[test]
fn twitter_template_renders_engagement_line_without_views() {
    // GIVEN: FxTwitter response where views is null — a common case for older
    // tweets and accounts that haven't enabled view counts.
    let p = twitter_provider();
    let mut fields = HashMap::new();
    fields.insert("author_handle".to_string(), "jack".to_string());
    fields.insert("author_name".to_string(), "jack".to_string());
    fields.insert("text".to_string(), "just setting up my twttr".to_string());
    fields.insert("likes".to_string(), "290120".to_string());
    fields.insert("retweets".to_string(), "123262".to_string());
    fields.insert("replies".to_string(), "16455".to_string());
    // No "views" field — null in JSON → absent from map.
    fields.insert(
        "date".to_string(),
        "Tue Mar 21 20:50:14 +0000 2006".to_string(),
    );
    fields.insert(
        "url".to_string(),
        "https://x.com/jack/status/20".to_string(),
    );

    let markdown = template::render(
        &p.config.template.format,
        &fields,
        "https://x.com/jack/status/20",
    );

    // THEN: the engagement line is present (likes/retweets/replies)
    assert!(
        markdown.contains("290.1K likes"),
        "engagement line must render even without views; got:\n{markdown}"
    );
    assert!(
        markdown.contains("123.3K reposts"),
        "retweets must render; got:\n{markdown}"
    );
    // AND: the views line is silently omitted (not an error)
    assert!(
        !markdown.contains("views"),
        "views line must be omitted when views field is absent; got:\n{markdown}"
    );
    // AND: the rest of the template renders correctly
    assert!(markdown.contains("## @jack (jack)"));
    assert!(markdown.contains("just setting up my twttr"));
    assert!(markdown.contains("[View on X](https://x.com/jack/status/20)"));
}

#[test]
fn twitter_template_renders_views_line_when_views_present() {
    // GIVEN: a tweet with views populated (X Premium / newer tweets)
    let p = twitter_provider();
    let mut fields = HashMap::new();
    fields.insert("author_handle".to_string(), "rustlang".to_string());
    fields.insert(
        "author_name".to_string(),
        "The Rust Programming Language".to_string(),
    );
    fields.insert(
        "text".to_string(),
        "Rust 2024 edition is stable!".to_string(),
    );
    fields.insert("likes".to_string(), "8800".to_string());
    fields.insert("retweets".to_string(), "1200".to_string());
    fields.insert("replies".to_string(), "344".to_string());
    fields.insert("views".to_string(), "3800000".to_string());
    fields.insert(
        "date".to_string(),
        "Mon Nov 28 00:00:00 +0000 2024".to_string(),
    );
    fields.insert(
        "url".to_string(),
        "https://x.com/rustlang/status/1861000000000000000".to_string(),
    );

    let markdown = template::render(
        &p.config.template.format,
        &fields,
        "https://x.com/rustlang/status/1861000000000000000",
    );

    // THEN: views line is present
    assert!(
        markdown.contains("3.8M views"),
        "views line must render when views field is present; got:\n{markdown}"
    );
    // AND: engagement line also present
    assert!(markdown.contains("8.8K likes"));
}

// ── extract_items_array ─────────────────────────────────────────────────

#[test]
fn extract_items_array_returns_all_elements_for_root_array() {
    // GIVEN: a JSON root array with two objects
    let json = json!([{"title": "A"}, {"title": "B"}]);
    // WHEN: extracting with path "."
    let items = extract_items_array(&json, ".").unwrap();
    // THEN: both items are returned
    assert_eq!(items.len(), 2);
}

#[test]
fn extract_items_array_navigates_nested_dot_path() {
    // GIVEN: JSON with nested structure .data.results containing one item
    let json = json!({"data": {"results": [{"x": 1}]}});
    // WHEN: extracting with path ".data.results"
    let items = extract_items_array(&json, ".data.results").unwrap();
    // THEN: the single item is returned
    assert_eq!(items.len(), 1);
}

#[test]
fn extract_items_array_errors_on_missing_path() {
    // GIVEN: JSON that does not contain the requested path
    let json = json!({"other": 1});
    // WHEN: extracting with a missing path segment
    let err = extract_items_array(&json, ".items").unwrap_err();
    // THEN: error message references the missing segment
    assert!(
        err.to_string().contains("items"),
        "expected 'items' in error, got: {err}"
    );
}

#[test]
fn extract_items_array_errors_on_non_array_value() {
    // GIVEN: JSON where the target path resolves to a string, not an array
    let json = json!({"items": "not_array"});
    // WHEN: extracting with that path
    let err = extract_items_array(&json, ".items").unwrap_err();
    // THEN: error message references the path that did not resolve to an array
    assert!(
        err.to_string().contains(".items"),
        "expected path in error, got: {err}"
    );
}

// ── Hacker News item page (MIK-11309) ─────────────────────────────────────

/// The shipped `hackernews.toml` item rule, its Algolia endpoint swapped for a
/// local server on the standard client.
fn hackernews_item_on(port: u16) -> ApiRuleProvider {
    make_provider(
        &include_str!("defaults/hackernews.toml")
            .replace(
                "https://hn.algolia.com/api/v1/items/$1",
                &format!("http://127.0.0.1:{port}/api"),
            )
            .replace("[request]\n", "[request]\nclient = \"standard\"\n"),
    )
}

#[tokio::test]
async fn hackernews_item_renders_up_to_three_top_comments() {
    let (port, _seen) = serve_api_else_status(
        r#"{"title":"Y Combinator","author":"pg","points":57,"url":"http://ycombinator.com",
            "created_at":"2006-10-09","type":"story","children":[
            {"author":"sama","text":"<p>first comment</p>"},
            {"author":"dang","text":"<p>second comment</p>"},
            {"author":"patio11","text":"<p>third comment</p>"},
            {"author":"extra","text":"<p>fourth comment</p>"}]}"#,
        404,
    )
    .await;
    let client = AcceleratedClient::new().unwrap().admitting_fixture_hops();
    let out = hackernews_item_on(port)
        .extract(
            "https://news.ycombinator.com/item?id=1",
            &client,
            None,
            None,
        )
        .await
        .unwrap()
        .markdown;
    for expected in [
        "sama",
        "first comment",
        "dang",
        "second comment",
        "patio11",
        "third comment",
    ] {
        assert!(out.contains(expected), "missing {expected:?} in:\n{out}");
    }
    assert!(!out.contains("fourth comment"), "{out}");
}

#[tokio::test]
async fn hackernews_item_without_comments_has_no_comment_heading() {
    let (port, _seen) = serve_api_else_status(
        r#"{"title":"Y Combinator","author":"pg","points":57,"url":"http://ycombinator.com",
            "created_at":"2006-10-09","type":"story","children":[]}"#,
        404,
    )
    .await;
    let client = AcceleratedClient::new().unwrap().admitting_fixture_hops();
    let out = hackernews_item_on(port)
        .extract(
            "https://news.ycombinator.com/item?id=1",
            &client,
            None,
            None,
        )
        .await
        .unwrap()
        .markdown;
    assert!(!out.contains("Comment"), "{out}");
    assert!(out.contains("Y Combinator"), "{out}");
}

// ── Hacker News comment text (MIK-11323) ──────────────────────────────────

/// One recorded Algolia child whose text carries numeric, hex and named
/// entities, as the live item 1 does.
#[tokio::test]
async fn hackernews_item_decodes_entities_and_leaves_no_blank_slots() {
    let (port, _seen) = serve_api_else_status(
        r#"{"title":"Y Combinator","author":"pg","points":57,"url":"http://ycombinator.com",
            "created_at":"2006-10-09","type":"story","children":[
            {"author":"sama","text":"<p>said &#34;hi&#34; &amp; left &#x27;x&#x2F;y&#x27; &amp;lt;b&amp;gt;</p>"}]}"#,
        404,
    )
    .await;
    let client = AcceleratedClient::new().unwrap().admitting_fixture_hops();
    let out = hackernews_item_on(port)
        .extract(
            "https://news.ycombinator.com/item?id=1",
            &client,
            None,
            None,
        )
        .await
        .unwrap()
        .markdown;
    // HNTXT.1: entities decoded once; an escaped `&lt;` stays literal text.
    assert!(out.contains(r#"said "hi" & left 'x/y' &lt;b&gt;"#), "{out}");
    // HNTXT.2: the two missing comment slots leave no run of blank lines.
    assert!(!out.contains("\n\n\n"), "{out:?}");
}

// ── Bluesky profile and post rules (MIK-11316) ────────────────────────────

/// The embedded rule `name`; fails on an assertion when it is not registered.
fn embedded_provider(name: &str) -> ApiRuleProvider {
    let (_, toml) = crate::site::rules::embedded_rules()
        .into_iter()
        .find(|(n, _)| *n == name)
        .unwrap_or_else(|| panic!("no embedded rule named {name}"));
    make_provider(toml)
}

/// Fields from the primary response plus every `[[fetch_concurrent]]` list,
/// rendered through the rule's template; each response is recorded JSON.
fn render_rule(
    p: &ApiRuleProvider,
    original_url: &str,
    primary: &serde_json::Value,
    lists: &[serde_json::Value],
) -> String {
    let mut fields = p.extract_fields(primary);
    for (cf, list) in p.config.concurrent_fetches.iter().zip(lists) {
        fields.extend(expand_items(list, cf).expect("list resolves"));
    }
    crate::site::rules::template::render(&p.config.template.format, &fields, original_url)
}

const BSKY_PROFILE: &str = "https://bsky.app/profile/bsky.app";
const BSKY_POST: &str = "https://bsky.app/profile/bsky.app/post/3l6oveex3ii2l";

#[test]
fn bluesky_rules_are_embedded_and_match_their_own_urls() {
    let profile = embedded_provider("bluesky");
    let post = embedded_provider("bluesky-post");
    for url in [
        BSKY_PROFILE,
        "https://bsky.app/profile/bsky.app/",
        "https://bsky.app/profile/alice.bsky.social?ref=x",
        "https://bsky.app/profile/did:plc:z72i7hdynmk6r22z27h6tvur",
    ] {
        assert!(profile.matches(url), "profile rule should match {url}");
        assert!(!post.matches(url), "post rule must not match {url}");
    }
    for url in [
        BSKY_POST,
        "https://bsky.app/profile/bsky.app/post/3l6oveex3ii2l?x=1",
    ] {
        assert!(post.matches(url), "post rule should match {url}");
        assert!(!profile.matches(url), "profile rule must not match {url}");
    }
    for url in [
        "https://bsky.app/hashtag/rust",
        "https://bsky.app/profile/bsky.app/follows",
        "https://example.com/profile/bsky.app",
        // A handle or key with query syntax must never reach the API URL.
        "https://bsky.app/profile/a&limit=100",
        "https://bsky.app/profile/a%26limit=100",
        "https://bsky.app/profile/bsky.app/post/abc&depth=9",
        "https://bsky.app/profile/a&b/post/3l6oveex3ii2l",
    ] {
        assert!(!profile.matches(url) && !post.matches(url), "{url}");
    }
}

#[test]
fn bluesky_rules_call_the_keyless_appview_with_the_handle() {
    let profile = embedded_provider("bluesky");
    assert_eq!(
        profile.rewrite_url(BSKY_PROFILE),
        "https://public.api.bsky.app/xrpc/app.bsky.actor.getProfile?actor=bsky.app"
    );
    let feed = &profile.config.concurrent_fetches[0];
    assert_eq!(
        rewrite_url_with(
            &profile.concurrent_rewrite_froms[0],
            &feed.rewrite_to,
            BSKY_PROFILE
        ),
        "https://public.api.bsky.app/xrpc/app.bsky.feed.getAuthorFeed?actor=bsky.app&filter=posts_no_replies&limit=10"
    );
    let post = embedded_provider("bluesky-post");
    let thread = "https://public.api.bsky.app/xrpc/app.bsky.feed.getPostThread?uri=at://bsky.app/app.bsky.feed.post/3l6oveex3ii2l&depth=1&parentHeight=0";
    assert_eq!(post.rewrite_url(BSKY_POST), thread);
    // One request serves the post and its replies.
    assert!(post.config.concurrent_fetches.is_empty());
}

#[test]
fn bluesky_rewrites_keep_only_the_handle_or_did_and_the_post_key() {
    let profile = embedded_provider("bluesky");
    let post = embedded_provider("bluesky-post");
    let did = "did:plc:z72i7hdynmk6r22z27h6tvur";
    for tail in ["/", "?ref=share", "#top", "/?a=1#b"] {
        assert_eq!(
            profile.rewrite_url(&format!("https://bsky.app/profile/{did}{tail}")),
            format!("https://public.api.bsky.app/xrpc/app.bsky.actor.getProfile?actor={did}"),
            "profile tail {tail:?}"
        );
        assert_eq!(
            post.rewrite_url(&format!("https://bsky.app/profile/{did}/post/3l6o{tail}")),
            format!(
                "https://public.api.bsky.app/xrpc/app.bsky.feed.getPostThread?uri=at://{did}/app.bsky.feed.post/3l6o&depth=1&parentHeight=0"
            ),
            "post tail {tail:?}"
        );
    }
}

#[test]
fn bluesky_profile_renders_name_bio_counts_and_five_or_more_posts() {
    let p = embedded_provider("bluesky");
    let profile = json!({
        "handle": "bsky.app", "displayName": "Bluesky",
        "description": "official Bluesky account (check username)\n\nBugs: support@bsky.app",
        "followersCount": 36_130_450, "followsCount": 61, "postsCount": 936
    });
    // Entry 3 is a repost: the feed's post belongs to someone else.
    let feed = json!({"feed": (0..6).map(|i| json!({"post": {
        "author": {"handle": if i == 3 { "other.test" } else { "bsky.app" }},
        "record": {"text": format!("post number {i}"), "createdAt": "2026-12-11T16:38:45.225Z"},
        "likeCount": 1200 + i, "repostCount": 7, "replyCount": 3
    }})).collect::<Vec<_>>()});
    let out = render_rule(&p, BSKY_PROFILE, &profile, &[feed]);
    assert!(out.contains("Bluesky"), "{out}");
    assert!(out.contains("official Bluesky account"), "{out}");
    assert!(out.contains("36.1M"), "{out}");
    for i in 0..6 {
        assert!(out.contains(&format!("post number {i}")), "post {i}: {out}");
    }
    // Each post names its own author, so a repost is not read as the owner's.
    assert!(out.contains("**@other.test**"), "{out}");
    assert_eq!(out.matches("**@bsky.app**").count(), 5, "{out}");
    assert!(!out.contains('{'), "unresolved placeholder: {out}");
}

#[test]
fn bluesky_profile_without_name_or_posts_leaves_no_orphans() {
    let p = embedded_provider("bluesky");
    let profile =
        json!({"handle": "quiet.test", "followersCount": 2, "followsCount": 1, "postsCount": 0});
    let feed = json!({"feed": []});
    let out = render_rule(&p, "https://bsky.app/profile/quiet.test", &profile, &[feed]);
    // The handle heading always resolves; the empty name line is gone.
    assert!(out.starts_with("## @quiet.test"), "{out}");
    assert!(
        !out.contains("**"),
        "no empty bold name or post header: {out}"
    );
    assert!(!out.contains("---"), "no orphan separator: {out}");
    assert!(!out.contains("\n\n\n"), "{out:?}");
    let meta = p.build_metadata(
        &p.extract_fields(&profile),
        "https://bsky.app/profile/quiet.test",
    );
    assert_eq!(meta.author.as_deref(), Some("@quiet.test"));
}

#[test]
fn bluesky_post_renders_text_author_counts_and_top_replies() {
    let p = embedded_provider("bluesky-post");
    let thread = json!({"thread": {"post": {
        "author": {"handle": "bsky.app", "displayName": "Bluesky"},
        "record": {"text": "Bluesky is an open social network.", "createdAt": "2024-10-17T07:06:51.491Z"},
        "likeCount": 63886, "repostCount": 9586, "replyCount": 8793
    }, "replies": [
        {"post": {"author": {"handle": "alice.test", "displayName": "Alice"},
                  "record": {"text": "first reply text"}, "likeCount": 12}},
        {"post": {"author": {"handle": "bob.test", "displayName": "Bob"},
                  "record": {"text": "second reply text"}, "likeCount": 3}}
    ]}});
    let out = render_rule(&p, BSKY_POST, &thread, &[]);
    assert!(out.contains("Bluesky is an open social network."), "{out}");
    assert!(out.contains("\nBluesky\n"), "{out}");
    assert!(out.contains("63.9K"), "{out}");
    assert!(
        out.contains("**@alice.test** replied") && out.contains("first reply text"),
        "{out}"
    );
    assert!(out.contains("second reply text"), "{out}");
    // Only two replies exist: the other three slots leave nothing behind.
    assert_eq!(out.matches("replied").count(), 2, "{out}");
    assert!(!out.contains('{'), "unresolved placeholder: {out}");
    assert!(!out.contains("\n\n\n"), "{out:?}");
}

#[test]
fn bluesky_post_without_display_name_keeps_heading_and_author() {
    let p = embedded_provider("bluesky-post");
    let thread = json!({"thread": {"post": {
        "author": {"handle": "plain.test"},
        "record": {"text": "no name set", "createdAt": "2026-12-01T00:00:00Z"},
        "likeCount": 1, "repostCount": 0, "replyCount": 0
    }}});
    let out = render_rule(&p, BSKY_POST, &thread, &[]);
    assert!(out.starts_with("## @plain.test"), "{out}");
    assert!(out.contains("no name set"), "{out}");
    assert!(!out.contains("replied"), "{out}");
    let meta = p.build_metadata(&p.extract_fields(&thread), BSKY_POST);
    assert_eq!(meta.author.as_deref(), Some("@plain.test"));
}

#[test]
fn bluesky_empty_display_name_renders_no_markdown_rule() {
    let profile = embedded_provider("bluesky");
    let out = render_rule(
        &profile,
        BSKY_PROFILE,
        &json!({"handle": "e.test", "displayName": "", "description": "bio text"}),
        &[json!({"feed": []})],
    );
    assert!(out.starts_with("## @e.test"), "{out}");
    assert!(out.contains("bio text"), "{out}");
    assert!(!out.contains("****"), "{out}");
    let post = embedded_provider("bluesky-post");
    let out = render_rule(
        &post,
        BSKY_POST,
        &json!({"thread": {"post": {
            "author": {"handle": "e.test", "displayName": ""},
            "record": {"text": "hello"}, "likeCount": 1}}}),
        &[],
    );
    assert!(out.starts_with("## @e.test"), "{out}");
    assert!(!out.contains("****"), "{out}");
}

#[test]
fn bluesky_reply_without_a_like_count_keeps_its_author_line() {
    let p = embedded_provider("bluesky-post");
    let thread = json!({"thread": {"post": {
        "author": {"handle": "bsky.app"}, "record": {"text": "root"}, "likeCount": 5
    }, "replies": [
        {"post": {"author": {"handle": "a.test"}, "record": {"text": "liked reply"}, "likeCount": 4}},
        {"post": {"author": {"handle": "b.test"}, "record": {"text": "unliked reply"}}}
    ]}});
    let out = render_rule(&p, BSKY_POST, &thread, &[]);
    // The text must sit under its own author, not under the previous entry.
    let at = out.find("unliked reply").expect("text present");
    let head = out[..at].rfind("**@").expect("an author line precedes it");
    assert!(out[head..at].starts_with("**@b.test** replied"), "{out}");
}

// ── credentials never follow a redirect ───────────────────────────────────

const REDIRECT_TOKEN: &str = "tok-redirect-secret-123";

/// Serve every request on a local port with a 302 to `location` (a path, or
/// a full URL for another host); record each request head.
async fn serve_redirect(location: String) -> (u16, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    use tokio::io::AsyncWriteExt;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = std::sync::Arc::clone(&seen);
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let head = read_request_head(&mut socket).await;
            log.lock().unwrap().push(head);
            let reply = format!(
                "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            let _ = socket.write_all(reply.as_bytes()).await;
        }
    });
    (port, seen)
}

/// A rule whose auth source is `env:GITHUB_TOKEN`; `extra` is more lines for
/// its `[request]` table.
fn auth_provider(extra: &str) -> ApiRuleProvider {
    make_provider(&format!(
        r#"
[site]
name = "redirect-auth"
patterns = ["^http://127\\.0\\.0\\.1"]

[rewrite]
from = "^(http://127\\.0\\.0\\.1:[0-9]+)/.*"
to = "$1/api"

[request]
auth = "env:GITHUB_TOKEN"
{extra}

[json]
title = ".title"

[template]
format = "{{title}}"
"#
    ))
}

fn fixture_auth(github_token: bool) -> ResolvedAuth {
    ResolvedAuth {
        name: "Authorization".to_string(),
        value: format!("Bearer {REDIRECT_TOKEN}"),
        github_token,
    }
}

/// The rule's primary fetch against `http://127.0.0.1:{port}/api`, with a
/// resolved fixture credential (no environment): the body, or the error text
/// (the whole chain).
async fn credentialed_fetch(
    port: u16,
    client: &AcceleratedClient,
    github_token: bool,
    may_carry: fn(&url::Url) -> bool,
) -> Result<String, String> {
    credentialed_fetch_with(&auth_provider(""), port, client, github_token, may_carry).await
}

async fn credentialed_fetch_with(
    p: &ApiRuleProvider,
    port: u16,
    client: &AcceleratedClient,
    github_token: bool,
    may_carry: fn(&url::Url) -> bool,
) -> Result<String, String> {
    credentialed_fetch_auth(p, port, client, fixture_auth(github_token), may_carry).await
}

async fn credentialed_fetch_auth(
    p: &ApiRuleProvider,
    port: u16,
    client: &AcceleratedClient,
    auth: ResolvedAuth,
    may_carry: fn(&url::Url) -> bool,
) -> Result<String, String> {
    let url = format!("http://127.0.0.1:{port}/api");
    p.fetch_body_with(client, &url, &url, None, Some(auth), may_carry)
        .await
        .map_err(|err| format!("{err:#}"))
}

fn has_token(head: &str) -> bool {
    head.contains(REDIRECT_TOKEN)
}

/// `/api` answers 302 to `/final`; `/final` answers 200 with a JSON body.
/// Every request head is recorded.
async fn serve_redirect_then_ok() -> (u16, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    use tokio::io::AsyncWriteExt;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = std::sync::Arc::clone(&seen);
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let head = read_request_head(&mut socket).await;
            let reply = if head.starts_with("GET /final ") {
                let body = r#"{"title":"done"}"#;
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
            } else {
                "HTTP/1.1 302 Found\r\nLocation: /final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_string()
            };
            log.lock().unwrap().push(head);
            let _ = socket.write_all(reply.as_bytes()).await;
        }
    });
    (port, seen)
}

#[tokio::test]
async fn a_github_token_redirect_continues_to_its_location_without_the_token() {
    let (port, seen) = serve_redirect_then_ok().await;
    let client = AcceleratedClient::new().unwrap().admitting_fixture_hops();
    let body = credentialed_fetch(port, &client, true, |_| true)
        .await
        .expect("the follow-up reads the page");
    assert!(body.contains("done"), "{body}");
    let requests = seen.lock().unwrap().clone();
    assert_eq!(requests.len(), 2, "{requests:?}");
    assert!(requests[0].starts_with("GET /api "), "{requests:?}");
    assert!(has_token(&requests[0]), "{requests:?}");
    assert!(requests[1].starts_with("GET /final "), "{requests:?}");
    assert!(!has_token(&requests[1]), "{requests:?}");
}

#[tokio::test]
async fn a_cross_host_redirect_never_sees_the_github_token() {
    let (other_port, other_seen) = serve_redirect_then_ok().await;
    let (port, seen) = serve_redirect(format!("http://127.0.0.1:{other_port}/final")).await;
    let client = AcceleratedClient::new().unwrap().admitting_fixture_hops();
    let body = credentialed_fetch(port, &client, true, |_| true)
        .await
        .expect("the repeat follows to the other host");
    assert!(body.contains("done"), "{body}");
    let reached = other_seen.lock().unwrap().clone();
    assert_eq!(reached.len(), 1, "{reached:?}");
    assert!(!has_token(&reached[0]), "{reached:?}");
    let first = seen.lock().unwrap().clone();
    assert!(has_token(&first[0]), "{first:?}");
    assert!(!first[1..].iter().any(|r| has_token(r)), "{first:?}");
}

#[tokio::test]
async fn no_token_goes_where_the_predicate_refuses() {
    let (port, seen) = serve_redirect_then_ok().await;
    let client = AcceleratedClient::new().unwrap().admitting_fixture_hops();
    credentialed_fetch(port, &client, true, |_| false)
        .await
        .expect("an anonymous fetch still reads the page");
    let requests = seen.lock().unwrap().clone();
    assert!(!requests.is_empty(), "no request reached the server");
    assert!(!requests.iter().any(|r| has_token(r)), "{requests:?}");
}

#[tokio::test]
async fn a_client_nab_did_not_build_is_refused_before_any_send() {
    // A rule read is a checked read now: on a from_client client it is refused,
    // naming from_clients (MIK-11484), and nothing goes out.
    let (port, seen) = serve_redirect_then_ok().await;
    let callers = crate::tls::reqwest_builder(crate::tls::Alpn::Http1And2)
        .build()
        .unwrap();
    let client = AcceleratedClient::from_client(callers).unwrap();
    let error = credentialed_fetch(port, &client, true, |_| true)
        .await
        .expect_err("the read is refused");
    assert!(error.contains("from_clients"), "{error}");
    let requests = seen.lock().unwrap().clone();
    assert!(requests.is_empty(), "a request was sent: {requests:?}");
}

#[tokio::test]
async fn another_rules_auth_is_kept_off_the_redirect_too() {
    // Not a GITHUB_TOKEN source: sent on the first request on the credential
    // twin, and withheld from the follow-up to the redirect's Location (MIK-11411).
    let (port, seen) = serve_redirect_then_ok().await;
    let client = AcceleratedClient::new().unwrap().admitting_fixture_hops();
    credentialed_fetch(port, &client, false, |_| true)
        .await
        .expect("the follow-up reads the page");
    let requests = seen.lock().unwrap().clone();
    assert_eq!(requests.len(), 2, "{requests:?}");
    assert!(has_token(&requests[0]), "{requests:?}");
    assert!(!has_token(&requests[1]), "{requests:?}");
}

#[tokio::test]
async fn a_rule_that_sets_its_own_host_header_gets_no_github_token() {
    let (port, seen) = serve_redirect_then_ok().await;
    let client = AcceleratedClient::new().unwrap().admitting_fixture_hops();
    let p = auth_provider("headers = { \"Host\" = \"elsewhere.example\" }");
    credentialed_fetch_with(&p, port, &client, true, |_| true)
        .await
        .expect("the anonymous route reads the page");
    let requests = seen.lock().unwrap().clone();
    assert!(!requests.is_empty(), "no request reached the server");
    assert!(!requests.iter().any(|r| has_token(r)), "{requests:?}");
}

#[tokio::test]
async fn an_auth_header_named_host_is_never_sent() {
    let (port, seen) = serve_redirect_then_ok().await;
    let client = AcceleratedClient::new().unwrap().admitting_fixture_hops();
    let mut auth = fixture_auth(true);
    auth.name = "Host".to_string();
    credentialed_fetch_auth(&auth_provider(""), port, &client, auth, |_| true)
        .await
        .expect("the anonymous route reads the page");
    let requests = seen.lock().unwrap().clone();
    assert!(!requests.is_empty(), "no request reached the server");
    assert!(!requests.iter().any(|r| has_token(r)), "{requests:?}");
}

#[tokio::test]
async fn a_standard_client_rule_gets_no_github_token() {
    let (port, seen) = serve_redirect_then_ok().await;
    let client = AcceleratedClient::new().unwrap().admitting_fixture_hops();
    let p = auth_provider("client = \"standard\"");
    credentialed_fetch_with(&p, port, &client, true, |_| true)
        .await
        .expect("the anonymous route reads the page");
    let requests = seen.lock().unwrap().clone();
    assert!(!requests.is_empty(), "no request reached the server");
    assert!(!requests.iter().any(|r| has_token(r)), "{requests:?}");
}

/// A `GITHUB_TOKEN` rule with an HTML fallback to the same site.
fn auth_fallback_provider() -> ApiRuleProvider {
    make_provider(
        r#"
[site]
name = "auth-fallback"
patterns = ["^http://127\\.0\\.0\\.1"]

[rewrite]
from = "^(http://127\\.0\\.0\\.1:[0-9]+)/.*"
to = "$1/api"

[request]
auth = "env:GITHUB_TOKEN"
accept = "application/json"

[json]
title = ".title"
body = ".body"

[template]
format = "{title} {body}"

[[fallback]]
rewrite_from = "^(http://127\\.0\\.0\\.1:[0-9]+)/.*"
rewrite_to = "$1/page"
type = "html"

[fallback.css]
title = "h1"
body = "article"
"#,
    )
}

#[tokio::test]
async fn a_refused_credential_client_runs_no_fallback_and_sends_nothing() {
    let (port, seen) = serve_api_else_status("{}", 200).await;
    let url = format!("http://127.0.0.1:{port}/thread");
    // A named session's client approves its credential destinations under
    // the SSRF policy, which refuses a loopback address.
    let entry = crate::session::build_transient_entry(None, Some(&url)).unwrap();
    let client = AcceleratedClient::from_session(&entry).unwrap();
    let err = auth_fallback_provider()
        .extract_with(&url, &client, None, None, Some(fixture_auth(true)), |_| {
            true
        })
        .await
        .expect_err("a refused credential destination is an error");
    let text = format!("{err:#}");
    assert!(text.contains("SSRF blocked"), "{text}");
    assert!(
        err.chain().any(|cause| matches!(
            cause.downcast_ref::<crate::error::NabError>(),
            Some(crate::error::NabError::SsrfBlocked(_))
        )),
        "the typed SSRF refusal is missing from the chain: {text}"
    );
    assert!(!text.contains(REDIRECT_TOKEN), "token in error: {text}");
    let requests = seen.lock().unwrap().clone();
    assert!(
        requests.is_empty(),
        "a request reached the server: {requests:?}"
    );
}

/// Positive control for the test above: with a client that is not refused, the
/// same rule and server reach the configured fallback when the primary answer
/// holds no fields. So the zero requests above come from the refusal.
#[tokio::test]
async fn an_ordinary_client_reaches_the_fallback_when_the_primary_is_empty() {
    let (port, seen) = serve_api_else_status("{}", 200).await;
    let url = format!("http://127.0.0.1:{port}/thread");
    let client = AcceleratedClient::new().unwrap().admitting_fixture_hops();
    let _ = auth_fallback_provider()
        .extract_with(&url, &client, None, None, Some(fixture_auth(true)), |_| {
            true
        })
        .await;
    let requests = seen.lock().unwrap().clone();
    assert!(
        requests.iter().any(|r| r.starts_with("/page")),
        "the fallback was not requested: {requests:?}"
    );
}

#[test]
fn the_credential_header_is_marked_sensitive() {
    let p = auth_provider("");
    let http = crate::tls::reqwest_builder(crate::tls::Alpn::Http1And2)
        .build()
        .unwrap();
    let request = p
        .credentialed_request(
            &http,
            "http://127.0.0.1:1/api",
            "http://127.0.0.1:1/api",
            None,
            None,
            &fixture_auth(true),
        )
        .unwrap()
        .build()
        .unwrap();
    let header = request
        .headers()
        .get("authorization")
        .expect("the credential header is on the request");
    assert!(
        header.is_sensitive(),
        "the credential header is not sensitive"
    );
    let shown = format!("{:?}", request.headers());
    assert!(!shown.contains(REDIRECT_TOKEN), "{shown}");
}

#[derive(Clone, Default)]
pub(super) struct LogSink(pub(super) std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for LogSink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn the_github_token_is_in_no_error_and_no_log_line() {
    let sink = LogSink::default();
    let store = std::sync::Arc::clone(&sink.0);
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || sink.clone())
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let port = serve_status(500).await;
    let client = AcceleratedClient::new().unwrap().admitting_fixture_hops();
    let msg = credentialed_fetch(port, &client, true, |_| true)
        .await
        .expect_err("a 500 is an error");
    assert!(msg.contains("500"), "{msg}");
    assert!(!msg.contains(REDIRECT_TOKEN), "token in error: {msg}");
    let logged = String::from_utf8_lossy(&store.lock().unwrap()).into_owned();
    assert!(!logged.contains(REDIRECT_TOKEN), "token in log: {logged}");
}

/// MIK-11469: a rule's answer is read under the 10 MiB cap, whatever URL the
/// rule names. A small answer reads as before (the control); one byte over the
/// cap is the typed refusal naming the cap, not a whole read into memory.
#[tokio::test]
async fn a_rule_answer_over_the_cap_is_refused() {
    use crate::http_client::BodyTooLarge;
    use crate::test_loopback::{http_reply, serve_reply};

    let client = crate::tls::reqwest_builder(crate::tls::Alpn::Http1And2)
        .no_proxy()
        .build()
        .unwrap();
    let get = |port: u16| {
        let url = format!("http://127.0.0.1:{port}/");
        let client = client.clone();
        async move { (client.get(&url).send().await.unwrap(), url) }
    };

    let (port, _) = serve_reply(http_reply("200 OK", "", b"{\"ok\":true}"));
    let (response, url) = get(port).await;
    assert_eq!(text_of(response, &url).await.unwrap(), "{\"ok\":true}");

    let big = vec![b' '; crate::ssrf::DEFAULT_MAX_BODY_SIZE + 1];
    let (port, _) = serve_reply(http_reply("200 OK", "", &big));
    let (response, url) = get(port).await;
    let refused = text_of(response, &url)
        .await
        .expect_err("an answer over the cap is refused");
    assert!(
        refused
            .chain()
            .any(|cause| cause.downcast_ref::<BodyTooLarge>().is_some()),
        "not the typed refusal: {refused:#}"
    );
}
