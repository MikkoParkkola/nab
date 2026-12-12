//! Every production `AcceleratedClient` in nab is built guarded
//! (MIK-11358.SSRF.5).
//!
//! `AcceleratedClient::new()` and its siblings follow redirects and connect to
//! whatever address a name resolves to. They are for tests and for trusted
//! fixed URLs. Any client that sends to a URL a user, a page or a redirect
//! can influence is built with `AcceleratedClient::new_guarded`, which
//! refuses a disallowed address at connect time. This test fails when a
//! production call to an unguarded constructor appears outside the allow-list
//! below, so "every nab fetch path is guarded" stays true.

use std::path::{Path, PathBuf};

/// Production files that may build an unguarded client, with the reason.
const TRUSTED: &[(&str, &str)] = &[
    ("src/http_client.rs", "defines the constructors"),
    (
        "src/cmd/validate.rs",
        "`nab validate` fetches fixed example URLs of its own",
    ),
];

/// Constructors that build a client with no SSRF guard.
const UNGUARDED: &[&str] = &[
    "AcceleratedClient::new(",
    "AcceleratedClient::new_http1_only(",
    "AcceleratedClient::new_no_redirect(",
    "AcceleratedClient::with_profile(",
];

fn rust_files(dir: &Path, found: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("read source directory") {
        let path = entry.expect("directory entry").path();
        if path.is_dir() {
            rust_files(&path, found);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            found.push(path);
        }
    }
}

/// Whether a file holds only test code, by its name or directory.
fn is_test_file(relative: &str) -> bool {
    relative
        .split('/')
        .any(|part| part.contains("test") && part != "src")
}

/// The lines of `text` before its test module, if it has one.
fn production_lines(text: &str) -> Vec<&str> {
    let lines: Vec<&str> = text.lines().collect();
    let end = lines
        .iter()
        .enumerate()
        .find(|(index, line)| {
            line.trim() == "#[cfg(test)]"
                && lines
                    .get(index + 1)
                    .is_some_and(|next| next.trim_start().contains("mod "))
        })
        .map_or(lines.len(), |(index, _)| index);
    lines[..end].to_vec()
}

#[test]
fn every_production_client_is_built_guarded() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    rust_files(&root.join("src"), &mut files);
    assert!(files.len() > 50, "found only {} source files", files.len());

    let mut offenders = Vec::new();
    for file in files {
        let relative = file
            .strip_prefix(root)
            .expect("file under the crate")
            .to_string_lossy()
            .replace('\\', "/");
        if is_test_file(&relative) || TRUSTED.iter().any(|(path, _)| *path == relative) {
            continue;
        }
        let text = std::fs::read_to_string(&file).expect("read source file");
        for (number, line) in production_lines(&text).into_iter().enumerate() {
            let code = line.trim_start();
            if code.starts_with("//") {
                continue;
            }
            if UNGUARDED
                .iter()
                .any(|constructor| code.contains(constructor))
            {
                offenders.push(format!("{relative}:{}: {code}", number + 1));
            }
        }
    }

    assert!(
        offenders.is_empty(),
        "these production sites build an unguarded AcceleratedClient; use \
         AcceleratedClient::new_guarded, or add the file to TRUSTED with the \
         reason it only fetches fixed URLs:\n{}",
        offenders.join("\n")
    );
}

#[test]
fn the_allow_list_names_files_that_exist() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    for (path, _) in TRUSTED {
        assert!(
            root.join(path).is_file(),
            "{path} is on the allow-list but missing"
        );
    }
}
