// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11552 AC1: a page whose article list exists only in `__NEXT_DATA__`
//! (empty skeleton `<article>` tags in the HTML) gets that list appended to the
//! page's own text as `- [title](address)` lines.

use nab::content::html::html_to_markdown_with_url;

const PAGE: &str = "https://zenn.example.test/";

/// A front page shaped like Zenn's: navigation text, empty article skeletons,
/// and the articles' titles only in the page data. `items` is the JSON array.
fn front_page(visible: &str, items: &str) -> String {
    format!(
        r#"<html><head><title>Home</title></head><body>
<nav>Trending Timeline Topics Books</nav><main><p>{visible}</p>
<article class="skeleton"></article><article class="skeleton"></article>
</main>
<script id="__NEXT_DATA__" type="application/json">{{"props":{{"pageProps":{{"newArticles":{items}}}}}}}</script>
</body></html>"#
    )
}

fn items(count: usize) -> String {
    let rows: Vec<String> = (1..=count)
        .map(|n| format!(r#"{{"title":"Title {n}","path":"/user/articles/a{n}"}}"#))
        .collect();
    format!("[{}]", rows.join(","))
}

fn link_lines(markdown: &str) -> Vec<&str> {
    markdown
        .lines()
        .filter(|l| l.starts_with("- [Title"))
        .collect()
}

#[test]
fn titles_only_in_page_data_are_listed_after_the_page_text() {
    let md = html_to_markdown_with_url(&front_page("Welcome", &items(12)), Some(PAGE));
    for n in 1..=12 {
        let line = format!("- [Title {n}](https://zenn.example.test/user/articles/a{n})");
        assert!(md.contains(&line), "missing {line}: {md}");
    }
    let text = md.find("Trending").expect("page text kept");
    let list = md.find("- [Title 1](").expect("list added");
    assert!(text < list, "the list must follow the page text: {md}");
}

#[test]
fn titles_the_page_already_shows_are_not_listed_again() {
    let visible: Vec<String> = (1..=12).map(|n| format!("Title {n}")).collect();
    let md = html_to_markdown_with_url(&front_page(&visible.join(" / "), &items(12)), Some(PAGE));
    assert!(link_lines(&md).is_empty(), "{md}");
}

#[test]
fn fewer_than_five_unseen_items_or_foreign_addresses_list_nothing() {
    let four = html_to_markdown_with_url(&front_page("Welcome", &items(4)), Some(PAGE));
    assert!(link_lines(&four).is_empty(), "{four}");
    let bad = [
        "//evil.test/x",
        "https://evil.test/x",
        "x/y",
        "/\\evil.test/x",
        "",
    ];
    let valid: Vec<String> = (1..=5)
        .map(|n| format!(r#"{{"title":"Title {n}","path":"/ok/{n}"}}"#))
        .collect();
    let rejected: Vec<String> = bad
        .iter()
        .enumerate()
        .map(|(k, p)| {
            format!(
                r#"{{"title":"Title bad {k}","path":{}}}"#,
                serde_json::json!(p)
            )
        })
        .collect();
    let rows = [valid, rejected].concat();
    let page = front_page("Welcome", &format!("[{}]", rows.join(",")));
    let md = html_to_markdown_with_url(&page, Some(PAGE));
    assert!(
        !md.contains("evil.test") && !md.contains("Title bad"),
        "{md}"
    );
    assert_eq!(link_lines(&md).len(), 5, "{md}");
}

#[test]
fn labels_are_escaped_and_addresses_are_not_repeated() {
    let nasty = "A [b] *c*\nd\u{202e}e";
    let mut rows: Vec<String> = (1..=5)
        .map(|n| format!(r#"{{"title":"Title {n}","path":"/p/{n}"}}"#))
        .collect();
    rows.push(format!(
        r#"{{"title":{},"path":"/p/nasty"}}"#,
        serde_json::json!(nasty)
    ));
    rows.push(r#"{"title":"Title 1 again","path":"/p/1"}"#.to_string());
    let md = html_to_markdown_with_url(
        &front_page("Welcome", &format!("[{}]", rows.join(","))),
        Some(PAGE),
    );
    assert!(
        md.contains(r"- [A \[b\] \*c\* de](https://zenn.example.test/p/nasty)"),
        "{md}"
    );
    assert_eq!(
        md.matches("https://zenn.example.test/p/1)").count(),
        1,
        "{md}"
    );
}

#[test]
fn the_page_address_is_required_and_its_credentials_never_reach_a_link() {
    let page = front_page("Welcome", &items(6));
    let none = html_to_markdown_with_url(&page, None);
    assert!(link_lines(&none).is_empty(), "{none}");
    let md = html_to_markdown_with_url(&page, Some("https://user:secret@zenn.example.test/"));
    assert!(!md.contains("secret") && !md.contains("user:"), "{md}");
}

#[test]
fn at_most_one_hundred_items_are_listed() {
    let md = html_to_markdown_with_url(&front_page("Welcome", &items(150)), Some(PAGE));
    assert_eq!(link_lines(&md).len(), 100, "{}", link_lines(&md).len());
}

/// One budget for the whole page: after 1,000 inspected `{title, path}` items
/// the walk stops, whatever the arrays' lengths. The first list is still kept.
#[test]
fn the_walk_stops_after_one_thousand_inspected_items() {
    let rejected = |count: usize| -> String {
        let rows: Vec<String> = (0..count)
            .map(|n| format!(r#"{{"title":"Filler {n}","path":"x"}}"#))
            .collect();
        format!("[{}]", rows.join(","))
    };
    let late = items(6)
        .replace("Title", "Late")
        .replace("/user/articles", "/late");
    let nested = format!("[{},{},{},{late}]", items(6), rejected(600), rejected(600));
    let md = html_to_markdown_with_url(&front_page("Welcome", &nested), Some(PAGE));
    assert_eq!(link_lines(&md).len(), 6, "{md}");
    assert!(!md.contains("Late "), "{md}");
}
