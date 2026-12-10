//! Shared helper utilities used across SPA extractor modules.

/// Find the longest string value anywhere in a JSON tree.
///
/// This is a last-resort fallback for Next.js / SPA pages that use proprietary
/// content key names. By finding the longest string, we can usually recover the
/// article body even when its field name is unknown.
///
/// Skips strings shorter than `min_len` to avoid picking up IDs, slugs, or
/// short metadata strings.
pub fn find_longest_string(value: &serde_json::Value, min_len: usize) -> Option<String> {
    strings_longest_first(value, min_len).into_iter().next()
}

/// Every string of at least `min_len` bytes in a JSON tree, longest first.
///
/// Callers that render a candidate try them in order, so a longest string that
/// is not content (metadata, compiled script) does not hide the next one.
pub(super) fn strings_longest_first(value: &serde_json::Value, min_len: usize) -> Vec<String> {
    fn walk(value: &serde_json::Value, min_len: usize, out: &mut Vec<String>) {
        match value {
            serde_json::Value::String(s) if s.len() >= min_len => out.push(s.clone()),
            serde_json::Value::Object(map) => map.values().for_each(|v| walk(v, min_len, out)),
            serde_json::Value::Array(arr) => arr.iter().for_each(|v| walk(v, min_len, out)),
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(value, min_len, &mut out);
    out.sort_by_key(|s| std::cmp::Reverse(s.len()));
    out
}

/// Render `candidates` in order and return the first that is content.
/// An empty render is a miss (see [`render_spa_content`]).
pub(super) fn first_rendered(candidates: impl IntoIterator<Item = String>) -> Option<String> {
    candidates
        .into_iter()
        .map(|candidate| render_spa_content(&candidate))
        .find(|rendered| !rendered.trim().is_empty())
}

/// Recursively walk a JSON value tree looking for a string field named `key`.
///
/// Returns the first string value found using depth-first search (object fields
/// before array items). Returns `None` if the key is not present.
pub fn find_content_by_key(value: &serde_json::Value, key: &str) -> Option<String> {
    match value {
        serde_json::Value::Object(map) => {
            if let Some(serde_json::Value::String(s)) = map.get(key) {
                return Some(s.clone());
            }
            for (_, v) in map {
                if let Some(found) = find_content_by_key(v, key) {
                    return Some(found);
                }
            }
            None
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                if let Some(found) = find_content_by_key(item, key) {
                    return Some(found);
                }
            }
            None
        }
        _ => None,
    }
}

/// Returns `true` for a Schema.org type name that denotes an article
/// (`Article`, `NewsArticle`, `BlogPosting`, `SocialMediaPosting`, `Report`, ...).
pub(super) fn is_article_type(name: &str) -> bool {
    ["Article", "Posting", "Report"]
        .iter()
        .any(|marker| name.contains(marker))
}

/// Parses `content` as Schema.org JSON: an object, or an array of objects, with
/// `@type` or a `@context` that names schema.org anywhere in it. Other JSON (`ActivityStreams` uses
/// `type`, not `@type`) is not Schema.org and returns `None`.
fn parse_schema_org_json(content: &str) -> Option<serde_json::Value> {
    let trimmed = content.trim();
    if !(trimmed.starts_with('{') || trimmed.starts_with('[')) {
        return None;
    }
    let is_schema = |value: &serde_json::Value| {
        value.as_object().is_some_and(|map| {
            // `@context` may be a string, an array, or an object such as
            // `{"@vocab": "https://schema.org/"}`.
            map.contains_key("@type")
                || map
                    .get("@context")
                    .is_some_and(|context| context.to_string().contains("schema.org"))
        })
    };
    let value = serde_json::from_str::<serde_json::Value>(trimmed).ok()?;
    let schema = match &value {
        serde_json::Value::Array(items) => items.iter().any(is_schema),
        other => is_schema(other),
    };
    schema.then_some(value)
}

/// Returns the longest `articleBody`/`text` of at least 200 bytes on an
/// article-typed node anywhere in `value`. A long `text` on an Answer, Comment
/// or other non-article node is not an article body.
pub(super) fn find_article_body(value: &serde_json::Value) -> Option<&str> {
    const MIN_BODY_LEN: usize = 200;
    match value {
        serde_json::Value::Object(map) => {
            let is_article = match map.get("@type") {
                Some(serde_json::Value::String(name)) => is_article_type(name),
                Some(serde_json::Value::Array(names)) => names
                    .iter()
                    .any(|name| name.as_str().is_some_and(is_article_type)),
                _ => false,
            };
            let own = is_article
                .then(|| {
                    ["articleBody", "text"]
                        .iter()
                        .filter_map(|key| map.get(*key).and_then(serde_json::Value::as_str))
                        .filter(|body| body.len() >= MIN_BODY_LEN && !is_compiled_script(body))
                        .max_by_key(|body| body.len())
                })
                .flatten();
            own.into_iter()
                .chain(map.values().filter_map(find_article_body))
                .max_by_key(|body| body.len())
        }
        serde_json::Value::Array(items) => items
            .iter()
            .filter_map(find_article_body)
            .max_by_key(|body| body.len()),
        _ => None,
    }
}

/// Convert a SPA content string (HTML or plain text) to clean markdown.
///
/// Serialized Schema.org JSON is data, not markup: it renders as its article
/// body, or as an empty string when it is metadata only (headline, author,
/// dates), so the caller falls through to readability extraction (MIK-8673).
/// A compiled script module (MDX output) is not page text either: its text is
/// recovered from its `children` literals, and a module that holds too little
/// of it renders as an empty string. Empty is the one "not content" signal:
/// every extractor treats it as a miss and moves on.
pub(super) fn render_spa_content(content: &str) -> String {
    if is_compiled_script(content) {
        // The article's text survives as `children` string literals inside the
        // module. Take it from there; a module with too little of it is a miss.
        let minified = content.replace("children: \"", "children:\"");
        return super::nextjs::extract_jsx_text_content(&minified).unwrap_or_default();
    }
    if let Some(value) = parse_schema_org_json(content) {
        return find_article_body(&value).map_or_else(String::new, render_markup);
    }
    render_markup(content)
}

/// `true` for a compiled MDX module: it defines `_createMdxContent`, or it is
/// a strict-mode script that reads its runtime from `arguments[0]`. Prose that
/// merely quotes `arguments[0]` or a JSX snippet is not matched.
pub fn is_compiled_script(content: &str) -> bool {
    let trimmed = content.trim_start();
    content.contains("function _createMdxContent")
        || ((trimmed.starts_with("\"use strict\"") || trimmed.starts_with("'use strict'"))
            && content.contains("arguments[0]"))
}

fn render_markup(content: &str) -> String {
    if content.contains('<') && content.contains('>') {
        let md = crate::content::html::html2md_parse(content);
        md.lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        content.to_string()
    }
}

/// Recursively collect substantial text strings from a JSON value tree.
///
/// Walks the entire JSON structure and collects string values that look like
/// meaningful text content (minimum length, not URLs/IDs/hashes).
pub(super) fn collect_text_from_json(value: &serde_json::Value, texts: &mut Vec<String>) {
    const MIN_TEXT_LEN: usize = 50;

    match value {
        serde_json::Value::String(s)
            if s.len() >= MIN_TEXT_LEN
                && !s.starts_with("http")
                && !s.starts_with("urn:")
                && !s.chars().all(|c| c.is_ascii_hexdigit() || c == '-') =>
        {
            texts.push(s.clone());
        }
        serde_json::Value::Object(map) => {
            for v in map.values() {
                collect_text_from_json(v, texts);
            }
        }
        serde_json::Value::Array(arr) => {
            for v in arr {
                collect_text_from_json(v, texts);
            }
        }
        _ => {}
    }
}

/// Strip `<!--` prefix and `-->` suffix from an HTML comment wrapper.
///
/// `LinkedIn` wraps `<code>` JSON in HTML comments: `<!--{...}-->`.
/// Returns the inner content unchanged if no wrapper is present.
pub(super) fn strip_html_comment_wrapper(s: &str) -> &str {
    let s = s.strip_prefix("<!--").unwrap_or(s);
    let s = s.strip_suffix("-->").unwrap_or(s);
    s.trim()
}

#[cfg(test)]
mod tests {
    use super::render_spa_content;

    const BODY: &str = "The full article text, long enough to count as a body. ";

    /// MIK-9752: markup in SPA content goes through the shared converter.
    #[test]
    fn render_markup_drops_script_text_and_raw_img_tags() {
        let md = super::render_markup(
            r#"<p>Body text.</p><img src="https://x.test/a.png" alt="a" width="9"><script type="application/ld+json">{"@context":"https://schema.org"}</script>"#,
        );
        assert!(md.contains("Body text."), "{md}");
        assert!(md.contains("![a](https://x.test/a.png)"), "{md}");
        assert!(!md.contains("<img") && !md.contains("@context"), "{md}");
    }

    #[test]
    fn render_spa_content_drops_schema_org_metadata_without_body() {
        for input in [
            r#"{"@context":"https://schema.org","@type":"SocialMediaPosting","headline":"H","description":"a <b>bold</b> claim"}"#,
            r#"[{"@context":"https://schema.org","@type":"SocialMediaPosting","headline":"H"}]"#,
            r#"{"@context":"https://schema.org","@type":"Article","articleBody":"Short stub."}"#,
        ] {
            assert_eq!(render_spa_content(input), "", "metadata-only: {input}");
        }
    }

    #[test]
    fn render_spa_content_recognises_array_and_vocab_contexts() {
        for input in [
            r#"{"@context":["https://schema.org"],"@graph":[{"headline":"H","description":"D"}]}"#,
            r#"{"@context":{"@vocab":"https://schema.org/"},"@graph":[{"headline":"H"}]}"#,
        ] {
            assert_eq!(render_spa_content(input), "", "metadata-only: {input}");
        }
    }

    #[test]
    fn render_spa_content_ignores_long_text_on_non_article_nodes() {
        let answer = "A long answer that is not the article. ".repeat(10);
        let input = format!(
            r#"{{"@context":"https://schema.org","@graph":[{{"@type":"Article","headline":"H"}},{{"@type":"FAQPage","mainEntity":[{{"@type":"Question","acceptedAnswer":{{"@type":"Answer","text":"{answer}"}}}}]}}]}}"#
        );
        assert_eq!(render_spa_content(&input), "");
    }

    #[test]
    fn render_spa_content_renders_the_article_body_of_schema_org_json() {
        let body = BODY.repeat(5);
        let input = format!(
            r#"{{"@context":"https://schema.org","@graph":[{{"@type":["NewsArticle"],"headline":"H","articleBody":"<p>{body}<b>end</b></p>"}}]}}"#
        );
        let out = render_spa_content(&input);
        assert!(
            out.contains("The full article text"),
            "body expected: {out}"
        );
        assert!(
            !out.contains("<b>") && !out.contains("@context"),
            "rendered prose expected: {out}"
        );
    }

    #[test]
    fn render_spa_content_leaves_non_schema_org_json_on_the_original_path() {
        let body = BODY.repeat(5);
        let activity = format!(
            r#"{{"@context":"https://www.w3.org/ns/activitystreams","type":"Article","content":"{body}"}}"#
        );
        assert_eq!(render_spa_content(&activity), activity);
    }

    #[test]
    fn render_spa_content_renders_html_inside_non_schema_json() {
        let out = render_spa_content(r#"{"body":"<p>Hello <b>world</b></p>"}"#);
        assert!(
            !out.contains("<b>"),
            "non-schema JSON must still be rendered: {out}"
        );
    }

    #[test]
    fn render_spa_content_still_renders_html() {
        assert!(!render_spa_content("<p>Hello <b>world</b></p>").contains("<p>"));
    }
}
