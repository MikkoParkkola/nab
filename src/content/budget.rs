// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Token budget enforcement for markdown content.
//!
//! Performs structure-aware truncation that preserves document readability
//! by prioritising headings, first paragraphs, and code blocks before falling
//! back to body text.  Blocks are never split mid-structure.
//!
//! # Priority model (P0 highest)
//!
//! | Priority | Block types |
//! |----------|-------------|
//! | P0 | First heading (title), first paragraph (summary) |
//! | P1 | Code blocks, tables |
//! | P2 | Other headings (subject to 30% heading budget cap) |
//! | P3 | Regular paragraphs, list items |
//! | P4 | Blockquotes, horizontal rules |
//!
//! # Example
//!
//! ```rust
//! use nab::content::budget::{truncate_to_budget, STRUCTURED_CONTENT_MAX_CHARS};
//!
//! let md = "# Title\n\nFirst paragraph.\n\n## Section\n\nMore text.";
//! let result = truncate_to_budget(md, Some(100));
//! assert!(!result.truncated);
//! assert_eq!(result.shown_tokens, result.total_tokens);
//! ```

use std::borrow::Cow;

// ── Constants ─────────────────────────────────────────────────────────────────

/// Characters per token for the standard 4-char/token English prose heuristic.
///
/// Code averages ~3 chars/token (overestimates 25%).
/// CJK averages ~1.5 chars/token (underestimates 60%).
/// URLs/paths average ~6 chars/token (overestimates 33%).
/// Over-estimation is safe for a budget (returns less, never more).
pub const CHARS_PER_TOKEN: usize = 4;

/// Default character limit for `structured_content` snapshots.
///
/// Replaces the hard-coded `4000` in `structured.rs` so all truncation
/// constants live in one authoritative place.
pub const STRUCTURED_CONTENT_MAX_CHARS: usize = 16_000;

/// Numerator of the heading budget fraction (30 / 100 = 30%).
///
/// Using integer arithmetic avoids float-cast warnings.
const HEADING_BUDGET_PERCENT: usize = 30;

/// Returned content should leave caller headroom for instructions and metadata.
pub const OUTPUT_BUDGET_HEADROOM_PERCENT: usize = 80;

/// Shortest prefix worth splicing in when filling the leftover budget.
const MIN_FILL_TOKENS: usize = 16;

/// Prefixes of a paragraph that are re-parsed before the paragraph is dropped.
const CUT_TRIES: usize = 8;

/// Cut points examined per paragraph, so one huge code span costs a bounded scan.
const CUT_CANDIDATES: usize = 256;

/// Length of the `\n\n` that `build_output` puts between two blocks.
const SEPARATOR_CHARS: usize = 2;

// ── Types ─────────────────────────────────────────────────────────────────────

/// Priority level assigned to each markdown block.
///
/// Lower value = higher priority.  `u8` for compact storage; max value is 4.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Priority {
    P0 = 0,
    P1 = 1,
    P2 = 2,
    P3 = 3,
    P4 = 4,
}

/// A parsed structural unit of a markdown document.
#[derive(Debug, Clone, PartialEq, Eq)]
enum BlockKind {
    /// ATX or setext heading.  Field is the heading level (1–6).
    Heading(u8),
    /// Fenced or indented code block: kept whole or dropped whole.
    CodeBlock,
    /// GFM table.
    Table,
    /// Blockquote (`> …`).
    Blockquote,
    /// Thematic break (`---`, `***`, `___`).
    HorizontalRule,
    /// A whole list, nested items included.
    ListItem,
    /// Regular prose paragraph.
    Paragraph,
    /// YAML front matter at the top of the document.
    FrontMatter,
    /// A raw HTML block: kept whole or dropped whole.
    Html,
}

/// A reference link inside a block and the definition it uses.
#[derive(Debug, Clone)]
struct Use {
    /// Byte offset of the link inside the block's text.
    at: usize,
    /// Where the definition sits in the whole document.
    definition: std::ops::Range<usize>,
}

/// A single contiguous markdown block.
#[derive(Debug, Clone)]
struct Block {
    /// Raw markdown text for this block (may be multi-line).
    text: String,
    /// Structural classification.
    kind: BlockKind,
    /// Position in the original document (0-based block index).
    doc_order: usize,
    /// The reference definitions this block's links need. They are not blocks
    /// of their own: a kept block brings the ones it uses, at the end.
    uses: Vec<Use>,
    /// A paragraph of links only: the page's navigation, filled last.
    navigation: bool,
}

/// Result of [`truncate_to_budget`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BudgetResult {
    /// The (possibly truncated) markdown.
    pub markdown: String,
    /// `true` when truncation occurred.
    pub truncated: bool,
    /// Estimated token count of the original input.
    pub total_tokens: usize,
    /// Estimated token count of the output.
    pub shown_tokens: usize,
}

// ── Public API ────────────────────────────────────────────────────────────────

/// Estimate tokens in `text` using the 4 chars/token heuristic.
#[inline]
#[must_use]
pub fn estimate_tokens(text: &str) -> usize {
    text.len().div_ceil(CHARS_PER_TOKEN)
}

/// Convert a caller-provided token budget into the actual content budget.
///
/// `max_tokens` is treated as an envelope for the whole response. nab caps the
/// extracted markdown at 80% of that value so MCP clients and CLI callers retain
/// headroom for metadata, tool framing, and follow-up instructions.
#[must_use]
pub fn max_tokens_with_output_headroom(max_tokens: usize) -> usize {
    if max_tokens == 0 {
        return 0;
    }
    max_tokens
        .saturating_mul(OUTPUT_BUDGET_HEADROOM_PERCENT)
        .saturating_div(100)
        .max(1)
}

/// Truncate `markdown` to fit within `max_tokens` using structure-aware
/// priority ordering.
///
/// When `max_tokens` is `None`, the content is returned unchanged (no budget
/// applied).  Pass `Some(STRUCTURED_CONTENT_MAX_CHARS / CHARS_PER_TOKEN)` to
/// apply the default budget.
///
/// # Block preservation
///
/// Blocks are the top-level elements `CommonMark` finds, taken as verbatim source
/// slices. Whole blocks are selected first by priority; a block that exceeds the
/// remaining budget is skipped, and no block is exempt, the first heading and
/// paragraph included. Leftover budget is then spent on a prefix of the best
/// dropped paragraph, the only block that is ever cut. Lists, quotes, tables,
/// code, raw HTML and front matter are kept whole or dropped whole.
///
/// # Reporting the cut
///
/// The markdown carries no notice. `truncated`, `total_tokens` and
/// `shown_tokens` of the result say what was cut; callers report them through
/// their own channel (stderr, structured fields).
///
/// # Example
///
/// ```rust
/// use nab::content::budget::truncate_to_budget;
///
/// let md = "# Title\n\nThis is a long paragraph that should be truncated.\n\n\
///           ```rust\nfn main() {}\n```\n\n## Section\n\nAnother paragraph.";
/// let result = truncate_to_budget(md, Some(20));
/// assert!(result.truncated);
/// assert!(result.markdown.contains("# Title"));
/// assert!(result.shown_tokens < result.total_tokens);
/// ```
#[must_use]
pub fn truncate_to_budget(markdown: &str, max_tokens: Option<usize>) -> BudgetResult {
    let total_tokens = estimate_tokens(markdown);

    let Some(budget) = max_tokens else {
        return BudgetResult {
            markdown: markdown.to_string(),
            truncated: false,
            total_tokens,
            shown_tokens: total_tokens,
        };
    };

    if total_tokens <= budget {
        return BudgetResult {
            markdown: markdown.to_string(),
            truncated: false,
            total_tokens,
            shown_tokens: total_tokens,
        };
    }

    let blocks = parse_blocks(markdown);
    let selected = select_blocks(&blocks, markdown, budget);
    build_output(&selected, &blocks, total_tokens, budget)
}

// ── Block parser ──────────────────────────────────────────────────────────────

/// Parse `markdown` into the blocks `CommonMark` finds at its top level.
///
/// Each block is the verbatim source slice of one top-level element: a whole
/// list is one block, so ranges never overlap. Reference definitions are
/// not elements, so they fall in the gaps between blocks and are left out.
fn parse_blocks(markdown: &str) -> Vec<Block> {
    use pulldown_cmark::{Event, Options, Parser, Tag};

    let options = Options::ENABLE_TABLES | Options::ENABLE_YAML_STYLE_METADATA_BLOCKS;
    // Where each reference definition sits, to find the ones a block uses.
    // A second parser keeps the definitions alive while the first is consumed.
    let defs_parser = Parser::new_ext(markdown, options);
    let refs = defs_parser.reference_definitions();
    let parser = Parser::new_ext(markdown, options);
    let mut blocks = Vec::new();
    let mut depth = 0usize;
    // The open top-level block: its kind, source range and the definitions
    // its links use.
    let mut open: Option<(BlockKind, std::ops::Range<usize>, Vec<Use>)> = None;
    for (event, range) in parser.into_offset_iter() {
        match event {
            Event::Start(tag) => {
                depth += 1;
                if depth == 1 {
                    let kind = match tag {
                        Tag::Heading { level, .. } => BlockKind::Heading(level as u8),
                        Tag::CodeBlock(_) => BlockKind::CodeBlock,
                        Tag::Table(_) => BlockKind::Table,
                        Tag::BlockQuote(_) => BlockKind::Blockquote,
                        Tag::List(_) => BlockKind::ListItem,
                        Tag::MetadataBlock(_) => BlockKind::FrontMatter,
                        Tag::HtmlBlock => BlockKind::Html,
                        _ => BlockKind::Paragraph,
                    };
                    open = Some((kind, range, Vec::new()));
                } else if let Tag::Link { id, .. } | Tag::Image { id, .. } = tag
                    && !id.is_empty()
                    && let Some(def) = refs.get(&id)
                    && let Some((_, block, uses)) = open.as_mut()
                {
                    uses.push(Use {
                        at: range.start.saturating_sub(block.start),
                        definition: def.span.clone(),
                    });
                }
            }
            Event::End(_) => {
                depth = depth.saturating_sub(1);
                if depth == 0
                    && let Some((kind, range, uses)) = open.take()
                {
                    push_block(&mut blocks, markdown, kind, range, uses);
                }
            }
            Event::Rule if depth == 0 => {
                push_block(
                    &mut blocks,
                    markdown,
                    BlockKind::HorizontalRule,
                    range,
                    vec![],
                );
            }
            _ => {}
        }
    }
    let defined = |label: &str| refs.get(label).is_some();
    for block in &mut blocks {
        block.navigation =
            block.kind == BlockKind::Paragraph && is_links_only(&block.text, &defined);
    }
    blocks
}

/// Add the block at `range` of `markdown`, unless it is blank.
fn push_block(
    blocks: &mut Vec<Block>,
    markdown: &str,
    kind: BlockKind,
    range: std::ops::Range<usize>,
    uses: Vec<Use>,
) {
    let text = markdown[range].trim_end_matches(['\n', '\r']);
    if text.trim().is_empty() {
        return;
    }
    blocks.push(Block {
        text: text.to_string(),
        kind,
        doc_order: blocks.len(),
        uses,
        navigation: false,
    });
}

// ── Priority assignment ───────────────────────────────────────────────────────

/// Assign a priority to each block, carrying state to detect the first
/// heading and first paragraph.
fn assign_priorities(blocks: &[Block]) -> Vec<Priority> {
    let mut first_heading_seen = false;
    let mut first_paragraph_seen = false;
    let mut priorities = Vec::with_capacity(blocks.len());

    for block in blocks {
        let p = match &block.kind {
            // A paragraph of links only is navigation: never the lead paragraph.
            BlockKind::Paragraph if block.navigation => Priority::P4,
            BlockKind::Heading(_) if !first_heading_seen => {
                first_heading_seen = true;
                Priority::P0
            }
            BlockKind::Paragraph if !first_paragraph_seen => {
                first_paragraph_seen = true;
                Priority::P0
            }
            BlockKind::FrontMatter => Priority::P0,
            BlockKind::CodeBlock | BlockKind::Table => Priority::P1,
            BlockKind::Heading(_) => Priority::P2,
            BlockKind::Paragraph | BlockKind::ListItem => Priority::P3,
            BlockKind::Blockquote | BlockKind::HorizontalRule | BlockKind::Html => Priority::P4,
        };
        priorities.push(p);
    }
    priorities
}

/// Block indices in fill order, by (priority, doc order). Navigation
/// (paragraphs of links only) is not in it: [`fill_navigation`] adds it last.
fn fill_order(blocks: &[Block], priorities: &[Priority]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..blocks.len())
        .filter(|&i| !is_navigation(&blocks[i]))
        .collect();
    order.sort_by_key(|&i| (priorities[i], blocks[i].doc_order));
    order
}

/// Adds the navigation paragraphs that still fit, from the top of the page:
/// after the article and its cut prefix, so links never crowd out prose, and
/// an index page made of links keeps them in order. `used` is the bytes and
/// the count of the blocks kept so far.
fn fill_navigation(
    blocks: &[Block],
    included: &mut [bool],
    defs: &mut Definitions<'_>,
    used: (usize, usize),
    max_bytes: usize,
) {
    let (mut total, mut kept) = used;
    for (idx, block) in blocks.iter().enumerate() {
        if !is_navigation(block) {
            continue;
        }
        let join = if kept == 0 { 0 } else { SEPARATOR_CHARS };
        if total + join + block.text.len() + defs.cost_with(&block.uses) > max_bytes {
            continue;
        }
        included[idx] = true;
        defs.add(&block.uses);
        total += join + block.text.len();
        kept += 1;
    }
}

/// The longest prefix of `text` within `max` bytes that ends after a whole
/// top-level link, or nothing.
fn whole_links_prefix(text: &str, max: usize) -> &str {
    use pulldown_cmark::{Event, Parser, TagEnd};
    let mut end = 0;
    let mut depth = 0usize;
    for (event, range) in Parser::new(text).into_offset_iter() {
        match event {
            Event::Start(pulldown_cmark::Tag::Link { .. }) => depth += 1,
            Event::End(TagEnd::Link) => {
                depth = depth.saturating_sub(1);
                if depth == 0 && range.end <= max {
                    end = range.end;
                }
            }
            _ => {}
        }
    }
    &text[..end]
}

/// A paragraph of links only: a page's navigation.
fn is_navigation(block: &Block) -> bool {
    block.navigation
}

/// Whether `text` holds links and, outside them, nothing but separators such
/// as `|` or `·`. Read with the `CommonMark` parser, so any link it accepts
/// counts (parentheses in the address included); a reference link counts
/// when `defined` knows its label. An image outside a link is content.
fn is_links_only(text: &str, defined: &dyn Fn(&str) -> bool) -> bool {
    use pulldown_cmark::{BrokenLink, CowStr, Event, Options, Parser, Tag, TagEnd};
    let separator = |c: char| c.is_whitespace() || matches!(c, '|' | '·' | '•' | '-' | '/' | ',');
    let resolve = |link: BrokenLink<'_>| {
        defined(&link.reference).then(|| (CowStr::from(""), CowStr::from("")))
    };
    let (mut links, mut inside) = (0usize, 0usize);
    for event in Parser::new_with_broken_link_callback(text, Options::empty(), Some(resolve)) {
        match event {
            // An image, code or HTML outside a link is content.
            Event::Start(Tag::Image { .. })
            | Event::Code(_)
            | Event::Html(_)
            | Event::InlineHtml(_)
                if inside == 0 =>
            {
                return false;
            }
            Event::Start(Tag::Link { .. } | Tag::Image { .. }) => {
                links += usize::from(inside == 0);
                inside += 1;
            }
            Event::End(TagEnd::Link | TagEnd::Image) => inside = inside.saturating_sub(1),
            Event::Text(t) if inside == 0 && !t.chars().all(separator) => return false,
            _ => {}
        }
    }
    links > 0
}

// ── Budget selection ──────────────────────────────────────────────────────────

/// Select blocks to include under `budget` tokens, respecting priority ordering
/// and the 30% heading budget cap.
///
/// Sizes are counted in bytes of the final joined text, separators included,
/// so the output fits: `estimate_tokens(output) <= budget`. No block is exempt
/// from the budget, the first heading and paragraph included.
///
/// Returns blocks in their original document order.
fn select_blocks<'a>(blocks: &'a [Block], source: &'a str, budget: usize) -> Vec<Cow<'a, str>> {
    let priorities = assign_priorities(blocks);
    let max_bytes = budget * CHARS_PER_TOKEN;
    let heading_cap = max_bytes * HEADING_BUDGET_PERCENT / 100;

    // Build an index sorted by (priority, doc_order) for fill ordering.
    let order = fill_order(blocks, &priorities);

    // Bytes of the joined text so far: block bytes plus two per join. The
    // reference definitions the kept blocks use come after them as one more
    // block, charged through `Definitions`.
    let mut total = 0usize;
    let mut kept = 0usize;
    let mut defs = Definitions::new(source);
    let mut heading_used = 0usize;
    let mut included = vec![false; blocks.len()];
    let mut title: Option<(usize, String)> = None;
    let mut first_heading_seen = false;

    for &idx in &order {
        let block = &blocks[idx];
        let len = block.text.len();
        let is_heading = matches!(block.kind, BlockKind::Heading(_));
        let is_title = is_heading && priorities[idx] == Priority::P0 && !first_heading_seen;
        first_heading_seen |= is_title;
        let join = if kept == 0 { 0 } else { SEPARATOR_CHARS };

        if is_title && total + join + len + defs.cost_with(&block.uses) > max_bytes {
            // The title does not fit whole: plain, escaped text within the
            // room and the heading allowance, or nothing.
            let room = (max_bytes.saturating_sub(total + join + defs.cost())).min(heading_cap);
            if let Some(text) = title_cut(&block.text, room) {
                total += join + text.len();
                kept += 1;
                heading_used += text.len();
                title = Some((idx, text));
            }
            continue;
        }
        // A block that cannot bring its definitions along is skipped.
        if total + join + len + defs.cost_with(&block.uses) > max_bytes {
            continue;
        }
        if is_heading {
            if !is_title && heading_used + len > heading_cap {
                continue;
            }
            heading_used += len;
        }
        included[idx] = true;
        defs.add(&block.uses);
        total += join + len;
        kept += 1;
    }

    // Spend the leftover budget on a prefix of the best dropped paragraph:
    // without this, one oversized block leaves most of the budget unused.
    // A paragraph is the only block cut: lists, quotes, tables, code and raw
    // HTML are kept whole or dropped whole. Output is verbatim source blocks
    // in source order, plus at most this one paragraph prefix.
    let join = if kept == 0 { 0 } else { SEPARATOR_CHARS };
    let fill_room = max_bytes.saturating_sub(total + join + defs.cost()) / CHARS_PER_TOKEN;

    let mut partial: Option<(usize, String, Vec<Use>)> = None;
    if fill_room > MIN_FILL_TOKENS {
        for &idx in &order {
            if included[idx] || !matches!(blocks[idx].kind, BlockKind::Paragraph) {
                continue;
            }
            // The definitions its links use, so a cut sees reference links
            // as links.
            let definitions = blocks[idx]
                .uses
                .iter()
                .map(|u| source[u.definition.clone()].trim_end())
                .collect::<Vec<_>>()
                .join("\n");
            let Some(text) = split_prefix(&blocks[idx].text, fill_room, &definitions) else {
                continue;
            };
            // The links the prefix still holds bring their definitions.
            let uses: Vec<Use> = blocks[idx]
                .uses
                .iter()
                .filter(|u| u.at < text.len())
                .cloned()
                .collect();
            if total + join + text.len() + defs.cost_with(&uses) > max_bytes {
                continue;
            }
            partial = Some((idx, text, uses));
            break;
        }
    }
    if let Some((_, text, uses)) = &partial {
        defs.add(uses);
        total += join + text.len();
        kept += 1;
    }
    fill_navigation(blocks, &mut included, &mut defs, (total, kept), max_bytes);

    // Return in document order, the definitions last, unless the last block is
    // code: a fence left open at the end of the document would swallow them.
    let mut out: Vec<(usize, Cow<'a, str>)> = blocks
        .iter()
        .enumerate()
        .filter_map(|(i, b)| match (&partial, &title) {
            (Some((pi, text, _)), _) if *pi == i => Some((i, Cow::Owned(text.clone()))),
            (_, Some((ti, text))) if *ti == i => Some((i, Cow::Owned(text.clone()))),
            _ if included[i] => Some((i, Cow::Borrowed(b.text.as_str()))),
            _ => None,
        })
        .collect();
    if let Some(text) = defs.text() {
        let last_is_code = out
            .last()
            .is_some_and(|(i, _)| blocks[*i].kind == BlockKind::CodeBlock);
        let at = if last_is_code {
            out.len() - 1
        } else {
            out.len()
        };
        out.insert(at, (usize::MAX, Cow::Owned(text)));
    }
    out.into_iter().map(|(_, text)| text).collect()
}

/// The reference definitions the kept blocks use, in document order. They are
/// emitted as one block after the kept blocks, so a kept link still resolves;
/// when the last kept block is code, the block goes just before it, so a fence
/// left open at the end of the page cannot swallow the definitions.
struct Definitions<'a> {
    source: &'a str,
    /// Start of the definition in the source, and its range.
    kept: std::collections::BTreeMap<usize, std::ops::Range<usize>>,
    /// Bytes of the kept definitions' text, kept up to date by [`Self::add`] so
    /// a cost check never rescans them.
    sum: usize,
}

impl<'a> Definitions<'a> {
    fn new(source: &'a str) -> Self {
        Self {
            source,
            kept: std::collections::BTreeMap::new(),
            sum: 0,
        }
    }

    fn slice(&self, range: &std::ops::Range<usize>) -> &'a str {
        self.source[range.clone()].trim_end()
    }

    /// Bytes the definitions take as one block after the kept blocks: their
    /// text, a line break between them and the join in front.
    fn cost(&self) -> usize {
        Self::cost_of(self.kept.len(), self.sum)
    }

    /// [`Self::cost`] once `uses` are added: only the definitions not kept
    /// yet are looked at.
    fn cost_with(&self, uses: &[Use]) -> usize {
        let mut fresh: std::collections::BTreeMap<usize, usize> = std::collections::BTreeMap::new();
        for u in uses {
            if !self.kept.contains_key(&u.definition.start) {
                fresh
                    .entry(u.definition.start)
                    .or_insert_with(|| self.slice(&u.definition).len());
            }
        }
        Self::cost_of(
            self.kept.len() + fresh.len(),
            self.sum + fresh.values().sum::<usize>(),
        )
    }

    fn cost_of(count: usize, sum: usize) -> usize {
        if count == 0 {
            0
        } else {
            sum + (count - 1) + SEPARATOR_CHARS
        }
    }

    fn add(&mut self, uses: &[Use]) {
        for u in uses {
            if !self.kept.contains_key(&u.definition.start) {
                self.sum += self.slice(&u.definition).len();
                self.kept.insert(u.definition.start, u.definition.clone());
            }
        }
    }

    fn text(&self) -> Option<String> {
        (!self.kept.is_empty()).then(|| {
            self.kept
                .values()
                .map(|r| self.slice(r))
                .collect::<Vec<_>>()
                .join("\n")
        })
    }
}

/// The text of a heading block as the parser reads it: no `#` markers, no
/// setext underline, no emphasis or link markup, a line break as a space.
fn heading_text(heading: &str) -> String {
    use pulldown_cmark::{Event, Options, Parser};

    Parser::new_ext(heading, Options::empty())
        .filter_map(|event| match event {
            Event::Text(t) | Event::Code(t) => Some(t.to_string()),
            Event::SoftBreak | Event::HardBreak => Some(" ".to_string()),
            _ => None,
        })
        .collect()
}

/// A heading shown as plain text when it does not fit whole: the leading `#`
/// markers go, the text is cut to a char boundary *before* escaping, and every
/// markdown punctuation character is backslash-escaped so the line can never
/// open a construct. The escaped text fits in `max_bytes`.
///
/// Returns `None` when nothing of the title fits.
fn title_cut(heading: &str, max_bytes: usize) -> Option<String> {
    let plain = heading_text(heading);
    let text = plain.trim();
    let mut out = String::new();
    for c in text.chars() {
        let escape = c.is_ascii_punctuation();
        let cost = c.len_utf8() + usize::from(escape);
        if out.len() + cost > max_bytes {
            break;
        }
        if escape {
            out.push('\\');
        }
        out.push(c);
    }
    let out = out.trim_end().to_string();
    (!out.is_empty()).then_some(out)
}

/// The longest prefix of the paragraph `text` that fits in `limit` tokens and
/// is still exactly one paragraph, cut at whitespace.
///
/// Candidate cut points come from the original paragraph's inline events: a
/// cut never falls inside a code span, inline HTML, a link, an image or an
/// emphasis span, so each of those stays whole. A cut is accepted only
/// if its prefix re-parses as exactly one paragraph, which refuses a prefix
/// that would turn into a link reference definition or open a fence. At most
/// [`CUT_TRIES`] prefixes are re-parsed, longest first; then the paragraph
/// is dropped. A pair of inline HTML tags with text between them is two
/// separate spans, so a cut can still fall between the tags. `definitions` is
/// the text of the reference definitions the paragraph's links use, so a
/// reference link is a link here as it is in the document.
///
/// Returns `None` when no prefix is long enough to be worth showing.
fn split_prefix(text: &str, limit: usize, definitions: &str) -> Option<String> {
    let max_bytes = limit * CHARS_PER_TOKEN;
    let min_bytes = MIN_FILL_TOKENS * CHARS_PER_TOKEN;
    let spans = inline_spans(text, definitions);

    let mut tries = 0usize;
    for (end, _) in text
        .char_indices()
        .filter(|(i, c)| c.is_whitespace() && (min_bytes..=max_bytes).contains(i))
        .rev()
        .take(CUT_CANDIDATES)
    {
        if spans.iter().any(|s| end > s.start && end < s.end) {
            continue;
        }
        let prefix = text[..end].trim_end();
        if is_one_paragraph(prefix) {
            return Some(prefix.to_string());
        }
        tries += 1;
        if tries >= CUT_TRIES {
            break;
        }
    }
    None
}

/// Byte ranges of the inline constructs in the paragraph `text` that a cut
/// must not split: code spans, inline HTML, links, images, emphasis and strong
/// emphasis. Their boundaries are the only cut points that keep each whole.
/// The paragraph is parsed together with the `definitions` its links use, so
/// `[label][id]` is a link here when it is one in the document; only spans
/// inside `text` are returned.
fn inline_spans(text: &str, definitions: &str) -> Vec<std::ops::Range<usize>> {
    use pulldown_cmark::{Event, Options, Parser, Tag};

    let whole = if definitions.is_empty() {
        std::borrow::Cow::Borrowed(text)
    } else {
        std::borrow::Cow::Owned(format!("{text}\n\n{definitions}"))
    };
    Parser::new_ext(&whole, Options::ENABLE_TABLES)
        .into_offset_iter()
        .filter(|(event, _)| match event {
            Event::Code(_) | Event::InlineHtml(_) => true,
            Event::Start(tag) => matches!(
                tag,
                Tag::Link { .. } | Tag::Image { .. } | Tag::Emphasis | Tag::Strong
            ),
            _ => false,
        })
        .map(|(_, range)| range)
        .filter(|range| range.end <= text.len())
        .collect()
}

/// True when `text` parses as exactly one paragraph and nothing else.
fn is_one_paragraph(text: &str) -> bool {
    use pulldown_cmark::{Event, Options, Parser, Tag};

    let mut depth = 0usize;
    let mut top_level = 0usize;
    let mut paragraphs = 0usize;
    for event in Parser::new_ext(text, Options::ENABLE_TABLES) {
        match event {
            Event::Start(tag) => {
                if depth == 0 {
                    top_level += 1;
                    paragraphs += usize::from(matches!(tag, Tag::Paragraph));
                }
                depth += 1;
            }
            Event::End(_) => depth = depth.saturating_sub(1),
            _ if depth == 0 => top_level += 1,
            _ => {}
        }
    }
    top_level == 1 && paragraphs == 1
}

// ── Output assembly ───────────────────────────────────────────────────────────

/// Assemble the selected blocks back into a markdown string. The text carries
/// no notice: callers report the cut from the result fields.
///
/// When no block was selected, the output is the longest char-boundary prefix
/// of the first paragraph block within the budget: a body with no block
/// structure (one giant JSON blob) is a single paragraph, and it is the whole
/// output, so an open construct at its end swallows nothing. A document that
/// holds only atomic blocks (a code block, a table, a list, raw HTML, front
/// matter) that all exceed the budget gives an empty body: cutting one of them
/// would leave a construct open. The result's counts still say what was cut.
fn build_output(
    selected: &[Cow<'_, str>],
    blocks: &[Block],
    total_tokens: usize,
    budget: usize,
) -> BudgetResult {
    let joined = selected
        .iter()
        .map(std::convert::AsRef::as_ref)
        .collect::<Vec<_>>()
        .join("\n\n");
    let markdown = if joined.is_empty() {
        // Nothing fit: a prefix of the first paragraph, prose before
        // navigation; navigation is cut only between whole links.
        let max = budget * CHARS_PER_TOKEN;
        let first = |nav: bool| {
            blocks
                .iter()
                .find(|b| b.kind == BlockKind::Paragraph && b.navigation == nav)
        };
        match first(false).or_else(|| first(true)) {
            // Inline links: cut between whole links. Reference links keep
            // the plain prefix (their definitions are not in the cut).
            Some(b) if b.navigation && b.uses.is_empty() => {
                whole_links_prefix(&b.text, max).to_string()
            }
            Some(b) => {
                let mut end = max.min(b.text.len());
                while !b.text.is_char_boundary(end) {
                    end -= 1;
                }
                b.text[..end].to_string()
            }
            None => String::new(),
        }
    } else {
        joined
    };

    let shown_tokens = estimate_tokens(&markdown);
    BudgetResult {
        markdown,
        truncated: shown_tokens < total_tokens,
        total_tokens,
        shown_tokens,
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use std::fmt::Write;

    use super::*;

    // ── estimate_tokens ───────────────────────────────────────────────────────

    #[test]
    fn estimate_tokens_rounds_up() {
        // GIVEN: a 5-char string
        // WHEN: estimating tokens
        // THEN: rounds up (5/4 → 2)
        assert_eq!(estimate_tokens("hello"), 2);
    }

    #[test]
    fn estimate_tokens_exact_multiple() {
        // GIVEN: exactly 8 chars
        // WHEN: estimating
        // THEN: 8/4 = 2
        assert_eq!(estimate_tokens("12345678"), 2);
    }

    #[test]
    fn estimate_tokens_empty_string() {
        assert_eq!(estimate_tokens(""), 0);
    }

    // ── parse_blocks ──────────────────────────────────────────────────────────

    #[test]
    fn parse_blocks_splits_on_blank_lines() {
        // GIVEN: two paragraphs separated by blank line
        let md = "First paragraph.\n\nSecond paragraph.";
        // WHEN: parsed
        let blocks = parse_blocks(md);
        // THEN: two blocks
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].kind, BlockKind::Paragraph);
        assert_eq!(blocks[1].kind, BlockKind::Paragraph);
    }

    #[test]
    fn parse_blocks_classifies_heading() {
        let blocks = parse_blocks("# Title\n\nParagraph.");
        assert_eq!(blocks[0].kind, BlockKind::Heading(1));
        assert_eq!(blocks[1].kind, BlockKind::Paragraph);
    }

    #[test]
    fn parse_blocks_classifies_h2_heading() {
        let blocks = parse_blocks("## Section");
        assert_eq!(blocks[0].kind, BlockKind::Heading(2));
    }

    #[test]
    fn parse_blocks_accumulates_fenced_code_block() {
        // GIVEN: code block spanning multiple lines with blank line inside
        let md = "```rust\nfn main() {\n    println!(\"hi\");\n}\n```";
        let blocks = parse_blocks(md);
        // THEN: single code block
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].kind, BlockKind::CodeBlock);
        assert!(blocks[0].text.contains("fn main"));
    }

    #[test]
    fn parse_blocks_classifies_table() {
        let md = "| Col1 | Col2 |\n|------|------|\n| A | B |";
        let blocks = parse_blocks(md);
        assert_eq!(blocks[0].kind, BlockKind::Table);
    }

    #[test]
    fn parse_blocks_classifies_blockquote() {
        let blocks = parse_blocks("> Wise words.");
        assert_eq!(blocks[0].kind, BlockKind::Blockquote);
    }

    #[test]
    fn parse_blocks_classifies_horizontal_rule() {
        let blocks = parse_blocks("---");
        assert_eq!(blocks[0].kind, BlockKind::HorizontalRule);
    }

    #[test]
    fn parse_blocks_classifies_list_item() {
        let blocks = parse_blocks("- First item\n- Second item");
        assert_eq!(blocks[0].kind, BlockKind::ListItem);
    }

    #[test]
    fn parse_blocks_assigns_doc_order() {
        let md = "# Title\n\n## Section\n\nParagraph.";
        let blocks = parse_blocks(md);
        for (i, block) in blocks.iter().enumerate() {
            assert_eq!(block.doc_order, i);
        }
    }

    #[test]
    fn parse_blocks_handles_tilde_fence() {
        let md = "~~~python\nprint('hi')\n~~~";
        let blocks = parse_blocks(md);
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].kind, BlockKind::CodeBlock);
    }

    /// One block per top-level element, whatever the page's newlines look
    /// like: the blocks of a page with no blank lines at all are found.
    #[test]
    fn parse_blocks_finds_blocks_without_blank_lines() {
        let md = "# Title\nfirst paragraph\n- a\n- b\n> quote";
        let kinds: Vec<_> = parse_blocks(md).into_iter().map(|b| b.kind).collect();
        assert_eq!(
            kinds,
            [
                BlockKind::Heading(1),
                BlockKind::Paragraph,
                BlockKind::ListItem,
                BlockKind::Blockquote
            ]
        );
    }

    /// A whole list is one block with the exact source slice, nested items
    /// and all, so block ranges never overlap.
    #[test]
    fn parse_blocks_takes_a_whole_list_as_one_slice() {
        let md = "- one\n  - nested\n- two\n\nafter";
        let blocks = parse_blocks(md);
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].text, "- one\n  - nested\n- two");
        assert_eq!(blocks[1].text, "after");
    }

    /// Reference definitions are not blocks, and raw HTML and front matter
    /// are atomic ones.
    #[test]
    fn parse_blocks_leaves_definitions_out_and_keeps_html_and_front_matter() {
        let md = "---\ntitle: x\n---\n\n# T\n\n<div>raw</div>\n\n[id]: /target\n\nSee [it][id].";
        let blocks = parse_blocks(md);
        let kinds: Vec<_> = blocks.iter().map(|b| b.kind.clone()).collect();
        assert_eq!(
            kinds,
            [
                BlockKind::FrontMatter,
                BlockKind::Heading(1),
                BlockKind::Html,
                BlockKind::Paragraph
            ]
        );
        assert!(blocks.iter().all(|b| !b.text.contains("/target")));
    }

    // ── assign_priorities ─────────────────────────────────────────────────────

    #[test]
    fn priority_first_heading_is_p0() {
        let blocks = parse_blocks("# Title\n\n## Section\n\nParagraph.");
        let prios = assign_priorities(&blocks);
        assert_eq!(prios[0], Priority::P0); // first heading
        assert_eq!(prios[1], Priority::P2); // second heading
        assert_eq!(prios[2], Priority::P0); // first paragraph
    }

    #[test]
    fn priority_code_block_is_p1() {
        let blocks = parse_blocks("# Title\n\nParagraph.\n\n```\ncode\n```");
        let prios = assign_priorities(&blocks);
        assert_eq!(prios[2], Priority::P1);
    }

    #[test]
    fn priority_table_is_p1() {
        let blocks = parse_blocks("# Title\n\nParagraph.\n\n| A | B |\n|---|---|\n| 1 | 2 |");
        let prios = assign_priorities(&blocks);
        assert_eq!(prios[2], Priority::P1);
    }

    #[test]
    fn priority_blockquote_is_p4() {
        let blocks = parse_blocks("# Title\n\nParagraph.\n\n> Quote");
        let prios = assign_priorities(&blocks);
        assert_eq!(prios[2], Priority::P4);
    }

    /// Navigation lines (links only) are never the lead paragraph; under a
    /// budget they are selected last, after the prose and its cut prefix,
    /// and the output keeps them where they were on the page.
    #[test]
    fn links_only_paragraphs_are_selected_last_and_stay_in_place() {
        let blocks = parse_blocks("[Home](/) | [Docs](/d)\n\nText [with](/w) a link.");
        let prios = assign_priorities(&blocks);
        assert_eq!(prios, [Priority::P4, Priority::P0]);
        // An address with parentheses is a link too.
        let none = |_: &str| false;
        let parens = "[Rust](https://e.example/Rust_(language))";
        assert!(is_links_only(parens, &none));
        assert!(!is_links_only("[a](/a) and some words", &none));
        // A lone image is content; an image inside a link is a link.
        assert!(!is_links_only("![diagram](/d.png)", &none));
        assert!(is_links_only("[![logo](/l.png)](/home)", &none));
        // A reference link counts only when the document defines its label.
        let blocks = parse_blocks("[Docs][d] | [Home][h]\n\n[d]: /docs\n[h]: /");
        assert!(blocks[0].navigation);
        assert!(!is_links_only("[Docs][missing]", &none));

        let nav = (0..60)
            .map(|i| format!("[navigation {i}](/n{i})\n\n"))
            .collect::<Vec<_>>()
            .concat();
        let article = "word ".repeat(200);
        let md = format!("T\n\n{nav}{article}");
        // A small budget: a prefix of the article, no menu.
        let small = truncate_to_budget(&md, Some(100)).markdown;
        assert!(small.contains("word word"), "{small}");
        assert!(!small.contains("[navigation"), "{small}");
        // A larger one: the article whole, then the first links that fit,
        // printed in page order (before the article, as on the page).
        let out = truncate_to_budget(&md, Some(300));
        assert!(out.truncated);
        let text = &out.markdown;
        assert!(text.contains(article.trim_end()), "{text}");
        let kept: Vec<&str> = text
            .lines()
            .filter(|l| l.starts_with("[navigation"))
            .collect();
        assert!(!kept.is_empty(), "{text}");
        let (first_link, prose) = (text.find("[navigation 0]"), text.find("word word"));
        assert!(first_link < prose, "{text}");
        for (i, line) in kept.iter().enumerate() {
            assert!(line.starts_with(&format!("[navigation {i}]")), "{text}");
        }
    }

    /// Kept links stay under their own heading, and nothing lands after a
    /// code fence that runs to the end of the page.
    #[test]
    fn kept_links_stay_under_their_heading_and_before_an_open_fence() {
        let md = format!(
            "# Downloads\n\n## Windows\n\n[win.zip](/w.zip)\n\n## Linux\n\n[linux.tar](/l.tar)\n\n{}\n\n```\ncode to the end",
            "prose ".repeat(300)
        );
        let out = truncate_to_budget(&md, Some(200)).markdown;
        if let (Some(w), Some(l)) = (out.find("[win.zip]"), out.find("## Linux")) {
            assert!(w < l, "{out}");
        }
        if let (Some(l), Some(h)) = (out.find("[linux.tar]"), out.find("## Linux")) {
            assert!(h < l, "{out}");
        }
        if let Some(fence) = out.find("```") {
            assert!(!out[fence..].contains("]("), "{out}");
        }
    }

    /// An index page (links are the content) keeps its links from the top,
    /// in order, until the budget is full.
    #[test]
    fn an_index_page_keeps_its_links_in_order() {
        // One long line of links too big for the budget: cut between links.
        let line = (0..500)
            .map(|i| format!("[link {i}](/l{i})"))
            .collect::<Vec<_>>()
            .join(" | ");
        let cut = truncate_to_budget(&line, Some(50)).markdown;
        assert!(cut.starts_with("[link 0](/l0)"), "{cut}");
        assert!(cut.ends_with(')'), "{cut}");
        // Reference links keep the plain prefix under a tiny budget.
        let refs = truncate_to_budget("[A][a] | [B][b]\n\n[a]: /a\n[b]: /b", Some(2)).markdown;
        assert!(refs.starts_with("[A]"), "{refs}");
        assert_eq!(cut.matches('[').count(), cut.matches(')').count(), "{cut}");
        let md = (0..200)
            .map(|i| format!("[Article title number {i}](https://e.example/{i})\n\n"))
            .collect::<Vec<_>>()
            .concat();
        let out = truncate_to_budget(&md, Some(300));
        assert!(out.truncated);
        let kept: Vec<&str> = out.markdown.lines().filter(|l| !l.is_empty()).collect();
        assert!(kept.len() > 10, "{}", out.markdown);
        for (i, line) in kept.iter().enumerate() {
            assert!(
                line.starts_with(&format!("[Article title number {i}]")),
                "{}",
                out.markdown
            );
        }
    }

    /// The article titles nab lists after the text (`- [title](address)`)
    /// are a list, not navigation: they keep their place and their order.
    #[test]
    fn listed_article_titles_are_not_navigation() {
        let titles = (0..5)
            .map(|i| format!("- [Listed title {i}](https://e.example/{i})\n"))
            .collect::<Vec<_>>()
            .concat();
        let md = format!(
            "# Page\n\nShort intro.\n\n{titles}\n{}",
            "tail ".repeat(400)
        );
        let out = truncate_to_budget(&md, Some(300)).markdown;
        let at_intro = out.find("Short intro.").expect("intro kept");
        let at_list = out.find("- [Listed title 0]").expect("list kept");
        assert!(at_intro < at_list, "{out}");
        assert!(out.contains("- [Listed title 4]"), "{out}");
    }

    #[test]
    fn priority_list_item_is_p3() {
        let blocks = parse_blocks("# Title\n\nParagraph.\n\n- item one");
        let prios = assign_priorities(&blocks);
        assert_eq!(prios[2], Priority::P3);
    }

    // ── truncate_to_budget ────────────────────────────────────────────────────

    #[test]
    fn no_truncation_when_max_tokens_is_none() {
        // GIVEN: content with a budget of None
        let md = "# Title\n\nShort paragraph.";
        // WHEN: truncated with None
        let result = truncate_to_budget(md, None);
        // THEN: markdown unchanged, not truncated
        assert_eq!(result.markdown, md);
        assert!(!result.truncated);
        assert_eq!(result.total_tokens, result.shown_tokens);
    }

    #[test]
    fn no_truncation_when_content_fits_in_budget() {
        let md = "# Title\n\nShort paragraph.";
        let result = truncate_to_budget(md, Some(10_000));
        assert!(!result.truncated);
        assert_eq!(result.markdown, md);
    }

    #[test]
    fn max_tokens_with_output_headroom_caps_at_eighty_percent() {
        assert_eq!(max_tokens_with_output_headroom(0), 0);
        assert_eq!(max_tokens_with_output_headroom(1), 1);
        assert_eq!(max_tokens_with_output_headroom(10), 8);
        assert_eq!(max_tokens_with_output_headroom(10_000), 8_000);
    }

    #[test]
    fn truncation_occurs_when_over_budget() {
        // GIVEN: multi-block content and a very small budget
        let md = "# Title\n\nFirst paragraph with enough text.\n\n\
                  ## Section\n\nSecond paragraph here.";
        // WHEN: budget is tiny
        let result = truncate_to_budget(md, Some(5));
        // THEN: truncated
        assert!(result.truncated);
        assert!(result.shown_tokens <= 5, "{}", result.shown_tokens);
        assert!(result.shown_tokens < result.total_tokens);
    }

    #[test]
    fn truncation_keeps_the_first_heading_when_it_fits() {
        // GIVEN: an extremely tight budget that still holds the title
        let md = "# Title\n\n".repeat(10) + "Some text.";
        let result = truncate_to_budget(&md, Some(3));
        // THEN: first heading must appear
        assert!(result.markdown.contains("# Title"));
    }

    #[test]
    fn truncation_result_fields_report_the_cut() {
        let md = "# Title\n\nFirst paragraph.\n\n## Section\n\n".to_string() + &"Word ".repeat(500);
        let result = truncate_to_budget(&md, Some(50));
        assert!(result.truncated);
        assert_eq!(result.total_tokens, estimate_tokens(&md));
        // The text carries no notice; the fields describe what it holds.
        assert!(
            !result.markdown.contains("Truncated"),
            "{}",
            result.markdown
        );
        assert_eq!(result.shown_tokens, estimate_tokens(&result.markdown));
        assert!(result.shown_tokens <= 50);
    }

    #[test]
    fn truncation_never_splits_code_block() {
        // GIVEN: code block and tiny budget
        let md = "# Title\n\nIntro.\n\n```rust\nfn main() {\n    let x = 1;\n}\n```\n\nPost text.";
        let result = truncate_to_budget(md, Some(20));
        // THEN: if code block is present, it must be complete
        if result.markdown.contains("```rust") {
            assert!(
                result.markdown.contains("fn main"),
                "code block content must be intact"
            );
            // Closing fence must also be present
            let fence_count = result.markdown.matches("```").count();
            assert!(fence_count >= 2, "opening and closing fences required");
        }
    }

    #[test]
    fn truncation_preserves_document_order_within_priority() {
        // GIVEN: multiple P3 paragraphs
        let md = "# Title\n\nFirst para.\n\nSecond para.\n\nThird para.\n\n".to_string()
            + &"a ".repeat(1000);
        let result = truncate_to_budget(&md, Some(30));
        // THEN: if second para is present, first para must also be present
        // (document order preserved within same priority)
        if result.markdown.contains("Second para") {
            assert!(result.markdown.contains("First para"));
        }
    }

    #[test]
    fn heading_cap_prevents_toc_without_content() {
        // GIVEN: 20 headings and tiny content, budget that would fit all headings
        let mut md = String::new();
        for i in 0..20 {
            write!(md, "## Section {i}\n\nParagraph {i}.\n\n").unwrap();
        }
        // WHEN: budget is such that headings would exceed 30% cap
        let result = truncate_to_budget(&md, Some(50));
        // THEN: headings don't consume more than 30% of budget
        let heading_chars: usize = result
            .markdown
            .lines()
            .filter(|l| l.starts_with("##"))
            .map(str::len)
            .sum();
        let total_content_chars = result.markdown.len();
        // Allow some slack for the truncation marker text itself
        #[allow(clippy::cast_precision_loss)]
        let heading_fraction = heading_chars as f64 / total_content_chars as f64;
        assert!(
            heading_fraction <= 0.65,
            "headings should not dominate output: {heading_fraction:.2}"
        );
    }

    #[test]
    fn empty_input_returns_empty_output() {
        let result = truncate_to_budget("", Some(100));
        assert!(!result.truncated);
        assert_eq!(result.markdown, "");
        assert_eq!(result.total_tokens, 0);
        assert_eq!(result.shown_tokens, 0);
    }

    #[test]
    fn single_block_under_budget_is_unchanged() {
        let md = "A single sentence.";
        let result = truncate_to_budget(md, Some(100));
        assert!(!result.truncated);
        assert_eq!(result.markdown, md);
    }

    #[test]
    fn single_block_exactly_at_budget_is_unchanged() {
        // GIVEN: a string of exactly budget*4 chars
        let md = "a".repeat(40);
        let tokens = estimate_tokens(&md); // 10
        let result = truncate_to_budget(&md, Some(tokens));
        assert!(!result.truncated);
    }

    #[test]
    fn default_budget_constant_is_sixteen_thousand() {
        assert_eq!(STRUCTURED_CONTENT_MAX_CHARS, 16_000);
    }

    #[test]
    fn chars_per_token_constant_is_four() {
        assert_eq!(CHARS_PER_TOKEN, 4);
    }

    #[test]
    fn code_block_gets_p1_priority_over_regular_paragraphs() {
        // GIVEN: doc with heading, paragraph, code block, another paragraph
        let md = "# Title\n\nIntro paragraph.\n\n```\ncode here\n```\n\n\
                  Regular paragraph A.\n\nRegular paragraph B.";
        // WHEN: budget is tight — can fit title + intro + code but not paragraphs
        let result = truncate_to_budget(md, Some(15));
        // THEN: code block should appear before extra paragraphs if budget allows
        // (this tests that P1 is preferred over P3)
        if result.markdown.contains("Regular paragraph A") {
            // If para A is present, code should also be (P1 > P3)
            // Note: para A may be omitted if budget is really tight
        }
        // At minimum: title (P0) is always present
        assert!(result.markdown.contains("# Title"));
    }

    #[test]
    fn total_tokens_reflects_original_not_output() {
        // GIVEN: doc where P3 paragraphs (non-first) overflow the budget
        // Title = P0, "Intro." = P0 (first paragraph), subsequent paras = P3
        let long_para = "word ".repeat(200); // 1000 chars = 250 tokens
        let md = format!("# Title\n\nIntro.\n\n{long_para}\n\n{long_para}");
        let total_before = estimate_tokens(&md);
        // WHEN: budget is small enough that the P3 long paragraphs are excluded
        let result = truncate_to_budget(&md, Some(10));
        // THEN: total reflects the original, shown is less
        assert_eq!(result.total_tokens, total_before);
        assert!(result.shown_tokens < result.total_tokens);
    }

    #[test]
    fn shown_tokens_counts_the_text_that_comes_back() {
        let md = "# Title\n\nFirst paragraph.\n\n".to_string() + &"word ".repeat(300);
        let result = truncate_to_budget(&md, Some(20));
        assert!(result.truncated);
        assert_eq!(result.shown_tokens, estimate_tokens(&result.markdown));
    }

    /// Regression: a single oversized block must not strand most of the budget.
    ///
    /// Mirrors a real article (block profile ~[253, 279, 58, 252, 3251] tokens):
    /// the greedy pass dropped the 3251-token tail whole, showing 842 of 3600.
    #[test]
    fn fills_leftover_budget_when_one_block_is_oversized() {
        let para = |n: usize| "lorem ipsum dolor ".repeat(n);
        let big = (0..50)
            .map(|i| "lorem ipsum dolor ".repeat(5 + i % 20))
            .collect::<Vec<_>>()
            .join("\n");
        let doc = format!(
            "{}\n\n```\n{}\n```\n\n{}\n\n```\n{}\n```\n\n{}",
            para(56),
            para(62),
            para(13),
            para(56),
            big
        );
        let budget = 3600;

        let result = truncate_to_budget(&doc, Some(budget));

        assert!(result.truncated, "fixture must exceed the budget");
        // NAB.MCP.1 (amended): >= 3400 of the 3600-token budget, i.e. >= 94%.
        assert!(
            result.shown_tokens * 100 / budget >= 94,
            "showed {} of {budget} tokens ({}%)",
            result.shown_tokens,
            result.shown_tokens * 100 / budget
        );
        assert!(
            estimate_tokens(&result.markdown) <= budget,
            "output {} exceeds budget {budget}",
            estimate_tokens(&result.markdown)
        );
        // The splice does not leave the document inside a code fence.
        assert_eq!(
            result.markdown.matches("```").count() % 2,
            0,
            "code fences must stay balanced around a spliced prefix"
        );
    }

    #[test]
    fn fill_pass_never_splices_a_code_block() {
        // GIVEN: a short paragraph plus a code block far too large to fit, so
        // the fill pass has a large leftover budget and only the code block to
        // spend it on.
        let md = format!(
            "Intro paragraph.\n\n```rust\n{}\n```",
            (0..40)
                .map(|i| format!("    let x{i} = {i};"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        let budget = 120;
        assert!(
            estimate_tokens(&md) > budget,
            "fixture must exceed the budget"
        );

        let result = truncate_to_budget(&md, Some(budget));

        // THEN: no half-open fence.  Without the allowlist the fill pass splices
        // a prefix starting with ``` and never reaching the closing fence, which
        // swallows the truncation footer into a code block.
        assert!(result.truncated);
        assert_eq!(
            result.markdown.matches("```").count() % 2,
            0,
            "unbalanced fence in output: {}",
            result.markdown
        );
    }

    #[test]
    fn fill_extends_past_a_short_first_line() {
        // GIVEN: a paragraph whose first line is a few characters and whose
        // second line is thousands of words.  Taking whole lines alone spends
        // ~11 characters of a ~14,000-character allowance.
        let doc = format!("Intro.\n\nBrief lead.\n{}", "word ".repeat(4000));
        let budget = 3600;
        assert!(
            estimate_tokens(&doc) > budget,
            "fixture must exceed the budget"
        );

        let result = truncate_to_budget(&doc, Some(budget));

        // THEN: the word extension fills the rest.  Without it the body is the
        // two short lines and the budget is stranded.
        assert!(
            result.shown_tokens * 100 / budget >= 94,
            "showed {} of {budget} tokens ({}%)",
            result.shown_tokens,
            result.shown_tokens * 100 / budget
        );
    }

    #[test]
    fn fill_never_leaves_an_html_comment_open() {
        // GIVEN: a paragraph that opens an HTML comment early and closes it far
        // past any prefix the fill pass could take.
        let doc = format!(
            "Intro.\n\n{}<!-- {}--> tail",
            "word ".repeat(10),
            "hidden ".repeat(2000)
        );
        let budget = 100;
        assert!(
            estimate_tokens(&doc) > budget,
            "fixture must exceed the budget"
        );

        let result = truncate_to_budget(&doc, Some(budget));

        // THEN: nothing is spliced with a dangling `<!--`.  A renderer that
        // passes raw HTML through would otherwise swallow the footer and every
        // later block into the comment.
        assert_eq!(
            result.markdown.matches("<!--").count(),
            result.markdown.matches("-->").count(),
            "unbalanced HTML comment in output: {}",
            result.markdown
        );
        assert!(result.truncated);
    }

    #[test]
    fn fill_accounts_for_separators_between_selected_blocks() {
        // GIVEN: enough tiny blocks that the `\n\n` joins are a third of the
        // budget, plus an oversized tail for the fill pass to spend on.
        let doc = format!(
            "{}\n\n{}",
            vec!["abcd"; 50].join("\n\n"),
            "lorem ipsum dolor ".repeat(500)
        );
        let budget = 100;

        let result = truncate_to_budget(&doc, Some(budget));

        // THEN: the assembled content honours the budget.  Counting only block
        // tokens leaves the 49 separators unpaid for and the fill pass spends
        // them a second time.
        assert!(result.truncated, "fixture must exceed the budget");
        assert!(
            estimate_tokens(&result.markdown) <= budget,
            "output {} exceeds budget {budget}",
            estimate_tokens(&result.markdown)
        );
        // ...and reserving for them must not disable the fill outright: charging
        // a whole token per two-character join would strand a quarter of it.
        assert!(
            result.shown_tokens * 100 / budget >= 90,
            "showed {} of {budget} tokens ({}%)",
            result.shown_tokens,
            result.shown_tokens * 100 / budget
        );
    }

    #[test]
    fn fill_never_cuts_inside_a_fence_longer_than_three_markers() {
        // A six-backtick fence is how CommonMark lets a code block hold a
        // three-backtick run, and it contains the three-backtick substring
        // twice — so a substring parity check reads it as closed while open.
        let doc = "# Title\n\nIntro paragraph of ordinary prose.\n\n> Quoting the docs:\n>\n> ``````markdown\n> Fence a snippet like this:\n>\n> ```rust\n> fn main() {}\n> ```\n> ``````\n>\n> ...and that is the whole example.\n";

        for budget in 20..=80 {
            let result = truncate_to_budget(doc, Some(budget));
            assert!(
                result.markdown.contains("# Title"),
                "the title fits and is missing at budget {budget}"
            );
            assert!(
                only_source_blocks_or_a_paragraph_prefix(doc, &result.markdown),
                "a block was cut at budget {budget}:\n{}",
                result.markdown
            );
        }
    }

    /// True when every block of `out` is a whole top-level block of `doc`, or
    /// a prefix of one of its paragraphs: output is verbatim source blocks
    /// plus at most one paragraph prefix.
    fn only_source_blocks_or_a_paragraph_prefix(doc: &str, out: &str) -> bool {
        let source = parse_blocks(doc);
        parse_blocks(out).iter().all(|b| {
            source.iter().any(|s| {
                s.kind == b.kind
                    && (s.text == b.text
                        || (s.kind == BlockKind::Paragraph && s.text.starts_with(&b.text)))
            })
        })
    }

    #[test]
    fn fill_never_cuts_inside_a_fence_nested_in_a_blockquote() {
        // A blockquote that carries a fenced code block is kept whole or
        // dropped whole, at every budget.
        let doc = "# Title\n\nIntro paragraph of ordinary prose.\n\n> Quoting the docs:\n>\n> ```rust\n> fn main() {\n>     println!(\"hello world from the example\");\n>     println!(\"a second line of the example\");\n> }\n> ```\n>\n> ...and that is the whole example.\n";

        for budget in 10..=80 {
            let result = truncate_to_budget(doc, Some(budget));
            assert!(
                result.markdown.contains("# Title"),
                "the title fits and is missing at budget {budget}"
            );
            assert!(
                only_source_blocks_or_a_paragraph_prefix(doc, &result.markdown),
                "a block was cut at budget {budget}:\n{}",
                result.markdown
            );
        }
    }

    /// MIK-11379: `[id]: /aaa... extra` is a paragraph, but its prefix
    /// `[id]: /aaa...` is a link reference definition. A cut must never turn
    /// one block kind into another, so that prefix is refused.
    #[test]
    fn a_cut_never_turns_a_paragraph_into_a_definition() {
        let url = format!("/{}", "a".repeat(70));
        let text = format!("[id]: {url} extra and some more words after it");
        let definition = format!("[id]: {url}");

        let cut = split_prefix(&text, 20, "");

        assert_ne!(cut.as_deref(), Some(definition.as_str()), "{cut:?}");
    }

    /// Generated documents at every small budget: a cut output always fits
    /// the budget (separators included) and nothing panics on multibyte text,
    /// CRLF line ends or tab-indented code.
    #[test]
    fn generated_documents_always_fit_their_budget() {
        let fragments = [
            "# Heading ünïcode ✓",
            "Plain paragraph with several words in it, 日本語 included.",
            "- item one\n- item two\n  - nested item",
            "1. first\n2. second",
            "> a quoted line\n> and another",
            "```rust\nfn main() {\n\n    println!(\"hi\");\n}\n```",
            "| a | b |\n|---|---|\n| 1 | 2 |",
            "<div>raw html</div>",
            "[ref]: /somewhere \"Title\"",
            "***",
            "Line one\r\nline two\r\nline three",
            "\tindented code\n\tmore code",
        ];
        let mut state = 0x2545_f491_4f6c_dd1d_u64;
        let mut next = move || {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (state >> 33) as usize
        };
        for _ in 0..60 {
            let count = 3 + next() % 10;
            let doc = (0..count)
                .map(|_| fragments[next() % fragments.len()])
                .collect::<Vec<_>>()
                .join("\n\n");
            for budget in [1, 2, 5, 9, 20, 40] {
                let result = truncate_to_budget(&doc, Some(budget));
                if result.truncated {
                    assert!(
                        estimate_tokens(&result.markdown) <= budget,
                        "budget {budget}, output {:?} from {doc:?}",
                        result.markdown
                    );
                }
            }
        }
    }

    /// A lone atomic block over the budget is dropped whole: the body is empty
    /// and the counts still say what was cut. A prefix of it would leave a
    /// fence open.
    #[test]
    fn an_oversized_atomic_block_alone_gives_an_empty_body() {
        let md = format!("```\n{}```", "x = 1;\n".repeat(200));
        let result = truncate_to_budget(&md, Some(20));
        assert!(result.truncated);
        assert_eq!(result.markdown, "");
        assert_eq!(result.shown_tokens, 0);
        assert!(result.total_tokens > 20);
    }

    /// A body with no block structure (one giant blob) is one paragraph, and a
    /// prefix of it within the budget is the whole output.
    #[test]
    fn a_structureless_body_gets_a_prefix_within_the_budget() {
        let md = "x".repeat(4_000);
        let result = truncate_to_budget(&md, Some(20));
        assert!(result.truncated);
        assert_eq!(result.markdown.len(), 80);
        assert_eq!(result.shown_tokens, 20);
    }

    /// A cut never lands inside a link: the longest cut that fits would end
    /// after `[one`, so it is refused and the cut before the link is taken.
    #[test]
    fn a_cut_never_splits_a_link() {
        let text = format!(
            "{}[one two three four](https://example.com/a) and more words after the link",
            "start ".repeat(12)
        );

        let cut = split_prefix(&text, 20, "").expect("a cut before the link");

        assert!(!cut.contains("[one"), "{cut:?}");
        assert!(cut.ends_with("start"), "{cut:?}");
    }

    /// Seat finding 4: with its definition, `[one two three four][id]` is a
    /// link and a cut never lands inside its label. Without the definition the
    /// parser does not see a link, which is the document's own view only when
    /// no definition exists.
    #[test]
    fn a_cut_never_splits_a_reference_link() {
        let text = format!(
            "{}[one two three four][id] and more words after the link",
            "start ".repeat(12)
        );

        let cut = split_prefix(&text, 20, "[id]: https://example.com/a").expect("a cut");

        assert!(!cut.contains("[one"), "{cut:?}");
        assert!(cut.ends_with("start"), "{cut:?}");
    }

    /// MIK-11379 seat finding B: a kept link brings its reference definition
    /// along, as one block at the end, and a block whose definition cannot fit
    /// is skipped rather than left with a dead link.
    #[test]
    fn a_kept_reference_link_keeps_its_definition() {
        let filler = "unrelated words that fill the document out. ".repeat(40);
        let doc = format!(
            "# T\n\nSee [the docs][id] for details.\n\n{filler}\n\n[id]: /target \"Title\"\n\n[other]: /unused"
        );

        let result = truncate_to_budget(&doc, Some(40));

        assert!(result.truncated);
        assert!(
            result.markdown.contains("[the docs][id]"),
            "{:?}",
            result.markdown
        );
        assert!(
            result.markdown.ends_with("[id]: /target \"Title\""),
            "{:?}",
            result.markdown
        );
        assert!(
            !result.markdown.contains("/unused"),
            "{:?}",
            result.markdown
        );
        assert!(estimate_tokens(&result.markdown) <= 40);
    }

    /// MIK-11434 (seat finding 3a of PR 580): a fence left open at the end of
    /// the document is kept as the last block; the definitions its page
    /// needs must not be appended inside it, where they would read as code.
    #[test]
    fn definitions_go_before_a_kept_unterminated_fence() {
        let filler = "unrelated words that fill the document out. ".repeat(40);
        let doc =
            format!("# T\n\nSee [the docs][id].\n\n{filler}\n\n[id]: /target\n\n```\ncode line\n");

        let result = truncate_to_budget(&doc, Some(40));

        assert!(result.truncated);
        let definition = result
            .markdown
            .find("[id]: /target")
            .expect("definition kept");
        let fence = result.markdown.find("```").expect("fence kept");
        assert!(
            definition < fence,
            "the definition sits inside the open fence: {:?}",
            result.markdown
        );
        assert!(estimate_tokens(&result.markdown) <= 40);
    }

    #[test]
    fn a_block_whose_definition_cannot_fit_is_skipped() {
        let long_target = "a".repeat(100);
        let doc = format!(
            "# T\n\nSee [x][id].\n\n{}\n\n[id]: /{long_target}",
            "other words here ".repeat(30)
        );

        // 8 tokens hold `# T` and `See [x][id].` but not the 104-byte definition.
        let result = truncate_to_budget(&doc, Some(8));

        assert!(
            !result.markdown.contains("[x][id]"),
            "{:?}",
            result.markdown
        );
    }

    /// MIK-11379 seat finding N: a title that does not fit is shown as the
    /// parser's text, so a setext underline, `#` markers and emphasis marks
    /// never appear as escaped text, and punctuation is escaped.
    #[test]
    fn a_title_cut_takes_the_parsers_text_not_the_markup() {
        assert_eq!(
            title_cut("Long setext title words\n=======", 100).as_deref(),
            Some("Long setext title words")
        );
        assert_eq!(
            title_cut("# A **bold** [link](https://x.example/y) title", 100).as_deref(),
            Some("A bold link title")
        );
        assert_eq!(
            title_cut("## Wait: really? (yes)", 100).as_deref(),
            Some("Wait\\: really\\? \\(yes\\)")
        );
        // Cut before escaping, within the room: 6 bytes hold `Setext`.
        assert_eq!(
            title_cut("Setext title\n=====", 6).as_deref(),
            Some("Setext")
        );
        assert_eq!(title_cut("# Title", 0), None);
    }

    #[test]
    fn structured_document_under_budget_is_byte_identical() {
        // GIVEN: every block kind the fill pass could otherwise touch, all of it
        // comfortably under budget.
        let md = "---\ntitle: Front matter\n---\n\n# Heading\n\nA paragraph with a [link](/docs/guide).\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\n- item one\n- item two\n\n> quoted line\n\n```rust\nfn main() {}\n```\n\n***\n\nTrailing paragraph.";

        let result = truncate_to_budget(md, Some(10_000));

        // THEN: the untruncated fast path returns the input unchanged, byte for
        // byte, without parsing blocks or running the fill pass.
        assert!(!result.truncated);
        assert_eq!(result.markdown, md);
        assert_eq!(result.shown_tokens, result.total_tokens);
    }
}
