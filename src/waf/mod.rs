// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Web Application Firewall (WAF) challenge handling.
//!
//! This module groups per-vendor challenge solvers behind a small
//! dispatcher API. The current release implements the **AWS WAF** replay
//! solver (see [`aws`]); future releases will add Cloudflare Turnstile
//! and `DataDome` replay paths.
//!
//! # Flow
//!
//! ```text
//!     HTML + headers
//!         │
//!         ▼
//!   detect_challenge ──► Some(ChallengeKind::AwsWaf(ctx))
//!         │
//!         ▼
//!    solve_challenge ──► Ok(Cookie { name:"aws-waf-token", value:"..." })
//!                        Err(WafError::UnknownAlgorithm) → caller falls
//!                        back to js / browser tier
//! ```
//!
//! The public API is intentionally narrow so that callers (CLI, MCP,
//! library embedders) can route through one function instead of
//! branching on vendor.

pub mod aws;

pub use aws::{AwsWafError, ChallengeAlgorithmMap, GokuContext, SolvedChallenge};

/// Top-level errors returned by the WAF dispatcher.
#[derive(Debug, thiserror::Error)]
pub enum WafError {
    /// The response does not look like a known WAF challenge.
    #[error("waf: no challenge detected")]
    NoChallenge,
    /// AWS WAF replay path failed. See inner error.
    #[error("waf: aws replay failed: {0}")]
    Aws(#[from] AwsWafError),
    /// Non-AWS vendor not yet supported.
    #[error("waf: vendor not implemented: {0}")]
    NotImplemented(&'static str),
}

/// Identified challenge kind after `detect_challenge` runs.
///
/// Each variant carries the parsed context the solver needs so the
/// caller does not re-parse the HTML.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChallengeKind {
    /// AWS WAF `gokuProps` challenge.
    AwsWaf(Box<GokuContext>),
    /// AWS WAF declared a challenge in a response header (`x-amzn-waf-action`
    /// set to `challenge` or `captcha`) but the page has no replay properties:
    /// a script or XHR client gets the status and header without the
    /// interstitial script.
    AwsWafDeclared,
    /// Cloudflare / Turnstile — placeholder, not solved in replay yet.
    Cloudflare,
    /// `DataDome` — placeholder, not solved in replay yet.
    DataDome,
}

/// Whether the response headers declare an AWS WAF Challenge or CAPTCHA action
/// (`x-amzn-waf-action` set to `challenge` or `captcha`).
#[must_use]
pub fn aws_challenge_declared<'a, I>(headers: I) -> bool
where
    I: IntoIterator<Item = (&'a str, &'a str)>,
{
    headers.into_iter().any(|(name, value)| {
        name.eq_ignore_ascii_case("x-amzn-waf-action")
            && (value.eq_ignore_ascii_case("challenge") || value.eq_ignore_ascii_case("captcha"))
    })
}

/// Detect which WAF challenge (if any) the response is emitting.
///
/// The function is cheap (string scans only) and never allocates more
/// than the response body.
///
/// # Arguments
/// * `html` — raw HTML body of the interstitial response.
/// * `headers` — iterable of `(name, value)` pairs. AWS WAF sets
///   `x-amzn-waf-action: challenge` in the interstitial response.
#[must_use]
pub fn detect_challenge<'a, I>(html: &str, headers: I) -> Option<ChallengeKind>
where
    I: IntoIterator<Item = (&'a str, &'a str)>,
{
    // 1. AWS WAF. The response header is the declaration; the page's
    // `gokuProps` are what a replay needs. A declared challenge whose page has
    // none (a script or XHR client gets the status and header only) is still a
    // challenge, just not one nab can replay.
    let declared = aws_challenge_declared(headers);
    if (declared || html.contains("awswaf.com"))
        && let Some(ctx) = aws::extract_goku_props(html)
    {
        return Some(ChallengeKind::AwsWaf(Box::new(ctx)));
    }
    if declared {
        return Some(ChallengeKind::AwsWafDeclared);
    }

    // 2. Cloudflare / Turnstile.
    if html.contains("challenges.cloudflare.com")
        || html.contains("cf-turnstile")
        || has_cloudflare_challenge_markup(html)
    {
        return Some(ChallengeKind::Cloudflare);
    }

    // 3. DataDome. A challenge page loads its script and iframe from
    // `captcha-delivery.com` (as a resource URL, not a mention in the text);
    // `.datadome.co` is the bot-protection tag.
    if has_resource_url(html, "captcha-delivery.com")
        || html.contains(".datadome.co")
        || html.contains("dd_cookie_test")
    {
        return Some(ChallengeKind::DataDome);
    }

    None
}

/// Markup only a Cloudflare challenge page carries, served from the page's own
/// origin or hosted. Read from markup roles, never from text on the page (a
/// support article may quote these names):
/// * a `<script src>` pointing at `/orchestrate/chl_page/`;
/// * an inline `<script>` that sets `_cf_chl_opt` or loads that path;
/// * an `id`, `name` or `class` value containing `cf-chl-`.
///
/// Cloudflare's passive `challenge-platform/scripts/jsd` script is on ordinary
/// pages and is not one.
fn has_cloudflare_challenge_markup(html: &str) -> bool {
    // An ordinary page has none of the names: skip the parse.
    if !(html.contains("_cf_chl_opt")
        || html.contains("/orchestrate/chl_page/")
        || html.contains("cf-chl-"))
    {
        return false;
    }
    let document = scraper::Html::parse_document(html);
    let (Ok(scripts), Ok(named)) = (
        scraper::Selector::parse("script"),
        scraper::Selector::parse("[id], [name], [class]"),
    ) else {
        return false;
    };
    let in_script = document.select(&scripts).any(|script| {
        if let Some(src) = script.value().attr("src") {
            src.contains("/orchestrate/chl_page/")
        } else {
            let code: String = script.text().collect();
            code.contains("_cf_chl_opt") || code.contains("/orchestrate/chl_page/")
        }
    });
    in_script
        || document.select(&named).any(|element| {
            ["id", "name", "class"]
                .into_iter()
                .filter_map(|attribute| element.value().attr(attribute))
                .any(|value| value.contains("cf-chl-"))
        })
}

/// Whether a `<script src>` or `<iframe src>` loads from `domain` or one of its
/// subdomains: judged on the parsed URL's host, not on the text of the page, so
/// a link, a quoted URL or a lookalike host does not count.
fn has_resource_url(html: &str, domain: &str) -> bool {
    if !html.contains(domain) {
        return false;
    }
    let document = scraper::Html::parse_document(html);
    let Ok(resources) = scraper::Selector::parse("script[src], iframe[src]") else {
        return false;
    };
    document.select(&resources).any(|element| {
        element
            .value()
            .attr("src")
            .and_then(url_host)
            .is_some_and(|host| host == domain || host.ends_with(&format!(".{domain}")))
    })
}

/// The lowercase host of an absolute or protocol-relative URL.
fn url_host(url: &str) -> Option<String> {
    let url = url.trim();
    let rest = url
        .strip_prefix("//")
        .or_else(|| url.split_once("://").map(|(_, rest)| rest))?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority.rsplit('@').next()?.split(':').next()?;
    (!host.is_empty()).then(|| host.to_ascii_lowercase())
}

/// Whether the page is a whole-page interstitial, not a real page that only
/// embeds a challenge widget or bot-protection tag (a Turnstile widget on a
/// login form, `DataDome`'s tag on a normal page).
#[must_use]
pub fn is_whole_page_interstitial(kind: &ChallengeKind, html: &str) -> bool {
    match kind {
        ChallengeKind::AwsWaf(_) | ChallengeKind::AwsWafDeclared => true,
        ChallengeKind::Cloudflare => has_cloudflare_challenge_markup(html),
        ChallengeKind::DataDome => has_resource_url(html, "captcha-delivery.com"),
    }
}

/// Minimal cookie produced by a successful challenge solve.
///
/// We emit this instead of `reqwest::cookie::Cookie` so the WAF module
/// stays HTTP-client-agnostic. Callers attach the cookie to whichever
/// jar they use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cookie {
    pub name: String,
    pub value: String,
    pub domain: String,
}

/// Solve a detected challenge in replay mode and return the resulting
/// cookie.
///
/// This variant is synchronous and does **not** perform any network
/// I/O. It is useful for unit tests and for callers who want to issue
/// the verify POST themselves (the [`SolvedChallenge`] payload is what
/// they need to POST).
///
/// # Errors
/// Returns [`WafError::Aws`] when the AWS replay solver cannot handle
/// the algorithm hash, or [`WafError::NotImplemented`] for vendors that
/// are detected but not solvable in this release.
pub fn solve_replay(kind: &ChallengeKind) -> Result<SolvedChallenge, WafError> {
    match kind {
        ChallengeKind::AwsWaf(ctx) => Ok(aws::solve_replay(ctx)?),
        ChallengeKind::AwsWafDeclared => Err(WafError::NotImplemented(
            "aws waf (the page has no replay properties)",
        )),
        ChallengeKind::Cloudflare => Err(WafError::NotImplemented("cloudflare")),
        ChallengeKind::DataDome => Err(WafError::NotImplemented("datadome")),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ChallengeKind, WafError, aws_challenge_declared, detect_challenge,
        is_whole_page_interstitial, solve_replay,
    };

    const AWS_FIXTURE: &str = r#"
        <html><head>
          <script src="https://abc123.awswaf.com/x/y/challenge.js"></script>
          <script>
            window.gokuProps = {
              "challenge": "deadbeef",
              "challengeType": "deadbeefcafebabe1234567890abcdef1234567890abcdefdeadbeefcafebabe"
            };
          </script>
        </head></html>
    "#;

    #[test]
    fn detects_aws_from_header() {
        let headers = [("x-amzn-waf-action", "challenge")];
        let kind = detect_challenge(AWS_FIXTURE, headers).expect("aws detected");
        assert!(matches!(kind, ChallengeKind::AwsWaf(_)));
    }

    #[test]
    fn detects_aws_from_body() {
        let kind = detect_challenge(AWS_FIXTURE, std::iter::empty::<(&str, &str)>())
            .expect("aws detected");
        assert!(matches!(kind, ChallengeKind::AwsWaf(_)));
    }

    #[test]
    fn detects_cloudflare_turnstile() {
        let html =
            r#"<script src="https://challenges.cloudflare.com/cdn-cgi/challenge/..."></script>"#;
        let kind = detect_challenge(html, std::iter::empty::<(&str, &str)>())
            .expect("cloudflare detected");
        assert!(matches!(kind, ChallengeKind::Cloudflare));
    }

    #[test]
    fn detects_datadome() {
        let html = r#"<script src="https://js.datadome.co/boot.js"></script>"#;
        let kind =
            detect_challenge(html, std::iter::empty::<(&str, &str)>()).expect("datadome detected");
        assert!(matches!(kind, ChallengeKind::DataDome));
    }

    #[test]
    fn detects_datadome_challenge_page_host() {
        // A real DataDome interstitial loads from captcha-delivery.com.
        let html = r#"<html><head><script src="https://ct.captcha-delivery.com/c.js"></script></head>
            <body><iframe src="https://geo.captcha-delivery.com/interstitial/?x=1"></iframe></body></html>"#;
        let kind =
            detect_challenge(html, std::iter::empty::<(&str, &str)>()).expect("datadome detected");
        assert!(matches!(kind, ChallengeKind::DataDome));
    }

    #[test]
    fn detects_a_same_origin_cloudflare_challenge() {
        let html = "<body><script>window._cf_chl_opt = {};</script>\
            <script src=\"/cdn-cgi/challenge-platform/h/g/orchestrate/chl_page/v1\"></script></body>";
        assert!(matches!(
            detect_challenge(html, std::iter::empty::<(&str, &str)>()),
            Some(ChallengeKind::Cloudflare)
        ));
    }

    #[test]
    fn cloudflare_passive_script_alone_is_not_a_challenge() {
        let html = "<body><p>Welcome</p>\
            <script src=\"/cdn-cgi/challenge-platform/scripts/jsd/main.js\"></script></body>";
        assert!(detect_challenge(html, std::iter::empty::<(&str, &str)>()).is_none());
    }

    #[test]
    fn mentioning_the_datadome_host_in_text_is_not_a_challenge() {
        let html = "<body><p>See captcha-delivery.com for details.</p></body>";
        assert!(detect_challenge(html, std::iter::empty::<(&str, &str)>()).is_none());
    }

    #[test]
    fn datadome_resource_may_have_spaces_around_the_equals_sign() {
        let html = "<head><script src = \"https://ct.captcha-delivery.com/c.js\"></script></head>";
        let kind = detect_challenge(html, std::iter::empty::<(&str, &str)>()).expect("detected");
        assert!(matches!(kind, ChallengeKind::DataDome));
        assert!(is_whole_page_interstitial(&kind, html));
    }

    #[test]
    fn datadome_iframe_and_protocol_relative_urls_count() {
        let html =
            "<body><iframe src='//geo.captcha-delivery.com/interstitial/?a=1'></iframe></body>";
        let kind = detect_challenge(html, std::iter::empty::<(&str, &str)>()).expect("detected");
        assert!(is_whole_page_interstitial(&kind, html));
    }

    #[test]
    fn a_link_to_the_datadome_host_is_not_a_challenge() {
        let html =
            "<body><p>Report it <a href=\"https://geo.captcha-delivery.com/x\">here</a></p></body>";
        assert!(detect_challenge(html, std::iter::empty::<(&str, &str)>()).is_none());
    }

    #[test]
    fn a_lookalike_host_is_not_the_datadome_host() {
        let html = "<script src=\"https://notcaptcha-delivery.com/c.js\"></script>\
            <script src=\"https://captcha-delivery.com.evil.test/c.js\"></script>";
        assert!(detect_challenge(html, std::iter::empty::<(&str, &str)>()).is_none());
    }

    #[test]
    fn cloudflare_markers_quoted_in_text_are_not_a_challenge() {
        // A support article that quotes the names a challenge page uses.
        let html = "<body><h1>Fixing a verification loop</h1><p>The page sets \
            <code>window._cf_chl_opt</code>, loads the orchestrate/chl_page script \
            <code>/cdn-cgi/challenge-platform/h/b/orchestrate/chl_page/v1</code> \
            and renders cf-chl- fields.</p>\
            <a href=\"/cdn-cgi/challenge-platform/h/b/orchestrate/chl_page/v1\">link</a></body>";
        assert!(detect_challenge(html, std::iter::empty::<(&str, &str)>()).is_none());
    }

    #[test]
    fn cloudflare_markers_in_markup_roles_are_detected() {
        for html in [
            // inline options object
            "<script>var x=1;window._cf_chl_opt = {cvId:'3'};</script>",
            // script src, with spaces around the equals sign
            "<script src = \"/cdn-cgi/challenge-platform/h/b/orchestrate/chl_page/v1\"></script>",
            // script added by an inline script
            "<script>const s=document.createElement('script');s.src=\"/cdn-cgi/challenge-platform/h/b/orchestrate/chl_page/v1?z=1\";document.head.append(s);</script>",
            // challenge form field
            "<form><input type=\"hidden\" name=\"cf-chl-bypass\" value=\"1\"></form>",
        ] {
            let kind = detect_challenge(html, std::iter::empty::<(&str, &str)>())
                .unwrap_or_else(|| panic!("not detected: {html}"));
            assert!(matches!(kind, ChallengeKind::Cloudflare), "{html}");
            assert!(is_whole_page_interstitial(&kind, html), "{html}");
        }
    }

    #[test]
    fn a_declared_aws_challenge_without_replay_properties_is_detected() {
        // The documented script/XHR case: status and header, no interstitial.
        for action in ["challenge", "captcha", "Challenge"] {
            let headers = [("x-amzn-waf-action", action)];
            assert_eq!(
                detect_challenge("", headers),
                Some(ChallengeKind::AwsWafDeclared),
                "{action}"
            );
            assert_eq!(
                detect_challenge("<html><body>Please wait.</body></html>", headers),
                Some(ChallengeKind::AwsWafDeclared),
                "{action}"
            );
        }
    }

    #[test]
    fn the_aws_header_name_is_case_insensitive() {
        assert!(aws_challenge_declared([("X-Amzn-WAF-Action", "challenge")]));
        assert!(aws_challenge_declared([
            ("content-type", "text/html"),
            ("x-amzn-waf-action", "captcha"),
        ]));
    }

    #[test]
    fn other_aws_actions_and_missing_headers_are_not_a_declared_challenge() {
        assert!(!aws_challenge_declared(std::iter::empty::<(&str, &str)>()));
        assert!(!aws_challenge_declared([("x-amzn-waf-action", "allow")]));
        assert!(!aws_challenge_declared([("x-amzn-waf-action", "block")]));
        assert!(!aws_challenge_declared([("x-other", "challenge")]));
        assert!(detect_challenge("", [("x-amzn-waf-action", "block")]).is_none());
        assert!(detect_challenge("<p>hi</p>", std::iter::empty::<(&str, &str)>()).is_none());
    }

    #[test]
    fn a_declared_challenge_with_replay_properties_keeps_the_replay_kind() {
        // WAF.3: a page with gokuProps is detected as before, header or not.
        let headers = [("x-amzn-waf-action", "challenge")];
        let kind = detect_challenge(AWS_FIXTURE, headers).expect("detected");
        assert!(matches!(kind, ChallengeKind::AwsWaf(_)));
    }

    #[test]
    fn replay_is_attempted_only_when_the_properties_parse() {
        let err = solve_replay(&ChallengeKind::AwsWafDeclared).unwrap_err();
        assert!(matches!(err, WafError::NotImplemented(_)), "{err}");
    }

    #[test]
    fn a_declared_aws_challenge_is_the_whole_response() {
        assert!(is_whole_page_interstitial(
            &ChallengeKind::AwsWafDeclared,
            ""
        ));
    }

    #[test]
    fn the_header_set_aws_documents_for_a_challenge_response_is_detected() {
        // The response contents AWS's developer guide lists for the Challenge
        // action (the status is the 202 of the guide): the action header and the
        // CORS headers that expose it. Taken from the guide, not a live capture.
        let documented = [
            ("x-amzn-waf-action", "challenge"),
            ("access-control-expose-headers", "x-amzn-waf-action"),
            ("access-control-allow-origin", "https://example.test"),
        ];
        assert!(aws_challenge_declared(documented));
        assert_eq!(
            detect_challenge("", documented),
            Some(ChallengeKind::AwsWafDeclared)
        );
        // A header that only exposes the action's name is not the declaration.
        assert!(!aws_challenge_declared([(
            "access-control-expose-headers",
            "x-amzn-waf-action"
        )]));
    }

    #[test]
    fn the_aws_declaration_wins_over_another_vendors_markers() {
        // The header is AWS's own word that this response is its challenge.
        let page = "<body><script src=\"https://challenges.cloudflare.com/turnstile/v0/api.js\">\
            </script></body>";
        assert_eq!(
            detect_challenge(page, [("x-amzn-waf-action", "captcha")]),
            Some(ChallengeKind::AwsWafDeclared)
        );
        assert!(matches!(
            detect_challenge(page, std::iter::empty::<(&str, &str)>()),
            Some(ChallengeKind::Cloudflare)
        ));
    }

    #[test]
    fn ignores_clean_html() {
        let html = "<html><body><h1>hi</h1></body></html>";
        assert!(detect_challenge(html, std::iter::empty::<(&str, &str)>()).is_none());
    }

    #[test]
    fn solve_replay_for_aws_returns_solution() {
        let kind = detect_challenge(AWS_FIXTURE, std::iter::empty::<(&str, &str)>())
            .expect("aws detected");
        let solved = solve_replay(&kind).expect("solver succeeds for mp_verify");
        assert_eq!(solved.algo, "mp_verify_network_bandwidth");
    }
}
