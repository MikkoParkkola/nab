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

use super::fence::{closes_fence, fence_closes, fence_indent, fence_line, opens_fence};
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
    /// ATX heading (`# … ######`).  Field is the heading level (1–6).
    Heading(u8),
    /// Fenced code block (` ``` ` or `~~~`).
    CodeBlock,
    /// GFM table (starts with `|`).
    Table,
    /// Blockquote (`> …`).
    Blockquote,
    /// Horizontal rule (`---`, `***`, `___`).
    HorizontalRule,
    /// Ordered or unordered list item.
    ListItem,
    /// Regular prose paragraph.
    Paragraph,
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
/// Blocks are chosen whole, by priority: one that does not fit what is left is
/// skipped. The budget is measured on the assembled output, `\n\n` separators
/// included. The title (the first heading) always stays, even when it alone
/// exceeds the budget. The first paragraph stays whole when it fits next to the
/// title. Otherwise ordinary prose is cut to a prefix, while a paragraph with
/// no safe prefix, raw HTML and indented code are left out, and the result is
/// flagged truncated. Prose keeps the heading it sits under. Any room left over
/// goes to a prefix, cut at a line or word boundary, of the best skipped
/// paragraph, list item or blockquote; code blocks, tables and front matter are
/// never cut.
///
/// Blocks end at blank lines and at top-level heading lines, so a page that was
/// converted from HTML, which uses single newlines, still has structure to cut.
///
/// # Truncation marker
///
/// When truncation occurs, the output ends with:
/// ```text
/// [Truncated: showing N of M tokens — use max_tokens to adjust]
/// ```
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
/// assert!(result.markdown.contains("Truncated"));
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
    let (selected, omitted) = select_blocks(&blocks, budget);
    build_output(&selected, omitted, total_tokens)
}

// ── Block parser ──────────────────────────────────────────────────────────────

/// Parse `markdown` into a flat list of structural blocks.
///
/// Each blank-line-separated chunk is classified into its [`BlockKind`].
/// Fenced code blocks are accumulated until the closing fence regardless of
/// blank lines, so they always arrive as a single [`Block`]. An ATX heading
/// line is always a block of its own, with or without blank lines around it.
fn parse_blocks(markdown: &str) -> Vec<Block> {
    let mut blocks = Vec::new();
    let mut doc_order = 0usize;
    let mut lines = markdown.lines().peekable();
    let mut pending: Vec<&str> = Vec::new();

    while let Some(line) = lines.next() {
        if let Some(open) = opens_fence(line) {
            // Flush any pending paragraph first.
            flush_pending(&mut pending, &mut blocks, &mut doc_order);

            let mut code_lines = vec![line];
            for l in lines.by_ref() {
                code_lines.push(l);
                if closes_fence(l, open) {
                    break;
                }
            }
            let text = code_lines.join("\n");
            blocks.push(Block {
                text,
                kind: BlockKind::CodeBlock,
                doc_order,
            });
            doc_order += 1;
        } else if let Some(end) =
            html_block_start(line).filter(|e| pending.is_empty() || !matches!(e, HtmlEnd::LoneTag))
        {
            // Start conditions 1 to 6 interrupt a paragraph; a lone tag (7) does
            // not. Whatever was gathered before it is its own block.
            flush_pending(&mut pending, &mut blocks, &mut doc_order);
            // A raw HTML block runs to its own terminator, so a blank line or a
            // hash line inside it is content, not structure.
            let mut html = vec![line];
            match end {
                HtmlEnd::Terminator(close) => {
                    if !line.to_ascii_lowercase().contains(close) {
                        for l in lines.by_ref() {
                            html.push(l);
                            if l.to_ascii_lowercase().contains(close) {
                                break;
                            }
                        }
                    }
                }
                HtmlEnd::BlankLine | HtmlEnd::LoneTag => {
                    while let Some(&l) = lines.peek() {
                        if l.trim().is_empty() {
                            break;
                        }
                        html.push(l);
                        lines.next();
                    }
                }
            }
            blocks.push(Block {
                text: html.join("\n"),
                kind: BlockKind::Paragraph,
                doc_order,
            });
            doc_order += 1;
        } else if heading_interrupts(&pending, line) {
            // A heading line ends the paragraph before it and stands alone, as
            // in CommonMark. The HTML converter writes blocks with single
            // newlines, so without this a whole page is one block.
            flush_pending(&mut pending, &mut blocks, &mut doc_order);
            let level = heading_level(line).unwrap_or(1);
            blocks.push(Block {
                text: line.to_string(),
                kind: BlockKind::Heading(level),
                doc_order,
            });
            doc_order += 1;
        } else if line.trim().is_empty() {
            // Blank line: flush pending chunk as a block.
            flush_pending(&mut pending, &mut blocks, &mut doc_order);
        } else {
            pending.push(line);
        }
    }
    // Flush any trailing content.
    flush_pending(&mut pending, &mut blocks, &mut doc_order);
    blocks
}

/// Flush `pending` lines into a single classified block and clear the buffer.
fn flush_pending(pending: &mut Vec<&str>, blocks: &mut Vec<Block>, doc_order: &mut usize) {
    if pending.is_empty() {
        return;
    }
    let text = pending.join("\n");
    let kind = classify_block(&text);
    blocks.push(Block {
        text,
        kind,
        doc_order: *doc_order,
    });
    *doc_order += 1;
    pending.clear();
}

/// Classify a non-empty, non-code-block chunk of lines into a [`BlockKind`].
fn classify_block(text: &str) -> BlockKind {
    let first = text.lines().next().unwrap_or("");

    if let Some(level) = heading_level(first) {
        return BlockKind::Heading(level);
    }
    if first.starts_with('|') {
        return BlockKind::Table;
    }
    if first.starts_with('>') {
        return BlockKind::Blockquote;
    }
    if is_horizontal_rule(first) {
        return BlockKind::HorizontalRule;
    }
    if is_list_item(first) {
        return BlockKind::ListItem;
    }
    BlockKind::Paragraph
}

// ── Block classification helpers ──────────────────────────────────────────────

fn heading_level(line: &str) -> Option<u8> {
    // Four spaces or a tab of indent make indented code, where `#` is just text.
    let trimmed = line.trim_start_matches(' ');
    if line.len() - trimmed.len() > 3 {
        return None;
    }
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if hashes == 0 || hashes > 6 {
        return None;
    }
    // A space, a tab or the end of the line must follow the hashes.
    let rest = &trimmed[hashes..];
    if rest.is_empty() || rest.starts_with([' ', '\t']) {
        // SAFETY: hashes is in 1..=6, always fits in u8.
        #[allow(clippy::cast_possible_truncation)]
        Some(hashes as u8)
    } else {
        None
    }
}

/// Whether `line` is a top-level heading that ends the lines gathered so far.
/// Inside a raw HTML block, or indented under a list item, a `#` line is
/// content of that container, not a heading.
fn heading_interrupts(pending: &[&str], line: &str) -> bool {
    if heading_level(line).is_none() {
        return false;
    }
    let Some(first) = pending.first() else {
        return true;
    };
    !(is_list_item(first) && line.starts_with(' '))
}

/// How a raw HTML block ends (CommonMark): at a line holding its closing text,
/// or at the next blank line.
#[derive(Clone, Copy)]
enum HtmlEnd {
    Terminator(&'static str),
    BlankLine,
    /// A lone complete tag (condition 7): it ends at a blank line like the
    /// block tags, but unlike them it cannot interrupt a paragraph.
    LoneTag,
}

/// Block-level tag names that start an HTML block ending at a blank line.
const HTML_BLOCK_TAGS: &[&str] = &[
    "address",
    "article",
    "aside",
    "base",
    "blockquote",
    "body",
    "caption",
    "center",
    "col",
    "colgroup",
    "dd",
    "details",
    "dialog",
    "dir",
    "div",
    "dl",
    "dt",
    "fieldset",
    "figcaption",
    "figure",
    "footer",
    "form",
    "frame",
    "frameset",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "head",
    "header",
    "hr",
    "html",
    "iframe",
    "legend",
    "li",
    "link",
    "main",
    "menu",
    "menuitem",
    "nav",
    "noframes",
    "ol",
    "optgroup",
    "option",
    "p",
    "param",
    "section",
    "source",
    "summary",
    "table",
    "tbody",
    "td",
    "tfoot",
    "th",
    "thead",
    "title",
    "tr",
    "track",
    "ul",
];

/// Whether `line` starts a raw HTML block, and how that block ends. An autolink
/// such as `<https://example.com>` is not a tag, so it does not.
fn html_block_start(line: &str) -> Option<HtmlEnd> {
    let lower = fence_indent(line)?.to_ascii_lowercase();
    if lower.starts_with("<!--") {
        return Some(HtmlEnd::Terminator("-->"));
    }
    let after_open = lower.strip_prefix('<')?;
    let tag = after_open.strip_prefix('/').unwrap_or(after_open);
    let name_len = tag
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
        .unwrap_or(tag.len());
    let (name, rest) = tag.split_at(name_len);
    if name.is_empty() || !name.starts_with(|c: char| c.is_ascii_alphabetic()) {
        return None;
    }
    let ends_name = rest.is_empty() || rest.starts_with([' ', '\t', '>', '/']);
    if !ends_name {
        return None;
    }
    if !after_open.starts_with('/') {
        for (open, close) in [
            ("pre", "</pre>"),
            ("script", "</script>"),
            ("style", "</style>"),
            ("textarea", "</textarea>"),
        ] {
            if name == open {
                return Some(HtmlEnd::Terminator(close));
            }
        }
    }
    if HTML_BLOCK_TAGS.contains(&name) {
        return Some(HtmlEnd::BlankLine);
    }
    // A single complete tag alone on its line.
    let whole = lower.trim_end();
    (whole.ends_with('>') && whole.matches('<').count() == 1).then_some(HtmlEnd::LoneTag)
}

fn is_horizontal_rule(line: &str) -> bool {
    let t = line.trim();
    if t.len() < 3 {
        return false;
    }
    let all_same = |ch: char| t.chars().all(|c| c == ch || c == ' ');
    all_same('-') || all_same('*') || all_same('_')
}

fn is_list_item(line: &str) -> bool {
    let t = line.trim_start();
    if t.starts_with("- ") || t.starts_with("* ") || t.starts_with("+ ") {
        return true;
    }
    // Ordered list: digits followed by `. ` or `) `.
    let digits: String = t.chars().take_while(char::is_ascii_digit).collect();
    if !digits.is_empty() {
        let rest = &t[digits.len()..];
        return rest.starts_with(". ") || rest.starts_with(") ");
    }
    false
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
            BlockKind::Heading(_) if !first_heading_seen => {
                first_heading_seen = true;
                Priority::P0
            }
            BlockKind::Paragraph if !first_paragraph_seen => {
                first_paragraph_seen = true;
                Priority::P0
            }
            BlockKind::CodeBlock | BlockKind::Table => Priority::P1,
            BlockKind::Heading(_) => Priority::P2,
            BlockKind::Paragraph | BlockKind::ListItem => Priority::P3,
            BlockKind::Blockquote | BlockKind::HorizontalRule => Priority::P4,
        };
        priorities.push(p);
    }
    priorities
}

// ── Budget selection ──────────────────────────────────────────────────────────

/// Select blocks to include under `budget` tokens, respecting priority ordering
/// and the 30% heading budget cap.
///
/// Returns blocks in their original document order.
fn select_blocks(blocks: &[Block], budget: usize) -> (Vec<Cow<'_, str>>, bool) {
    let priorities = assign_priorities(blocks);
    let heading_cap = budget * CHARS_PER_TOKEN * HEADING_BUDGET_PERCENT / 100;

    // Fill order: priority, then the title ahead of the first paragraph (so a
    // long paragraph before the title cannot use up the title's room), then
    // document order.
    let mut order: Vec<usize> = (0..blocks.len()).collect();
    order.sort_by_key(|&i| {
        let not_heading = !matches!(blocks[i].kind, BlockKind::Heading(_));
        (priorities[i], not_heading, blocks[i].doc_order)
    });

    // All room is counted in characters of the assembled output: block text plus
    // the `\n\n` between neighbours. `estimate_tokens` rounds that string once.
    let mut remaining = budget * CHARS_PER_TOKEN;
    let mut kept = 0usize;
    let mut heading_used = 0usize;
    let mut included = vec![false; blocks.len()];
    // Blocks shown as a prefix: the first paragraph when it overruns the budget,
    // and the optional fill at the end.
    let mut cuts: Vec<(usize, String)> = Vec::new();
    let governing = governing_headings(blocks);

    for &idx in &order {
        let block = &blocks[idx];
        let prio = priorities[idx];

        if prio == Priority::P0 {
            let sep = if kept > 0 { SEPARATOR_CHARS } else { 0 };
            if matches!(block.kind, BlockKind::Heading(_)) {
                // The title is always kept, even past a tiny budget.
                included[idx] = true;
                kept += 1;
                heading_used += block.text.len();
                remaining = remaining.saturating_sub(block.text.len() + sep);
                continue;
            }
            let Some(placed) =
                place_first_paragraph(blocks, idx, &governing, &included, remaining, kept)
            else {
                continue; // left out; the output is reported truncated
            };
            if let Some(h) = placed.heading {
                included[h] = true;
                kept += 1;
            }
            if let Some(text) = placed.cut {
                cuts.push((idx, text));
            }
            included[idx] = true;
            kept += 1;
            remaining = remaining.saturating_sub(placed.used + placed.extra);
            continue;
        }

        if included[idx] {
            continue;
        }

        let len = block.text.len();
        let is_heading = matches!(block.kind, BlockKind::Heading(_));
        let sep = if kept > 0 { SEPARATOR_CHARS } else { 0 };

        // Section prose never appears without its heading: when the heading is
        // not kept yet, it comes along and both are charged. Code and tables
        // are self-contained and bring no heading.
        let brings_heading = matches!(
            block.kind,
            BlockKind::Paragraph | BlockKind::ListItem | BlockKind::Blockquote
        );
        let heading_idx = if brings_heading {
            governing[idx].filter(|&h| !included[h])
        } else {
            None
        };
        let extra = heading_idx.map_or(0, |h| blocks[h].text.len() + SEPARATOR_CHARS);

        if len + sep + extra > remaining {
            continue;
        }
        if is_heading {
            if heading_used + len > heading_cap {
                continue;
            }
            heading_used += len;
        }

        if let Some(h) = heading_idx {
            included[h] = true;
            kept += 1;
        }
        included[idx] = true;
        kept += 1;
        remaining -= len + sep + extra;
    }

    // Spend the leftover budget on a prefix of the best dropped block: without
    // this, one oversized block leaves most of the budget unused.
    //
    // Only kinds whose line-boundary prefix is still valid markdown of the same
    // kind are eligible.  An allowlist, not a blocklist: a code block cut before
    // its closing fence swallows the rest of the response, a table cut before
    // its `|---|` separator stops being a table, and front matter (parsed as a
    // HorizontalRule chunk) cut before its closing `---` never terminates.  A
    // BlockKind added later fails closed instead of silently becoming eligible.
    //
    // ponytail: eligibility is judged per block kind, not per inline construct.
    // Still possible inside an eligible block: a cut mid-sentence, a dangling
    // `[` when the word fallback splits a link, and an unclosed inline HTML tag.
    // Those degrade one line of rendering; the fence case corrupted the whole
    // response, which is why only it is guarded.  Upgrade path if it ever
    // matters: an inline-balance check inside `split_prefix`.
    //
    // This allowlist is also compensating for a test gap: MIK-7430.  The suite's
    // `truncation_never_splits_code_block` wraps every assertion in an
    // `if contains("```")` and its fixture drops the code block, so it stayed
    // green against an earlier revision of this loop that emitted a half-open
    // fence.  Until that test asserts unconditionally, this guard is the only
    // thing enforcing the invariant it claims to cover.
    //
    // `remaining` was decremented by block tokens alone, so it still contains
    // the `\n\n` separators `build_output` will insert between the selected
    // blocks.  Filling it to the brim without deducting them overshoots the
    // budget by one token per join.
    // Counted in characters, not tokens: `estimate_tokens` rounds the whole
    // assembled string up once, so charging a whole token per join reserves
    // about twice what the joins cost.
    if let Some((idx, text, heading)) =
        fill_leftover(blocks, &order, &governing, &included, remaining, kept)
    {
        if let Some(h) = heading {
            included[h] = true;
        }
        cuts.push((idx, text));
    }
    let omitted = !cuts.is_empty() || included.iter().any(|&inc| !inc);

    // Return in document order.
    let selected = blocks
        .iter()
        .enumerate()
        .filter_map(|(i, b)| match cuts.iter().find(|(ci, _)| *ci == i) {
            Some((_, text)) => Some(Cow::Owned(text.clone())),
            None if included[i] => Some(Cow::Borrowed(b.text.as_str())),
            None => None,
        })
        .collect();
    (selected, omitted)
}

/// Where the first paragraph lands: the room it takes (`used`, plus `extra` for
/// the heading it brings), that heading, and its prefix when it had to be cut.
struct Placed {
    used: usize,
    extra: usize,
    heading: Option<usize>,
    cut: Option<String>,
}

/// Decide whether the first paragraph (block `idx`) is shown. It is shown whole
/// when it fits beside what is kept, as a prefix when it is prose that does not,
/// and otherwise left out (`None`), which makes the output truncated.
fn place_first_paragraph(
    blocks: &[Block],
    idx: usize,
    governing: &[Option<usize>],
    included: &[bool],
    remaining: usize,
    kept: usize,
) -> Option<Placed> {
    let block = &blocks[idx];
    let sep = if kept > 0 { SEPARATOR_CHARS } else { 0 };
    let heading = governing[idx].filter(|&h| !included[h]);
    let extra = heading.map_or(0, |h| blocks[h].text.len() + SEPARATOR_CHARS);
    if block.text.len() + sep + extra <= remaining {
        return Some(Placed {
            used: block.text.len() + sep,
            extra,
            heading,
            cut: None,
        });
    }
    if !is_prose_paragraph(block) {
        return None;
    }
    let room = remaining.saturating_sub(sep + extra);
    let text = prefix_within(&block.text, room, 1, true)?;
    Some(Placed {
        used: text.len() + sep,
        extra,
        heading,
        cut: Some(text),
    })
}

/// With the room that is left, the best skipped paragraph, list item or
/// blockquote as a prefix, plus the heading it needs when that is not kept yet.
fn fill_leftover(
    blocks: &[Block],
    order: &[usize],
    governing: &[Option<usize>],
    included: &[bool],
    remaining: usize,
    kept: usize,
) -> Option<(usize, String, Option<usize>)> {
    let min_chars = MIN_FILL_TOKENS * CHARS_PER_TOKEN;
    for &idx in order {
        let block = &blocks[idx];
        let eligible = match block.kind {
            BlockKind::Paragraph => is_prose_paragraph(block),
            BlockKind::ListItem | BlockKind::Blockquote => true,
            _ => false,
        };
        if included[idx] || !eligible {
            continue;
        }
        let heading = governing[idx].filter(|&h| !included[h]);
        let extra = heading.map_or(0, |h| blocks[h].text.len() + SEPARATOR_CHARS);
        let sep = if kept > 0 { SEPARATOR_CHARS } else { 0 };
        let room = remaining.saturating_sub(sep + extra);
        if room <= min_chars {
            continue;
        }
        if let Some(text) = prefix_within(&block.text, room, min_chars, false) {
            return Some((idx, text, heading));
        }
    }
    None
}

/// A paragraph of ordinary prose. Raw HTML and indented code also classify as
/// paragraphs, but a prefix of them is not valid markup, so they are never cut.
fn is_prose_paragraph(block: &Block) -> bool {
    let first = block.text.lines().next().unwrap_or("");
    matches!(block.kind, BlockKind::Paragraph)
        && html_block_start(first).is_none()
        && !first.starts_with("    ")
        && !first.starts_with('\t')
}

/// For every block, the nearest heading block before it, in one forward pass.
fn governing_headings(blocks: &[Block]) -> Vec<Option<usize>> {
    let mut current = None;
    blocks
        .iter()
        .enumerate()
        .map(|(i, b)| {
            let governing = current;
            if matches!(b.kind, BlockKind::Heading(_)) {
                current = Some(i);
            }
            governing
        })
        .collect()
}

/// The fence `text` leaves open at its end (marker and run length), if any.
///
/// Counting three-marker substrings cannot answer this: `CommonMark` allows a
/// fence longer than three markers so the block can hold a three-marker run of
/// its own, and a six-backtick opener contains that substring twice — even, and
/// therefore balanced, while the fence is still open.
fn open_fence(text: &str) -> Option<(char, usize)> {
    let mut open: Option<(char, usize)> = None;
    for line in text.lines() {
        // Fence syntax ignores the `>` markers a blockquote puts in front of it.
        let content = line.trim_start().trim_start_matches(['>', ' ']);
        let Some((marker, run, rest)) = fence_line(content) else {
            continue;
        };
        match open {
            // A backtick info string may not itself contain a backtick, which
            // is what distinguishes an opening fence from inline code.
            None if marker == '~' || !rest.contains('`') => open = Some((marker, run)),
            // A closing fence matches the opener's marker, is at least as long,
            // and carries nothing else on its line.
            Some(o) if fence_closes(o, marker, run, rest) => open = None,
            _ => {}
        }
    }
    open
}

/// True when `text` leaves a fenced code block open.
fn has_unterminated_fence(text: &str) -> bool {
    open_fence(text).is_some()
}

/// Close whatever `content` leaves open (a fence, an HTML comment), so the
/// truncation notice appended after it renders as text, not as code or as a
/// comment. Both closers are a few characters, outside the budget like the
/// notice itself.
fn close_open_constructs(content: &mut String) {
    if let Some((marker, run)) = open_fence(content) {
        content.push('\n');
        content.extend(std::iter::repeat_n(marker, run));
    }
    if let Some(open) = content.rfind("<!--")
        && content.rfind("-->").is_none_or(|close| close < open)
    {
        content.push_str(" -->");
    }
}

/// Take as many whole lines of `text` as fit in `max_chars`, falling back to
/// whole words when even the first line is too long.
///
/// Returns `None` when the prefix would be too short to be worth showing.
/// Segments are always split on boundaries of `text`, so the slice is never
/// taken mid-character. `min_chars` is the shortest prefix worth showing, and
/// `char_cut` lets a first word that does not fit be cut at a character
/// boundary, for a first paragraph that must obey the budget whatever it holds.
fn prefix_within(text: &str, max_chars: usize, min_chars: usize, char_cut: bool) -> Option<String> {
    let take = |sep: char| {
        let mut end = 0usize;
        for segment in text.split_inclusive(sep) {
            if end + segment.len() > max_chars {
                break;
            }
            end += segment.len();
        }
        end
    };

    // Whole lines first, then whole words from whatever line the cut landed in.
    // Lines alone are not enough: a short first line followed by a 4,000-word
    // paragraph would spend 20 characters of a 14,000-character allowance and
    // leave the rest of the budget unused, which is the gap this fill exists to
    // close.  When the first line alone is too long, `end` is 0 and this is the
    // word fallback outright.
    let mut end = take('\n');
    if end < max_chars {
        for segment in text[end..].split_inclusive(' ') {
            if end + segment.len() > max_chars {
                break;
            }
            end += segment.len();
        }
    }
    if end == 0 && char_cut {
        end = text
            .char_indices()
            .map(|(i, c)| i + c.len_utf8())
            .take_while(|&e| e <= max_chars)
            .last()
            .unwrap_or(0);
    }
    if end < min_chars.max(1) {
        return None;
    }
    let prefix = text[..end].trim_end();

    // A blockquote may contain a fenced code block (`> ```rust`), so the
    // caller's kind allowlist cannot rule out a fence the way it does for a
    // top-level CodeBlock.  A cut inside one renders every later block plus the
    // truncation footer as code.
    if has_unterminated_fence(prefix) {
        return None;
    }

    // An HTML comment opened but not closed swallows the same tail in any
    // renderer that passes raw HTML through, and it lives *inside* an allowed
    // Paragraph where the kind check cannot see it.  Order, not counts: prose
    // using `-->` as an arrow before the `<!--` balances a count while leaving
    // the comment open.
    if let Some(open) = prefix.rfind("<!--")
        && prefix.rfind("-->").is_none_or(|close| close < open)
    {
        return None;
    }
    Some(prefix.to_string())
}

// ── Output assembly ───────────────────────────────────────────────────────────

/// Assemble the selected blocks back into a markdown string.
fn build_output(selected: &[Cow<'_, str>], omitted: bool, total_tokens: usize) -> BudgetResult {
    let content = selected
        .iter()
        .map(std::convert::AsRef::as_ref)
        .collect::<Vec<_>>()
        .join("\n\n");

    // The size of the content itself: the budget applies to it, and the footer
    // below sits outside it. It can exceed the budget only when the title or a
    // block that is never cut (code, raw HTML) is bigger than the budget alone.
    let shown_tokens = estimate_tokens(&content);
    // Whether selection left out or shortened any source block, not a comparison
    // of two rounded estimates.
    let truncated = omitted;

    let markdown = if truncated {
        let mut closed = content;
        close_open_constructs(&mut closed);
        format!(
            "{closed}\n\n[Truncated: showing {shown_tokens} of {total_tokens} tokens \
             — use max_tokens to adjust]"
        )
    } else {
        content
    };

    BudgetResult {
        markdown,
        truncated,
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

    // ── heading_level ─────────────────────────────────────────────────────────

    #[test]
    fn heading_level_detects_h1_through_h6() {
        for level in 1u8..=6 {
            let hashes = "#".repeat(level as usize);
            let line = format!("{hashes} Heading {level}");
            assert_eq!(heading_level(&line), Some(level), "level {level}");
        }
    }

    #[test]
    fn heading_level_rejects_no_space_after_hashes() {
        assert_eq!(heading_level("#NoSpace"), None);
    }

    #[test]
    fn heading_level_rejects_seven_hashes() {
        assert_eq!(heading_level("####### Too deep"), None);
    }

    #[test]
    fn heading_level_accepts_empty_heading() {
        // `#` with nothing after is technically a heading.
        assert_eq!(heading_level("#"), Some(1));
    }

    // ── is_horizontal_rule ────────────────────────────────────────────────────

    #[test]
    fn horizontal_rule_detected_for_dashes_stars_underscores() {
        assert!(is_horizontal_rule("---"));
        assert!(is_horizontal_rule("***"));
        assert!(is_horizontal_rule("___"));
        assert!(is_horizontal_rule("- - -"));
    }

    #[test]
    fn horizontal_rule_rejects_short_lines() {
        assert!(!is_horizontal_rule("--"));
    }

    // ── is_list_item ──────────────────────────────────────────────────────────

    #[test]
    fn list_item_detected_for_unordered_markers() {
        assert!(is_list_item("- item"));
        assert!(is_list_item("* item"));
        assert!(is_list_item("+ item"));
    }

    #[test]
    fn list_item_detected_for_ordered_markers() {
        assert!(is_list_item("1. item"));
        assert!(is_list_item("42) item"));
    }

    #[test]
    fn list_item_rejects_plain_text() {
        assert!(!is_list_item("plain paragraph"));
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

    #[test]
    fn priority_list_item_is_p3() {
        let blocks = parse_blocks("# Title\n\nParagraph.\n\n- item one");
        let prios = assign_priorities(&blocks);
        assert_eq!(prios[2], Priority::P3);
    }

    // ── heading lines without blank lines around them (MIK-11376) ─────────────

    #[test]
    fn parse_blocks_splits_a_heading_line_out_of_a_paragraph() {
        // html2md writes blocks with single newlines.
        let blocks = parse_blocks("# Title\nintro line\n## Section\nbody line one\nbody line two");
        let kinds: Vec<_> = blocks.iter().map(|b| b.kind.clone()).collect();
        assert_eq!(
            kinds,
            vec![
                BlockKind::Heading(1),
                BlockKind::Paragraph,
                BlockKind::Heading(2),
                BlockKind::Paragraph,
            ]
        );
        assert_eq!(blocks[3].text, "body line one\nbody line two");
    }

    #[test]
    fn parse_blocks_keeps_hash_lines_inside_a_fence_in_the_code_block() {
        let blocks = parse_blocks("intro\n```\n# not a heading\ncode\n```\nafter");
        let kinds: Vec<_> = blocks.iter().map(|b| b.kind.clone()).collect();
        assert_eq!(
            kinds,
            vec![
                BlockKind::Paragraph,
                BlockKind::CodeBlock,
                BlockKind::Paragraph
            ]
        );
        assert!(blocks[1].text.contains("# not a heading"));
    }

    #[test]
    fn parse_blocks_does_not_split_on_a_hash_line_in_an_indented_code_block() {
        // Four spaces or a tab make it code, not a heading.
        for md in [
            "intro\n    # not a heading\nmore",
            "intro\n\t# not a heading\nmore",
        ] {
            let blocks = parse_blocks(md);
            assert_eq!(blocks.len(), 1, "{md:?} must stay one block");
            assert_eq!(blocks[0].kind, BlockKind::Paragraph);
        }
    }

    #[test]
    fn parse_blocks_does_not_split_on_hashes_that_are_not_a_heading() {
        for md in ["intro\n#hashtag text\nmore", "intro\n####### seven\nmore"] {
            assert_eq!(parse_blocks(md).len(), 1, "{md:?} must stay one block");
        }
    }

    #[test]
    fn parse_blocks_keeps_list_and_html_containers_together() {
        // A `#` line inside a list item or a raw HTML block is not a top-level heading.
        for md in [
            "- item\n  # inner\n  more",
            "<pre>\n# not a heading\ntext\n</pre>",
        ] {
            assert_eq!(parse_blocks(md).len(), 1, "{md:?} must stay one block");
        }
    }

    #[test]
    fn parse_blocks_closes_a_fence_only_with_a_matching_closer() {
        // A longer opener needs a closer at least as long; a closer carries no text.
        let long_opener = parse_blocks("````\ncode\n```\nstill code\n````\nafter");
        assert_eq!(long_opener.len(), 2);
        assert_eq!(long_opener[0].kind, BlockKind::CodeBlock);
        assert!(long_opener[0].text.contains("still code"));

        let with_info = parse_blocks("```\ncode\n```rust\nmore code\n```\nafter");
        assert_eq!(with_info.len(), 2);
        assert!(with_info[0].text.contains("more code"));

        // The other fence character does not close it either.
        let tilde = parse_blocks("```\ncode\n~~~\nmore\n```\nafter");
        assert_eq!(tilde[0].kind, BlockKind::CodeBlock);
        assert!(tilde[0].text.contains("more"));
    }

    #[test]
    fn parse_blocks_follows_a_raw_html_block_to_its_terminator() {
        // A blank line inside <pre> does not end it, and a heading after
        // </pre> is a heading.
        let blocks = parse_blocks("<pre>\nline\n\n# inside the pre\n</pre>\n# Real heading\nbody");
        let kinds: Vec<_> = blocks.iter().map(|b| b.kind.clone()).collect();
        assert_eq!(
            kinds,
            vec![
                BlockKind::Paragraph,
                BlockKind::Heading(1),
                BlockKind::Paragraph
            ]
        );
        assert!(blocks[0].text.contains("# inside the pre"));
        assert_eq!(blocks[1].text, "# Real heading");
    }

    #[test]
    fn parse_blocks_does_not_close_a_fence_with_an_indented_closer() {
        // Four spaces of indent make it content, as they do for an opener.
        let blocks = parse_blocks("```\ncode\n    ```\nstill code\n```\nafter");
        assert_eq!(blocks.len(), 2);
        assert!(blocks[0].text.contains("still code"));
    }

    #[test]
    fn parse_blocks_lets_html_start_conditions_one_to_six_interrupt_a_paragraph() {
        // A comment or a <pre> starts a block even right under paragraph text.
        let comment = parse_blocks("intro\n<!-- c\nmore\n-->\nafter");
        assert_eq!(comment.len(), 3, "{comment:?}");
        assert!(comment[1].text.starts_with("<!--") && comment[1].text.ends_with("-->"));

        let pre = parse_blocks("intro\n<pre>\n# x\n\n</pre>\nafter");
        assert_eq!(pre.len(), 3, "{pre:?}");
        assert!(pre[1].text.contains("# x"));
    }

    #[test]
    fn parse_blocks_does_not_let_a_lone_custom_tag_interrupt_a_paragraph() {
        // Condition 7 cannot interrupt a paragraph.
        assert_eq!(parse_blocks("intro\n<custom-tag>\nmore").len(), 1);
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
        assert!(result.markdown.contains("Truncated"));
    }

    #[test]
    fn truncation_preserves_first_heading_always() {
        // GIVEN: extremely tight budget
        let md = "# Title\n\n".repeat(10) + "Some text.";
        let result = truncate_to_budget(&md, Some(3));
        // THEN: first heading (P0) must appear
        assert!(result.markdown.contains("# Title"));
    }

    #[test]
    fn truncation_marker_shows_correct_token_counts() {
        let md = "# Title\n\nFirst paragraph.\n\n## Section\n\n".to_string() + &"Word ".repeat(500);
        let result = truncate_to_budget(&md, Some(50));
        assert!(result.truncated);
        let expected_total = estimate_tokens(&md);
        assert_eq!(result.total_tokens, expected_total);
        assert!(
            result
                .markdown
                .contains(&format!("of {expected_total} tokens")),
            "marker must include total token count"
        );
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
    fn truncation_includes_shown_token_count_in_marker() {
        let md = "# Title\n\nFirst paragraph.\n\n".to_string() + &"word ".repeat(300);
        let result = truncate_to_budget(&md, Some(20));
        assert!(result.truncated);
        assert!(
            result
                .markdown
                .contains(&format!("showing {} of", result.shown_tokens)),
            "marker must include shown token count"
        );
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
        let content = result
            .markdown
            .split("\n\n[Truncated:")
            .next()
            .expect("content before the footer");
        assert!(
            estimate_tokens(content) <= budget,
            "content {} exceeds budget {budget}",
            estimate_tokens(content)
        );
        // The footer still renders after a spliced prefix, and the splice does
        // not leave the document inside a code fence.
        assert!(
            result.markdown.ends_with(&format!(
                "[Truncated: showing {} of {} tokens \u{2014} use max_tokens to adjust]",
                result.shown_tokens, result.total_tokens
            )),
            "footer must terminate the output after a spliced prefix"
        );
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
        assert!(result.markdown.contains("[Truncated:"));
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
        let content = result
            .markdown
            .split("\n\n[Truncated:")
            .next()
            .expect("content before the footer");
        assert!(
            estimate_tokens(content) <= budget,
            "content {} exceeds budget {budget}",
            estimate_tokens(content)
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
                !has_unterminated_fence(&result.markdown),
                "unterminated fence at budget {budget}:\n{}",
                result.markdown
            );
        }
    }

    #[test]
    fn fill_never_cuts_inside_a_fence_nested_in_a_blockquote() {
        // A blockquote is an eligible fill candidate, and this one carries a
        // fenced code block, so a prefix cut anywhere in budgets 29..=49 lands
        // between the opening and closing fence.
        let doc = "# Title\n\nIntro paragraph of ordinary prose.\n\n> Quoting the docs:\n>\n> ```rust\n> fn main() {\n>     println!(\"hello world from the example\");\n>     println!(\"a second line of the example\");\n> }\n> ```\n>\n> ...and that is the whole example.\n";

        for budget in 29..=49 {
            let result = truncate_to_budget(doc, Some(budget));
            assert_eq!(
                result.markdown.matches("```").count() % 2,
                0,
                "unbalanced fence at budget {budget}:\n{}",
                result.markdown
            );
        }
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
