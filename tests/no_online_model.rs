// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11836: nab reads everything on this machine. It has no code that sends
//! pictures, sound or text to an online model, not even behind a switch. This
//! test reads the source and refuses the addresses such code would need.

use std::fs;
use std::path::{Path, PathBuf};

/// Hosts of online models, and the paths their servers and copies of them share.
const ADDRESSES: &[&str] = &[
    "api.anthropic.com",
    "api.openai.com",
    "generativelanguage.googleapis.com",
    "api.groq.com",
    "api.mistral.ai",
    "api.deepgram.com",
    "api.assemblyai.com",
    "openrouter.ai/api",
    "/v1/messages",
    "/v1/chat/completions",
    "/v1/audio/transcriptions",
    "/v1/embeddings",
    "ANTHROPIC_API_KEY",
    "OPENAI_API_KEY",
];

fn rust_files(dir: &Path, found: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).expect("read a source folder") {
        let path = entry.expect("entry").path();
        if path.is_dir() {
            rust_files(&path, found);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            found.push(path);
        }
    }
}

#[test]
fn the_source_names_no_online_model() {
    let mut files = Vec::new();
    rust_files(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        &mut files,
    );
    assert!(files.len() > 100, "found only {} files", files.len());
    let mut offenders = Vec::new();
    for file in &files {
        let source = fs::read_to_string(file).expect("read a source file");
        for address in ADDRESSES {
            if source.contains(address) {
                offenders.push(format!("{}: {address}", file.display()));
            }
        }
    }
    assert!(offenders.is_empty(), "{}", offenders.join("\n"));
}
