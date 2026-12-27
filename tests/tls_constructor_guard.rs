// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Guard for TLS client constructors clippy's `disallowed-methods` cannot see
//! (trait methods such as `Default::default`). Every reqwest client must get
//! its TLS config from `src/tls.rs`.
//!
//! A deliberate exception carries `tls-guard: allow (<reason>)` on the same
//! line.

use std::path::{Path, PathBuf};

/// Patterns that build a reqwest client without nab's TLS config. A bare
/// `Client::default()` / `ClientBuilder::default()` counts only at an
/// identifier boundary, so `AcceleratedClient::default()` does not match.
const QUALIFIED: &[&str] = &["reqwest::get(", "reqwest::blocking::get("];
const BARE: &[&str] = &["Client::default()", "ClientBuilder::default()"];
/// Reported for `Default::default()` typed as a reqwest client or builder:
/// `let c: Client = Default::default();`,
/// `<reqwest::Client as Default>::default()`.
const DEFAULT_CALL: &str = "Default::default() as a reqwest Client/ClientBuilder";
const ALLOW: &str = "tls-guard: allow";

fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// True when `word` occurs in `line` with no identifier character before it
/// and none after it, except `Builder` (so `ClientBuilder` counts as `Client`).
fn has_type_word(line: &str, word: &str) -> bool {
    let mut rest = line;
    while let Some(at) = rest.find(word) {
        let before = rest[..at].chars().next_back();
        let after = &rest[at + word.len()..];
        let next = after.chars().next();
        let ends_here = !next.is_some_and(is_ident) || after.starts_with("Builder");
        if !before.is_some_and(is_ident) && ends_here {
            return true;
        }
        rest = after;
    }
    false
}

fn violations_in(line: &str) -> Vec<&'static str> {
    let code = line.trim_start();
    if code.starts_with("//") || line.contains(ALLOW) {
        return Vec::new();
    }
    let mut found: Vec<&'static str> = QUALIFIED
        .iter()
        .copied()
        .filter(|p| line.contains(p))
        .collect();
    for pattern in BARE {
        if has_type_word(line, pattern) {
            found.push(pattern);
        }
    }
    let default_call =
        line.contains("Default::default()") || line.contains("as Default>::default()");
    if default_call && found.is_empty() && has_type_word(line, "Client") {
        found.push(DEFAULT_CALL);
    }
    found
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

#[test]
fn matcher_catches_each_pattern_and_respects_boundaries() {
    assert_eq!(
        violations_in("let c = reqwest::Client::default();"),
        ["Client::default()"]
    );
    assert_eq!(
        violations_in("let c = Client::default();"),
        ["Client::default()"]
    );
    assert_eq!(
        violations_in("let b = reqwest::ClientBuilder::default();"),
        ["ClientBuilder::default()"]
    );
    assert_eq!(violations_in("reqwest::get(url).await"), ["reqwest::get("]);
    assert_eq!(
        violations_in("reqwest::blocking::get(url)"),
        ["reqwest::blocking::get("]
    );
    let none: Vec<&str> = Vec::new();
    assert_eq!(
        violations_in("let c: reqwest::Client = Default::default();"),
        [DEFAULT_CALL]
    );
    assert_eq!(
        violations_in("let c: Client = Default::default();"),
        [DEFAULT_CALL]
    );
    assert_eq!(
        violations_in("let c = <reqwest::Client as Default>::default();"),
        [DEFAULT_CALL]
    );
    assert_eq!(
        violations_in("let b = <ClientBuilder as Default>::default();"),
        [DEFAULT_CALL]
    );
    assert_eq!(
        violations_in("let b: reqwest::blocking::ClientBuilder = Default::default();"),
        [DEFAULT_CALL]
    );
    assert_eq!(
        violations_in("let a: AcceleratedClient = Default::default();"),
        none
    );
    assert_eq!(violations_in("let o: Options = Default::default();"), none);
    assert_eq!(violations_in("let c = AcceleratedClient::default();"), none);
    assert_eq!(
        violations_in("//! reqwest::blocking::get(url).text()"),
        none
    );
    assert_eq!(
        violations_in("Client::default() // tls-guard: allow (test)"),
        none
    );
}

#[test]
fn no_reqwest_client_bypasses_the_shared_tls_config() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    for dir in ["src", "crates"] {
        let path = root.join(dir);
        if path.is_dir() {
            rust_files(&path, &mut files);
        }
    }
    let tls_module = root.join("src/tls");
    let mut problems = Vec::new();
    for file in files {
        if file == root.join("src/tls.rs") || file.starts_with(&tls_module) {
            continue;
        }
        let text = std::fs::read_to_string(&file).unwrap();
        for (number, line) in text.lines().enumerate() {
            for pattern in violations_in(line) {
                problems.push(format!(
                    "{}:{}: {pattern}",
                    file.strip_prefix(root).unwrap().display(),
                    number + 1
                ));
            }
        }
    }
    assert_eq!(
        problems,
        Vec::<String>::new(),
        "reqwest clients must use nab::tls builders"
    );
}
