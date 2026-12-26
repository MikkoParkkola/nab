//! Finds the content of an ordinary web page: the article, the posts of a
//! thread, the entries of a list, without menus, adverts and footers.
//!
//! The library `rs-trafilatura` picks the content; nab's own converter writes
//! the Markdown. The page is untrusted and the library is not nab's code, so a
//! panic inside it counts as "nothing found". Callers run inside
//! [`super::depth::guarded`], which refuses pages nested too deep.

use std::panic::{AssertUnwindSafe, catch_unwind};

/// A pick with under one word for this many of the other reader's is a miss.
/// Measured on 1,497 labelled pages: any value from 8 to 15 scores the same.
const FEWEST_WORDS: usize = 12;
/// The same, when the pick lost every picture of the page.
const FEWEST_WORDS_WITHOUT_PICTURES: usize = 3;

/// What the library found.
pub(super) enum Content {
    /// The content's own HTML, with its links, pictures and formatting.
    Html(String),
    /// Text only, for example from the data a page carries for search engines.
    Text(String),
}

/// The page's content.
pub(super) fn content(html: &str, url: Option<&str>) -> Option<Content> {
    let options = rs_trafilatura::Options {
        url: url.map(str::to_owned),
        include_links: true,
        include_images: true,
        include_formatting: true,
        ..Default::default()
    };
    let found = catch_unwind(AssertUnwindSafe(|| {
        rs_trafilatura::extract_with_options(html, &options).ok()
    }))
    .ok()
    .flatten()?;
    let some = |text: &String| !text.trim().is_empty();
    (found.content_html.filter(some).map(Content::Html))
        .or_else(|| Some(found.content_text).filter(some).map(Content::Text))
}

/// Whether the text picked by [`content`] is enough to replace `other`,
/// the Markdown nab gets without it.
pub(super) fn is_enough(picked: &str, other: &str) -> bool {
    let words = |text: &str| text.split_whitespace().count();
    let pictures_lost = other.contains("![") && !picked.contains("![");
    let fewest = if pictures_lost {
        FEWEST_WORDS_WITHOUT_PICTURES
    } else {
        FEWEST_WORDS
    };
    let picked = words(picked);
    picked > 0 && picked * fewest >= words(other)
}

#[cfg(test)]
mod tests {
    use super::is_enough;
    use crate::content::html::html_to_markdown_with_url;

    const MENU: &str = r#"<nav><ul><li><a href="/a">Women</a></li><li><a href="/b">Men</a></li><li><a href="/c">Sale</a></li></ul></nav>"#;

    fn read(body: &str) -> String {
        let page = format!(
            "<!doctype html><html><head><title>Page</title></head><body>{body}</body></html>"
        );
        html_to_markdown_with_url(&page, Some("https://shop.test/page"))
    }

    #[test]
    fn a_thread_keeps_its_posts() {
        let posts = (1..=8)
            .map(|n| {
                format!(
                    r#"<div class="comment" id="comment-{n}"><span class="author">user{n}</span><div class="comment-body"><p>Reply number {n}: the pump stops because the float switch sticks, so clean it and test it again with a full bucket of water.</p></div></div>"#
                )
            })
            .collect::<Vec<_>>()
            .concat();
        let text = read(&format!(
            r#"{MENU}<main><h1>Pump stops after a minute</h1><div class="post"><p>My pump stops after a minute. What should I check first?</p></div><div id="comments" class="comments">{posts}</div></main><footer>About us</footer>"#
        ));
        for n in 1..=8 {
            assert!(
                text.contains(&format!("Reply number {n}:")),
                "post {n} is missing: {text}"
            );
        }
    }

    #[test]
    fn a_product_page_loses_the_clutter_around_it() {
        let others = (1..=12)
            .map(|n| {
                format!(r#"<li><a href="/p/{n}">Other kettle {n}</a> <span>€{n}9</span></li>"#)
            })
            .collect::<Vec<_>>()
            .concat();
        let text = read(&format!(
            r#"{MENU}<main><h1>Steel kettle</h1><div class="product-description"><p>A 1.7 litre kettle in brushed steel. It boils in four minutes and switches itself off when it runs dry.</p><p>The lid opens wide for cleaning, and the filter comes out without tools.</p></div></main><section class="related-products"><h2>You may also like</h2><ul>{others}</ul></section><footer>About us</footer>"#
        ));
        assert!(text.contains("boils in four minutes"), "{text}");
        assert!(text.contains("filter comes out"), "{text}");
        assert!(!text.contains("Other kettle"), "{text}");
    }

    #[test]
    fn text_meant_for_browsers_without_javascript_is_read() {
        let text = read(&format!(
            r#"{MENU}<div id="app"></div><noscript><article><h1>Opening hours</h1><p>The library is open from nine to five on weekdays, and from ten to two on Saturdays during the winter.</p><p>On public holidays the reading room stays closed, but books can be returned at the door.</p></article></noscript>"#
        ));
        assert!(text.contains("nine to five on weekdays"), "{text}");
    }

    #[test]
    fn the_article_beats_the_summary_in_the_page_data() {
        let page = |article: &str| {
            let summary = "A short summary of the test for people in a hurry. ".repeat(12);
            read(&format!(
                r#"<div id="__next">{MENU}{article}</div><script id="__NEXT_DATA__" type="application/json">{{"props":{{"pageProps":{{"post":{{"title":"Kettles","content":"{summary}"}}}}}}}}</script>"#
            ))
        };
        let steps = (1..=12)
            .map(|n| {
                format!("<p>In round {n} we boiled a litre of water in every kettle and wrote down how long it took and how loud it was.</p>")
            })
            .collect::<Vec<_>>()
            .concat();
        let text = page(&format!(
            "<article><h1>Kettles tested</h1>{steps}</article>"
        ));
        assert!(text.contains("In round 12 we boiled"), "{text}");

        let text = page("<p>Loading</p>");
        assert!(text.contains("people in a hurry"), "{text}");
    }

    #[test]
    fn an_article_told_only_to_search_engines_is_read() {
        let story = (1..=20)
            .map(|n| format!("Paragraph {n} tells how the old bridge was taken down and what came in its place. "))
            .collect::<Vec<_>>()
            .concat();
        let text = read(&format!(
            r#"{MENU}<script type="application/ld+json">{{"@context":"https://schema.org","@type":"NewsArticle","headline":"The bridge","articleBody":"{story}"}}</script><div id="root"></div>"#
        ));
        assert!(text.contains("Paragraph 20 tells"), "{text}");
    }

    #[test]
    fn code_keeps_its_lines_and_links_their_address() {
        let text = read(
            r#"<article><h1>Install</h1><p>Read the <a href="https://docs.test/guide">guide</a> before you start, because the order of the steps matters here.</p><pre><code>one
    two

three</code></pre><p>After that, restart the service and check that the lamp turns green within a minute.</p></article>"#,
        );
        assert!(text.contains("one\n    two\n\nthree"), "{text}");
        assert!(text.contains("[guide](https://docs.test/guide)"), "{text}");
    }

    #[test]
    fn a_pick_is_enough_unless_it_is_a_sliver_of_the_page() {
        let page = "word ".repeat(120);
        assert!(is_enough(&"word ".repeat(10), &page));
        assert!(!is_enough(&"word ".repeat(9), &page));
        assert!(!is_enough("", ""));

        let with_picture = format!("{page}![x](y)");
        assert!(!is_enough(&"word ".repeat(30), &with_picture));
        assert!(is_enough(&"word ".repeat(41), &with_picture));
    }
}
