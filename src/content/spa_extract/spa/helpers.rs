// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Shared helper utilities used across SPA extractor modules.

/// Find the longest string value anywhere in a JSON tree.
///
/// This is a last-resort fallback for Next.js / SPA pages that use proprietary
/// content key names. By finding the longest string, we can usually recover the
/// article body even when its field name is unknown.
///
/// Skips strings shorter than `min_len` to avoid picking up IDs, slugs, or
/// short metadata strings, and strings that are one web address and nothing
/// else.
pub fn find_longest_string(value: &serde_json::Value, min_len: usize) -> Option<String> {
    strings_longest_first(value, min_len).into_iter().next()
}

/// A string that is one web address and nothing else: a link (an avatar, a
/// feed), never the page's text, however long it is.
pub(super) fn is_lone_url(s: &str) -> bool {
    let s = s.trim();
    let has_scheme = ["https://", "http://"]
        .iter()
        .any(|p| s.get(..p.len()).is_some_and(|h| h.eq_ignore_ascii_case(p)));
    // Whitespace, markup or any non-ASCII character after the address: text.
    has_scheme && !s.contains(|c: char| c.is_whitespace() || c == '<' || !c.is_ascii())
}

/// A long run of letters, digits and signs without one space: base64, a token,
/// a hash list. Writing without spaces (Chinese, Japanese, Thai) is not ASCII.
fn is_coded(s: &str) -> bool {
    let s = s.trim();
    s.len() >= 100 && s.is_ascii() && !s.contains(|c: char| c.is_whitespace() || c == '<')
}

/// Every string of at least `min_len` bytes in a JSON tree, longest first,
/// except one web address (see `is_lone_url`) and coded data (`is_coded`).
///
/// Callers that render a candidate try them in order, so a longest string that
/// is not content (metadata, compiled script) does not hide the next one.
pub(super) fn strings_longest_first(value: &serde_json::Value, min_len: usize) -> Vec<String> {
    fn walk(value: &serde_json::Value, min_len: usize, out: &mut Vec<String>) {
        match value {
            serde_json::Value::String(s)
                if s.len() >= min_len && !is_lone_url(s) && !is_coded(s) =>
            {
                out.push(s.clone());
            }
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

/// Rendered text and whether it was recovered from a compiled script module
/// (see [`first_rendered_with_origin`]). Every extractor that uses the shared
/// renderer returns this, so the chain ranks recovered prose by one rule.
pub(crate) type Rendered = (String, bool);

/// Render `candidates` and return the first complete one, and whether the text
/// was read back out of a compiled script module. An empty render is a miss
/// (see [`render_with_origin`]). Recovered text is whatever the module's plain
/// string literals hold, so it can be only part of the page and must not
/// outrank a server-rendered article: it is held back as a fallback that wins
/// only when no candidate renders complete, however the candidates are ordered.
pub(super) fn first_rendered_with_origin(
    candidates: impl IntoIterator<Item = String>,
) -> Option<(String, bool)> {
    prefer_complete(candidates.into_iter().map(|c| render_with_origin(&c)))
}

/// The first rendered `(text, recovered)` that is not recovered, else the first
/// recovered one. An empty render is a miss and is skipped.
pub(super) fn prefer_complete(
    rendered: impl IntoIterator<Item = (String, bool)>,
) -> Option<(String, bool)> {
    let mut ranking = Ranking::default();
    for found in rendered {
        if let Some(text) = ranking.offer(Some(found)) {
            return Some((text, false));
        }
    }
    ranking.into_held().map(|text| (text, true))
}

/// The one place that picks between candidates: complete text wins at once;
/// text recovered from a compiled module is only held (the first one kept) and
/// is the answer when nothing complete turns up. Everything that ranks
/// candidates, from one field list to the whole extractor chain, goes through it.
#[derive(Default)]
pub(crate) struct Ranking {
    held: Option<String>,
}

impl Ranking {
    /// Offer one extractor's result. Returns the text when it is complete (the
    /// caller stops); a blank result is a miss, a recovered one is held.
    pub(crate) fn offer(&mut self, found: Option<Rendered>) -> Option<String> {
        let (text, recovered) = found?;
        if text.trim().is_empty() {
            return None;
        }
        if !recovered {
            return Some(text);
        }
        self.held.get_or_insert(text);
        None
    }

    pub(crate) fn has_held(&self) -> bool {
        self.held.is_some()
    }

    /// The recovered text held back, if any.
    pub(crate) fn into_held(self) -> Option<String> {
        self.held
    }
}

/// The article body of `content` when it is Schema.org JSON whose body renders
/// complete (not recovered from a module). Lets an explicit article body in an
/// unfamiliar field outrank recovered prose; arbitrary strings do not.
pub(super) fn complete_schema_org_body(content: &str) -> Option<String> {
    let (text, recovered) = render_article_body(&parse_schema_org_json(content)?);
    (!recovered && !text.trim().is_empty()).then_some(text)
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

/// Every string value stored under a field named `key`, anywhere in the tree.
pub(super) fn find_all_by_key(value: &serde_json::Value, key: &str) -> Vec<String> {
    match value {
        serde_json::Value::Object(map) => map
            .iter()
            .flat_map(|(name, child)| match child {
                serde_json::Value::String(text) if name == key => vec![text.clone()],
                other => find_all_by_key(other, key),
            })
            .collect(),
        serde_json::Value::Array(items) => items
            .iter()
            .flat_map(|item| find_all_by_key(item, key))
            .collect(),
        _ => Vec::new(),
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

/// Collects, in document order, the `articleBody`/`text` strings of at least
/// 200 bytes on the article-typed nodes of a JSON-LD value. Only JSON-LD
/// containers are walked (arrays, `@graph`, `mainEntity`), so a long body on a
/// related or cited article nested under another property does not compete
/// with the page's own. A long `text` on an Answer, Comment or other
/// non-article node is not an article body.
pub(super) fn article_bodies<'a>(value: &'a serde_json::Value, out: &mut Vec<&'a str>) {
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
            if is_article {
                for key in ["articleBody", "text"] {
                    if let Some(body) = map.get(key).and_then(serde_json::Value::as_str)
                        && body.len() >= MIN_BODY_LEN
                    {
                        out.push(body);
                    }
                }
            }
            for key in ["@graph", "mainEntity"] {
                if let Some(child) = map.get(key) {
                    article_bodies(child, out);
                }
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                article_bodies(item, out);
            }
        }
        _ => {}
    }
}

/// The page's own article body from a JSON-LD value, rendered, and whether it
/// was recovered from a compiled module: a complete body anywhere in document
/// order beats a recovered one; a whitespace-only body is skipped.
pub(super) fn render_article_body(value: &serde_json::Value) -> (String, bool) {
    let mut bodies = Vec::new();
    article_bodies(value, &mut bodies);
    prefer_complete(bodies.into_iter().map(render_body)).unwrap_or_default()
}

/// Render one article body: compiled script yields its prose (recovered, so
/// `true`), anything else goes through the markup path.
fn render_body(body: &str) -> (String, bool) {
    if is_compiled_script(body) {
        (
            super::nextjs::extract_jsx_text_content(body).unwrap_or_default(),
            true,
        )
    } else {
        (render_markup(body), false)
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
///
/// Also says whether the text was recovered from a compiled script module,
/// directly or as the body of serialized JSON-LD.
pub(super) fn render_with_origin(content: &str) -> (String, bool) {
    if is_compiled_script(content) {
        // The article's text survives as `children` string literals inside the
        // module. Take it from there; a module with too little of it is a miss.
        return render_body(content);
    }
    if let Some(value) = parse_schema_org_json(content) {
        return render_article_body(&value);
    }
    (render_markup(content), false)
}

/// `true` for a compiled MDX module: a script that opens with a strict-mode
/// directive (as `@mdx-js` output does) and then reads its runtime from
/// `arguments[0]` or defines `_createMdxContent`. Prose that merely quotes or
/// names those, or opens with the words "use strict" in running text, is not
/// matched because the directive must be the whole first statement.
pub fn is_compiled_script(content: &str) -> bool {
    let rest = content.trim_start();
    let after_directive = ["\"use strict\"", "'use strict'"]
        .iter()
        .find_map(|directive| rest.strip_prefix(directive))
        .map(str::trim_start);
    after_directive.is_some_and(|body| {
        let reads_runtime = body.contains("arguments[0]") || body.contains("_createMdxContent");
        body.starts_with(';') && reads_runtime
    })
}

/// Looser check for a whole HTML page, where the module sits inside a JSON or
/// script string and so does not start at a string boundary.
pub fn page_holds_compiled_script(html: &str) -> bool {
    html.contains("use strict")
        && (html.contains("arguments[0]") || html.contains("_createMdxContent"))
}

fn render_markup(content: &str) -> String {
    if content.contains('<') && content.contains('>') {
        let md = crate::content::html::html_to_md(content);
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
                && !is_lone_url(s)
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
    use super::render_with_origin;

    fn render_spa_content(content: &str) -> String {
        render_with_origin(content).0
    }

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

    /// MIK-11552: a string that is only one web address is a link, never text.
    #[test]
    fn strings_longest_first_skips_a_lone_url_and_keeps_prose_that_holds_one() {
        let url = format!("https://img.example.test/{}", "a".repeat(260));
        let upper = format!("HTTPS://img.example.test/{}", "b".repeat(260));
        let markup = format!("https://img.example.test/{}<p>text</p>", "c".repeat(260));
        let prose = format!("See {url} for the picture. {}", "More words. ".repeat(20));
        let tree = serde_json::json!({ "user": { "avatar": url, "big": upper }, "text": prose, "html": markup });
        assert_eq!(
            super::strings_longest_first(&tree, 200),
            vec![prose, markup]
        );
    }

    #[test]
    fn strings_longest_first_skips_coded_data_and_keeps_text_without_spaces() {
        let coded = "CgtkZWFydERyeUNFUSr6".repeat(20);
        let chinese = "这是一段没有空格的正文。".repeat(10);
        let thai = "ภาษาไทยเขียนโดยไม่เว้นวรรค".repeat(8);
        let tree = serde_json::json!({ "token": coded, "zh": chinese, "th": thai });
        let mut kept = super::strings_longest_first(&tree, 200);
        kept.sort();
        let mut want = vec![chinese, thai];
        want.sort();
        assert_eq!(kept, want);
    }

    /// Japanese and Chinese prose has no spaces: an address followed straight
    /// by such text is prose, not a bare link.
    #[test]
    fn strings_longest_first_keeps_an_address_followed_by_unspaced_japanese() {
        let text = format!(
            "https://example.test/xの記事では{}",
            "詳しく説明します。".repeat(20)
        );
        let tree = serde_json::json!({ "body": text });
        assert_eq!(super::strings_longest_first(&tree, 200), vec![text]);
    }

    #[test]
    fn collect_text_from_json_keeps_prose_that_begins_with_an_address() {
        let prose = "https://example.test/a is the source of this long enough sentence of prose";
        let bare = format!("https://example.test/{}", "b".repeat(60));
        let upper = format!("HTTPS://example.test/{}", "c".repeat(60));
        let tree = serde_json::json!({ "a": prose, "b": bare, "c": upper });
        let mut texts = Vec::new();
        super::collect_text_from_json(&tree, &mut texts);
        assert_eq!(texts, vec![prose.to_string()]);
    }
}
