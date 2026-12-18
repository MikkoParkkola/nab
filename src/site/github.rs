// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0

//! GitHub repository README extraction via GitHub API.
//!
//! Uses the public GitHub REST API to extract repository README content
//! for repo root pages.  Issues and pull requests are handled by the
//! `github-issues` TOML rule.
//!
//! No authentication required for public repositories.
//!
//! # Example
//!
//! ```rust,no_run
//! use nab::site::{SiteProvider, github::GitHubProvider};
//! use nab::AcceleratedClient;
//!
//! # async fn example() -> anyhow::Result<()> {
//! let client = AcceleratedClient::new()?;
//! let provider = GitHubProvider;
//!
//! let content = provider.extract(
//!     "https://github.com/rust-lang/rust",
//!     &client,
//!     None,
//!     None
//! ).await?;
//!
//! println!("{}", content.markdown);
//! # Ok(())
//! # }
//! ```

use std::sync::LazyLock;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use scraper::{Html, Selector};

use super::{SiteContent, SiteMetadata, SiteProvider};
use crate::content::html::html2md_parse;
use crate::http_client::AcceleratedClient;

/// GitHub repository README content provider using GitHub API.
///
/// Issues and pull requests are handled by the `github-issues` TOML rule;
/// this provider only handles repo root URLs for README extraction.
pub struct GitHubProvider;

#[async_trait]
impl SiteProvider for GitHubProvider {
    fn name(&self) -> &'static str {
        "github"
    }

    fn matches(&self, url: &str) -> bool {
        // Issues and PRs are handled by the `github-issues` TOML rule.
        // This hardcoded provider only handles repo root URLs (README extraction).
        repo_path_segments(url).is_some_and(|segments| is_repo_root_path(&segments))
    }

    async fn extract(
        &self,
        url: &str,
        client: &AcceleratedClient,
        _cookies: Option<&str>,
        _prefetched_html: Option<&[u8]>,
    ) -> Result<SiteContent> {
        extract_repo_readme(url, client).await
    }
}

// ============================================================================
// URL helpers
// ============================================================================

/// Hosts that serve repositories. Every other `*.github.com` host (blog, gist,
/// docs) has its own path layout and must not be read as `{owner}/{repo}`.
const GITHUB_HOSTS: &[&str] = &["github.com", "www.github.com"];

/// Non-empty path segments of a URL on a [`GITHUB_HOSTS`] host, else `None`.
fn repo_path_segments(url: &str) -> Option<Vec<String>> {
    let parsed = crate::util::http_url_on_host(url, GITHUB_HOSTS)?;
    Some(
        parsed
            .path_segments()?
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect(),
    )
}

/// `true` for `{owner}/{repo}` and `{owner}/{repo}/tree/{branch...}` paths.
fn is_repo_root_path(segments: &[String]) -> bool {
    match segments.len() {
        2 => true,
        n if n >= 3 => segments[2].eq_ignore_ascii_case("tree"),
        _ => false,
    }
}

/// Parse `github.com/{owner}/{repo}` from a URL, stripping query/fragment.
fn parse_repo_url(url: &str) -> Result<(String, String)> {
    let mut segments = repo_path_segments(url)
        .context("URL is not on github.com")?
        .into_iter();
    let owner = segments
        .next()
        .context("Could not extract owner from URL")?;
    let repo = segments.next().context("Could not extract repo from URL")?;
    Ok((owner, repo))
}

// ============================================================================
// Extraction helpers
// ============================================================================

/// Fetch the rendered README for a repository and return it as [`SiteContent`].
async fn extract_repo_readme(url: &str, client: &AcceleratedClient) -> Result<SiteContent> {
    let (owner, repo) = parse_repo_url(url)?;
    let readme = fetch_readme(client, &owner, &repo).await?;

    let canonical_url = format!("https://github.com/{owner}/{repo}");

    let metadata = SiteMetadata {
        author: None,
        title: Some(format!("{owner}/{repo}")),
        published: None,
        platform: "GitHub".to_string(),
        canonical_url,
        media_urls: vec![],
        engagement: None,
    };

    Ok(SiteContent {
        markdown: readme,
        metadata,
    })
}

/// Fetch the README from the GitHub API as rendered HTML and convert it.
///
/// Uses `Accept: application/vnd.github.html+json`: the raw file is markdown
/// with inline HTML blocks (`<picture>`, `<p align>`, `<details>`) and
/// reference links, which the HTML converter would flatten; the rendered
/// document is plain HTML it converts well.
async fn fetch_readme(client: &AcceleratedClient, owner: &str, repo: &str) -> Result<String> {
    let api_url = format!("https://api.github.com/repos/{owner}/{repo}/readme");
    tracing::debug!("Fetching README from GitHub: {}", api_url);

    let token = std::env::var("GITHUB_TOKEN")
        .ok()
        .filter(|token| !token.is_empty());
    let (status, body) = readme_get(client, &api_url, token.as_deref(), is_github_api_url).await?;
    readme_from_response(status, &body)
}

/// Whether `url` may carry `GITHUB_TOKEN`: `https://api.github.com` on port
/// 443 with no userinfo. The token is bound to this URL, not to a reader: a
/// rewrite that does not match would otherwise leave an arbitrary URL.
pub(crate) fn is_github_api_url(url: &url::Url) -> bool {
    url.scheme() == "https"
        && url.host_str() == Some("api.github.com")
        && url.port_or_known_default() == Some(443)
        && url.username().is_empty()
        && url.password().is_none()
}

/// One README GET: the status and body of the answer. The token is carried
/// only where `may_carry` says the URL may have it and the client is one nab
/// built (see [`AcceleratedClient::credential_client`]), on a client that
/// follows no redirect. A redirect answer is continued through the client's
/// guarded redirect path ([`AcceleratedClient::continue_redirect`]) to its
/// `Location`, with no token: the endpoint may need the token to issue the
/// redirect, and repeating the original URL would then fail.
async fn readme_get(
    client: &AcceleratedClient,
    url: &str,
    token: Option<&str>,
    may_carry: fn(&url::Url) -> bool,
) -> Result<(u16, String)> {
    let credentialed = match token {
        Some(token) => match url::Url::parse(url).ok().filter(may_carry) {
            // A refusal (the SSRF policy) is an error, never a reason to try
            // the same URL on another route.
            Some(parsed) => client
                .credential_client(&parsed)
                .await?
                .map(|http| (token, http)),
            None => None,
        },
        None => None,
    };
    let Some((token, http)) = credentialed else {
        return readme_answer(
            readme_builder(client.inner(), url, None)
                .send()
                .await
                .context("Failed to fetch README from GitHub API")?,
        )
        .await;
    };
    let response = readme_builder(&http, url, Some(token))
        .send()
        .await
        .context("Failed to fetch README from GitHub API")?;
    let location = response
        .headers()
        .get(reqwest::header::LOCATION)
        .and_then(|value| value.to_str().ok());
    let Some(next) = crate::ssrf::redirect_location(url, response.status().as_u16(), location)
    else {
        return readme_answer(response).await;
    };
    // A client built to follow no redirect keeps that choice: the redirect
    // answer is the answer.
    if !client.follows_redirects() {
        return readme_answer(response).await;
    }
    // Errors name the target's origin only: its query may hold a signature.
    let target = url::Url::parse(&next)
        .map_err(|_| anyhow::anyhow!("the redirect target is not a valid URL"))?;
    let origin = crate::http_client::origin_label(&target);
    let headers = readme_builder(client.inner(), &next, None)
        .build()
        .map_err(|error| anyhow::Error::new(error.without_url()))?
        .headers()
        .clone();
    let from = url::Url::parse(url).with_context(|| format!("invalid URL '{url}'"))?;
    let reply = client
        .continue_redirect(
            &from,
            &target,
            headers,
            crate::ssrf::DEFAULT_MAX_REDIRECTS.saturating_sub(1),
        )
        .await
        .map_err(|error| crate::http_client::redirect_failure(error, &origin))
        .context("Failed to fetch README from GitHub API")?;
    // A body cut at the size cap (or a partial answer) is not a README.
    if let Some(note) = reply.cap_note() {
        bail!("the README redirect target at {origin} gave an incomplete answer: {note}");
    }
    Ok((reply.status.as_u16(), reply.text_lossy()))
}

/// The status and body of a README answer, read under the size cap like every
/// guarded answer. A body cut at the cap or a partial (206) answer that does
/// not prove it holds the whole file is not a README: it is refused with the
/// cap note, naming the origin the answer came from (its path and query stay
/// out of the message). An error status is decided by its status, and its body
/// is not read.
async fn readme_answer(response: reqwest::Response) -> Result<(u16, String)> {
    let url = response.url().clone();
    let origin = crate::http_client::origin_label(&url);
    let reply = crate::http_client::safe_response_from(
        response,
        url,
        0,
        crate::ssrf::DEFAULT_MAX_BODY_SIZE,
        crate::http_client::READ_UNLESS_ERROR_STATUS,
    )
    .await
    .context("Failed to read README response body")?;
    if let Some(note) = reply.cap_note() {
        bail!("the README answer from {origin} gave an incomplete answer: {note}");
    }
    Ok((reply.status.as_u16(), reply.text_lossy()))
}

/// The README API request on `http`, with a bearer token when one is given
/// (`bearer_auth` marks the value sensitive, so it never prints).
fn readme_builder(
    http: &reqwest::Client,
    url: &str,
    token: Option<&str>,
) -> reqwest::RequestBuilder {
    let request = http
        .get(url)
        .header("User-Agent", "nab/0.5.0")
        .header("Accept", "application/vnd.github.html+json");
    match token {
        Some(token) => request.bearer_auth(token),
        None => request,
    }
}

/// Heading permalink anchors and their icons; they are not README text.
static README_CHROME: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("a.anchor, svg").expect("static readme chrome selector"));

/// Turn the API response (`status`, `body`) into README markdown; a non-2xx
/// status is an error, so the caller falls back to the generic path.
fn readme_from_response(status: u16, body: &str) -> Result<String> {
    if !(200..300).contains(&status) {
        bail!("GitHub README API answered HTTP {status}");
    }
    // The README is repository-controlled text, so it gets the same
    // ingestion sanitizing as every other HTML path.
    let (clean, _report) = crate::security::sanitize(body);
    let mut tree = Html::parse_fragment(&clean);
    let doomed: Vec<_> = tree.select(&README_CHROME).map(|el| el.id()).collect();
    for id in doomed {
        if let Some(mut node) = tree.tree.get_mut(id) {
            node.detach();
        }
    }
    Ok(html2md_parse(&tree.html()))
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- matches() tests -------------------------------------------------------

    #[test]
    fn does_not_match_github_issues_urls() {
        let provider = GitHubProvider;
        // Issues are handled by the github-issues TOML rule, not this provider.
        assert!(!provider.matches("https://github.com/rust-lang/rust/issues/12345"));
        assert!(!provider.matches("https://GITHUB.COM/owner/repo/ISSUES/999"));
    }

    #[test]
    fn does_not_match_github_pull_request_urls() {
        let provider = GitHubProvider;
        // PRs are handled by the github-issues TOML rule, not this provider.
        assert!(!provider.matches("https://github.com/rust-lang/rust/pull/67890"));
        assert!(!provider.matches("https://github.com/owner/repo/pull/1"));
    }

    #[test]
    fn matches_github_repo_root_urls() {
        let provider = GitHubProvider;
        // Plain repo root
        assert!(provider.matches("https://github.com/rust-lang/rust"));
        assert!(provider.matches("https://github.com/owner/repo"));
        // Repo root with trailing slash
        assert!(provider.matches("https://github.com/owner/repo/"));
        // Branch browsing via /tree/
        assert!(provider.matches("https://github.com/owner/repo/tree/main"));
        assert!(provider.matches("https://github.com/owner/repo/tree/feature/my-branch"));
    }

    #[test]
    fn does_not_match_non_repo_github_urls() {
        let provider = GitHubProvider;
        // Deep paths that are NOT repo root
        assert!(!provider.matches("https://github.com/owner/repo/commits"));
        assert!(!provider.matches("https://github.com/owner/repo/blob/main/src/lib.rs"));
        assert!(!provider.matches("https://github.com/owner/repo/releases"));
        assert!(!provider.matches("https://github.com/owner/repo/actions"));
        assert!(!provider.matches("https://github.com/owner/repo/wiki"));
        // Non-GitHub site
        assert!(!provider.matches("https://youtube.com/watch?v=abc"));
    }

    #[test]
    fn does_not_match_other_hosts_that_contain_github_com() {
        let provider = GitHubProvider;
        for url in [
            "https://blog.github.com/security/some-post/",
            "https://blog.github.com/a/b",
            "https://gist.github.com/a/b",
            "https://notgithub.com/a/b",
            "https://github.com.evil.example/a/b",
            "https://evil.example/github.com/a/b",
            "https://evil.example/?u=https://github.com/a/b",
            "https://github.com@evil.example/a/b",
        ] {
            assert!(!provider.matches(url), "{url}");
        }
        assert!(provider.matches("https://www.github.com/owner/repo"));
    }

    #[test]
    fn does_not_match_github_user_profile_urls() {
        let provider = GitHubProvider;
        // User profile: only one segment after github.com
        assert!(!provider.matches("https://github.com/rust-lang"));
        assert!(!provider.matches("https://github.com/"));
    }

    // ---- repo_path_segments() / is_repo_root_path() tests ----------------------

    fn is_repo_root(url: &str) -> bool {
        repo_path_segments(url).is_some_and(|s| is_repo_root_path(&s))
    }

    #[test]
    fn repo_root_recognises_owner_repo() {
        assert!(is_repo_root("https://github.com/owner/repo"));
        assert!(is_repo_root("https://github.com/owner/repo/"));
    }

    #[test]
    fn repo_root_accepts_tree_path() {
        assert!(is_repo_root("https://github.com/owner/repo/tree/main"));
        assert!(is_repo_root("https://github.com/owner/repo/tree/v1.0.0"));
    }

    #[test]
    fn repo_root_rejects_deep_segments() {
        assert!(!is_repo_root("https://github.com/owner/repo/issues/1"));
        assert!(!is_repo_root(
            "https://github.com/owner/repo/blob/main/Cargo.toml"
        ));
        assert!(!is_repo_root("https://github.com/owner"));
    }

    #[test]
    fn parse_repo_url_rejects_other_hosts() {
        assert!(parse_repo_url("https://blog.github.com/security/post").is_err());
    }

    // ---- parse_repo_url() tests ------------------------------------------------

    #[test]
    fn parse_repo_url_extracts_owner_and_repo() {
        let (owner, repo) = parse_repo_url("https://github.com/rust-lang/rust").unwrap();
        assert_eq!(owner, "rust-lang");
        assert_eq!(repo, "rust");
    }

    #[test]
    fn parse_repo_url_strips_query_and_tree_suffix() {
        let (owner, repo) =
            parse_repo_url("https://github.com/owner/my-repo/tree/main?tab=readme").unwrap();
        assert_eq!(owner, "owner");
        assert_eq!(repo, "my-repo");
    }

    // ---- readme_from_response() tests (MIK-11310) --------------------------------

    /// Shape of `Accept: application/vnd.github.html+json` for a README with a
    /// `<picture>` logo header, as popular repositories ship. Fictional project.
    const PICTURE_README_HTML: &str = r##"<div class="markdown-body"><div align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://example.com/logo-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset="https://example.com/logo-light.svg">
    <img alt="Acme logo: a stylised anvil" src="https://example.com/logo-light.svg" width="50%" style="max-width: 100%;">
  </picture>
<p><a href="https://acme.example/">Website</a> | <a href="https://acme.example/start">Start</a></p>
</div>
<p>Acme is a build tool. It compiles, tests and packages projects.</p>
<div class="markdown-heading"><h2 class="heading-element">Why Acme?</h2><a id="user-content-why-acme" class="anchor" aria-label="Permalink: Why Acme?" href="#why-acme"><svg class="octicon octicon-link" viewBox="0 0 16 16" width="16" height="16" aria-hidden="true"><path d="m7.775 3.275"></path></svg></a></div>
<ul>
<li><strong>Speed:</strong> Incremental builds.</li>
<li><strong>Safety:</strong> Hermetic sandboxes.</li>
</ul>
<pre><code>    acme build --release
</code></pre></div>"##;

    const PLAIN_README_HTML: &str = r##"<div class="markdown-body"><div class="markdown-heading"><h1 class="heading-element">tiny</h1><a id="user-content-tiny" class="anchor" href="#tiny"><svg class="octicon" aria-hidden="true"><path d="m7 3"></path></svg></a></div>
<p>A <em>tiny</em> tool. See <a href="https://example.com/docs">the docs</a>.</p>
<ul>
<li>one</li>
<li>two</li>
</ul></div>"##;

    #[test]
    fn picture_header_readme_becomes_text_and_image() {
        let md = readme_from_response(200, PICTURE_README_HTML).unwrap();
        for tag in ["<picture", "<source", "<div", "<p", "<img", "srcset="] {
            assert!(!md.contains(tag), "raw tag {tag} left in:\n{md}");
        }
        assert!(
            md.contains("![Acme logo: a stylised anvil]"),
            "img alt lost:\n{md}"
        );
        assert!(md.contains("Why Acme?"), "{md}");
        assert!(md.contains("Speed:"), "{md}");
        assert!(
            md.contains("    acme build --release"),
            "code indentation lost:\n{md}"
        );
        assert!(!md.contains("Permalink"), "heading anchor leaked:\n{md}");
    }

    #[test]
    fn plain_readme_keeps_its_text_and_links() {
        let md = readme_from_response(200, PLAIN_README_HTML).unwrap();
        assert!(md.contains("tiny"), "{md}");
        assert!(md.contains("[the docs](https://example.com/docs)"), "{md}");
        assert!(!md.contains('<'), "raw markup left in:\n{md}");
    }

    #[test]
    fn non_success_status_is_an_error_not_a_readme() {
        let not_found = r#"{"message":"Not Found"}"#;
        let rate_limited = r#"{"message":"API rate limit exceeded"}"#;
        let err = readme_from_response(404, not_found).unwrap_err();
        assert!(err.to_string().contains("404"), "{err}");
        let err = readme_from_response(403, rate_limited).unwrap_err();
        assert!(err.to_string().contains("403"), "{err}");
    }

    fn built_readme_request(token: Option<&str>) -> reqwest::Request {
        let client = AcceleratedClient::new().unwrap();
        readme_builder(
            client.inner(),
            "https://api.github.com/repos/o/r/readme",
            token,
        )
        .build()
        .unwrap()
    }

    #[test]
    fn readme_request_sends_the_token_as_bearer_auth() {
        let request = built_readme_request(Some("t0k"));
        let auth = request.headers().get("authorization");
        assert_eq!(auth.map(|v| v.to_str().unwrap()), Some("Bearer t0k"));
    }

    #[tokio::test]
    async fn only_a_client_nab_built_can_carry_the_token() {
        let parsed = url::Url::parse("https://api.github.com/x").unwrap();
        let built = AcceleratedClient::new().unwrap();
        assert!(built.credential_client(&parsed).await.unwrap().is_some());
        let callers = crate::tls::reqwest_builder(crate::tls::Alpn::Http1And2)
            .build()
            .unwrap();
        let opaque = AcceleratedClient::from_client(callers).unwrap();
        assert!(opaque.credential_client(&parsed).await.unwrap().is_none());
    }

    #[test]
    fn only_https_api_github_com_gets_the_token() {
        for (url, expected) in [
            ("https://api.github.com/repositories/1/readme", true),
            ("https://api.github.com:443/repositories/1/readme", true),
            ("https://API.GitHub.com/x", true),
            ("https://api.github.com:8443/x", false),
            ("http://api.github.com/x", false),
            ("http://api.github.com:443/x", false),
            ("https://api.github.com.evil.example/x", false),
            ("https://evil@api.github.com/x", false),
            ("https://user:pw@api.github.com/x", false),
            ("https://api.github.com@evil.example/x", false),
            ("https://github.com/x", false),
        ] {
            let parsed = url::Url::parse(url).unwrap();
            assert_eq!(is_github_api_url(&parsed), expected, "{url}");
        }
    }

    #[test]
    fn readme_request_without_a_token_stays_anonymous() {
        let request = built_readme_request(None);
        assert!(request.headers().get("authorization").is_none());
        assert_eq!(
            request.headers().get("accept").map(|v| v.to_str().unwrap()),
            Some("application/vnd.github.html+json")
        );
    }

    const SENTINEL: &str = "sentinel-gh-token-7f3a";

    type Heads = std::sync::Arc<std::sync::Mutex<Vec<String>>>;

    /// A local server on a background thread. `/readme` is answered with a
    /// redirect to `location`; every other path gets a short 200 page. The
    /// raw head of each request is kept in the returned list.
    fn serve_readme(location: String) -> (u16, Heads) {
        use std::io::{Read, Write};

        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Heads::default();
        let record = Heads::clone(&seen);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut raw = Vec::new();
                let mut chunk = [0u8; 512];
                while !raw.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => raw.extend_from_slice(&chunk[..n]),
                    }
                }
                let head = String::from_utf8_lossy(&raw).into_owned();
                let is_readme = head.starts_with("GET /readme ");
                record.lock().unwrap().push(head);
                let status_line = if is_readme { "302 Found" } else { "200 OK" };
                let target = if is_readme {
                    format!("Location: {location}\r\n")
                } else {
                    String::new()
                };
                let body = if is_readme { "" } else { "ok" };
                let reply = format!(
                    "HTTP/1.1 {status_line}\r\n{target}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(reply.as_bytes());
            }
        });
        (port, seen)
    }

    fn carries_token(head: &str) -> bool {
        head.to_ascii_lowercase().contains(SENTINEL)
    }

    fn heads_of(seen: &Heads) -> Vec<String> {
        seen.lock().unwrap().clone()
    }

    #[tokio::test]
    async fn a_redirect_continues_to_its_location_without_the_token() {
        let (port, seen) = serve_readme("/final".to_string());
        let client = AcceleratedClient::new().unwrap().admitting_fixture_hops();
        let url = format!("http://127.0.0.1:{port}/readme");
        let (status, _body) = readme_get(&client, &url, Some(SENTINEL), |_| true)
            .await
            .unwrap();
        assert_eq!(status, 200);
        let heads = heads_of(&seen);
        assert_eq!(heads.len(), 2, "{heads:?}");
        assert!(heads[0].starts_with("GET /readme "), "{heads:?}");
        assert!(carries_token(&heads[0]), "{heads:?}");
        assert!(heads[1].starts_with("GET /final "), "{heads:?}");
        assert!(!carries_token(&heads[1]), "{heads:?}");
    }

    /// MIK-11450 UPB.25 (PR 584): `/readme` redirects to `/final`, which answers
    /// with exactly `reply` (a whole HTTP response). Returns the port.
    fn serve_readme_redirecting_to(reply: Vec<u8>) -> u16 {
        use std::io::{Read, Write};

        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut raw = Vec::new();
                let mut chunk = [0u8; 512];
                while !raw.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => raw.extend_from_slice(&chunk[..n]),
                    }
                }
                if raw.starts_with(b"GET /readme ") {
                    let _ = stream.write_all(
                        b"HTTP/1.1 302 Found\r\nLocation: /final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                } else if raw.starts_with(b"GET /final ") {
                    let _ = stream.write_all(&reply);
                } else {
                    // Any other path is a different answer, so a client that
                    // asked for the wrong place cannot pass on the reply.
                    let _ = stream.write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                }
            }
        });
        port
    }

    /// The continuation of a README redirect refuses a partial answer (a 206
    /// that does not prove it holds the whole page) and a body cut at the size
    /// cap, with the cap note, instead of returning the incomplete text.
    #[tokio::test]
    async fn a_redirect_target_that_answers_partially_is_not_a_readme() {
        let cap = crate::ssrf::DEFAULT_MAX_BODY_SIZE;
        let mut cut = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            cap + 1
        )
        .into_bytes();
        cut.resize(cut.len() + cap + 1, b'x');
        for (name, reply, note) in [
            (
                "a 206",
                b"HTTP/1.1 206 Partial Content\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
                    .to_vec(),
                "PARTIAL",
            ),
            ("a body cut at the cap", cut, "TRUNCATED"),
        ] {
            let port = serve_readme_redirecting_to(reply);
            let client = AcceleratedClient::new().unwrap().admitting_fixture_hops();
            let url = format!("http://127.0.0.1:{port}/readme");
            // The token is load-bearing: without one the read takes the
            // anonymous route, which has no size cap (MIK-11461).
            let err = readme_get(&client, &url, Some(SENTINEL), |_| true)
                .await
                .expect_err("an incomplete answer is not a README");
            let text = format!("{err:#}");
            assert!(text.contains("incomplete answer"), "{name}: {text}");
            assert!(text.contains(note), "{name}: {text}");
        }
    }

    #[tokio::test]
    async fn a_cross_host_redirect_never_sees_the_token() {
        let (other_port, other_seen) = serve_readme("/unused".to_string());
        let (port, seen) = serve_readme(format!("http://127.0.0.1:{other_port}/final"));
        let client = AcceleratedClient::new().unwrap().admitting_fixture_hops();
        let url = format!("http://127.0.0.1:{port}/readme");
        readme_get(&client, &url, Some(SENTINEL), |_| true)
            .await
            .unwrap();
        let others = heads_of(&other_seen);
        assert_eq!(others.len(), 1, "{others:?}");
        assert!(!carries_token(&others[0]), "{others:?}");
        let heads = heads_of(&seen);
        assert!(carries_token(&heads[0]), "{heads:?}");
        assert!(!heads[1..].iter().any(|h| carries_token(h)), "{heads:?}");
    }

    #[tokio::test]
    async fn no_token_goes_where_the_predicate_refuses() {
        let (port, seen) = serve_readme("/final".to_string());
        let client = AcceleratedClient::new().unwrap();
        let url = format!("http://127.0.0.1:{port}/readme");
        readme_get(&client, &url, Some(SENTINEL), |_| false)
            .await
            .unwrap();
        let heads = heads_of(&seen);
        assert!(!heads.is_empty(), "no request reached the server");
        assert!(!heads.iter().any(|h| carries_token(h)), "{heads:?}");
    }

    #[tokio::test]
    async fn a_client_nab_did_not_build_sends_no_token() {
        let (port, seen) = serve_readme("/final".to_string());
        let callers = crate::tls::reqwest_builder(crate::tls::Alpn::Http1And2)
            .build()
            .unwrap();
        let client = AcceleratedClient::from_client(callers).unwrap();
        let url = format!("http://127.0.0.1:{port}/readme");
        readme_get(&client, &url, Some(SENTINEL), |_| true)
            .await
            .unwrap();
        let heads = heads_of(&seen);
        assert!(!heads.is_empty(), "no request reached the server");
        assert!(!heads.iter().any(|h| carries_token(h)), "{heads:?}");
    }

    #[tokio::test]
    async fn a_refused_credential_client_sends_nothing() {
        let (port, seen) = serve_readme("/final".to_string());
        let url = format!("http://127.0.0.1:{port}/readme");
        let entry = crate::session::build_transient_entry(None, Some(&url)).unwrap();
        let client = AcceleratedClient::from_session(&entry).unwrap();
        let err = readme_get(&client, &url, Some(SENTINEL), |_| true)
            .await
            .expect_err("the approval refuses a loopback address");
        let text = format!("{err:#}");
        assert!(text.contains("SSRF blocked"), "{text}");
        assert!(
            err.chain().any(|cause| matches!(
                cause.downcast_ref::<crate::error::NabError>(),
                Some(crate::error::NabError::SsrfBlocked(_))
            )),
            "the typed SSRF refusal is missing from the chain: {text}"
        );
        assert!(!text.contains(SENTINEL), "{text}");
        let heads = heads_of(&seen);
        assert!(heads.is_empty(), "a request reached the server: {heads:?}");
    }

    #[tokio::test]
    async fn a_refused_continuation_destination_receives_no_connection() {
        let (other_port, other_seen) = serve_readme("/unused".to_string());
        let (port, seen) = serve_readme(format!("http://127.0.0.1:{other_port}/final"));
        let url = format!("http://127.0.0.1:{port}/readme");
        let entry = crate::session::build_transient_entry(None, Some(&url)).unwrap();
        let allowed = std::net::SocketAddr::from(([127, 0, 0, 1], port));
        let client = AcceleratedClient::from_test_session(&entry, allowed).unwrap();
        let err = readme_get(&client, &url, Some(SENTINEL), |_| true)
            .await
            .expect_err("the continuation destination is refused");
        let text = format!("{err:#}");
        assert!(text.contains("SSRF blocked"), "{text}");
        assert!(
            !heads_of(&seen).is_empty(),
            "the first request was not sent"
        );
        let reached = heads_of(&other_seen);
        assert!(
            reached.is_empty(),
            "the refused host was reached: {reached:?}"
        );
    }

    #[tokio::test]
    async fn a_client_that_follows_no_redirect_is_not_made_to_follow_one() {
        let (port, seen) = serve_readme("/final".to_string());
        let client = AcceleratedClient::new_no_redirect().unwrap();
        let url = format!("http://127.0.0.1:{port}/readme");
        let (status, _body) = readme_get(&client, &url, Some(SENTINEL), |_| true)
            .await
            .unwrap();
        assert_eq!(status, 302);
        let heads = heads_of(&seen);
        assert_eq!(heads.len(), 1, "the redirect was followed: {heads:?}");
    }

    #[tokio::test]
    async fn the_redirect_target_query_is_not_in_the_error() {
        // The target refuses the connection, so the follow-up fails.
        let (port, seen) =
            serve_readme("http://127.0.0.1:1/final?sig=secret-sig-11411".to_string());
        let client = AcceleratedClient::new().unwrap().admitting_fixture_hops();
        let url = format!("http://127.0.0.1:{port}/readme");
        let err = readme_get(&client, &url, Some(SENTINEL), |_| true)
            .await
            .expect_err("the follow-up cannot connect");
        let text = format!("{err:#}");
        // The failure is the follow-up's: the first request was answered.
        assert_eq!(heads_of(&seen).len(), 1, "{text}");
        assert!(
            text.contains("redirect target at http://127.0.0.1:1"),
            "{text}"
        );
        assert!(!text.contains("secret-sig-11411"), "{text}");
    }

    #[derive(Clone, Default)]
    struct LogSink(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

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
    async fn the_token_is_in_no_error_and_no_log_line() {
        let sink = LogSink::default();
        let store = std::sync::Arc::clone(&sink.0);
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || sink.clone())
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        let client = AcceleratedClient::new().unwrap();
        let unreachable = "http://127.0.0.1:1/readme";
        let err = readme_get(&client, unreachable, Some(SENTINEL), |_| true)
            .await
            .unwrap_err();
        assert!(!format!("{err:#}").contains(SENTINEL), "{err:#}");
        let logged = String::from_utf8_lossy(&store.lock().unwrap()).into_owned();
        assert!(!logged.contains(SENTINEL), "{logged}");
    }

    // MIK-11461: the size cap and the partial-answer refusal on every README
    // route, not only on the redirect continuation.

    /// A whole HTTP response with an honest `Content-Length`.
    fn http_reply(status: &str, headers: &str, body: &[u8]) -> Vec<u8> {
        let mut reply = format!(
            "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        reply.extend_from_slice(body);
        reply
    }

    /// A local server that answers every request with `reply` (a whole HTTP
    /// response). Returns the port and the raw head of each request.
    fn serve_reply(reply: Vec<u8>) -> (u16, Heads) {
        use std::io::{Read, Write};

        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Heads::default();
        let record = Heads::clone(&seen);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut raw = Vec::new();
                let mut chunk = [0u8; 512];
                while !raw.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => raw.extend_from_slice(&chunk[..n]),
                    }
                }
                record
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&raw).into_owned());
                let _ = stream.write_all(&reply);
            }
        });
        (port, seen)
    }

    /// `readme_get` on a loopback server, with a deadline so a regression
    /// fails instead of waiting for the client timeout.
    async fn read_readme(port: u16, token: Option<&str>) -> Result<(u16, String)> {
        let client = AcceleratedClient::new().unwrap().admitting_fixture_hops();
        let url = format!("http://127.0.0.1:{port}/readme");
        tokio::time::timeout(
            std::time::Duration::from_secs(60),
            readme_get(&client, &url, token, |_| true),
        )
        .await
        .expect("the README read did not finish")
    }

    const CAP: usize = crate::ssrf::DEFAULT_MAX_BODY_SIZE;

    /// An answer a README must not be made of: a 206 that does not prove it
    /// holds the whole file, and a body cut at the size cap.
    fn incomplete_answers() -> [(&'static str, Vec<u8>, &'static str); 2] {
        [
            (
                "a 206 without a Content-Range",
                http_reply("206 Partial Content", "", b"ok"),
                "PARTIAL",
            ),
            (
                "a body of the cap plus one byte",
                http_reply("200 OK", "", &vec![b'x'; CAP + 1]),
                "TRUNCATED",
            ),
        ]
    }

    /// With and without a token, a README answer that is partial or cut at the
    /// cap is refused with the cap note, not shown as the README.
    #[tokio::test]
    async fn an_incomplete_direct_answer_is_not_a_readme() {
        for token in [None, Some(SENTINEL)] {
            for (name, reply, note) in incomplete_answers() {
                let (port, seen) = serve_reply(reply);
                let case = format!("{name}, token {}", token.is_some());
                let err = read_readme(port, token)
                    .await
                    .expect_err(&format!("{case}: an incomplete answer is not a README"));
                let text = format!("{err:#}");
                assert!(text.contains("incomplete answer"), "{case}: {text}");
                assert!(text.contains(note), "{case}: {text}");
                // The error names the origin of the answer, never its path.
                assert!(
                    text.contains(&format!("http://127.0.0.1:{port}")),
                    "{case}: {text}"
                );
                assert!(!text.contains("/readme"), "{case}: {text}");
                // The route taken is the one the case names: with a token the
                // request carried it, without one it did not.
                let heads = heads_of(&seen);
                assert_eq!(heads.len(), 1, "{case}: {heads:?}");
                assert_eq!(carries_token(&heads[0]), token.is_some(), "{case}");
            }
        }
    }

    /// A whole README is returned as it was before, on each route: a body of
    /// exactly the cap, a 206 that proves it holds the whole file, an ordinary
    /// short page.
    #[tokio::test]
    async fn a_whole_readme_is_returned_unchanged() {
        let at_cap = vec![b'x'; CAP];
        let whole_range = "Content-Range: bytes 0-5/6\r\n";
        let cases = [
            (
                "a body of exactly the cap",
                http_reply("200 OK", "", &at_cap),
                200,
                CAP,
            ),
            (
                "a 206 covering the whole file",
                http_reply("206 Partial Content", whole_range, b"abcdef"),
                206,
                6,
            ),
            (
                "a short page",
                http_reply("200 OK", "", b"<p>hi</p>"),
                200,
                9,
            ),
        ];
        for token in [None, Some(SENTINEL)] {
            for (name, reply, status, len) in cases.clone() {
                let (port, _seen) = serve_reply(reply);
                let case = format!("{name}, token {}", token.is_some());
                let (got, body) = read_readme(port, token)
                    .await
                    .unwrap_or_else(|e| panic!("{case}: {e:#}"));
                assert_eq!((got, body.len()), (status, len), "{case}");
            }
        }
    }

    /// An error status is decided by its status: its body is not read, so a
    /// reply that promises a body and never sends it does not hold the read.
    #[tokio::test]
    async fn an_error_status_is_decided_without_reading_its_body() {
        use std::io::{Read, Write};

        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            // Connections are kept open, with the body unsent, for the life of
            // the test process.
            let mut held = Vec::new();
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut raw = [0u8; 1024];
                let _ = stream.read(&mut raw);
                let _ = stream.write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 100000\r\nConnection: close\r\n\r\n",
                );
                held.push(stream);
            }
        });
        for token in [None, Some(SENTINEL)] {
            let answer =
                tokio::time::timeout(std::time::Duration::from_secs(5), read_readme(port, token))
                    .await;
            let case = format!("token {}", token.is_some());
            let (status, _body) = answer
                .unwrap_or_else(|_| panic!("{case}: the read waited for the body of a 404"))
                .unwrap_or_else(|e| panic!("{case}: {e:#}"));
            assert_eq!(status, 404, "{case}");
        }
    }

    /// A README is decoded as every page is, by `decode_body` (the byte-order
    /// mark, else the charset the server names, else UTF-8), on both routes.
    /// The direct answer and a redirect continuation give the same text for
    /// the same bytes, and that text is pinned literally.
    #[tokio::test]
    async fn a_direct_and_a_continued_readme_read_alike() {
        let latin1 = "Content-Type: text/html; charset=iso-8859-1\r\n";
        let cases = [
            ("a BOM", "", b"\xEF\xBB\xBF<p>hi</p>".to_vec(), "<p>hi</p>"),
            (
                "latin-1",
                latin1,
                b"<p>caf\xE9</p>".to_vec(),
                "<p>caf\u{e9}</p>",
            ),
        ];
        for (name, headers, body, expected) in cases {
            let reply = http_reply("200 OK", headers, &body);
            let (direct_port, _) = serve_reply(reply.clone());
            let (final_port, _) = serve_reply(reply);
            let (redirect_port, _) = serve_readme(format!("http://127.0.0.1:{final_port}/final"));
            let (_, direct) = read_readme(direct_port, Some(SENTINEL)).await.unwrap();
            let (_, continued) = read_readme(redirect_port, Some(SENTINEL)).await.unwrap();
            assert_eq!(direct, continued, "{name}");
            assert_eq!(direct, expected, "{name}");
        }
    }

    /// The continuation of a credentialed redirect keeps refusing an incomplete
    /// answer with its sentence and the target's origin (PR 584).
    #[tokio::test]
    async fn a_redirect_to_an_incomplete_answer_names_the_target_origin() {
        for (name, reply, note) in incomplete_answers() {
            let (final_port, _) = serve_reply(reply);
            let (port, seen) = serve_readme(format!("http://127.0.0.1:{final_port}/final"));
            let err = read_readme(port, Some(SENTINEL))
                .await
                .expect_err(&format!("{name}: an incomplete answer is not a README"));
            let text = format!("{err:#}");
            assert!(text.contains("incomplete answer"), "{name}: {text}");
            assert!(text.contains(note), "{name}: {text}");
            assert!(
                text.contains(&format!("http://127.0.0.1:{final_port}")),
                "{name}: {text}"
            );
            assert!(!text.contains("/final"), "{name}: {text}");
            // The credentialed route ran: its first request carried the token.
            let heads = heads_of(&seen);
            assert!(carries_token(&heads[0]), "{name}: {heads:?}");
        }
    }
}
