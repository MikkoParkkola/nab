// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Shared response classification for auth walls, browser challenges, thin
//! shells, and other fetch-time diagnostics.

use super::quality::QualityScore;

/// Auth-related response class.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthRequiredKind {
    LoginRequired,
    SessionExpired,
}

/// Bot / browser challenge response class.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowserChallengeKind {
    Cloudflare,
    Vercel,
    Turnstile,
    Captcha,
    LinkedInBotDetection,
    /// AWS WAF challenge — detected via `x-amzn-waf-action` header or
    /// an `*.awswaf.com` sub-resource reference in the body.
    AwsWaf,
}

/// High-level fetch-time response diagnosis.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResponseDiagnosticKind {
    AuthRequired(AuthRequiredKind),
    BrowserChallenge(BrowserChallengeKind),
    RateLimited,
}

/// Classified diagnostic for an HTTP response body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResponseDiagnostic {
    pub kind: ResponseDiagnosticKind,
    pub status: u16,
}

impl ResponseDiagnostic {
    /// Stable machine-readable code for structured output.
    #[must_use]
    pub fn code(self) -> &'static str {
        match self.kind {
            ResponseDiagnosticKind::AuthRequired(AuthRequiredKind::LoginRequired) => {
                "login_required"
            }
            ResponseDiagnosticKind::AuthRequired(AuthRequiredKind::SessionExpired) => {
                "session_expired"
            }
            ResponseDiagnosticKind::BrowserChallenge(BrowserChallengeKind::Cloudflare) => {
                "cloudflare_challenge"
            }
            ResponseDiagnosticKind::BrowserChallenge(BrowserChallengeKind::Vercel) => {
                "vercel_challenge"
            }
            ResponseDiagnosticKind::BrowserChallenge(BrowserChallengeKind::Turnstile) => {
                "turnstile_challenge"
            }
            ResponseDiagnosticKind::BrowserChallenge(BrowserChallengeKind::Captcha) => {
                "captcha_challenge"
            }
            ResponseDiagnosticKind::BrowserChallenge(
                BrowserChallengeKind::LinkedInBotDetection,
            ) => "linkedin_bot_detection",
            ResponseDiagnosticKind::BrowserChallenge(BrowserChallengeKind::AwsWaf) => {
                "aws_waf_challenge"
            }
            ResponseDiagnosticKind::RateLimited => "rate_limited",
        }
    }

    /// Human-readable summary for logs and diagnostics.
    #[must_use]
    pub fn summary(self) -> String {
        match self.kind {
            ResponseDiagnosticKind::AuthRequired(AuthRequiredKind::LoginRequired) => format!(
                "Login wall or authenticated content detected (HTTP {}).",
                self.status
            ),
            ResponseDiagnosticKind::AuthRequired(AuthRequiredKind::SessionExpired) => format!(
                "Session appears expired or timed out (HTTP {}).",
                self.status
            ),
            ResponseDiagnosticKind::BrowserChallenge(BrowserChallengeKind::Cloudflare) => {
                format!(
                    "Cloudflare browser challenge detected (HTTP {}).",
                    self.status
                )
            }
            ResponseDiagnosticKind::BrowserChallenge(BrowserChallengeKind::Vercel) => {
                "Vercel Security Checkpoint detected.".to_string()
            }
            ResponseDiagnosticKind::BrowserChallenge(BrowserChallengeKind::Turnstile) => {
                "Cloudflare Turnstile challenge detected.".to_string()
            }
            ResponseDiagnosticKind::BrowserChallenge(BrowserChallengeKind::Captcha) => {
                format!("CAPTCHA challenge detected (HTTP {}).", self.status)
            }
            ResponseDiagnosticKind::BrowserChallenge(
                BrowserChallengeKind::LinkedInBotDetection,
            ) => "LinkedIn bot detection (HTTP 999).".to_string(),
            ResponseDiagnosticKind::BrowserChallenge(BrowserChallengeKind::AwsWaf) => {
                format!("AWS WAF challenge detected (HTTP {}).", self.status)
            }
            ResponseDiagnosticKind::RateLimited => format!(
                "Rate limit or throttling response detected (HTTP {}).",
                self.status
            ),
        }
    }

    /// Suggested remediation phrased for both CLI and MCP callers.
    #[must_use]
    pub fn guidance(self) -> &'static str {
        match self.kind {
            ResponseDiagnosticKind::AuthRequired(AuthRequiredKind::LoginRequired) => {
                "Sign in in a browser first, then retry with the default browser cookies or a named authenticated session. If you explicitly disabled cookies, re-enable them."
            }
            ResponseDiagnosticKind::AuthRequired(AuthRequiredKind::SessionExpired) => {
                "Refresh the site in a browser to renew the session, then retry with the default browser cookies or a named authenticated session."
            }
            ResponseDiagnosticKind::BrowserChallenge(_) => {
                "Complete the browser challenge in a real browser first, then retry with the default browser cookies or a named session. Use an explicit browser override only if the default profile is not the authenticated one."
            }
            ResponseDiagnosticKind::RateLimited => {
                "Retry later, or use an authenticated browser/session path if the site rate-limits anonymous traffic."
            }
        }
    }

    /// Full user-facing diagnostic message.
    #[must_use]
    pub fn message(self) -> String {
        format!("{}\n{}", self.summary(), self.guidance())
    }
}

/// Shared response classes used by fetch diagnostics and MCP tracing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResponseClass {
    Unauthorized,
    LoginRequired,
    Forbidden,
    BotChallenge,
    RateLimited,
    ObfuscatedContent,
    ThinContent,
    /// A client-rendered page whose static HTML holds only a mount point and
    /// scripts: nothing readable until JavaScript runs.
    JsShell,
}

impl ResponseClass {
    /// Whether a live browser render can recover the page from this verdict.
    #[must_use]
    pub fn is_render_recoverable(self) -> bool {
        matches!(
            self,
            Self::BotChallenge
                | Self::LoginRequired
                | Self::ThinContent
                | Self::ObfuscatedContent
                | Self::JsShell
        )
    }

    /// Whether the verdict is final: a render does not change an
    /// authentication, permission or rate-limit answer.
    #[must_use]
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Unauthorized | Self::Forbidden | Self::RateLimited
        )
    }

    /// Stable machine-readable code for structured output.
    #[must_use]
    pub fn code(self) -> &'static str {
        match self {
            Self::Unauthorized => "unauthorized",
            Self::LoginRequired => "login_required",
            Self::Forbidden => "forbidden",
            Self::BotChallenge => "bot_challenge",
            Self::RateLimited => "rate_limited",
            Self::ObfuscatedContent => "obfuscated_content",
            Self::ThinContent => "thin_content",
            Self::JsShell => "js_shell",
        }
    }
}

/// One classified response signal with a confidence estimate.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ResponseSignal {
    pub class: ResponseClass,
    pub confidence: f32,
    pub reason: &'static str,
}

/// Multi-signal response classification result.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ResponseClassification {
    signals: Vec<ResponseSignal>,
}

impl ResponseClassification {
    fn push(&mut self, signal: ResponseSignal) {
        if !self.has_class(signal.class) {
            self.signals.push(signal);
        }
    }

    /// Highest-priority response signal.
    #[must_use]
    pub fn primary(&self) -> Option<&ResponseSignal> {
        self.signals.first()
    }

    /// Whether the classification contains the given signal class.
    #[must_use]
    pub fn has_class(&self, class: ResponseClass) -> bool {
        self.signals.iter().any(|signal| signal.class == class)
    }

    /// Whether a final verdict (401, 403, 429 shaped) is present. A render
    /// does not change those, so they are never overridden by a shell signal.
    #[must_use]
    pub fn has_terminal(&self) -> bool {
        self.signals.iter().any(|signal| signal.class.is_terminal())
    }

    /// Whether this classification asks for an automatic browser render: some
    /// signal is render-recoverable and no final verdict is present.
    #[must_use]
    pub fn wants_render(&self) -> bool {
        !self.has_terminal()
            && self
                .signals
                .iter()
                .any(|signal| signal.class.is_render_recoverable())
    }
}

/// Inputs used for shared response classification.
#[derive(Debug, Clone, Copy)]
pub struct ResponseAnalysis<'a> {
    pub status: u16,
    pub body: &'a str,
    pub content_type: Option<&'a str>,
    pub html_bytes: Option<usize>,
    pub markdown: Option<&'a str>,
    pub markdown_chars: Option<usize>,
    pub quality: Option<&'a QualityScore>,
}

/// Classify a raw HTTP response body into a higher-level auth/challenge signal.
#[must_use]
pub fn classify_http_response(status: u16, body: &str) -> Option<ResponseDiagnostic> {
    let body_lower = body.to_lowercase();
    classify_http_response_lower(status, &body_lower)
}

/// Classify a response using status/body plus optional HTML extraction signals.
#[must_use]
pub fn classify_response(analysis: ResponseAnalysis<'_>) -> ResponseClassification {
    let body_lower = analysis.body.to_lowercase();
    let mut classification = ResponseClassification::default();

    if analysis.status == 401 {
        classification.push(ResponseSignal {
            class: ResponseClass::Unauthorized,
            confidence: 0.97,
            reason: "http 401 unauthorized response",
        });
    } else if let Some(diagnostic) = classify_http_response_lower(analysis.status, &body_lower) {
        classification.push(map_diagnostic_signal(diagnostic));
    } else if matches!(analysis.status, 403 | 999) && looks_like_forbidden(&body_lower) {
        classification.push(ResponseSignal {
            class: ResponseClass::Forbidden,
            confidence: if analysis.status == 999 { 0.96 } else { 0.85 },
            reason: if analysis.status == 999 {
                "nonstandard anti-automation block status detected"
            } else {
                "forbidden or access-denied markers detected"
            },
        });
    }

    // A bare 403 or 429 is a final answer whatever its body looks like: an
    // error page that happens to resemble a shell is not worth a render. A
    // positively identified browser challenge keeps its own class.
    if matches!(analysis.status, 403 | 429)
        && !classification.has_class(ResponseClass::BotChallenge)
        && !classification.has_terminal()
    {
        let (class, reason) = if analysis.status == 403 {
            (ResponseClass::Forbidden, "bare 403 status")
        } else {
            (ResponseClass::RateLimited, "bare 429 status")
        };
        classification.push(ResponseSignal {
            class,
            confidence: 0.7,
            reason,
        });
    }

    if analysis
        .markdown
        .is_some_and(|markdown| super::html::is_empty_client_spa_shell(analysis.body, markdown))
    {
        classification.push(ResponseSignal {
            class: ResponseClass::ThinContent,
            confidence: 0.95,
            reason: "client-rendered SPA shell with no extractable article body",
        });
    }

    if let (Some(html_bytes), Some(markdown_chars)) = (analysis.html_bytes, analysis.markdown_chars)
        && classify_thin_content(
            analysis.content_type,
            html_bytes,
            markdown_chars,
            analysis.quality,
        )
        .is_some()
    {
        let confidence = analysis.quality.map_or(0.78_f32, |quality| {
            if quality.confidence < 0.5 {
                0.9_f32
            } else {
                0.8_f32
            }
        });
        classification.push(ResponseSignal {
            class: ResponseClass::ThinContent,
            confidence,
            reason: "markdown output is disproportionately small relative to the HTML body",
        });
    }

    if let Some(markdown) = analysis.markdown
        && classify_obfuscated_content(analysis.content_type, markdown).is_some()
    {
        classification.push(ResponseSignal {
            class: ResponseClass::ObfuscatedContent,
            confidence: 0.95,
            reason: "extracted content is dominated by a long encoded or obfuscated blob",
        });
    }

    if analysis
        .content_type
        .is_some_and(|value| value.contains("html"))
        && let Some(markdown) = analysis.markdown
        && super::html::looks_like_js_shell(analysis.body, markdown)
    {
        classification.push(ResponseSignal {
            class: ResponseClass::JsShell,
            confidence: 0.85,
            reason: "client-rendered page: external scripts with little readable content",
        });
    }

    classification
}

/// Thin-content diagnostic payload used by CLI / MCP fetch diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThinContentDiagnostic {
    pub html_bytes: usize,
    pub markdown_chars: usize,
    pub low_confidence: bool,
}

/// Shared thin-content classifier using the same narrow thresholds as HTML
/// extraction plus an optional low-confidence signal.
#[must_use]
pub fn classify_thin_content(
    content_type: Option<&str>,
    html_bytes: usize,
    markdown_chars: usize,
    quality: Option<&QualityScore>,
) -> Option<ThinContentDiagnostic> {
    let is_html = content_type.is_some_and(|value| value.contains("html"));
    if !is_html {
        return None;
    }

    if is_thin_content(html_bytes, markdown_chars) {
        return Some(ThinContentDiagnostic {
            html_bytes,
            markdown_chars,
            low_confidence: quality.is_some_and(|score| score.confidence < 0.5),
        });
    }

    if html_bytes >= 5_000
        && markdown_chars < 800
        && quality.is_some_and(|score| score.confidence < 0.35)
    {
        return Some(ThinContentDiagnostic {
            html_bytes,
            markdown_chars,
            low_confidence: true,
        });
    }

    None
}

/// Obfuscated-content diagnostic payload used by CLI / MCP fetch diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ObfuscatedContentDiagnostic {
    pub dominant_blob_chars: usize,
    pub non_whitespace_chars: usize,
    pub readable_word_count: usize,
}

/// Detect HTML extractions that are dominated by a long encoded/blob-like token
/// rather than readable text. This catches paywall/protected pages that return a
/// large opaque payload instead of article content.
#[must_use]
pub fn classify_obfuscated_content(
    content_type: Option<&str>,
    markdown: &str,
) -> Option<ObfuscatedContentDiagnostic> {
    let is_html = content_type.is_some_and(|value| value.contains("html"));
    if !is_html {
        return None;
    }

    let non_whitespace_chars = markdown.chars().filter(|c| !c.is_whitespace()).count();
    if non_whitespace_chars < 2_048 {
        return None;
    }

    let readable_word_count = markdown
        .split_whitespace()
        .filter(|token| looks_like_readable_word(token))
        .take(32)
        .count();
    if readable_word_count >= 24 {
        return None;
    }

    let dominant_blob_chars = markdown
        .split_whitespace()
        .filter_map(base64ish_blob_token_len)
        .max()
        .unwrap_or(0);
    let dominant_ratio = (dominant_blob_chars * 100) / non_whitespace_chars.max(1);

    if dominant_blob_chars >= 2_048 || (dominant_blob_chars >= 1_024 && dominant_ratio >= 60) {
        return Some(ObfuscatedContentDiagnostic {
            dominant_blob_chars,
            non_whitespace_chars,
            readable_word_count,
        });
    }

    None
}

fn classify_http_response_lower(status: u16, body_lower: &str) -> Option<ResponseDiagnostic> {
    if status == 999 {
        return Some(ResponseDiagnostic {
            kind: ResponseDiagnosticKind::BrowserChallenge(
                BrowserChallengeKind::LinkedInBotDetection,
            ),
            status,
        });
    }

    if looks_like_aws_waf(status, body_lower) {
        return Some(ResponseDiagnostic {
            kind: ResponseDiagnosticKind::BrowserChallenge(BrowserChallengeKind::AwsWaf),
            status,
        });
    }

    // A 429 that says it is a rate limit is one, whatever widget markup its
    // page also carries; a Vercel checkpoint is a challenge and is judged below.
    if status == 429
        && looks_like_rate_limit(body_lower)
        && !looks_like_vercel_checkpoint(body_lower)
    {
        return Some(ResponseDiagnostic {
            kind: ResponseDiagnosticKind::RateLimited,
            status,
        });
    }

    if looks_like_turnstile(status, body_lower) {
        return Some(ResponseDiagnostic {
            kind: ResponseDiagnosticKind::BrowserChallenge(BrowserChallengeKind::Turnstile),
            status,
        });
    }

    if status == 429 && looks_like_vercel_checkpoint(body_lower) {
        return Some(ResponseDiagnostic {
            kind: ResponseDiagnosticKind::BrowserChallenge(BrowserChallengeKind::Vercel),
            status,
        });
    }

    if matches!(status, 403 | 503) && looks_like_cloudflare_challenge(body_lower) {
        return Some(ResponseDiagnostic {
            kind: ResponseDiagnosticKind::BrowserChallenge(BrowserChallengeKind::Cloudflare),
            status,
        });
    }

    if matches!(status, 403 | 429 | 503) && looks_like_captcha_interstitial(body_lower) {
        return Some(ResponseDiagnostic {
            kind: ResponseDiagnosticKind::BrowserChallenge(BrowserChallengeKind::Captcha),
            status,
        });
    }

    if matches!(status, 419 | 440) || looks_like_session_expired(body_lower) {
        return Some(ResponseDiagnostic {
            kind: ResponseDiagnosticKind::AuthRequired(AuthRequiredKind::SessionExpired),
            status,
        });
    }

    if (status == 403
        && (looks_like_login_wall(body_lower) || looks_like_password_gate(body_lower)))
        || looks_like_login_page(body_lower)
    {
        return Some(ResponseDiagnostic {
            kind: ResponseDiagnosticKind::AuthRequired(AuthRequiredKind::LoginRequired),
            status,
        });
    }

    None
}

fn map_diagnostic_signal(diagnostic: ResponseDiagnostic) -> ResponseSignal {
    match diagnostic.kind {
        ResponseDiagnosticKind::AuthRequired(AuthRequiredKind::LoginRequired) => ResponseSignal {
            class: ResponseClass::LoginRequired,
            confidence: if diagnostic.status == 200 { 0.83 } else { 0.95 },
            reason: "login-wall markers and password-gate signals detected",
        },
        ResponseDiagnosticKind::AuthRequired(AuthRequiredKind::SessionExpired) => ResponseSignal {
            class: ResponseClass::Unauthorized,
            confidence: 0.94,
            reason: "session-expired markers detected",
        },
        ResponseDiagnosticKind::BrowserChallenge(_) => ResponseSignal {
            class: ResponseClass::BotChallenge,
            confidence: 0.97,
            reason: "browser-challenge or CAPTCHA markers detected",
        },
        ResponseDiagnosticKind::RateLimited => ResponseSignal {
            class: ResponseClass::RateLimited,
            confidence: 0.91,
            reason: "rate-limit markers detected",
        },
    }
}

fn looks_like_aws_waf(status: u16, body_lower: &str) -> bool {
    // AWS returns HTTP 202 for challenge interstitials and 403 for hard blocks.
    // The body always references `.awswaf.com` either as a script src or as
    // a `window.gokuProps` blob.
    // Sites also preload the passive integration script (`*.awswaf.com`,
    // `challenge.js`) on ordinary 200 pages, so at 200 only the interstitial's
    // own parameters blob counts (MIK-11552).
    match status {
        202 | 403 => contains_any(
            body_lower,
            &[".awswaf.com", "window.gokuprops", "awswafintegration"],
        ),
        200 => body_lower.contains("window.gokuprops"),
        _ => false,
    }
}

fn looks_like_vercel_checkpoint(body_lower: &str) -> bool {
    contains_any(
        body_lower,
        &[
            "vercel security checkpoint",
            "we're verifying your browser",
            "we are verifying your browser",
        ],
    )
}

fn looks_like_cloudflare_challenge(body_lower: &str) -> bool {
    contains_any(
        body_lower,
        &[
            "cf-browser-verification",
            "cf-chl-",
            "cf-challenge",
            // Cloudflare "managed challenge" interstitials center on this DOM
            // hook plus the "enable javascript and cookies" copy rather than the
            // legacy `cf-browser-verification` / "just a moment" markup. Issue
            // #117: a Brave profile with no clearance cookie hit exactly this
            // page, so the auto-fallback must recognise it.
            "challenge-error-text",
            "enable javascript and cookies to continue",
            "checking your browser before accessing",
            "just a moment...",
            "cloudflare ray id",
        ],
    )
}

// On 403/503 any `challenge-platform` reference counts as a challenge; on
// other statuses passive `/scripts/` challenge-platform injections (which
// appear on normal pages) are suppressed, so only active paths, the widget
// class or turnstile.js count.
fn looks_like_turnstile(status: u16, body_lower: &str) -> bool {
    if matches!(status, 403 | 503) && body_lower.contains("challenge-platform") {
        return true;
    }
    if contains_any(body_lower, &["cf-turnstile", "turnstile.js"]) {
        return true;
    }
    body_lower.split("challenge-platform").skip(1).any(|rest| {
        let token = rest
            .split(|c: char| {
                c == '\''
                    || c == '"'
                    || c == '<'
                    || c == '>'
                    || c == ')'
                    || c == ';'
                    || c.is_whitespace()
            })
            .next()
            .unwrap_or_default();
        !token.contains("/scripts/")
    })
}

fn looks_like_captcha(body_lower: &str) -> bool {
    contains_any(
        body_lower,
        &["g-recaptcha", "grecaptcha", "h-captcha", "hcaptcha"],
    ) || (body_lower.contains("captcha") && body_lower.contains("<img"))
}

fn looks_like_captcha_interstitial(body_lower: &str) -> bool {
    looks_like_captcha(body_lower)
        && contains_any(
            body_lower,
            &[
                "verify you are human",
                "are you human",
                "security check",
                "browser verification",
                "checking your browser",
                "please enable javascript and cookies to continue",
            ],
        )
}

fn looks_like_rate_limit(body_lower: &str) -> bool {
    contains_any(
        body_lower,
        &[
            "too many requests",
            "rate limit",
            "rate-limit",
            "throttled",
            "request limit reached",
        ],
    )
}

fn looks_like_forbidden(body_lower: &str) -> bool {
    contains_any(
        body_lower,
        &[
            "access denied",
            "forbidden",
            "permission denied",
            "not authorized",
            "not authorised",
        ],
    )
}

fn looks_like_session_expired(body_lower: &str) -> bool {
    contains_any(
        body_lower,
        &[
            "session expired",
            "your session has expired",
            "session timed out",
            "please sign in again",
            "please log in again",
        ],
    )
}

fn looks_like_login_wall(body_lower: &str) -> bool {
    contains_any(
        body_lower,
        &[
            "login required",
            "log in to continue",
            "sign in to continue",
            "authentication required",
            "please authenticate",
            "continue with google",
            "continue with email",
            "sign in with",
        ],
    )
}

/// A login page needs a login-wall phrase in visible text and a real
/// `input[type=password]`. Script, style and template text is ignored: bundles
/// embed dialog strings such as "Sign in with" and "Forgot Password" on
/// ordinary content pages (MIK-11318).
fn looks_like_login_page(body_lower: &str) -> bool {
    use scraper::{Html, Selector};
    // Cheap pre-check on the raw body before paying for a parse; the phrase
    // itself is judged on visible text, where inline markup cannot split it.
    if !body_lower.contains("password") || !body_lower.contains("<input") {
        return false;
    }
    let document = Html::parse_document(body_lower);
    let inert = |node: ego_tree::NodeRef<'_, scraper::Node>| {
        node.ancestors().any(|a| {
            a.value()
                .as_element()
                .is_some_and(|el| matches!(el.name(), "script" | "style" | "template"))
        })
    };
    let password_input = Selector::parse("input[type=password]").expect("static password selector");
    if !document.select(&password_input).any(|input| !inert(*input)) {
        return false;
    }
    let visible = document
        .tree
        .nodes()
        .filter(|node| !inert(*node))
        .filter_map(|node| node.value().as_text().map(|text| &**text))
        .collect::<Vec<_>>()
        .join(" ");
    // Inline markup splits phrases across text nodes; collapse the gaps.
    let visible = visible.split_whitespace().collect::<Vec<_>>().join(" ");
    looks_like_login_wall(&visible)
}

fn looks_like_password_gate(body_lower: &str) -> bool {
    contains_any(
        body_lower,
        &[
            "type=\"password\"",
            "autocomplete=\"current-password\"",
            "name=\"password\"",
            "id=\"password\"",
            "enter your password",
            "forgot password",
        ],
    )
}

fn contains_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| haystack.contains(needle))
}

fn looks_like_readable_word(token: &str) -> bool {
    let len = token.chars().count();
    if !(4..=24).contains(&len) {
        return false;
    }

    let alpha_count = token.chars().filter(char::is_ascii_alphabetic).count();
    alpha_count * 100 / len >= 80
}

fn base64ish_blob_token_len(token: &str) -> Option<usize> {
    let len = token.len();
    if len < 768 {
        return None;
    }

    let allowed_count = token
        .bytes()
        .filter(|byte| {
            byte.is_ascii_alphanumeric() || matches!(*byte, b'+' | b'/' | b'=' | b'_' | b'-')
        })
        .count();
    if allowed_count * 100 / len < 98 {
        return None;
    }

    let digit_count = token.bytes().filter(u8::is_ascii_digit).count();
    let alpha_count = token.bytes().filter(u8::is_ascii_alphabetic).count();
    if digit_count == 0 || alpha_count == 0 {
        return None;
    }

    Some(len)
}

fn is_thin_content(html_len: usize, markdown_len: usize) -> bool {
    const MIN_HTML_LEN: usize = 5_000;
    const MIN_MARKDOWN_LEN: usize = 800;
    const THIN_RATIO_PERCENT: usize = 2;

    if html_len < MIN_HTML_LEN || markdown_len >= MIN_MARKDOWN_LEN {
        return false;
    }

    let ratio_percent = (markdown_len * 100) / html_len.max(1);
    ratio_percent < THIN_RATIO_PERCENT
}

#[cfg(test)]
mod tests {
    use super::{
        AuthRequiredKind, BrowserChallengeKind, ResponseAnalysis, ResponseClass,
        ResponseClassification, ResponseDiagnosticKind, classify_http_response,
        classify_obfuscated_content, classify_response,
    };

    #[test]
    fn classify_http_response_detects_vercel_checkpoint() {
        let body = "<html><body>Vercel Security Checkpoint</body></html>";
        let diagnostic = classify_http_response(429, body).expect("vercel classification");
        assert_eq!(
            diagnostic.kind,
            ResponseDiagnosticKind::BrowserChallenge(BrowserChallengeKind::Vercel)
        );
        assert_eq!(diagnostic.code(), "vercel_challenge");
    }

    #[test]
    fn classify_http_response_detects_cloudflare_challenge() {
        let body = "<div id='cf-browser-verification'>Please wait...</div>";
        let diagnostic = classify_http_response(403, body).expect("cloudflare classification");
        assert_eq!(
            diagnostic.kind,
            ResponseDiagnosticKind::BrowserChallenge(BrowserChallengeKind::Cloudflare)
        );
    }

    /// Issue #117 — the repro Medium URL returns a Cloudflare *managed
    /// challenge* whose body carries `challenge-error-text` and the "enable
    /// javascript and cookies" copy rather than the legacy
    /// `cf-browser-verification` markup. The `--cookies auto` fallback hinges on
    /// this 403 being classified as a `BrowserChallenge`, so lock the
    /// real-world marker text into the regression suite.
    #[test]
    fn classify_http_response_detects_cloudflare_managed_challenge_from_issue_117() {
        let body = "<!DOCTYPE html><html><head><title>Just a moment...</title></head>\
             <body><div id=\"challenge-error-text\">\
             Enable JavaScript and cookies to continue</div></body></html>";
        let diagnostic =
            classify_http_response(403, body).expect("managed-challenge classification");
        assert_eq!(
            diagnostic.kind,
            ResponseDiagnosticKind::BrowserChallenge(BrowserChallengeKind::Cloudflare)
        );
    }

    /// The same marker text, stripped of `Just a moment`, still classifies —
    /// proving the fix does not lean on the legacy title string.
    #[test]
    fn classify_http_response_detects_challenge_error_text_without_legacy_markers() {
        let body = "<html><body><div id=\"challenge-error-text\">\
             Enable JavaScript and cookies to continue</div></body></html>";
        let diagnostic =
            classify_http_response(403, body).expect("challenge-error-text classification");
        assert_eq!(
            diagnostic.kind,
            ResponseDiagnosticKind::BrowserChallenge(BrowserChallengeKind::Cloudflare)
        );
    }

    #[test]
    fn classify_http_response_detects_turnstile_challenge_on_200() {
        let body = "<div class='cf-turnstile'></div><script src='turnstile.js'></script>";
        let diagnostic = classify_http_response(200, body).expect("turnstile classification");
        assert_eq!(
            diagnostic.kind,
            ResponseDiagnosticKind::BrowserChallenge(BrowserChallengeKind::Turnstile)
        );
    }

    #[test]
    fn classify_http_response_detects_login_wall_with_password_form() {
        let body = r#"
            <html><body>
              <h1>Sign in to continue</h1>
              <form><input type="password" name="password"></form>
            </body></html>
        "#;
        let diagnostic = classify_http_response(200, body).expect("login wall classification");
        assert_eq!(
            diagnostic.kind,
            ResponseDiagnosticKind::AuthRequired(AuthRequiredKind::LoginRequired)
        );
        assert_eq!(diagnostic.code(), "login_required");
    }

    #[test]
    fn classify_http_response_detects_session_expired() {
        let body = "<html><body>Your session has expired. Please sign in again.</body></html>";
        let diagnostic = classify_http_response(200, body).expect("session expired classification");
        assert_eq!(
            diagnostic.kind,
            ResponseDiagnosticKind::AuthRequired(AuthRequiredKind::SessionExpired)
        );
    }

    #[test]
    fn classify_http_response_detects_rate_limit() {
        let body = "Too many requests. Rate limit reached.";
        let diagnostic = classify_http_response(429, body).expect("rate limit classification");
        assert_eq!(diagnostic.kind, ResponseDiagnosticKind::RateLimited);
    }

    #[test]
    fn classify_http_response_ignores_normal_html() {
        let body = "<html><body><article><h1>Hello</h1><p>World</p></article></body></html>";
        assert!(
            classify_http_response(200, body).is_none(),
            "expected no diagnostic for regular article HTML"
        );
    }

    #[test]
    fn classify_response_marks_thin_html_content() {
        let classification = classify_response(ResponseAnalysis {
            status: 200,
            body: "<html></html>",
            content_type: Some("text/html"),
            html_bytes: Some(20_000),
            markdown: Some("short"),
            markdown_chars: Some(120),
            quality: None,
        });
        assert!(classification.has_class(ResponseClass::ThinContent));
    }

    #[test]
    fn classify_response_marks_angular_app_root_shell() {
        let html = include_str!("../../tests/fixtures/angular-scania-shell.html");
        let classification = classify_response(ResponseAnalysis {
            status: 200,
            body: html,
            content_type: Some("text/html"),
            html_bytes: Some(html.len()),
            markdown: Some("Scania Developer Portal"),
            markdown_chars: Some(22),
            quality: None,
        });
        assert!(classification.has_class(ResponseClass::ThinContent));
    }

    #[test]
    fn classify_response_maps_session_expired_to_unauthorized() {
        let classification = classify_response(ResponseAnalysis {
            status: 200,
            body: "<html><body>Your session has expired. Please sign in again.</body></html>",
            content_type: Some("text/html"),
            html_bytes: None,
            markdown: None,
            markdown_chars: None,
            quality: None,
        });
        assert_eq!(
            classification.primary().map(|signal| signal.class),
            Some(ResponseClass::Unauthorized)
        );
    }

    #[test]
    fn classify_response_maps_http_401_to_unauthorized() {
        let classification = classify_response(ResponseAnalysis {
            status: 401,
            body: "<html><body>Unauthorized</body></html>",
            content_type: Some("text/html"),
            html_bytes: None,
            markdown: None,
            markdown_chars: None,
            quality: None,
        });
        assert_eq!(
            classification.primary().map(|signal| signal.class),
            Some(ResponseClass::Unauthorized)
        );
    }

    #[test]
    fn classify_response_detects_obfuscated_content_blob() {
        let blob = format!("Title: Protected article\n\n{}", "AbC123+/".repeat(700));
        let classification = classify_response(ResponseAnalysis {
            status: 200,
            body: "<html><body><script>protected payload</script></body></html>",
            content_type: Some("text/html"),
            html_bytes: Some(40_000),
            markdown: Some(&blob),
            markdown_chars: Some(blob.len()),
            quality: None,
        });
        assert_eq!(
            classification.primary().map(|signal| signal.class),
            Some(ResponseClass::ObfuscatedContent)
        );
        assert!(
            classify_obfuscated_content(Some("text/html"), &blob).is_some(),
            "expected blob classification for encoded markdown"
        );
    }

    #[test]
    fn classify_obfuscated_content_ignores_readable_article_with_one_blob() {
        let article = [
            "This article explains a benchmark result in normal prose.",
            "It includes enough readable words to look like a real article body.",
            "A single pasted token should not dominate the classification.",
            &"AbC123+/".repeat(180),
        ]
        .join(" ");
        assert!(
            classify_obfuscated_content(Some("text/html"), &article).is_none(),
            "expected readable article to avoid obfuscated classification"
        );
    }

    #[test]
    fn classify_http_response_detects_aws_waf_challenge() {
        let body = r#"<script src="https://abc.awswaf.com/xyz/challenge.js"></script>"#;
        let diagnostic = classify_http_response(202, body).expect("aws waf classification");
        assert_eq!(
            diagnostic.kind,
            ResponseDiagnosticKind::BrowserChallenge(BrowserChallengeKind::AwsWaf)
        );
        assert_eq!(diagnostic.code(), "aws_waf_challenge");
    }

    #[test]
    fn classify_http_response_avoids_login_page_recaptcha_false_positive() {
        let body = r#"
            <html><body>
              <h1>Sign in to continue</h1>
              <form><input type="password" name="password"></form>
              <div class="g-recaptcha"></div>
            </body></html>
        "#;
        let diagnostic = classify_http_response(200, body).expect("login wall classification");
        assert_eq!(
            diagnostic.kind,
            ResponseDiagnosticKind::AuthRequired(AuthRequiredKind::LoginRequired)
        );
    }

    // Trimmed pattern from the DR TV front page (MIK-11318): login-dialog strings
    // live only in the script bundle; the page itself is readable content.
    #[test]
    fn classify_http_response_ignores_login_phrases_inside_scripts_on_200() {
        let paragraph = "Programme description with plenty of readable words. ".repeat(60);
        let body = format!(
            r#"<html><body><main><p>{paragraph}</p></main>
            <script>var t={{a:"Sign in with",b:"Forgot Password"}};</script></body></html>"#
        );
        assert!(
            classify_http_response(200, &body).is_none(),
            "script-only login strings must not classify a content page as login"
        );
    }

    #[test]
    fn classify_http_response_login_phrase_in_style_or_template_is_ignored_on_200() {
        let body = r#"<html><head><style>.x::after{content:"Sign in with"}</style></head>
            <body><template><p>Sign in with Google</p></template>
            <form><input type='PASSWORD'></form><p>Welcome back</p></body></html>"#;
        assert!(classify_http_response(200, body).is_none());
    }

    #[test]
    fn classify_http_response_login_form_after_script_block_is_detected_on_200() {
        let body = r"<html><body><script>var a = 1;</script >
            <h1>Sign in to continue</h1>
            <form><input class=pw type=password></form></body></html>";
        let diagnostic = classify_http_response(200, body).expect("login wall classification");
        assert_eq!(diagnostic.code(), "login_required");
    }

    #[test]
    fn classify_http_response_password_input_in_template_does_not_count_on_200() {
        let body = r"<html><body><h1>Sign in to continue</h1>
            <template><input type=password></template></body></html>";
        assert!(classify_http_response(200, body).is_none());
    }

    #[test]
    fn classify_http_response_phrase_split_across_inline_elements_is_detected_on_200() {
        let body = r"<html><body><h1>Sign <b>in</b>  to <i>continue</i></h1>
            <form><input type='PASSWORD'></form></body></html>";
        let diagnostic = classify_http_response(200, body).expect("login wall classification");
        assert_eq!(diagnostic.code(), "login_required");
    }

    #[test]
    fn classify_http_response_login_phrases_need_password_input_on_200() {
        let body = "<html><body><p>Sign in with Google</p><a href=\"/reset\">Forgot Password</a></body></html>";
        assert!(
            classify_http_response(200, body).is_none(),
            "phrases without a password input are not a login page"
        );
    }

    // Trimmed from a saved HTTP 200 medium.muz.li article (MIK-8673); full third-party page deliberately not committed.
    const MEDIUM_STYLE_200_WITH_PRECURSOR: &str = r#"<html><head><title>Product design with AI: Building It Was Never the Hard Part | by Yudit Lynn Lee | Muzli</title><script>window.__CF$cv$params={r:'a4ea03e8bf266e50',t:'MTc5MjY4Nzk3NQ=='};(function(){if(!document.body)return;var s=document.createElement('script');s.src='/cdn-cgi/challenge-platform/scripts/precursor/main.js';document.head.appendChild(s);})();</script></head><body><article><label><p>Remember me for faster sign in</p></label><div id="g-recaptcha"></div><p class="pw-post-body-paragraph">I have been having a lot of fun building my own applications using AI lately. An iOS app, a few small web apps that run locally, a few half-finished things, mostly so I can learn a new way of working.</p><p class="pw-post-body-paragraph">And honestly, it is exciting. Building an application is so easy now, and adding features is even easier, especially for someone like me who doesn't come from a development background.</p><p class="pw-post-body-paragraph">One of them is a small design inspiration library I made for myself, somewhere to keep design references and design systems together. I built it the way I build most things now: ideate the feature with AI, then build it.</p><p class="pw-post-body-paragraph">But I realised the more I added, the more the usability quietly slipped. It kept gaining features, but they started to feel bolted onto each other.</p></article></body></html>"#;

    #[test]
    fn classify_http_response_ignores_passive_challenge_platform_precursor_on_200() {
        assert!(
            classify_http_response(200, MEDIUM_STYLE_200_WITH_PRECURSOR).is_none(),
            "expected no diagnostic for HTTP 200 article with passive precursor script"
        );
    }

    #[test]
    fn classify_http_response_ignores_passive_jsd_script_variants_on_200() {
        for body in [
            "<p>article</p><script src='/cdn-cgi/challenge-platform/scripts/jsd/main.js'></script>",
            "<p>article</p><script src=\"/cdn-cgi/challenge-platform/h/b/scripts/jsd/1a2b3c4d/main.js\"></script>",
        ] {
            assert!(
                classify_http_response(200, body).is_none(),
                "expected no diagnostic for passive jsd script: {body}"
            );
        }
    }

    #[test]
    fn classify_http_response_still_detects_turnstile_widget_with_precursor_on_200() {
        let body = format!(
            "{MEDIUM_STYLE_200_WITH_PRECURSOR}<div class=\"cf-turnstile\" data-sitekey=\"0x4AAAA\"></div>"
        );
        let diagnostic = classify_http_response(200, &body).expect("turnstile classification");
        assert_eq!(
            diagnostic.kind,
            ResponseDiagnosticKind::BrowserChallenge(BrowserChallengeKind::Turnstile)
        );
    }

    #[test]
    fn classify_http_response_detects_active_challenge_platform_orchestrate_path() {
        for status in [200, 403, 503] {
            let body = "<html><body><script>(function(){window._cf_chl_opt={cType:'managed'};var a=document.createElement('script');a.src='/cdn-cgi/challenge-platform/h/b/orchestrate/chl_page/v1?ray=8f00';document.head.appendChild(a);}());</script></body></html>";
            let diagnostic =
                classify_http_response(status, body).expect("turnstile classification");
            assert_eq!(
                diagnostic.kind,
                ResponseDiagnosticKind::BrowserChallenge(BrowserChallengeKind::Turnstile)
            );
        }
    }

    #[test]
    fn classify_http_response_keeps_challenge_platform_on_403_503() {
        for status in [403, 503] {
            let body = "<html><body><script src='/cdn-cgi/challenge-platform/scripts/jsd/main.js'></script></body></html>";
            let diagnostic =
                classify_http_response(status, body).expect("turnstile classification");
            assert_eq!(
                diagnostic.kind,
                ResponseDiagnosticKind::BrowserChallenge(BrowserChallengeKind::Turnstile)
            );
        }
    }

    // ---- MIK-6331: render escalation by response class.

    fn classify_page(status: u16, html: &str, markdown: &str) -> ResponseClassification {
        classify_response(ResponseAnalysis {
            status,
            body: html,
            content_type: Some("text/html"),
            html_bytes: Some(html.len()),
            markdown: Some(markdown),
            markdown_chars: Some(markdown.len()),
            quality: None,
        })
    }

    #[test]
    fn auto_render_escalation_predicate() {
        use ResponseClass::{
            BotChallenge, Forbidden, JsShell, LoginRequired, ObfuscatedContent, RateLimited,
            ThinContent, Unauthorized,
        };
        for class in [
            BotChallenge,
            LoginRequired,
            ThinContent,
            ObfuscatedContent,
            JsShell,
        ] {
            assert!(class.is_render_recoverable(), "{class:?} must escalate");
        }
        for class in [Unauthorized, Forbidden, RateLimited] {
            assert!(
                !class.is_render_recoverable(),
                "{class:?} must not escalate"
            );
            assert!(class.is_terminal(), "{class:?} is a final verdict");
        }
        assert!(!ResponseClassification::default().wants_render());
    }

    #[test]
    fn js_shell_is_classified_for_the_epochal_and_modaic_shapes() {
        use crate::content::js_shell_fixtures::{epochal_shell, modaic_shell};
        let epochal = epochal_shell();
        assert_eq!(epochal.len(), 2559, "the fixture is the 2,559-byte repro");
        let found = classify_page(200, &epochal, "# Introducing Epochal");
        assert!(found.has_class(ResponseClass::JsShell), "{found:?}");
        assert!(found.wants_render());
        let modaic = classify_page(200, &modaic_shell(), "");
        assert!(modaic.has_class(ResponseClass::JsShell), "{modaic:?}");
        assert!(modaic.wants_render());
    }

    #[test]
    fn pages_that_are_not_shells_stay_unclassified() {
        use crate::content::js_shell_fixtures::{
            populated_mount, static_page_with_module_script, tiny_static_page,
        };
        for (name, (html, markdown)) in [
            (
                "static page with a module script",
                static_page_with_module_script(),
            ),
            ("populated mount element", populated_mount()),
            ("tiny static page", tiny_static_page()),
        ] {
            let found = classify_page(200, &html, &markdown);
            assert!(
                !found.has_class(ResponseClass::JsShell),
                "{name}: {found:?}"
            );
            assert!(!found.wants_render(), "{name} must not render");
        }
    }

    #[test]
    fn a_final_verdict_is_never_overridden_by_a_shell() {
        use crate::content::js_shell_fixtures::epochal_shell;
        // Pin: 401 is terminal, so the shell body beside it must not ask for a render.
        let found = classify_page(401, &epochal_shell(), "# Introducing Epochal");
        assert!(found.has_class(ResponseClass::Unauthorized));
        assert!(found.has_terminal());
        assert!(!found.wants_render(), "{found:?}");
    }

    #[test]
    fn js_shell_has_a_stable_code() {
        assert_eq!(ResponseClass::JsShell.code(), "js_shell");
    }

    #[test]
    fn a_bare_403_or_429_is_a_final_verdict_even_beside_a_shell_body() {
        use crate::content::js_shell_fixtures::epochal_shell;
        for status in [403, 429] {
            let found = classify_page(status, &epochal_shell(), "# Introducing Epochal");
            assert!(found.has_terminal(), "{status}: {found:?}");
            assert!(!found.wants_render(), "{status} must not render");
        }
    }

    #[test]
    fn a_403_that_is_a_positively_identified_challenge_keeps_it() {
        let body = "<html><body><script src='/cdn-cgi/challenge-platform/scripts/jsd/main.js'></script></body></html>";
        let found = classify_page(403, body, "");
        assert!(found.has_class(ResponseClass::BotChallenge), "{found:?}");
        assert!(!found.has_terminal(), "{found:?}");
        assert!(found.wants_render());
    }

    #[test]
    fn rate_limit_evidence_beats_an_incidental_widget() {
        let body = "<html><body><h1>Too many requests</h1><p>You are being rate limited, try again later.</p><div class='cf-turnstile'></div><script src='turnstile.js'></script></body></html>";
        let found = classify_page(429, body, "Too many requests");
        assert!(found.has_class(ResponseClass::RateLimited), "{found:?}");
        assert!(found.has_terminal());
        assert!(!found.wants_render(), "a rate limit is not rendered");
    }

    // ---- MIK-11552: a passive AWS WAF script is not a challenge page.

    const PASSIVE_AWS_WAF_PAGE: &str =
        include_str!("../../tests/fixtures/passive_aws_waf_script_page.html");

    /// The challenge page itself: the interstitial carries its own parameters
    /// blob next to the script, and has no readable content.
    const AWS_WAF_INTERSTITIAL: &str = "<html><head>\
        <script src=\"https://a1b2.token.awswaf.com/a1b2/c3d4/challenge.js\"></script>\
        <script>window.gokuProps = {\"key\": \"k\", \"challenge\": \"c\"};</script>\
        </head><body></body></html>";

    #[test]
    fn a_readable_page_that_only_preloads_the_aws_waf_script_is_not_a_challenge() {
        let readable = "# Sample home\n\nA publishing site front page with real readable text.";
        let found = classify_page(200, PASSIVE_AWS_WAF_PAGE, readable);
        assert!(!found.has_class(ResponseClass::BotChallenge), "{found:?}");
        assert!(
            classify_http_response(200, PASSIVE_AWS_WAF_PAGE).is_none(),
            "a script reference alone must not be classified"
        );
    }

    #[test]
    fn the_aws_waf_interstitial_is_still_a_challenge_at_202_and_at_200() {
        for status in [202, 200] {
            let found = classify_page(status, AWS_WAF_INTERSTITIAL, "");
            assert!(
                found.has_class(ResponseClass::BotChallenge),
                "{status}: {found:?}"
            );
        }
    }

    #[test]
    fn a_403_that_references_the_aws_waf_script_keeps_the_challenge_class() {
        let found = classify_page(403, PASSIVE_AWS_WAF_PAGE, "");
        assert!(found.has_class(ResponseClass::BotChallenge), "{found:?}");
    }

    #[test]
    fn a_202_that_references_the_aws_waf_script_keeps_the_challenge_class() {
        let found = classify_page(202, PASSIVE_AWS_WAF_PAGE, "");
        assert!(found.has_class(ResponseClass::BotChallenge), "{found:?}");
    }

    #[test]
    fn a_readable_page_that_only_names_awswafintegration_is_not_a_challenge() {
        let html = "<html><head><script>var w = window.AwsWafIntegration;</script></head>\
            <body><h1>Sample home</h1><p>Readable text.</p></body></html>";
        let found = classify_page(200, html, "# Sample home\n\nReadable text.");
        assert!(!found.has_class(ResponseClass::BotChallenge), "{found:?}");
    }

    #[test]
    fn a_populated_framework_mount_is_not_a_thin_shell() {
        let html = "<html><head><script src=\"/js/chunk-vendors.js\"></script></head><body><div id=\"app\"><h1>Release notes</h1><p>Version 3 ships on Friday.</p></div></body></html>";
        let found = classify_page(200, html, "# Release notes\n\nVersion 3 ships on Friday.");
        assert!(!found.has_class(ResponseClass::ThinContent), "{found:?}");
        assert!(!found.has_class(ResponseClass::JsShell), "{found:?}");
        assert!(!found.wants_render());
    }
}
