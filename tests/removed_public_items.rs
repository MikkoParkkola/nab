//! MIK-11472 RM.3: two deprecated library items were deleted, and neither name
//! comes back. `PrefetchManager` and `FetchOcrEnricher::enrich_images` are
//! gone from the public surface with no hidden twin; this test fails if either
//! whole-word name appears anywhere under `src/` again (`enrich_images_checked`,
//! the replacement, is a different word: the underscore joins it).
//!
//! It reads the source text, not the compiled API: a public re-export, a type
//! alias, a method or a doc link that brings the name back all show up as the
//! word.

use std::fs;
use std::path::{Path, PathBuf};

const REMOVED: [&str; 2] = ["PrefetchManager", "enrich_images"];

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
    assert!(sources.len() > 50, "the scan found {} files", sources.len());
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
