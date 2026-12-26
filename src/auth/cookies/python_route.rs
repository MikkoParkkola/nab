// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! The Python route (`browser_cookie3`): the script, its records and their
//! mapping to scoped cookies (MIK-11441 step 1b-1). Fail closed: a record whose
//! scope cannot be established is dropped, and an unknown flag reads as the
//! stricter value.

use serde::Deserialize;

use super::scope::ScopedCookie;

/// Seconds between 1601-01-01 and 1970-01-01.
const UNIX_EPOCH_IN_CHROMIUM_SECS: f64 = 11_644_473_600.0;

/// The script's text; only `{BROWSER}` (a fixed name from a closed set) is filled
/// in. The first argument is the JSON list of host candidates; an optional second
/// argument is one cookie database for the module to read. Neither is ever part of
/// the script text. It prints a
/// JSON list of records, or an object with an `__error__` key on failure.
pub(super) const SCRIPT: &str = r#"
import json
import sys
try:
    import browser_cookie3 as bc
    request_domains = json.loads(sys.argv[1])
    kwargs = {"cookie_file": sys.argv[2]} if len(sys.argv) > 2 else {}
    cj = bc.{BROWSER}(**kwargs)

    def matches_single_cookie_domain(cookie_domain, request_domain):
        if cookie_domain.startswith('.'):
            parent = cookie_domain[1:]
            return request_domain == parent or request_domain.endswith('.' + parent)
        return cookie_domain == request_domain

    def matches_cookie_domain(cookie_domain, request_domains):
        return any(matches_single_cookie_domain(cookie_domain, d) for d in request_domains)

    records = []
    for c in cj:
        if not matches_cookie_domain(c.domain, request_domains):
            continue
        records.append({
            "name": c.name, "value": c.value, "domain": c.domain, "path": c.path,
            "secure": bool(c.secure),
            "http_only": any(str(k).lower() == "httponly" for k in getattr(c, "_rest", {})),
            "expires": c.expires,
            "domain_specified": bool(c.domain_specified),
            "domain_initial_dot": bool(c.domain_initial_dot),
            "path_specified": bool(c.path_specified),
        })
    print(json.dumps(records))
except Exception as e:
    print(json.dumps({"__error__": str(e)}))
"#;

/// One cookie as the script prints it. Every field but the name may be absent.
#[derive(Debug, Deserialize)]
pub(super) struct PythonCookie {
    name: String,
    value: Option<String>,
    domain: Option<String>,
    path: Option<String>,
    secure: Option<bool>,
    http_only: Option<bool>,
    expires: Option<f64>,
    domain_specified: Option<bool>,
    domain_initial_dot: Option<bool>,
    path_specified: Option<bool>,
}

/// Parse the script's output; anything but a list of records (an error object,
/// text that is no JSON) reads as no cookies.
pub(super) fn parse_records(stdout: &str) -> Vec<PythonCookie> {
    serde_json::from_str(stdout).unwrap_or_default()
}

impl PythonCookie {
    /// The scoped cookie for this record, or `None` when its scope cannot be
    /// established. `order` breaks ties between equal paths (source order).
    ///
    /// A domain cookie is one with both `domain_specified` and
    /// `domain_initial_dot`; no signal means exact host only. The path counts
    /// only when `path_specified` and it starts with `/`. A missing `secure`
    /// reads as true. `expires` of `None` or `0` is a session cookie; a number
    /// is Unix seconds.
    pub(super) fn into_scoped(self, order: i64) -> Option<ScopedCookie> {
        let domain = self.domain.filter(|domain| !domain.is_empty())?;
        let path = self
            .path
            .filter(|path| self.path_specified == Some(true) && path.starts_with('/'))?;
        let is_domain_cookie =
            self.domain_specified == Some(true) && self.domain_initial_dot == Some(true);
        let bare = domain.trim_start_matches('.');
        let host_key = if is_domain_cookie {
            format!(".{bare}")
        } else {
            bare.to_owned()
        };
        Some(ScopedCookie {
            name: self.name,
            value: self.value.unwrap_or_default(),
            host_key,
            path,
            expires_utc: expiry_to_chromium(self.expires)?,
            is_secure: self.secure.unwrap_or(true),
            creation_utc: order,
            is_httponly: self.http_only.unwrap_or(false),
            // browser_cookie3 does not report SameSite.
            samesite: -1,
        })
    }
}

/// Unix seconds to Chromium microseconds since 1601; `None` or `0` is a session
/// cookie (`0`). A negative or non-finite number cannot be read: `None`.
fn expiry_to_chromium(expires: Option<f64>) -> Option<i64> {
    let secs = expires.unwrap_or(0.0);
    if !secs.is_finite() || secs < 0.0 {
        return None;
    }
    if secs == 0.0 {
        return Some(0);
    }
    let micros = (secs + UNIX_EPOCH_IN_CHROMIUM_SECS) * 1_000_000.0;
    // A value past the range saturates: an absurdly distant expiry stays valid.
    Some(if micros >= i64::MAX as f64 {
        i64::MAX
    } else {
        micros as i64
    })
}

/// The identity two readers agree on: host key without its leading dot
/// (lower-cased), name, path.
pub(super) type MergeKey = (String, String, String);

pub(super) fn merge_key(host_key: &str, name: &str, path: &str) -> MergeKey {
    (
        host_key.trim_start_matches('.').to_ascii_lowercase(),
        name.to_owned(),
        path.to_owned(),
    )
}

/// What the merge left out, by reason.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Drops {
    pub(super) partitioned: usize,
    pub(super) several_profiles: usize,
    pub(super) ambiguous: usize,
    pub(super) no_native_record: usize,
}

impl Drops {
    /// One line per reason that dropped something, on stderr: counts only,
    /// never a name, a domain or a value.
    pub(super) fn report(&self) {
        use std::io::Write as _;
        for (reason, count) in [
            ("partitioned", self.partitioned),
            ("several profiles", self.several_profiles),
            ("ambiguous", self.ambiguous),
            ("no native record", self.no_native_record),
        ] {
            if count > 0 {
                let _ = writeln!(std::io::stderr(), "cookies dropped ({reason}): {count}");
            }
        }
    }
}

/// Merge the Python cookies into a Chromium store the native reader could not
/// fully decrypt: the native rows supply the scope, Python only the value.
/// `readable` are the decrypted native cookies (kept as they are), `sealed` the
/// scope-only records of the rows no key opened, `partitioned` the identities
/// of the partitioned rows. Fail closed: a Python cookie is taken only when
/// exactly one sealed record matches it (down to a host-only against a
/// domain-wide host key: the Python value never takes a broader scope), it is
/// the only Python candidate for that identity, the native read used a single
/// profile and the identity is not a partitioned one.
pub(super) fn merge(
    python: Vec<ScopedCookie>,
    readable: &[ScopedCookie],
    sealed: &[ScopedCookie],
    partitioned: &[MergeKey],
    single_profile: bool,
) -> (Vec<ScopedCookie>, Drops) {
    let key = |cookie: &ScopedCookie| merge_key(&cookie.host_key, &cookie.name, &cookie.path);
    let mut merged = readable.to_vec();
    let mut drops = Drops::default();
    let mut candidates: std::collections::HashMap<MergeKey, usize> =
        std::collections::HashMap::new();
    for cookie in &python {
        *candidates.entry(key(cookie)).or_default() += 1;
    }
    for cookie in python {
        let identity = key(&cookie);
        if readable.iter().any(|native| key(native) == identity) {
            continue; // the native value stands
        }
        if partitioned.contains(&identity) {
            drops.partitioned += 1;
        } else if !single_profile {
            drops.several_profiles += 1;
        } else if candidates[&identity] > 1 {
            drops.ambiguous += 1;
        } else {
            let mut matches = sealed.iter().filter(|native| key(native) == identity);
            match (matches.next(), matches.next()) {
                (Some(native), None) if native.host_key.eq_ignore_ascii_case(&cookie.host_key) => {
                    merged.push(ScopedCookie {
                        value: cookie.value,
                        ..native.clone()
                    });
                }
                (Some(_), None) | (None, _) => drops.no_native_record += 1,
                (Some(_), Some(_)) => drops.ambiguous += 1,
            }
        }
    }
    (merged, drops)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(json: &str) -> Option<ScopedCookie> {
        parse_records(&format!("[{json}]")).pop()?.into_scoped(7)
    }

    const BASE: &str =
        r#""name":"n","value":"v","domain":"example.com","path":"/","path_specified":true"#;

    #[test]
    fn host_only_unless_both_domain_flags_are_true() {
        let host_only = |extra: &str| record(&format!("{{{BASE}{extra}}}")).unwrap().host_key;
        assert_eq!(host_only(""), "example.com");
        assert_eq!(host_only(r#","domain_specified":true"#), "example.com");
        assert_eq!(host_only(r#","domain_initial_dot":true"#), "example.com");
        assert_eq!(
            host_only(r#","domain_specified":true,"domain_initial_dot":true"#),
            ".example.com"
        );
    }

    #[test]
    fn an_unusable_path_or_domain_drops_the_cookie() {
        assert!(record(r#"{"name":"n","domain":"example.com","path":"/"}"#).is_none());
        assert!(
            record(r#"{"name":"n","domain":"example.com","path":"a","path_specified":true}"#)
                .is_none()
        );
        assert!(record(r#"{"name":"n","path":"/","path_specified":true}"#).is_none());
        assert!(record(r#"{"name":"n","domain":"","path":"/","path_specified":true}"#).is_none());
    }

    #[test]
    fn an_absent_secure_flag_reads_as_secure() {
        assert!(record(&format!("{{{BASE}}}")).unwrap().is_secure);
        assert!(
            !record(&format!(r#"{{{BASE},"secure":false}}"#))
                .unwrap()
                .is_secure
        );
    }

    #[test]
    fn expiry_boundaries() {
        let expires = |value: &str| record(&format!(r#"{{{BASE},"expires":{value}}}"#));
        assert_eq!(expires("null").unwrap().expires_utc, 0);
        assert_eq!(expires("0").unwrap().expires_utc, 0);
        assert!(expires("-1").is_none());
        // 1 s after 1970-01-01 in Chromium microseconds.
        assert_eq!(
            expires("1").unwrap().expires_utc,
            11_644_473_601 * 1_000_000
        );
        assert_eq!(expires("1e300").unwrap().expires_utc, i64::MAX);
    }

    #[test]
    fn an_error_object_or_text_is_no_cookies() {
        assert!(parse_records(r#"{"__error__":"no module"}"#).is_empty());
        assert!(parse_records("not json").is_empty());
    }

    /// MIK-11457: the host list reaches the program as an argument, never inside its
    /// text. A stub `browser_cookie3` (found through the child's PYTHONPATH only)
    /// returns one cookie whose domain is the awkward host itself.
    #[test]
    #[cfg(unix)]
    fn a_host_with_a_quote_and_a_newline_reaches_the_script_unchanged() {
        use super::super::CookieSource;
        let host = "a\"b\\c\nd.example";
        let jar = std::path::Path::new("/some/Cookies");
        let args = CookieSource::Chrome
            .python_route_args(host, Some(jar))
            .expect("args");
        let program = args[1].to_string_lossy().into_owned();
        assert_eq!(args[0], "-c");
        assert!(!program.contains("d.example"), "host sits in the program");
        assert_eq!(
            args.last().map(std::ffi::OsString::as_os_str),
            Some(jar.as_os_str())
        );

        let usable = std::process::Command::new("python3")
            .args(["-c", "pass"])
            .status()
            .is_ok_and(|s| s.success());
        if !usable {
            assert!(
                std::env::var_os("NAB_REQUIRE_PYTHON").is_none(),
                "NAB_REQUIRE_PYTHON is set but python3 is not usable"
            );
            return;
        }
        let stub = tempfile::tempdir().expect("stub dir");
        std::fs::write(
            stub.path().join("browser_cookie3.py"),
            r"import os


class _C:
    name = 'n'
    value = 'v'
    path = '/'
    secure = True
    expires = 0
    domain_specified = False
    domain_initial_dot = False
    path_specified = True
    _rest = {}
    domain = os.environ['STUB_HOST']


def chrome(**kwargs):
    # The cookie database must arrive exactly when one was given, and unchanged;
    # raise (not assert, which python -O drops) and tell absent from None.
    want = os.environ.get('STUB_FILE')
    if want is None:
        if 'cookie_file' in kwargs:
            raise SystemExit('cookie_file passed without a database: %r' % (kwargs['cookie_file'],))
    elif kwargs.get('cookie_file') != want:
        raise SystemExit('wrong cookie_file: %r' % (kwargs.get('cookie_file'),))
    return [_C()]
",
        )
        .expect("write stub");
        let run = |args: &[std::ffi::OsString], file: Option<&std::path::Path>| {
            let mut command = std::process::Command::new("python3");
            command
                .args(args)
                .env("PYTHONPATH", stub.path())
                .env("STUB_HOST", host)
                .env_remove("STUB_FILE");
            if let Some(file) = file {
                command.env("STUB_FILE", file);
            }
            let output = command.output().expect("run python3");
            let records = parse_records(&String::from_utf8_lossy(&output.stdout));
            assert_eq!(
                records.len(),
                1,
                "stdout: {:?} stderr: {:?}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(records[0].domain.as_deref(), Some(host));
        };
        run(&args, Some(jar));
        let no_file = CookieSource::Chrome
            .python_route_args(host, None)
            .expect("args");
        assert!(!no_file[1].to_string_lossy().contains("d.example"));
        run(&no_file, None);
    }

    fn cookie(host_key: &str, name: &str, value: &str) -> ScopedCookie {
        ScopedCookie {
            name: name.into(),
            value: value.into(),
            host_key: host_key.into(),
            path: "/".into(),
            expires_utc: 0,
            is_secure: false,
            creation_utc: 1,
            is_httponly: false,
            samesite: -1,
        }
    }

    #[test]
    fn a_python_value_never_takes_a_broader_scope_or_a_second_candidate() {
        let sealed = [cookie(".h.test", "wide", ""), cookie("h.test", "dup", "")];
        let python = vec![
            // Host-only in Python, domain-wide natively: a different cookie.
            cookie("h.test", "wide", "x"),
            // Two Python candidates for one sealed row.
            cookie("h.test", "dup", "a"),
            cookie("h.test", "dup", "b"),
        ];
        let (merged, drops) = merge(python, &[], &sealed, &[], true);
        assert_eq!(merged.len(), 0, "nothing is merged");
        assert_eq!(
            drops,
            Drops {
                partitioned: 0,
                several_profiles: 0,
                ambiguous: 2,
                no_native_record: 1
            }
        );
    }

    #[test]
    fn the_merge_is_fail_closed() {
        let sealed = [
            cookie("h.test", "ctl", ""),
            cookie("h.test", "amb", ""),
            cookie(".h.test", "amb", ""),
            cookie("h.test", "part", ""),
        ];
        let readable = [cookie("h.test", "plain", "native")];
        let partitioned = [merge_key("h.test", "part", "/")];
        let python = vec![
            cookie("h.test", "ctl", "ctlval"),
            cookie("h.test", "amb", "x"),
            cookie("h.test", "ghost", "x"),
            cookie("h.test", "part", "x"),
            cookie("h.test", "plain", "python"),
        ];
        let (merged, drops) = merge(python.clone(), &readable, &sealed, &partitioned, true);
        let names: Vec<&str> = merged.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["plain", "ctl"]);
        assert_eq!(
            merged[0].value, "native",
            "a native value is never replaced"
        );
        assert_eq!(
            merged[1].value, "ctlval",
            "the unique match takes the Python value"
        );
        assert_eq!(
            drops,
            Drops {
                partitioned: 1,
                several_profiles: 0,
                ambiguous: 1,
                no_native_record: 1
            }
        );
        // Two profiles: nothing is recovered.
        let (merged, drops) = merge(python, &readable, &sealed, &partitioned, false);
        assert_eq!(merged.len(), 1);
        assert_eq!(drops.several_profiles, 3);
    }
}
