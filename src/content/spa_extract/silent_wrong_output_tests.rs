//! The extractor chain must not accept or drop content silently: compiled
//! script is not page text, an empty render is a miss, and one body rule
//! serves every entry point. Fixtures live under `tests/fixtures/`.

use super::{extract_jsonld_content, extract_spa_data, is_compiled_script};
use crate::content::html::html_to_markdown_with_url;

const QUOTES_ARGUMENTS: &str =
    include_str!("../../../tests/fixtures/silent-article-quotes-arguments.html");
const MDX_WITH_LEDE: &str = include_str!("../../../tests/fixtures/silent-mdx-with-lede.html");
const MDX_ONLY: &str = include_str!("../../../tests/fixtures/silent-mdx-compiled-only.html");
const EMPTY_THEN_STRING: &str =
    include_str!("../../../tests/fixtures/silent-empty-render-next-string.html");
const EMPTY_THEN_JSONLD: &str =
    include_str!("../../../tests/fixtures/silent-empty-first-extractor-jsonld-graph.html");
const STORE_UNDER_PROPS: &str =
    include_str!("../../../tests/fixtures/silent-next-data-store-under-props.html");

#[test]
fn compiled_mdx_module_is_not_page_text() {
    let text = extract_spa_data(MDX_WITH_LEDE).expect("the lede is the page text");
    assert!(text.contains("Quiet maintenance work"), "{text}");
    assert!(!text.contains("_createMdxContent"), "{text}");
    assert!(!text.contains("arguments[0]"), "{text}");
}

#[test]
fn page_whose_only_script_body_is_compiled_mdx_falls_back_to_html() {
    assert_eq!(extract_spa_data(MDX_ONLY), None);
    let markdown = html_to_markdown_with_url(MDX_ONLY, Some("https://example.com/p"));
    assert!(markdown.contains("SSRBODY-SENTINEL"), "{markdown}");
    assert!(!markdown.contains("_createMdxContent"), "{markdown}");
    assert!(!markdown.contains("arguments[0]"), "{markdown}");
}

#[test]
fn empty_render_tries_the_next_longest_string() {
    let text = extract_spa_data(EMPTY_THEN_STRING).expect("the second string is the article");
    assert!(text.contains("EMPTYMISS-SENTINEL"), "{text}");
}

#[test]
fn empty_render_tries_the_next_extractor() {
    let text = extract_spa_data(EMPTY_THEN_JSONLD).expect("JSON-LD carries the article");
    assert!(text.contains("GRAPHBODY-SENTINEL"), "{text}");
}

#[test]
fn jsonld_entry_point_reads_graph_and_array_type() {
    let document = scraper::Html::parse_document(EMPTY_THEN_JSONLD);
    let text = extract_jsonld_content(&document).expect("@graph node with an array @type");
    assert!(text.contains("GRAPHBODY-SENTINEL"), "{text}");
}

#[test]
fn prose_quoting_arguments_and_jsx_is_still_content() {
    let text = extract_spa_data(QUOTES_ARGUMENTS).expect("an article about JSX is content");
    assert!(text.contains("QUOTEJS-SENTINEL"), "{text}");
    assert!(text.contains("arguments[0]"), "{text}");
}

#[test]
fn compiled_script_detector_is_narrow() {
    assert!(is_compiled_script("function _createMdxContent(props) {}"));
    assert!(is_compiled_script(
        "\"use strict\"; const {jsx: _jsx} = arguments[0]; return 1;"
    ));
    let quoting_prose = "Read the helpers from arguments[0] and call _jsx(x).";
    let directive_prose = "\"use strict\" is a directive; no runtime here.";
    assert!(!is_compiled_script(quoting_prose));
    assert!(!is_compiled_script(directive_prose));
}

#[test]
fn next_data_store_under_props_does_not_beat_server_html() {
    let markdown = html_to_markdown_with_url(STORE_UNDER_PROPS, Some("https://example.com/"));
    assert!(markdown.contains("SERVERHTML-SENTINEL"), "{markdown}");
    assert!(!markdown.contains("STOREBLOB-SENTINEL"), "{markdown}");
}
