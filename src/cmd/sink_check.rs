// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Test-only helpers of the sink tables (MIK-11395 S7), shared by `nab` and
//! `nab-mcp` as one source file included with `#[path]`.

use std::collections::BTreeSet;

/// The values that occur more than once.
pub(crate) fn duplicates<'a>(values: impl Iterator<Item = &'a str>) -> Vec<&'a str> {
    let mut seen = BTreeSet::new();
    let mut again = BTreeSet::new();
    for value in values {
        if !seen.insert(value) {
            again.insert(value);
        }
    }
    again.into_iter().collect()
}

/// Whether `source` defines a real test named `name`: a `#[test]` or
/// `#[tokio::test]` sits on the function, it is not ignored, and the function
/// itself carries no `cfg` gate (a gate on its module is the table's business).
pub(crate) fn real_test(source: &str, name: &str) -> Result<(), String> {
    let lines: Vec<&str> = source.lines().collect();
    let plain = format!("fn {name}(");
    let asynchronous = format!("async fn {name}(");
    let Some(at) = lines.iter().position(|line| {
        let line = line.trim_start();
        line.starts_with(&plain) || line.starts_with(&asynchronous)
    }) else {
        return Err(format!("no `fn {name}(` in the source"));
    };
    // The attributes directly above the function; doc and plain comments
    // between them are skipped, anything else ends the block.
    let mut attributes = Vec::new();
    for line in lines[..at].iter().rev().map(|line| line.trim()) {
        if line.starts_with("#[") {
            attributes.push(line);
        } else if !line.starts_with("//") {
            break;
        }
    }
    let is_test = attributes
        .iter()
        .any(|a| a.starts_with("#[test]") || a.starts_with("#[tokio::test"));
    if !is_test {
        return Err(format!("`{name}` is not a #[test] or #[tokio::test]"));
    }
    let disabling = attributes.iter().find(|a| {
        a.starts_with("#[ignore") || a.starts_with("#[cfg(") || a.starts_with("#[cfg_attr(")
    });
    disabling.map_or(Ok(()), |bad| Err(format!("`{name}` carries {bad}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The checker rejects what it claims to (a missing function, a helper
    /// that is no test, an ignored test, a cfg-gated one) and accepts a plain
    /// test, also after a doc comment.
    #[test]
    fn the_test_check_rejects_what_it_claims_to() {
        let source = "\
#[test]
fn plain() {}

fn helper() {}

#[test]
#[ignore]
fn ignored() {}

#[cfg(unix)]
#[tokio::test]
async fn gated() {}

/// doc
#[tokio::test]
async fn doc_then_attribute() {}
";
        assert!(real_test(source, "plain").is_ok());
        assert!(real_test(source, "doc_then_attribute").is_ok());
        for name in ["helper", "ignored", "gated", "absent"] {
            assert!(real_test(source, name).is_err(), "{name} was accepted");
        }
    }

    #[test]
    fn duplicates_are_reported_once() {
        assert_eq!(duplicates(["a", "b", "a", "a"].into_iter()), ["a"]);
        assert_eq!(duplicates(["a", "b"].into_iter()), Vec::<&str>::new());
    }
}
