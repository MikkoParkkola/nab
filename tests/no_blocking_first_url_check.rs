// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0

//! MIK-11415.PROXY.21: no nab code calls `AcceleratedClient::check_url`.
//!
//! `check_url` resolves a name with a blocking call. It stays public for a
//! synchronous library user, but every nab command and tool runs on an async
//! runtime, where the call holds a worker thread for the length of the lookup.
//! `request_safe` (and `get_checked` on top of it) vets the first URL with the
//! same rule on an awaited lookup, so nab callers need no early blocking check.
//!
//! The scan reads every production source file under `src` except
//! `src/http_client.rs`, which defines the method and tests it. It names the
//! two directories that matter and asserts it saw them: `src/cmd` (the `nab`
//! commands) and `src/bin` (the `nab-mcp` server and the other binaries).
//! Comment lines, test files and everything from a `#[cfg(test)]` module on are
//! skipped.

use std::path::{Path, PathBuf};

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

/// A path component that marks a file as test code (`src` itself never does).
fn names_tests(relative: &str) -> bool {
    relative
        .split('/')
        .any(|part| part != "src" && part.contains("test"))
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

    let mut offenders = Vec::new();
    for file in &files {
        let relative = file
            .strip_prefix(root)
            .expect("a file under the crate")
            .to_string_lossy()
            .replace('\\', "/");
        if relative == "src/http_client.rs" || names_tests(&relative) {
            continue;
        }
        let text = std::fs::read_to_string(file).expect("read a source file");
        let mut lines = text.lines().enumerate().peekable();
        while let Some((number, line)) = lines.next() {
            let code = line.trim();
            let opens_test_module = code == "#[cfg(test)]"
                && lines
                    .peek()
                    .is_some_and(|(_, next)| next.trim_start().contains("mod "));
            if opens_test_module {
                break;
            }
            if !code.starts_with("//") && code.contains(".check_url(") {
                offenders.push(format!("{relative}:{}: {code}", number + 1));
            }
        }
    }

    assert!(
        offenders.is_empty(),
        "these production sites call the blocking check_url; send through \
         request_safe, which vets the first URL on an awaited lookup:\n{}",
        offenders.join("\n")
    );
}
