// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Headings and tables from the word positions that `pdftotext -tsv` prints.
//!
//! A PDF has no headings and no tables, only words at places. Two signs tell a
//! heading: a section number that follows the one before it, or a short line
//! in a larger size than the body text. A table is a run of rows whose cells
//! stand under each other and hold numbers. Whatever fits neither stays plain
//! text, in the order `pdftotext` gives it.

use std::collections::{BTreeMap, HashMap};

/// More cells than this on one page are no table a reader could use.
const MAX_CELLS_PER_PAGE: usize = 5_000;
const MAX_COLUMNS: usize = 30;
/// Rows above the first row of numbers that can form one header.
const MAX_HEADER_ROWS: usize = 8;
/// Lines of a table that can stand between a section number and its title.
const MAX_LINES_TO_TITLE: usize = 200;
/// A longer cell is not repeated over the columns it spans.
const MAX_SPREAD_BYTES: usize = 200;

struct Word<'a> {
    left: f64,
    middle: f64,
    width: f64,
    height: f64,
    text: &'a str,
}

struct Line<'a> {
    /// The flow and the block of the line, as `pdftotext` counts them.
    block: (&'a str, &'a str),
    words: Vec<Word<'a>>,
    /// Vertical middle, and the usual height of a word.
    middle: f64,
    height: f64,
    /// Written upwards or downwards, as in some figures.
    rotated: bool,
}

impl Line<'_> {
    fn text(&self) -> String {
        join(&self.words)
    }

    fn left(&self) -> f64 {
        self.words.first().map_or(0.0, |w| w.left)
    }

    fn right(&self) -> f64 {
        self.words.last().map_or(0.0, |w| w.left + w.width)
    }

    /// A line of a table of contents: a number far to the right of the title.
    fn ends_in_page_number(&self) -> bool {
        let [.., before, last] = &self.words[..] else {
            return false;
        };
        last.text.bytes().all(|b| b.is_ascii_digit())
            && (before.text.ends_with('.')
                || last.left - (before.left + before.width) > self.height)
    }
}

/// Words next to each other in one line of a page.
struct Cell {
    line: usize,
    left: f64,
    right: f64,
    text: String,
}

struct Table {
    lines: Vec<usize>,
    rows: Vec<Vec<String>>,
}

fn join(words: &[Word<'_>]) -> String {
    let words: Vec<&str> = words.iter().map(|w| w.text).collect();
    words.join(" ")
}

fn median(mut values: Vec<f64>) -> f64 {
    values.sort_by(f64::total_cmp);
    values.get(values.len() / 2).copied().unwrap_or_default()
}

/// Markdown for the output of `pdftotext -tsv`, each page closed by a form
/// feed as in its plain output. `None` when `tsv` is something else.
pub(super) fn markdown(tsv: &str) -> Option<String> {
    let pages = parse(tsv)?;
    let body = body_height(&pages);
    let largest = pages.first().map_or(0.0, |page| {
        page.iter()
            .filter(|line| !line.rotated && line.text().chars().count() > 3)
            .map(|line| line.height)
            .fold(0.0, f64::max)
    });
    let mut out = String::new();
    let mut section = Vec::new();
    for (number, page) in pages.iter().enumerate() {
        let title_height = if number == 0 { largest } else { f64::INFINITY };
        write_page(&mut out, page, body, title_height, &mut section);
        out.push_str("\n\u{c}");
    }
    Some(out)
}

fn parse(tsv: &str) -> Option<Vec<Vec<Line<'_>>>> {
    let mut rows = tsv.lines();
    if !rows.next()?.starts_with("level\tpage_num\t") {
        return None;
    }
    let mut pages: Vec<Vec<Line<'_>>> = Vec::new();
    for row in rows {
        let fields: Vec<&str> = row.splitn(12, '\t').collect();
        let [
            level,
            _,
            flow,
            block,
            _,
            _,
            left,
            top,
            width,
            height,
            _,
            text,
        ] = fields[..]
        else {
            continue;
        };
        if level == "1" {
            pages.push(Vec::new());
            continue;
        }
        let Some(page) = pages.last_mut() else {
            continue;
        };
        if level == "4" {
            page.push(Line {
                block: (flow, block),
                words: Vec::new(),
                middle: 0.0,
                height: 0.0,
                rotated: false,
            });
        } else if level == "5"
            && let Some(line) = page.last_mut()
        {
            let number = |field: &str| field.parse::<f64>().ok().filter(|n| n.is_finite());
            // Without a place the word still counts as text.
            let [left, top, width, height] =
                [left, top, width, height].map(|field| number(field).unwrap_or_default());
            line.words.push(Word {
                left,
                middle: top + height / 2.0,
                width,
                height,
                text,
            });
        }
    }
    for page in &mut pages {
        page.retain(|line| !line.words.is_empty());
        for line in page {
            line.height = median(line.words.iter().map(|w| w.height).collect());
            line.middle = median(line.words.iter().map(|w| w.middle).collect());
            let mut long = line.words.iter().filter(|w| w.text.chars().count() > 2);
            line.rotated =
                long.next().is_some_and(|w| w.height > w.width) && long.all(|w| w.height > w.width);
        }
    }
    Some(pages)
}

/// The largest height that a tenth of the text is set in.
fn body_height(pages: &[Vec<Line<'_>>]) -> f64 {
    let mut sizes: BTreeMap<u32, usize> = BTreeMap::new();
    for line in pages.iter().flatten().filter(|line| !line.rotated) {
        // Half points; the cast saturates.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let size = (line.height * 2.0).round() as u32;
        if size == 0 {
            continue;
        }
        *sizes.entry(size).or_default() += line.words.iter().map(|w| w.text.len()).sum::<usize>();
    }
    let all: usize = sizes.values().sum();
    sizes
        .iter()
        .rev()
        .find(|(_, count)| **count * 10 >= all)
        // Many sizes, none of them common: take the commonest.
        .or_else(|| sizes.iter().max_by_key(|(_, count)| **count))
        .map_or(f64::INFINITY, |(size, _)| f64::from(*size) / 2.0)
}

fn write_page(
    out: &mut String,
    page: &[Line<'_>],
    body: f64,
    title_height: f64,
    section: &mut Vec<u32>,
) {
    let tables = tables(page);
    let table_of: HashMap<usize, usize> = tables
        .iter()
        .enumerate()
        .flat_map(|(table, found)| found.lines.iter().map(move |line| (*line, table)))
        .collect();
    let mut written = vec![false; tables.len()];
    let mut block = None;
    // The title of a section whose number came first.
    let mut used = None;
    let mut next = 0;
    while let Some(line) = page.get(next) {
        let index = next;
        next += 1;
        if used == Some(index) {
            continue;
        }
        if let Some(&table) = table_of.get(&index) {
            if !std::mem::replace(&mut written[table], true) {
                write_table(out, &tables[table].rows);
            }
            block = None;
            continue;
        }
        let mut text = line.text();
        // A section number often stands apart from its title, and a table of
        // the page can come between them.
        let starts_block = !line.rotated && block != Some(line.block);
        let title_at = (next..page.len())
            .take(MAX_LINES_TO_TITLE)
            .find(|at| !table_of.contains_key(at))
            .filter(|at| {
                let title = &page[*at];
                section_number(&text).is_some_and(|(_, title)| title.is_empty())
                    && (title.middle - line.middle).abs() < 0.5 * line.height
                    && (0.0..4.0 * line.height).contains(&(title.left() - line.right()))
            });
        let title = title_at.map(|at| &page[at]);
        if let Some(title) = title {
            text = format!("{text} {}", title.text());
        }
        let last_line = title.unwrap_or(line);
        // `1. First we split the text` with `into words` below it is a list.
        let goes_on = page
            .get(title_at.unwrap_or(index) + 1)
            .is_some_and(|below| {
                below.block == last_line.block
                    && below.words[0].text.starts_with(char::is_lowercase)
            });
        if starts_block
            && !goes_on
            && line.height >= 0.95 * body
            && !last_line.ends_in_page_number()
            && let Some(number) = numbered_heading(&text, section)
        {
            used = title_at;
            write_heading(out, number.len() + 1, &text);
            *section = number;
            block = None;
            continue;
        }
        text = line.text();
        if starts_block && line.height >= 1.15 * body {
            // One line more than a title may have is enough to know.
            let lines = page[index..]
                .iter()
                .take(4)
                .take_while(|other| other.block == line.block)
                .count();
            let whole: Vec<String> = page[index..index + lines].iter().map(Line::text).collect();
            let whole = whole.join(" ");
            let alone = (index..index + lines).all(|i| !table_of.contains_key(&i));
            if lines <= 3 && alone && is_title(&whole) {
                let level = if line.height >= 0.98 * title_height {
                    1
                } else {
                    2
                };
                write_heading(out, level, &whole);
                next = index + lines;
                block = None;
                continue;
            }
        }
        write_text(out, &text, block == Some(line.block));
        block = Some(line.block);
    }
}

fn write_text(out: &mut String, text: &str, same_block: bool) {
    if !same_block {
        out.push_str("\n\n");
    } else if text.starts_with(char::is_lowercase)
        && out.ends_with('-')
        && out[..out.len() - 1].ends_with(char::is_alphabetic)
    {
        // A word divided at the end of the line, joined as pdftotext does.
        out.pop();
    } else {
        out.push('\n');
    }
    // Text that looks like a heading is none.
    let marks = text.bytes().take_while(|b| *b == b'#').count();
    if (1..=6).contains(&marks) && text[marks..].chars().next().is_none_or(char::is_whitespace) {
        out.push('\\');
    }
    out.push_str(text);
}

fn write_heading(out: &mut String, level: usize, text: &str) {
    out.push_str("\n\n");
    out.push_str(&"#".repeat(level.min(6)));
    out.push(' ');
    out.push_str(text);
}

fn write_table(out: &mut String, rows: &[Vec<String>]) {
    out.push('\n');
    for (index, row) in rows.iter().enumerate() {
        out.push_str("\n|");
        for cell in row {
            out.push_str(&cell.replace('\\', "\\\\").replace('|', "\\|"));
            out.push('|');
        }
        if index == 0 {
            out.push_str("\n|");
            out.push_str(&"---|".repeat(row.len()));
        }
    }
}

/// `3.2 Attention` as its number and its title, which may be empty.
fn section_number(text: &str) -> Option<(Vec<u32>, &str)> {
    let (number, title) = text.split_once(' ').unwrap_or((text, ""));
    let number: Vec<u32> = number
        .strip_suffix('.')
        .unwrap_or(number)
        .split('.')
        .map(|part| {
            let digits = part.len() <= 2 && part.bytes().all(|b| b.is_ascii_digit());
            digits.then(|| part.parse().ok()).flatten()
        })
        .collect::<Option<_>>()?;
    (number.len() <= 4).then_some((number, title))
}

/// The number of a section title that comes right after the section `last`.
fn numbered_heading(text: &str, last: &[u32]) -> Option<Vec<u32>> {
    let (number, title) = section_number(text)?;
    let first_below = number.split_last() == Some((&1, last));
    let after = (1..=last.len()).any(|depth| {
        number.len() == depth
            && number[..depth - 1] == last[..depth - 1]
            && number[depth - 1] == last[depth - 1] + 1
    });
    ((first_below || after)
        && title.starts_with(char::is_uppercase)
        && title.split_whitespace().count() <= 11
        && !reads_as_sentence(title))
    .then_some(number)
}

/// Whether text ends like a sentence, holds the end of one, or breaks off.
fn reads_as_sentence(text: &str) -> bool {
    let words: Vec<&str> = text.split_whitespace().collect();
    let sentence_ends_inside = words.windows(2).any(|pair| {
        pair[0].len() > 3
            && pair[0].ends_with('.')
            && pair[0].trim_end_matches('.').ends_with(char::is_lowercase)
            && pair[1].starts_with(char::is_uppercase)
    });
    // `... made to a corporation and`: the line goes on elsewhere.
    let cut_off = words.len() > 1
        && words
            .last()
            .is_some_and(|w| w.len() <= 3 && w.chars().all(char::is_lowercase));
    text.ends_with(['.', ',', ';', ':']) || sentence_ends_inside || cut_off
}

/// Whether text in a large size reads as a title: short, and no sentence.
fn is_title(text: &str) -> bool {
    let words: Vec<&str> = text.split_whitespace().collect();
    let page_number = matches!(words[..], ["Page", n] if n.bytes().all(|b| b.is_ascii_digit()));
    words.len() <= 16
        && text.chars().filter(|c| c.is_alphabetic()).count() >= 3
        && text.starts_with(|c: char| c.is_uppercase() || c.is_numeric())
        && !reads_as_sentence(text)
        && !page_number
}

fn tables(page: &[Line<'_>]) -> Vec<Table> {
    let mut cells = Vec::new();
    for (index, line) in page.iter().enumerate().filter(|(_, line)| !line.rotated) {
        let row = split_cells(index, line);
        // A line that holds prose is no part of a table.
        if row.iter().all(|c| c.text.split(' ').count() <= 7) {
            cells.extend(row);
        }
        if cells.len() > MAX_CELLS_PER_PAGE {
            return Vec::new();
        }
    }
    cells.sort_by(|a, b| page[a.line].middle.total_cmp(&page[b.line].middle));

    let mut found = Vec::new();
    // Cells at one height, and the height of the last such row.
    let mut run: Vec<Vec<Cell>> = Vec::new();
    let mut last = f64::NEG_INFINITY;
    for cell in cells {
        let line = &page[cell.line];
        let gap = line.middle - last;
        match run.last_mut() {
            Some(row) if gap < 0.5 * line.height => {
                row.push(cell);
                continue;
            }
            Some(_) if gap > 2.6 * line.height => {
                found.extend(table_of_rows(std::mem::take(&mut run)));
            }
            _ => {}
        }
        last = line.middle;
        run.push(vec![cell]);
    }
    found.extend(table_of_rows(run));
    found
}

/// The parts of a line with a gap wider than a letter is high between them.
fn split_cells(index: usize, line: &Line<'_>) -> Vec<Cell> {
    line.words
        .chunk_by(|a, b| b.left - (a.left + a.width) <= line.height)
        .filter_map(|words| {
            let (first, last) = (words.first()?, words.last()?);
            Some(Cell {
                line: index,
                left: first.left,
                right: last.left + last.width,
                text: join(words),
            })
        })
        .collect()
}

fn table_of_rows(mut run: Vec<Vec<Cell>>) -> Option<Table> {
    // A table starts and ends with a row of two cells or more.
    let start = run.iter().position(|row| row.len() > 1)?;
    let end = run.iter().rposition(|row| row.len() > 1)?;
    run.truncate(end + 1);
    run.drain(..start);
    for row in &mut run {
        row.sort_by(|a, b| a.left.total_cmp(&b.left));
    }

    let full: Vec<&Vec<Cell>> = run.iter().filter(|row| row.len() >= 3).collect();
    if full.len() < 3 || full.len() * 2 < run.len() {
        return None;
    }
    // A heading may stand over several columns, a number does not.
    let of_numbers: Vec<&&Vec<Cell>> = full
        .iter()
        .filter(|row| row[1..].iter().any(|cell| has_digit(&cell.text)))
        .collect();
    let widest = of_numbers.iter().map(|row| row.len()).max()?;
    let mut spans: Vec<(f64, f64)> = of_numbers
        .iter()
        .filter(|row| row.len() + 1 >= widest)
        .flat_map(|row| row.iter().map(|c| (c.left, c.right)))
        .collect();
    spans.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut columns: Vec<(f64, f64)> = Vec::new();
    for (left, right) in spans {
        match columns.last_mut() {
            Some(column) if left < column.1 => column.1 = column.1.max(right),
            _ => columns.push((left, right)),
        }
    }
    if !(3..=MAX_COLUMNS).contains(&columns.len()) {
        return None;
    }

    let mut rows: Vec<Vec<String>> = run.iter().map(|row| place(row, &columns, false)).collect();
    // The rows above the first row of numbers are one header.
    let header = rows.iter().position(|row| {
        let filled = row[1..].iter().filter(|v| !v.is_empty()).count();
        filled > 0 && numbers(&row[1..]) * 2 >= filled
    })?;
    if (2..=MAX_HEADER_ROWS).contains(&header) {
        let mut names = vec![String::new(); columns.len()];
        for row in &run[..header] {
            for (name, part) in names.iter_mut().zip(place(row, &columns, true)) {
                append(name, &part);
            }
        }
        rows.splice(..header, [names]);
    }
    let body: Vec<&String> = rows[1..]
        .iter()
        .flat_map(|row| &row[1..])
        .filter(|v| !v.is_empty())
        .collect();
    let with_numbers = body.iter().filter(|v| has_digit(v)).count();
    if body.is_empty() || with_numbers * 2 < body.len() {
        return None;
    }
    Some(Table {
        lines: run.iter().flatten().map(|cell| cell.line).collect(),
        rows,
    })
}

fn has_digit(text: &str) -> bool {
    text.bytes().any(|b| b.is_ascii_digit())
}

fn numbers(cells: &[String]) -> usize {
    cells.iter().filter(|v| has_digit(v)).count()
}

fn append(cell: &mut String, text: &str) {
    if !cell.is_empty() && !text.is_empty() {
        cell.push(' ');
    }
    cell.push_str(text);
}

/// The cells of one row under the columns they stand in. With `spread`, a cell
/// over several columns, as in a header, is repeated in each.
fn place(row: &[Cell], columns: &[(f64, f64)], spread: bool) -> Vec<String> {
    let mut placed = vec![String::new(); columns.len()];
    for cell in row {
        let shared = |column: &(f64, f64)| cell.right.min(column.1) - cell.left.max(column.0);
        let nearest = (0..columns.len())
            .max_by(|a, b| shared(&columns[*a]).total_cmp(&shared(&columns[*b])))
            .unwrap_or_default();
        for (index, column) in columns.iter().enumerate() {
            let spread = spread && cell.text.len() <= MAX_SPREAD_BYTES;
            if index == nearest || (spread && shared(column) > 0.0) {
                append(&mut placed[index], &cell.text);
            }
        }
    }
    placed
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use super::markdown;

    type Placed<'a> = (usize, f64, f64, f64, &'a str);

    /// One page as `pdftotext -tsv` prints it. Each line is a block of its own
    /// unless `block` repeats: (block, left, top, height, text); two spaces in
    /// the text are a wide gap.
    fn page(lines: &[Placed<'_>]) -> String {
        let mut tsv = String::from("1\t1\t0\t0\t0\t0\t0\t0\t612\t792\t-1\t###PAGE###\n");
        for (block, left, top, height, text) in lines {
            writeln!(tsv, "4\t1\t0\t{block}\t0\t0\t0\t0\t0\t0\t-1\t###LINE###").unwrap();
            let mut at = *left;
            for word in text.split(' ') {
                let width = f64::from(u32::try_from(word.chars().count()).unwrap()) * height * 0.5;
                if !word.is_empty() {
                    writeln!(
                        tsv,
                        "5\t1\t0\t{block}\t0\t0\t{at}\t{top}\t{width}\t{height}\t100\t{word}"
                    )
                    .unwrap();
                }
                at += width + if word.is_empty() { 20.0 } else { 3.0 };
            }
        }
        tsv
    }

    fn read(pages: &[&[Placed<'_>]]) -> String {
        let header = "level\tpage_num\tpar_num\tblock_num\tline_num\tword_num\tleft\ttop\twidth\theight\tconf\ttext\n";
        let pages: String = pages.iter().map(|lines| page(lines)).collect();
        markdown(&format!("{header}{pages}")).unwrap()
    }

    const PROSE: &str = "the model reads the whole text once and keeps what it needs for later";

    #[test]
    fn section_titles_are_headings_and_sentences_are_not() {
        let md = read(&[
            &[
                (0, 100.0, 50.0, 17.0, "A Paper About Models"),
                (1, 100.0, 90.0, 12.0, "Abstract"),
                (2, 100.0, 110.0, 10.0, PROSE),
                (2, 100.0, 121.0, 10.0, "in long sen-"),
                (2, 100.0, 132.0, 10.0, "tences and so on"),
                // Enough text in 10 points to make that the size of the text.
                (2, 100.0, 143.0, 10.0, PROSE),
                (2, 100.0, 148.0, 10.0, PROSE),
                (2, 100.0, 153.0, 10.0, PROSE),
                // The number and the title of a section are often two blocks.
                (3, 100.0, 160.0, 12.0, "1"),
                (4, 120.0, 160.0, 12.0, "Introduction"),
                (5, 100.0, 180.0, 10.0, PROSE),
                (6, 100.0, 210.0, 12.0, "We use 12 point text here."),
            ],
            &[
                (0, 100.0, 50.0, 10.0, "1.1"),
                (1, 125.0, 50.0, 10.0, "Encoder and Decoder"),
                (2, 100.0, 70.0, 10.0, PROSE),
                // Not the next section, and not a title.
                (3, 100.0, 90.0, 10.0, "7 Nobody follows this"),
                (3, 100.0, 95.0, 10.0, "2 In the middle of a block"),
                (7, 100.0, 97.0, 10.0, "2 Contents  17"),
                (8, 100.0, 99.0, 10.0, "2"),
                (9, 400.0, 99.0, 10.0, "Running Header"),
                (10, 100.0, 101.0, 10.0, "2. First we split the text"),
                (10, 100.0, 103.0, 10.0, "into words"),
                (
                    4,
                    100.0,
                    110.0,
                    10.0,
                    "2 of the three models, in lower case",
                ),
                (5, 100.0, 130.0, 10.0, "2 Results"),
                (6, 100.0, 150.0, 10.0, "# a comment in a program"),
            ],
        ]);
        let headings: Vec<&str> = md.lines().filter(|l| l.starts_with('#')).collect();
        assert_eq!(
            headings,
            [
                "# A Paper About Models",
                "## Abstract",
                "## 1 Introduction",
                "### 1.1 Encoder and Decoder",
                "## 2 Results"
            ],
            "{md}"
        );
        assert!(md.contains("in long sentences and so on"), "{md}");
        assert!(md.contains("\n\\# a comment in a program"), "{md}");
        assert_eq!(md.matches('\u{c}').count(), 2);
    }

    #[test]
    fn a_table_of_numbers_keeps_its_columns() {
        // Each column is a block, so the text alone gives column after column.
        let md = read(&[&[
            (0, 100.0, 50.0, 10.0, PROSE),
            (7, 100.0, 190.0, 10.0, "1"),
            (1, 100.0, 100.0, 10.0, "Model"),
            (1, 100.0, 125.0, 10.0, "ByteNet"),
            (1, 100.0, 137.0, 10.0, "GNMT"),
            (1, 100.0, 149.0, 10.0, "Transformer"),
            (2, 200.0, 100.0, 10.0, "Score by language"),
            (3, 200.0, 112.0, 10.0, "German"),
            (3, 200.0, 125.0, 10.0, "23.75"),
            (3, 200.0, 137.0, 10.0, "24.6"),
            (3, 200.0, 149.0, 10.0, "28.4"),
            (4, 260.0, 112.0, 10.0, "French"),
            (4, 260.0, 137.0, 10.0, "39.92"),
            (4, 260.0, 149.0, 10.0, "41.8"),
            (5, 320.0, 112.0, 10.0, "Cost"),
            (5, 320.0, 125.0, 10.0, "9\\|1"),
            (5, 320.0, 137.0, 10.0, "2.3"),
            (5, 320.0, 149.0, 10.0, "3.3"),
            (8, 120.0, 190.0, 10.0, "Results"),
            (6, 100.0, 210.0, 10.0, PROSE),
        ]]);
        let table: Vec<&str> = md.lines().filter(|l| l.starts_with('|')).collect();
        assert_eq!(
            table,
            [
                "|Model|Score by language German|Score by language French|Cost|",
                "|---|---|---|---|",
                "|ByteNet|23.75||9\\\\\\|1|",
                "|GNMT|24.6|39.92|2.3|",
                "|Transformer|28.4|41.8|3.3|",
            ],
            "{md}"
        );
        assert!(md.contains("\n## 1 Results\n"), "{md}");
        assert_eq!(md.matches("Results").count(), 1);
        assert_eq!(md.matches(PROSE).count(), 2);
    }

    #[test]
    fn a_heading_over_two_columns_does_not_join_them() {
        let md = read(&[&[
            (0, 100.0, 100.0, 10.0, "Model"),
            (1, 200.0, 100.0, 10.0, "Score by language"),
            (2, 320.0, 100.0, 10.0, "Cost"),
            (3, 200.0, 112.0, 10.0, "German  French"),
            (4, 100.0, 124.0, 10.0, "Small  24.6  39.9  2.3"),
            (5, 100.0, 136.0, 10.0, "Large  28.4  41.8  3.3"),
            (6, 100.0, 148.0, 10.0, "Other  28.5  41.9  3.4"),
        ]]);
        assert!(md.contains("|Small|24.6|39.9|2.3|"), "{md}");
    }

    #[test]
    fn text_in_many_sizes_is_not_all_headings() {
        let lines: Vec<_> = (0..30_u32)
            .map(|n| {
                let at = f64::from(n);
                (
                    n as usize,
                    100.0,
                    40.0 * at,
                    8.0 + at / 2.0,
                    "Some words in a size",
                )
            })
            .collect();
        let md = read(&[&lines]);
        assert!(!md.contains('#'), "{md}");
        // Without any height nothing is large.
        let flat = read(&[&[
            (0, 0.0, 0.0, 0.0, "Some words"),
            (1, 0.0, 0.0, 0.0, "1 More"),
        ]]);
        assert!(!flat.contains('#'), "{flat}");
    }

    #[test]
    fn names_side_by_side_and_columns_of_prose_are_no_table() {
        let names: Vec<_> = (0..4_u32)
            .flat_map(|column| {
                let left = 100.0 + 120.0 * f64::from(column);
                let block = column as usize;
                [
                    (block, left, 100.0, 10.0, "Ann Author"),
                    (block, left, 112.0, 10.0, "Some University"),
                    (block, left, 124.0, 10.0, "ann@uni.test"),
                ]
            })
            .collect();
        assert!(!read(&[&names]).contains('|'));

        let prose: Vec<_> = (0..20_u32)
            .map(|n| {
                let left = if n < 10 { 50.0 } else { 450.0 };
                (0, left, 100.0 + 11.0 * f64::from(n % 10), 10.0, PROSE)
            })
            .collect();
        let md = read(&[&prose]);
        assert_eq!(md.matches(PROSE).count(), 20);
        assert!(!md.contains('|'));
    }

    #[test]
    fn other_output_is_left_to_the_plain_reader() {
        assert_eq!(markdown("plain text\u{c}"), None);
        assert_eq!(markdown(""), None);
        // Lines that make no sense are skipped, not trusted.
        let odd = "level\tpage_num\t\n5\tx\n1\t\t\t\t\t\t\t\t\t\t\t\n4\t\t\t\t\t\t\t\t\t\t\t\n5\t\t\t\t\t\tNaN\tinf\t\t-1\t\tword\n";
        assert_eq!(markdown(odd).unwrap().trim(), "word");
    }
}
