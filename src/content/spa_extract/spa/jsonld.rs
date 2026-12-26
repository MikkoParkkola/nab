// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! JSON-LD structured data extraction (`<script type="application/ld+json">`).

use super::helpers::{prefer_complete, render_article_body};

/// Extract article content from `<script type="application/ld+json">` tags.
///
/// Many modern blogs (including JS-rendered ones) embed Schema.org structured
/// data as JSON-LD. This contains the article body in `articleBody` or `text`
/// (`description` is deliberately excluded: Schema.org defines it as a short
/// summary, and Ghost CMS and many other blogs truncate it to ~500 chars, so
/// falling through to readability yields the complete article from the DOM).
///
/// The body is chosen by [`render_article_body`], the same rule the SPA payload
/// renderer uses, so `@graph`, arrays and array-valued `@type` behave alike.
pub fn extract_jsonld_content(document: &scraper::Html) -> Option<String> {
    extract_jsonld_candidate(document).map(|(text, _)| text)
}

/// [`extract_jsonld_content`] plus whether the text was recovered from a
/// compiled script module. A complete body in any script beats a recovered one.
pub(crate) fn extract_jsonld_candidate(document: &scraper::Html) -> Option<(String, bool)> {
    let sel = scraper::Selector::parse(r#"script[type="application/ld+json"]"#).ok()?;

    prefer_complete(
        document
            .select(&sel)
            .filter_map(|script| {
                let json_text = script.text().collect::<String>();
                serde_json::from_str::<serde_json::Value>(json_text.trim()).ok()
            })
            .map(|value| render_article_body(&value)),
    )
}
