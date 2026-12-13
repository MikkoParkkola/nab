//! MIK-11376 review round: the budget holds for the assembled content, the title
//! cannot be crowded out, and a kept section keeps its heading.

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
        page.push_str(&format!("## Section {s}\n"));
        page.push_str(&format!("Section {s} line 1 with some prose to fill.\n"));
        page.push_str(&format!("Section {s} line 2 with some prose to fill.\n"));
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
fn a_first_block_of_raw_html_or_indented_code_is_not_cut_mid_structure() {
    let html = format!(
        "<div>\n{}\n</div>",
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
