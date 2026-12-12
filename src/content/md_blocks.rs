//! Markdown fidelity helpers for the html2md conversion (MIK-11333).
//!
//! * Code blocks travel through every line-based clean-up as one private
//!   placeholder line and are written back, byte for byte, at the end
//!   ([`restore_code_blocks`]). The clean-ups trim lines, drop empty ones and
//!   collapse blank runs, none of which is allowed to touch code.
//! * [`normalize_pre_blocks`] keeps the readability crate from deleting the
//!   whitespace-only text nodes inside `<pre>` (it removes every such node).
//! * Headings h3 to h6 and bold/italic get handlers that keep their spacing.

use std::borrow::Cow;
use std::cell::RefCell;
use std::fmt::Write as _;
use std::sync::LazyLock;

use html2md::{Handle, NodeData, StructuredPrinter, TagHandler};
use scraper::{ElementRef, Html, Selector};

use crate::content::html::handlers;

/// Marks a code block in the markdown: `OPEN`, the block's index, `CLOSE`.
/// The text of the block stays in a per-conversion table ([`Scope`]), so the
/// line-based clean-ups see a short token, never the code. The marker
/// characters are Unicode noncharacters (U+FDD0 to U+FDEF are never assigned
/// and not meant for interchange), so icon fonts' private-use characters pass
/// through untouched; [`without_marker_chars`] replaces the three used here
/// in the page first, so page text can never forge a token.
const OPEN: char = '\u{FDD0}';
const CLOSE: char = '\u{FDD1}';
/// Ends the language in front of a block's text between
/// [`normalize_pre_blocks`] and the `<pre>` handler.
const LANG_END: char = '\u{FDD2}';

static PRE: LazyLock<Selector> = LazyLock::new(|| Selector::parse("pre").expect("static pre"));
static CODE: LazyLock<Selector> = LazyLock::new(|| Selector::parse("code").expect("static code"));

/// One stashed code block.
struct Block {
    lang: String,
    text: String,
}

thread_local! {
    static BLOCKS: RefCell<Vec<Block>> = const { RefCell::new(Vec::new()) };
}

/// The code blocks of one conversion. Entering a scope sets the table aside,
/// dropping it puts the earlier table back: a table never reaches the next
/// page, the stock-fallback rerun or a nested conversion.
pub(crate) struct Scope(Vec<Block>);

impl Scope {
    pub(crate) fn enter() -> Self {
        Scope(BLOCKS.with(|b| std::mem::take(&mut *b.borrow_mut())))
    }
}

impl Drop for Scope {
    fn drop(&mut self) {
        BLOCKS.with(|b| *b.borrow_mut() = std::mem::take(&mut self.0));
    }
}

/// `html` without the characters this module uses as markers.
pub(crate) fn without_marker_chars(html: &str) -> Cow<'_, str> {
    if html.contains([OPEN, CLOSE, LANG_END]) {
        Cow::Owned(html.replace([OPEN, CLOSE, LANG_END], "\u{FFFD}"))
    } else {
        Cow::Borrowed(html)
    }
}

fn stash(lang: String, text: String) -> usize {
    BLOCKS.with(|b| {
        let mut blocks = b.borrow_mut();
        blocks.push(Block { lang, text });
        blocks.len() - 1
    })
}

fn token(index: usize) -> String {
    format!("{OPEN}{index}{CLOSE}")
}

/// The tokens of `markdown`, in order. `None` when one is malformed.
fn tokens(markdown: &str) -> Option<Vec<usize>> {
    let mut found = Vec::new();
    let mut rest = markdown;
    while let Some(start) = rest.find(OPEN) {
        let after = &rest[start + OPEN.len_utf8()..];
        let end = after.find(CLOSE)?;
        found.push(after[..end].parse().ok()?);
        rest = &after[end + CLOSE.len_utf8()..];
    }
    Some(found)
}

/// How many code blocks `markdown` holds, tokens only.
pub(crate) fn token_count(markdown: &str) -> usize {
    markdown.matches(OPEN).count()
}

/// The length `markdown` has once its tokens are restored. Size checks (thin
/// content, source choice, token budget) use this, not the token length.
pub(crate) fn restored_len(markdown: &str) -> usize {
    let Some(found) = tokens(markdown) else {
        return markdown.len();
    };
    let tokens_len: usize = found.iter().map(|i| token(*i).len()).sum();
    let blocks_len: usize = BLOCKS.with(|b| {
        let blocks = b.borrow();
        found
            .iter()
            .filter_map(|i| blocks.get(*i))
            .map(|b| b.text.len() + b.lang.len() + 8)
            .sum()
    });
    markdown.len() - tokens_len + blocks_len
}

// ---------------------------------------------------------------- code blocks

/// Put each `<pre>`'s exact text into a single text node, so the readability
/// crate (which deletes whitespace-only text nodes, also inside `<pre>`) keeps
/// every space and line break. Only the text of the `<code>` element counts
/// when there is one: gutters, line numbers and copy buttons around it stay
/// out. `<br>` counts as a line break.
pub(crate) fn normalize_pre_blocks(html: &str) -> Cow<'_, str> {
    if stock_pre() || !html.to_ascii_lowercase().contains("<pre") {
        return Cow::Borrowed(html);
    }
    let mut document = Html::parse_document(html);
    let pres: Vec<_> = document.select(&PRE).map(|pre| pre.id()).collect();
    if pres.is_empty() {
        return Cow::Borrowed(html);
    }
    for id in pres {
        let Some(pre) = document.tree.get(id).and_then(ElementRef::wrap) else {
            continue;
        };
        // The class (language) does not survive the readability crate, so the
        // language travels in front of the text; the markers are not in the
        // page (see `without_marker_chars`).
        let lang = pre
            .select(&CODE)
            .find_map(|c| language_from_classes(c.value().classes()))
            .or_else(|| language_from_classes(pre.value().classes()))
            .or_else(|| language_from_data(pre))
            .unwrap_or_default();
        // The prefix is written for every block, language or not: a block of
        // blanks only would otherwise be a whitespace-only text node, which the
        // readability crate deletes.
        let text = format!("{OPEN}{lang}{LANG_END}{}", block_text(pre));
        let doomed: Vec<_> = document
            .tree
            .get(id)
            .map(|pre| pre.children().map(|c| c.id()).collect())
            .unwrap_or_default();
        for child in doomed {
            if let Some(mut node) = document.tree.get_mut(child) {
                node.detach();
            }
        }
        if let Some(mut node) = document.tree.get_mut(id) {
            node.append(scraper::Node::Text(scraper::node::Text {
                text: text.as_str().into(),
            }));
        }
    }
    Cow::Owned(document.html())
}

/// Classes and tags that mark line numbers, gutters and copy buttons: not code.
fn is_code_chrome(el: &scraper::node::Element) -> bool {
    matches!(el.name(), "button" | "svg" | "script" | "style")
        || el.classes().any(|c| {
            matches!(
                c,
                "gutter" | "linenos" | "lineno" | "line-numbers" | "copy" | "copy-button"
            )
        })
}

/// A `data-lang` or `data-language` attribute, as some highlighters write it.
fn language_from_data(el: ElementRef<'_>) -> Option<String> {
    ["data-lang", "data-language"]
        .iter()
        .find_map(|name| el.value().attr(name))
        .map(clean_language)
        .filter(|l| !l.is_empty())
}

/// The characters a fence info string can carry.
fn clean_language(lang: &str) -> String {
    lang.chars()
        .filter(|c| c.is_ascii_alphanumeric() || "+#-._".contains(*c))
        .collect()
}

/// The text a reader copies out of a code block: every fragment and the text
/// between them, `<br>` as a line break, without gutters and buttons.
fn block_text(element: ElementRef<'_>) -> String {
    let mut out = String::new();
    for node in element.descendants() {
        let chrome = node
            .ancestors()
            .take_while(|a| a.id() != element.id())
            .filter_map(|a| a.value().as_element())
            .any(is_code_chrome);
        if chrome {
            continue;
        }
        match node.value() {
            scraper::Node::Text(text) => out.push_str(text),
            scraper::Node::Element(el) if el.name() == "br" => out.push('\n'),
            _ => {}
        }
    }
    out
}

/// html2md handler for `<pre>`: emit the placeholder line and skip the
/// children (their text is taken whole).
pub(crate) struct CodeBlock;

impl TagHandler for CodeBlock {
    fn handle(&mut self, tag: &Handle, printer: &mut StructuredPrinter) {
        let mut text = String::new();
        collect_text(tag, &mut text);
        // A block that went through `normalize_pre_blocks` carries its
        // language in front of the text.
        let lang = match text
            .strip_prefix(OPEN)
            .and_then(|rest| rest.split_once(LANG_END))
        {
            Some((lang, rest)) => {
                let lang = lang.to_string();
                text = rest.to_string();
                lang
            }
            None => language_of(tag),
        };
        if text.is_empty() {
            return;
        }
        printer.append_str("\n\n");
        printer.append_str(&token(stash(lang, text)));
        printer.append_str("\n\n");
    }

    fn after_handle(&mut self, _printer: &mut StructuredPrinter) {}

    fn skip_descendants(&self) -> bool {
        true
    }
}

fn collect_text(node: &Handle, out: &mut String) {
    const CHROME_CLASSES: [&str; 6] = [
        "gutter",
        "linenos",
        "lineno",
        "line-numbers",
        "copy",
        "copy-button",
    ];
    match &node.data {
        NodeData::Text { contents } => out.push_str(&contents.borrow()),
        NodeData::Element { name, attrs, .. } => {
            let tag = &*name.local;
            let chrome = matches!(tag, "button" | "svg" | "script" | "style")
                || attrs
                    .borrow()
                    .iter()
                    .filter(|a| &*a.name.local == "class")
                    .any(|a| {
                        a.value
                            .split_whitespace()
                            .any(|c| CHROME_CLASSES.contains(&c))
                    });
            if tag == "br" {
                out.push('\n');
            } else if !chrome {
                for child in node.children.borrow().iter() {
                    collect_text(child, out);
                }
            }
        }
        _ => {
            for child in node.children.borrow().iter() {
                collect_text(child, out);
            }
        }
    }
}

/// The language named by a `language-x` or `lang-x` class, cleaned to the
/// characters a fence info string can carry.
fn language_from_classes<'a>(mut classes: impl Iterator<Item = &'a str>) -> Option<String> {
    classes.find_map(|c| {
        let lang = clean_language(
            c.strip_prefix("language-")
                .or_else(|| c.strip_prefix("lang-"))?,
        );
        (!lang.is_empty()).then_some(lang)
    })
}

/// `language-x` or `lang-x` on the pre or on its code element.
fn language_of(pre: &Handle) -> String {
    let class_of = |node: &Handle| match &node.data {
        NodeData::Element { attrs, .. } => attrs
            .borrow()
            .iter()
            .find(|a| &*a.name.local == "class")
            .map(|a| a.value.to_string()),
        _ => None,
    };
    let from_class = |class: &str| language_from_classes(class.split_whitespace());
    let code = pre
        .children
        .borrow()
        .iter()
        .find_map(|child| match &child.data {
            NodeData::Element { name, .. } if &*name.local == "code" => Some(child.clone()),
            _ => None,
        });
    code.as_ref()
        .and_then(class_of)
        .as_deref()
        .and_then(from_class)
        .or_else(|| class_of(pre).as_deref().and_then(from_class))
        .unwrap_or_default()
}

/// Replace every token with a fenced block holding its exact text. The fence
/// is one backtick longer than the longest run inside the text, so a fence
/// line in a sample cannot end the block. A token on a quote or list line
/// gives every line of its block the same prefix. `None` when a token is
/// malformed or names no block: nothing is ever emitted with a code block
/// missing, the caller converts again with the stock `<pre>` handling. In
/// that stock mode there are no tokens, so the text passes through as it is.
pub(crate) fn restore_code_blocks(markdown: &str) -> Option<String> {
    if stock_pre() || !markdown.contains(OPEN) {
        return Some(markdown.to_string());
    }
    let found = tokens(markdown)?;
    let mut out = String::with_capacity(markdown.len());
    let mut rest = markdown;
    for index in found {
        let start = rest.find(OPEN)?;
        let after = &rest[start + OPEN.len_utf8()..];
        let end = after.find(CLOSE)?;
        let (lang, text) = BLOCKS.with(|b| {
            b.borrow()
                .get(index)
                .map(|block| (block.lang.clone(), block.text.clone()))
        })?;
        // Whatever precedes the token on its line (`> `, list indent) goes in
        // front of every line of the block.
        let line_start = rest[..start].rfind('\n').map_or(0, |i| i + 1);
        let lead = &rest[line_start..start];
        let block = fenced(&lang, &text);
        if lead.chars().all(|c| matches!(c, '>' | ' ' | '\t')) {
            out.push_str(&rest[..line_start]);
            out.push_str(&prefixed(&block, lead));
        } else {
            out.push_str(&rest[..start]);
            out.push('\n');
            out.push_str(&block);
        }
        rest = &after[end + CLOSE.len_utf8()..];
        if !rest.is_empty() && !rest.starts_with('\n') {
            out.push('\n');
        }
    }
    out.push_str(rest);
    Some(out)
}

/// `block` with `prefix` in front of each line.
fn prefixed(block: &str, prefix: &str) -> String {
    if prefix.is_empty() {
        return block.to_string();
    }
    block
        .split('\n')
        .map(|line| format!("{prefix}{line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Run `convert` (which leaves code blocks as tokens) and restore them, in a
/// scope of its own. A token that cannot be restored makes it run again in
/// stock mode, with a log line.
pub(crate) fn restoring(convert: impl Fn() -> String) -> String {
    let restored = {
        let _scope = Scope::enter();
        restore_code_blocks(&convert())
    };
    if let Some(done) = restored {
        return done;
    }
    tracing::warn!(
        "a code block token could not be restored; converting with stock <pre> handling"
    );
    with_stock_pre(convert)
}

thread_local! {
    static STOCK_PRE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether the conversion on this thread uses html2md's own `<pre>` handling.
pub(crate) fn stock_pre() -> bool {
    STOCK_PRE.with(std::cell::Cell::get)
}

/// Run `run` with the stock `<pre>` handling (no placeholders).
pub(crate) fn with_stock_pre<R>(run: impl FnOnce() -> R) -> R {
    struct Reset(bool);
    impl Drop for Reset {
        fn drop(&mut self) {
            STOCK_PRE.with(|s| s.set(self.0));
        }
    }
    let _reset = Reset(STOCK_PRE.with(|s| s.replace(true)));
    run()
}

fn fenced(lang: &str, text: &str) -> String {
    let longest = text
        .split(|c| c != '`')
        .map(str::len)
        .max()
        .unwrap_or_default();
    let fence = "`".repeat((longest + 1).max(3));
    // The block keeps every line break it has; only a missing one before the
    // closing fence is added.
    let end = if text.ends_with('\n') { "" } else { "\n" };
    format!("{fence}{lang}\n{text}{end}{fence}")
}

// ------------------------------------------------------------------- headings

/// `<h3>` to `<h6>` as `### text`: inline children kept, whitespace runs
/// (newlines included) collapsed to one space, empty anchor links dropped,
/// no closing hashes. h1 and h2 keep html2md's setext form, which nab's own
/// section checks read.
pub(crate) struct Heading {
    pub(crate) level: usize,
}

impl TagHandler for Heading {
    fn handle(&mut self, tag: &Handle, printer: &mut StructuredPrinter) {
        let custom = handlers();
        let mut inner = StructuredPrinter::default();
        // html2md's handlers read the parent tag; give them one.
        inner.parent_chain.push(format!("h{}", self.level));
        for child in tag.children.borrow().iter() {
            if !is_empty_permalink(child) {
                html2md::walk(child, &mut inner, &custom);
            }
        }
        let text = single_line(&inner.data);
        if text.is_empty() {
            return;
        }
        let _ = write!(printer.data, "\n\n{} {text}\n\n", "#".repeat(self.level));
    }

    fn after_handle(&mut self, _printer: &mut StructuredPrinter) {}

    fn skip_descendants(&self) -> bool {
        true
    }
}

/// An `<a>` with no text and no image: the permalink anchor a heading carries.
/// Dropped from the tree before rendering, so a code span that holds link
/// syntax is never touched.
fn is_empty_permalink(node: &Handle) -> bool {
    fn shows_something(node: &Handle) -> bool {
        match &node.data {
            NodeData::Text { contents } => !contents.borrow().trim().is_empty(),
            NodeData::Element { name, .. } if &*name.local == "img" => true,
            _ => node.children.borrow().iter().any(shows_something),
        }
    }
    matches!(&node.data, NodeData::Element { name, .. } if &*name.local == "a")
        && !shows_something(node)
}

/// `rendered` on one line: whitespace runs outside code spans collapse to one
/// space, line breaks inside a code span become a space, and the span's own
/// spaces stay.
fn single_line(rendered: &str) -> String {
    let mut out = String::with_capacity(rendered.len());
    for (i, part) in rendered.split('`').enumerate() {
        if i > 0 {
            out.push('`');
        }
        if i % 2 == 1 {
            out.extend(
                part.chars()
                    .map(|c| if matches!(c, '\n' | '\r') { ' ' } else { c }),
            );
            continue;
        }
        let mut space = false;
        for c in part.chars() {
            if c.is_whitespace() {
                space = true;
            } else {
                if space {
                    out.push(' ');
                }
                space = false;
                out.push(c);
            }
        }
        if space {
            out.push(' ');
        }
    }
    out.trim().to_string()
}

// ------------------------------------------------------------ bold and italic

/// `<b>`, `<strong>`, `<i>`, `<em>`. html2md trims a lone newline at both
/// ends of a text node, so `<strong>a</strong>\nb` ran together as `**a**b`.
/// This handler adds the space back where the source had a line break.
#[derive(Default)]
pub(crate) struct Emphasis {
    start: usize,
    mark: &'static str,
    space_after: bool,
}

impl TagHandler for Emphasis {
    fn handle(&mut self, tag: &Handle, printer: &mut StructuredPrinter) {
        self.mark = match &tag.data {
            NodeData::Element { name, .. } => match &*name.local {
                "b" | "strong" => "**",
                _ => "*",
            },
            _ => "",
        };
        let space_before = sibling_text(tag, false).is_some_and(|t| ends_with_lone_break(&t));
        self.space_after = sibling_text(tag, true).is_some_and(|t| starts_with_lone_break(&t));
        if space_before && !printer.data.is_empty() && !printer.data.ends_with([' ', '\n']) {
            printer.append_str(" ");
        }
        self.start = printer.data.len();
    }

    fn after_handle(&mut self, printer: &mut StructuredPrinter) {
        let Some(offset) = printer.data[self.start..].find(|c: char| !c.is_whitespace()) else {
            return;
        };
        let first = self.start + offset;
        let last = printer.data.trim_end().len();
        printer.data.insert_str(last, self.mark);
        printer.data.insert_str(first, self.mark);
        if self.space_after {
            printer.append_str(" ");
        }
    }
}

fn starts_with_lone_break(text: &str) -> bool {
    let mut chars = text.chars();
    matches!(chars.next(), Some('\n' | '\r')) && chars.next().is_some_and(|c| !c.is_whitespace())
}

fn ends_with_lone_break(text: &str) -> bool {
    let mut chars = text.chars().rev();
    matches!(chars.next(), Some('\n' | '\r')) && chars.next().is_some_and(|c| !c.is_whitespace())
}

thread_local! {
    /// Child position by node address, per parent address: built once per
    /// parent, so emphasis spacing stays linear in a paragraph's size.
    static SIBLING_INDEX: RefCell<std::collections::HashMap<usize, std::collections::HashMap<usize, usize>>> =
        RefCell::new(std::collections::HashMap::new());
}

/// Forget the sibling index. Node addresses are reused by the next page, so
/// each parse starts and ends with an empty one.
pub(crate) fn reset_sibling_index() {
    SIBLING_INDEX.with(|s| s.borrow_mut().clear());
}

/// The text node right after (`next`) or before the element, if there is one.
fn sibling_text(tag: &Handle, next: bool) -> Option<String> {
    let weak = tag.parent.take()?;
    tag.parent.set(Some(weak.clone()));
    let parent = weak.upgrade()?;
    let siblings = parent.children.borrow();
    let parent_key = std::rc::Rc::as_ptr(&parent) as usize;
    let index = SIBLING_INDEX.with(|cache| {
        let mut cache = cache.borrow_mut();
        let positions = cache.entry(parent_key).or_insert_with(|| {
            siblings
                .iter()
                .enumerate()
                .map(|(i, s)| (std::rc::Rc::as_ptr(s) as usize, i))
                .collect()
        });
        positions.get(&(std::rc::Rc::as_ptr(tag) as usize)).copied()
    })?;
    let sibling = if next {
        siblings.get(index + 1)?
    } else {
        siblings.get(index.checked_sub(1)?)?
    };
    match &sibling.data {
        NodeData::Text { contents } => Some(contents.borrow().to_string()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_token_round_trips_exact_text() {
        let _scope = Scope::enter();
        let text = "  indented\n\n\ttab\n``` inner fence\n  trailing  \n";
        let md = format!(
            "before\n{}\nafter",
            token(stash("rust".into(), text.into()))
        );
        let out = restore_code_blocks(&md).unwrap();
        assert_eq!(
            out,
            "before\n````rust\n  indented\n\n\ttab\n``` inner fence\n  trailing  \n````\nafter"
        );
    }

    #[test]
    fn a_block_in_a_quote_gets_the_quote_prefix_on_every_line() {
        let _scope = Scope::enter();
        let md = format!(
            "> note\n> {}\n> tail",
            token(stash(String::new(), "a\nb".into()))
        );
        assert_eq!(
            restore_code_blocks(&md).unwrap(),
            "> note\n> ```\n> a\n> b\n> ```\n> tail"
        );
    }

    #[test]
    fn a_token_that_names_no_block_is_refused_not_dropped() {
        let _scope = Scope::enter();
        for bad in [
            format!("{OPEN}7{CLOSE}"),
            format!("{OPEN}x{CLOSE}"),
            format!("{OPEN}no end"),
        ] {
            let md = format!("keep {bad} this");
            assert_eq!(restore_code_blocks(&md), None, "{md:?}");
        }
    }

    #[test]
    fn page_text_cannot_forge_a_token() {
        let page = format!("a {OPEN}0{CLOSE} b {LANG_END}");
        let clean = without_marker_chars(&page);
        assert!(!clean.contains([OPEN, CLOSE, LANG_END]), "{clean:?}");
        assert!(clean.contains('a') && clean.contains('b'));
        assert!(matches!(without_marker_chars("plain"), Cow::Borrowed(_)));
    }

    #[test]
    fn a_scope_never_leaks_its_table_to_the_next_conversion() {
        {
            let _outer = Scope::enter();
            stash(String::new(), "outer".into());
            {
                let _inner = Scope::enter();
                assert_eq!(stash(String::new(), "inner".into()), 0);
            }
            // The inner scope is gone; the outer table is back.
            assert_eq!(BLOCKS.with(|b| b.borrow().len()), 1);
        }
        assert_eq!(BLOCKS.with(|b| b.borrow().len()), 0, "table leaked");
        // Two pages in a row on one thread each start at index 0.
        for _ in 0..2 {
            let md = crate::content::html::html_to_markdown("<pre>x = 1</pre>");
            assert!(md.contains("x = 1"), "{md:?}");
            assert_eq!(BLOCKS.with(|b| b.borrow().len()), 0, "table leaked");
        }
    }

    #[test]
    fn a_page_with_marker_characters_converts_normally() {
        // The characters are replaced in the page, so the real block stays
        // exact and no fallback is needed.
        let html = format!(
            "<html><body><p>stray {OPEN}0{CLOSE} text</p><pre><code>let a = 1;\n\n    let b = 2;\n</code></pre></body></html>"
        );
        let md = crate::content::html::html_to_markdown(&html);
        assert!(
            md.contains("```\nlet a = 1;\n\n    let b = 2;\n```"),
            "{md:?}"
        );
        assert!(md.contains("stray") && md.contains("text"), "{md:?}");
        assert!(!stock_pre(), "stock mode leaked out of the conversion");
    }

    #[test]
    fn a_failed_restore_runs_the_conversion_again_in_stock_mode() {
        let out = restoring(|| {
            if stock_pre() {
                "stock".to_string()
            } else {
                format!("{OPEN}9{CLOSE}")
            }
        });
        assert_eq!(out, "stock");
        assert!(!stock_pre());
    }

    #[test]
    fn a_heading_line_keeps_the_spaces_inside_code_spans() {
        assert_eq!(
            single_line("Use  a\n b `x   y` and\n`p\nq`"),
            "Use a b `x   y` and `p q`"
        );
        assert_eq!(single_line("  \n"), "");
    }

    #[test]
    fn a_permalink_is_dropped_from_the_tree_not_the_text() {
        let md = crate::content::html::html_to_markdown(
            "<h3><a class=\"anchor\" href=\"#x\"></a>Use <code>[](x)</code> here</h3>",
        );
        assert!(md.lines().any(|l| l == "### Use `[](x)` here"), "{md:?}");
    }

    #[test]
    fn normalize_keeps_every_code_fragment_and_the_language() {
        let html = "<html><body><pre><span class=\"gutter\">1</span><code class=\"language-python\"><span>if</span> <span>x</span>\n    pass</code>\n<code>more</code><button>Copy</button></pre></body></html>";
        let out = normalize_pre_blocks(html);
        assert!(
            out.contains(&format!("{OPEN}python{LANG_END}if x\n    pass\nmore")),
            "{out}"
        );
        assert!(!out.contains("gutter") && !out.contains("<span"), "{out}");
        assert!(!out.contains("Copy"), "{out}");
    }

    #[test]
    fn a_large_code_block_does_not_inflate_the_converter_output() {
        // Size checks (thin content, token budget, source selection) read
        // this text, so a block must not weigh more than a short marker.
        let code = "x".repeat(2000);
        let raw = crate::content::html::html2md_parse_raw(&format!("<pre>{code}</pre>"));
        assert!(raw.len() < 200, "{} bytes for a 2000 byte block", raw.len());
    }

    #[test]
    fn normalize_leaves_a_page_without_pre_untouched() {
        let html = "<html><body><p>x</p></body></html>";
        assert!(matches!(normalize_pre_blocks(html), Cow::Borrowed(_)));
    }
}
