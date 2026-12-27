// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Reads the lists of texts that a page keeps as plain JSON in its scripts.
//!
//! No script is run. A list counts when most of its objects hold a sentence,
//! so menus, prices and settings are left alone.

use serde_json::{Map, Value};

use super::script_text::is_sentence;

/// Script text searched per page.
const MAX_SEARCHED_BYTES: usize = 1 << 20;
/// Fewer objects are a coincidence, not a list.
const MIN_RECORDS: usize = 3;
const MAX_RECORDS: usize = 200;
const MAX_SENTENCE_CHARS: usize = 2_000;
/// Longer than a name or a tag: a token, a hash or a blob.
const MAX_DETAIL_CHARS: usize = 80;
const MAX_WORD_CHARS: usize = 30;
const MAX_DETAILS: usize = 8;
const MAX_KEY_CHARS: usize = 40;

/// The records of a page's scripts.
#[derive(Default)]
pub(super) struct Records(Vec<Record>);

struct Record {
    sentences: Vec<String>,
    details: Vec<(String, String)>,
}

impl Records {
    /// Every list of texts in `scripts`.
    pub(super) fn read(scripts: impl Iterator<Item = String>) -> Self {
        let mut records = Self::default();
        let mut searched = 0;
        // Bytes read in vain, so that no script can make nab read it over and over.
        let mut wasted = 0;
        for script in scripts {
            let room = script.floor_char_boundary(MAX_SEARCHED_BYTES - searched);
            searched += room;
            records.read_script(&script[..room], &mut wasted);
        }
        records
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Reads every JSON array or object behind a `=`. Anything else is code.
    fn read_script(&mut self, script: &str, wasted: &mut usize) {
        let mut at = 0;
        while let Some(found) = script[at..].find('=') {
            at += found + 1;
            let rest = script[at..].trim_start();
            if !rest.starts_with(['[', '{']) {
                continue;
            }
            let mut values = serde_json::Deserializer::from_str(rest).into_iter::<Value>();
            match values.next() {
                Some(Ok(value)) => {
                    self.take_lists(&value);
                    at = script.len() - rest.len() + values.byte_offset();
                }
                Some(Err(error)) => {
                    let lines = rest.split_inclusive('\n').take(error.line() - 1);
                    *wasted += lines.map(str::len).sum::<usize>() + error.column();
                    if *wasted > MAX_SEARCHED_BYTES {
                        return;
                    }
                }
                None => {}
            }
        }
    }

    /// `serde_json` reads 128 levels at most, which bounds this too.
    fn take_lists(&mut self, value: &Value) {
        match value {
            Value::Array(items) => {
                let objects: Vec<_> = items.iter().filter_map(Value::as_object).collect();
                let texts = objects.iter().filter(|object| has_sentence(object)).count();
                if objects.len() >= MIN_RECORDS && texts * 2 > objects.len() {
                    let texts = objects.into_iter().filter(|object| has_sentence(object));
                    self.0.extend(texts.map(Record::new));
                } else {
                    for item in items {
                        self.take_lists(item);
                    }
                }
            }
            Value::Object(fields) => fields.values().for_each(|field| self.take_lists(field)),
            _ => {}
        }
    }

    /// The records as text, one per line, before any escaping: what a content
    /// screen has to see.
    pub(super) fn plain(&self) -> String {
        self.lines(str::to_owned).join("\n")
    }

    /// The records as a Markdown list.
    pub(super) fn markdown(&self) -> String {
        let mut lines = self.lines(escape);
        for line in &mut lines {
            line.insert_str(0, "- ");
        }
        let left_out = self.0.len().saturating_sub(MAX_RECORDS);
        if left_out > 0 {
            lines.push(format!("\n({left_out} more are left out.)"));
        }
        lines.join("\n")
    }

    fn lines(&self, write: impl Fn(&str) -> String) -> Vec<String> {
        self.0
            .iter()
            .take(MAX_RECORDS)
            .map(|record| {
                let text = write(&record.sentences.join(" "));
                let details: Vec<String> = record
                    .details
                    .iter()
                    .map(|(key, value)| format!("{}: {}", write(key), write(value)))
                    .collect();
                if details.is_empty() {
                    text
                } else {
                    format!("{text} ({})", details.join("; "))
                }
            })
            .collect()
    }
}

impl Record {
    fn new(fields: &Map<String, Value>) -> Self {
        let mut record = Self {
            sentences: Vec::new(),
            details: Vec::new(),
        };
        for (key, value) in fields {
            if let Some(text) = value.as_str().filter(|text| is_sentence(text)) {
                let text = one_line(text).chars().take(MAX_SENTENCE_CHARS).collect();
                record.sentences.push(text);
            } else if record.details.len() < MAX_DETAILS && is_name(key) {
                let detail = detail(value);
                record
                    .details
                    .extend(detail.map(|text| (key.clone(), text)));
            }
        }
        record
    }
}

fn has_sentence(fields: &Map<String, Value>) -> bool {
    fields.values().filter_map(Value::as_str).any(is_sentence)
}

fn is_name(key: &str) -> bool {
    (1..=MAX_KEY_CHARS).contains(&key.len())
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_-".contains(c))
}

/// A short value beside the text: a name, a label or a list of tags.
fn detail(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => {
            // `Albert-Einstein`, `post_17`: an address of the site, not a label.
            let slug = !text.contains(char::is_whitespace) && text.contains(['-', '_']);
            short(text).filter(|_| !slug)
        }
        Value::Object(fields) => ["name", "title"]
            .iter()
            .find_map(|key| short(fields.get(*key)?.as_str()?)),
        Value::Array(items) => {
            let tags = items.iter().filter_map(|item| short(item.as_str()?));
            let tags: Vec<String> = tags.take(MAX_DETAILS).collect();
            (!tags.is_empty()).then(|| tags.join(", "))
        }
        _ => None,
    }
}

fn short(text: &str) -> Option<String> {
    let text = one_line(text);
    let readable = !text.is_empty()
        && text.chars().count() <= MAX_DETAIL_CHARS
        && !text.starts_with('/')
        && !text.contains("://")
        && text
            .split(' ')
            .all(|word| word.chars().count() <= MAX_WORD_CHARS);
    readable.then_some(text)
}

/// One line, so that a value cannot start a line of its own.
fn one_line(text: &str) -> String {
    text.split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// A value stays text: no heading, link, picture or tag.
fn escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        if r"\`*_[]<>&|~#!$".contains(c) {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    escaped
}

#[cfg(test)]
mod tests {
    use super::{MAX_RECORDS, MAX_SEARCHED_BYTES, Records};

    const TEXT: &str = "It is our choices that show what we truly are, more than our abilities.";

    fn read(script: &str) -> Records {
        Records::read(std::iter::once(script.to_string()))
    }

    /// `count` records, each with `more` fields beside its text.
    fn data(count: usize, more: &str) -> String {
        let record = format!(r#"{{{more}"text": "{TEXT}"}}"#);
        format!("[{}]", vec![record; count].join(","))
    }

    #[test]
    fn a_record_is_its_text_and_its_short_values() {
        let more = r#""author": {"name": "Someone", "link": "/author/9"}, "home": "/x",
            "slug": "a-b", "tags": ["choices", "deep-thoughts"], "#;
        let list = read(&format!(
            "var data = {};\nfor (var i in data) {{}}",
            data(3, more)
        ));
        let line = format!("- {TEXT} (author: Someone; tags: choices, deep-thoughts)");
        assert_eq!(list.markdown(), vec![line; 3].join("\n"));
    }

    #[test]
    fn a_list_deeper_in_the_data_is_found() {
        let list = read(&format!(
            r#"window.app = {{"page": {{"items": {}}}}}"#,
            data(4, "")
        ));
        assert_eq!(list.markdown().lines().count(), 4);
    }

    #[test]
    fn a_value_stays_one_line_of_plain_text() {
        let more = r#""author": "A\n\n# B [c](d) <b>", "bad\n# key": "x", "": "y", "#;
        let markdown = read(&format!("a = {}", data(3, more))).markdown();
        assert_eq!(markdown.lines().count(), 3, "{markdown}");
        assert!(!markdown.contains("key"), "{markdown}");
        assert!(
            markdown.contains(r"(author: A \# B \[c\](d) \<b\>)"),
            "{markdown}"
        );
    }

    #[test]
    fn a_token_is_not_shown() {
        let token = "e3b0c44298fc1c149afbf4c8996fb924";
        let more = format!(r#""key": "{token}", "note": "{}", "#, "word ".repeat(17));
        let markdown = read(&format!("a = {}", data(3, &more))).markdown();
        assert!(markdown.contains(TEXT), "{markdown}");
        assert!(
            !markdown.contains("key:") && !markdown.contains("note:"),
            "{markdown}"
        );
    }

    #[test]
    fn code_labels_and_short_lists_are_no_records() {
        let labels = r#"a = [{"t": "Home"}, {"t": "News"}, {"t": "Sport"}]"#.to_string();
        let mixed = format!(r#"a = [{{"text": "{TEXT}"}}, {{"t": "a"}}, {{"t": "b"}}]"#);
        let code = format!("a = [{{text: '{TEXT}'}}]; b = {{}}; c = [1, 2");
        let deep = format!("a = {}{}{}", "[".repeat(200), data(3, ""), "]".repeat(200));
        for script in [labels, mixed, code, deep, format!("a = {}", data(2, ""))] {
            assert!(read(&script).is_empty(), "{script}");
        }
    }

    #[test]
    fn records_over_the_limit_are_counted() {
        let markdown = read(&format!("a = {}", data(MAX_RECORDS + 7, ""))).markdown();
        assert_eq!(markdown.matches(TEXT).count(), MAX_RECORDS);
        assert!(
            markdown.ends_with("\n\n(7 more are left out.)"),
            "{markdown}"
        );
    }

    #[test]
    fn a_hostile_script_is_read_once() {
        // Many openings, and none that is a whole list. The limit is wide: it is
        // for reading that grows with the square of the size, not for a slow
        // machine running a debug build.
        let never_closed = "a=[\"b\",\"=[\",".repeat(MAX_SEARCHED_BYTES / 11);
        let nested = format!("a={}", "[".repeat(127)).repeat(MAX_SEARCHED_BYTES / 129);
        let numbers = format!("a=[{}", "1,".repeat(MAX_SEARCHED_BYTES / 2 - 2));
        for script in [never_closed, nested, numbers] {
            let start = std::time::Instant::now();
            assert!(read(&script).is_empty());
            assert!(start.elapsed().as_secs() < 30, "{:?}", start.elapsed());
        }
    }

    #[test]
    fn text_over_the_searched_size_is_left_alone() {
        let far = format!("{} a = {}", "é".repeat(MAX_SEARCHED_BYTES / 2), data(3, ""));
        let next = format!("a = {}", data(3, ""));
        assert!(Records::read([far, next].into_iter()).is_empty());
    }
}
