// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Extraction fidelity (MIK-11333): code blocks keep their text exactly,
//! headings and bold keep their spacing, the page title is present.
//!
//! The two real pages go through the full pipeline (readability included);
//! the small cases pin the converter's own behaviour.

use nab::content::html::{html_to_markdown, html_to_markdown_with_url};

const PYTHON_PAGE: &str = include_str!("fixtures/real-python-controlflow.html");
const RUST_POST: &str = include_str!("fixtures/real-rust-1-83-0-post.html");

fn lines_equal(md: &str, wanted: &str) -> usize {
    md.lines().filter(|l| l.trim() == wanted).count()
}

/// How many headings with this text the markdown has, in either form: an
/// `#` line, or the text line over a setext `====` or `----` underline.
fn headings_with(md: &str, text: &str) -> usize {
    let lines: Vec<&str> = md.lines().map(str::trim).collect();
    lines
        .iter()
        .enumerate()
        .filter(|(i, line)| {
            let atx = line.trim_start_matches('#').trim() == text && line.starts_with('#');
            let setext = **line == text
                && lines.get(i + 1).is_some_and(|next| {
                    next.len() >= 3 && next.chars().all(|c| c == '=' || c == '-')
                });
            atx || setext
        })
        .count()
}

#[test]
fn python_page_keeps_code_spacing_and_title() {
    let md = html_to_markdown_with_url(
        PYTHON_PAGE,
        Some("https://docs.python.org/3/tutorial/controlflow.html"),
    );
    assert!(
        md.contains(
            ">>> if x < 0:\n...     x = 0\n...     print('Negative changed to zero')\n... elif x == 0:"
        ),
        "code block collapsed:\n{md}"
    );
    assert!(!md.contains("ifx<0"), "collapsed code left in the output");
    // The whole fenced block, line for line.
    let block = ">>> x = int(input(\"Please enter an integer: \"))\n\
        Please enter an integer: 42\n\
        >>> if x < 0:\n\
        ...     x = 0\n\
        ...     print('Negative changed to zero')\n\
        ... elif x == 0:\n\
        ...     print('Zero')\n\
        ... elif x == 1:\n\
        ...     print('Single')\n\
        ... else:\n\
        ...     print('More')\n\
        ...\n\
        More\n```";
    assert!(md.contains(block), "code block differs:\n{md}");
    assert!(
        md.lines().any(|l| l
            .trim_start_matches('#')
            .trim()
            .ends_with("More Control Flow Tools")),
        "chapter title missing"
    );
}

#[test]
fn rust_post_keeps_code_lines_headings_bold_and_title() {
    let md = html_to_markdown_with_url(
        RUST_POST,
        Some("https://blog.rust-lang.org/2024/11/28/Rust-1.83.0/"),
    );
    assert!(
        md.contains("static S: i32 = 25;\nconst C: &i32 = &S;\n```"),
        "code lines joined:\n{md}"
    );
    assert_eq!(lines_equal(&md, "### New const capabilities"), 1, "{md}");
    assert!(!md.contains("###New") && !md.contains("capabilities ###"));
    assert!(md.contains("**References to statics.** So far"), "{md}");
    assert_eq!(
        lines_equal(&md, "# Announcing Rust 1.83.0"),
        1,
        "title: {md}"
    );
}

#[test]
fn code_block_keeps_blank_lines_indentation_and_entities() {
    let html = "<html><body><article><p>Intro paragraph that is long enough to count as article text for the extractor.</p>\
        <pre><code class=\"language-python\">def f(x):\n\n    if x &lt; 0:\n        return &quot;neg&quot;\n    return x\n</code></pre>\
        <p>Closing paragraph that is also long enough to count as article text for the extractor.</p></article></body></html>";
    for md in [
        html_to_markdown(html),
        html_to_markdown_with_url(html, Some("https://example.org/a")),
    ] {
        assert!(
            md.contains(
                "```python\ndef f(x):\n\n    if x < 0:\n        return \"neg\"\n    return x\n```"
            ),
            "{md}"
        );
    }
}

#[test]
fn a_fence_line_inside_a_sample_does_not_close_the_block() {
    let html = "<html><body><pre><code>before\n```\nafter\n</code></pre><p>tail</p></body></html>";
    let md = html_to_markdown(html);
    assert!(md.contains("````\nbefore\n```\nafter\n````"), "{md}");
    assert!(md.contains("tail"));
}

#[test]
fn heading_levels_keep_their_form() {
    let html = "<html><body><h1>One</h1><h2>Two</h2><h3 id=\"x\"><a class=\"anchor\" href=\"#x\"></a>\nThree <code>c</code>\n and more</h3><h4>Four</h4><p>text</p></body></html>";
    let md = html_to_markdown(html);
    assert_eq!(lines_equal(&md, "# One"), 1, "{md}");
    assert_eq!(lines_equal(&md, "## Two"), 1, "{md}");
    assert_eq!(lines_equal(&md, "### Three `c` and more"), 1, "{md}");
    assert_eq!(lines_equal(&md, "#### Four"), 1, "{md}");
}

#[test]
fn bold_and_italic_keep_the_space_that_followed_them() {
    let html = "<html><body><p><strong>Bold.</strong>\nNext <em>it</em>\nword <b>kept</b>, tight</p></body></html>";
    let md = html_to_markdown(html);
    assert!(
        md.contains("**Bold.** Next *it* word **kept**, tight"),
        "{md}"
    );
}

#[test]
fn a_title_the_page_already_shows_is_not_repeated() {
    let html = "<html><head><title>My Post | Site</title></head><body><article><h1>My Post</h1>\
        <p>Body paragraph long enough to be the article text for the extractor, with plenty of words.</p></article></body></html>";
    let md = html_to_markdown_with_url(html, Some("https://example.org/p"));
    let count = md
        .lines()
        .filter(|l| l.trim_start_matches('#').trim() == "My Post")
        .count();
    assert_eq!(count, 1, "{md}");
}

#[test]
fn pre_in_a_table_cell_keeps_its_text_as_a_fenced_block() {
    // A table holding a pre is a layout table: nab flattens it to text, and
    // the code stays a fenced block with its exact lines.
    let html = "<html><body><table><tr><th>a</th><th>b</th></tr><tr><td><pre>x = 1\ny = 2</pre></td><td>z</td></tr></table></body></html>";
    let md = html_to_markdown(html);
    assert!(md.contains("```\nx = 1\ny = 2\n```"), "{md}");
    assert!(md.contains('z'), "{md}");
}

#[test]
fn a_page_that_breaks_the_code_placeholders_still_keeps_its_code() {
    // The page text carries the noncharacters the converter uses
    // internally, in a shape that cannot be decoded. The whole pipeline then
    // converts again with the stock handling and no code is dropped.
    let html = "<html><body><article><p>Intro paragraph that is long enough to count as article text for the extractor, stray \u{FDD0}x\u{FDD2}zz\u{FDD1} marks.</p>\
        <pre><code>let a = 1;\n    let b = 2;</code></pre>\
        <p>Closing paragraph that is also long enough to count as article text for the extractor.</p></article></body></html>";
    for md in [
        html_to_markdown(html),
        html_to_markdown_with_url(html, Some("https://example.org/a")),
    ] {
        assert!(md.contains("let a = 1;"), "code dropped: {md:?}");
        assert!(md.contains("let b = 2;"), "code dropped: {md:?}");
    }
}

// ---- round 1 review findings (#519) -------------------------------------

fn article_page(body: &str) -> String {
    format!(
        "<html><head><title>T</title></head><body><article>\
         <p>Intro paragraph that is long enough to count as article text for the extractor, with plenty of words.</p>\
         {body}\
         <p>Closing paragraph that is also long enough to count as article text for the extractor, with more words.</p>\
         </article></body></html>"
    )
}

/// Both entry points: the direct converter and the full article pipeline.
fn both(html: &str) -> [String; 2] {
    [
        html_to_markdown(html),
        html_to_markdown_with_url(html, Some("https://example.org/a")),
    ]
}

#[test]
fn a_language_label_that_is_a_filtered_word_does_not_delete_the_code() {
    let html = article_page("<pre><code class=\"language-cookie\">x = 1\ny = 2</code></pre>");
    for md in both(&html) {
        assert!(md.contains("x = 1\ny = 2"), "code dropped: {md:?}");
    }
}

#[test]
fn a_page_with_the_converters_private_characters_keeps_exact_code() {
    let html = article_page(
        "<p>stray \u{FDD0}0\u{FDD1} and \u{FDD0}x\u{FDD2}zz\u{FDD1} marks</p>\
         <pre><code>def f():\n\n    return 1\n</code></pre>",
    );
    for md in both(&html) {
        assert!(
            md.contains("```\ndef f():\n\n    return 1\n```"),
            "code changed: {md:?}"
        );
        assert!(md.contains("stray"), "text dropped: {md:?}");
    }
}

#[test]
fn a_literal_token_equal_to_a_valid_index_is_not_taken_for_a_code_block() {
    // The page text holds exactly what the converter writes for its first
    // code block. The text must stay text, the real block must appear once,
    // and the conversion must fall back rather than guess.
    let html = article_page(
        "<p>literal \u{FDD0}0\u{FDD1} token</p>\
         <pre><code>a = 1\n\n    b = 2\n</code></pre>",
    );
    for md in both(&html) {
        assert_eq!(md.matches("```").count(), 2, "one fenced block: {md:?}");
        assert!(md.contains("a = 1"), "code dropped: {md:?}");
        assert!(md.contains("literal"), "text dropped: {md:?}");
        assert!(md.contains("token"), "text dropped: {md:?}");
        assert!(md.contains("a = 1\n\n    b = 2"), "code not exact: {md:?}");
    }
}

#[test]
fn the_language_of_a_code_block_survives_the_article_path() {
    let html = article_page("<pre><code class=\"language-rust\">fn a() {}\n</code></pre>");
    for md in both(&html) {
        assert!(md.contains("```rust\nfn a() {}\n```"), "{md:?}");
    }
}

#[test]
fn icon_font_private_use_characters_are_left_alone() {
    let html = article_page("<p>icon \u{E900} here</p><pre><code>x = 1\n</code></pre>");
    for md in both(&html) {
        assert!(md.contains('\u{E900}'), "icon character lost: {md:?}");
        assert!(md.contains("x = 1"), "{md:?}");
    }
}

#[test]
fn every_code_fragment_of_a_pre_is_kept() {
    let html = article_page("<pre><code>first</code>\n<code>second</code></pre>");
    for md in both(&html) {
        assert!(
            md.contains("first\nsecond"),
            "a code fragment was dropped: {md:?}"
        );
    }
}

#[test]
fn trailing_line_breaks_and_whitespace_only_blocks_are_kept() {
    for md in both(&article_page("<pre>line1\n\n\n</pre>")) {
        assert!(md.contains("```\nline1\n\n\n```"), "{md:?}");
    }
    for md in both(&article_page("<pre>   \n</pre>")) {
        assert!(md.contains("```\n   \n```"), "{md:?}");
    }
}

#[test]
fn a_code_block_in_a_quote_stays_in_the_quote() {
    let html =
        "<html><body><blockquote><p>note</p><pre>a = 1\nb = 2</pre></blockquote></body></html>";
    let md = html_to_markdown(html);
    for line in md.lines().filter(|l| !l.trim().is_empty()) {
        assert!(line.starts_with('>'), "line left the quote: {line:?}\n{md}");
    }
    assert!(md.contains("> a = 1\n> b = 2"), "{md}");
}

#[test]
fn a_heading_keeps_inline_code_exactly() {
    // Link syntax and runs of spaces inside a code span in a heading are kept.
    let html =
        "<html><body><h3>Use <code>[](x)</code> and <code>a   b</code> here</h3></body></html>";
    let md = html_to_markdown(html);
    assert_eq!(
        lines_equal(&md, "### Use `[](x)` and `a   b` here"),
        1,
        "{md}"
    );
}

#[test]
fn a_line_break_plus_indent_counts_as_one_space_next_to_emphasis() {
    let html = "<html><body><p>word\n    <em>it</em>\n\t next <strong>b</strong>\n   tail</p></body></html>";
    let md = html_to_markdown(html);
    assert!(md.contains("word *it* next **b** tail"), "{md}");
}

#[test]
fn the_article_title_beats_a_masthead_heading() {
    let html = "<html><head><title>Real Title | Site</title></head><body>\
        <header><h1>Site Name</h1></header>\
        <article><h1>Real Title</h1><p>Body paragraph long enough to be the article text for the extractor, with plenty of words in it.</p></article>\
        </body></html>";
    let md = html_to_markdown_with_url(html, Some("https://example.org/p"));
    assert_eq!(headings_with(&md, "Real Title"), 1, "{md}");
    assert_eq!(
        headings_with(&md, "Site Name"),
        0,
        "masthead became a heading: {md}"
    );
}

#[test]
fn a_title_split_over_inline_elements_has_no_added_spaces() {
    let html = "<html><body><article><h1>Re<span>al</span> Title</h1>\
        <p>Body paragraph long enough to be the article text for the extractor, with plenty of words in it.</p></article></body></html>";
    let md = html_to_markdown_with_url(html, Some("https://example.org/p"));
    assert_eq!(headings_with(&md, "Real Title"), 1, "{md}");
}

// ---- round 2 review findings (#519) -------------------------------------

#[test]
fn a_pre_with_a_line_numbers_class_keeps_its_code() {
    // The class sits on the pre itself; only gutters inside it are chrome.
    let html = article_page(
        "<pre class=\"line-numbers\"><code>x = 1\ny = 2</code><span class=\"linenos\">1 2</span></pre>",
    );
    for md in both(&html) {
        assert!(md.contains("```\nx = 1\ny = 2\n```"), "{md:?}");
        assert!(!md.contains("1 2"), "gutter text in the code: {md:?}");
    }
}

#[test]
fn a_numeric_character_reference_cannot_forge_a_code_token() {
    let html = article_page(
        "<p>refs &#xFDD0;0&#xFDD1; and &#64976;1&#64977; here</p><pre><code>a = 1\n\n    b = 2\n</code></pre>",
    );
    for md in both(&html) {
        assert_eq!(md.matches("```").count(), 2, "one fenced block: {md:?}");
        assert!(md.contains("```\na = 1\n\n    b = 2\n```"), "{md:?}");
        assert!(md.contains("refs") && md.contains("here"), "{md:?}");
    }
}

#[test]
fn leading_blank_lines_of_a_pre_survive_the_cleanup_passes() {
    // `<noscript>` makes the clean-up passes rebuild the document.
    let html = article_page(
        "<noscript>x</noscript><pre>\n\nfirst\nsecond</pre><p>after the block, enough words to count.</p>",
    );
    for md in both(&html) {
        assert!(md.contains("```\n\nfirst\nsecond\n```"), "{md:?}");
    }
}

#[test]
fn a_code_block_in_a_list_item_stays_in_the_item() {
    let html =
        "<html><body><ul><li>item<pre>a = 1\nb = 2</pre></li><li>next</li></ul></body></html>";
    let md = html_to_markdown(html);
    let fence: Vec<&str> = md
        .lines()
        .skip_while(|l| !l.trim_start().starts_with("```"))
        .take(4)
        .collect();
    assert_eq!(fence.len(), 4, "{md:?}");
    for line in fence {
        assert!(
            line.starts_with(' '),
            "line left the list item: {line:?}\n{md}"
        );
    }
}

#[test]
fn the_generic_article_title_comes_from_the_one_resolver() {
    let html = "<html><head><title>Real Title | Site</title></head><body>\
        <header><h1>Site Name</h1></header>\
        <article><h1>Real Title</h1><p>Body paragraph long enough to be the article text for the extractor, with plenty of words in it. More words follow so the extractor sees a real article here, and a few more for good measure.</p></article>\
        </body></html>";
    let article =
        nab::content::readability::extract_article(html, "https://example.org/p").expect("article");
    assert_eq!(article.title, "Real Title");
}

#[test]
fn the_public_article_carries_no_internal_markers() {
    let html = article_page("<pre><code class=\"language-rust\">fn a() {}\n</code></pre>");
    let article = nab::content::readability::extract_article(&html, "https://example.org/p")
        .expect("article");
    for (name, text) in [
        ("content_html", &article.content_html),
        ("text_content", &article.text_content),
        ("excerpt", &article.excerpt),
    ] {
        assert!(
            !text.contains(['\u{FDD0}', '\u{FDD1}', '\u{FDD2}']),
            "{name} holds a marker: {text:?}"
        );
    }
    assert!(article.content_html.contains("fn a() {}"));
}
