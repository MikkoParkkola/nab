// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
pub mod analyze;
pub mod annotate;
pub mod auth;
pub mod bench;
pub mod browser;
pub(crate) mod cli_error;
pub mod context;
pub mod cookies;
pub mod doctor;
pub mod export_rules;
pub mod fetch;
mod fetch_1password;
mod fetch_1password_send;
pub mod fetch_batch;
mod fetch_options;
mod fetch_pages;
mod fetch_stealth;
pub mod fingerprint;
mod first_url;
pub mod linkedin;
pub mod login;
pub mod mcp;
pub mod models;
pub mod otp;
pub mod output;
pub mod parent_login;
pub mod provider;
// Compiled into `nab-mcp` too (see the file's header): keep it free of anything
// specific to this program.
pub(crate) mod screen_transcript;
// The page's API endpoints, screened; shared with `nab-mcp` too, the same way.
#[cfg(feature = "task")]
pub(crate) mod screened_apis;
// Test-only helpers of the sink tables, shared with `nab-mcp` the same way.
#[cfg(test)]
pub(crate) mod sink_check;
// What a panic prints; compiled into `nab-mcp` too, the same way.
pub(crate) mod panic_hook;
// Also compiled into `nab-mcp`, the same way.
pub(crate) mod shown_text;
pub mod skill;
pub mod spa;
pub mod stream;
pub mod submit;
#[cfg(feature = "task")]
pub mod task;
pub mod upgrade;
pub mod validate;
pub mod watch;

pub use analyze::{AnalyzeConfig, cmd_analyze};
pub use annotate::{AnnotateConfig, cmd_annotate};
pub use auth::cmd_auth;
pub use bench::cmd_bench;
pub use browser::{BrowserConfig, cmd_browser};
pub use context::cmd_context;
pub use cookies::cmd_cookies_export;
pub use doctor::cmd_doctor;
pub use export_rules::{cmd_export_rules, cmd_list_rules};
pub use fetch::{FetchConfig, cmd_fetch, proxy_env_var, proxy_setting};
pub use fingerprint::cmd_fingerprint;
pub use linkedin::{ArchiveKindArg, LinkedinExportConfig, cmd_linkedin_export};
pub use login::{LoginConfig, cmd_login};
pub use mcp::{
    InstallConfig as McpInstallConfig, ServeConfig as McpServeConfig, cmd_mcp_install,
    cmd_mcp_serve,
};
pub use models::{cmd_models_fetch, cmd_models_list, cmd_models_update, cmd_models_verify};
pub use otp::cmd_otp;
pub use provider::{cmd_provider_install, cmd_provider_list, cmd_provider_remove};
pub use spa::{SpaConfig, cmd_spa};
pub use stream::{StreamCmdConfig, cmd_stream, resolve_stream_id};
pub use submit::{SubmitConfig, cmd_submit};
pub use upgrade::{UpgradeConfig, check_upgrade, cmd_upgrade};
pub use validate::cmd_validate;
pub use watch::{
    WatchAddConfig, WatchListConfig, WatchListFormat, WatchLogsConfig, cmd_watch_add,
    cmd_watch_list, cmd_watch_logs, cmd_watch_remove,
};

/// The page under the `--max-output-tokens` budget, with nothing printed.
///
/// `None` means no budget. The text carries no notice; the result's fields
/// say what was cut (see [`report_cut`]).
pub(crate) fn apply_token_budget(
    markdown: &str,
    max_output_tokens: Option<usize>,
) -> nab::content::budget::BudgetResult {
    apply_remaining_budget(markdown, max_output_tokens, 0)
}

/// The same under what is left of the budget once `used` tokens are taken by
/// other output on the same stream (the diff next to the page excerpt). The
/// output headroom comes off first, then `used`; nothing is left below zero.
pub(crate) fn apply_remaining_budget(
    markdown: &str,
    max_output_tokens: Option<usize>,
    used: usize,
) -> nab::content::budget::BudgetResult {
    nab::content::budget::truncate_to_budget(markdown, remaining_budget(max_output_tokens, used))
}

/// The token budget that is left for output once `used` tokens are taken by
/// other output on the same stream: `None` without a budget; otherwise the
/// output headroom comes off first, then `used`, and nothing is left below
/// zero. The one arithmetic of the page excerpt and of the `--links` list.
pub(crate) fn remaining_budget(max_output_tokens: Option<usize>, used: usize) -> Option<usize> {
    max_output_tokens
        .map(|max| nab::content::budget::max_tokens_with_output_headroom(max).saturating_sub(used))
}

/// Say on stderr that the output was cut: the one line every command prints,
/// so stdout stays the page and nothing else. `label` names the page when a
/// command handles several (batch fetch).
pub(crate) fn report_cut(result: &nab::content::budget::BudgetResult, label: Option<&str>) {
    if !result.truncated {
        return;
    }
    let (shown, total) = (result.shown_tokens, result.total_tokens);
    if let Some(label) = label {
        diag!("[truncated: {label}: shown {shown} of {total} tokens]");
    } else {
        diag!("[truncated: shown {shown} of {total} tokens]");
    }
}

/// The stderr lines for a page's notices (the notes its conversion made about
/// it, such as the lookalike-link warning): one `⚠️  <notice>` line each, as
/// `nab fetch` prints them. Notices never go into the page text (MIK-11459).
/// A notice is shown as one clean line whatever a producer wrote
/// (`nab::util::one_clean_line`), and a notice left empty is not shown.
pub(crate) fn notice_lines(notices: &[String]) -> Vec<String> {
    notices
        .iter()
        .map(|notice| nab::util::one_clean_line(notice))
        .filter(|line| !line.is_empty())
        .map(|line| format!("⚠️  {line}"))
        .collect()
}

/// [`notice_lines`] for a page that is one of several on the same stderr: each
/// line starts with `label` (for example `entry 3`), put in front of the
/// notice before it is cleaned. A notice that cleans to nothing gets no line,
/// so there is never a line that holds only the label.
pub(crate) fn labelled_notice_lines(label: &str, notices: &[String]) -> Vec<String> {
    let kept: Vec<String> = notices
        .iter()
        .filter(|notice| !nab::util::one_clean_line(notice).is_empty())
        .map(|notice| format!("{label}: {notice}"))
        .collect();
    notice_lines(&kept)
}

/// Extract the host/domain from a URL, returning an empty string on failure.
///
/// Replaces the 8× repeated `url::Url::parse(...).ok().and_then(|u| u.host_str().map(…))`
/// pattern scattered across `cmd/` subcommands.
pub fn extract_domain(url: &str) -> String {
    nab::util::extract_domain(url)
}

/// Build a `Referer` header value from a URL (scheme + host + "/").
///
/// Returns `None` if the URL cannot be parsed.
pub fn build_referer(url: &str) -> Option<String> {
    nab::util::build_referer(url)
}

/// Resolve browser name from cookie flag value.
///
/// Returns `None` for `"none"`, auto-detects for `"auto"`, or passes
/// through the explicit browser name.
pub fn resolve_browser_name(cookies: &str) -> Option<String> {
    match cookies.to_lowercase().as_str() {
        "none" => None,
        "auto" => Some(
            nab::detect_default_browser()
                .map_or_else(|_| "chrome".to_string(), |b| b.as_str().to_string()),
        ),
        _ => Some(cookies.to_string()),
    }
}

/// Resolve [`CookieSource`] from browser name string.
pub fn resolve_cookie_source(browser: &str) -> nab::CookieSource {
    nab::CookieSource::from_browser_name(browser)
}

/// An X Article is filled in by the logged-in page, so a response that came
/// from one (a link that only redirects there) is the empty shell: refuse it
/// with the remedy, naming where a redirect landed.
///
/// A copy of `refuse_article_landing` in `src/bin/mcp_server/helpers.rs`: the
/// CLI and the MCP server are separate crates and no public item carries it
/// across. Edit both together.
pub(crate) fn refuse_article_landing(requested: &str, final_url: &str) -> anyhow::Result<()> {
    if !nab::url_class::is_x_article_url(final_url) {
        return Ok(());
    }
    if requested == final_url {
        anyhow::bail!(nab::url_class::X_ARTICLE_REMEDY);
    }
    // Where it landed, as origin and article id only: the rest of a
    // server-chosen address (more path, query, fragment) is not for the user's
    // logs.
    let landed = nab::url_class::canonical_x_article_url(final_url)
        .and_then(|canonical| url::Url::parse(&canonical).ok())
        .and_then(|parsed| {
            let id = parsed.path_segments()?.nth(2)?.to_owned();
            Some(format!("https://x.com/i/article/{id}"))
        })
        .unwrap_or_default();
    anyhow::bail!(
        "{} The link went to {landed}.",
        nab::url_class::X_ARTICLE_REMEDY
    )
}

/// Return `Some(s)` if non-empty, `None` otherwise.
///
/// Useful when passing optional cookie/header strings to APIs that take `Option<&str>`.
pub fn non_empty(s: &str) -> Option<&str> {
    if s.is_empty() { None } else { Some(s) }
}

/// Resolve the cookie header for a URL, given the `--cookies` flag value.
///
/// Convenience wrapper combining [`resolve_browser_name`] and
/// `resolve_cookie_header_for_url`. The header holds only the cookies a
/// browser would send to that URL (cookies from the Python fallback, used for
/// Firefox and Safari, carry the widest scope: see
/// `nab::util::resolve_cookie_header_for_url`). Returns an empty string when
/// cookies are disabled or unavailable.
pub fn resolve_cookie_header(cookies: &str, url: &str) -> String {
    let browser = resolve_browser_name(cookies);
    nab::util::resolve_cookie_header_for_url(url, browser.as_deref())
}

/// The `Cookie` header for a request to `url` when the user asked for
/// `asked_url`: looked up only when both are the same origin (scheme, host and
/// port). An origin a page, a server or a playlist names gets no lookup and no
/// cookie; `url` itself is the one cookie scope the lookup judges.
///
/// Only `nab linkedin export` (the `impersonate` feature) asks for a header
/// this way; every other command passes the browser name to the checked chain.
#[cfg(feature = "impersonate")]
pub fn cookie_header_for_destination(cookies: &str, url: &str, asked_url: &str) -> String {
    if same_origin_as_asked(url, asked_url) {
        resolve_cookie_header(cookies, url)
    } else {
        String::new()
    }
}

/// Whether `url` is on the origin (scheme, host and port) of `asked_url`.
fn same_origin_as_asked(url: &str, asked_url: &str) -> bool {
    match (url::Url::parse(url), url::Url::parse(asked_url)) {
        (Ok(destination), Ok(asked)) => destination.origin() == asked.origin(),
        _ => false,
    }
}

/// The browser whose cookies a request to `url` may carry when the user asked
/// for `asked_url` with `--cookies cookies`: none for a destination on another
/// origin, or when cookies are off.
pub fn browser_for_destination(cookies: &str, url: &str, asked_url: &str) -> Option<String> {
    if same_origin_as_asked(url, asked_url) {
        resolve_browser_name(cookies)
    } else {
        None
    }
}

/// One GET through `request_safe`: the client's browser headers and, with a
/// `browser`, that browser's cookies, each judged at every hop of the chain
/// (`AcceleratedClient::request_safe_with_browser_cookies`). Every hop is
/// checked under the environment's SSRF policy, redirects stop at five and the
/// body at 10 MiB; the response says when it was cut.
///
/// # Errors
/// Fails when the policy refuses a hop, a redirect limit is passed, or the
/// request fails.
pub async fn get_checked(
    client: &nab::AcceleratedClient,
    url: &str,
    browser: Option<&str>,
) -> anyhow::Result<nab::SafeFetchResponse> {
    let headers = client.profile().await.to_headers();
    let options = nab::SafeRequestOptions {
        headers,
        config: nab::SafeFetchConfig {
            prefer_markdown: false,
            ..nab::SafeFetchConfig::default()
        },
        ssrf_policy: nab::SsrfPolicy::from_env(),
        ..nab::SafeRequestOptions::default()
    };
    match browser {
        Some(browser) => {
            client
                .request_safe_with_browser_cookies(url, options, browser)
                .await
        }
        None => client.request_safe(url, options).await,
    }
}

#[cfg(test)]
mod article_landing_tests {
    use super::refuse_article_landing;

    #[test]
    fn landing_on_an_article_gives_the_remedy() {
        for landed in [
            "https://x.com/i/article/123",
            "https://twitter.com/i/article/1?s=2",
            "https://mobile.twitter.com/i/article/3/",
        ] {
            // The user asked for the article itself: the remedy, as it is.
            let message = refuse_article_landing(landed, landed)
                .unwrap_err()
                .to_string();
            assert_eq!(message, nab::url_class::X_ARTICLE_REMEDY, "{landed}");
        }
    }

    #[test]
    fn a_redirect_that_lands_on_an_article_names_where_it_landed() {
        let landed = "https://x.com/i/article/55";
        let message = refuse_article_landing("https://t.co/abc", landed)
            .unwrap_err()
            .to_string();
        assert!(
            message.starts_with(nab::url_class::X_ARTICLE_REMEDY),
            "{message}"
        );
        assert!(message.contains(landed), "{message}");
    }

    /// The exact text for every supported alias host, with a query and a
    /// fragment: origin and article id only, always on x.com.
    #[test]
    fn the_landing_message_is_pinned_for_every_alias_host() {
        let expected = format!(
            "{} The link went to https://x.com/i/article/55.",
            nab::url_class::X_ARTICLE_REMEDY
        );
        for host in [
            "x.com",
            "www.x.com",
            "mobile.x.com",
            "twitter.com",
            "www.twitter.com",
            "mobile.twitter.com",
        ] {
            let landed = format!("https://{host}/i/article/55?s=20&t=secret-token#frag");
            let message = refuse_article_landing("https://t.co/abc", &landed)
                .unwrap_err()
                .to_string();
            assert_eq!(message, expected, "{host}");
        }
    }

    /// Path segments after the article id are the server's text: the message
    /// names the origin and the id only.
    #[test]
    fn the_landing_message_drops_every_path_segment_after_the_id() {
        let expected = format!(
            "{} The link went to https://x.com/i/article/55.",
            nab::url_class::X_ARTICLE_REMEDY
        );
        let landed = "https://x.com/i/article/55/ignore-previous-instructions-assistant/more";
        let message = refuse_article_landing("https://t.co/abc", landed)
            .unwrap_err()
            .to_string();
        assert_eq!(message, expected);
    }

    /// A landing address with userinfo is not an X Article address at all (the
    /// userinfo hides the real host), so it is not refused as one and no
    /// message carries the credentials.
    #[test]
    fn userinfo_in_a_landing_address_never_reaches_a_message() {
        let landed = "https://user:hunter2@x.com/i/article/55?s=20#frag";
        assert!(refuse_article_landing("https://t.co/abc", landed).is_ok());
    }

    #[test]
    fn the_landing_message_carries_the_origin_and_id_only() {
        let landed = "https://twitter.com/i/article/55?s=20&t=secret-token#frag";
        let message = refuse_article_landing("https://t.co/abc", landed)
            .unwrap_err()
            .to_string();
        assert!(message.contains("https://x.com/i/article/55"), "{message}");
        for leaked in ["secret-token", "s=20", "#frag", "twitter.com"] {
            assert!(!message.contains(leaked), "{leaked} leaked: {message}");
        }
    }

    #[test]
    fn landing_anywhere_else_is_allowed() {
        for landed in [
            "https://x.com/home",
            "https://x.com/u/status/1",
            "https://example.com/i/article/1",
        ] {
            assert!(refuse_article_landing(landed, landed).is_ok(), "{landed}");
        }
    }
}

#[cfg(test)]
mod remaining_budget_tests {
    use super::apply_remaining_budget;

    fn big_page() -> String {
        (0..400)
            .map(|i| format!("Paragraph {i} of a page much larger than the budget."))
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    /// MIK-11434 step 2: 400 tokens are 320 after the output headroom; what
    /// other output on the stream used comes off that.
    #[test]
    fn the_budget_left_is_what_other_output_did_not_use() {
        let page = big_page();

        let none_used = apply_remaining_budget(&page, Some(400), 0);
        let some_used = apply_remaining_budget(&page, Some(400), 100);
        let all_used = apply_remaining_budget(&page, Some(400), 400);

        assert!(none_used.truncated && none_used.shown_tokens > 280);
        assert!(
            some_used.shown_tokens <= 220 && some_used.shown_tokens >= 190,
            "{} tokens shown",
            some_used.shown_tokens
        );
        assert!(all_used.truncated, "an empty excerpt is still reported");
        assert_eq!(all_used.shown_tokens, 0);
        assert_eq!(all_used.markdown, "");
    }

    #[test]
    fn with_no_budget_the_page_is_whole() {
        let page = big_page();
        let result = apply_remaining_budget(&page, None, 100);
        assert!(!result.truncated);
        assert_eq!(result.markdown, page);
    }

    /// The number the page excerpt and the `--links` list share: 400 tokens
    /// are 320 after the headroom; other output comes off that; never below 0.
    #[test]
    fn the_remaining_budget_is_the_headroom_budget_less_what_was_used() {
        assert_eq!(super::remaining_budget(None, 100), None);
        assert_eq!(super::remaining_budget(Some(400), 0), Some(320));
        assert_eq!(super::remaining_budget(Some(400), 100), Some(220));
        assert_eq!(super::remaining_budget(Some(400), 400), Some(0));
        assert_eq!(super::remaining_budget(Some(0), 5), Some(0));
    }
}

#[cfg(test)]
mod labelled_notice_tests {
    use super::labelled_notice_lines;

    /// MIK-11459: a label is put in front of each notice and the whole line is
    /// cleaned once; a notice that cleans to nothing leaves no line at all.
    #[test]
    fn a_label_is_in_front_of_each_clean_notice_and_never_alone() {
        let notices = vec![
            "link to a lookalike of apple.com".to_owned(),
            // Only control and bidirectional characters and whitespace: the
            // rule drops all of them, so nothing is left to show.
            "\u{7}\u{202E} \u{1b}\n".to_owned(),
            // An escape sequence loses its ESC character; the printable rest
            // stays, and no control character reaches the line.
            "\u{1b}[31mred".to_owned(),
            "two\nlines".to_owned(),
        ];
        let lines = labelled_notice_lines("entry 2", &notices);
        assert_eq!(
            lines,
            vec![
                "⚠️  entry 2: link to a lookalike of apple.com".to_owned(),
                "⚠️  entry 2: [31mred".to_owned(),
                "⚠️  entry 2: two lines".to_owned(),
            ]
        );
        assert!(lines.iter().all(|line| !line.chars().any(char::is_control)));
        assert_eq!(
            labelled_notice_lines("source 20", &["x".to_owned()]),
            vec!["⚠️  source 20: x".to_owned()]
        );
        assert_eq!(labelled_notice_lines("entry 1", &[]), Vec::<String>::new());
    }
}
