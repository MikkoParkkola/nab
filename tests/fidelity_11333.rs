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
        md.contains("static S: i32 = 25;\nconst C: &i32 = &S;"),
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
    assert!(md.contains("One\n=========="), "{md}");
    assert!(md.contains("Two\n----------"), "{md}");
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
    // The page text carries the private-use characters the converter uses
    // internally, in a shape that cannot be decoded. The whole pipeline then
    // converts again with the stock handling and no code is dropped.
    let html = "<html><body><article><p>Intro paragraph that is long enough to count as article text for the extractor, stray \u{E000}x\u{E002}zz\u{E001} marks.</p>\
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
