//! MIK-11376 review round: the budget holds for the assembled content, the title
//! cannot be crowded out, and a kept section keeps its heading.

use std::fmt::Write;

use nab::content::budget::{estimate_tokens, truncate_to_budget};

const NOTE: &str = "\n\n[Truncated:";

fn content(markdown: &str) -> &str {
    markdown.split(NOTE).next().unwrap_or(markdown)
}

#[test]
fn separators_between_blocks_count_toward_the_budget() {
    // Forty one-token paragraphs: the joins are as large as the blocks.
    let mut page = String::from("# T\n\n");
    for _ in 0..40 {
        page.push_str("aaaa\n\n");
    }
    let budget = 20;

    let result = truncate_to_budget(&page, Some(budget));

    assert!(result.truncated);
    assert!(
        estimate_tokens(content(&result.markdown)) <= budget,
        "assembled content is {} tokens, budget {budget}",
        estimate_tokens(content(&result.markdown))
    );
}

#[test]
fn a_long_paragraph_before_the_title_does_not_crowd_the_title_out() {
    let long = "word ".repeat(200); // about 250 tokens
    let page = format!("{long}\n\n# The title\n\nbody text.\n");
    let budget = 40;

    let result = truncate_to_budget(&page, Some(budget));

    assert!(
        result.markdown.contains("# The title"),
        "the title was dropped"
    );
    assert!(estimate_tokens(content(&result.markdown)) <= budget);
    assert!(result.truncated);
}

#[test]
fn a_kept_section_body_keeps_its_heading() {
    let mut page = String::from("# Page\nIntro line.\n");
    for s in 1..=12 {
        let _ = writeln!(page, "## Section {s}");
        let _ = writeln!(page, "Section {s} line 1 with some prose to fill.");
        let _ = writeln!(page, "Section {s} line 2 with some prose to fill.");
    }
    for budget in [60, 90, 120, 160] {
        let result = truncate_to_budget(&page, Some(budget));
        let out = content(&result.markdown);
        for s in 1..=12 {
            if out.contains(&format!("Section {s} line")) {
                assert!(
                    out.contains(&format!("## Section {s}\n")),
                    "budget {budget}: section {s} kept its prose without its heading:\n{out}"
                );
            }
        }
        assert!(estimate_tokens(out) <= budget, "budget {budget}");
    }
}

#[test]
fn a_first_paragraph_with_no_safe_prefix_is_left_out_not_emitted_whole() {
    // Every prefix cuts inside the comment, so none is safe to show.
    let page = format!("lead text <!-- {} -->", "x ".repeat(2000));
    let budget = 30;

    let result = truncate_to_budget(&page, Some(budget));

    assert!(result.truncated, "omitting the paragraph must be reported");
    assert!(result.markdown.contains(NOTE.trim_start()));
    assert!(estimate_tokens(content(&result.markdown)) <= budget);
}

#[test]
fn the_title_stays_when_an_atomic_first_paragraph_does_not_fit_beside_it() {
    // The code line fits alone (78 of 80 characters) but not with the title.
    let page = format!("# T\n\n    {}", "x".repeat(74));
    let budget = 20;

    let result = truncate_to_budget(&page, Some(budget));

    assert!(result.markdown.starts_with("# T"), "the title was dropped");
    assert!(result.truncated);
    assert!(estimate_tokens(content(&result.markdown)) <= budget);
}

#[test]
fn prose_that_starts_with_an_autolink_is_still_cut() {
    let page = format!("<https://example.com/a> {}", "word ".repeat(300));
    let budget = 40;

    let result = truncate_to_budget(&page, Some(budget));

    assert!(result.truncated);
    assert!(estimate_tokens(content(&result.markdown)) <= budget);
    assert!(
        result.markdown.starts_with("<https://example.com/a> word"),
        "the paragraph must be cut to a prefix, not dropped: {}",
        result.markdown
    );
}

#[test]
fn a_page_within_the_budget_is_left_alone_by_the_review_changes() {
    let page = "# T\n\nA paragraph.\n\n## S\n\nMore text.";
    let result = truncate_to_budget(page, Some(10_000));
    assert!(!result.truncated);
    assert_eq!(result.markdown, page);
}

#[test]
fn the_notice_is_not_swallowed_by_a_fence_left_open_at_the_end() {
    let page = format!(
        "# T\n\nIntro.\n\n{}\n\n```\nfn main() {{}}",
        "word ".repeat(500)
    );

    let result = truncate_to_budget(&page, Some(40));

    assert!(result.truncated);
    assert!(result.markdown.contains(NOTE.trim_start()));
    let fences = content(&result.markdown)
        .lines()
        .filter(|l| l.trim_start().starts_with("```"))
        .count();
    assert_eq!(
        fences % 2,
        0,
        "a fence is still open where the notice starts:\n{}",
        result.markdown
    );
}

#[test]
fn the_notice_is_not_swallowed_by_a_comment_left_open_at_the_end() {
    let page = format!(
        "# T\n\nIntro.\n\n{}\n\n<!-- open comment",
        "word ".repeat(500)
    );

    let result = truncate_to_budget(&page, Some(40));

    assert!(result.truncated);
    let shown = content(&result.markdown);
    if shown.contains("<!--") {
        assert!(shown.contains("-->"), "a comment is still open: {shown}");
    }
}

#[test]
fn a_first_block_of_raw_html_or_indented_code_is_not_cut_mid_structure() {
    let html = format!(
        "<div>\n{}</div>",
        "inner line of the html block\n".repeat(60)
    );
    let code = "    let x = 1; // indented code line\n".repeat(60);
    for page in [html, code] {
        let result = truncate_to_budget(&page, Some(40));
        let out = content(&result.markdown);
        if out.contains("<div>") {
            assert!(out.contains("</div>"), "the html block was cut open");
        }
        if out.contains("let x = 1;") {
            let lines = out.lines().filter(|l| l.contains("let x = 1;")).count();
            assert_eq!(lines, 60, "the indented code block was cut");
        }
    }
}
