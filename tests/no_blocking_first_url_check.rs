// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0

//! MIK-11415.PROXY.21: no nab code calls `AcceleratedClient::check_url`.
//!
//! `check_url` resolves a name with a blocking call. It stays public for a
//! synchronous library user, but every nab command and tool runs on an async
//! runtime, where the call holds a worker thread for the length of the lookup.
//! `request_safe` (and `get_checked` on top of it) vets the first URL with the
//! same rule on an awaited lookup, so nab callers need no early blocking check.
//!
//! The scan reads every source file under `src` except `src/http_client.rs`,
//! which defines the method. It drops comments and every item gated by
//! `#[cfg(test)]` (an inline module, a function, or an out-of-line `mod x;`
//! together with that module's file), and keeps scanning the rest of the file.
//! A call is found across whitespace and line breaks, as a method
//! (`client.check_url(..)`) or an associated function (`Type::check_url(..)`).
//! It names the two directories that matter and asserts it saw them:
//! `src/cmd` (the `nab` commands) and `src/bin` (the `nab-mcp` server and the
//! other binaries).

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use regex::Regex;

/// Every `.rs` file under `start`, found without recursion.
fn sources_under(start: PathBuf) -> Vec<PathBuf> {
    let mut pending = vec![start];
    let mut found = Vec::new();
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).expect("read a source directory") {
            let path = entry.expect("a directory entry").path();
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                found.push(path);
            }
        }
    }
    found
}

/// The byte index just past the `}` that closes the `{` at `open`. Braces in
/// string and character literals do not count.
fn past_closing_brace(text: &str, open: usize) -> usize {
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut at = open;
    while at < bytes.len() {
        match bytes[at] {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return at + 1;
                }
            }
            b'"' => at = past_string(bytes, at),
            b'\'' => at = past_char(bytes, at),
            _ => {}
        }
        at += 1;
    }
    bytes.len()
}

/// The index of the closing quote of the string literal opening at `at`
/// (a raw string `r#"..."#` is told by the `#` run before the quote).
fn past_string(bytes: &[u8], at: usize) -> usize {
    let hash_run = bytes[..at]
        .iter()
        .rev()
        .take_while(|byte| **byte == b'#')
        .count();
    let raw = bytes[..at - hash_run].last() == Some(&b'r');
    let hashes = if raw { hash_run } else { 0 };
    let mut end = at + 1;
    while end < bytes.len() {
        if !raw && bytes[end] == b'\\' {
            end += 2;
            continue;
        }
        let closes = bytes[end] == b'"' && bytes[end + 1..].iter().take(hashes).all(|b| *b == b'#');
        if closes {
            return end + hashes;
        }
        end += 1;
    }
    bytes.len()
}

/// The index of the closing quote of the character literal opening at `at`,
/// or `at` itself for a lifetime such as `'a`.
fn past_char(bytes: &[u8], at: usize) -> usize {
    let escaped = bytes.get(at + 1) == Some(&b'\\');
    if escaped {
        let close = bytes[at + 3..].iter().position(|byte| *byte == b'\'');
        return close.map_or(at, |offset| at + 3 + offset);
    }
    if bytes.get(at + 2) == Some(&b'\'') {
        return at + 2;
    }
    at
}

/// An out-of-line module a `#[cfg(test)]` attribute gates: its `#[path]`
/// attribute, if any, and its name.
type GatedModule = (Option<String>, String);

/// How far the item that follows a `#[cfg(test)]` attribute reaches in
/// `after` (the text past the attribute), and the module it declares, if it is
/// an out-of-line `mod name;`.
fn gated_item(after: &str) -> (usize, Option<GatedModule>) {
    let attribute = Regex::new(r"^\s*#\[([^\]]*)\]").expect("attribute pattern");
    let path_value = Regex::new(r#"^path\s*=\s*"([^"]*)""#).expect("path pattern");
    let module_head = Regex::new(r"(?:^|\s)mod\s+(\w+)\s*$").expect("module pattern");
    let mut start = 0;
    let mut path = None;
    while let Some(found) = attribute.captures(&after[start..]) {
        if let Some(value) = path_value.captures(found[1].trim()) {
            path = Some(value[1].to_owned());
        }
        start += found.get(0).expect("whole match").end();
    }
    let Some(offset) = after[start..].find(['{', ';']) else {
        return (after.len(), None);
    };
    let at = start + offset;
    if after.as_bytes()[at] == b';' {
        let name = module_head
            .captures(&after[start..at])
            .map(|found| found[1].to_owned());
        return (at + 1, name.map(|name| (path, name)));
    }
    (past_closing_brace(after, at), None)
}

/// `text` without comments and without every item gated by `#[cfg(test)]`,
/// and the out-of-line modules those attributes gate.
fn production_text(text: &str) -> (String, Vec<GatedModule>) {
    let attribute = Regex::new(r"(?m)^[ \t]*#\[cfg\(test\)\]").expect("attribute pattern");
    let text = strip_comments(text);
    let mut kept = String::new();
    let mut gated = Vec::new();
    let mut rest = text.as_str();
    while let Some(found) = attribute.find(rest) {
        kept.push_str(&rest[..found.start()]);
        let after = &rest[found.end()..];
        let (length, module) = gated_item(after);
        gated.extend(module);
        rest = &after[length..];
    }
    kept.push_str(rest);
    (kept, gated)
}

/// `text` with every comment (line, block, nested block) replaced by nothing or
/// one space; string and character literals are copied whole, so a `//` or a
/// `/*` inside one starts no comment.
fn strip_comments(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let next = bytes.get(at + 1).copied();
        match (bytes[at], next) {
            (b'/', Some(b'/')) => {
                while at < bytes.len() && bytes[at] != b'\n' {
                    at += 1;
                }
            }
            (b'/', Some(b'*')) => {
                let mut depth = 0usize;
                while at < bytes.len() {
                    let pair = (bytes[at], bytes.get(at + 1).copied());
                    if pair == (b'/', Some(b'*')) {
                        depth += 1;
                        at += 2;
                    } else if pair == (b'*', Some(b'/')) {
                        depth -= 1;
                        at += 2;
                        if depth == 0 {
                            break;
                        }
                    } else {
                        at += 1;
                    }
                }
                out.push(b' ');
            }
            (quote @ (b'"' | b'\''), _) => {
                let end = if quote == b'"' {
                    past_string(bytes, at)
                } else {
                    past_char(bytes, at)
                };
                let stop = end.min(bytes.len() - 1);
                out.extend_from_slice(&bytes[at..=stop]);
                at = stop + 1;
            }
            (byte, _) => {
                out.push(byte);
                at += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The files `file` declares as test-only modules.
fn gated_files(file: &Path, gated: &[GatedModule]) -> Vec<PathBuf> {
    let directory = file.parent().expect("a file has a directory");
    let stem = file
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    let module_directory = if matches!(stem, "mod" | "lib" | "main") {
        directory.to_path_buf()
    } else {
        directory.join(stem)
    };
    let mut files = Vec::new();
    for (path, name) in gated {
        if let Some(path) = path {
            files.push(directory.join(path));
        } else {
            files.push(module_directory.join(format!("{name}.rs")));
            files.push(module_directory.join(name).join("mod.rs"));
        }
    }
    files
}

#[test]
fn no_production_code_calls_the_blocking_first_url_check() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let files = sources_under(root.join("src"));
    for directory in ["src/cmd", "src/bin"] {
        assert!(
            files
                .iter()
                .any(|file| file.starts_with(root.join(directory))),
            "the scan saw no file under {directory}"
        );
    }

    let mut production = Vec::new();
    let mut test_only: HashSet<PathBuf> = HashSet::new();
    for file in &files {
        let text = std::fs::read_to_string(file).expect("read a source file");
        if text.contains("#![cfg(test)]") {
            test_only.insert(file.clone());
            continue;
        }
        let (kept, gated) = production_text(&text);
        test_only.extend(gated_files(file, &gated));
        production.push((file.clone(), kept));
    }

    let helper = root.join("src/cmd/first_url.rs");
    let mut offenders = Vec::new();
    for (file, kept) in &production {
        if *file == helper || test_only.contains(file) {
            continue;
        }
        let relative = file.strip_prefix(root).unwrap_or(file).display();
        offenders.extend(
            calls_in(kept)
                .into_iter()
                .map(|c| format!("{relative}: ...{c}")),
        );
    }

    assert!(
        offenders.is_empty(),
        "only src/cmd/first_url.rs may call the blocking check_url (on the \
         blocking pool); these production files call it:\n{}",
        offenders.join("\n")
    );
}

/// The calls of `check_url` in production text (comments and test items already
/// gone): the text of the line up to the call's opening parenthesis. The
/// method's own definition (`fn check_url(`) is not a call.
fn calls_in(kept: &str) -> Vec<String> {
    let call = Regex::new(r"\bcheck_url\s*\(").expect("call pattern");
    call.find_iter(kept)
        .filter(|found| !kept[..found.start()].trim_end().ends_with("fn"))
        .map(|found| {
            let line = kept[..found.end()].rsplit('\n').next().unwrap_or_default();
            line.trim().to_owned()
        })
        .collect()
}

/// The spellings that must not fool the scan, one row each: the text, and how
/// many calls it holds.
#[test]
fn the_scan_reads_tricky_spellings_correctly() {
    let rows: [(&str, usize); 10] = [
        ("client.check_url(url)?;", 1),
        ("client\n    .check_url\n    (url)?;", 1),
        ("AcceleratedClient::check_url(&client, url)?;", 1),
        ("client.check_url /* note */ (url)?;", 1),
        ("// client.check_url(url)", 0),
        ("/* client.check_url(url) */ let x = 1;", 0),
        ("let g = \"src/**/*.rs\"; client.check_url(url)?;", 1),
        ("let s = \"#[cfg(test)]\"; client.check_url(url)?;", 1),
        ("pub fn check_url(&self, url: &str) -> Result<()> {", 0),
        (
            "fn real() {}\n#[cfg(test)]\nmod t {\n    fn f() { c.check_url(u); }\n}\nfn after() { c.check_url(u); }",
            1,
        ),
    ];
    for (text, calls) in rows {
        let (kept, _) = production_text(text);
        assert_eq!(calls_in(&kept).len(), calls, "{text:?} -> {kept:?}");
    }
}
