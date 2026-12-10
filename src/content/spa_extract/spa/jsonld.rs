//! JSON-LD structured data extraction (`<script type="application/ld+json">`).

use super::helpers::{find_article_body, render_spa_content};

/// Extract article content from `<script type="application/ld+json">` tags.
///
/// Many modern blogs (including JS-rendered ones) embed Schema.org structured
/// data as JSON-LD. This contains the article body in `articleBody` or `text`
/// (`description` is deliberately excluded: Schema.org defines it as a short
/// summary, and Ghost CMS and many other blogs truncate it to ~500 chars, so
/// falling through to readability yields the complete article from the DOM).
///
/// The body is chosen by [`find_article_body`], the same rule the SPA payload
/// renderer uses, so `@graph`, arrays and array-valued `@type` behave alike.
pub fn extract_jsonld_content(document: &scraper::Html) -> Option<String> {
    let sel = scraper::Selector::parse(r#"script[type="application/ld+json"]"#).ok()?;

    document
        .select(&sel)
        .filter_map(|script| {
            let json_text = script.text().collect::<String>();
            let value = serde_json::from_str::<serde_json::Value>(json_text.trim()).ok()?;
            find_article_body(&value).map(str::to_string)
        })
        .max_by_key(String::len)
        .map(|content| render_spa_content(&content))
}
