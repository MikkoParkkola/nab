// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Article lists that exist only in `__NEXT_DATA__` (MIK-11552).
//!
//! A front page can ship empty `<article>` boxes and fill them by script; the
//! titles then live only in the page data. [`listed_links`] reads arrays of
//! `{title, path}` objects there and returns the ones the page's own text does
//! not already show, as links on the page's own site.

use std::collections::HashSet;

/// Fewer unseen items than this in one array: not a list worth adding.
const MIN_ITEMS: usize = 5;
/// At most this many links are returned in all.
const MAX_ITEMS: usize = 100;
/// At most this many `{title, path}` items are inspected on a whole page; the
/// walk stops there, so the cost stays bounded on any page.
const MAX_INSPECTED: usize = 1_000;
/// At most this many bytes of labels and addresses are returned in all.
const MAX_BYTES: usize = 8 * 1024;
const MAX_DEPTH: usize = 8;

/// `(label, address)` pairs for titles in the page data that `visible_text`
/// does not show, in the page's order. `page_url` must be an http(s) address;
/// every returned address is on that address's own site, without credentials.
pub(crate) fn listed_links(
    html: &str,
    page_url: &str,
    visible_text: &str,
) -> Vec<(String, String)> {
    if !html.contains("__NEXT_DATA__") {
        return Vec::new();
    }
    let Ok(mut base) = url::Url::parse(page_url) else {
        return Vec::new();
    };
    if !matches!(base.scheme(), "http" | "https") || base.cannot_be_a_base() {
        return Vec::new();
    }
    let _ = base.set_username("");
    let _ = base.set_password(None);

    let document = scraper::Html::parse_document(html);
    let Ok(selector) = scraper::Selector::parse("script#__NEXT_DATA__") else {
        return Vec::new();
    };
    let Some(data) = document.select(&selector).next().and_then(|script| {
        serde_json::from_str::<serde_json::Value>(&script.text().collect::<String>()).ok()
    }) else {
        return Vec::new();
    };
    let Some(page_props) = data.get("props").and_then(|props| props.get("pageProps")) else {
        return Vec::new();
    };

    let mut walk = Walk {
        base: &base,
        visible: squash(&without_link_targets(visible_text)),
        seen: HashSet::new(),
        bytes: 0,
        inspected: 0,
        out: Vec::new(),
    };
    walk.visit(page_props, 0);
    walk.out
}

struct Walk<'a> {
    base: &'a url::Url,
    visible: String,
    seen: HashSet<String>,
    bytes: usize,
    inspected: usize,
    out: Vec<(String, String)>,
}

impl Walk<'_> {
    fn visit(&mut self, value: &serde_json::Value, depth: usize) {
        if depth > MAX_DEPTH
            || self.out.len() >= MAX_ITEMS
            || self.bytes >= MAX_BYTES
            || self.inspected >= MAX_INSPECTED
        {
            return;
        }
        match value {
            serde_json::Value::Array(items) => {
                self.take_list(items);
                for item in items {
                    self.visit(item, depth + 1);
                }
            }
            serde_json::Value::Object(map) => map.values().for_each(|v| self.visit(v, depth + 1)),
            _ => {}
        }
    }

    /// Add one array's unseen items when there are at least `MIN_ITEMS`.
    fn take_list(&mut self, items: &[serde_json::Value]) {
        let mut found: Vec<(String, String)> = Vec::new();
        let mut addresses = HashSet::new();
        for item in items {
            let Some((title, path)) = item
                .get("title")
                .and_then(|t| t.as_str())
                .zip(item.get("path").and_then(|p| p.as_str()))
            else {
                continue;
            };
            if self.inspected >= MAX_INSPECTED {
                break;
            }
            self.inspected += 1;
            let key = squash(title);
            if key.is_empty() || self.visible.contains(&key) {
                continue;
            }
            let Some(address) = self.address(path) else {
                continue;
            };
            if self.seen.contains(&address) || !addresses.insert(address.clone()) {
                continue;
            }
            found.push((label(title), address));
        }
        if found.len() < MIN_ITEMS {
            return;
        }
        for (label, address) in found {
            // The list marker, brackets, parentheses and line break count too.
            let cost = label.len() + address.len() + 8;
            if self.out.len() >= MAX_ITEMS {
                return;
            }
            if self.bytes + cost > MAX_BYTES {
                continue;
            }
            self.bytes += cost;
            self.seen.insert(address.clone());
            self.out.push((label, address));
        }
    }

    /// `path` on the page's own site, or `None` for anything else.
    fn address(&self, path: &str) -> Option<String> {
        let mut chars = path.chars();
        if chars.next() != Some('/') || matches!(chars.next(), Some('/' | '\\')) {
            return None;
        }
        let joined = self.base.join(path).ok()?;
        let same_site = joined.scheme() == self.base.scheme()
            && joined.username().is_empty()
            && joined.password().is_none()
            && joined.host_str() == self.base.host_str()
            && joined.port_or_known_default() == self.base.port_or_known_default();
        same_site.then(|| joined.as_str().replace('(', "%28").replace(')', "%29"))
    }
}

/// The text with each Markdown link target `](...)` removed, so an address
/// can never make a title look visible.
fn without_link_targets(markdown: &str) -> String {
    let mut out = String::with_capacity(markdown.len());
    let mut rest = markdown;
    while let Some(start) = rest.find("](") {
        out.push_str(&rest[..=start]);
        rest = &rest[start + 2..];
        rest = rest.find(')').map_or(rest, |end| &rest[end + 1..]);
    }
    out.push_str(rest);
    out
}

/// Letters and digits only, lower-cased: two renderings of one title compare
/// equal whatever markup or spacing sits between its words.
fn squash(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// A title as a Markdown link label: no control or bidirectional-override
/// characters, one line, Markdown punctuation escaped.
fn label(title: &str) -> String {
    let mut out = String::new();
    for c in title.chars() {
        match c {
            '\n' | '\r' | '\t' => out.push(' '),
            c if c.is_control()
                || matches!(
                    c,
                    '\u{200e}'
                        | '\u{200f}'
                        | '\u{061c}'
                        | '\u{202a}'..='\u{202e}'
                        | '\u{2066}'..='\u{2069}'
                ) => {}
            '\\' | '`' | '*' | '_' | '[' | ']' | '<' | '>' | '|' | '&' => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out.trim().to_string()
}
