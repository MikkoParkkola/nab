//! MIK-11376: `--max-output-tokens` must cut a converted page whose blocks are
//! separated by single newlines, not only one that has blank lines between
//! blocks.

use std::fmt::Write;

use nab::content::budget::{estimate_tokens, truncate_to_budget};
use nab::content::html::html_to_markdown;

const NOTE: &str = "\n\n[Truncated:";

/// The content before the truncation note.
fn content(markdown: &str) -> &str {
    markdown.split(NOTE).next().unwrap_or(markdown)
}

fn line(section: usize, n: usize) -> String {
    format!("Section {section} line {n}: some ordinary prose that fills the line out nicely.")
}

/// A page the way html2md writes it: single newlines, no blank lines.
fn single_newline_page(sections: usize, lines: usize) -> String {
    let mut page = String::from("# Page title\nA short introduction to the page.\n");
    for s in 1..=sections {
        let _ = writeln!(page, "## Section {s}");
        for n in 1..=lines {
            page.push_str(&line(s, n));
            page.push('\n');
        }
    }
    page
}

#[test]
fn single_newline_sections_are_cut_to_the_budget() {
    let page = single_newline_page(8, 6);
    let budget = 100;
    assert!(
        estimate_tokens(&page) > budget * 4,
        "the fixture must be well over budget"
    );

    let result = truncate_to_budget(&page, Some(budget));

    assert!(
        result.truncated,
        "an over-budget page must be reported truncated"
    );
    assert!(
        result.markdown.contains(NOTE.trim_start()),
        "the truncation note is missing"
    );
    assert!(
        estimate_tokens(content(&result.markdown)) <= budget,
        "content is {} tokens, budget {budget}",
        estimate_tokens(content(&result.markdown))
    );
    assert!(result.shown_tokens <= budget);
    assert!(
        result.markdown.starts_with("# Page title"),
        "the title is kept"
    );
}

#[test]
fn a_page_with_no_headings_is_cut_to_the_budget() {
    let mut page = String::new();
    for n in 1..=60 {
        page.push_str(&line(0, n));
        page.push('\n');
    }
    let budget = 50;

    let result = truncate_to_budget(&page, Some(budget));

    assert!(result.truncated);
    assert!(result.markdown.contains(NOTE.trim_start()));
    assert!(estimate_tokens(content(&result.markdown)) <= budget);
    assert!(
        result.markdown.starts_with("Section 0 line 1"),
        "the cut keeps the start of the paragraph"
    );
}

#[test]
fn a_page_with_blank_lines_is_still_cut_as_before() {
    let mut page = String::from("# Page title\n\nA short introduction to the page.\n\n");
    for s in 1..=8 {
        let _ = write!(page, "## Section {s}\n\n");
        for n in 1..=3 {
            page.push_str(&line(s, n));
            page.push_str("\n\n");
        }
    }
    let budget = 100;

    let result = truncate_to_budget(&page, Some(budget));

    assert!(result.truncated);
    assert!(estimate_tokens(content(&result.markdown)) <= budget);
    assert!(result.markdown.starts_with("# Page title"));
}

#[test]
fn a_converted_html_page_is_cut_to_the_budget() {
    let mut html = String::from("<html><body><h1>Page title</h1><p>A short introduction.</p>");
    for s in 1..=8 {
        let _ = write!(html, "<h2>Section {s}</h2>");
        for n in 1..=4 {
            let _ = write!(html, "<p>{}</p>", line(s, n));
        }
    }
    html.push_str("</body></html>");
    let markdown = html_to_markdown(&html);
    let budget = 80;
    assert!(
        estimate_tokens(&markdown) > budget * 3,
        "the converted page must be well over budget"
    );

    let result = truncate_to_budget(&markdown, Some(budget));

    assert!(result.truncated, "the converted page was left whole");
    assert!(result.markdown.contains(NOTE.trim_start()));
    assert!(estimate_tokens(content(&result.markdown)) <= budget);
}

#[test]
fn a_page_within_the_budget_is_left_alone() {
    let page = single_newline_page(2, 2);
    let result = truncate_to_budget(&page, Some(10_000));
    assert!(!result.truncated);
    assert_eq!(result.markdown, page);
}
