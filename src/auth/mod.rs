// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Authentication Module
//!
//! Supports:
//! - 1Password CLI integration for credentials, passkeys, and TOTP
//! - SMS OTP extraction via Beeper MCP
//! - Email OTP extraction via Gmail API
//! - Browser cookie extraction (Brave, Chrome, Firefox, Safari)
//! - WebAuthn/Passkey authentication

pub mod cookies;

pub use cookies::{CookieSource, CredentialRetriever, CredentialSource};

use std::ffi::OsString;
use std::process::Command;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

pub(crate) const OP_BIN_ENV: &str = "NAB_OP_BIN";
pub(crate) const MCP_CLI_BIN_ENV: &str = "NAB_MCP_CLI_BIN";

pub(crate) fn op_command() -> OsString {
    std::env::var_os(OP_BIN_ENV).unwrap_or_else(|| OsString::from("op"))
}

fn mcp_cli_command() -> OsString {
    std::env::var_os(MCP_CLI_BIN_ENV).unwrap_or_else(|| OsString::from("mcp-cli"))
}

thread_local! {
    /// The time by which every `op` call on this thread must be done, when
    /// the caller set one with [`with_op_deadline`].
    static OP_DEADLINE: std::cell::Cell<Option<std::time::Instant>> =
        const { std::cell::Cell::new(None) };
}

/// Puts the previous bound back, also when the guarded work panics (the
/// thread may be a pooled one that runs other work next).
struct RestoreOpDeadline(Option<std::time::Instant>);

impl Drop for RestoreOpDeadline {
    fn drop(&mut self) {
        OP_DEADLINE.with(|bound| bound.set(self.0));
    }
}

/// Runs `f` with every `op` call made through [`op_output`] on this thread
/// bound by `deadline`: a call still running then is killed and reaped, so no
/// `op` process, and no thread waiting on one, outlives the caller's patience.
pub(crate) fn with_op_deadline<T>(deadline: std::time::Instant, f: impl FnOnce() -> T) -> T {
    let _restore = RestoreOpDeadline(OP_DEADLINE.with(|bound| bound.replace(Some(deadline))));
    f()
}

/// Runs an `op` command to completion and captures its output. Without a
/// bound from [`with_op_deadline`] this is `Command::output`; with one, the
/// command is killed when the bound passes and the call fails with `TimedOut`.
pub(crate) fn op_output(cmd: &mut Command) -> std::io::Result<std::process::Output> {
    use std::io::{Error, ErrorKind, Read};
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    fn drain<R: Read + Send + 'static>(pipe: Option<R>) -> std::thread::JoinHandle<Vec<u8>> {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_end(&mut bytes);
            }
            bytes
        })
    }

    let Some(deadline) = OP_DEADLINE.with(std::cell::Cell::get) else {
        return cmd.output();
    };
    let late = || {
        Error::new(
            ErrorKind::TimedOut,
            "`op` did not finish before its deadline",
        )
    };
    // Already out of time: do not start another process.
    if Instant::now() >= deadline {
        return Err(late());
    }
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdout = drain(child.stdout.take());
    let stderr = drain(child.stderr.take());
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(std::process::Output {
                status,
                stdout: stdout.join().unwrap_or_default(),
                stderr: stderr.join().unwrap_or_default(),
            });
        }
        if Instant::now() >= deadline {
            // Kill, then reap: the process is gone when this returns.
            let _ = child.kill();
            let _ = child.wait();
            return Err(late());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// OTP (One-Time Password) with source information.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OtpCode {
    pub code: String,
    pub source: OtpSource,
    pub expires_in_seconds: Option<u32>,
}

/// Source of the OTP code.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum OtpSource {
    /// TOTP from 1Password
    OnePasswordTotp,
    /// SMS received via Beeper
    SmsBeeper,
    /// Email OTP via Gmail
    EmailGmail,
    /// Unknown source
    Unknown,
}

impl std::fmt::Display for OtpSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OtpSource::OnePasswordTotp => write!(f, "1Password TOTP"),
            OtpSource::SmsBeeper => write!(f, "SMS (Beeper)"),
            OtpSource::EmailGmail => write!(f, "Email (Gmail)"),
            OtpSource::Unknown => write!(f, "Unknown"),
        }
    }
}

/// Credential from 1Password.
#[derive(Clone, Serialize, Deserialize)]
pub struct Credential {
    pub title: String,
    pub username: Option<String>,
    pub password: Option<String>,
    pub url: Option<String>,
    pub totp: Option<String>,
    pub has_totp: bool,
    /// For passkeys — the credential ID.
    pub passkey_credential_id: Option<String>,
}

/// Secrets are shown only as present or absent, so a logged or printed
/// credential never leaks its password or TOTP code.
impl std::fmt::Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let redacted = "<redacted>";
        f.debug_struct("Credential")
            .field("title", &self.title)
            .field("username", &self.username)
            .field("password", &self.password.as_ref().map(|_| redacted))
            .field("url", &self.url)
            .field("totp", &self.totp.as_ref().map(|_| redacted))
            .field("has_totp", &self.has_totp)
            .field("passkey_credential_id", &self.passkey_credential_id)
            .finish()
    }
}

/// How the saved host that selected a login relates to the visited host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostCheck {
    /// Saved for exactly the visited host.
    Exact,
    /// Saved for a parent domain of the visited host; ask before using it.
    Confirm {
        saved_host: String,
        visited_host: String,
    },
}

/// A 1Password login matched to a visited URL. The item it came from stays
/// private so a TOTP can be generated for that exact item when it is needed.
#[derive(Clone)]
pub struct SavedLogin {
    credential: Credential,
    host_check: HostCheck,
    visited_host: url::Host<String>,
    item_id: String,
}

/// Only the match is shown; the credential's own `Debug` is redacted and
/// the item id stays private.
impl std::fmt::Debug for SavedLogin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SavedLogin")
            .field("credential", &self.credential)
            .field("host_check", &self.host_check)
            .finish_non_exhaustive()
    }
}

impl SavedLogin {
    pub(crate) fn new(
        credential: Credential,
        host_check: HostCheck,
        visited_host: url::Host<String>,
        item_id: String,
    ) -> Self {
        Self {
            credential,
            host_check,
            visited_host,
            item_id,
        }
    }

    /// Refuse to use this login for any host but the one it was matched for.
    pub(crate) fn ensure_matched_for(&self, url: &str) -> Result<()> {
        if host_of(url).as_ref() != Some(&self.visited_host) {
            anyhow::bail!(
                "This login was matched for {}, not {url}",
                self.visited_host
            );
        }
        Ok(())
    }

    /// The credential to log in with.
    #[must_use]
    pub fn credential(&self) -> &Credential {
        &self.credential
    }

    /// How the saved host relates to the visited host.
    #[must_use]
    pub fn host_check(&self) -> &HostCheck {
        &self.host_check
    }

    /// A TOTP code for this login's own item, generated now.
    pub(crate) fn current_totp(&self) -> Option<String> {
        OnePasswordAuth::get_totp_code(&self.item_id).ok().flatten()
    }

    /// The credential with a TOTP code generated now, if its item has one.
    fn into_credential(self) -> Credential {
        let totp = self.credential.has_totp.then(|| self.current_totp());
        Credential {
            totp: totp.flatten(),
            ..self.credential
        }
    }
}

/// 1Password item structure (from `op item get --format=json`).
#[derive(Debug, Deserialize)]
struct OpItem {
    id: String,
    title: String,
    #[allow(dead_code)]
    category: String,
    urls: Option<Vec<OpUrl>>,
    fields: Option<Vec<OpField>>,
}

#[derive(Debug, Deserialize)]
struct OpUrl {
    href: String,
    primary: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct OpField {
    id: String,
    label: Option<String>,
    value: Option<String>,
    #[serde(rename = "type")]
    field_type: Option<String>,
}

#[derive(Debug, Deserialize)]
struct OpListItem {
    id: String,
    urls: Option<Vec<OpUrl>>,
}

/// 1Password CLI wrapper.
pub struct OnePasswordAuth {
    vault: Option<String>,
}

impl OnePasswordAuth {
    /// Create new 1Password auth with optional vault filter.
    #[must_use]
    pub fn new(vault: Option<String>) -> Self {
        Self { vault }
    }

    /// Check if 1Password CLI is available and authenticated.
    #[must_use]
    pub fn is_available() -> bool {
        op_output(Command::new(op_command()).args(["account", "list"]))
            .is_ok_and(|o| o.status.success())
    }

    /// Get the credential saved for exactly this URL's host.
    ///
    /// A login saved for a parent domain is never returned here: using it
    /// needs a confirmation this lookup cannot ask. Callers that can ask use
    /// [`Self::get_all_logins_for_url`] and its [`HostCheck`].
    pub fn get_credential_for_url(&self, url: &str) -> Result<Option<Credential>> {
        // Only the chosen item gets a TOTP code generated.
        let login = first_exact_login(self.get_all_logins_for_url(url)?);
        Ok(login.map(SavedLogin::into_credential))
    }

    /// Get all credentials saved for exactly this URL's host.
    ///
    /// Unlike [`Self::get_credential_for_url`] which stops at the first match,
    /// this method collects every exact-host item so callers can present a
    /// choice when multiple credentials exist for the same host. Parent-domain
    /// logins are left out, as in [`Self::get_credential_for_url`].
    pub fn get_all_credentials_for_url(&self, url: &str) -> Result<Vec<Credential>> {
        let logins = self.get_all_logins_for_url(url)?;
        Ok(logins
            .into_iter()
            .filter(|l| l.host_check == HostCheck::Exact)
            .map(SavedLogin::into_credential)
            .collect())
    }

    /// Every matching login, exact-host matches first, each with how its
    /// saved host relates to the visited host, so a caller can ask before
    /// using a login saved for a parent domain. No TOTP code is generated
    /// here; a login flow generates one for the chosen item when it needs it.
    pub fn get_all_logins_for_url(&self, url: &str) -> Result<Vec<SavedLogin>> {
        let Some(host) = host_of(url) else {
            return Ok(Vec::new());
        };

        debug!("Listing all 1Password credentials for host: {}", host);

        let mut cmd = Command::new(op_command());
        cmd.args(["item", "list", "--format=json"]);
        if let Some(ref vault) = self.vault {
            cmd.args(["--vault", vault]);
        }

        let output = op_output(&mut cmd).context("Failed to run 'op item list'")?;
        if !output.status.success() {
            // What `op` printed is not repeated: it can name vaults and items.
            warn!("1Password search failed ({})", output.status);
            return Ok(Vec::new());
        }

        let items: Vec<OpListItem> =
            serde_json::from_slice(&output.stdout).context("Failed to parse 1Password items")?;

        // The list only narrows which items to fetch; each login is matched
        // again from its own details.
        let mut logins = Vec::new();
        for item in items {
            let urls = item.urls.as_deref().unwrap_or_default();
            if best_url_match(urls, &host).is_none() {
                continue;
            }
            if let Ok(Some(details)) = Self::fetch_item(&item.id)
                && let Some(login) = login_from_details(details, &host)
            {
                logins.push(login);
            }
        }
        rank_logins(&mut logins);

        Ok(logins)
    }

    /// Get full item details by ID, with a TOTP code generated now.
    fn get_item_details(item_id: &str) -> Result<Option<Credential>> {
        let Some(item) = Self::fetch_item(item_id)? else {
            return Ok(None);
        };
        let mut credential = Self::credential_from(item);
        if credential.has_totp {
            credential.totp = Self::get_totp_code(item_id).ok().flatten();
        }
        Ok(Some(credential))
    }

    /// `op item get` for one item, parsed.
    fn fetch_item(item_id: &str) -> Result<Option<OpItem>> {
        debug!("Getting 1Password item details: {}", item_id);

        let output =
            op_output(Command::new(op_command()).args(["item", "get", item_id, "--format=json"]))
                .context("Failed to run 'op item get'")?;

        if !output.status.success() {
            warn!("Failed to get a 1Password item ({})", output.status);
            return Ok(None);
        }

        let item: OpItem =
            serde_json::from_slice(&output.stdout).context("Failed to parse 1Password item")?;
        Ok(Some(item))
    }

    /// Credential fields of an item. No TOTP code is generated here; the item
    /// that is finally chosen gets one through [`SavedLogin`].
    fn credential_from(item: OpItem) -> Credential {
        let mut username = None;
        let mut password = None;
        let mut has_totp = false;
        let mut passkey_credential_id = None;

        if let Some(fields) = item.fields {
            for field in &fields {
                // An OTP field is recognised by its type, whatever its label.
                if field.field_type.as_deref() == Some("OTP") {
                    has_totp = true;
                }
                match field.id.as_str() {
                    "username" => username.clone_from(&field.value),
                    "password" => password.clone_from(&field.value),
                    _ => {
                        if let Some(ref label) = field.label {
                            let label_lower = label.to_lowercase();
                            if (label_lower.contains("username") || label_lower.contains("email"))
                                && username.is_none()
                            {
                                username.clone_from(&field.value);
                            }
                            if label_lower.contains("password") && password.is_none() {
                                password.clone_from(&field.value);
                            }
                            if label_lower.contains("one-time") || label_lower.contains("totp") {
                                has_totp = true;
                            }
                            if label_lower.contains("passkey") {
                                passkey_credential_id.clone_from(&field.value);
                            }
                        }
                    }
                }
            }
        }

        let url = item.urls.and_then(|urls| {
            urls.into_iter()
                .find(|u| u.primary.unwrap_or(false))
                .map(|u| u.href)
        });

        Credential {
            title: item.title,
            username,
            password,
            url,
            totp: None,
            has_totp,
            passkey_credential_id,
        }
    }

    /// Get current TOTP code for an item.
    fn get_totp_code(item_id: &str) -> Result<Option<String>> {
        let output = Command::new(op_command())
            .args(["item", "get", item_id, "--otp"])
            .output()
            .context("Failed to get TOTP")?;

        if output.status.success() {
            let code = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !code.is_empty() {
                return Ok(Some(code));
            }
        }

        Ok(None)
    }

    /// Get TOTP with full `OtpCode` structure.
    pub fn get_totp(&self, url: &str) -> Result<Option<OtpCode>> {
        if let Some(cred) = self.get_credential_for_url(url)?
            && let Some(code) = cred.totp
        {
            return Ok(Some(OtpCode {
                code,
                source: OtpSource::OnePasswordTotp,
                expires_in_seconds: Some(30),
            }));
        }
        Ok(None)
    }

    /// Get TOTP directly by item title.
    pub fn get_totp_by_title(&self, title: &str) -> Result<Option<OtpCode>> {
        let output = Command::new(op_command())
            .args(["item", "get", title, "--otp"])
            .output()
            .context("Failed to get TOTP")?;

        if output.status.success() {
            let code = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !code.is_empty() {
                return Ok(Some(OtpCode {
                    code,
                    source: OtpSource::OnePasswordTotp,
                    expires_in_seconds: Some(30),
                }));
            }
        }

        Ok(None)
    }

    /// List all available passkeys.
    pub fn list_passkeys(&self) -> Result<Vec<Credential>> {
        let mut cmd = Command::new(op_command());
        cmd.args(["item", "list", "--categories=Passkey", "--format=json"]);
        if let Some(ref vault) = self.vault {
            cmd.args(["--vault", vault]);
        }

        let output = cmd.output().context("Failed to list passkeys")?;
        if !output.status.success() {
            return Ok(vec![]);
        }

        let items: Vec<OpListItem> = serde_json::from_slice(&output.stdout).unwrap_or_default();

        let mut passkeys = Vec::new();
        for item in items {
            if let Ok(Some(cred)) = Self::get_item_details(&item.id) {
                passkeys.push(cred);
            }
        }

        Ok(passkeys)
    }
}

/// Host of a URL, or of a bare `host[:port]` as 1Password items and CLI users
/// often write it. `None` means there is no host to match against.
pub(crate) fn host_of(s: &str) -> Option<url::Host<String>> {
    let parse = |s: &str| url::Url::parse(s).ok()?.host().map(|h| h.to_owned());
    if let Some(host) = parse(s) {
        return Some(host);
    }
    if is_bare_host(s) {
        parse(&format!("https://{s}"))
    } else {
        None
    }
}

/// `host` or `host:port` and nothing else: no path, user info or scheme, so
/// `mailto:x` or a relative path never turns into a lookup. The host must be
/// dotted or `localhost`, because `tel:1234` has the same shape as `nas:1234`
/// and a scheme must never be read as a host.
fn is_bare_host(s: &str) -> bool {
    let (host, port) = s.split_once(':').unwrap_or((s, "0"));
    (host.contains('.') || host.eq_ignore_ascii_case("localhost"))
        && !host.contains(['/', '?', '#', '@', '\\', ' '])
        && !port.is_empty()
        && port.bytes().all(|b| b.is_ascii_digit())
}

/// How a saved login URL relates to the visited host. Exact sorts first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum HostMatch {
    Exact,
    Parent,
}

/// Whether a saved login URL may be used on `visited`: the same host, or a
/// dot-boundary subdomain of it inside the same registrable domain. Never a
/// substring test, which would hand the `github.com` login to `ithub.com`.
pub(crate) fn saved_url_matches_host(href: &str, visited: &url::Host<String>) -> bool {
    saved_url_match(href, visited).is_some()
}

fn saved_url_match(href: &str, visited: &url::Host<String>) -> Option<HostMatch> {
    let saved = host_of(href)?;
    if &saved == visited {
        return Some(HostMatch::Exact);
    }
    let (url::Host::Domain(saved), url::Host::Domain(visited)) = (&saved, visited) else {
        return None;
    };
    let below_saved = visited
        .strip_suffix(saved.as_str())
        .is_some_and(|rest| rest.ends_with('.'));
    // Both must share one registrable domain, so a login saved for a public
    // suffix (`github.io`) or for a provider (`amazonaws.com`) never covers
    // tenant sites registered under it (`bucket.s3.amazonaws.com`).
    let root = crate::util::registered_domain;
    let same_site = root(saved).is_some_and(|r| root(visited) == Some(r));
    (below_saved && same_site).then_some(HostMatch::Parent)
}

/// Best match among an item's saved URLs and the normalised saved host behind
/// it. Titles are free text and never select a credential; only URLs do.
fn best_url_match(urls: &[OpUrl], host: &url::Host<String>) -> Option<(HostMatch, String)> {
    let (m, href) = urls
        .iter()
        .filter_map(|u| Some((saved_url_match(&u.href, host)?, &u.href)))
        .min_by_key(|(m, _)| *m)?;
    Some((m, host_of(href)?.to_string()))
}

/// A login built from one `op item get` result. The match is taken from the
/// same details that supply the password, never from the earlier item list,
/// so an item edited in between cannot carry an outdated approval.
fn login_from_details(item: OpItem, host: &url::Host<String>) -> Option<SavedLogin> {
    let urls = item.urls.as_deref().unwrap_or_default();
    let (m, saved_host) = best_url_match(urls, host)?;
    let host_check = match m {
        HostMatch::Exact => HostCheck::Exact,
        HostMatch::Parent => HostCheck::Confirm {
            saved_host,
            visited_host: host.to_string(),
        },
    };
    let item_id = item.id.clone();
    let credential = OnePasswordAuth::credential_from(item);
    Some(SavedLogin::new(
        credential,
        host_check,
        host.clone(),
        item_id,
    ))
}

/// Exact-host logins first, each group in 1Password's order.
fn rank_logins(logins: &mut [SavedLogin]) {
    logins.sort_by_key(|l| l.host_check != HostCheck::Exact);
}

/// The login a lookup with no confirmation step may use: the first one saved
/// for exactly the visited host.
pub(crate) fn first_exact_login(logins: Vec<SavedLogin>) -> Option<SavedLogin> {
    logins
        .into_iter()
        .find(|l| l.host_check == HostCheck::Exact)
}

/// Whether a `security find-internet-password -g` result is saved for `host`.
/// The server the returned item names is trusted, not the query, which the
/// Keychain may have answered with a broader record.
pub(crate) fn keychain_item_is_exact(stdout: &str, host: &url::Host<String>) -> bool {
    keychain_attribute(stdout, "srvr").is_some_and(|s| host_of(s).as_ref() == Some(host))
}

/// The quoted value of one attribute in `security find-internet-password -g`
/// output (`"srvr"<blob>="host"`), found by the attribute name at the start
/// of the line, so an earlier value that merely contains the name is skipped.
pub(crate) fn keychain_attribute<'a>(stdout: &'a str, name: &str) -> Option<&'a str> {
    let key = format!("\"{name}\"");
    stdout
        .lines()
        .find(|l| l.trim_start().starts_with(&key))
        .and_then(|l| l.split('"').nth(3))
}

/// First saved browser login whose origin is exactly `host` (a parent-domain
/// origin needs a confirmation the browser source cannot ask), read from
/// `sqlite3 -json` output, which keeps tabs and newlines inside values intact.
/// Unparsable output yields no login.
pub(crate) fn first_matching_login(
    json: &[u8],
    host: &url::Host<String>,
) -> Option<(String, Option<String>)> {
    // Columns are optional per row, so one NULL value skips only its own row
    // (no origin) or yields no username, instead of failing the whole decode.
    #[derive(Deserialize)]
    struct Row {
        origin_url: Option<String>,
        username_value: Option<String>,
    }
    let rows: Vec<Row> = serde_json::from_slice(json).ok()?;
    rows.into_iter().find_map(|r| {
        let origin = r.origin_url?;
        (saved_url_match(&origin, host)? == HostMatch::Exact).then_some((origin, r.username_value))
    })
}

/// Multi-source OTP retrieval.
pub struct OtpRetriever;

impl OtpRetriever {
    /// Get OTP from all available sources for a domain.
    ///
    /// Priority: 1Password TOTP → SMS (Beeper) → Email (Gmail).
    pub fn get_otp_for_domain(domain: &str) -> Result<Option<OtpCode>> {
        info!("🔐 Searching for OTP codes for: {}", domain);

        let op_auth = OnePasswordAuth::new(None);
        if let Ok(Some(otp)) = op_auth.get_totp(&format!("https://{domain}")) {
            info!("   ✅ Found TOTP in 1Password");
            return Ok(Some(otp));
        }

        Self::get_message_otp(domain)
    }

    /// OTP from SMS or email only. A login flow that already chose a
    /// 1Password item uses this, so no other item's TOTP can be picked up.
    #[allow(clippy::unnecessary_wraps)]
    pub(crate) fn get_message_otp(domain: &str) -> Result<Option<OtpCode>> {
        if let Ok(Some(otp)) = Self::get_sms_otp(domain) {
            info!("   ✅ Found SMS OTP via Beeper");
            return Ok(Some(otp));
        }

        if let Ok(Some(otp)) = Self::get_email_otp(domain) {
            info!("   ✅ Found Email OTP via Gmail");
            return Ok(Some(otp));
        }

        info!("   ❌ No OTP found from any source");
        Ok(None)
    }

    #[allow(clippy::unnecessary_wraps)]
    fn get_sms_otp(domain: &str) -> Result<Option<OtpCode>> {
        let output = Command::new(mcp_cli_command())
            .args([
                "beeper/search_messages",
                &format!(r#"{{"query": "{domain} code OR {domain} verification", "limit": 5}}"#),
            ])
            .output();

        if let Ok(output) = output
            && output.status.success()
        {
            let response = String::from_utf8_lossy(&output.stdout);
            if let Some(code) = Self::extract_otp_from_text(&response) {
                return Ok(Some(OtpCode {
                    code,
                    source: OtpSource::SmsBeeper,
                    expires_in_seconds: Some(300),
                }));
            }
        }

        Ok(None)
    }

    #[allow(clippy::unnecessary_wraps)]
    fn get_email_otp(domain: &str) -> Result<Option<OtpCode>> {
        let output = Command::new(mcp_cli_command())
            .args([
                "gmail/search_emails",
                &format!(
                    r#"{{"query": "from:{domain} subject:(code OR verification OR OTP) newer_than:10m", "max_results": 5}}"#
                ),
            ])
            .output();

        if let Ok(output) = output
            && output.status.success()
        {
            let response = String::from_utf8_lossy(&output.stdout);
            if let Some(code) = Self::extract_otp_from_text(&response) {
                return Ok(Some(OtpCode {
                    code,
                    source: OtpSource::EmailGmail,
                    expires_in_seconds: Some(600),
                }));
            }
        }

        Ok(None)
    }

    /// Extract 6-digit OTP code from text.
    #[cfg_attr(test, allow(dead_code))]
    pub(crate) fn extract_otp_from_text(text: &str) -> Option<String> {
        use std::sync::LazyLock;
        static OTP_REGEX: LazyLock<regex::Regex> = LazyLock::new(|| {
            regex::Regex::new(r"(?:code|otp|verification)[:\s]*(\d{6,8})|\b(\d{3}[-\s]?\d{3})\b")
                .expect("Static regex pattern should compile")
        });
        static DIGIT_REGEX: LazyLock<regex::Regex> = LazyLock::new(|| {
            regex::Regex::new(r"\b(\d{6})\b").expect("Static regex pattern should compile")
        });

        if let Some(caps) = OTP_REGEX.captures(text)
            && let Some(code) = caps.get(1).or_else(|| caps.get(2))
        {
            let code_str = code.as_str().replace(['-', ' '], "");
            if code_str.len() >= 6 {
                return Some(code_str);
            }
        }

        DIGIT_REGEX
            .captures(text)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn otp_extraction_recognizes_common_code_formats() {
        assert_eq!(
            OtpRetriever::extract_otp_from_text("verification code: 123456"),
            Some("123456".to_owned())
        );
        assert_eq!(
            OtpRetriever::extract_otp_from_text("OTP 123-456"),
            Some("123456".to_owned())
        );
    }

    #[test]
    fn otp_extraction_rejects_unrelated_text() {
        assert_eq!(
            OtpRetriever::extract_otp_from_text("there is no code here"),
            None
        );
    }

    fn urls(hrefs: &[&str]) -> Vec<OpUrl> {
        hrefs
            .iter()
            .map(|h| OpUrl {
                href: (*h).to_owned(),
                primary: None,
            })
            .collect()
    }

    /// `op item get` details with no OTP field, so no `op` process is run.
    fn details(title: &str, hrefs: &[&str]) -> OpItem {
        OpItem {
            id: title.to_owned(),
            title: title.to_owned(),
            category: "LOGIN".to_owned(),
            urls: Some(urls(hrefs)),
            fields: None,
        }
    }

    fn ranked(items: Vec<OpItem>, visited: &str) -> Vec<(String, HostCheck)> {
        let host = host_of(visited).expect("host");
        let mut logins: Vec<_> = items
            .into_iter()
            .filter_map(|item| login_from_details(item, &host))
            .collect();
        rank_logins(&mut logins);
        logins
            .into_iter()
            .map(|l| (l.credential.title, l.host_check))
            .collect()
    }

    fn matches(href: &str, visited: &str) -> bool {
        let host = host_of(visited).expect("visited host");
        best_url_match(&urls(&[href]), &host).is_some()
    }

    #[test]
    fn lookalike_hosts_do_not_match_saved_login() {
        for visited in [
            "https://ithub.com/login",
            "https://hub.com",
            "https://evilgithub.com",
            "https://github.com.evil.io",
        ] {
            assert!(!matches("https://github.com", visited), "{visited}");
        }
    }

    #[test]
    fn saved_host_and_its_subdomains_match() {
        for visited in [
            "https://github.com/login",
            "https://gist.github.com",
            "https://api.github.com",
            "https://GitHub.com",
        ] {
            assert!(matches("https://github.com", visited), "{visited}");
        }
    }

    #[test]
    fn port_and_scheme_are_ignored() {
        assert!(matches("https://github.com", "https://github.com:8443/x"));
        assert!(matches("https://github.com", "http://github.com"));
    }

    #[test]
    fn bare_saved_hrefs_are_parsed_as_hosts() {
        assert!(matches("github.com", "https://github.com"));
        assert!(matches("github.com:443", "https://github.com"));
        assert!(matches("localhost:8080", "http://localhost:3000"));
        assert!(!matches("github.com", "https://ithub.com"));
        // Only `host[:port]` is read as a bare host; anything else is no host.
        assert!(!matches("github.com/login", "https://github.com"));
    }

    #[test]
    fn title_never_selects_a_credential() {
        let host = host_of("https://github.com").expect("host");
        let untitled_urls = details("github.com", &[]);
        assert!(login_from_details(untitled_urls, &host).is_none());
        let listed = br#"{"id": "1", "title": "github.com", "urls": null}"#;
        let no_urls: OpListItem = serde_json::from_slice(listed).expect("item");
        assert!(no_urls.urls.is_none());
    }

    #[test]
    fn item_details_decide_the_match() {
        // The list said github.com, but the details fetched for the password
        // now name a lookalike: no login.
        let host = host_of("https://github.com").expect("host");
        let edited = details("hub", &["https://ithub.com"]);
        assert!(login_from_details(edited, &host).is_none());
    }

    #[test]
    fn provider_domain_login_does_not_cover_tenant_sites() {
        let saved = "https://amazonaws.com";
        assert!(!matches(saved, "https://bucket.s3.amazonaws.com"));
        assert!(matches("https://example.com", "https://a.b.example.com"));
    }

    #[test]
    fn browser_login_rows_keep_field_boundaries() {
        let host = host_of("https://github.com").expect("host");
        let json = br#"[
            {"origin_url": "https://ithub.com/", "username_value": "x"},
            {"origin_url": "https://github.com/", "username_value": "a\tb\nc"}
        ]"#;
        let (origin, user) = first_matching_login(json, &host).expect("row");
        assert_eq!(origin, "https://github.com/");
        assert_eq!(user.as_deref(), Some("a\tb\nc"));
        assert_eq!(first_matching_login(b"", &host), None);
    }

    #[test]
    fn browser_login_rows_with_null_values_do_not_hide_others() {
        let host = host_of("https://github.com").expect("host");
        let json = br#"[
            {"origin_url": null, "username_value": "x"},
            {"origin_url": "https://ithub.com/", "username_value": null},
            {"origin_url": "https://github.com/", "username_value": null}
        ]"#;
        let (origin, user) = first_matching_login(json, &host).expect("row");
        assert_eq!(origin, "https://github.com/");
        assert_eq!(user, None);
    }

    #[test]
    fn lookup_generates_no_totp_and_finds_otp_fields_by_type() {
        let mut item = details("hub", &["https://github.com"]);
        item.fields = Some(vec![OpField {
            id: "f1".to_owned(),
            label: Some("Authenticator".to_owned()),
            value: None,
            field_type: Some("OTP".to_owned()),
        }]);
        let credential = OnePasswordAuth::credential_from(item);
        assert!(credential.has_totp);
        assert_eq!(credential.totp, None);
    }

    #[test]
    fn browser_login_prefers_an_exact_host_row() {
        let host = host_of("https://gist.github.com").expect("host");
        let json = br#"[
            {"origin_url": "https://github.com/", "username_value": "parent"},
            {"origin_url": "https://gist.github.com/", "username_value": "exact"}
        ]"#;
        let (_, user) = first_matching_login(json, &host).expect("row");
        assert_eq!(user.as_deref(), Some("exact"));
    }

    #[test]
    fn exact_host_items_rank_before_parent_domain_items() {
        let items = vec![
            details("parent", &["https://github.com"]),
            details("other", &["https://gitlab.com"]),
            details("exact", &["https://gist.github.com"]),
            details("parent2", &["https://github.com"]),
        ];
        let parent = HostCheck::Confirm {
            saved_host: "github.com".to_owned(),
            visited_host: "gist.github.com".to_owned(),
        };
        let expected = vec![
            ("exact".to_owned(), HostCheck::Exact),
            ("parent".to_owned(), parent.clone()),
            ("parent2".to_owned(), parent),
        ];
        assert_eq!(ranked(items, "https://gist.github.com"), expected);
    }

    fn logins(items: Vec<OpItem>, visited: &str) -> Vec<SavedLogin> {
        let host = host_of(visited).expect("host");
        let mut logins: Vec<_> = items
            .into_iter()
            .filter_map(|item| login_from_details(item, &host))
            .collect();
        rank_logins(&mut logins);
        logins
    }

    #[test]
    fn a_lookup_without_confirmation_never_uses_a_parent_domain_login() {
        // MIK-11340.AUTH.1 / AUTH.2: a parent-domain login alone, and beside an
        // exact one.
        let parent_only = vec![details("parent", &["https://github.com"])];
        assert!(first_exact_login(logins(parent_only, "https://gist.github.com")).is_none());

        let both = vec![
            details("parent", &["https://github.com"]),
            details("exact", &["https://gist.github.com"]),
        ];
        let chosen = first_exact_login(logins(both, "https://gist.github.com")).expect("login");
        assert_eq!(chosen.credential().title, "exact");
        assert_eq!(chosen.host_check(), &HostCheck::Exact);
    }

    #[test]
    fn a_lookup_without_confirmation_keeps_an_exact_login() {
        // MIK-11340.AUTH.3
        let exact = vec![details("hub", &["https://github.com/login"])];
        let chosen = first_exact_login(logins(exact, "https://github.com")).expect("login");
        assert_eq!(chosen.credential().title, "hub");
    }

    #[test]
    fn keychain_item_for_a_parent_domain_is_not_offered() {
        // MIK-11340.AUTH.1: the Keychain source has no confirmation step either.
        let host = host_of("https://gist.github.com").expect("host");
        let item = |server: &str| {
            format!(
                "keychain: \"login.keychain-db\"\n    \"srvr\"<blob>=\"{server}\"\n    \"acct\"<blob>=\"user\"\n"
            )
        };
        assert!(!keychain_item_is_exact(&item("github.com"), &host));
        assert!(keychain_item_is_exact(&item("gist.github.com"), &host));
        assert!(!keychain_item_is_exact("no server line", &host));
    }

    #[test]
    fn keychain_server_is_read_from_the_srvr_attribute_not_an_earlier_value() {
        // MIK-11340 round 2: an earlier attribute whose value contains the
        // text "srvr" must not stand in for the server and hide an exact item.
        let host = host_of("https://gist.github.com").expect("host");
        let stdout = "keychain: \"login.keychain-db\"\n    \
            \"desc\"<blob>=\"old \"srvr\"=\"github.com\" x\"\n    \
            \"srvr\"<blob>=\"gist.github.com\"\n    \"acct\"<blob>=\"user\"\n";
        assert!(keychain_item_is_exact(stdout, &host));
        // And the earlier value cannot make a parent-domain item look exact.
        let parent = "keychain: \"login.keychain-db\"\n    \
            \"desc\"<blob>=\"x \"srvr\"=\"gist.github.com\" y\"\n    \
            \"srvr\"<blob>=\"github.com\"\n";
        assert!(!keychain_item_is_exact(parent, &host));
    }

    #[test]
    fn browser_login_rows_never_offer_a_parent_domain_origin() {
        // MIK-11340.AUTH.1: the browser source has no confirmation step either.
        let host = host_of("https://gist.github.com").expect("host");
        let parent_only = br#"[{"origin_url": "https://github.com/", "username_value": "parent"}]"#;
        assert_eq!(first_matching_login(parent_only, &host), None);
    }

    #[test]
    fn bare_visited_host_is_an_exact_match() {
        let items = vec![details("hub", &["https://github.com/login"])];
        let expected = vec![("hub".to_owned(), HostCheck::Exact)];
        assert_eq!(ranked(items, "github.com"), expected);
    }

    #[test]
    fn debug_output_redacts_secrets() {
        let mut credential = OnePasswordAuth::credential_from(details("hub", &[]));
        credential.password = Some("hunter2".to_owned());
        credential.totp = Some("123456".to_owned());
        let host = host_of("github.com").expect("host");
        let item_id = "item-secret".to_owned();
        let login = SavedLogin::new(credential, HostCheck::Exact, host, item_id);
        let shown = format!("{login:?}");
        for secret in ["hunter2", "123456", "item-secret"] {
            assert!(!shown.contains(secret), "{shown}");
        }
    }

    #[test]
    fn public_suffix_items_do_not_match_subdomains() {
        assert!(!matches("https://github.io", "https://evil.github.io"));
        assert!(!matches("https://user.github.io", "https://bob.github.io"));
        assert!(matches("https://user.github.io", "https://user.github.io"));
    }

    #[test]
    fn ip_hosts_match_exactly() {
        assert!(matches("http://10.0.0.1", "http://10.0.0.1:8080"));
        assert!(!matches("http://110.0.0.1", "http://10.0.0.1"));
        assert!(!matches("http://10.0.0.10", "http://10.0.0.1"));
    }

    #[test]
    fn missing_host_yields_no_lookup() {
        assert_eq!(host_of(""), None);
        assert_eq!(host_of("https://"), None);
        assert_eq!(host_of("file:///etc/passwd"), None);
        assert_eq!(host_of("mailto:a@b.example"), None);
        assert_eq!(host_of("mailto:"), None);
        assert_eq!(host_of("login/page"), None);
        assert_eq!(host_of("tel:1234"), None);
        assert_eq!(host_of("sip:5060"), None);
        assert_eq!(
            host_of("github.com"),
            Some(url::Host::Domain("github.com".to_owned()))
        );
    }
}
