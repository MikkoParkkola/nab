// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11379.CMK.2: the Limits PR 545 listed for the hand-written block
//! parser, each with a test on the CommonMark-based budget. Every test sweeps
//! a range of budgets and checks that a block the parser must keep whole is
//! never cut, and that the sweep kept the block at least once, so a test
//! cannot pass by dropping everything.

use nab::content::budget::truncate_to_budget;

/// Sweep `budgets`, call `check` with each output, and return how many
/// outputs contained `marker`.
fn sweep(
    doc: &str,
    budgets: std::ops::RangeInclusive<usize>,
    marker: &str,
    check: impl Fn(&str),
) -> usize {
    let mut kept = 0;
    for budget in budgets {
        let out = truncate_to_budget(doc, Some(budget)).markdown;
        if out.contains(marker) {
            kept += 1;
        }
        check(&out);
    }
    kept
}

/// A comment line inside YAML front matter is not a heading: the front matter
/// is one block, kept whole or dropped whole.
#[test]
fn a_comment_line_in_front_matter_is_not_a_heading() {
    let front = "---\n# a comment inside the YAML\ntitle: x\n---";
    let doc = format!(
        "{front}\n\n# Title\n\n{}",
        "Body words go on and on. ".repeat(80)
    );
    let kept = sweep(&doc, 5..=120, "# a comment inside the YAML", |out| {
        if out.contains("# a comment inside the YAML") {
            assert!(out.contains(front), "front matter cut:\n{out}");
        }
    });
    assert!(kept > 0, "the front matter was never kept");
}

/// CDATA sections, processing instructions and declarations are raw HTML
/// blocks that run to their terminator, blank lines inside included.
#[test]
fn cdata_processing_instructions_and_declarations_are_whole_html_blocks() {
    let cases = [
        ("<![CDATA[", "]]>"),
        ("<?php", "?>"),
        ("<!ELEMENT note", ">"),
    ];
    for (open, close) in cases {
        let doc = format!(
            "Intro paragraph here.\n\n{open}\nfirst part\n\nsecond part after a blank line\n{close}\n\nTail paragraph with some more words."
        );
        let kept = sweep(&doc, 5..=60, "first part", |out| {
            assert_eq!(
                out.contains("first part"),
                out.contains("second part after a blank line"),
                "{open} block split:\n{out}"
            );
            if out.contains(open) {
                assert!(out.contains(close), "{open} block left open:\n{out}");
            }
        });
        assert!(kept > 0, "{open}: the block was never kept");
    }
}

/// A fence inside a list item stays in its list block, kept whole or dropped
/// whole, so no output ends with the fence open.
#[test]
fn a_fence_nested_in_a_list_item_is_kept_whole() {
    let doc = "# T\n\nIntro prose here.\n\n- item with code:\n\n  ```rust\n  fn a() {}\n\n  fn b() {}\n  ```\n\n- second item\n\nTail paragraph with some more words.";
    let kept = sweep(doc, 5..=80, "fn a", |out| {
        assert_eq!(out.matches("```").count() % 2, 0, "fence left open:\n{out}");
        assert_eq!(
            out.contains("fn a"),
            out.contains("fn b"),
            "list cut:\n{out}"
        );
    });
    assert!(kept > 0, "the list was never kept");
}

/// Tab-indented code is a code block, blank lines between its chunks
/// included, kept whole or dropped whole.
#[test]
fn tab_indented_code_is_one_whole_block() {
    let doc = "Intro.\n\n\tcode line one\n\n\tcode line two after a blank line\n\nTail words go here and on.";
    let kept = sweep(doc, 3..=40, "code line one", |out| {
        assert_eq!(
            out.contains("code line one"),
            out.contains("code line two after a blank line"),
            "code block split:\n{out}"
        );
    });
    assert!(kept > 0, "the code block was never kept");
}

/// A non-breaking space after a closing-fence-looking marker does not close
/// the fence (a closing fence may be followed only by spaces and tabs), so the
/// block runs to the real closing fence and is kept whole or dropped whole.
#[test]
fn a_non_ascii_space_after_a_fence_marker_does_not_close_it() {
    let doc = "Intro.\n\n```\nfirst line of code\n```\u{a0}\nstill code after the nbsp line\n```\n\nTail paragraph with some more words.";
    let kept = sweep(doc, 3..=60, "first line of code", |out| {
        assert_eq!(
            out.contains("first line of code"),
            out.contains("still code after the nbsp line"),
            "code block split:\n{out}"
        );
    });
    assert!(kept > 0, "the code block was never kept");
}

/// Long list-like pages are budgeted in time that grows with their size, not
/// with its square. The bound is generous: a quadratic rescan of 20,000 lines
/// takes far longer.
#[test]
fn long_list_like_pages_are_budgeted_in_linear_time() {
    use std::fmt::Write;
    let mut unordered = String::new();
    let mut ordered = String::new();
    for i in 0..20_000 {
        let _ = writeln!(unordered, "- item {i}");
        let _ = writeln!(ordered, "{}) item", i % 9 + 1);
    }
    let words = "word ".repeat(100_000);
    for (name, doc) in [
        ("unordered", unordered),
        ("ordered", ordered),
        ("words", words),
    ] {
        let started = std::time::Instant::now();
        let result = truncate_to_budget(&format!("{doc}\n\nTail paragraph."), Some(50));
        let elapsed = started.elapsed();
        assert!(result.truncated, "{name}");
        assert!(
            elapsed < std::time::Duration::from_secs(10),
            "{name}: {elapsed:?}"
        );
    }
}
