// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11472 RM.3: three deprecated library items were deleted, and no name
//! comes back. `PrefetchManager`, `FetchOcrEnricher::enrich_images` and
//! `LoginFlow::save_session` are
//! gone from the public surface with no hidden twin; this test fails if any of
//! these names, as a whole word, appears anywhere under `src/` again (`enrich_images_checked`,
//! the replacement, is a different word: the underscore joins it).
//!
//! It reads the source text, not the compiled API: a public re-export, a type
//! alias, a method or a doc link that brings the name back all show up as the
//! word.

use std::fs;
use std::path::{Path, PathBuf};

const REMOVED: [&str; 3] = ["PrefetchManager", "enrich_images", "save_session"];

/// Whether `name` appears in `text` as a whole word, and not inside a longer
/// identifier.
fn has_word(text: &str, name: &str) -> bool {
    let joins_word = |c: char| c.is_alphanumeric() || c == '_';
    text.match_indices(name).any(|(start, _)| {
        let before = text[..start].chars().next_back();
        let after = text[start + name.len()..].chars().next();
        !before.is_some_and(joins_word) && !after.is_some_and(joins_word)
    })
}

/// Every `.rs` file below `root`, found with a work list.
fn all_rust_sources(root: &Path) -> Vec<PathBuf> {
    let mut pending = vec![root.to_path_buf()];
    let mut sources = Vec::new();
    while let Some(folder) = pending.pop() {
        for entry in fs::read_dir(&folder).expect("list a source folder") {
            let path = entry.expect("a folder entry").path();
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                sources.push(path);
            }
        }
    }
    sources
}

#[test]
fn the_removed_public_names_are_not_in_the_source_again() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let sources = all_rust_sources(&root);
    // The scan must have reached the files the removed items lived in and
    // were exported from (a broken walk would pass silently).
    for must_reach in ["prefetch.rs", "lib.rs", "fetch_integration.rs", "login.rs"] {
        assert!(
            sources
                .iter()
                .any(|file| file.file_name().is_some_and(|name| name == must_reach)),
            "the scan never reached {must_reach}"
        );
    }
    let mut hits = Vec::new();
    for file in &sources {
        let text = fs::read_to_string(file).expect("read a source file");
        for name in REMOVED {
            if has_word(&text, name) {
                hits.push(format!("{name} in {}", file.display()));
            }
        }
    }
    assert!(
        hits.is_empty(),
        "removed names are back:\n{}",
        hits.join("\n")
    );
}

/// The word test itself: a longer identifier is not the word, the replacement
/// is not the removed name, and a doc link is.
#[test]
fn a_whole_word_is_told_from_a_longer_name() {
    assert!(has_word(
        "pub use prefetch::PrefetchManager;",
        "PrefetchManager"
    ));
    assert!(has_word("[`Self::enrich_images`]", "enrich_images"));
    assert!(!has_word("enrich_images_checked(", "enrich_images"));
    assert!(!has_word(
        "fn enrich_images_respects_max()",
        "enrich_images"
    ));
    assert!(!has_word("MyPrefetchManagerExt", "PrefetchManager"));
}

/// The names and kinds of the `pub` items of a source file, outside its test
/// module: `fn parse`, `struct EarlyHints`, a `pub use` as its whole line.
fn public_items(text: &str) -> Vec<String> {
    let body = text.split("\nmod tests").next().unwrap_or(text);
    let mut items = Vec::new();
    for line in body.lines() {
        let Some(rest) = line.trim_start().strip_prefix("pub ") else {
            continue;
        };
        if let Some(path) = rest.strip_prefix("use ") {
            items.push(format!("use {}", path.trim_end_matches(';')));
            continue;
        }
        let rest = rest.strip_prefix("async ").unwrap_or(rest);
        let mut words = rest.split_whitespace();
        let (Some(kind), Some(name)) = (words.next(), words.next()) else {
            continue;
        };
        // A `pub` field (`pub links: Vec<..>`) is not an item.
        if ![
            "fn", "struct", "enum", "type", "const", "static", "trait", "mod",
        ]
        .contains(&kind)
        {
            continue;
        }
        let name: String = name
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect();
        items.push(format!("{kind} {name}"));
    }
    items.sort();
    items
}

fn expected(items: &[&str]) -> Vec<String> {
    let mut list: Vec<String> = items.iter().map(|item| (*item).to_owned()).collect();
    list.sort();
    list
}

/// A renamed twin would pass the name scan, so the public surface of the two
/// files the removed items lived in is pinned item by item: a new public item
/// there (under any name) fails here and needs a reason in this list.
#[test]
fn the_public_items_of_the_two_files_are_the_ones_that_remain() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let prefetch = fs::read_to_string(root.join("prefetch.rs")).expect("read prefetch.rs");
    assert_eq!(
        public_items(&prefetch),
        expected(&[
            "struct EarlyHints",
            "struct EarlyHintLink",
            "fn parse",
            "fn preloads",
            "fn preconnects",
            "fn dns_prefetches",
            "fn extract_link_hints",
        ])
    );
    let ocr = fs::read_to_string(root.join("content/ocr/fetch_integration.rs"))
        .expect("read fetch_integration.rs");
    assert_eq!(
        public_items(&ocr),
        expected(&[
            "struct FetchedBody",
            // Which pictures `add_picture_text` reads.
            "enum Pictures",
            "fn add_picture_text",
            "struct FetchOcrEnricher",
            "fn new",
            "fn with_engine_and_cache",
            "fn is_available",
            "fn describe_pictures",
        ])
    );
}

/// The crate root re-exports from `prefetch` only the early-hints items.
#[test]
fn the_crate_root_re_exports_only_the_early_hints_items_from_prefetch() {
    let lib = fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/lib.rs"))
        .expect("read lib.rs");
    let from_prefetch: Vec<&str> = lib
        .lines()
        .filter(|line| line.contains("prefetch::"))
        .map(str::trim)
        .collect();
    assert_eq!(
        from_prefetch,
        ["pub use prefetch::{EarlyHintLink, EarlyHints, extract_link_hints};"]
    );
}
