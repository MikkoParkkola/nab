// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0

//! `SQLite` cookie database helpers for Chromium-based browsers.
//!
//! Handles copying the live database to a temp location, querying cookie rows,
//! parsing the tab-separated `sqlite3` CLI output, and decrypting the results.

use std::collections::HashMap;
use std::process::Command;

use anyhow::{Context, Result};
use tracing::{debug, warn};

use super::crypto::{SCHEMA_VERSION_WITH_DOMAIN_TAG, decrypt_cookie_value};

// ─── Types ────────────────────────────────────────────────────────────────────

/// A single row from the Chromium `cookies` table.
pub(super) struct CookieRow {
    pub(super) name: String,
    /// Plaintext value (may be empty when `encrypted_value` is present).
    pub(super) value: String,
    /// Raw encrypted bytes (decoded from hex output by `sqlite3`).
    pub(super) encrypted_bytes: Vec<u8>,
}

/// A cookie row enriched with the metadata a Playwright `storage_state` needs.
///
/// Distinct from [`CookieRow`] because the storage-state export must keep every
/// cookie individually (a `Vec`), never collapse by name like the fetch hot path
/// does: the same cookie name commonly appears on multiple host keys / paths and
/// each is a separate credential.
pub(super) struct RichCookieRow {
    pub(super) name: String,
    pub(super) value: String,
    pub(super) encrypted_bytes: Vec<u8>,
    /// Real Chromium `host_key` (e.g. `.github.com`) — load-bearing for auth.
    pub(super) host_key: String,
    pub(super) path: String,
    /// Chromium `expires_utc`: microseconds since 1601-01-01, `0` for session.
    pub(super) expires_utc: i64,
    pub(super) is_httponly: bool,
    pub(super) is_secure: bool,
    /// Chromium `samesite`: `-1` unspecified, `0` None, `1` Lax, `2` Strict.
    pub(super) samesite: i64,
}

/// Whether the `cookies` table has the partition column (`top_frame_site_key`,
// ─── DB interaction ───────────────────────────────────────────────────────────

/// Copy the browser cookie database to a temp directory (avoids locking issues).
pub(super) fn copy_db_to_temp(cookie_path: &std::path::Path) -> Result<std::path::PathBuf> {
    let temp_dir = std::env::temp_dir().join(format!("nab_cookies_{}", std::process::id()));
    std::fs::create_dir_all(&temp_dir)?;
    let temp_db = temp_dir.join("Cookies");
    std::fs::copy(cookie_path, &temp_db)?;

    // Copy WAL/SHM files so SQLite can read a consistent snapshot.
    for suffix in ["-wal", "-shm"] {
        let wal = cookie_path.with_extension(format!("Cookies{suffix}"));
        if wal.exists() {
            let _ = std::fs::copy(&wal, temp_db.with_extension(format!("Cookies{suffix}")));
        }
    }

    Ok(temp_db)
}

/// Query the `meta` table for the DB schema version.
///
/// Chromium increments this monotonically; v24 added `SHA-256(host_key)` prepended
/// to every decrypted cookie value.
pub(super) fn query_db_schema_version(temp_db: &std::path::Path) -> Result<u32> {
    let db_str = temp_db
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("Invalid temp database path"))?;
    let output = Command::new("sqlite3")
        .args([db_str, "SELECT value FROM meta WHERE key='version';"])
        .output()
        .context("Failed to query cookie schema version")?;
    parse_schema_version_output(output.status.success(), &output.stdout, &output.stderr)
}

fn parse_schema_version_output(success: bool, stdout: &[u8], stderr: &[u8]) -> Result<u32> {
    ensure_sqlite_query_succeeded(success, stderr, "cookie schema version")?;
    let version = std::str::from_utf8(stdout)
        .context("SQLite cookie schema version was not valid UTF-8")?
        .trim();
    version
        .parse()
        .with_context(|| format!("Invalid SQLite cookie schema version: {version:?}"))
}

/// Query the cookie database for rows matching `domain` and its parents.
///
/// Uses `hex(encrypted_value)` to avoid binary corruption when reading blobs
/// through the `sqlite3` CLI and `String::from_utf8_lossy`.
pub(super) fn query_cookie_db(temp_db: &std::path::Path, domain: &str) -> Result<Vec<CookieRow>> {
    let conditions = build_domain_conditions(domain);
    let where_clause = conditions.join(" OR ");
    let query =
        format!("SELECT name, value, hex(encrypted_value) FROM cookies WHERE {where_clause}");
    debug!("Cookie SQL query for '{}': WHERE {}", domain, where_clause);

    let temp_db_str = temp_db
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("Invalid temp database path"))?;
    let output = Command::new("sqlite3")
        .args(["-separator", "\t", temp_db_str, &query])
        .output()
        .context("Failed to query cookie database")?;

    ensure_sqlite_query_succeeded(output.status.success(), &output.stderr, "cookie")?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(parse_cookie_rows(&stdout))
}

/// Like [`query_cookie_db`] but selects the full metadata each cookie carries,
/// for a faithful Playwright `storage_state` export.
///
/// Returns one [`RichCookieRow`] per database row (never collapsed by name).
///
/// Rows set in a third-party partition (`top_frame_site_key`) are left out, as
/// in the request path; the second element counts every row the domain held,
/// partitioned or not, so a caller can tell "no cookies" from "only partitioned".
pub(super) fn query_cookie_db_rich(
    temp_db: &std::path::Path,
    domain: &str,
) -> Result<(Vec<RichCookieRow>, usize)> {
    let conditions = build_domain_conditions(domain);
    let where_clause = conditions.join(" OR ");
    let unpartitioned = if has_partition_column(temp_db)? {
        "COALESCE(top_frame_site_key, '') = ''"
    } else {
        "1"
    };
    let seen = count_rows(temp_db, &where_clause)?;
    // Order matters: parse_rich_cookie_rows reads columns positionally.
    let query = format!(
        "SELECT name, value, hex(encrypted_value), host_key, path, expires_utc, \
         is_httponly, is_secure, samesite FROM cookies \
         WHERE ({where_clause}) AND {unpartitioned}"
    );
    debug!(
        "Rich cookie SQL query for '{}': WHERE {}",
        domain, where_clause
    );

    let temp_db_str = temp_db
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("Invalid temp database path"))?;
    let output = Command::new("sqlite3")
        .args(["-separator", "\t", temp_db_str, &query])
        .output()
        .context("Failed to query cookie database")?;

    ensure_sqlite_query_succeeded(output.status.success(), &output.stderr, "rich cookie")?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok((parse_rich_cookie_rows(&stdout), seen))
}

/// How many rows match `where_clause`; any answer but a number is an error.
fn count_rows(temp_db: &std::path::Path, where_clause: &str) -> Result<usize> {
    let db_str = temp_db
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("Invalid temp database path"))?;
    let output = Command::new("sqlite3")
        .args(["-batch", "-noheader", "-list", db_str])
        .arg(format!("SELECT count(*) FROM cookies WHERE {where_clause}"))
        .output()
        .context("Failed to count cookie rows")?;
    ensure_sqlite_query_succeeded(output.status.success(), &output.stderr, "cookie count")?;
    let text = String::from_utf8_lossy(&output.stdout);
    text.trim()
        .parse()
        .with_context(|| format!("Unexpected cookie count: {:?}", text.trim()))
}

/// A cookie row with the scope columns the scoped reader judges by.
pub(super) struct ScopedRow {
    pub(super) name: String,
    pub(super) value: String,
    pub(super) encrypted_bytes: Vec<u8>,
    pub(super) host_key: String,
    pub(super) path: String,
    pub(super) expires_utc: i64,
    pub(super) is_secure: bool,
    pub(super) creation_utc: i64,
    pub(super) is_httponly: bool,
    /// Chromium `samesite`: `-1` unspecified.
    pub(super) samesite: i64,
}

/// Whether the `cookies` table has the partition column (`top_frame_site_key`,
/// Chromium 100 and later): older schemas have none. The `sqlite3` CLI runs
/// with its startup file's output settings overridden (`-noheader -list`), and
/// any answer but exactly "1" or nothing is an error, never "column absent":
/// a misread here would send partitioned cookies.
fn has_partition_column(temp_db: &std::path::Path) -> Result<bool> {
    let db_str = temp_db
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("Invalid temp database path"))?;
    let output = Command::new("sqlite3")
        .args([
            "-batch",
            "-noheader",
            "-list",
            db_str,
            "SELECT 1 FROM pragma_table_info('cookies') WHERE name = 'top_frame_site_key';",
        ])
        .output()
        .context("Failed to inspect the cookie table")?;
    ensure_sqlite_query_succeeded(output.status.success(), &output.stderr, "cookie schema")?;
    parse_partition_probe(&String::from_utf8_lossy(&output.stdout))
}

/// Read the partition probe's answer: "1" when the column exists, nothing when
/// it does not. Anything else (a header, a changed output mode) is an error.
fn parse_partition_probe(stdout: &str) -> Result<bool> {
    match stdout.trim() {
        "1" => Ok(true),
        "" => Ok(false),
        other => anyhow::bail!("Unexpected answer from the cookie schema probe: {other:?}"),
    }
}

/// Like [`query_cookie_db`] but selects the scope columns. Also returns how many
/// rows the database held for the domain, so a caller can tell "no cookies" from
/// "cookies that may not be sent". Cookies set in a third-party partition
/// (`top_frame_site_key`, Chromium 100 and later) are left out: there is no
/// verified top-level site to send them under; their merge keys come back as the
/// third element.
pub(super) fn query_cookie_db_scoped(
    temp_db: &std::path::Path,
    domain: &str,
) -> Result<(Vec<ScopedRow>, usize, Vec<super::python_route::MergeKey>)> {
    let conditions = build_domain_conditions(domain).join(" OR ");
    let partition = if has_partition_column(temp_db)? {
        "COALESCE(top_frame_site_key, '')"
    } else {
        "''"
    };
    // Order matters: parse_scoped_rows reads columns positionally.
    let query = format!(
        "SELECT name, value, hex(encrypted_value), host_key, path, expires_utc, \
         is_secure, creation_utc, {partition}, is_httponly, samesite \
         FROM cookies WHERE {conditions}"
    );
    let temp_db_str = temp_db
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("Invalid temp database path"))?;
    let output = Command::new("sqlite3")
        .args([
            "-batch",
            "-noheader",
            "-list",
            "-separator",
            "\t",
            temp_db_str,
            &query,
        ])
        .output()
        .context("Failed to query cookie database")?;
    ensure_sqlite_query_succeeded(output.status.success(), &output.stderr, "scoped cookie")?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let (rows, seen) = parse_scoped_rows(&stdout);
    Ok((rows, seen, parse_partitioned_keys(&stdout)))
}

/// Parse the scoped query's tab-separated output into the rows that may be
/// sent, and the number of rows seen. A partitioned row, and a row whose scope
/// cannot be decoded (a malformed or negative expiry, a Secure flag that is not
/// exactly 0 or 1, a malformed creation time), are left out, never read as a
/// default.
pub(super) fn parse_scoped_rows(stdout: &str) -> (Vec<ScopedRow>, usize) {
    let mut seen = 0;
    let rows = stdout
        .lines()
        .filter_map(|line| {
            seen += 1;
            let parts: Vec<&str> = line.splitn(11, '\t').collect();
            let [
                name,
                value,
                hex_blob,
                host_key,
                path,
                expires,
                secure,
                created,
                partition,
                httponly,
                samesite,
            ] = parts[..]
            else {
                return None;
            };
            if !partition.trim().is_empty() {
                return None;
            }
            let expires_utc = expires.parse::<i64>().ok().filter(|v| *v >= 0)?;
            let is_secure = match secure {
                "0" => false,
                "1" => true,
                _ => return None,
            };
            Some(ScopedRow {
                name: name.to_owned(),
                value: value.to_owned(),
                encrypted_bytes: hex::decode(hex_blob).unwrap_or_default(),
                host_key: host_key.to_owned(),
                path: path.to_owned(),
                expires_utc,
                is_secure,
                creation_utc: created.trim().parse::<i64>().ok()?,
                // Neither decides where a cookie may go: a bad value reads as
                // "not HttpOnly" and "unspecified".
                is_httponly: httponly == "1",
                samesite: samesite.trim().parse().unwrap_or(-1),
            })
        })
        .collect();
    (rows, seen)
}

/// The merge keys of the rows the scoped query returned from a third-party
/// partition: the Python route may not hand a cookie of that identity back.
pub(super) fn parse_partitioned_keys(stdout: &str) -> Vec<super::python_route::MergeKey> {
    stdout
        .lines()
        .filter_map(|line| {
            let parts: Vec<&str> = line.splitn(11, '\t').collect();
            let [name, _, _, host_key, path, _, _, _, partition, _, _] = parts[..] else {
                return None;
            };
            (!partition.trim().is_empty())
                .then(|| super::python_route::merge_key(host_key, name, path))
        })
        .collect()
}

fn ensure_sqlite_query_succeeded(success: bool, stderr: &[u8], query_kind: &str) -> Result<()> {
    if success {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(stderr);
    let diagnostic = stderr.trim();
    if diagnostic.is_empty() {
        anyhow::bail!("SQLite {query_kind} query failed with no diagnostic");
    }
    anyhow::bail!("SQLite {query_kind} query failed: {diagnostic}");
}

// ─── Parsing ──────────────────────────────────────────────────────────────────

/// Build SQL `host_key` conditions for `domain` and its parent domains.
pub(super) fn build_domain_conditions(domain: &str) -> Vec<String> {
    domain_candidates(domain)
        .into_iter()
        .map(|host_key| format!("host_key = '{}'", host_key.replace('\'', "''")))
        .collect()
}

pub(super) fn domain_candidates(domain: &str) -> Vec<String> {
    let mut candidates = Vec::new();
    push_host_key_pair(&mut candidates, domain);

    if let Some(base_domain) = domain.strip_prefix("www.") {
        if !base_domain.is_empty() {
            push_host_key_pair(&mut candidates, base_domain);
        }
    } else if !domain.is_empty() {
        push_host_key_pair(&mut candidates, &format!("www.{domain}"));
    }

    let parts: Vec<&str> = domain.split('.').collect();
    for i in 1..parts.len() {
        let parent = parts[i..].join(".");
        push_host_key(&mut candidates, &format!(".{parent}"));
    }
    candidates
}

fn push_host_key_pair(candidates: &mut Vec<String>, domain: &str) {
    push_host_key(candidates, domain);
    push_host_key(candidates, &format!(".{domain}"));
}

fn push_host_key(candidates: &mut Vec<String>, host_key: &str) {
    if !candidates.iter().any(|candidate| candidate == host_key) {
        candidates.push(host_key.to_string());
    }
}

/// Parse tab-separated output from `sqlite3` into [`CookieRow`] structs.
pub(super) fn parse_cookie_rows(stdout: &str) -> Vec<CookieRow> {
    let mut rows = Vec::new();
    for line in stdout.lines() {
        let parts: Vec<&str> = line.splitn(3, '\t').collect();
        if parts.len() < 2 {
            continue;
        }
        let encrypted_bytes = if parts.len() >= 3 && !parts[2].is_empty() {
            hex::decode(parts[2]).unwrap_or_default()
        } else {
            Vec::new()
        };
        rows.push(CookieRow {
            name: parts[0].to_string(),
            value: parts[1].to_string(),
            encrypted_bytes,
        });
    }
    rows
}

/// Parse tab-separated rich-query output into [`RichCookieRow`] structs.
///
/// Expects nine tab-separated columns in the order emitted by
/// [`query_cookie_db_rich`]: `name, value, hex(encrypted_value), host_key, path,
/// expires_utc, is_httponly, is_secure, samesite`. The first three use
/// `splitn(3,…)` semantics historically, but here every field after the hex blob
/// is a fixed integer/short string, so a positional `splitn(9, …)` is unambiguous.
pub(super) fn parse_rich_cookie_rows(stdout: &str) -> Vec<RichCookieRow> {
    let mut rows = Vec::new();
    for line in stdout.lines() {
        let parts: Vec<&str> = line.splitn(9, '\t').collect();
        if parts.len() < 9 {
            continue;
        }
        let encrypted_bytes = if parts[2].is_empty() {
            Vec::new()
        } else {
            hex::decode(parts[2]).unwrap_or_default()
        };
        rows.push(RichCookieRow {
            name: parts[0].to_string(),
            value: parts[1].to_string(),
            encrypted_bytes,
            host_key: parts[3].to_string(),
            path: parts[4].to_string(),
            expires_utc: parts[5].parse().unwrap_or(0),
            is_httponly: parts[6] == "1",
            is_secure: parts[7] == "1",
            samesite: parts[8].trim().parse().unwrap_or(-1),
        });
    }
    rows
}

// ─── Decryption orchestration ────────────────────────────────────────────────

/// What the one decrypt policy made of a row's stored value.
enum Opened {
    /// The plaintext value (a plain column, or a decrypted blob).
    Value(String),
    /// Nothing stored: the row carries no value to deliver.
    Empty,
    /// A blob that could not be opened (no key, or a failed decrypt).
    Sealed,
}

/// The decrypt policy all three readers share: a plaintext `value` as-is; an
/// empty one with no blob is empty; a blob needs `key` (counted in `keyless`
/// when there is none) and loses its domain tag when the schema has one.
fn open_value(
    value: &str,
    encrypted_bytes: &[u8],
    key: Option<&[u8]>,
    has_domain_tag: bool,
    keyless: &mut usize,
) -> Opened {
    if !value.is_empty() {
        return Opened::Value(value.to_owned());
    }
    if encrypted_bytes.is_empty() {
        return Opened::Empty;
    }
    let Some(k) = key else {
        *keyless += 1;
        return Opened::Sealed;
    };
    match decrypt_cookie_value(encrypted_bytes, k, has_domain_tag) {
        Ok(plain) => Opened::Value(plain),
        Err(e) => {
            warn!("A cookie failed to decrypt: {e}");
            Opened::Sealed
        }
    }
}

/// Decrypt cookie rows into a map of `name -> plaintext value`.
///
/// Rows with a plaintext `value` are returned as-is.
/// Encrypted rows require `key`; without a key they are skipped, and the
/// count is logged as one warning (see [`warn_keyless_rows`]).
///
/// `has_domain_tag` — when `true` (DB schema ≥ [`SCHEMA_VERSION_WITH_DOMAIN_TAG`]),
/// the first 32 bytes of each decrypted value are `SHA-256(host_key)` and are stripped.
pub(super) fn decrypt_rows(
    rows: Vec<CookieRow>,
    key: Option<&[u8]>,
    has_domain_tag: bool,
) -> HashMap<String, String> {
    let mut cookies = HashMap::new();
    let mut keyless = 0_usize;

    for row in rows {
        if let Opened::Value(value) = open_value(
            &row.value,
            &row.encrypted_bytes,
            key,
            has_domain_tag,
            &mut keyless,
        ) {
            cookies.insert(row.name, value);
        }
    }

    warn_keyless_rows(keyless);
    cookies
}

/// One warning for the encrypted rows skipped because no key was available.
///
/// Without it a locked or unapproved Keychain looks the same as a browser that
/// holds no cookies for the domain (MIK-11339). Silent when nothing was skipped;
/// never names a cookie.
fn warn_keyless_rows(skipped: usize) {
    if skipped > 0 {
        warn!(
            "{skipped} encrypted cookies skipped: no decryption key (the browser's \
             Keychain item is unavailable or was not approved)"
        );
    }
}

/// Decrypt rich cookie rows into faithful Playwright cookies.
///
/// Mirrors [`decrypt_rows`] (plaintext as-is, encrypted requires `key`, domain
/// tag stripped when present) but preserves per-row metadata and never collapses
/// by name — so two same-named cookies on different hosts both survive.
pub(super) fn decrypt_rich_rows(
    rows: Vec<RichCookieRow>,
    key: Option<&[u8]>,
    has_domain_tag: bool,
) -> Vec<crate::auth::cookies::storage_state::PlaywrightCookie> {
    use crate::auth::cookies::storage_state::{
        PlaywrightCookie, chromium_expiry_to_unix, chromium_samesite_to_playwright,
    };

    let mut cookies = Vec::with_capacity(rows.len());
    let mut keyless = 0_usize;
    for row in rows {
        let Opened::Value(value) = open_value(
            &row.value,
            &row.encrypted_bytes,
            key,
            has_domain_tag,
            &mut keyless,
        ) else {
            continue;
        };

        cookies.push(PlaywrightCookie {
            name: row.name,
            value,
            domain: row.host_key,
            path: row.path,
            expires: chromium_expiry_to_unix(row.expires_utc),
            http_only: row.is_httponly,
            secure: row.is_secure,
            same_site: chromium_samesite_to_playwright(row.samesite),
        });
    }
    warn_keyless_rows(keyless);
    cookies
}

/// Decrypt scoped rows into cookies, never collapsing by name. A row that
/// cannot be decrypted (no key, a failed decrypt) comes back second, as a
/// scope-only record with an empty value: the Python merge may recover its
/// value. Mirrors
/// [`decrypt_rows`] (plaintext as-is, encrypted needs `key`, the domain tag is
/// stripped when present).
pub(super) fn decrypt_scoped_rows(
    rows: Vec<ScopedRow>,
    key: Option<&[u8]>,
    has_domain_tag: bool,
) -> (
    Vec<super::scope::ScopedCookie>,
    Vec<super::scope::ScopedCookie>,
) {
    let mut cookies = Vec::with_capacity(rows.len());
    let mut sealed = Vec::new();
    let mut keyless = 0_usize;
    for row in rows {
        match open_value(
            &row.value,
            &row.encrypted_bytes,
            key,
            has_domain_tag,
            &mut keyless,
        ) {
            Opened::Value(value) => cookies.push(scoped_cookie(row, value)),
            // Its scope is known, its value is not: the merge may recover it.
            Opened::Sealed => sealed.push(scoped_cookie(row, String::new())),
            Opened::Empty => {}
        }
    }
    warn_keyless_rows(keyless);
    (cookies, sealed)
}

fn scoped_cookie(row: ScopedRow, value: String) -> super::scope::ScopedCookie {
    super::scope::ScopedCookie {
        name: row.name,
        value,
        host_key: row.host_key,
        path: row.path,
        expires_utc: row.expires_utc,
        is_secure: row.is_secure,
        creation_utc: row.creation_utc,
        is_httponly: row.is_httponly,
        samesite: row.samesite,
    }
}

/// Query the schema version of `temp_db` and return whether domain tags are present.
pub(super) fn has_domain_tag(temp_db: &std::path::Path) -> Result<bool> {
    let version = query_db_schema_version(temp_db)?;
    debug!("Cookie DB schema v{version}");
    Ok(version >= SCHEMA_VERSION_WITH_DOMAIN_TAG)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsuccessful_sqlite_query_preserves_stderr() {
        let err =
            ensure_sqlite_query_succeeded(false, b"database disk image is malformed", "cookie")
                .expect_err("nonzero sqlite3 status must not look like zero rows");
        let message = err.to_string();
        assert!(message.contains("cookie"));
        assert!(message.contains("database disk image is malformed"));
    }

    #[test]
    fn successful_sqlite_query_is_accepted() {
        ensure_sqlite_query_succeeded(true, b"", "cookie").expect("successful sqlite3 status");
    }

    #[test]
    fn unsuccessful_schema_query_preserves_stderr() {
        let err = parse_schema_version_output(false, b"", b"meta table is malformed")
            .expect_err("nonzero schema query must not become schema version zero");
        assert!(err.to_string().contains("meta table is malformed"));
    }

    #[test]
    fn malformed_schema_version_is_an_error() {
        let err = parse_schema_version_output(true, b"not-a-version\n", b"")
            .expect_err("malformed schema output must not become schema version zero");
        assert!(err.to_string().contains("not-a-version"));
    }

    #[test]
    fn valid_schema_version_is_parsed() {
        assert_eq!(
            parse_schema_version_output(true, b"24\n", b"").expect("valid schema version"),
            24
        );
    }

    #[test]
    fn partition_probe_reads_only_the_two_expected_answers() {
        assert!(parse_partition_probe("1\n").unwrap());
        assert!(!parse_partition_probe("").unwrap());
        // A header line (a startup file turning headers on) is not "absent".
        assert!(parse_partition_probe("1\n1\n").is_err());
        assert!(parse_partition_probe("column\n").is_err());
    }

    #[test]
    fn scoped_rows_drop_what_cannot_be_sent_and_count_what_was_seen() {
        let stdout = "ok\tv\t\t.h\t/\t0\t0\t5\t\t1\t2\n\
                      part\tv\t\t.h\t/\t0\t0\t5\thttps://top.example\t0\t-1\n\
                      flag\tv\t\t.h\t/\t0\t7\t5\t\t0\t-1\n\
                      exp\tv\t\t.h\t/\tx\t0\t5\t\t0\t-1\n\
                      neg\tv\t\t.h\t/\t-1\t0\t5\t\t0\t-1\n\
                      made\tv\t\t.h\t/\t0\t0\tz\t\t0\t-1\n\
                      short\tv\t\t.h\t/\n";
        let (rows, seen) = parse_scoped_rows(stdout);
        assert_eq!(seen, 7);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "ok");
        assert!(!rows[0].is_secure);
        assert_eq!(rows[0].creation_utc, 5);
        assert!(rows[0].is_httponly);
        assert_eq!(rows[0].samesite, 2);
        let keys = parse_partitioned_keys(stdout);
        assert_eq!(keys.len(), 1);
    }

    #[test]
    fn parse_rich_rows_reads_all_metadata_columns_positionally() {
        // GIVEN tab-separated rich-query output with two rows (one plaintext,
        // one with an encrypted hex blob) covering distinct samesite values.
        // WHEN parsed
        // THEN every metadata column is read into the right field.
        let stdout = "sess\tplain\t\t.github.com\t/\t13437022686718487\t1\t1\t2\n\
                      tok\t\t763130\tapi.github.com\t/v3\t0\t0\t0\t-1\n";
        let rows = parse_rich_cookie_rows(stdout);
        assert_eq!(rows.len(), 2);

        let a = &rows[0];
        assert_eq!(a.name, "sess");
        assert_eq!(a.value, "plain");
        assert_eq!(a.encrypted_bytes, [] as [u8; 0]);
        assert_eq!(a.host_key, ".github.com");
        assert_eq!(a.path, "/");
        assert_eq!(a.expires_utc, 13_437_022_686_718_487);
        assert!(a.is_httponly);
        assert!(a.is_secure);
        assert_eq!(a.samesite, 2);

        let b = &rows[1];
        assert_eq!(b.name, "tok");
        assert_eq!(b.value, "");
        assert_eq!(b.encrypted_bytes, hex::decode("763130").unwrap());
        assert_eq!(b.host_key, "api.github.com");
        assert_eq!(b.path, "/v3");
        assert_eq!(b.expires_utc, 0);
        assert!(!b.is_httponly);
        assert!(!b.is_secure);
        assert_eq!(b.samesite, -1);
    }

    #[test]
    fn parse_rich_rows_skips_short_lines() {
        // Fewer than nine columns → not a valid cookie row, skipped.
        let rows = parse_rich_cookie_rows("only\ttwo\tcols\n");
        assert!(rows.is_empty());
    }

    #[test]
    fn decrypt_rich_rows_preserves_same_name_on_different_hosts() {
        // GIVEN two plaintext cookies sharing a name on different host keys
        // WHEN decrypted
        // THEN both survive as distinct entries (no name-collapse), proving the
        // storage_state path keeps every credential.
        let rows = vec![
            RichCookieRow {
                name: "s".into(),
                value: "1".into(),
                encrypted_bytes: Vec::new(),
                host_key: ".github.com".into(),
                path: "/".into(),
                expires_utc: 0,
                is_httponly: true,
                is_secure: true,
                samesite: 1,
            },
            RichCookieRow {
                name: "s".into(),
                value: "2".into(),
                encrypted_bytes: Vec::new(),
                host_key: "api.github.com".into(),
                path: "/".into(),
                expires_utc: 0,
                is_httponly: false,
                is_secure: false,
                samesite: 0,
            },
        ];
        let out = decrypt_rich_rows(rows, None, false);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].domain, ".github.com");
        assert_eq!(out[1].domain, "api.github.com");
        assert_eq!(out[1].value, "2");
    }

    #[test]
    fn decrypt_rich_rows_skips_encrypted_without_key() {
        // An encrypted row with no key available is dropped, not surfaced empty.
        let rows = vec![RichCookieRow {
            name: "enc".into(),
            value: String::new(),
            encrypted_bytes: vec![1, 2, 3],
            host_key: ".x.com".into(),
            path: "/".into(),
            expires_utc: 0,
            is_httponly: false,
            is_secure: true,
            samesite: 1,
        }];
        assert_eq!(
            decrypt_rich_rows(rows, None, false),
            [] as [crate::auth::cookies::storage_state::PlaywrightCookie; 0]
        );
    }

    /// Collects the level and message of every event a closure logs.
    struct EventLog(std::sync::Arc<std::sync::Mutex<Vec<(tracing::Level, String)>>>);

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for EventLog {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            struct Message(String);
            impl tracing::field::Visit for Message {
                fn record_debug(&mut self, field: &tracing::field::Field, v: &dyn std::fmt::Debug) {
                    if field.name() == "message" {
                        self.0 = format!("{v:?}");
                    }
                }
            }
            let mut message = Message(String::new());
            event.record(&mut message);
            self.0
                .lock()
                .unwrap()
                .push((*event.metadata().level(), message.0));
        }
    }

    /// Runs `f` and returns its result with every event it logged.
    fn events_during<T>(f: impl FnOnce() -> T) -> (T, Vec<(tracing::Level, String)>) {
        use tracing_subscriber::prelude::*;
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::registry().with(EventLog(seen.clone()));
        let out = tracing::subscriber::with_default(subscriber, f);
        let events = seen.lock().unwrap().clone();
        (out, events)
    }

    /// Like [`events_during`], keeping only the warning-or-worse messages.
    fn warnings_during<T>(f: impl FnOnce() -> T) -> (T, Vec<String>) {
        let (out, events) = events_during(f);
        let warnings = events
            .into_iter()
            .filter(|(level, _)| *level <= tracing::Level::WARN)
            .map(|(_, message)| message)
            .collect();
        (out, warnings)
    }

    fn encrypted(name: &str) -> CookieRow {
        CookieRow {
            name: name.into(),
            value: String::new(),
            encrypted_bytes: vec![1, 2, 3],
        }
    }

    fn plain(name: &str) -> CookieRow {
        CookieRow {
            name: name.into(),
            value: "v".into(),
            encrypted_bytes: Vec::new(),
        }
    }

    fn rich_encrypted(name: &str) -> RichCookieRow {
        RichCookieRow {
            name: name.into(),
            value: String::new(),
            encrypted_bytes: vec![1, 2, 3],
            host_key: ".x.com".into(),
            path: "/".into(),
            expires_utc: 0,
            is_httponly: false,
            is_secure: true,
            samesite: 1,
        }
    }

    // MIK-11339: a missing Keychain key was invisible; it is now one warning.

    #[test]
    fn encrypted_rows_without_a_key_give_one_warning_with_the_count() {
        let rows = vec![encrypted("session_tok"), encrypted("auth_tok"), plain("p")];
        let (cookies, warnings) = warnings_during(|| decrypt_rows(rows, None, false));
        assert_eq!(cookies.len(), 1, "only the plaintext row survives");
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        let warning = &warnings[0];
        assert!(warning.contains("2 encrypted cookies skipped"), "{warning}");
        assert!(warning.contains("Keychain"), "names the cause: {warning}");
        // Cookie names never reach the warning.
        assert!(!warning.contains("tok"), "{warning}");
    }

    #[test]
    fn rich_encrypted_rows_without_a_key_give_one_warning_with_the_count() {
        let rows = vec![rich_encrypted("session_tok"), rich_encrypted("auth_tok")];
        let (cookies, warnings) = warnings_during(|| decrypt_rich_rows(rows, None, false));
        assert_eq!(
            cookies,
            [] as [crate::auth::cookies::storage_state::PlaywrightCookie; 0]
        );
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("2 encrypted cookies skipped"),
            "{warnings:?}"
        );
        assert!(warnings[0].contains("Keychain"), "{warnings:?}");
        assert!(!warnings[0].contains("tok"), "{warnings:?}");
    }

    #[test]
    fn no_encrypted_rows_and_no_key_stay_silent() {
        let (_, warnings) =
            warnings_during(|| decrypt_rows(vec![plain("a"), plain("b")], None, false));
        assert!(warnings.is_empty(), "{warnings:?}");
        let (_, warnings) = warnings_during(|| decrypt_rows(Vec::new(), None, false));
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    /// Review round 1 (MIK-11339): the no-key warning names no cookie, so the
    /// older per-row lines must not name one at any level either.
    #[test]
    fn no_log_line_at_any_level_names_a_cookie() {
        let key = [7u8; 16];
        let mut events = Vec::new();
        // No key: the per-row skip line.
        events.extend(events_during(|| decrypt_rows(vec![encrypted("plain_tok")], None, false)).1);
        events.extend(
            events_during(|| decrypt_rich_rows(vec![rich_encrypted("rich_tok")], None, false)).1,
        );
        // A key that cannot decrypt these bytes: the failure line.
        let failed =
            events_during(|| decrypt_rows(vec![encrypted("failing_tok")], Some(&key), false)).1;
        events.extend(failed.clone());
        events.extend(
            events_during(|| {
                decrypt_rich_rows(vec![rich_encrypted("failing_rich_tok")], Some(&key), false)
            })
            .1,
        );
        // Two no-key warnings and two failure warnings at the least.
        assert!(events.len() >= 4, "{events:?}");
        for (level, line) in &events {
            assert!(!line.contains("tok"), "{level}: {line}");
        }
        // The failure itself is still reported, only without the name.
        assert!(
            failed
                .iter()
                .any(|(level, line)| *level == tracing::Level::WARN
                    && line.contains("failed to decrypt")),
            "{failed:?}"
        );
    }

    #[test]
    fn a_present_key_gives_no_skipped_warning() {
        // The key is there, so nothing is skipped for lack of one; these bytes
        // fail to decrypt, which has its own, different warning.
        let key = [7u8; 16];
        let (_, warnings) =
            warnings_during(|| decrypt_rows(vec![encrypted("x")], Some(&key), false));
        assert!(
            warnings.iter().all(|w| !w.contains("skipped")),
            "{warnings:?}"
        );
    }
}
