//! Says so when a page keeps its text in its scripts.
//!
//! nab does not run a page's scripts, so a page that writes its text with
//! JavaScript comes back nearly empty. When the scripts plainly hold that text
//! as data, the reader is told that something is missing.

use std::collections::HashSet;
use std::sync::LazyLock;

/// Text shown above this is no empty page, whatever its scripts hold.
const ENOUGH_TEXT_CHARS: usize = 5_000;
/// Script text under this is a few interface messages.
const MIN_SCRIPT_TEXT_CHARS: usize = 500;
/// Script text must be this many times the text in the page itself. Measured
/// on 2026-12-25: script-built pages had 11 and 30 times, and the highest of
/// twenty ordinary pages 1.3 times.
const TIMES_THE_PAGE: usize = 3;
/// A shorter string is a label.
const MIN_SENTENCE_CHARS: usize = 40;

/// One line for a page whose inline scripts hold far more text than the page,
/// or `None`. `markdown` is what nab got out of it.
pub(super) fn notice(html: &str, markdown: &str) -> Option<String> {
    if markdown.chars().count() >= ENOUGH_TEXT_CHARS {
        return None;
    }
    let document = scraper::Html::parse_document(html);
    let page = super::html::body_blocks(&document);
    let page_chars: usize = page.iter().map(|block| block.chars().count()).sum();
    if page_chars >= ENOUGH_TEXT_CHARS {
        return None;
    }
    let missing = unshown_chars(
        &document,
        &letters(&format!("{} {markdown}", page.join(" "))),
    );

    (missing >= MIN_SCRIPT_TEXT_CHARS && missing >= TIMES_THE_PAGE * page_chars).then(|| {
        format!(
            "This page writes text with JavaScript, which nab did not run: about {missing} \
             characters in its scripts are not shown here. `nab fetch --render <url>` reads the \
             page in a browser."
        )
    })
}

/// Characters of the sentences in the page's inline scripts that `shown`, the
/// [`letters`] of what the reader gets, does not hold.
fn unshown_chars(document: &scraper::Html, shown: &str) -> usize {
    let script = scraper::Selector::parse("script:not([src])").expect("static script selector");
    let mut seen = HashSet::new();
    document
        .select(&script)
        // Written for search engines: no browser shows it either.
        .filter(|script| !super::html::is_jsonld_script(script))
        .flat_map(|script| sentences(&script.text().collect::<String>()))
        .filter(|sentence| {
            let key = letters(sentence);
            !shown.contains(&key) && seen.insert(key)
        })
        .map(|sentence| sentence.chars().count())
        .sum()
}

/// The quoted strings of a script that read like sentences.
fn sentences(script: &str) -> Vec<String> {
    static QUOTED: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r#""((?:[^"\\\n]|\\.)*)"|'((?:[^'\\\n]|\\.)*)'"#)
            .expect("static string pattern")
    });
    QUOTED
        .captures_iter(script)
        .filter_map(|found| {
            let double = found.get(1).map(|quoted| quoted.as_str().to_string());
            // JSON knows no single quotes: written the way it can read.
            let quoted = double.or_else(|| {
                let single = found.get(2)?.as_str();
                Some(single.replace("\\'", "'").replace('"', "\\\""))
            })?;
            if quoted.len() < MIN_SENTENCE_CHARS {
                return None;
            }
            // Resolves escapes such as \u201c.
            let text = serde_json::from_str(&format!("\"{quoted}\"")).unwrap_or(quoted);
            is_sentence(&text).then_some(text)
        })
        .collect()
}

/// Six words or more that end like a sentence, nearly all letters, and nothing
/// that belongs to code, markup or an address.
fn is_sentence(text: &str) -> bool {
    let chars = text.chars().count();
    let plain = text
        .chars()
        .filter(|c| c.is_alphabetic() || c.is_whitespace() || ".,'’“”\"-!?;".contains(*c))
        .count();
    chars >= MIN_SENTENCE_CHARS
        && text.split_whitespace().count() >= 6
        && text
            .trim_end_matches(|c: char| c.is_whitespace() || "'’”\")".contains(c))
            .ends_with(['.', '!', '?', '…'])
        && !text.contains(['<', '>', '{', '}', '='])
        && !text.contains("://")
        && plain * 10 >= chars * 9
}

/// Only the letters and digits, in lower case, so that quotes, spacing and
/// Markdown escapes do not hide that two texts are the same.
fn letters(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::ContentRouter;
    use super::{is_sentence, letters, sentences, unshown_chars};

    const QUOTES: [&str; 8] = [
        "The world as we have created it is a process of our thinking, and it changes with it.",
        "It is our choices that show what we truly are, far more than our abilities ever do.",
        "There are only two ways to live your life, and one of them is to see no miracles.",
        "The person who has not pleasure in a good novel must be intolerably stupid, she said.",
        "Imperfection is beauty, madness is genius, and it is better to be ridiculous than boring.",
        "Try not to become a person of success, but rather become a person of value to others.",
        "It is better to be hated for what you are than to be loved for what you are not.",
        "A day without sunshine is like, you know, night, and nobody has ever proved him wrong.",
    ];

    /// A page with `body` in it and the quotes as data in a script.
    fn page(body: &str) -> String {
        let data: Vec<String> = QUOTES
            .iter()
            .map(|quote| format!(r#"{{"author": "Someone", "text": "\u201c{quote}\u201d"}}"#))
            .collect();
        format!(
            "<!DOCTYPE html><html><head><title>Quotes</title></head><body><h1>Quotes</h1>\
             <a href=\"/login\">Login</a>{body}<script src=\"/jquery.js\"></script><script>\n\
             var data = [{}];\nfor (var i in data) {{ document.write(\"<p>\" + data[i].text); }}\
             </script></body></html>",
            data.join(",\n")
        )
    }

    fn note(html: &str) -> Option<String> {
        ContentRouter::new()
            .convert(html.as_bytes(), "text/html")
            .unwrap()
            .notices
            .into_iter()
            .find(|notice| notice.contains("JavaScript"))
    }

    #[test]
    fn a_page_that_keeps_its_text_in_a_script_says_so() {
        let note = note(&page("")).expect("a note");
        assert!(note.contains("--render"), "{note}");
        assert_eq!(note.lines().count(), 1, "{note}");
    }

    #[test]
    fn text_the_reader_already_gets_is_not_missing() {
        let document = scraper::Html::parse_document(&page(""));
        assert!(unshown_chars(&document, "") > 600);
        assert_eq!(unshown_chars(&document, &letters(&QUOTES.concat())), 0);
    }

    #[test]
    fn data_for_search_engines_is_not_missing_text() {
        let html = page("").replace("<script>", r#"<script type="application/LD+json">"#);
        assert_eq!(note(&html), None);
    }

    #[test]
    fn a_page_with_text_of_its_own_says_nothing() {
        let own = "<p>The museum is open every day from nine to five, except in January.</p>";
        // The scripts hold about twice this text, under the limit of three times.
        assert_eq!(note(&page(&own.repeat(5))), None);
        assert!(note(&page(own)).is_some());
    }

    #[test]
    fn code_is_not_a_sentence() {
        for code in [
            "https://example.com/one two three four five six seven.",
            "display: none; color: red; margin: 0 auto; padding: 0 10px 0 10px",
            "chunk-7f3a9 chunk-81bd2 chunk-55e01 chunk-90aa1 chunk-1c2d3 chunk-4",
            "flex items-center justify-between rounded-lg shadow-md text-gray",
            "Segoe UI, Helvetica Neue, Arial, Noto Sans, Liberation Sans, sans-serif",
            "Use <b>bold</b> words here to make the reader look at them twice.",
        ] {
            assert!(!is_sentence(code), "{code}");
        }
    }

    #[test]
    fn both_kinds_of_quotes_are_read() {
        let script = r#"a = 'It\'s said that "nobody" reads the small print these days.';
            b = "It\u2019s said that everybody reads the large print these days.";"#;
        assert_eq!(
            sentences(script),
            [
                r#"It's said that "nobody" reads the small print these days."#,
                "It’s said that everybody reads the large print these days.",
            ]
        );
    }
}
