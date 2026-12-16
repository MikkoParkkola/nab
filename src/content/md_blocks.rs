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
    /// Set when the block went back into the text: each block does so once.
    restored: bool,
}

thread_local! {
    static BLOCKS: RefCell<Vec<Block>> = const { RefCell::new(Vec::new()) };
}

/// The code blocks of one conversion. Entering a scope sets the table aside,
/// dropping it puts the earlier table back: a table never reaches the next
/// page or a nested conversion.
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

/// `html` without the characters this module uses as markers, written out or
/// as a numeric character reference (`&#xFDD0;`, `&#64976;`, any padding or
/// case, with or without the semicolon). A reference decodes to the marker
/// character in the parsed text, so it is removed here, in the source, where
/// both spellings are still visible.
pub(crate) fn without_marker_chars(html: &str) -> Cow<'_, str> {
    let literal = html.contains([OPEN, CLOSE, LANG_END]);
    let stripped = html
        .contains("&#")
        .then(|| strip_references(html))
        .flatten();
    if !literal && stripped.is_none() {
        return Cow::Borrowed(html);
    }
    let text = stripped.as_deref().unwrap_or(html);
    Cow::Owned(text.replace([OPEN, CLOSE, LANG_END], "\u{FFFD}"))
}

/// `html` with every numeric reference to a marker character replaced, or
/// `None` when it has none. A reference ends where its digits end (hex digits
/// for `&#x`, decimal digits otherwise), so `&#64976a` is the marker followed
/// by an `a`, and `&#xFDD01` is a different character. The character after
/// the reference is never consumed, so two references in a row both count.
fn strip_references(html: &str) -> Option<String> {
    static REFERENCE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(?i)&#(x0*fdd[0-2]|0*6497[678])").expect("static marker reference")
    });
    let mut out = String::with_capacity(html.len());
    let mut last = 0;
    let mut found = false;
    for caps in REFERENCE.captures_iter(html) {
        let whole = caps.get(0)?;
        let hex = caps[1].starts_with(['x', 'X']);
        let rest = &html[whole.end()..];
        let digit_follows = rest.chars().next().is_some_and(|c| {
            if hex {
                c.is_ascii_hexdigit()
            } else {
                c.is_ascii_digit()
            }
        });
        if digit_follows {
            continue;
        }
        found = true;
        out.push_str(&html[last..whole.start()]);
        out.push('\u{FFFD}');
        // The semicolon belongs to the reference.
        last = whole.end() + usize::from(rest.starts_with(';'));
    }
    out.push_str(&html[last..]);
    found.then_some(out)
}

fn stash(lang: String, text: String) -> usize {
    BLOCKS.with(|b| {
        let mut blocks = b.borrow_mut();
        blocks.push(Block {
            lang,
            text,
            restored: false,
        });
        blocks.len() - 1
    })
}

fn token(index: usize) -> String {
    format!("{OPEN}{index}{CLOSE}")
}

/// The block index and the byte length of a token, when `after` (the text
/// right behind an `OPEN`) holds exactly `digits CLOSE`. Nothing else is a
/// token, so a broken opener never pairs with a closer further on.
fn token_at(after: &str) -> Option<(usize, usize)> {
    let digits = after.bytes().take_while(u8::is_ascii_digit).count();
    if !after[digits..].starts_with(CLOSE) {
        return None;
    }
    let index = after[..digits].parse().ok()?;
    Some((index, digits + CLOSE.len_utf8()))
}

/// `line` trimmed for the line-based clean-ups. The line of a code token keeps
/// its leading indent (list or quote prefix): the restored fence gets it.
pub(crate) fn trim_line(line: &str) -> &str {
    if line.trim_start().starts_with(OPEN) {
        line.trim_end()
    } else {
        line.trim()
    }
}

/// `text` without the language markers `normalize_pre_blocks` wrote in front
/// of code blocks (a marker cut off by an excerpt limit goes too). Where the
/// text of a `<pre>` then starts with a line feed, one more is put in front:
/// the next parse drops the first.
pub(crate) fn strip_block_prefixes(text: &str) -> Cow<'_, str> {
    if !text.contains(OPEN) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(OPEN) {
        out.push_str(&rest[..start]);
        let after = &rest[start + OPEN.len_utf8()..];
        let Some(end) = after.find(LANG_END) else {
            rest = "";
            break;
        };
        rest = &after[end + LANG_END.len_utf8()..];
        let in_pre = out
            .rfind('<')
            .is_some_and(|open| out[open..].starts_with("<pre") && out.ends_with('>'));
        if in_pre && rest.starts_with('\n') {
            out.push('\n');
        }
    }
    out.push_str(rest);
    Cow::Owned(out)
}

/// The length `markdown` has once the blocks of `owned` are restored: every
/// block counts, also one whose token was lost (it is appended at the end).
/// Size checks (thin content, source choice, token budget) use this, not the
/// token length.
pub(crate) fn restored_len(markdown: &str, owned: std::ops::Range<usize>) -> usize {
    let mut tokens_len = 0;
    let mut rest = markdown;
    while let Some(start) = rest.find(OPEN) {
        let after = &rest[start + OPEN.len_utf8()..];
        if let Some((_, used)) = token_at(after) {
            tokens_len += OPEN.len_utf8() + used;
            rest = &after[used..];
        } else {
            rest = after;
        }
    }
    let blocks_len: usize = BLOCKS.with(|b| {
        let blocks = b.borrow();
        let end = owned.end.min(blocks.len());
        blocks
            .get(owned.start.min(end)..end)
            .unwrap_or_default()
            .iter()
            .map(|b| b.text.len() + b.lang.len() + 8)
            .sum()
    });
    markdown.len() - tokens_len + blocks_len
}

/// How many code blocks `owned` names, the lost-token ones included.
pub(crate) fn owned_count(owned: &std::ops::Range<usize>) -> usize {
    owned.end.min(block_count()).saturating_sub(owned.start)
}

// ---------------------------------------------------------------- code blocks

/// The HTML parser drops one line feed right after `<pre>`, `<textarea>` or
/// `<listing>`, and the serializer does not write it back: a block that began
/// with a blank line would lose it with every parse and serialize round the
/// clean-up passes make. Put the dropped feed back in the tree first, so the
/// next parse reads the same text.
pub(crate) fn keep_pre_newlines(document: &mut Html) {
    static PRE_LIKE: LazyLock<Selector> = LazyLock::new(|| {
        Selector::parse("pre, textarea, listing").expect("static pre-like selector")
    });
    let firsts: Vec<_> = document
        .select(&PRE_LIKE)
        .filter_map(|el| {
            let first = el.first_child()?;
            first
                .value()
                .as_text()
                .filter(|t| t.starts_with('\n'))
                .map(|_| first.id())
        })
        .collect();
    for id in firsts {
        if let Some(mut node) = document.tree.get_mut(id)
            && let scraper::Node::Text(text) = node.value()
        {
            let padded = format!("\n{}", &**text);
            text.text = padded.as_str().into();
        }
    }
}

/// Put each `<pre>`'s exact text into a single text node, so the readability
/// crate (which deletes whitespace-only text nodes, also inside `<pre>`) keeps
/// every space and line break. Only the text of the `<code>` element counts
/// when there is one: gutters, line numbers and copy buttons around it stay
/// out. `<br>` counts as a line break.
pub(crate) fn normalize_pre_blocks(html: &str) -> Cow<'_, str> {
    if !html.to_ascii_lowercase().contains("<pre") {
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
            .or_else(|| pre.select(&CODE).find_map(language_from_data))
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

/// Classes and tags that mark line numbers, gutters and copy buttons: not
/// code. The one rule for both paths (the DOM before readability and the
/// html2md walk); it judges elements below a `<pre>`, never the `<pre>`.
fn is_chrome_element<'a>(tag: &str, mut classes: impl Iterator<Item = &'a str>) -> bool {
    matches!(tag, "button" | "svg" | "script" | "style")
        || classes.any(|c| {
            matches!(
                c,
                "gutter" | "linenos" | "lineno" | "line-numbers" | "copy" | "copy-button"
            )
        })
}

fn is_code_chrome(el: &scraper::node::Element) -> bool {
    is_chrome_element(el.name(), el.classes())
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
        collect_children_text(tag, &mut text);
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
    match &node.data {
        NodeData::Text { contents } => out.push_str(&contents.borrow()),
        NodeData::Element { name, attrs, .. } => {
            let tag = &*name.local;
            let attrs = attrs.borrow();
            let classes = attrs
                .iter()
                .filter(|a| &*a.name.local == "class")
                .flat_map(|a| a.value.split_whitespace());
            if tag == "br" {
                out.push('\n');
            } else if !is_chrome_element(tag, classes) {
                collect_children_text(node, out);
            }
        }
        _ => collect_children_text(node, out),
    }
}

/// The text of everything below `node`; `node` itself is not judged, so a
/// `class="line-numbers"` on the `<pre>` does not discard its code.
fn collect_children_text(node: &Handle, out: &mut String) {
    for child in node.children.borrow().iter() {
        collect_text(child, out);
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

/// What the recovery rules did, counts only (never page or code text).
#[derive(Default, Clone, Copy)]
struct Recovery {
    repeated: usize,
    unknown: usize,
    stray: usize,
    appended: usize,
}

#[cfg(test)]
thread_local! {
    /// Test hook: how many restores had to recover anything.
    static RECOVERIES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The block `index` of the table, marked as restored. Each block goes back
/// into the text once: a second restore of it is a bug (debug build panics).
fn take_block(index: usize) -> Option<(String, String)> {
    BLOCKS.with(|b| {
        let mut blocks = b.borrow_mut();
        let block = blocks.get_mut(index)?;
        debug_assert!(!block.restored, "code block {index} restored twice");
        block.restored = true;
        Some((block.lang.clone(), block.text.clone()))
    })
}

/// Replace each token of `markdown` with a fenced block holding its exact
/// text, and never fail. The fence is one backtick longer than the longest
/// run inside the text, so a fence line in a sample cannot end the block. A
/// token on a quote or list line gives every line of its block that prefix.
/// `owned` is the range of table indices this conversion stashed. Call it
/// exactly once per conversion.
///
/// A damaged token is handled on its own, never by converting again, and
/// recovery only ever deletes marker characters and exact tokens, never prose:
/// - a token is exactly `OPEN digits CLOSE`; the first one of a block restores
///   it in place, a repeat is removed, and so is one that names no block of
///   `owned`;
/// - any other marker character is removed alone, one character at a time;
/// - every block of `owned` that was not restored in place is appended at the
///   end, whatever happened to its token.
pub(crate) fn restore_code_blocks(markdown: &str, owned: std::ops::Range<usize>) -> String {
    let mut stats = Recovery::default();
    let mut out = String::with_capacity(markdown.len());
    let mut rest = markdown;
    let mut seen: Vec<usize> = Vec::new();
    while let Some(start) = rest.find(OPEN) {
        let after = &rest[start + OPEN.len_utf8()..];
        let Some((index, used)) = token_at(after) else {
            // A broken opener: only its own character goes.
            stats.stray += 1;
            out.push_str(&rest[..start]);
            rest = after;
            continue;
        };
        let after = &after[used..];
        if seen.contains(&index) {
            stats.repeated += 1;
        }
        let block = (owned.contains(&index) && !seen.contains(&index))
            .then(|| take_block(index))
            .flatten();
        let Some((lang, text)) = block else {
            if !seen.contains(&index) {
                stats.unknown += 1;
            }
            out.push_str(&rest[..start]);
            rest = after;
            continue;
        };
        seen.push(index);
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
        rest = after;
        if !rest.is_empty() && !rest.starts_with('\n') {
            out.push('\n');
        }
    }
    out.push_str(rest);
    // The other two marker characters are never page text either.
    let before = out.len();
    out.retain(|c| c != CLOSE && c != LANG_END);
    if out.len() != before {
        stats.stray += 1;
    }
    for index in owned {
        if seen.contains(&index) {
            continue;
        }
        let Some((lang, text)) = take_block(index) else {
            continue;
        };
        stats.appended += 1;
        let kept = out.trim_end().len();
        out.truncate(kept);
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str(&fenced(&lang, &text));
        out.push('\n');
    }
    if stats.repeated + stats.unknown + stats.stray + stats.appended > 0 {
        #[cfg(test)]
        RECOVERIES.with(|n| n.set(n.get() + 1));
        tracing::debug!(
            repeated = stats.repeated,
            unknown = stats.unknown,
            stray = stats.stray,
            appended = stats.appended,
            "code block tokens recovered"
        );
    }
    out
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
/// scope of its own. A damaged token is recovered block by block (see
/// [`restore_code_blocks`]); the conversion never runs twice.
pub(crate) fn restoring(convert: impl FnOnce() -> String) -> String {
    let _scope = Scope::enter();
    let markdown = convert();
    restore_code_blocks(&markdown, 0..block_count())
}

/// How many code blocks the current table holds. A conversion notes it before
/// and after it runs: the difference is the range of blocks it owns.
pub(crate) fn block_count() -> usize {
    BLOCKS.with(|b| b.borrow().len())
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
        let out = restore_code_blocks(&md, 0..block_count());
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
            restore_code_blocks(&md, 0..block_count()),
            "> note\n> ```\n> a\n> b\n> ```\n> tail"
        );
    }

    #[test]
    fn a_token_that_names_no_block_is_removed_with_the_text_around_it_kept() {
        let _scope = Scope::enter();
        for bad in [
            format!("{OPEN}7{CLOSE}"),
            format!("{OPEN}x{CLOSE}"),
            format!("{OPEN}no end"),
        ] {
            let md = format!("keep {bad} this");
            let out = restore_code_blocks(&md, 0..block_count());
            assert!(!out.contains([OPEN, CLOSE]), "{out:?}");
            assert!(
                out.starts_with("keep ") && out.ends_with(" this"),
                "{out:?}"
            );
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
    fn character_references_to_the_markers_are_removed_too() {
        for forged in [
            "&#xFDD0;0&#xFDD1;",
            "&#xfdd0;0&#xfdd1;",
            "&#x00FDD0;0&#64977;",
            "&#64976;0&#64977",
            "&#xFDD2 x",
        ] {
            let clean = without_marker_chars(forged);
            assert!(!clean.contains("&#"), "{forged}: {clean:?}");
        }
        // A reference that merely starts like one is left alone.
        assert_eq!(without_marker_chars("&#xFDD0A;"), "&#xFDD0A;");
        assert_eq!(without_marker_chars("&#64979; &#x41;"), "&#64979; &#x41;");
    }

    #[test]
    fn block_prefixes_are_stripped_and_a_pre_keeps_its_first_blank_line() {
        let marked =
            format!("<pre>{OPEN}rust{LANG_END}\nfn a() {{}}</pre><p>{OPEN}x{LANG_END}t</p>");
        assert_eq!(
            strip_block_prefixes(&marked),
            "<pre>\n\nfn a() {}</pre><p>t</p>"
        );
        // A marker cut off by an excerpt limit goes too.
        assert_eq!(strip_block_prefixes(&format!("ab{OPEN}ru")), "ab");
        assert!(matches!(strip_block_prefixes("plain"), Cow::Borrowed(_)));
    }

    #[test]
    fn the_newline_the_parser_drops_is_put_back_before_serializing() {
        let mut document = Html::parse_document("<pre>\n\nfirst</pre>");
        keep_pre_newlines(&mut document);
        let reparsed = Html::parse_document(&document.html());
        let text: String = reparsed.select(&PRE).next().unwrap().text().collect();
        assert_eq!(text, "\nfirst");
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
    }

    /// MIK-11406: a damaged token is recovered block by block, never by
    /// converting the page again. A repeated token restores the code once.
    #[test]
    fn a_repeated_token_restores_the_block_once() {
        let out = restoring(|| {
            let t = token(stash(String::new(), "x = 1".into()));
            format!("intro\n\n{t}\n\n{t}\n\noutro")
        });
        assert_eq!(out.matches("x = 1").count(), 1, "{out:?}");
        assert!(!out.contains([OPEN, CLOSE]), "{out:?}");
        assert!(out.contains("intro") && out.contains("outro"), "{out:?}");
    }

    /// Recovery deletes marker characters and exact tokens, never prose: a
    /// broken opener does not pair with a closer further on.
    #[test]
    fn prose_between_a_broken_opener_and_a_later_closer_survives() {
        let out = restoring(|| format!("a {OPEN}oops prose between {CLOSE} tail"));
        assert!(out.contains("oops prose between"), "{out:?}");
        assert!(out.starts_with("a ") && out.contains(" tail"), "{out:?}");
        assert!(!out.contains([OPEN, CLOSE]), "{out:?}");
    }

    /// A block whose token was damaged (not absent) is still appended.
    #[test]
    fn a_block_with_a_damaged_token_is_appended() {
        let out = restoring(|| {
            stash(String::new(), "x = 1".into());
            format!("intro\n\n{OPEN}0 broken\n\noutro")
        });
        assert_eq!(out.matches("x = 1").count(), 1, "{out:?}");
        assert!(out.find("outro") < out.find("x = 1"), "{out:?}");
        assert!(!out.contains([OPEN, CLOSE]), "{out:?}");
    }

    /// A decimal reference followed by a hex letter, and references in a row,
    /// are still marker characters once the page is parsed.
    #[test]
    fn numeric_references_in_every_form_are_stripped() {
        for forged in ["&#64976a", "&#64976&#64977", "&#064978b;", "&#x00fdd1g"] {
            let clean = without_marker_chars(forged);
            assert!(!clean.contains("&#"), "{forged}: {clean:?}");
        }
        assert_eq!(without_marker_chars("&#6497a;"), "&#6497a;");
    }

    /// Both candidate conversions stash their own code; whichever is picked,
    /// only its code comes back, once.
    #[test]
    fn only_the_picked_conversion_gets_its_code_back() {
        let filler = "Readable article words. ".repeat(60);
        let html = format!(
            "<html><body><nav><pre>SIDEBAR_CODE = 1</pre></nav><article><h1>Title</h1><p>{filler}</p><pre><code>ARTICLE_CODE = 2</code></pre><p>{filler}</p></article></body></html>"
        );
        for force_readability in [false, true] {
            let options = crate::content::html::HtmlConversionOptions {
                force_readability,
                ..Default::default()
            };
            let md =
                crate::content::html::html_to_markdown_with_url_and_options(&html, None, options);
            assert_eq!(
                md.matches("ARTICLE_CODE").count(),
                1,
                "{force_readability}: {md:?}"
            );
            assert!(
                md.matches("SIDEBAR_CODE").count() <= 1,
                "{force_readability}: {md:?}"
            );
            assert!(!md.contains([OPEN, CLOSE, LANG_END]), "{md:?}");
        }
    }

    /// An unknown index or a half token holds no code: it is removed.
    #[test]
    fn an_unknown_token_is_removed_and_the_real_block_stays() {
        let out = restoring(|| {
            let t = token(stash(String::new(), "x = 1".into()));
            format!("intro\n\n{t}\n\n{OPEN}9{CLOSE}\n\n{OPEN}oops\n\noutro")
        });
        assert_eq!(out.matches("x = 1").count(), 1, "{out:?}");
        assert!(!out.contains([OPEN, CLOSE]), "{out:?}");
        assert!(out.contains("intro") && out.contains("outro"), "{out:?}");
    }

    /// A stashed block whose token never reached the output is appended at
    /// the end: the position is lost, the code is not.
    /// Recovery deletes marker characters and exact tokens, never prose: a
    /// broken opener does not pair with a closer further on.
    #[test]
    fn prose_between_a_broken_opener_and_a_later_closer_survives() {
        let out = restoring(|| format!("a {OPEN}oops prose between {CLOSE} tail"));
        assert!(out.contains("oops prose between"), "{out:?}");
        assert!(out.starts_with("a ") && out.contains(" tail"), "{out:?}");
        assert!(!out.contains([OPEN, CLOSE]), "{out:?}");
    }

    /// A block whose token was damaged (not absent) is still appended.
    #[test]
    fn a_block_with_a_damaged_token_is_appended() {
        let out = restoring(|| {
            stash(String::new(), "x = 1".into());
            format!("intro\n\n{OPEN}0 broken\n\noutro")
        });
        assert_eq!(out.matches("x = 1").count(), 1, "{out:?}");
        assert!(out.find("outro") < out.find("x = 1"), "{out:?}");
        assert!(!out.contains([OPEN, CLOSE]), "{out:?}");
    }

    /// A decimal reference followed by a hex letter, and references in a row,
    /// are still marker characters once the page is parsed.
    #[test]
    fn numeric_references_in_every_form_are_stripped() {
        for forged in ["&#64976a", "&#64976&#64977", "&#064978b;", "&#x00fdd1g"] {
            let clean = without_marker_chars(forged);
            assert!(!clean.contains("&#"), "{forged}: {clean:?}");
        }
        assert_eq!(without_marker_chars("&#6497a;"), "&#6497a;");
    }

    #[test]
    fn a_block_without_its_token_is_appended_at_the_end() {
        let out = restoring(|| {
            let kept = token(stash(String::new(), "first = 1".into()));
            stash(String::new(), "second = 2".into());
            format!("intro\n\n{kept}\n\noutro")
        });
        assert!(!out.contains([OPEN, CLOSE]), "{out:?}");
        let (first, outro, second) = (
            out.find("first = 1"),
            out.find("outro"),
            out.find("second = 2"),
        );
        assert!(
            first < outro && outro < second && second.is_some(),
            "{out:?}"
        );
        assert!(out.trim_end().ends_with("```"), "{out:?}");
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

    /// Real pages never reach the recovery rules: they exist for a damage case
    /// nobody has produced, and a hit here means the placeholders broke.
    #[test]
    fn the_page_fixtures_need_no_recovery() {
        let pages = [
            (
                "python",
                include_str!("../../tests/fixtures/real-python-controlflow.html"),
            ),
            (
                "rust-post",
                include_str!("../../tests/fixtures/real-rust-1-83-0-post.html"),
            ),
            (
                "wikipedia",
                include_str!("../../tests/fixtures/wikipedia-rust-rest-page.html"),
            ),
            (
                "labyrinth",
                include_str!("../../tests/fixtures/labyrinth_sample.html"),
            ),
            (
                "serce",
                include_str!("../../tests/fixtures/real-serce-mdx-10x-engineer.html"),
            ),
        ];
        for (name, html) in pages {
            RECOVERIES.with(|n| n.set(0));
            let md = crate::content::html::html_to_markdown_with_url(html, None);
            assert!(!md.contains([OPEN, CLOSE, LANG_END]), "{name}: marker left");
            assert_eq!(RECOVERIES.with(std::cell::Cell::get), 0, "{name} recovered");
        }
    }

    /// Both candidate conversions stash their own code; whichever is picked,
    /// only its code comes back, once.
    #[test]
    fn only_the_picked_conversion_gets_its_code_back() {
        let filler = "Readable article words. ".repeat(60);
        let html = format!(
            "<html><body><nav><pre>SIDEBAR_CODE = 1</pre></nav><article><h1>Title</h1><p>{filler}</p><pre><code>ARTICLE_CODE = 2</code></pre><p>{filler}</p></article></body></html>"
        );
        for force_readability in [false, true] {
            let options = crate::content::html::HtmlConversionOptions {
                force_readability,
                ..Default::default()
            };
            let md =
                crate::content::html::html_to_markdown_with_url_and_options(&html, None, options);
            assert_eq!(
                md.matches("ARTICLE_CODE").count(),
                1,
                "{force_readability}: {md:?}"
            );
            assert!(
                md.matches("SIDEBAR_CODE").count() <= 1,
                "{force_readability}: {md:?}"
            );
            assert!(!md.contains([OPEN, CLOSE, LANG_END]), "{md:?}");
        }
    }
}
