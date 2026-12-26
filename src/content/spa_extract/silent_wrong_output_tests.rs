// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! The extractor chain must not accept or drop content silently: compiled
//! script is not page text, an empty render is a miss, and one body rule
//! serves every entry point. Fixtures live under `tests/fixtures/`.

use super::spa::helpers::is_compiled_script;
use super::{
    discover_nextjs_content_chunks, extract_jsonld_content, extract_spa_data,
    is_nextjs_metadata_only,
};
use crate::content::html::html_to_markdown_with_url;

const QUOTES_ARGUMENTS: &str =
    include_str!("../../../tests/fixtures/silent-article-quotes-arguments.html");
const MDX_WITH_LEDE: &str = include_str!("../../../tests/fixtures/silent-mdx-with-lede.html");
const MDX_ONLY: &str = include_str!("../../../tests/fixtures/silent-mdx-compiled-only.html");
const MDX_RECOVERABLE: &str =
    include_str!("../../../tests/fixtures/silent-mdx-recoverable-children.html");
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
fn compiled_mdx_module_gives_up_its_prose_not_its_code() {
    let text = extract_spa_data(MDX_RECOVERABLE).expect("the children literals hold the article");
    let expected = [
        "## Counting the outages that never happened",
        "RECOVER-SENTINEL Quiet maintenance work is the reason a product keeps running, yet it is the first thing a metrics-driven manager cuts.",
        "A team that measures only visible output will reward the loudest dashboards instead of the quietest fixes.",
    ]
    .join("\n\n");
    assert_eq!(text, expected);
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
    assert!(is_compiled_script(
        "\"use strict\";\nconst {jsx: _jsx} = arguments[0];\nfunction _createMdxContent(props) {}"
    ));
    assert!(!is_compiled_script(
        "function _createMdxContent(props) {} appears in an article about MDX."
    ));
    assert!(is_compiled_script(
        "\"use strict\"; const {jsx: _jsx} = arguments[0]; return 1;"
    ));
    let quoting_prose = "Read the helpers from arguments[0] and call _jsx(x).";
    let naming_prose = "The compiler emits a helper named _createMdxContent for each post.";
    let directive_prose = "\"use strict\" is a directive; no runtime here.";
    assert!(!is_compiled_script(quoting_prose));
    assert!(!is_compiled_script(naming_prose));
    assert!(!is_compiled_script(directive_prose));
}

#[test]
fn generic_store_with_a_props_key_keeps_its_fallback() {
    // A store that merely has a `props` key is not a Next.js envelope.
    let body = "STOREPROPS-SENTINEL readable text held by a generic store. ".repeat(6);
    let html = format!(
        r#"<html><body><script>window.__APOLLO_STATE__ = {{"props":{{"note":"{body}"}}}};</script></body></html>"#
    );
    let text = extract_spa_data(&html).expect("the store's only text is the fallback");
    assert!(text.contains("STOREPROPS-SENTINEL"), "{text}");
}

#[test]
fn json_ld_body_that_is_a_compiled_module_is_skipped() {
    let module = format!(
        "\"use strict\"; const {{jsx: _jsx}} = arguments[0]; {}",
        "return _jsx(Fragment, {}); ".repeat(12)
    );
    let json = serde_json::json!({
        "@context": "https://schema.org",
        "@type": "Article",
        "articleBody": module,
    });
    let html = format!(r#"<script type="application/ld+json">{json}</script>"#);
    let document = scraper::Html::parse_document(&html);
    assert_eq!(extract_jsonld_content(&document), None);
}

#[test]
fn gatsby_payload_tries_the_sibling_when_the_longest_string_is_not_content() {
    let article = "GATSBYSIB-SENTINEL the shorter sibling is the article. ".repeat(4);
    let payload = serde_json::json!({"result": {"seo": metadata_only_json(), "body": article}});
    let html = format!(r#"<script type="application/json" data-gatsby-ssr>{payload}</script>"#);
    let text = extract_spa_data(&html).expect("the sibling string is the article");
    assert!(text.contains("GATSBYSIB-SENTINEL"), "{text}");
}

#[test]
fn sveltekit_payload_tries_the_sibling_when_the_longest_string_is_not_content() {
    let article = "SVELTESIB-SENTINEL the shorter sibling is the article. ".repeat(4);
    let payload =
        serde_json::json!({"status": 200, "body": {"seo": metadata_only_json(), "text": article}});
    let html = format!(
        r#"<script type="application/json" data-sveltekit-fetched data-url="/p">{payload}</script>"#
    );
    let text = extract_spa_data(&html).expect("the sibling string is the article");
    assert!(text.contains("SVELTESIB-SENTINEL"), "{text}");
}

#[test]
fn angular_state_tries_the_sibling_when_the_longest_string_is_not_content() {
    let article = "ANGULARSIB-SENTINEL the shorter sibling is the article. ".repeat(4);
    let state = serde_json::json!({"k": {"body": {"seo": metadata_only_json(), "text": article}}});
    let html = format!(r#"<script id="serverApp-state" type="application/json">{state}</script>"#);
    let text = extract_spa_data(&html).expect("the sibling string is the article");
    assert!(text.contains("ANGULARSIB-SENTINEL"), "{text}");
}

/// Serialized Schema.org JSON with no article body: it renders as empty, and
/// it is longer than the article string placed beside it in the tests above.
fn metadata_only_json() -> String {
    serde_json::json!({
        "@context": "https://schema.org",
        "@type": "Article",
        "headline": "Metadata only, and the longest string in this payload",
        "author": {"@type": "Person", "name": "A. Writer"},
        "publisher": {"@type": "Organization", "name": "Example Press"},
        "mainEntityOfPage": "https://example.com/posts/sibling",
    })
    .to_string()
}

#[test]
fn a_rejected_compiled_module_leaves_chunk_recovery_open() {
    let html = MDX_ONLY.replace(r#"{"props":"#, r#"{"buildId":"b1","props":"#);
    assert!(is_nextjs_metadata_only(&html));
    let found = discover_nextjs_content_chunks(&html, "https://example.com/p");
    assert_eq!(found, vec!["b1".to_string()]);
}

#[test]
fn next_data_store_under_props_does_not_beat_server_html() {
    let markdown = html_to_markdown_with_url(STORE_UNDER_PROPS, Some("https://example.com/"));
    assert!(markdown.contains("SERVERHTML-SENTINEL"), "{markdown}");
    assert!(!markdown.contains("STOREBLOB-SENTINEL"), "{markdown}");
}
