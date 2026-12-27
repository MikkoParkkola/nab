// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Joins the pages of a list that a data service gives as JSON.

use std::collections::HashSet;

use serde_json::{Map, Value};
use url::Url;

use super::Added;

/// Where services put the address of the next page.
const NEXT: [&str; 4] = ["next", "next_page", "next_page_url", "nextPage"];
/// The parts of an answer that can hold it.
const AROUND: [&str; 7] = [
    "links",
    "_links",
    "meta",
    "info",
    "paging",
    "pagination",
    "page",
];

/// What tells an entry from another that says the same.
const NAMES: [&str; 7] = ["id", "_id", "uuid", "guid", "key", "url", "html_url"];

/// The entries read so far.
pub(super) struct List {
    first: Value,
    /// The keys that lead to the list; known once two pages were compared.
    path: Option<Vec<String>>,
    items: Vec<Value>,
    /// The entries with a name of their own.
    seen: HashSet<String>,
    /// The entries of the last page read.
    last: Vec<Value>,
    added: usize,
}

impl List {
    pub(super) fn new(body: &[u8]) -> Option<Self> {
        Some(Self {
            first: serde_json::from_slice(body).ok()?,
            path: None,
            items: Vec::new(),
            seen: HashSet::new(),
            last: Vec::new(),
            added: 0,
        })
    }

    /// Adds the entries of the next page that are new.
    pub(super) fn add(&mut self, body: &[u8], room: usize) -> Added {
        let Ok(page) = serde_json::from_slice::<Value>(body) else {
            return Added::Unclear;
        };
        let path = if let Some(path) = &self.path {
            path.clone()
        } else {
            let Some(path) = self.list_that_differs(&page) else {
                return Added::Unclear;
            };
            self.items = at(&self.first, &path).cloned().unwrap_or_default();
            let named = self.items.iter().filter(|entry| is_named(entry));
            self.seen = named.map(Value::to_string).collect();
            self.last.clone_from(&self.items);
            path
        };
        let Some(entries) = at(&page, &path) else {
            return Added::Unclear;
        };
        if *entries == self.last || Some(entries) == at(&self.first, &path) {
            self.path = Some(path);
            return Added::Nothing;
        }
        let new: Vec<(String, &Value)> = entries
            .iter()
            .map(|entry| (entry.to_string(), entry))
            .filter(|(text, _)| !self.seen.contains(text))
            .collect();
        self.path = Some(path);
        if new.is_empty() {
            return Added::Nothing;
        }
        let size: usize = new.iter().map(|(text, _)| text.len()).sum();
        if self.added + size > room {
            return Added::Full;
        }
        self.added += size;
        for (text, entry) in new {
            self.items.push(entry.clone());
            if is_named(entry) {
                self.seen.insert(text);
            }
        }
        self.last.clone_from(entries);
        Added::Some
    }

    /// The one list of the first page that is another on the next page.
    fn list_that_differs(&self, page: &Value) -> Option<Vec<String>> {
        let mut paths = lists(&self.first);
        paths.retain(|path| {
            let entries = at(&self.first, path);
            at(page, path).is_some() && at(page, path) != entries
        });
        let one = paths.len() == 1;
        paths.pop().filter(|_| one)
    }

    pub(super) fn into_json(self) -> Option<String> {
        serde_json::to_string(&self.items).ok()
    }
}

fn is_named(entry: &Value) -> bool {
    NAMES.iter().any(|name| entry.get(*name).is_some())
}

/// The paths of the lists of entries: the answer itself, or a list in it or
/// one level down.
fn lists(answer: &Value) -> Vec<Vec<String>> {
    let entries = |value: &Value| {
        let entries = value.as_array().is_some_and(|all| !all.is_empty());
        entries && value.get(0).is_some_and(Value::is_object)
    };
    if answer.is_array() {
        return vec![Vec::new()];
    }
    let mut paths = Vec::new();
    for (key, value) in answer.as_object().into_iter().flatten() {
        if entries(value) {
            paths.push(vec![key.clone()]);
        }
        for (inner, value) in value.as_object().into_iter().flatten() {
            if entries(value) {
                paths.push(vec![key.clone(), inner.clone()]);
            }
        }
    }
    paths
}

fn at<'a>(answer: &'a Value, path: &[String]) -> Option<&'a Vec<Value>> {
    let list = path.iter().try_fold(answer, |here, key| here.get(key));
    list?.as_array()
}

/// The address of the next page, where the answer itself gives one.
pub(super) fn next(body: &[u8], own: &Url) -> Option<Url> {
    let answer: Value = serde_json::from_slice(body).ok()?;
    let answer = answer.as_object()?;
    let around = AROUND
        .iter()
        .filter_map(|key| answer.get(*key)?.as_object());
    std::iter::once(answer)
        .chain(around)
        .find_map(|part| named_next(part, own))
}

fn named_next(part: &Map<String, Value>, own: &Url) -> Option<Url> {
    NEXT.iter().find_map(|key| {
        let next = part.get(*key)?;
        let next = next.get("href").unwrap_or(next).as_str()?;
        // A bare word is a mark only the service can read, not an address.
        let address = ["http://", "https://", "/", "?"];
        let address = address.iter().any(|start| next.starts_with(start));
        address.then(|| super::web_address(next, own)).flatten()
    })
}
