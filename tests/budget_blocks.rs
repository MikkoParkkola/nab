//! MIK-11379 / MIK-11376: the token budget on converted pages.
//!
//! The converter must keep the blank lines between blocks, the budget must
//! cut at those blocks (the first heading and paragraph included), and a cut
//! must never change what kind of block the kept text is.

use nab::content::budget::truncate_to_budget;
use nab::content::html::html_to_markdown;
use nab::content::readability::{Article, ArticleSource, article_to_markdown};

fn paragraph_page(count: usize) -> String {
    let body: String = (0..count)
        .map(|i| format!("<p>Paragraph {i} {}</p>", "alpha ".repeat(50)))
        .collect();
    format!("<html><body><article>{body}</article></body></html>")
}

fn article_with(content_html: String) -> Article {
    Article {
        title: String::from("Title"),
        content_html,
        excerpt: String::new(),
        text_content: String::new(),
        source: ArticleSource::Generic,
    }
}

/// MIK-11376: sibling `<p>` elements convert to blocks separated by a blank
/// line, so the budget can cut between them.
#[test]
fn converted_paragraphs_stay_separate_blocks_the_budget_can_cut() {
    let md = html_to_markdown(&paragraph_page(40));
    assert!(md.contains("\n\n"), "no blank line between blocks: {md:?}");

    let result = truncate_to_budget(&md, Some(200));
    assert!(result.truncated, "{} tokens fit 200?", result.total_tokens);
    assert!(
        result.shown_tokens <= 200,
        "kept {} tokens against a budget of 200",
        result.shown_tokens
    );
}

/// The first paragraph has no exemption from the budget.
#[test]
fn an_over_budget_first_paragraph_is_cut() {
    let md = format!("# Title\n\n{}\n\nSecond paragraph.", "word ".repeat(2_000));
    let result = truncate_to_budget(&md, Some(50));
    assert!(result.truncated);
    assert!(
        result.shown_tokens <= 50,
        "kept {} tokens against a budget of 50",
        result.shown_tokens
    );
}

/// The readability rebuild must not put a blank line between table rows.
#[test]
fn a_readability_table_stays_one_table() {
    let filler = "word ".repeat(80);
    let rows =
        "<tr><th>a</th><th>b</th></tr><tr><td>1</td><td>2</td></tr><tr><td>3</td><td>4</td></tr>";
    let page = format!("<p>{filler}</p><table>{rows}</table><p>{filler}</p>");
    let md = article_to_markdown(&article_with(page));
    let row_lines = md.lines().filter(|l| l.starts_with('|')).count();
    assert!(row_lines >= 3, "table rows missing: {md:?}");
    assert!(
        !md.contains("|\n\n|"),
        "blank line inside the table: {md:?}"
    );
}

/// A cut that would turn a paragraph into a link reference definition is
/// refused: `[id]: /wrong extra...` is a paragraph, `[id]: /wrong` is not.
#[test]
fn a_cut_never_turns_a_paragraph_into_a_definition() {
    let md = format!("# T\n\nIntro.\n\n[id]: /wrong extra{}", "z".repeat(400));
    let result = truncate_to_budget(&md, Some(24));
    assert!(result.truncated);
    assert!(
        !result
            .markdown
            .lines()
            .any(|l| l.trim_end() == "[id]: /wrong"),
        "{:?}",
        result.markdown
    );
}
