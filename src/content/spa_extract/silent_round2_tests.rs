// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Second-round cases for the extractor chain: ordering of candidates, JSON-LD
//! container rules, and the compiled-module prose recovery.

use super::{
    SpaSource, extract_jsonld_content, extract_nextjs_content, extract_spa_candidate,
    extract_spa_data, is_nextjs_metadata_only,
};

/// A compiled MDX module whose `children` literals are `prose`.
fn compiled_module(prose: &[&str]) -> String {
    let children = prose
        .iter()
        .map(|text| format!("_jsx(_components.p, {{children: \"{text}\"}})"))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "\"use strict\"; const {{jsx: _jsx}} = arguments[0]; function _createMdxContent(props) \
         {{ return _jsx(_Fragment, {{children: [{children}]}}); }} return {{default: 1}};"
    )
}

const LONG_PROSE: [&str; 3] = [
    "ORDER-SENTINEL The first recovered paragraph is long enough to be real prose.",
    "The second recovered paragraph carries on with the argument of the article.",
    "The third recovered paragraph finishes the post and makes the total long enough.",
];

#[test]
fn prose_from_a_module_fills_a_page_whose_html_has_no_article() {
    // No server-rendered article here, so the recovered prose is all there is.
    let html = include_str!("../../../tests/fixtures/silent-mdx-recoverable-children.html");
    let markdown = crate::content::html::html_to_markdown_with_url(html, None);
    assert!(markdown.contains("RECOVER-SENTINEL"), "{markdown}");
    // The sentinel is also in the raw module, so check the output is prose and
    // not the module itself.
    assert!(
        !markdown.contains("_jsx(") && !markdown.contains("arguments[0]"),
        "{markdown}"
    );
}

#[test]
fn compiled_module_prose_is_recovered_in_order_from_a_json_ld_body() {
    let json = serde_json::json!({
        "@context": "https://schema.org",
        "@type": "BlogPosting",
        "articleBody": compiled_module(&LONG_PROSE),
    });
    let html = format!(r#"<script type="application/ld+json">{json}</script>"#);
    let document = scraper::Html::parse_document(&html);
    let text = extract_jsonld_content(&document).expect("prose survives in the module");
    assert_eq!(text, LONG_PROSE.join("\n\n"));
}

#[test]
fn json_ld_body_of_only_whitespace_does_not_hide_the_readable_one() {
    let json = serde_json::json!({
        "@context": "https://schema.org",
        "@graph": [
            {"@type": "Article", "articleBody": " ".repeat(250)},
            {"@type": "Article", "articleBody": "WHITESPACE-SENTINEL ".to_string() + &"readable ".repeat(30)},
        ],
    });
    let html = format!(r#"<script type="application/ld+json">{json}</script>"#);
    let document = scraper::Html::parse_document(&html);
    let text = extract_jsonld_content(&document).expect("the readable body");
    assert!(text.contains("WHITESPACE-SENTINEL"), "{text}");
}

#[test]
fn a_related_article_nested_under_a_property_does_not_replace_the_pages_own() {
    let own = "OWNBODY-SENTINEL ".to_string() + &"the page itself. ".repeat(15);
    let related = "RELATED-SENTINEL ".to_string() + &"another page entirely. ".repeat(30);
    let json = serde_json::json!({
        "@context": "https://schema.org",
        "@type": "Article",
        "articleBody": own,
        "citation": {"@type": "Article", "articleBody": related},
    });
    let html = format!(r#"<script type="application/ld+json">{json}</script>"#);
    let document = scraper::Html::parse_document(&html);
    let text = extract_jsonld_content(&document).expect("the page's own body");
    assert!(text.contains("OWNBODY-SENTINEL"), "{text}");
}

#[test]
fn a_long_summary_does_not_beat_a_recoverable_compiled_body() {
    let data = serde_json::json!({"props": {"pageProps": {
        "description": "SUMMARY-SENTINEL ".to_string() + &"teaser words. ".repeat(30),
        "compiledSource": compiled_module(&LONG_PROSE),
    }}});
    let text = extract_nextjs_content(&data).expect("the recovered body");
    assert!(text.contains("ORDER-SENTINEL"), "{text}");
    assert!(!text.contains("SUMMARY-SENTINEL"), "{text}");
}

#[test]
fn a_long_summary_does_not_close_chunk_recovery_but_is_still_the_last_resort() {
    let data = serde_json::json!({"props": {"pageProps": {
        "description": "SUMMARY-SENTINEL ".to_string() + &"teaser words. ".repeat(30),
        "compiledSource": compiled_module(&["too short"]),
    }}});
    let html = format!(r#"<script id="__NEXT_DATA__" type="application/json">{data}</script>"#);
    assert!(is_nextjs_metadata_only(&html));
    let text = extract_nextjs_content(&data).expect("the summary, as a last resort");
    assert!(text.contains("SUMMARY-SENTINEL"), "{text}");
}

#[test]
fn a_later_body_field_is_tried_when_the_first_renders_empty() {
    let metadata = serde_json::json!({
        "@context": "https://schema.org",
        "@type": "Article",
        "headline": "Metadata only, with no article body anywhere inside this blob",
        "author": {"@type": "Person", "name": "A. Writer"},
        "publisher": {"@type": "Organization", "name": "Example Press"},
    })
    .to_string();
    let article = "LATERBODY-SENTINEL a body in a second field. ".repeat(6);
    let data = serde_json::json!({"props": {"pageProps": {
        "seo": {"body": metadata},
        "post": {"body": article},
    }}});
    let text = extract_nextjs_content(&data).expect("the second body field");
    assert!(text.contains("LATERBODY-SENTINEL"), "{text}");
}

#[test]
fn a_page_data_assignment_without_page_props_is_not_searched_whole() {
    let store = "STOREONLY-SENTINEL a store string. ".repeat(10);
    let html = format!(
        r#"<html><body><script>window.__NEXT_DATA__ = {{"props":{{"store":{{"x":"{store}"}}}}}};</script></body></html>"#
    );
    assert_eq!(extract_spa_data(&html), None);
}

fn next_data_page(page_props: &serde_json::Value, after: &str) -> String {
    let data = serde_json::json!({"props": {"pageProps": page_props}});
    format!(
        r#"<html><body><script id="__NEXT_DATA__" type="application/json">{data}</script>{after}</body></html>"#
    )
}

fn json_ld_with_module_body() -> serde_json::Value {
    serde_json::json!({
        "@context": "https://schema.org",
        "@type": "BlogPosting",
        "articleBody": compiled_module(&LONG_PROSE),
    })
}

#[test]
fn json_ld_script_with_a_recovered_module_body_only_fills_a_thin_result() {
    let html = format!(
        r#"<script type="application/ld+json">{}</script>"#,
        json_ld_with_module_body()
    );
    let found = extract_spa_candidate(&html).expect("the recovered prose");
    assert!(found.text.contains("ORDER-SENTINEL"), "{}", found.text);
    assert_eq!(found.source, SpaSource::GenericAssignment);
}

#[test]
fn next_field_holding_json_ld_with_a_module_body_only_fills_a_thin_result() {
    let html = next_data_page(
        &serde_json::json!({"body": json_ld_with_module_body().to_string()}),
        "",
    );
    let found = extract_spa_candidate(&html).expect("the recovered prose");
    assert!(found.text.contains("ORDER-SENTINEL"), "{}", found.text);
    assert_eq!(found.source, SpaSource::GenericAssignment);
}

#[test]
fn a_complete_body_in_a_later_field_beats_a_longer_recovered_module() {
    let module = compiled_module(&LONG_PROSE) + &" /* padding */".repeat(100);
    let data = serde_json::json!({"props": {"pageProps": {
        "source": module,
        "article": "<p>COMPLETE-SENTINEL the whole article in its own field. </p>".repeat(5),
    }}});
    let text = extract_nextjs_content(&data).expect("the complete body");
    assert!(text.contains("COMPLETE-SENTINEL"), "{text}");
    assert!(!text.contains("ORDER-SENTINEL"), "{text}");
}

#[test]
fn recovered_prose_survives_a_later_store_assignment() {
    let store = "STORE-SENTINEL a keyword list from the app store. ".repeat(10);
    let html = next_data_page(
        &serde_json::json!({"source": compiled_module(&LONG_PROSE)}),
        &format!(r#"<script>window.__PRELOADED_STATE__ = {{"bio":"{store}"}};</script>"#),
    );
    let found = extract_spa_candidate(&html).expect("a candidate");
    assert!(found.text.contains("ORDER-SENTINEL"), "{}", found.text);
    assert!(!found.text.contains("STORE-SENTINEL"), "{}", found.text);
}

#[test]
fn an_unrecognised_long_field_does_not_replace_recovered_prose_from_a_named_body() {
    let keywords = "KEYWORD-SENTINEL a list of tags and profile terms. ".repeat(10);
    let page_props = serde_json::json!({
        "source": compiled_module(&LONG_PROSE),
        "profileBlurb": keywords,
    });
    let data = serde_json::json!({"props": {"pageProps": page_props}});
    let text = extract_nextjs_content(&data).expect("the recovered prose");
    assert!(text.contains("ORDER-SENTINEL"), "{text}");
    assert!(!text.contains("KEYWORD-SENTINEL"), "{text}");
    assert!(is_nextjs_metadata_only(&next_data_page(&page_props, "")));
}

#[test]
fn recovered_prose_in_a_sveltekit_block_only_fills_a_thin_result() {
    let payload = serde_json::json!({
        "status": 200,
        "body": {"content": compiled_module(&LONG_PROSE)},
    });
    let html = format!(
        r#"<script type="application/json" data-sveltekit-fetched data-url="x">{payload}</script>"#
    );
    let found = extract_spa_candidate(&html).expect("the recovered prose");
    assert!(found.text.contains("ORDER-SENTINEL"), "{}", found.text);
    assert_eq!(found.source, SpaSource::GenericAssignment);
}

#[test]
fn recovered_prose_in_an_inline_page_data_assignment_only_fills_a_thin_result() {
    let data =
        serde_json::json!({"props": {"pageProps": {"source": compiled_module(&LONG_PROSE)}}});
    let html = format!("<html><body><script>window.__NEXT_DATA__ = {data};</script></body></html>");
    let found = extract_spa_candidate(&html).expect("the recovered prose");
    assert!(found.text.contains("ORDER-SENTINEL"), "{}", found.text);
    assert_eq!(found.source, SpaSource::GenericAssignment);
}

fn complete_body() -> String {
    "<p>COMPLETE-SENTINEL the whole article in its own field. </p>".repeat(5)
}

#[test]
fn a_later_complete_inline_page_data_assignment_beats_an_earlier_recovered_one() {
    let recovered =
        serde_json::json!({"props": {"pageProps": {"source": compiled_module(&LONG_PROSE)}}});
    let complete = serde_json::json!({"props": {"pageProps": {"body": complete_body()}}});
    let html = format!(
        "<script>window.__NEXT_DATA__ = {recovered};</script>\
         <script>window.__NEXT_DATA__ = {complete};</script>"
    );
    let found = extract_spa_candidate(&html).expect("the complete body");
    assert!(found.text.contains("COMPLETE-SENTINEL"), "{}", found.text);
    assert_eq!(found.source, SpaSource::Framework);
}

#[test]
fn complete_hidden_json_beats_recovered_inline_page_data() {
    let recovered =
        serde_json::json!({"props": {"pageProps": {"source": compiled_module(&LONG_PROSE)}}});
    let hidden = serde_json::json!({"body": "COMPLETE-SENTINEL a plain body. ".repeat(10)});
    let html =
        format!("<script>window.__NEXT_DATA__ = {recovered};</script><code><!--{hidden}--></code>");
    let found = extract_spa_candidate(&html).expect("the hidden body");
    assert!(found.text.contains("COMPLETE-SENTINEL"), "{}", found.text);
    assert_eq!(found.source, SpaSource::Framework);
}

#[test]
fn a_schema_org_body_in_an_unfamiliar_field_beats_recovered_prose() {
    let article = serde_json::json!({
        "@context": "https://schema.org",
        "@type": "Article",
        "articleBody": complete_body(),
    });
    let data = serde_json::json!({"props": {"pageProps": {
        "source": compiled_module(&LONG_PROSE),
        "structuredData": article.to_string(),
    }}});
    let text = extract_nextjs_content(&data).expect("the complete body");
    assert!(text.contains("COMPLETE-SENTINEL"), "{text}");
    assert!(!text.contains("ORDER-SENTINEL"), "{text}");
}

#[test]
fn a_recoverable_partial_module_still_counts_as_metadata_only() {
    let html = next_data_page(
        &serde_json::json!({"source": compiled_module(&LONG_PROSE)}),
        "",
    );
    assert!(is_nextjs_metadata_only(&html));
}
