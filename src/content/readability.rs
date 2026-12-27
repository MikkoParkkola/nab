// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Mozilla Readability article extraction.
//!
//! Extracts the main article content from HTML pages while filtering out
//! navigation, sidebars, footers, ads, and other boilerplate.
//!
//! # Strategy
//!
//! 1. Parse HTML into DOM with `scraper`
//! 2. Apply readability algorithm (score nodes by text density, remove unlikely candidates)
//! 3. Extract article metadata (title, excerpt)
//! 4. Return clean HTML for conversion to markdown
//!
//! # Fallback
//!
//! If extraction fails (e.g., non-article pages), returns `None` and the caller
//! falls back to direct conversion.

use std::sync::LazyLock;

use scraper::{ElementRef, Html, Selector};

static H1_SELECTOR: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("h1").expect("static h1 selector"));
static ARTICLE_SELECTOR: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("article").expect("static article selector"));
static MAIN_SELECTOR: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("main").expect("static main selector"));
/// The older way to mark the main part, which Sphinx still writes. On the whole
/// page it marks nothing.
static ROLE_MAIN_SELECTOR: LazyLock<Selector> = LazyLock::new(|| {
    Selector::parse(r#"[role="main"]:not(html):not(body)"#).expect("static role=main selector")
});
static DENSITY_CANDIDATE_SELECTOR: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("div, section").expect("static density selector"));
static TITLE_SELECTOR: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("title").expect("static title selector"));
static OG_TITLE_SELECTOR: LazyLock<Selector> = LazyLock::new(|| {
    Selector::parse("meta[property='og:title']").expect("static og:title selector")
});
static SUBSTACK_TITLE_SELECTOR: LazyLock<Selector> = LazyLock::new(|| {
    Selector::parse("h1.post-title, .post-title").expect("static substack title selector")
});
static SUBSTACK_SUBTITLE_SELECTOR: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse(".subtitle").expect("static substack subtitle selector"));
static SUBSTACK_BODY_SELECTOR: LazyLock<Selector> = LazyLock::new(|| {
    Selector::parse(".available-content .body.markup").expect("static substack body selector")
});
static SUBSTACK_NOISE_SELECTOR: LazyLock<Selector> = LazyLock::new(|| {
    Selector::parse(
        ".subscription-widget-wrap, \
         .subscription-widget-wrap-editor, \
         .subscription-widget, \
         .subscribe-widget, \
         .subscription-widget-subscribe, \
         .post-ufi, \
         .byline-wrapper, \
         form, input, button, iframe, svg, picture, source, img",
    )
    .expect("static substack noise selector")
});
static WP_ENTRY_CONTENT_SELECTOR: LazyLock<Selector> = LazyLock::new(|| {
    Selector::parse("div.entry-content").expect("static wordpress entry-content selector")
});
static WP_NOISE_SELECTOR: LazyLock<Selector> = LazyLock::new(|| {
    Selector::parse("figure, picture, source, img, svg, iframe, form, input, button")
        .expect("static wordpress noise selector")
});

/// Extracted article content from HTML.
#[derive(Debug, Clone)]
pub struct Article {
    /// Article title (from <title>, <h1>, or metadata).
    pub title: String,
    /// Main article content as clean HTML.
    pub content_html: String,
    /// Plain text excerpt (~200 chars).
    pub excerpt: String,
    /// Text-only version of the content.
    pub text_content: String,
    /// Which extractor produced this article.
    pub source: ArticleSource,
}

/// Which extractor produced an [`Article`].
///
/// Site-specific extractors are trusted as-is; a generic pick can be a wrong
/// block (a teaser, a bio, image credits), so the HTML selection step checks
/// it against the size of the whole page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArticleSource {
    /// `extract_substack_article`.
    Substack,
    /// `extract_wordpress_article`.
    WordPress,
    /// The readability crate, semantic `<article>`/`<main>` or text-density extraction.
    Generic,
}

/// Extract article content using readability algorithm.
///
/// Returns `Some(Article)` if extraction succeeds, `None` if the page
/// doesn't look like an article (e.g., homepage, search results) or is
/// nested too deeply to read (the readability crate walks it recursively).
pub fn extract_article(html: &str, url: &str) -> Option<Article> {
    super::depth::guarded(html, || extract_article_measured(html, url))
        .ok()
        .flatten()
}

/// [`extract_article`] for a caller already under the depth guard for `html`.
pub(crate) fn extract_article_measured(html: &str, url: &str) -> Option<Article> {
    let mut article = extract_article_marked(html, url)?;
    // The markers belong to nab's own conversion; callers get plain text.
    for text in [
        &mut article.content_html,
        &mut article.text_content,
        &mut article.excerpt,
    ] {
        *text = super::md_blocks::strip_block_prefixes(text).into_owned();
    }
    Some(article)
}

/// [`extract_article`] with each code block's language marker still in front
/// of its text, which the markdown conversion reads (the readability crate
/// drops the class that carried the language).
pub(crate) fn extract_article_marked(html: &str, url: &str) -> Option<Article> {
    // The converter's marker characters never come from the page, and each
    // code block becomes one text node: the readability crate deletes the
    // whitespace-only text nodes inside `<pre>` otherwise.
    let html = super::md_blocks::without_marker_chars(html);
    let html = super::md_blocks::normalize_pre_blocks(&html);
    let html = html.as_ref();
    if let Some(substack_result) = extract_substack_article(html) {
        tracing::debug!(
            "substack extraction: {} chars for {}",
            substack_result.text_content.len(),
            url
        );
        return Some(substack_result);
    }

    if let Some(wordpress_result) = extract_wordpress_article(html) {
        tracing::debug!(
            "wordpress entry-content extraction: {} chars for {}",
            wordpress_result.text_content.len(),
            url
        );
        return Some(wordpress_result);
    }

    let readability_result = extract_with_readability_crate(html, url);
    let scraper_result = extract_with_scraper(html);

    // Pick the result with more content.  The readability crate sometimes
    // truncates list-heavy articles (e.g. Ghost blogs with <ol>/<li>), so
    // compare its output with our semantic <article>/<main> extraction and
    // use whichever captured more text.
    match (readability_result, scraper_result) {
        (Some(r), Some(s)) => {
            tracing::debug!(
                "readability: {} chars, scraper: {} chars",
                r.text_content.len(),
                s.text_content.len()
            );
            if s.text_content.len() > r.text_content.len() {
                Some(s)
            } else {
                Some(r)
            }
        }
        (Some(r), None) => Some(r),
        (None, Some(s)) => Some(s),
        (None, None) => None,
    }
}

/// Convert an extracted article into compact markdown.
#[must_use]
pub fn article_to_markdown(article: &Article) -> String {
    // Marker characters never come from the caller. nab's own pipeline keeps
    // the markers `extract_article_marked` wrote and calls the raw converter.
    let clean = Article {
        title: article.title.clone(),
        content_html: super::md_blocks::without_marker_chars(&article.content_html).into_owned(),
        excerpt: article.excerpt.clone(),
        text_content: article.text_content.clone(),
        source: article.source,
    };
    // The whole stash-and-restore cycle under the depth guard, so the code
    // blocks stay on the thread that restores them; a refusal is empty.
    super::depth::guarded(&clean.content_html, || {
        super::md_blocks::restoring(|| article_to_markdown_raw(&clean))
    })
    .unwrap_or_default()
}

/// [`article_to_markdown`] with code blocks still one-line placeholders: the
/// trim and blank-line rebuild below would otherwise rewrite the code.
pub(crate) fn article_to_markdown_raw(article: &Article) -> String {
    let first_block = super::md_blocks::block_count();
    let md = crate::content::html::html_to_md_raw(&article.content_html);
    // The code this article stashed, counted even where a token got lost.
    let owned = first_block..super::md_blocks::block_count();
    // The converter's blank lines are the block separators and stay (a run
    // collapses to one); the lines are joined as they came, so a table keeps
    // its rows together.
    let mut lines: Vec<&str> = Vec::new();
    for line in md.lines().map(super::md_blocks::trim_line) {
        crate::content::html::push_collapsed(&mut lines, line);
    }
    let md_result = lines.join("\n").trim_end().to_string();

    // The conversion can come out short on list-heavy content (<ol>/<li>). If the
    // article's plain text is significantly longer than the markdown output,
    // fall back to the plain text which preserves all content from the DOM.
    // Visible text only: `text_content` also holds script and style text,
    // which the converter drops on purpose (MIK-9752). The plain text has no
    // code blocks (it would flatten their lines), so an article that has one
    // keeps the markdown. The markdown is measured with its code restored.
    let text = visible_text(&article.content_html);
    let has_code = super::md_blocks::owned_count(&owned) > 0;
    if !has_code && text.len() > super::md_blocks::restored_text(&md_result, &owned).len() + 100 {
        plain_text_to_markdown_blocks(&text)
    } else {
        md_result
    }
}

/// The text a reader sees in `html`: every text node outside `<script>` and
/// `<style>`, separated by spaces.
fn visible_text(html: &str) -> String {
    let fragment = Html::parse_fragment(html);
    let mut out = String::new();
    for node in fragment.root_element().descendants() {
        let Some(text) = node.value().as_text() else {
            continue;
        };
        let hidden = node.ancestors().any(|a| {
            a.value()
                .as_element()
                .is_some_and(|e| matches!(e.name(), "script" | "style"))
        });
        if !hidden {
            out.push_str(text);
            out.push(' ');
        }
    }
    // Source indentation is not text: collapse it, so it cannot make the
    // plain text look longer than the markdown.
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn plain_text_to_markdown_blocks(text: &str) -> String {
    const MAX_PARAGRAPH_CHARS: usize = 1_000;

    let mut paragraphs = Vec::new();
    let mut current = String::new();
    for word in text.split_whitespace() {
        let separator_len = usize::from(!current.is_empty());
        if !current.is_empty() && current.len() + separator_len + word.len() > MAX_PARAGRAPH_CHARS {
            paragraphs.push(std::mem::take(&mut current));
        }
        if !current.is_empty() {
            current.push(' ');
        }
        current.push_str(word);
    }
    if !current.is_empty() {
        paragraphs.push(current);
    }

    paragraphs.join("\n\n")
}

/// Extract the authored body from Substack's static post DOM.
///
/// Substack pages include the complete post body in `.available-content
/// .body.markup`, but the surrounding `<article>` also contains header UI,
/// reaction buttons, subscribe forms, image `srcset` payloads, recommendations,
/// and comments. Generic readability scoring can therefore pick a node that is
/// technically longer but much less useful to an LLM.
fn extract_substack_article(html: &str) -> Option<Article> {
    let document = Html::parse_document(html);
    let body = document.select(&SUBSTACK_BODY_SELECTOR).next()?;
    let title = extract_substack_title(&document)?;
    let subtitle = extract_substack_subtitle(&document);

    let body_html = strip_substack_noise(&body.html());
    let mut content_html = String::from("<article>");
    content_html.push_str("<h1>");
    content_html.push_str(&escape_html_text(&title));
    content_html.push_str("</h1>");

    if let Some(subtitle) = subtitle.as_ref() {
        content_html.push_str("<p><em>");
        content_html.push_str(&escape_html_text(subtitle));
        content_html.push_str("</em></p>");
    }

    content_html.push_str(&body_html);
    content_html.push_str("</article>");

    let text_content = strip_html_tags(&content_html);
    if text_content.len() < 100 {
        return None;
    }

    let excerpt = text_content
        .chars()
        .take(200)
        .collect::<String>()
        .trim()
        .to_string();

    Some(Article {
        title,
        content_html,
        excerpt,
        text_content,
        source: ArticleSource::Substack,
    })
}

fn extract_substack_title(document: &Html) -> Option<String> {
    document
        .select(&SUBSTACK_TITLE_SELECTOR)
        .find_map(|title| {
            let text = title.text().collect::<Vec<_>>().join(" ");
            let text = normalize_whitespace(&text);
            if text.is_empty() { None } else { Some(text) }
        })
        .or_else(|| extract_og_title(document))
}

fn extract_substack_subtitle(document: &Html) -> Option<String> {
    document
        .select(&SUBSTACK_SUBTITLE_SELECTOR)
        .find_map(|title| {
            let text = title.text().collect::<Vec<_>>().join(" ");
            let text = normalize_whitespace(&text);
            if text.is_empty() { None } else { Some(text) }
        })
}

fn extract_og_title(document: &Html) -> Option<String> {
    document.select(&OG_TITLE_SELECTOR).find_map(|og| {
        og.value().attr("content").and_then(|content| {
            let title = content.trim().to_string();
            if title.is_empty() { None } else { Some(title) }
        })
    })
}

fn strip_substack_noise(html: &str) -> String {
    strip_selected_noise(html, &SUBSTACK_NOISE_SELECTOR)
}

/// Extract the authored body from `WordPress` `div.entry-content`.
///
/// NVIDIA developer blogs (and other WP templates) put the article in
/// `.entry-content` but wrap it in `<main>` alongside hero images whose
/// `srcset` attributes dominate the markdown. Prefer the authored node
/// the same way Substack prefers `.available-content .body.markup`.
fn extract_wordpress_article(html: &str) -> Option<Article> {
    let document = Html::parse_document(html);
    let body = document.select(&WP_ENTRY_CONTENT_SELECTOR).next()?;
    let title = extract_title(&document);
    let body_html = strip_selected_noise(&body.html(), &WP_NOISE_SELECTOR);

    let mut content_html = String::from("<article>");
    if !title.is_empty() && title != "Untitled" {
        content_html.push_str("<h1>");
        content_html.push_str(&escape_html_text(&title));
        content_html.push_str("</h1>");
    }
    content_html.push_str(&body_html);
    content_html.push_str("</article>");

    let text_content = strip_html_tags(&content_html);
    if text_content.len() < 100 {
        return None;
    }

    let excerpt = text_content
        .chars()
        .take(200)
        .collect::<String>()
        .trim()
        .to_string();

    Some(Article {
        title,
        content_html,
        excerpt,
        text_content,
        source: ArticleSource::WordPress,
    })
}

fn strip_selected_noise(html: &str, selector: &Selector) -> String {
    let mut document = Html::parse_fragment(html);
    let excluded_ids: std::collections::HashSet<_> =
        document.select(selector).map(|el| el.id()).collect();
    crate::content::html::detach_nodes(&mut document, &excluded_ids);
    // The parser's serializer escapes text and attribute values (MIK-11329).
    super::md_blocks::keep_pre_newlines(&mut document);
    document.root_element().inner_html()
}

fn escape_html_text(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn normalize_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Extract using the readability crate.
fn extract_with_readability_crate(html: &str, url: &str) -> Option<Article> {
    // Parse with readability crate
    let product =
        readability::extractor::extract(&mut html.as_bytes(), &url::Url::parse(url).ok()?).ok()?;

    // Verify we got meaningful content (at least 100 chars)
    let text_content = strip_html_tags(&product.content);
    if text_content.len() < 100 {
        return None;
    }

    // Create excerpt (first ~200 chars of text)
    let excerpt = text_content
        .chars()
        .take(200)
        .collect::<String>()
        .trim()
        .to_string();

    // The one title resolver reads the page itself (the crate drops every h1
    // from its content); then an h1 of the content, then the crate's title.
    let title = heading_title(&Html::parse_document(html))
        .or_else(|| extract_h1_from_html(&product.content))
        .unwrap_or(product.title);

    Some(Article {
        title,
        content_html: product.content,
        excerpt,
        text_content,
        source: ArticleSource::Generic,
    })
}

/// Extract h1 text from HTML fragment.
fn extract_h1_from_html(html: &str) -> Option<String> {
    let document = Html::parse_fragment(html);
    let h1 = document.select(&H1_SELECTOR).next()?;
    let title = h1.text().collect::<Vec<_>>().join(" ").trim().to_string();
    if title.is_empty() { None } else { Some(title) }
}

/// Fallback extraction using scraper and basic heuristics.
///
/// Strategy:
/// 1. Find <article>, <main>, or largest content block by text density
/// 2. Strip <nav>, <header>, <footer>, <aside>, <script>, <style>
/// 3. Score remaining blocks by text-to-tag ratio
fn extract_with_scraper(html: &str) -> Option<Article> {
    let document = Html::parse_document(html);

    // Try semantic HTML5 elements first
    if let Some(article) = try_semantic_extraction(&document) {
        return Some(article);
    }

    // Fallback: find largest content block by text density
    find_main_content_by_density(&document)
}

/// Try extracting from semantic HTML5 elements (<article>, <main>).
fn try_semantic_extraction(document: &Html) -> Option<Article> {
    // Try <article> first
    if let Some(article_elem) = document.select(&ARTICLE_SELECTOR).next() {
        return extract_from_element(article_elem, document);
    }

    // Try <main>
    if let Some(main_elem) = document.select(&MAIN_SELECTOR).next() {
        return extract_from_element(main_elem, document);
    }

    // Then the same mark as an attribute
    if let Some(main_elem) = document.select(&ROLE_MAIN_SELECTOR).next() {
        return extract_from_element(main_elem, document);
    }

    None
}

/// Extract article from a specific DOM element.
fn extract_from_element(
    element: scraper::element_ref::ElementRef,
    document: &Html,
) -> Option<Article> {
    // Get the HTML of this element
    let content_html = element.html();

    // Extract text content
    let text_content = element.text().collect::<Vec<_>>().join(" ");

    // Clean up whitespace
    let text_content = text_content
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");

    if text_content.len() < 100 {
        return None; // Too short to be meaningful article
    }

    // Extract title (from <h1> or <title>)
    let title = extract_title(document);

    // Create excerpt
    let excerpt = text_content
        .chars()
        .take(200)
        .collect::<String>()
        .trim()
        .to_string();

    Some(Article {
        title,
        content_html,
        excerpt,
        text_content,
        source: ArticleSource::Generic,
    })
}

/// Find main content by analyzing text density of all elements.
fn find_main_content_by_density(document: &Html) -> Option<Article> {
    // Score all div and section elements
    let mut scored_elements = Vec::new();

    for element in document.select(&DENSITY_CANDIDATE_SELECTOR) {
        // Skip elements that look like navigation/boilerplate
        if is_unlikely_candidate(&element) {
            continue;
        }

        let text = element.text().collect::<Vec<_>>().join(" ");
        let text_len = text.len();

        if text_len < 100 {
            continue; // Too short
        }

        // Calculate text density (text length / HTML length)
        let html_len = element.html().len();
        #[allow(clippy::cast_precision_loss)]
        let density = text_len as f64 / html_len.max(1) as f64;

        scored_elements.push((density, element, text));
    }

    // Sort by density (highest first)
    scored_elements.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));

    // Take the highest-scoring element
    if let Some((_, element, text)) = scored_elements.first() {
        let title = extract_title(document);
        let text_content = text.split_whitespace().collect::<Vec<_>>().join(" ");
        let excerpt = text_content
            .chars()
            .take(200)
            .collect::<String>()
            .trim()
            .to_string();

        return Some(Article {
            title,
            content_html: element.html(),
            excerpt,
            text_content,
            source: ArticleSource::Generic,
        });
    }

    None
}

/// Check if an element is unlikely to be main content.
fn is_unlikely_candidate(element: &scraper::element_ref::ElementRef) -> bool {
    let class = element.value().attr("class").unwrap_or("");
    let id = element.value().attr("id").unwrap_or("");
    let combined = format!("{class} {id}").to_lowercase();

    combined.contains("nav")
        || combined.contains("menu")
        || combined.contains("sidebar")
        || combined.contains("footer")
        || combined.contains("header")
        || combined.contains("advertisement")
        || combined.contains("ad-")
        || combined.contains("social")
        || combined.contains("share")
        || combined.contains("comment")
}

/// Where a heading sits decides whether it can be the page title.
#[derive(Clone, Copy, PartialEq)]
enum Place {
    /// Inside `article`, `main` or `role="main"`.
    Article,
    /// In navigation, an aside or a footer: never a title.
    Chrome,
    /// Anywhere else.
    Other,
}

fn place_of(el: ElementRef<'_>) -> Place {
    let mut in_article = false;
    for ancestor in el.ancestors().filter_map(ElementRef::wrap) {
        let name = ancestor.value().name();
        if matches!(name, "nav" | "aside" | "footer") {
            return Place::Chrome;
        }
        in_article |=
            matches!(name, "article" | "main") || ancestor.value().attr("role") == Some("main");
    }
    if in_article {
        Place::Article
    } else {
        Place::Other
    }
}

fn in_masthead(el: ElementRef<'_>) -> bool {
    el.ancestors()
        .filter_map(ElementRef::wrap)
        .any(|a| a.value().name() == "header")
}

/// What a reader sees of `el`: permalink anchors left out, text nodes joined
/// as they are (no space invented between neighbours), `<br>` as a space.
fn shown_text(el: ElementRef<'_>) -> String {
    let is_permalink = |a: &scraper::node::Element| {
        a.name() == "a"
            && a.classes()
                .any(|c| matches!(c, "headerlink" | "anchor" | "permalink"))
    };
    let mut text = String::new();
    for node in el.descendants() {
        let hidden = node
            .ancestors()
            .filter_map(|a| a.value().as_element())
            .any(is_permalink);
        if hidden {
            continue;
        }
        match node.value() {
            scraper::Node::Text(chunk) => text.push_str(chunk),
            scraper::Node::Element(e) if e.name() == "br" => text.push(' '),
            _ => {}
        }
    }
    normalize_whitespace(&text)
}

/// The text of a `<title>` before its first site-name separator.
fn title_lead(document: &Html) -> Option<String> {
    let full = shown_text(document.select(&TITLE_SELECTOR).next()?);
    let cut = [" | ", " — ", " – ", " - ", " · "]
        .iter()
        .filter_map(|sep| full.find(sep))
        .min();
    Some(cut.map_or(full.clone(), |at| full[..at].to_string()))
}

/// The page's own title, as a heading: the one resolver for the article's
/// `title` and for the `# Title` line nab puts on top of the markdown.
/// Ranked, first match wins:
/// 1. an `h1` inside the article (`article`, `main`, `role="main"`);
/// 2. a heading of a `<header>` inside the article;
/// 3. a `<header>` heading equal to the lead of the `<title>` tag, so site
///    branding is not taken for the title;
/// 4. any other `h1` that is outside navigation, asides, footers and headers.
pub(crate) fn heading_title(document: &Html) -> Option<String> {
    static HEADER_HEADING: LazyLock<Selector> = LazyLock::new(|| {
        Selector::parse("header h1, header h2, header h3").expect("static header heading")
    });
    let non_empty = |el: ElementRef<'_>| Some(shown_text(el)).filter(|t| !t.is_empty());
    let lead = title_lead(document);

    let article_h1 = document
        .select(&H1_SELECTOR)
        .filter(|h| place_of(*h) == Place::Article)
        .find_map(non_empty);
    let article_header = || {
        document
            .select(&HEADER_HEADING)
            .filter(|h| place_of(*h) == Place::Article)
            .find_map(non_empty)
    };
    let branded_header = || {
        document
            .select(&HEADER_HEADING)
            .filter(|h| place_of(*h) != Place::Chrome)
            .filter_map(non_empty)
            .find(|t| lead.as_deref().is_some_and(|l| l.eq_ignore_ascii_case(t)))
    };
    let plain_h1 = || {
        document
            .select(&H1_SELECTOR)
            .filter(|h| place_of(*h) == Place::Other && !in_masthead(*h))
            .find_map(non_empty)
    };
    article_h1
        .or_else(article_header)
        .or_else(branded_header)
        .or_else(plain_h1)
}

/// Extract title from document (a heading, `<title>`, or `OpenGraph`).
fn extract_title(document: &Html) -> String {
    if let Some(title) = heading_title(document) {
        return title;
    }

    // Try <title>
    if let Some(title) = document.select(&TITLE_SELECTOR).next() {
        let title = title
            .text()
            .collect::<Vec<_>>()
            .join(" ")
            .trim()
            .to_string();
        if !title.is_empty() {
            return title;
        }
    }

    // Try OpenGraph meta tag
    if let Some(og) = document.select(&OG_TITLE_SELECTOR).next()
        && let Some(content) = og.value().attr("content")
    {
        let title = content.trim().to_string();
        if !title.is_empty() {
            return title;
        }
    }

    "Untitled".to_string()
}

/// Strip HTML tags from content to get plain text.
fn strip_html_tags(html: &str) -> String {
    let document = Html::parse_fragment(html);
    document
        .root_element()
        .text()
        .collect::<Vec<_>>()
        .join(" ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    static DIV_SELECTOR: LazyLock<Selector> =
        LazyLock::new(|| Selector::parse("div").expect("static div selector"));

    /// MIK-11329: the noise strip re-serializes the tree, so decoded text and
    /// attribute values must be escaped again.
    #[test]
    fn strip_selected_noise_keeps_escaped_text_and_attributes() {
        let html = r#"<div class="x">gone</div><pre>&lt;b&gt;bold&lt;/b&gt; &amp; co</pre><a href="/q?a=1&amp;b=&lt;2&gt;">l</a>"#;
        let out = strip_selected_noise(html, &DIV_SELECTOR);
        assert!(!out.contains("gone"));
        assert!(!out.contains("<b>bold"), "text became markup: {out}");
        let doc = Html::parse_fragment(&out);
        let anchor = Selector::parse("a").unwrap();
        let href = doc
            .select(&anchor)
            .next()
            .and_then(|a| a.value().attr("href"));
        assert_eq!(href, Some("/q?a=1&b=<2>"));
        let pre = Selector::parse("pre").unwrap();
        let pre_text = doc
            .select(&pre)
            .next()
            .map(|p| p.text().collect::<String>());
        assert_eq!(pre_text.as_deref(), Some("<b>bold</b> & co"));
    }

    /// MIK-11333 review: one resolver for the title. The article's own `h1`
    /// beats a masthead heading, a header heading may stand in when it repeats
    /// the lead of the `<title>` tag, and text nodes join without a space.
    #[test]
    fn heading_title_ranks_the_articles_own_heading_first() {
        let title_of = |html: &str| heading_title(&Html::parse_document(html));
        assert_eq!(
            title_of(
                "<body><header><h1>Site</h1></header><main><h1>Real <span>T</span>itle</h1></main></body>"
            )
            .as_deref(),
            Some("Real Title")
        );
        assert_eq!(
            title_of(
                "<head><title>Post | Site</title></head><body><header><h2>Site</h2></header><header><h2>Post</h2></header></body>"
            )
            .as_deref(),
            Some("Post")
        );
        assert_eq!(
            title_of("<body><nav><h1>Menu</h1></nav><div><h1>Plain</h1></div></body>").as_deref(),
            Some("Plain")
        );
        assert_eq!(
            title_of("<body><header><h1>Only masthead</h1></header></body>"),
            None
        );
    }

    /// MIK-11406: the public article converter takes no marker characters
    /// from its caller; they would act as placeholders and move real code.
    #[test]
    fn article_to_markdown_ignores_marker_characters_in_the_article() {
        let page = "<p>intro \u{FDD0}0\u{FDD1} text</p><pre>CODE = 1</pre><p>tail</p>";
        let mut article = Article {
            source: ArticleSource::Generic,
            title: String::from("T"),
            content_html: String::new(),
            excerpt: String::new(),
            text_content: String::new(),
        };
        article.content_html.push_str(page);
        let markdown = article_to_markdown(&article);
        assert!(
            markdown.contains("intro \u{FFFD}0\u{FFFD} text"),
            "{markdown:?}"
        );
        assert_eq!(markdown.matches("CODE = 1").count(), 1, "{markdown:?}");
    }

    /// MIK-11333 review: the language marker written in front of a code
    /// block's text passes through the readability crate's parse and clean-up.
    #[test]
    fn a_code_language_survives_the_readability_crate() {
        let words = "word ".repeat(60);
        let html = format!(
            "<html><body><article><h2>Heading</h2><p>{words}</p><pre><code class=\"language-rust\">fn a() {{\n    1\n}}\n</code></pre><p>{words}</p></article></body></html>"
        );
        let article = extract_article_marked(&html, "https://example.org/a").expect("article");
        assert!(
            article
                .content_html
                .contains("\u{FDD0}rust\u{FDD2}fn a() {\n    1\n}\n"),
            "{}",
            article.content_html
        );
    }

    /// MIK-11333 review: an article that holds a code block never takes the
    /// plain-text fallback, which would flatten the block's lines.
    #[test]
    fn an_article_with_code_keeps_its_fenced_block_in_the_markdown() {
        let long_text = "word ".repeat(80);
        let article = Article {
            title: "T".into(),
            content_html: format!(
                "<p>{long_text}</p><pre><code class=\"language-rust\">fn a() {{\n    1\n}}\n</code></pre><p>{long_text}</p>"
            ),
            excerpt: String::new(),
            text_content: String::new(),
            source: ArticleSource::Generic,
        };
        let markdown = article_to_markdown(&article);
        assert!(
            markdown.contains("```rust\nfn a() {\n    1\n}\n```"),
            "{markdown}"
        );
    }

    /// MIK-11406: blank lines inside a code block are code, not separators.
    /// The article rebuild drops empty lines and joins the rest with a blank
    /// line; the fence interior must come out byte for byte.
    #[test]
    fn an_article_code_block_keeps_its_blank_lines_byte_for_byte() {
        let long_text = "word ".repeat(80);
        let article = Article {
            title: "T".into(),
            content_html: format!(
                "<p>{long_text}</p><pre><code class=\"language-rust\">fn a() {{\n\n    1\n\n\n}}\n</code></pre><p>{long_text}</p>"
            ),
            excerpt: String::new(),
            text_content: String::new(),
            source: ArticleSource::Generic,
        };
        let markdown = article_to_markdown(&article);
        assert!(
            markdown.contains("```rust\nfn a() {\n\n    1\n\n\n}\n```"),
            "{markdown}"
        );
    }

    /// MIK-9752 review: indentation between elements is not text, so it
    /// cannot force the plain-text fallback that drops headings and links.
    #[test]
    fn indentation_does_not_force_the_plain_text_fallback() {
        let indent = format!("\n{}", " ".repeat(200));
        let article = Article {
            title: "T".into(),
            content_html: format!(
                "<article>{indent}<h2>Section Heading</h2>{indent}<p>Read <a href=\"https://example.com/x\">the source</a>.</p>{indent}</article>"
            ),
            excerpt: String::new(),
            text_content: String::new(),
            source: ArticleSource::Generic,
        };

        let markdown = article_to_markdown(&article);

        assert!(markdown.contains("Section Heading"), "{markdown}");
        assert!(
            markdown.contains("[the source](https://example.com/x)"),
            "{markdown}"
        );
    }

    /// MIK-9752: the plain-text fallback compares and uses visible text only,
    /// so a JSON-LD script inside the article never reaches the reader.
    #[test]
    fn article_to_markdown_never_falls_back_to_script_text() {
        let json = format!(
            r#"{{"@context":"https://schema.org","@type":"NewsArticle","description":"{}"}}"#,
            "padding ".repeat(60)
        );
        let article = Article {
            title: "T".into(),
            content_html: format!(
                r#"<article><p>Short visible body.</p><script type="application/ld+json">{json}</script></article>"#
            ),
            excerpt: String::new(),
            text_content: format!("Short visible body. {json}"),
            source: ArticleSource::Generic,
        };

        let markdown = article_to_markdown(&article);

        assert!(markdown.contains("Short visible body."), "{markdown}");
        assert!(!markdown.contains("@context"), "{markdown}");
    }

    /// MIK-11607: Sphinx documentation marks its main part with `role="main"`
    /// on a `<div>`; every section of it stays, not only the longest one.
    #[test]
    fn a_role_main_page_keeps_every_section() {
        let class_doc = "<p>If the option is set, then the encoder checks lists, dicts, and \
            objects for circular references, and raises an error when it finds one.</p>"
            .repeat(12);
        let html = format!(
            r#"<html><head><title>json</title></head><body>
            <div class="related" role="navigation"><ul><li>Previous topic index</li></ul></div>
            <div class="document"><div class="documentwrapper"><div class="bodywrapper">
            <div class="body" role="main"><section id="module-json"><h1>json</h1>
              <div class="highlight"><pre>&gt;&gt;&gt; import json</pre></div>
              <section id="basic-usage"><h2>Basic Usage</h2>
                <dl><dt>json.dumps(obj)</dt><dd><p>Serialize obj to text.</p></dd></dl></section>
              <section id="encoders"><h2>Encoders</h2><dl><dt>json.JSONEncoder</dt>
                <dd>{class_doc}</dd></dl></section>
              <section id="cli"><h2>Command line</h2><p>Run python -m json here.</p></section>
            </section></div></div></div>
            <div class="sphinxsidebar" role="navigation"><p>Report a bug</p></div></div>
            </body></html>"#
        );
        let text = extract_article(&html, "https://docs.example.org/json.html")
            .unwrap()
            .text_content;
        for kept in [
            "import json",
            "json.dumps(obj)",
            "circular references",
            "python -m json",
        ] {
            assert!(text.contains(kept), "{kept} is missing from: {text}");
        }
        for left_out in ["Previous topic", "Report a bug"] {
            assert!(!text.contains(left_out), "{left_out} is in: {text}");
        }
    }

    /// MIK-11607: a real `<main>` wins over a wrapper marked `role="main"`, and
    /// the mark on the whole page selects nothing.
    #[test]
    fn role_main_is_only_a_fallback_and_never_the_whole_page() {
        let story = "The story itself is long enough to be read as an article. ".repeat(4);
        let wrapped = Html::parse_document(&format!(
            r#"<body><div role="main"><div>Sidebar</div><main><p>{story}</p></main></div></body>"#
        ));
        let text = try_semantic_extraction(&wrapped).unwrap().text_content;
        assert!(text.contains("The story itself"), "{text}");
        assert!(!text.contains("Sidebar"), "{text}");

        let whole_page =
            Html::parse_document(&format!(r#"<body role="main"><p>{story}</p></body>"#));
        assert!(try_semantic_extraction(&whole_page).is_none());
    }

    #[test]
    fn extracts_article_with_semantic_html() {
        let html = r"
            <html>
            <head><title>Test Article</title></head>
            <body>
                <header><nav>Site Navigation</nav></header>
                <main>
                    <article>
                        <h1>Article Title</h1>
                        <p>This is the main article content with enough text to be recognized as an article body.</p>
                        <p>It has multiple paragraphs to ensure proper extraction.</p>
                    </article>
                </main>
                <footer>© 2025 Copyright</footer>
            </body>
            </html>
        ";

        let article = extract_article(html, "https://example.com/article").unwrap();

        // The title may come from <title> or <h1> depending on extraction method
        // Both are acceptable for readability
        assert!(
            article.title == "Article Title" || article.title == "Test Article",
            "Expected 'Article Title' or 'Test Article', got '{}'",
            article.title
        );
        assert!(article.text_content.contains("main article content"));
        assert!(!article.text_content.contains("Site Navigation"));
        assert!(!article.text_content.contains("Copyright"));
        assert_eq!(article.source, ArticleSource::Generic);
    }

    #[test]
    fn extracts_from_main_element() {
        let html = r"
            <html>
            <head><title>Page Title</title></head>
            <body>
                <header>Header Content</header>
                <main>
                    <h1>Main Content Title</h1>
                    <p>This is the main content area with substantial text to pass the length threshold.</p>
                    <p>Multiple paragraphs ensure proper detection.</p>
                </main>
                <aside>Sidebar</aside>
            </body>
            </html>
        ";

        let article = extract_article(html, "https://example.com/page").unwrap();
        // Title may come from various sources - just verify content extraction works
        assert_ne!(article.title, "");
        assert!(article.text_content.contains("main content area"));
        assert!(!article.text_content.contains("Sidebar"));
    }

    #[test]
    fn filters_unlikely_candidates() {
        let html = r#"
            <html>
            <body>
                <div class="navigation">Nav Links</div>
                <div class="sidebar">Sidebar Content</div>
                <div class="content">
                    <h1>Real Article</h1>
                    <p>This is the actual article content with enough text to be recognized as the main content.</p>
                    <p>It should be extracted while filtering out navigation and sidebar.</p>
                </div>
                <div class="footer">Footer</div>
            </body>
            </html>
        "#;

        let article = extract_article(html, "https://example.com/article").unwrap();
        assert!(article.text_content.contains("actual article content"));
        assert!(!article.text_content.contains("Nav Links"));
        assert!(!article.text_content.contains("Sidebar"));
    }

    #[test]
    fn returns_none_for_non_article_pages() {
        let html = r"
            <html>
            <body>
                <div>Short</div>
                <div>Text</div>
            </body>
            </html>
        ";

        // Should return None for pages without substantial content
        let result = extract_article(html, "https://example.com/");
        assert!(result.is_none());
    }

    #[test]
    fn extracts_title_from_h1() {
        let html = r"
            <html>
            <head><title>Page Title in Head</title></head>
            <body>
                <article>
                    <h1>Article Heading</h1>
                    <p>This is article content with sufficient length to pass extraction thresholds.</p>
                    <p>Multiple paragraphs ensure proper handling.</p>
                </article>
            </body>
            </html>
        ";

        let article = extract_article(html, "https://example.com/article").unwrap();
        // Readability may prefer <title> over <h1> - both are valid
        assert!(
            article.title == "Article Heading" || article.title == "Page Title in Head",
            "Expected 'Article Heading' or 'Page Title in Head', got '{}'",
            article.title
        );
    }

    #[test]
    fn extracts_title_from_title_tag_fallback() {
        let html = r"
            <html>
            <head><title>Page Title</title></head>
            <body>
                <article>
                    <p>Article content without an h1 but with enough text to be extracted as content.</p>
                    <p>Multiple paragraphs present for proper extraction.</p>
                </article>
            </body>
            </html>
        ";

        let article = extract_article(html, "https://example.com/article").unwrap();
        assert_eq!(article.title, "Page Title");
    }

    #[test]
    fn creates_excerpt() {
        let html = r"
            <html>
            <body>
                <article>
                    <p>This is a long article with substantial content that should be extracted. The excerpt should be created from the beginning of this text.</p>
                    <p>More content follows in subsequent paragraphs to ensure proper extraction.</p>
                </article>
            </body>
            </html>
        ";

        let article = extract_article(html, "https://example.com/article").unwrap();
        assert_ne!(article.excerpt, "");
        assert!(article.excerpt.len() <= 200);
        assert!(article.excerpt.starts_with("This is a long article"));
    }

    #[test]
    fn strips_html_tags() {
        let html = "<p>Hello <strong>world</strong> with <a href='#'>links</a></p>";
        let text = strip_html_tags(html);
        assert_eq!(text, "Hello world with links");
        assert!(!text.contains('<'));
        assert!(!text.contains('>'));
    }

    #[test]
    fn plain_text_fallback_keeps_budgetable_block_boundaries() {
        let text = (0..260)
            .map(|idx| format!("word{idx}"))
            .collect::<Vec<_>>()
            .join(" ");

        let markdown = plain_text_to_markdown_blocks(&text);

        assert!(markdown.contains("\n\n"));
        assert!(
            markdown
                .split("\n\n")
                .all(|paragraph| paragraph.len() <= 1_000)
        );
    }

    #[test]
    fn extracts_full_ghost_blog_with_ordered_list() {
        // Ghost CMS produces <article> with <ol><li> content.
        // A converter can truncate ordered list items, so the scraper path
        // (which uses element.text()) must capture the full text.
        let html = r#"
            <html>
            <head><title>Porting Software</title></head>
            <body>
                <header><nav>Site Nav</nav></header>
                <main class="site-main">
                    <article class="gh-article post tag-ai">
                        <header class="gh-article-header">
                            <h1 class="gh-article-title">porting software has been trivial</h1>
                        </header>
                        <div class="gh-content gh-canvas">
                            <p>This one is short and sweet. if you want to port a codebase from one language to another here's the approach:</p>
                            <ol>
                                <li>Run a ralph loop which compresses all tests into specs which looks similar to study every file in tests using separate subagents and document in specs and link the implementation as citations in the specification</li>
                                <li>Then do a separate Ralph loop for all product functionality ensuring there are citations to the specification. Study every file in src using separate subagents per file and link the implementation as citations in the specification</li>
                                <li>Once you have that within the same repo run a Ralph loop to create a TODO file and then execute a classic ralph doing just one thing and the most important thing per loop. Remind the agent that it can study the specifications and follow the citations to reference source code.</li>
                                <li>For best outcomes you wanna configure your target language to have strict compilation</li>
                            </ol>
                            <p>The key theory here is usage of citations in the specifications which tease the file_read tool to study the original implementation during stage 3. Reducing stage 1 and stage 2 to specs is the precursor which transforms a code base into high level PRDs without coupling the implementation from the source language.</p>
                        </div>
                    </article>
                </main>
                <section class="newsletter-signup"><p>Subscribe</p></section>
                <footer>Copyright</footer>
            </body>
            </html>
        "#;

        let article = extract_article(html, "https://ghuntley.com/porting/").unwrap();

        // Must contain the conclusion paragraph (the part a truncating converter loses)
        assert!(
            article
                .text_content
                .contains("high level PRDs without coupling"),
            "Missing conclusion paragraph. text_content ({} chars): {}",
            article.text_content.len(),
            &article.text_content[..article.text_content.len().min(500)]
        );
        // Must contain list items
        assert!(
            article.text_content.contains("Ralph loop"),
            "Missing list content"
        );
        // Should be substantial (the full article is ~1200+ chars)
        assert!(
            article.text_content.len() > 800,
            "Text too short: {} chars",
            article.text_content.len()
        );
    }

    #[test]
    fn extracts_substack_body_without_post_chrome() {
        let body_1 = "This is the first substantial article paragraph about infrastructure, institutions, and why practical constraints still matter for technological change.";
        let body_2 = "This second article paragraph continues the argument with enough detail to dominate the extraction and leave interface labels below the body ratio budget.";
        let footnote = "This footnote is part of the authored article and should remain available to downstream summarizers.";
        let html = format!(
            r#"
            <html>
            <head>
                <meta property="og:title" content="Open Graph Fallback Title">
                <title>Publisher Homepage</title>
            </head>
            <body>
                <header>
                    <h1>Publication Name</h1>
                    <nav>Home Archive About</nav>
                    <button>Subscribe</button>
                </header>
                <article class="typography newsletter-post post">
                    <div class="post-header">
                        <h1 class="post-title published">Actual Substack Post Title</h1>
                        <h3 class="subtitle">A useful subtitle for the post</h3>
                        <div class="post-ufi">451 90 Share</div>
                        <div class="byline-wrapper">Author avatar and profile chrome</div>
                    </div>
                    <div class="available-content">
                        <div dir="auto" class="body markup">
                            <div class="captioned-image-container">
                                <figure>
                                    <a class="image-link" href="https://cdn.example.com/huge-image.png">
                                        <picture>
                                            <source srcset="very-large-srcset-payload 1x, very-large-srcset-payload 2x">
                                            <img src="https://cdn.example.com/huge-image.png" data-attrs="huge image metadata">
                                        </picture>
                                    </a>
                                    <figcaption>Figure caption text stays if present.</figcaption>
                                </figure>
                            </div>
                            <p>{body_1}</p>
                            <p>{body_2}</p>
                            <div class="subscription-widget-wrap-editor">
                                <p>Subscribe now for more posts.</p>
                                <form><input value="reader@example.com"><button>Subscribe</button></form>
                            </div>
                            <div class="footnote">
                                <a id="footnote-1">1</a>
                                <div class="footnote-content"><p>{footnote}</p></div>
                            </div>
                        </div>
                    </div>
                </article>
                <section class="comments">A long comment thread should not be selected.</section>
            </body>
            </html>
        "#
        );

        let article = extract_article(
            &html,
            "https://writer.substack.com/p/actual-substack-post-title",
        )
        .unwrap();

        assert_eq!(article.title, "Actual Substack Post Title");
        assert_eq!(article.source, ArticleSource::Substack);
        assert!(article.text_content.contains(body_1));
        assert!(article.text_content.contains(body_2));
        assert!(article.text_content.contains(footnote));
        assert!(!article.text_content.contains("Publication Name"));
        assert!(!article.text_content.contains("451"));
        assert!(!article.text_content.contains("Subscribe now"));
        assert!(!article.content_html.contains("srcset"));
        assert!(!article.content_html.contains("huge image metadata"));

        let authored_chars = body_1.len() + body_2.len() + footnote.len();
        #[allow(clippy::cast_precision_loss)]
        let authored_ratio = authored_chars as f64 / article.text_content.len() as f64;
        assert!(
            authored_ratio >= 0.80,
            "authored body ratio too low: {authored_ratio:.2}; text: {}",
            article.text_content
        );
    }

    #[test]
    fn test_is_unlikely_candidate_detects_boilerplate() {
        let html = r#"<div class="navigation">Nav</div>"#;
        let doc = Html::parse_fragment(html);
        let element = doc.select(&DIV_SELECTOR).next().unwrap();
        assert!(is_unlikely_candidate(&element));

        let html = r#"<div class="sidebar">Side</div>"#;
        let doc = Html::parse_fragment(html);
        let element = doc.select(&DIV_SELECTOR).next().unwrap();
        assert!(is_unlikely_candidate(&element));

        let html = r#"<div class="content">Content</div>"#;
        let doc = Html::parse_fragment(html);
        let element = doc.select(&DIV_SELECTOR).next().unwrap();
        assert!(!is_unlikely_candidate(&element));
    }

    #[test]
    fn extracts_wordpress_entry_content_instead_of_hero_srcset() {
        const NEEDLE: &str = "Before loading a model, first ask where a compatible copy of its weights already lives";
        let srcset = "https://cdn.example/hero-1024.jpg 1024w, https://cdn.example/hero-2048.jpg 2048w, https://cdn.example/hero-4096.jpg 4096w";
        let html = format!(
            r#"
            <html>
              <body>
                <main class="main-content col-lg-9">
                  <img class="wp-post-image" srcset="{srcset}" alt="">
                  <figure><img srcset="{srcset}" alt="hero"></figure>
                  <h1>ModelExpress: Distributing Model Artifacts at the Speed of Light</h1>
                  <div class="entry-content">
                    <p class="wp-block-paragraph">Every byte moved has a cost. As model checkpoints grow to hundreds of gigabytes, that cost adds up quickly.</p>
                    <p class="wp-block-paragraph">NVIDIA ModelExpress (MX) is built around a simple idea: {NEEDLE}. Rather than treating every replica as an independent cold start, MX chooses the fastest available source and transfer path.</p>
                    <p class="wp-block-paragraph">When a serving peer already holds compatible weights in GPU, MX transfers them directly from GPU to GPU over P2P RDMA.</p>
                  </div>
                  <div class="entry-content-comments"><p>A long comment should not be selected as the article.</p></div>
                </main>
              </body>
            </html>
            "#
        );

        let article =
            extract_article(&html, "https://developer.nvidia.com/blog/modelexpress/").unwrap();
        assert_eq!(article.source, ArticleSource::WordPress);
        assert!(
            article.text_content.contains(NEEDLE),
            "missing authored sentence; text: {}",
            article.text_content
        );
        assert!(!article.content_html.contains("srcset"));
        assert!(
            !article
                .text_content
                .contains("A long comment should not be selected")
        );
        let markdown = article_to_markdown(&article);
        assert!(
            markdown.contains(NEEDLE),
            "markdown lost the article: {markdown}"
        );
    }
}
