//! Tests over real pages. Each fixture is an unmodified capture kept under
//! `tests/fixtures/`; the comment on each constant says where it came from.
//! Expected content is derived from the fixture at test time, never quoted.

use crate::content::html::html_to_markdown_with_url;

/// A personal blog on Next.js whose posts are MDX, captured on 2026-12-10 with a
/// plain GET of the post named in the ticket. The page carries the whole post
/// twice: rendered by the server, and compiled to a script module inside
/// `__NEXT_DATA__`. In that module most paragraphs keep their text in arrays of
/// children, so only some of the prose can be read back out of it.
const MDX_POST: &str = include_str!("../../../tests/fixtures/real-serce-mdx-10x-engineer.html");

const POST_URL: &str = "https://example.test/posts/real-mdx";

/// Lowercase letters and digits only, so Markdown punctuation, links and
/// emphasis marks do not matter when comparing text.
fn squash(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// The server-rendered paragraphs of the article, as word lists, skipping
/// paragraphs too short to identify (captions, empty image paragraphs).
fn reference_paragraphs(html: &str) -> Vec<Vec<String>> {
    const MIN_WORDS: usize = 8;
    let document = scraper::Html::parse_document(html);
    let selector = scraper::Selector::parse("article p").expect("selector");
    document
        .select(&selector)
        .map(|p| {
            p.text()
                .collect::<String>()
                .split_whitespace()
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .filter(|words| words.len() >= MIN_WORDS)
        .collect()
}

#[test]
fn real_mdx_post_returns_the_server_rendered_article_not_a_partial_module() {
    const SPAN: usize = 8;
    let reference = reference_paragraphs(MDX_POST);
    assert!(reference.len() >= 10, "fixture lost its article body");

    let markdown = html_to_markdown_with_url(MDX_POST, Some(POST_URL));
    let output = squash(&markdown);

    // Never the compiled module.
    assert!(!markdown.contains("_createMdxContent"), "{markdown}");
    assert!(!markdown.contains("arguments[0]"), "{markdown}");

    // A paragraph is found when its opening words are in the output.
    let found = |words: &Vec<String>| output.contains(&squash(&words[..SPAN].join(" ")));
    let found_count = reference.iter().filter(|words| found(words)).count();
    assert!(
        found(reference.first().expect("first")),
        "the first paragraph is missing"
    );
    assert!(
        found(reference.last().expect("last")),
        "the last paragraph is missing"
    );
    assert!(
        found_count * 100 >= reference.len() * 90,
        "only {found_count} of {} article paragraphs reached the output",
        reference.len()
    );
}
