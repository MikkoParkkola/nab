//! Says so when a page keeps its text in its scripts.

#[cfg(test)]
mod tests {
    use super::super::ContentRouter;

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
}
