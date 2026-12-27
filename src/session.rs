// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Persistent named sessions for the `nab-mcp` server.
//!
//! A [`SessionStore`] holds up to [`MAX_SESSIONS`] named sessions. Each session
//! owns an isolated cookie store and a dedicated [`reqwest::Client`] built
//! against that store, so cookies set by `Set-Cookie` response headers are
//! automatically retained and sent on subsequent requests within the same
//! session.
//!
//! **Encrypted persistence**: on non-Windows platforms, named sessions are saved under
//! `~/.nab/sessions/<name>.json` as AES-256-GCM encrypted envelopes. The
//! per-file data key is derived with Argon2id from a locally generated master
//! secret stored at `~/.nab/session-key`. On Windows, sessions currently stay
//! in memory only until per-user ACL hardening is implemented.
//!
//! **LRU eviction**: when the in-memory store is full (32 sessions), the
//! least-recently-used session is flushed to disk before being dropped.
//! A session a caller still holds (a login running on it) is never evicted.
//!
//! **Cookie seeding**: when a `Cookie:` request header string is provided at
//! session creation, each `name=value` pair is stored for the seed URL's
//! host only (no subdomains), with `Path=/`, and `Secure` when the seed URL is
//! HTTPS. This lets browser cookies (extracted from Brave/Chrome/etc.)
//! bootstrap an authenticated session.
//!
//! # Example
//!
//! ```rust,no_run
//! use nab::session::SessionStore;
//! use nab::{AcceleratedClient, SafeRequestOptions};
//!
//! # async fn example() -> anyhow::Result<()> {
//! let store = SessionStore::new();
//! let entry = store.get_or_create("github", None, None).await?;
//! // Every hop is SSRF-checked and pinned; cookies persist automatically.
//! let client = AcceleratedClient::from_session(&entry)?;
//! let page = client
//!     .request_safe("https://github.com/", SafeRequestOptions::default())
//!     .await?;
//! # let _ = page;
//! # Ok(())
//! # }
//! ```

use std::fs;
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
#[cfg(test)]
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use aes_gcm::aead::{Aead, Generate, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use anyhow::{Context, Result, bail};
use argon2::{Algorithm, Argon2, Params, Version};
use cookie_store::{Cookie as StoredCookie, CookieStore as PersistentCookieStore};
use reqwest::Client;
use reqwest_cookie_store::CookieStoreMutex;
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;
use tokio::sync::RwLock;

use crate::fingerprint::{BrowserProfile, random_profile};

#[cfg(not(test))]
const NAB_STATE_DIR: &str = ".nab";
const SESSION_DIR_NAME: &str = "sessions";
const SESSION_KEY_FILE: &str = "session-key";
const SESSION_FILE_VERSION: u8 = 1;
const SESSION_CIPHER: &str = "aes-256-gcm";
const SESSION_KDF: &str = "argon2id";
const SESSION_KEY_LEN: usize = 32;
const SESSION_SALT_LEN: usize = 16;
const SESSION_NONCE_LEN: usize = 12;
const ARGON2_MEMORY_COST_KIB: u32 = 64 * 1024;
const ARGON2_TIME_COST: u32 = 3;
const ARGON2_PARALLELISM: u32 = 1;

/// Maximum number of concurrent named sessions held in memory.
pub const MAX_SESSIONS: usize = 32;

type SessionJar = CookieStoreMutex;

mod reseed;
mod reseed_put;
#[cfg(test)]
mod reseed_tests;
#[cfg(test)]
pub(crate) mod suffix_cases;
#[cfg(test)]
mod suffix_tests;

/// What a client writes cookies through. A `Set-Cookie` reaches the jar unless
/// its `Domain` is a public suffix, the header is not UTF-8, or the `Domain`
/// cannot be turned into a name (MIK-11536). A named session's clients and the
/// accelerated client's own jar use it.
pub(crate) struct SuffixGuarded<J>(pub(crate) Arc<J>);

impl<J: reqwest::cookie::CookieStore + 'static> reqwest::cookie::CookieStore for SuffixGuarded<J> {
    fn set_cookies(
        &self,
        cookie_headers: &mut dyn Iterator<Item = &reqwest::header::HeaderValue>,
        url: &url::Url,
    ) {
        let kept: Vec<&reqwest::header::HeaderValue> = cookie_headers
            .filter(|header| !bytes_set_suffix_domain(header.as_bytes()))
            .collect();
        reqwest::cookie::CookieStore::set_cookies(&*self.0, &mut kept.into_iter(), url);
    }

    fn cookies(&self, url: &url::Url) -> Option<reqwest::header::HeaderValue> {
        reqwest::cookie::CookieStore::cookies(&*self.0, url)
    }
}

/// Whether a cookie's `Domain` attribute must be refused: it is itself a public
/// suffix, ICANN or private (`co.uk`, `github.io`, `рф`, not `example.co.uk`),
/// or it cannot be canonicalised to a name at all (refused, not kept). The
/// name is put in its ASCII form first, so a U-label and its A-label
/// (`xn--p1ai`) are the same. A name the list lacks (`localhost`, an intranet
/// name) and an IP address are not suffixes.
pub(crate) fn is_public_suffix_domain(domain: &str) -> bool {
    match url::Host::parse(domain.trim_matches('.')) {
        Ok(url::Host::Domain(ascii)) => addr::parse_domain_name(&ascii)
            .is_ok_and(|name| name.root().is_none() && (name.is_icann() || name.is_private())),
        Ok(_) => false,
        Err(_) => true,
    }
}

/// Whether the bytes of a `Set-Cookie` header name a refused `Domain`. Bytes
/// that are not UTF-8 cannot be read and are refused. Any client's header type
/// can call this through `as_bytes`.
pub(crate) fn bytes_set_suffix_domain(bytes: &[u8]) -> bool {
    match std::str::from_utf8(bytes) {
        Ok(text) => text_sets_suffix_domain(text),
        Err(_) => true,
    }
}

/// [`bytes_set_suffix_domain`] for the text of the header.
fn text_sets_suffix_domain(text: &str) -> bool {
    cookie_store::RawCookie::parse(text)
        .ok()
        .and_then(|cookie| cookie.domain().map(str::to_owned))
        .is_some_and(|domain| is_public_suffix_domain(&domain))
}

/// A single named session: a dedicated HTTP client with its own cookie store
/// and a pinned browser fingerprint.
#[derive(Clone)]
pub struct SessionEntry {
    /// HTTP client built against this session's cookie store.
    client: Client,
    /// The browser fingerprint pinned at session creation.
    profile: BrowserProfile,
    /// Shared cookie store (also owned by `client`).
    jar: Arc<SessionJar>,
    /// Monotonic timestamp of the last access (for LRU eviction).
    last_used: Instant,
    /// Shared by every clone of this entry and by nothing else: while a
    /// caller holds a clone (a login running on the session), the count is
    /// above one and eviction leaves the entry in the store, so saving the
    /// session by name saves this entry.
    in_use: Arc<()>,
}

impl SessionEntry {
    /// The HTTP client built against this session's cookie store. It does not
    /// follow redirects: send through `AcceleratedClient::request_safe` (via
    /// `AcceleratedClient::from_session`), which approves each hop and pins it
    /// to the approved address on a direct connection (a request an environment
    /// proxy carries is approved but not pinned: the proxy resolves the host).
    #[must_use]
    pub fn client(&self) -> &Client {
        &self.client
    }

    /// The browser fingerprint pinned at session creation.
    #[must_use]
    pub fn profile(&self) -> &BrowserProfile {
        &self.profile
    }

    /// The cookie store shared with [`Self::client`].
    #[must_use]
    pub fn jar(&self) -> &Arc<SessionJar> {
        &self.jar
    }
}

/// Thread-safe store of named [`SessionEntry`] values with LRU eviction.
pub struct SessionStore {
    inner: Arc<RwLock<HashMap>>,
    /// Names whose saved file was in an older format and was discarded,
    /// until a caller takes the notice with [`SessionStore::take_discarded`].
    discarded: Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
}

/// Internal alias to keep the type tidy.
type HashMap = std::collections::HashMap<String, SessionEntry>;

#[derive(Debug, Serialize, Deserialize)]
struct PersistedSessionEnvelope {
    version: u8,
    cipher: String,
    kdf: String,
    salt_hex: String,
    nonce_hex: String,
    ciphertext_hex: String,
}

/// The payload format written now. Format 1 (files without the field) stored
/// seeded cookies for every subdomain and without `Secure`; such files are
/// discarded on load rather than trusted.
#[cfg_attr(windows, allow(dead_code))] // Windows keeps sessions in memory only.
const SESSION_FORMAT: u32 = 2;

fn legacy_session_format() -> u32 {
    1
}

#[derive(Debug, Serialize, Deserialize)]
struct PersistedSessionPayload {
    #[serde(default = "legacy_session_format")]
    format: u32,
    profile: BrowserProfile,
    cookies: Vec<StoredCookie<'static>>,
}

/// What a saved session file holds.
#[cfg_attr(windows, allow(dead_code))] // Windows keeps sessions in memory only.
enum StoredSession {
    Missing,
    /// An older format, not loaded; the session starts again.
    Discarded,
    Loaded(Box<SessionEntry>),
}

impl Default for SessionStore {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionStore {
    /// Create an empty store.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(RwLock::new(std::collections::HashMap::new())),
            discarded: Arc::default(),
        }
    }

    /// True once after `name`'s saved file was discarded for being in an
    /// older format, so the caller can tell the user to log in again.
    #[doc(hidden)]
    pub fn take_discarded(&self, name: &str) -> bool {
        self.discarded
            .lock()
            .is_ok_and(|mut names| names.remove(name))
    }

    /// The saved file for `name`, noting it when an older-format file was
    /// discarded.
    fn read_saved(&self, name: &str) -> Result<StoredSession> {
        Ok(self.note_discard(name, read_saved_session(name)?))
    }

    fn note_discard(&self, name: &str, stored: StoredSession) -> StoredSession {
        if matches!(stored, StoredSession::Discarded)
            && let Ok(mut names) = self.discarded.lock()
        {
            names.insert(name.to_owned());
        }
        stored
    }

    /// Return the session named `name`, creating it if it does not exist.
    ///
    /// `seed_cookies` — optional `Cookie:` header string (`"SID=abc; HSID=def"`)
    /// used to pre-populate the store. Only applied at *creation*; ignored on
    /// subsequent calls for the same session name.
    ///
    /// `seed_url` — the URL the seed cookies are stored for: its host only,
    /// with `Path=/`, and `Secure` when it is HTTPS. Defaults to
    /// `https://localhost/` when `None`.
    ///
    /// Returns an error if `name` fails validation or a persisted session cannot
    /// be decrypted/loaded.
    pub async fn get_or_create(
        &self,
        name: &str,
        seed_cookies: Option<&str>,
        seed_url: Option<&str>,
    ) -> Result<SessionEntry> {
        validate_session_name(name)?;

        {
            let mut map = self.inner.write().await;
            if let Some(entry) = map.get_mut(name) {
                entry.last_used = Instant::now();
                return Ok(entry.clone());
            }
        }

        if let StoredSession::Loaded(entry) = self.read_saved(name)? {
            let entry = *entry;
            let mut map = self.inner.write().await;
            if let Some(existing) = map.get_mut(name) {
                existing.last_used = Instant::now();
                return Ok(existing.clone());
            }
            map.insert(name.to_owned(), entry.clone());
            return Ok(entry);
        }

        let entry = build_session_entry(seed_cookies, seed_url)?;

        let mut map = self.inner.write().await;
        if let Some(existing) = map.get_mut(name) {
            existing.last_used = Instant::now();
            return Ok(existing.clone());
        }

        persist_session_entry(name, &entry)?;
        if map.len() >= MAX_SESSIONS {
            evict_lru(&mut map);
        }

        map.insert(name.to_owned(), entry.clone());
        Ok(entry)
    }

    /// Persist the current in-memory state of `name` to its encrypted session file.
    pub async fn persist(&self, name: &str) -> Result<()> {
        validate_session_name(name)?;
        let entry = {
            let map = self.inner.read().await;
            map.get(name)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("No active session named '{name}'"))?
        };
        persist_session_entry(name, &entry)
    }

    /// Update `last_used` for an existing session; no-op if not found.
    pub async fn touch(&self, name: &str) {
        let mut map = self.inner.write().await;
        if let Some(entry) = map.get_mut(name) {
            entry.last_used = Instant::now();
        }
    }

    /// Number of active sessions (for tests / diagnostics).
    pub async fn len(&self) -> usize {
        self.inner.read().await.len()
    }

    /// True when the store has no sessions.
    pub async fn is_empty(&self) -> bool {
        self.inner.read().await.is_empty()
    }

    /// True when a session with the given name currently exists in memory.
    pub async fn contains(&self, name: &str) -> bool {
        self.inner.read().await.contains_key(name)
    }
}

/// Return the on-disk session directory (`~/.nab/sessions`).
pub fn get_session_dir() -> Result<PathBuf> {
    Ok(session_dir_for_state_dir(&nab_state_dir()?))
}

// ─── Internal helpers ────────────────────────────────────────────────────────

/// Validate a session name: 1-64 chars, ASCII alphanumeric + `-` + `_` only.
pub(crate) fn validate_session_name(name: &str) -> Result<()> {
    if name.is_empty() || name.len() > 64 {
        bail!(
            "session name must be 1-64 characters, got {} chars",
            name.len()
        );
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        bail!(
            "session name must contain only alphanumeric characters, hyphens, or underscores: \
             '{name}'"
        );
    }
    Ok(())
}

#[cfg(test)]
static TEST_STATE_DIR: LazyLock<PathBuf> = LazyLock::new(|| {
    std::env::temp_dir().join(format!(
        "nab-session-tests-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system time should be after unix epoch")
            .as_nanos()
    ))
});

#[cfg(not(test))]
fn nab_state_dir() -> Result<PathBuf> {
    if let Some(override_dir) = std::env::var_os("NAB_STATE_DIR") {
        return Ok(PathBuf::from(override_dir));
    }

    let home = dirs::home_dir().context("Could not find home directory")?;
    Ok(home.join(NAB_STATE_DIR))
}

#[cfg(test)]
fn nab_state_dir() -> Result<PathBuf> {
    Ok(TEST_STATE_DIR.clone())
}

fn session_dir_for_state_dir(state_dir: &Path) -> PathBuf {
    state_dir.join(SESSION_DIR_NAME)
}

fn session_file_path(session_dir: &Path, name: &str) -> PathBuf {
    session_dir.join(format!("{name}.json"))
}

fn session_key_path(state_dir: &Path) -> PathBuf {
    state_dir.join(SESSION_KEY_FILE)
}

fn session_aad(name: &str) -> String {
    format!("nab-session:{name}:v{SESSION_FILE_VERSION}")
}

fn ensure_private_dir(path: &Path) -> Result<()> {
    fs::create_dir_all(path)
        .with_context(|| format!("Failed to create directory '{}'", path.display()))?;
    #[cfg(unix)]
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).with_context(|| {
        format!(
            "Failed to tighten directory permissions on '{}'",
            path.display()
        )
    })?;
    Ok(())
}

fn ensure_private_file(path: &Path) -> Result<()> {
    #[cfg(unix)]
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
        .with_context(|| format!("Failed to tighten file permissions on '{}'", path.display()))?;
    Ok(())
}

fn read_master_secret_file(key_path: &Path) -> Result<[u8; SESSION_KEY_LEN]> {
    let secret =
        fs::read(key_path).with_context(|| format!("Failed to read '{}'", key_path.display()))?;
    anyhow::ensure!(
        secret.len() == SESSION_KEY_LEN,
        "Session master key at '{}' must be {} bytes, got {}",
        key_path.display(),
        SESSION_KEY_LEN,
        secret.len()
    );
    ensure_private_file(key_path)?;
    let mut out = [0u8; SESSION_KEY_LEN];
    out.copy_from_slice(&secret);
    Ok(out)
}

fn load_or_create_master_secret_in(state_dir: &Path) -> Result<[u8; SESSION_KEY_LEN]> {
    ensure_private_dir(state_dir)?;
    let key_path = session_key_path(state_dir);

    if key_path.exists() {
        return read_master_secret_file(&key_path);
    }

    // AES-256-GCM master secret: filled from the OS CSPRNG via aead 0.6 `Generate`
    // (getrandom-backed). Same 32-byte key material as before; no crypto change.
    let secret: [u8; SESSION_KEY_LEN] = Generate::generate();

    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);

    match options.open(&key_path) {
        Ok(mut file) => {
            file.write_all(&secret)?;
            file.flush()?;
            file.sync_all()?;
            ensure_private_file(&key_path)?;
            Ok(secret)
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            read_master_secret_file(&key_path)
        }
        Err(error) => {
            Err(error).with_context(|| format!("Failed to create '{}'", key_path.display()))
        }
    }
}

fn derive_session_key(master_secret: &[u8], salt: &[u8]) -> Result<[u8; SESSION_KEY_LEN]> {
    let params = Params::new(
        ARGON2_MEMORY_COST_KIB,
        ARGON2_TIME_COST,
        ARGON2_PARALLELISM,
        Some(SESSION_KEY_LEN),
    )
    .map_err(|e| anyhow::anyhow!("Invalid Argon2id session key parameters: {e}"))?;
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);

    let mut key = [0u8; SESSION_KEY_LEN];
    argon2
        .hash_password_into(master_secret, salt, &mut key)
        .map_err(|e| anyhow::anyhow!("Argon2id session key derivation failed: {e}"))?;
    Ok(key)
}

fn decode_fixed_hex<const N: usize>(label: &str, value: &str) -> Result<[u8; N]> {
    let decoded = hex::decode(value).with_context(|| format!("Failed to decode {label} hex"))?;
    anyhow::ensure!(
        decoded.len() == N,
        "{label} must decode to {N} bytes, got {}",
        decoded.len()
    );
    let mut out = [0u8; N];
    out.copy_from_slice(&decoded);
    Ok(out)
}

fn encrypt_session_payload(
    name: &str,
    payload: &PersistedSessionPayload,
    state_dir: &Path,
) -> Result<PersistedSessionEnvelope> {
    let master_secret = load_or_create_master_secret_in(state_dir)?;

    let salt: [u8; SESSION_SALT_LEN] = Generate::generate();
    let key = derive_session_key(&master_secret, &salt)?;

    let nonce: [u8; SESSION_NONCE_LEN] = Generate::generate();

    let cipher = Aes256Gcm::new_from_slice(&key)
        .map_err(|e| anyhow::anyhow!("AES-256-GCM key setup failed: {e}"))?;
    let plaintext =
        serde_json::to_vec(payload).context("Failed to serialize session payload to JSON")?;
    let ciphertext = cipher
        .encrypt(
            &Nonce::from(nonce),
            Payload {
                msg: &plaintext,
                aad: session_aad(name).as_bytes(),
            },
        )
        .map_err(|_| anyhow::anyhow!("AES-256-GCM session encryption failed"))?;

    Ok(PersistedSessionEnvelope {
        version: SESSION_FILE_VERSION,
        cipher: SESSION_CIPHER.to_string(),
        kdf: SESSION_KDF.to_string(),
        salt_hex: hex::encode(salt),
        nonce_hex: hex::encode(nonce),
        ciphertext_hex: hex::encode(ciphertext),
    })
}

fn decrypt_session_payload(
    name: &str,
    envelope: &PersistedSessionEnvelope,
    state_dir: &Path,
) -> Result<PersistedSessionPayload> {
    anyhow::ensure!(
        envelope.version == SESSION_FILE_VERSION,
        "Unsupported session file version {} (expected {})",
        envelope.version,
        SESSION_FILE_VERSION
    );
    anyhow::ensure!(
        envelope.cipher == SESSION_CIPHER,
        "Unsupported session cipher '{}' (expected '{}')",
        envelope.cipher,
        SESSION_CIPHER
    );
    anyhow::ensure!(
        envelope.kdf == SESSION_KDF,
        "Unsupported session KDF '{}' (expected '{}')",
        envelope.kdf,
        SESSION_KDF
    );

    let salt = decode_fixed_hex::<SESSION_SALT_LEN>("session salt", &envelope.salt_hex)?;
    let nonce = decode_fixed_hex::<SESSION_NONCE_LEN>("session nonce", &envelope.nonce_hex)?;
    let ciphertext =
        hex::decode(&envelope.ciphertext_hex).context("Failed to decode session ciphertext hex")?;

    let master_secret = load_or_create_master_secret_in(state_dir)?;
    let key = derive_session_key(&master_secret, &salt)?;
    let cipher = Aes256Gcm::new_from_slice(&key)
        .map_err(|e| anyhow::anyhow!("AES-256-GCM key setup failed: {e}"))?;
    let plaintext = cipher
        .decrypt(
            &Nonce::from(nonce),
            Payload {
                msg: &ciphertext,
                aad: session_aad(name).as_bytes(),
            },
        )
        .map_err(|_| anyhow::anyhow!("AES-256-GCM session decryption failed"))?;

    serde_json::from_slice(&plaintext).context("Failed to deserialize decrypted session payload")
}

/// The one place a session's reqwest client is built; a credential twin
/// starts from the same builder ([`session_client_builder`]), so it cannot
/// differ in anything but its per-hop route. No session client follows redirects: a request on a
/// session goes through `AcceleratedClient::request_safe`, which approves
/// and pins every hop (MIK-11286), so a caller that skips it gets the 3xx,
/// never an unchecked hop.
fn build_reqwest_client(profile: &BrowserProfile, jar: Arc<SessionJar>) -> Result<Client> {
    session_client_builder(profile, jar)
        .build()
        .context("Failed to build session reqwest client")
}

/// The session's reqwest builder before it is built: its profile, TLS and
/// cookie store. A twin routes it per hop (proxy and pin) before building.
pub(crate) fn session_client_builder(
    profile: &BrowserProfile,
    jar: Arc<SessionJar>,
) -> reqwest::ClientBuilder {
    crate::tls::reqwest_builder(crate::tls::Alpn::Http1And2)
        .pool_max_idle_per_host(5)
        .pool_idle_timeout(Duration::from_secs(90))
        .tcp_keepalive(Duration::from_mins(1))
        .tcp_nodelay(true)
        .brotli(true)
        .zstd(true)
        .gzip(true)
        .deflate(true)
        .default_headers(profile.to_headers())
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .http2_adaptive_window(true)
        .cookie_provider(Arc::new(SuffixGuarded(jar)))
}

/// Build a new [`SessionEntry`] with an optional seed cookie string.
fn build_session_entry(seed_cookies: Option<&str>, seed_url: Option<&str>) -> Result<SessionEntry> {
    let jar = Arc::new(SessionJar::new(PersistentCookieStore::default()));
    let profile = random_profile();

    if let Some(cookie_str) = seed_cookies {
        seed_jar(&jar, cookie_str, seed_url)?;
    }

    let client = build_reqwest_client(&profile, Arc::clone(&jar))?;
    Ok(SessionEntry {
        client,
        profile,
        jar,
        last_used: Instant::now(),
        in_use: Arc::default(),
    })
}

/// Build an isolated, non-persisted session entry for one-off call flows.
#[doc(hidden)]
pub fn build_transient_entry(
    seed_cookies: Option<&str>,
    seed_url: Option<&str>,
) -> Result<SessionEntry> {
    build_session_entry(seed_cookies, seed_url)
}

#[cfg(all(not(test), not(windows)))]
fn persist_session_entry(name: &str, entry: &SessionEntry) -> Result<()> {
    let state_dir = nab_state_dir()?;
    persist_session_entry_in(name, entry, &state_dir)
}

#[cfg(any(test, windows))]
fn persist_session_entry(_name: &str, _entry: &SessionEntry) -> Result<()> {
    Ok(())
}

#[cfg(not(windows))]
fn persist_session_entry_in(name: &str, entry: &SessionEntry, state_dir: &Path) -> Result<()> {
    write_session_in(name, entry, state_dir, SESSION_FORMAT)
}

/// Test support: write `entry` as nab versions before format 2 did.
#[cfg(all(test, not(windows)))]
fn write_legacy_session_for_test(name: &str, entry: &SessionEntry, state_dir: &Path) {
    write_session_in(name, entry, state_dir, legacy_session_format()).unwrap();
}

/// Test hook: code a test runs inside `write_session_in`, between the cookie
/// snapshot and the file replace, keyed by session name so parallel tests
/// that save other names are not affected.
#[cfg(all(test, not(windows)))]
type SaveHook = Arc<dyn Fn() + Send + Sync>;

#[cfg(all(test, not(windows)))]
static SAVE_HOOKS: LazyLock<std::sync::Mutex<std::collections::HashMap<String, SaveHook>>> =
    LazyLock::new(Default::default);

#[cfg(all(test, not(windows)))]
fn run_after_snapshot_hook(name: &str) {
    let hook = SAVE_HOOKS.lock().unwrap().get(name).cloned();
    if let Some(hook) = hook {
        hook();
    }
}

/// One lock per session name, so two saves of the same name cannot take their
/// snapshots in one order and replace the file in the other (MIK-11322). The
/// map gains one small entry per distinct session name, so it is bounded by
/// the names in use and is not pruned. It serialises saves within this
/// process only: a second process writing the same session file is out of
/// scope. The section never awaits, so a std mutex is safe; saves of
/// different names do not wait on each other. The locks guard ordering only
/// and hold no state, so a poisoned one is simply taken over.
#[cfg(not(windows))]
static SAVE_LOCKS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, Arc<std::sync::Mutex<()>>>>,
> = std::sync::LazyLock::new(Default::default);

#[cfg(not(windows))]
fn write_session_in(name: &str, entry: &SessionEntry, state_dir: &Path, format: u32) -> Result<()> {
    validate_session_name(name)?;
    let name_lock = SAVE_LOCKS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .entry(name.to_owned())
        .or_default()
        .clone();
    let _saving = name_lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    ensure_private_dir(state_dir)?;
    let session_dir = session_dir_for_state_dir(state_dir);
    ensure_private_dir(&session_dir)?;

    let cookies = {
        let store = entry
            .jar
            .lock()
            .map_err(|_| anyhow::anyhow!("session cookie store lock poisoned"))?;
        store
            .iter_any()
            .filter(|cookie| !cookie.is_expired())
            .cloned()
            .collect::<Vec<_>>()
    };
    #[cfg(all(test, not(windows)))]
    run_after_snapshot_hook(name);
    let payload = PersistedSessionPayload {
        format,
        profile: entry.profile.clone(),
        cookies,
    };
    let envelope = encrypt_session_payload(name, &payload, state_dir)?;
    let serialized =
        serde_json::to_vec_pretty(&envelope).context("Failed to serialize session envelope")?;

    let session_path = session_file_path(&session_dir, name);
    let mut tmp = NamedTempFile::new_in(&session_dir)
        .with_context(|| format!("Failed to create temp file in '{}'", session_dir.display()))?;
    tmp.write_all(&serialized)?;
    tmp.write_all(b"\n")?;
    tmp.flush()?;
    ensure_private_file(tmp.path())?;
    tmp.as_file().sync_all()?;
    tmp.persist(&session_path)
        .with_context(|| format!("Failed to persist '{}'", session_path.display()))?;
    ensure_private_file(&session_path)?;
    Ok(())
}

#[cfg(windows)]
fn persist_session_entry_in(_name: &str, _entry: &SessionEntry, _state_dir: &Path) -> Result<()> {
    Ok(())
}

#[cfg(all(not(test), not(windows)))]
fn read_saved_session(name: &str) -> Result<StoredSession> {
    let state_dir = nab_state_dir()?;
    read_session_in(name, &state_dir)
}

#[cfg(any(test, windows))]
fn read_saved_session(_name: &str) -> Result<StoredSession> {
    Ok(StoredSession::Missing)
}

/// Test support: the saved session, or `None` when missing or discarded.
#[cfg(all(test, not(windows)))]
fn load_session_entry_in(name: &str, state_dir: &Path) -> Result<Option<SessionEntry>> {
    Ok(match read_session_in(name, state_dir)? {
        StoredSession::Loaded(entry) => Some(*entry),
        StoredSession::Missing | StoredSession::Discarded => None,
    })
}

#[cfg(not(windows))]
fn read_session_in(name: &str, state_dir: &Path) -> Result<StoredSession> {
    validate_session_name(name)?;
    let session_dir = session_dir_for_state_dir(state_dir);
    let session_path = session_file_path(&session_dir, name);
    if !session_path.exists() {
        return Ok(StoredSession::Missing);
    }

    let envelope_bytes = fs::read(&session_path)
        .with_context(|| format!("Failed to read '{}'", session_path.display()))?;
    let envelope: PersistedSessionEnvelope = serde_json::from_slice(&envelope_bytes)
        .with_context(|| format!("Failed to parse '{}'", session_path.display()))?;
    let payload = decrypt_session_payload(name, &envelope, state_dir)?;
    if payload.format < SESSION_FORMAT {
        tracing::warn!(
            "Session '{name}' was saved by an older nab with too widely scoped cookies; \
             discarding it, log in again"
        );
        return Ok(StoredSession::Discarded);
    }
    let cookie_store = PersistentCookieStore::from_cookies(
        payload
            .cookies
            .into_iter()
            .map(Ok::<StoredCookie<'static>, anyhow::Error>),
        false,
    )
    .context("Failed to rebuild session cookie store from persisted payload")?;

    let jar = Arc::new(SessionJar::new(cookie_store));
    let client = build_reqwest_client(&payload.profile, Arc::clone(&jar))?;
    Ok(StoredSession::Loaded(Box::new(SessionEntry {
        client,
        profile: payload.profile,
        jar,
        last_used: Instant::now(),
        in_use: Arc::default(),
    })))
}

#[cfg(all(test, windows))]
fn load_session_entry_in(_name: &str, _state_dir: &Path) -> Result<Option<SessionEntry>> {
    Ok(None)
}

/// Test support: `entry` written under `name` to `state_dir` and read back,
/// as a named session is after a restart.
#[cfg(all(test, not(windows)))]
pub(crate) fn reloaded_for_test(
    name: &str,
    entry: &SessionEntry,
    state_dir: &Path,
) -> SessionEntry {
    persist_session_entry_in(name, entry, state_dir).unwrap();
    load_session_entry_in(name, state_dir)
        .unwrap()
        .expect("the session just written")
}

/// Add a `Cookie:` header string to `jar` for the seed URL, through
/// [`import_cookie_header`]; without a seed URL, for `https://localhost/`.
#[allow(clippy::unnecessary_wraps)] // Callers and tests use `?`/`unwrap`.
fn seed_jar(jar: &SessionJar, cookie_str: &str, seed_url: Option<&str>) -> Result<()> {
    let url_str = seed_url.unwrap_or("https://localhost/");
    let Ok(url) = url_str.parse::<url::Url>() else {
        return Ok(());
    };
    import_cookie_header(jar, cookie_str, &url);
    Ok(())
}

/// Add the `name=value` pairs of a `Cookie:` header value (`"a=1; b=2"`) to
/// `store` for `url`: the one rule for cookies supplied up front, whether
/// seeded into a session or given to a login.
///
/// - Host-only (no `Domain`): sent to `url`'s host only, never to its
///   subdomains or other hosts.
/// - `Path=/`: a `Cookie:` header carries no path, and the cookies come from
///   a browser session for the whole site, so a cookie supplied for a login
///   page still reaches the form's action on another path.
/// - `Secure` when `url` is HTTPS: never sent over plain HTTP afterwards.
///
/// Merge rule: pairs are stored in order, so of repeated names the last
/// wins; a supplied pair replaces a stored cookie with the same name, host
/// and path, and a cookie the site sets later replaces it in turn.
pub(crate) fn import_cookie_header(
    store: &dyn reqwest::cookie::CookieStore,
    cookie_header: &str,
    url: &url::Url,
) {
    let secure = if url.scheme() == "https" {
        "; Secure"
    } else {
        ""
    };
    let values: Vec<reqwest::header::HeaderValue> = cookie_header
        .split(';')
        .map(str::trim)
        .filter(|pair| pair.contains('='))
        .filter_map(|pair| format!("{pair}; Path=/{secure}").parse().ok())
        .collect();
    store.set_cookies(&mut values.iter(), url);
}

/// Remove the session with the oldest `last_used` timestamp from `map`,
/// among those no caller holds. When every session is held, none is removed
/// and the store is over [`MAX_SESSIONS`] until one is released and a later
/// eviction runs.
fn evict_lru(map: &mut HashMap) {
    let lru_key = map
        .iter()
        .filter(|(_, value)| Arc::strong_count(&value.in_use) == 1)
        .min_by_key(|(_, value)| value.last_used)
        .map(|(key, _)| key.clone());

    if let Some(key) = lru_key {
        map.remove(&key);
    }
}

// ─── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use reqwest::cookie::CookieStore as _;

    // ── name validation ──────────────────────────────────────────────────────

    #[test]
    fn validate_name_accepts_alphanumeric() {
        assert!(validate_session_name("abc123").is_ok());
    }

    #[test]
    fn validate_name_accepts_hyphens_and_underscores() {
        assert!(validate_session_name("my-session_v2").is_ok());
    }

    #[test]
    fn validate_name_accepts_single_char() {
        assert!(validate_session_name("a").is_ok());
    }

    #[test]
    fn validate_name_accepts_64_chars() {
        let name = "a".repeat(64);
        assert!(validate_session_name(&name).is_ok());
    }

    #[test]
    fn validate_name_rejects_empty() {
        let err = validate_session_name("").unwrap_err();
        assert!(err.to_string().contains("1-64"));
    }

    #[test]
    fn validate_name_rejects_65_chars() {
        let name = "a".repeat(65);
        let err = validate_session_name(&name).unwrap_err();
        assert!(err.to_string().contains("65 chars"));
    }

    #[test]
    fn validate_name_rejects_slash() {
        let err = validate_session_name("../../etc").unwrap_err();
        assert!(err.to_string().contains("alphanumeric"));
    }

    #[test]
    fn validate_name_rejects_dot() {
        assert!(validate_session_name("session.name").is_err());
    }

    #[test]
    fn validate_name_rejects_space() {
        assert!(validate_session_name("my session").is_err());
    }

    #[test]
    fn validate_name_rejects_at_sign() {
        assert!(validate_session_name("user@host").is_err());
    }

    // ── session creation ─────────────────────────────────────────────────────

    #[tokio::test]
    async fn get_or_create_creates_new_session() {
        let store = SessionStore::new();
        let entry = store.get_or_create("test", None, None).await.unwrap();
        assert_ne!(entry.profile.user_agent, "");
    }

    #[tokio::test]
    async fn get_or_create_returns_same_session_on_repeat_call() {
        let store = SessionStore::new();
        let _e1 = store.get_or_create("s1", None, None).await.unwrap();
        let _e2 = store.get_or_create("s1", None, None).await.unwrap();
        // Store should still have exactly one entry.
        assert_eq!(store.len().await, 1);
    }

    #[tokio::test]
    async fn get_or_create_different_names_gives_different_jars() {
        let store = SessionStore::new();
        let e1 = store.get_or_create("s1", None, None).await.unwrap();
        let e2 = store.get_or_create("s2", None, None).await.unwrap();
        // Two distinct Arc pointers means different jars.
        assert!(!Arc::ptr_eq(&e1.jar, &e2.jar));
        assert_eq!(store.len().await, 2);
    }

    #[tokio::test]
    async fn get_or_create_invalid_name_returns_error() {
        let store = SessionStore::new();
        assert!(store.get_or_create("bad name", None, None).await.is_err());
        assert!(store.get_or_create("", None, None).await.is_err());
        assert!(store.get_or_create("../../etc", None, None).await.is_err());
    }

    // ── LRU eviction ────────────────────────────────────────────────────────

    #[tokio::test]
    async fn lru_eviction_at_capacity() {
        let store = SessionStore::new();

        // Fill to capacity.
        for i in 0..MAX_SESSIONS {
            store
                .get_or_create(&format!("session-{i}"), None, None)
                .await
                .unwrap();
        }
        assert_eq!(store.len().await, MAX_SESSIONS);

        // The first session is now the least-recently-used.
        // Creating a new one should evict it.
        store
            .get_or_create("new-session", None, None)
            .await
            .unwrap();
        assert_eq!(store.len().await, MAX_SESSIONS);
        assert!(!store.contains("session-0").await);
        assert!(store.contains("new-session").await);
    }

    #[tokio::test]
    async fn lru_eviction_preserves_recently_touched_session() {
        let store = SessionStore::new();

        // Fill to capacity.
        for i in 0..MAX_SESSIONS {
            store
                .get_or_create(&format!("session-{i}"), None, None)
                .await
                .unwrap();
        }

        // Touch session-0 so it is no longer LRU.
        // We need a brief pause to ensure the timestamp ordering is stable.
        tokio::time::sleep(Duration::from_millis(1)).await;
        store.touch("session-0").await;

        // session-1 is now the LRU (it was created right after session-0 and
        // has not been touched since).
        store.get_or_create("evict-test", None, None).await.unwrap();
        assert_eq!(store.len().await, MAX_SESSIONS);
        assert!(
            store.contains("session-0").await,
            "session-0 should survive"
        );
        assert!(
            !store.contains("session-1").await,
            "session-1 should be evicted"
        );
    }

    #[tokio::test]
    async fn lru_eviction_skips_a_session_a_caller_still_holds() {
        let store = SessionStore::new();
        let held = store.get_or_create("held-lru", None, None).await.unwrap();
        tokio::time::sleep(Duration::from_millis(1)).await;
        for i in 1..MAX_SESSIONS {
            store
                .get_or_create(&format!("held-lru-{i}"), None, None)
                .await
                .unwrap();
        }

        // `held-lru` is the least recently used, but a login still holds it.
        store
            .get_or_create("held-lru-new", None, None)
            .await
            .unwrap();

        assert!(store.contains("held-lru").await, "a held session survives");
        assert!(
            !store.contains("held-lru-1").await,
            "the oldest session nobody holds goes instead"
        );
        // Saving by name saves the very entry the caller holds.
        let stored = store.get_or_create("held-lru", None, None).await.unwrap();
        assert!(Arc::ptr_eq(stored.jar(), held.jar()));
        store.persist("held-lru").await.unwrap();
    }

    // ── touch ────────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn touch_updates_last_used() {
        let store = SessionStore::new();
        store.get_or_create("s", None, None).await.unwrap();

        let before = {
            let map = store.inner.read().await;
            map["s"].last_used
        };

        tokio::time::sleep(Duration::from_millis(2)).await;
        store.touch("s").await;

        let after = {
            let map = store.inner.read().await;
            map["s"].last_used
        };

        assert!(after > before, "last_used should advance after touch");
    }

    #[tokio::test]
    async fn touch_on_nonexistent_session_is_noop() {
        let store = SessionStore::new();
        // Should not panic.
        store.touch("does-not-exist").await;
        assert!(store.is_empty().await);
    }

    // ── cookie seeding ───────────────────────────────────────────────────────

    #[cfg(not(windows))]
    #[test]
    fn r2_a_session_saved_by_an_older_nab_is_discarded() {
        let state = tempfile::tempdir().unwrap();
        let entry = build_session_entry(Some("sid=1"), Some("https://a.example/login")).unwrap();
        // Written the way nab versions before format 2 wrote sessions.
        write_legacy_session_for_test("old-format", &entry, state.path());

        assert!(
            load_session_entry_in("old-format", state.path())
                .unwrap()
                .is_none()
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn r2_a_reloaded_session_keeps_host_only_secure_cookies() {
        let state = tempfile::tempdir().unwrap();
        let entry = build_session_entry(Some("sid=1"), Some("https://a.example/login")).unwrap();
        persist_session_entry_in("new-format", &entry, state.path()).unwrap();

        let loaded = load_session_entry_in("new-format", state.path()).unwrap();
        let loaded = loaded.expect("the session just written");
        let sent = |u: &str| loaded.jar.cookies(&u.parse().unwrap()).is_some();
        assert!(sent("https://a.example/x"));
        assert!(!sent("http://a.example/x"));
        assert!(!sent("https://sub.a.example/x"));
    }

    #[cfg(not(windows))]
    #[test]
    fn a_discarded_session_is_reported_once() {
        let state = tempfile::tempdir().unwrap();
        let entry = build_session_entry(None, None).unwrap();
        write_legacy_session_for_test("old", &entry, state.path());
        let store = SessionStore::new();

        let stored = read_session_in("old", state.path()).unwrap();
        assert!(matches!(
            store.note_discard("old", stored),
            StoredSession::Discarded
        ));

        assert!(store.take_discarded("old"));
        assert!(!store.take_discarded("old"));
    }

    #[test]
    fn round468_seeded_https_cookies_never_go_over_plain_http() {
        let jar = SessionJar::new(PersistentCookieStore::default());
        seed_jar(&jar, "sid=1", Some("https://a.example/login")).unwrap();
        let sent = |u: &str| jar.cookies(&u.parse().unwrap()).is_some();
        assert!(sent("https://a.example/session"));
        assert!(!sent("http://a.example/session"));
    }

    #[test]
    fn round468_seeded_cookies_stay_on_their_own_host() {
        let jar = SessionJar::new(PersistentCookieStore::default());
        seed_jar(&jar, "sid=1", Some("https://a.example/login")).unwrap();
        let sent = |u: &str| jar.cookies(&u.parse().unwrap()).is_some();
        assert!(sent("https://a.example/other"));
        assert!(!sent("https://sub.a.example/other"));
    }

    #[test]
    fn supplied_cookies_replace_stored_ones_and_site_updates_replace_them() {
        let jar = SessionJar::new(PersistentCookieStore::default());
        let url: url::Url = "https://a.example/login".parse().unwrap();
        let sent = || jar.cookies(&url).unwrap().to_str().unwrap().to_owned();
        import_cookie_header(&jar, "s=old", &url);
        // A supplied pair replaces the stored cookie; of repeats, the last wins.
        import_cookie_header(&jar, "s=new; t=1; t=2", &url);
        let mut pairs: Vec<String> = sent().split("; ").map(str::to_owned).collect();
        pairs.sort();
        assert_eq!(pairs, ["s=new", "t=2"]);
        // A cookie the site sets later replaces the supplied one.
        let update = reqwest::header::HeaderValue::from_static("s=site; Path=/; Secure");
        jar.set_cookies(&mut std::iter::once(&update), &url);
        assert!(sent().contains("s=site"), "{}", sent());
        assert!(!sent().contains("s=new"), "{}", sent());
    }

    #[test]
    fn seed_jar_populates_from_cookie_header() {
        let jar = SessionJar::new(PersistentCookieStore::default());
        let url: url::Url = "https://example.com/path".parse().unwrap();
        seed_jar(&jar, "SID=abc; HSID=def", Some("https://example.com/path")).unwrap();

        // Verify the jar returns cookies for the seeded domain.
        let headers = jar.cookies(&url);
        assert!(headers.is_some(), "jar should have cookies for example.com");
        let hdr = headers.unwrap().to_str().unwrap().to_string();
        assert!(hdr.contains("SID=abc") || hdr.contains("HSID=def"));
    }

    #[test]
    fn seed_jar_handles_single_cookie() {
        let jar = SessionJar::new(PersistentCookieStore::default());
        seed_jar(&jar, "token=xyz", Some("https://api.example.com/")).unwrap();

        let url: url::Url = "https://api.example.com/endpoint".parse().unwrap();
        let headers = jar.cookies(&url);
        assert!(headers.is_some());
    }

    #[test]
    fn seed_jar_ignores_empty_pairs() {
        // Should not panic on malformed/empty input.
        let jar = SessionJar::new(PersistentCookieStore::default());
        seed_jar(&jar, "; ; ;", Some("https://example.com/")).unwrap();
        // No crash = pass.
    }

    #[test]
    fn seed_jar_ignores_pairs_without_equals() {
        let jar = SessionJar::new(PersistentCookieStore::default());
        seed_jar(&jar, "notavalidcookie", Some("https://example.com/")).unwrap();
        // No crash = pass.
    }

    #[test]
    fn seed_jar_uses_localhost_for_invalid_url() {
        // Should not panic even if seed_url is garbage.
        let jar = SessionJar::new(PersistentCookieStore::default());
        seed_jar(&jar, "a=b", Some("not-a-url")).unwrap();
        // No crash = pass.
    }

    #[test]
    fn seed_jar_with_no_seed_url_uses_localhost() {
        let jar = SessionJar::new(PersistentCookieStore::default());
        seed_jar(&jar, "a=b", None).unwrap();
        // No crash = pass.
    }

    // ── concurrent access ────────────────────────────────────────────────────

    #[tokio::test]
    async fn concurrent_get_or_create_is_safe() {
        use std::sync::Arc;

        let store = Arc::new(SessionStore::new());
        let mut handles = Vec::new();

        for i in 0..20 {
            let store_clone = Arc::clone(&store);
            handles.push(tokio::spawn(async move {
                store_clone
                    .get_or_create(&format!("concurrent-{i}"), None, None)
                    .await
                    .unwrap();
            }));
        }

        for h in handles {
            h.await.unwrap();
        }

        assert_eq!(store.len().await, 20);
    }

    #[tokio::test]
    async fn concurrent_same_session_name_creates_exactly_one() {
        use std::sync::Arc;

        let store = Arc::new(SessionStore::new());
        let mut handles = Vec::new();

        for _ in 0..10 {
            let store_clone = Arc::clone(&store);
            handles.push(tokio::spawn(async move {
                store_clone
                    .get_or_create("shared", None, None)
                    .await
                    .unwrap();
            }));
        }

        for h in handles {
            h.await.unwrap();
        }

        assert_eq!(store.len().await, 1);
    }

    // ── contains / is_empty helpers ──────────────────────────────────────────

    #[tokio::test]
    async fn is_empty_true_when_no_sessions() {
        let store = SessionStore::new();
        assert!(store.is_empty().await);
    }

    #[tokio::test]
    async fn contains_false_for_unknown_session() {
        let store = SessionStore::new();
        assert!(!store.contains("ghost").await);
    }

    #[tokio::test]
    async fn contains_true_after_creation() {
        let store = SessionStore::new();
        store.get_or_create("present", None, None).await.unwrap();
        assert!(store.contains("present").await);
    }

    // ── build_session_entry ──────────────────────────────────────────────────

    #[test]
    fn build_session_entry_without_seed_cookies_succeeds() {
        let entry = build_session_entry(None, None).unwrap();
        assert_ne!(entry.profile.user_agent, "");
    }

    #[test]
    fn build_session_entry_with_seed_cookies_succeeds() {
        let entry =
            build_session_entry(Some("sid=abc; token=xyz"), Some("https://example.com/")).unwrap();
        assert_ne!(entry.profile.user_agent, "");
        // Jar should have content for the seeded domain.
        let url: url::Url = "https://example.com/".parse().unwrap();
        assert!(entry.jar.cookies(&url).is_some());
    }

    // ── encrypted persistence ────────────────────────────────────────────────

    /// Lets a stalled writer go when dropped, so a failed assertion or a
    /// panic in a test never leaves a save thread waiting.
    #[cfg(not(windows))]
    struct Release(std::sync::mpsc::Sender<()>);

    #[cfg(not(windows))]
    impl Drop for Release {
        fn drop(&mut self) {
            let _ = self.0.send(());
        }
    }

    /// How long any wait in these tests may last before it counts as a
    /// deadlock. Never the thing under test: a save of another name must
    /// finish while the stalled one is held, however slow the machine is.
    #[cfg(not(windows))]
    const DEADLOCK_GUARD: Duration = Duration::from_secs(120);

    /// Stall the calling save until released, for at most the deadlock guard.
    #[cfg(not(windows))]
    fn pause_until_released(
        paused: &std::sync::mpsc::Sender<()>,
        release: &std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
    ) {
        paused.send(()).unwrap();
        release
            .lock()
            .unwrap()
            .recv_timeout(DEADLOCK_GUARD)
            .expect("the stalled save was never released");
    }

    /// MIK-11322.SAVE.2: a save of one name stalled mid-way does not hold up
    /// the save of another name.
    #[cfg(not(windows))]
    #[test]
    fn mik11322_save_2_saves_of_different_names_do_not_block_each_other() {
        use std::sync::mpsc;

        let state = tempfile::tempdir().unwrap();
        let entry = build_session_entry(Some("sid=1"), Some("https://a.example/")).unwrap();
        let (paused_tx, paused_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = std::sync::Mutex::new(release_rx);
        SAVE_HOOKS.lock().unwrap().insert(
            "mik11322-slow".to_owned(),
            Arc::new(move || pause_until_released(&paused_tx, &release_rx)),
        );

        std::thread::scope(|scope| {
            let release = Release(release_tx);
            let (entry, dir) = (&entry, state.path());
            let slow = scope.spawn(move || persist_session_entry_in("mik11322-slow", entry, dir));
            paused_rx
                .recv_timeout(DEADLOCK_GUARD)
                .expect("the slow save never reached its snapshot");
            // The slow save is stalled holding its own name's lock.
            let (done_tx, done_rx) = mpsc::channel::<()>();
            let other = scope.spawn(move || {
                let saved = persist_session_entry_in("mik11322-other", entry, dir);
                let _ = done_tx.send(());
                saved
            });
            // The other save must finish while the slow one is still held. Only
            // a real block on the slow save's lock lets the guard run out; a
            // busy machine just takes longer.
            let finished = done_rx.recv_timeout(DEADLOCK_GUARD).is_ok();
            drop(release);
            slow.join().unwrap().unwrap();
            other.join().unwrap().unwrap();
            assert!(finished, "a save of another name waited on the stalled one");
        });
        SAVE_HOOKS.lock().unwrap().remove("mik11322-slow");
    }

    /// MIK-11322.SAVE.1: save A takes its snapshot and stalls; the session
    /// then gains a cookie and save B runs. When A resumes, the file must
    /// still hold the later state (B's), not A's older snapshot.
    #[cfg(not(windows))]
    #[test]
    fn mik11322_save_1_the_later_snapshot_is_the_file_that_stays() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::mpsc;

        let state = tempfile::tempdir().unwrap();
        let name = "mik11322-race";
        let url: url::Url = "https://a.example/login".parse().unwrap();
        let entry = build_session_entry(Some("first=1"), Some(url.as_str())).unwrap();
        let session_file = session_file_path(&session_dir_for_state_dir(state.path()), name);

        let (paused_tx, paused_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let (b_tx, b_rx) = mpsc::channel::<()>();
        let release_rx = std::sync::Mutex::new(release_rx);
        let calls = AtomicUsize::new(0);
        // Checked at the snapshot point itself, so no timing is assumed:
        // save A holds the name's lock there, and by the time save B gets to
        // its own snapshot, A has already replaced the file.
        let a_held_the_lock = Arc::new(AtomicBool::new(false));
        let file_existed_at_b = Arc::new(AtomicBool::new(false));
        SAVE_HOOKS.lock().unwrap().insert(
            name.to_owned(),
            Arc::new({
                let (a_held_the_lock, file_existed_at_b) =
                    (a_held_the_lock.clone(), file_existed_at_b.clone());
                move || {
                    if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                        let locks = SAVE_LOCKS.lock().unwrap();
                        let held = locks.get(name).is_some_and(|lock| lock.try_lock().is_err());
                        a_held_the_lock.store(held, Ordering::SeqCst);
                        drop(locks);
                        pause_until_released(&paused_tx, &release_rx);
                    } else {
                        file_existed_at_b.store(session_file.exists(), Ordering::SeqCst);
                        let _ = b_tx.send(());
                    }
                }
            }),
        );

        std::thread::scope(|scope| {
            let release = Release(release_tx);
            let (entry, dir) = (&entry, state.path());
            let save_a = scope.spawn(move || persist_session_entry_in(name, entry, dir));
            paused_rx
                .recv_timeout(DEADLOCK_GUARD)
                .expect("save A never reached its snapshot");
            import_cookie_header(&*entry.jar, "later=2", &url);
            let save_b = scope.spawn(move || persist_session_entry_in(name, entry, dir));
            // Without the lock B reaches its snapshot at once and replaces the
            // file while A is stalled; with it B waits for A. The wait only
            // decides how soon A is let go: the checks below do not depend on it.
            let b_early = b_rx.recv_timeout(Duration::from_millis(500)).is_ok();
            let mut save_b = Some(save_b);
            let mut b_done = None;
            if b_early {
                b_done = Some(save_b.take().unwrap().join().unwrap());
            }
            drop(release);
            let b_done = b_done.unwrap_or_else(|| save_b.take().unwrap().join().unwrap());
            save_a.join().unwrap().unwrap();
            b_done.unwrap();
        });
        SAVE_HOOKS.lock().unwrap().remove(name);

        assert!(
            a_held_the_lock.load(Ordering::SeqCst),
            "save A did not hold the session's lock at its snapshot"
        );
        assert!(
            file_existed_at_b.load(Ordering::SeqCst),
            "save B snapshotted before save A had replaced the file"
        );
        let loaded = load_session_entry_in(name, state.path())
            .unwrap()
            .expect("the saved session");
        let sent = loaded
            .jar
            .cookies(&url)
            .expect("cookies for the login page")
            .to_str()
            .unwrap()
            .to_string();
        assert!(sent.contains("later=2"), "the older snapshot won: {sent}");
    }

    #[cfg(not(windows))]
    #[test]
    fn persist_and_load_session_round_trips_profile_and_cookies() {
        let state_dir = tempfile::tempdir().unwrap();
        let entry =
            build_session_entry(Some("sid=abc; token=xyz"), Some("https://example.com/app"))
                .unwrap();
        let original_profile = entry.profile.clone();

        persist_session_entry_in("saved", &entry, state_dir.path()).unwrap();
        let loaded = load_session_entry_in("saved", state_dir.path())
            .unwrap()
            .expect("persisted session should load");

        assert_eq!(loaded.profile.user_agent, original_profile.user_agent);
        assert_eq!(
            loaded.profile.accept_language,
            original_profile.accept_language
        );

        let url: url::Url = "https://example.com/app".parse().unwrap();
        let headers = loaded
            .jar
            .cookies(&url)
            .expect("loaded jar should contain cookies")
            .to_str()
            .unwrap()
            .to_string();
        assert!(headers.contains("sid=abc"));
        assert!(headers.contains("token=xyz"));
    }

    // ── AES-256-GCM envelope crypto (aes-gcm 0.11 / aead 0.6 migration) ──────

    fn sample_payload() -> PersistedSessionPayload {
        PersistedSessionPayload {
            format: SESSION_FORMAT,
            profile: random_profile(),
            cookies: Vec::new(),
        }
    }

    #[cfg(not(windows))]
    #[test]
    fn encrypt_then_decrypt_session_payload_round_trips() {
        let state_dir = tempfile::tempdir().unwrap();
        let payload = sample_payload();

        let envelope = encrypt_session_payload("roundtrip", &payload, state_dir.path()).unwrap();
        let decrypted = decrypt_session_payload("roundtrip", &envelope, state_dir.path()).unwrap();

        assert_eq!(decrypted.profile.user_agent, payload.profile.user_agent);
        assert_eq!(
            decrypted.profile.accept_language,
            payload.profile.accept_language
        );
        assert_eq!(decrypted.cookies, [] as [cookie_store::Cookie<'_>; 0]);
        assert_eq!(envelope.cipher, SESSION_CIPHER);
    }

    #[cfg(not(windows))]
    #[test]
    fn decrypt_session_payload_rejects_tampered_ciphertext() {
        let state_dir = tempfile::tempdir().unwrap();
        let mut envelope =
            encrypt_session_payload("tamper", &sample_payload(), state_dir.path()).unwrap();

        // Flip one ciphertext byte: the GCM authentication tag must reject it.
        let mut bytes = hex::decode(&envelope.ciphertext_hex).unwrap();
        bytes[0] ^= 0xFF;
        envelope.ciphertext_hex = hex::encode(bytes);

        assert!(decrypt_session_payload("tamper", &envelope, state_dir.path()).is_err());
    }

    #[cfg(not(windows))]
    #[test]
    fn decrypt_session_payload_rejects_wrong_aad_name() {
        let state_dir = tempfile::tempdir().unwrap();
        // Same state dir → same master secret + salt-derived key; only the AAD
        // (session name) differs, so GCM authentication must fail.
        let envelope =
            encrypt_session_payload("alice", &sample_payload(), state_dir.path()).unwrap();

        assert!(decrypt_session_payload("bob", &envelope, state_dir.path()).is_err());
    }

    #[cfg(not(windows))]
    #[test]
    fn persisted_session_file_hides_cookie_values_in_ciphertext() {
        let state_dir = tempfile::tempdir().unwrap();
        let entry =
            build_session_entry(Some("sid=secret-token"), Some("https://example.com/")).unwrap();

        persist_session_entry_in("secret", &entry, state_dir.path()).unwrap();

        let session_path =
            session_file_path(&session_dir_for_state_dir(state_dir.path()), "secret");
        let stored = fs::read_to_string(session_path).unwrap();

        assert!(stored.contains("\"cipher\": \"aes-256-gcm\""));
        assert!(stored.contains("\"kdf\": \"argon2id\""));
        assert!(!stored.contains("sid=secret-token"));
        assert!(!stored.contains("secret-token"));
    }

    #[cfg(not(windows))]
    #[test]
    fn load_session_entry_returns_none_when_file_is_absent() {
        let state_dir = tempfile::tempdir().unwrap();
        assert!(
            load_session_entry_in("missing", state_dir.path())
                .unwrap()
                .is_none()
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn load_or_create_master_secret_creates_32_byte_key() {
        let state_dir = tempfile::tempdir().unwrap();
        let key = load_or_create_master_secret_in(state_dir.path()).unwrap();
        let key_path = session_key_path(state_dir.path());

        assert_eq!(key.len(), SESSION_KEY_LEN);
        assert_eq!(fs::read(key_path).unwrap().len(), SESSION_KEY_LEN);
    }
}
