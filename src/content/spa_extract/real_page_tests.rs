// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Tests over real pages. Each fixture is a sanitized capture kept under
//! `tests/fixtures/`; the comment on each constant says where it came from.
//! Sanitizing replaced every text node and every JSON string value with
//! same-length filler (equal text gets equal filler) and kept the markup, class
//! names, JSON keys and structure, and the compiled module's code, so the
//! extractors meet the same shapes and sizes as on the live page. Expected
//! content is derived from the fixture at test time, never quoted.

use crate::content::html::html_to_markdown_with_url;

use super::{SpaSource, extract_spa_candidate};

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
    // Direct children only: the prose, not the signup block nested inside it.
    let selector = scraper::Selector::parse("article div.asciiprose > p").expect("selector");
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

/// A news-aggregator collection page, captured whole on 2026-12-10 13:08 UTC
/// from the page named in the SPA ticket and stored gzipped (about 2 MB raw). It
/// has server-rendered story cards plus an app-wide store assigned to
/// `window.__PRELOADED_STATE__` that is not Schema.org data and holds long
/// keyword and profile strings. The store must never replace the cards.
const STORE_PAGE_GZ: &[u8] =
    include_bytes!("../../../tests/fixtures/real-flipboard-store-state.html.gz");

const STORE_URL: &str = "https://example.test/collections/real-store";

/// Markdown with link targets removed (`[text](target)` becomes `[text`), so the
/// letters of a URL do not sit between the words being compared.
fn strip_link_targets(markdown: &str) -> String {
    let mut out = String::new();
    let mut rest = markdown;
    while let Some(open) = rest.find("](") {
        out.push_str(&rest[..=open]);
        let target = &rest[open + 2..];
        rest = target.find(')').map_or("", |close| &target[close + 1..]);
    }
    out.push_str(rest);
    out
}

/// Every string in the JSON object assigned to `window.__PRELOADED_STATE__`.
fn preloaded_state_strings(html: &str) -> Vec<String> {
    fn collect(value: &serde_json::Value, out: &mut Vec<String>) {
        match value {
            serde_json::Value::String(s) => out.push(s.clone()),
            serde_json::Value::Array(items) => items.iter().for_each(|v| collect(v, out)),
            serde_json::Value::Object(map) => map.values().for_each(|v| collect(v, out)),
            _ => {}
        }
    }
    let at = html.find("__PRELOADED_STATE__").expect("store assignment");
    let json = &html[at + html[at..].find('{').expect("store object")..];
    let state: serde_json::Value = serde_json::Deserializer::from_str(json)
        .into_iter()
        .next()
        .expect("a value")
        .expect("valid store JSON");
    let mut out = Vec::new();
    collect(&state, &mut out);
    out
}

fn store_page() -> String {
    use std::io::Read;
    let mut html = String::new();
    flate2::read::GzDecoder::new(STORE_PAGE_GZ)
        .read_to_string(&mut html)
        .expect("gunzip fixture");
    html
}

/// Story titles rendered by the server, as squashed text of their first words.
fn reference_titles(html: &str) -> Vec<String> {
    const SPAN: usize = 6;
    let document = scraper::Html::parse_document(html);
    let selector = scraper::Selector::parse("h3.post__title").expect("selector");
    document
        .select(&selector)
        .map(|t| {
            let text = visible_text(t);
            squash(
                &text
                    .split_whitespace()
                    .take(SPAN)
                    .collect::<Vec<_>>()
                    .join(" "),
            )
        })
        .filter(|s| s.len() >= 10)
        .collect()
}

#[test]
fn real_store_page_returns_the_server_rendered_cards_not_the_app_store() {
    let html = store_page();
    let reference = reference_titles(&html);
    assert!(reference.len() >= 20, "fixture lost its story cards");

    let output = squash(&strip_link_targets(&html_to_markdown_with_url(
        &html,
        Some(STORE_URL),
    )));
    let found = |title: &String| output.contains(title.as_str());
    let found_count = reference.iter().filter(|t| found(t)).count();
    assert!(
        found(reference.first().expect("first")),
        "first title missing"
    );
    assert!(found(reference.last().expect("last")), "last title missing");
    assert!(
        found_count * 100 >= reference.len() * 90,
        "only {found_count} of {} story titles reached the output",
        reference.len()
    );

    // The app store may repeat titles, so titles alone do not show where the
    // output came from. Summaries the store does not hold can only come from
    // the cards, and the store must lose as a thin, generic candidate.
    let store = extract_spa_candidate(&html).expect("the store yields a candidate");
    assert_eq!(store.source, SpaSource::GenericAssignment);
    let store_text = squash(&store.text);
    // The competitor is the named store assignment, not something else.
    assert!(
        preloaded_state_strings(&html)
            .iter()
            .any(|s| squash(s).contains(&store_text)),
        "the generic candidate does not come from the preloaded state"
    );
    let card_only: Vec<String> = reference_summaries(&html)
        .into_iter()
        .filter(|summary| !store_text.contains(summary.as_str()))
        .collect();
    assert!(!card_only.is_empty(), "no card-only summaries to check");
    let card_found = card_only
        .iter()
        .filter(|s| output.contains(s.as_str()))
        .count();
    assert!(
        card_found * 100 >= card_only.len() * 90,
        "only {card_found} of {} card-only summaries reached the output",
        card_only.len()
    );
}

/// Text of an element without what the page does not show: style, script,
/// noscript and template content (emotion keeps `<style>` inside cards).
fn visible_text(element: scraper::ElementRef<'_>) -> String {
    const HIDDEN: [&str; 4] = ["style", "script", "noscript", "template"];
    element
        .descendants()
        .filter_map(|node| node.value().as_text().map(|text| (node, text)))
        .filter(|(node, _)| {
            !node.ancestors().any(|a| {
                a.value()
                    .as_element()
                    .is_some_and(|e| HIDDEN.contains(&e.name()))
            })
        })
        .map(|(_, text)| text.to_string())
        .collect()
}

/// Story summaries rendered by the server, as squashed text of their first words.
fn reference_summaries(html: &str) -> Vec<String> {
    const SPAN: usize = 8;
    let document = scraper::Html::parse_document(html);
    let selector = scraper::Selector::parse(".storyboard-post__text").expect("selector");
    document
        .select(&selector)
        .map(|t| {
            let text = visible_text(t);
            squash(
                &text
                    .split_whitespace()
                    .take(SPAN)
                    .collect::<Vec<_>>()
                    .join(" "),
            )
        })
        .filter(|s| s.len() >= 20)
        .collect()
}

#[test]
fn real_mdx_post_returns_the_server_rendered_article_not_a_partial_module() {
    const SPAN: usize = 8;
    let reference = reference_paragraphs(MDX_POST);
    assert!(reference.len() >= 10, "fixture lost its article body");

    // The competitor exists: the module still yields prose, and only as a thin,
    // generic candidate.
    let module = extract_spa_candidate(MDX_POST).expect("the module yields prose");
    assert_eq!(module.source, SpaSource::GenericAssignment);
    // Its text is prose read out of the page's own module, not module code.
    assert!(
        !module.text.contains("_createMdxContent"),
        "{}",
        module.text
    );
    let head: String = module
        .text
        .lines()
        .map(squash)
        .find(|line| line.len() >= 30)
        .expect("a paragraph of prose")
        .chars()
        .take(30)
        .collect();
    let document = scraper::Html::parse_document(MDX_POST);
    let next_data = scraper::Selector::parse("script#__NEXT_DATA__").expect("selector");
    let next_data_text = document
        .select(&next_data)
        .next()
        .map(|script| script.text().collect::<String>())
        .expect("the page's __NEXT_DATA__");
    assert!(
        squash(&next_data_text).contains(&head),
        "the generic candidate is not prose from the module in __NEXT_DATA__"
    );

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
