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
use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::LazyLock;

use html2md::{Handle, NodeData, StructuredPrinter, TagHandler, TagHandlerFactory};
use scraper::{ElementRef, Html, Selector};

/// Starts a code placeholder; private-use code points never occur in pages
/// that matter and survive every trim in the pipeline.
const OPEN: char = '\u{E000}';
const LANG_END: char = '\u{E002}';
const CLOSE: char = '\u{E001}';

static PRE: LazyLock<Selector> = LazyLock::new(|| Selector::parse("pre").expect("static pre"));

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
        let code = pre
            .children()
            .filter_map(ElementRef::wrap)
            .find(|c| c.value().name() == "code")
            .map(|c| c.id());
        let target = code.unwrap_or(id);
        let target_el = document.tree.get(target).and_then(ElementRef::wrap);
        // The class (language) does not survive the readability crate, so the
        // language travels in front of the text, as in a placeholder.
        let lang = target_el
            .iter()
            .chain(std::iter::once(&pre))
            .find_map(|el| language_from_classes(el.value().classes()))
            .unwrap_or_default();
        let mut text = block_text(target_el);
        if !lang.is_empty() {
            text = format!("{OPEN}{lang}{LANG_END}{text}");
        }
        let doomed: Vec<_> = document
            .tree
            .get(id)
            .map(|pre| pre.children().map(|c| c.id()).collect())
            .unwrap_or_default();
        for child in doomed {
            if Some(child) != code
                && let Some(mut node) = document.tree.get_mut(child)
            {
                node.detach();
            }
        }
        if code.is_some() {
            let inner: Vec<_> = document
                .tree
                .get(target)
                .map(|c| c.children().map(|n| n.id()).collect())
                .unwrap_or_default();
            for child in inner {
                if let Some(mut node) = document.tree.get_mut(child) {
                    node.detach();
                }
            }
        }
        if let Some(mut node) = document.tree.get_mut(target) {
            node.append(scraper::Node::Text(scraper::node::Text {
                text: text.as_str().into(),
            }));
        }
    }
    Cow::Owned(document.html())
}

/// The text a reader copies out of a code element.
fn block_text(element: Option<ElementRef<'_>>) -> String {
    let mut out = String::new();
    let Some(element) = element else {
        return out;
    };
    for node in element.descendants() {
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
        if text.trim().is_empty() {
            return;
        }
        printer.append_str("\n\n");
        printer.append_str(&placeholder(&lang, &text));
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
        NodeData::Element { name, .. } if &*name.local == "br" => out.push('\n'),
        NodeData::Element { name, .. } if matches!(&*name.local, "script" | "style") => {}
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
        let lang = c
            .strip_prefix("language-")
            .or_else(|| c.strip_prefix("lang-"))?;
        let lang: String = lang
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || "+#-._".contains(*c))
            .collect();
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

fn placeholder(lang: &str, text: &str) -> String {
    let mut out = String::with_capacity(text.len() * 2 + lang.len() + 3);
    out.push(OPEN);
    out.push_str(lang);
    out.push(LANG_END);
    for byte in text.bytes() {
        let _ = write!(out, "{byte:02x}");
    }
    out.push(CLOSE);
    out
}

/// Replace every placeholder with a fenced block holding its exact text. The
/// fence is one backtick longer than the longest run inside the text, so a
/// fence line in a sample cannot end the block. `None` when any placeholder
/// cannot be decoded: nothing is ever emitted with a code block missing, the
/// caller converts again with the stock `<pre>` handling instead. In that
/// stock mode there are no placeholders, so the text passes through as it is.
pub(crate) fn restore_code_blocks(markdown: &str) -> Option<String> {
    if stock_pre() || !markdown.contains(OPEN) {
        return Some(markdown.to_string());
    }
    let mut out = String::with_capacity(markdown.len());
    let mut rest = markdown;
    while let Some(start) = rest.find(OPEN) {
        out.push_str(&rest[..start]);
        let after = &rest[start + OPEN.len_utf8()..];
        let (text, lang, used) = after.find(CLOSE).and_then(|end| {
            let (lang, hex) = after[..end].split_once(LANG_END)?;
            Some((decode_hex(hex)?, lang, end + CLOSE.len_utf8()))
        })?;
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&fenced(lang, &text));
        rest = &after[used..];
        if !rest.is_empty() && !rest.starts_with('\n') {
            out.push('\n');
        }
    }
    out.push_str(rest);
    Some(out)
}

/// Run `convert` (which leaves code blocks as placeholders) and restore them.
/// A damaged placeholder makes it run again in stock mode, with a log line.
pub(crate) fn restoring(convert: impl Fn() -> String) -> String {
    if let Some(done) = restore_code_blocks(&convert()) {
        return done;
    }
    tracing::warn!("a code block placeholder was damaged; converting with stock <pre> handling");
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
    let body = text.trim_end_matches(['\n', '\r']);
    format!("{fence}{lang}\n{body}\n{fence}")
}

fn decode_hex(hex: &str) -> Option<String> {
    if !hex.len().is_multiple_of(2) {
        return None;
    }
    let bytes: Option<Vec<u8>> = (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok())
        .collect();
    String::from_utf8(bytes?).ok()
}

// ------------------------------------------------------------------- headings

type Handlers = HashMap<String, Box<dyn TagHandlerFactory>>;

/// `<h3>` to `<h6>` as `### text`: inline children kept, whitespace runs
/// (newlines included) collapsed to one space, empty anchor links dropped,
/// no closing hashes. h1 and h2 keep html2md's setext form, which nab's own
/// section checks read.
pub(crate) struct Heading {
    pub(crate) level: usize,
    pub(crate) custom: fn() -> Handlers,
}

impl TagHandler for Heading {
    fn handle(&mut self, tag: &Handle, printer: &mut StructuredPrinter) {
        let custom = (self.custom)();
        let mut inner = StructuredPrinter::default();
        // html2md's handlers read the parent tag; give them one.
        inner.parent_chain.push(format!("h{}", self.level));
        for child in tag.children.borrow().iter() {
            html2md::walk(child, &mut inner, &custom);
        }
        let text = drop_empty_links(&inner.data)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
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

/// `[](#anchor)` links that heading permalinks leave behind.
fn drop_empty_links(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("[](") {
        out.push_str(&rest[..start]);
        match rest[start..].find(')') {
            Some(end) => rest = &rest[start + end + 1..],
            None => rest = &rest[start + 3..],
        }
    }
    out.push_str(rest);
    out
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

/// The text node right after (`next`) or before the element, if there is one.
fn sibling_text(tag: &Handle, next: bool) -> Option<String> {
    let weak = tag.parent.take()?;
    tag.parent.set(Some(weak.clone()));
    let parent = weak.upgrade()?;
    let siblings = parent.children.borrow();
    let index = siblings.iter().position(|s| std::rc::Rc::ptr_eq(s, tag))?;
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
    fn a_placeholder_round_trips_exact_text() {
        let text = "  indented\n\n\ttab\n``` inner fence\n  trailing  \n";
        let md = format!("before\n{}\nafter", placeholder("rust", text));
        let out = restore_code_blocks(&md).unwrap();
        assert_eq!(
            out,
            "before\n````rust\n  indented\n\n\ttab\n``` inner fence\n  trailing  \n````\nafter"
        );
    }

    #[test]
    fn a_damaged_placeholder_is_refused_not_dropped() {
        for bad in [
            format!("{OPEN}x{LANG_END}zz{CLOSE}"),
            format!("{OPEN}x{LANG_END}abc{CLOSE}"),
            format!("{OPEN}no end"),
        ] {
            let md = format!("keep {bad} this");
            assert_eq!(restore_code_blocks(&md), None, "{md:?}");
        }
    }

    #[test]
    fn a_damaged_placeholder_falls_back_to_stock_pre_without_losing_code() {
        // Text holding a private-use code point that looks like a broken
        // placeholder, next to a real code block.
        let html = format!(
            "<html><body><p>stray {OPEN}x{LANG_END}zz{CLOSE} text</p><pre><code>let a = 1;\n    let b = 2;\n</code></pre></body></html>"
        );
        let md = html2md_for_test(&html);
        assert!(md.contains("let a = 1;"), "code dropped: {md:?}");
        assert!(md.contains("let b = 2;"), "code dropped: {md:?}");
        assert!(md.contains("```"), "code not fenced: {md:?}");
        assert!(!stock_pre(), "stock mode leaked out of the conversion");
    }

    fn html2md_for_test(html: &str) -> String {
        crate::content::html::html_to_markdown(html)
    }

    #[test]
    fn heading_permalinks_leave_no_empty_link() {
        assert_eq!(
            drop_empty_links("[](#a)New const [x](y)"),
            "New const [x](y)"
        );
        assert_eq!(drop_empty_links("tail [](#open"), "tail #open");
    }

    #[test]
    fn normalize_keeps_the_code_text_and_language_only() {
        let html = "<html><body><pre><span class=\"gutter\">1</span><code class=\"language-python\"><span>if</span> <span>x</span>\n    pass</code></pre></body></html>";
        let out = normalize_pre_blocks(html);
        assert!(
            out.contains("language-python") && out.contains("if x\n    pass"),
            "{out}"
        );
        assert!(!out.contains("gutter") && !out.contains("<span"), "{out}");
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
