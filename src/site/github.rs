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

use anyhow::{Context, Result};
use async_trait::async_trait;

use super::{SiteContent, SiteMetadata, SiteProvider};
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

/// Fetch the raw README for a repository and return it as [`SiteContent`].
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

/// Fetch raw README content from the GitHub API.
///
/// Uses `Accept: application/vnd.github.raw+json` to receive the raw file content
/// directly without base64 encoding.
async fn fetch_readme(client: &AcceleratedClient, owner: &str, repo: &str) -> Result<String> {
    let api_url = format!("https://api.github.com/repos/{owner}/{repo}/readme");
    tracing::debug!("Fetching README from GitHub: {}", api_url);

    let response = client
        .inner()
        .get(&api_url)
        .header("User-Agent", "nab/0.5.0")
        .header("Accept", "application/vnd.github.raw+json")
        .send()
        .await
        .context("Failed to fetch README from GitHub API")?
        .text()
        .await
        .context("Failed to read README response body")?;

    Ok(response)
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
}
