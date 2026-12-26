// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11460: `nab fetch --render --links` and `nab fetch --interactive --links`
//! on a real headless Chrome print the page's links as rows `[label](destination)`,
//! a blank line and a count line, and a token budget cuts the rows, not the page.
//!
//! The Chrome binary comes from `NAB_TEST_CHROME`; the page server, the Chrome
//! launcher and the `nab` command line are the shared ones in
//! `tests/common/chrome.rs`. Every test is ignored; run each by its exact name.

mod common;

use common::chrome::{Mode, Start, fetch};

/// Runs `nab fetch <mode> --links` on `page` with `extra` arguments; returns
/// `(stdout, stderr)` of a successful run.
fn run(page: &str, extra: &[&str], mode: Mode) -> (String, String) {
    run_from(page, Start::Page, extra, mode)
}

/// [`run`] with the address the render starts from chosen: `Start::Redirect`
/// makes the final URL differ from the one asked for.
fn run_from(page: &str, start: Start, extra: &[&str], mode: Mode) -> (String, String) {
    let mut args = vec!["--links"];
    args.extend_from_slice(extra);
    let done = fetch(page, start, mode, &args);
    let stdout = String::from_utf8_lossy(&done.output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&done.output.stderr).into_owned();
    assert!(
        done.output.status.success(),
        "nab failed:\n{stderr}\n{stdout}"
    );
    (stdout, stderr)
}

/// Whether `text` has `wanted` as a whole line.
fn has_line(text: &str, wanted: &str) -> bool {
    text.lines().any(|line| line == wanted)
}

/// The link rows and the count line of `stdout`, in order. A status line
/// carries timing, so whole outputs are never compared.
fn list_part(stdout: &str) -> Vec<&str> {
    stdout
        .lines()
        .filter(|line| line.starts_with('[') || (line.starts_with('(') && line.contains(" links")))
        .collect()
}

#[test]
#[ignore = "needs NAB_TEST_CHROME and a non-loopback interface; run by exact name"]
fn render_links_lists_the_links_and_not_the_page() {
    let page = "<html><head><title>A page</title></head><body>\n\
        <h1>The distinctive heading sentence of this page</h1>\n\
        <p>Some ordinary words.</p>\n\
        <p>See <a href=\"https://docs.invalid/one\">One link</a> and \
        <a href=\"https://docs.invalid/two\">Two\nlines</a>.</p>\n\
        </body></html>";
    let heading = "The distinctive heading sentence of this page";
    let (stdout, stderr) = run(page, &["--format", "compact"], Mode::Render);
    assert!(
        has_line(&stdout, "[One link](https://docs.invalid/one)"),
        "{stdout}"
    );
    assert!(
        has_line(&stdout, "[Two lines](https://docs.invalid/two)"),
        "{stdout}"
    );
    assert!(has_line(&stdout, "(2 links)"), "{stdout}");
    assert!(!stdout.contains(heading), "{stdout}");
    assert!(
        !stderr.lines().any(|line| line.starts_with("[truncated")),
        "{stderr}"
    );
    let first = list_part(&stdout);

    let (alias, _) = run(page, &["--format", "compact"], Mode::Interactive);
    assert_eq!(list_part(&alias), first, "--interactive: {alias}");
    assert!(!alias.contains(heading), "{alias}");

    let (default, _) = run(page, &[], Mode::Render);
    assert_eq!(list_part(&default), first, "default format: {default}");
    assert!(!default.contains(heading), "{default}");
}

#[test]
#[ignore = "needs NAB_TEST_CHROME and a non-loopback interface; run by exact name"]
fn render_links_of_a_page_without_links_says_zero() {
    let sentence = "Plain words and no anchors at all.";
    let page = format!("<html><body><p>{sentence}</p></body></html>");
    let (stdout, _) = run(&page, &["--format", "compact"], Mode::Render);
    assert!(has_line(&stdout, "(0 links)"), "{stdout}");
    assert!(!stdout.contains(sentence), "{stdout}");
}

#[test]
#[ignore = "needs NAB_TEST_CHROME and a non-loopback interface; run by exact name"]
fn render_links_lists_a_link_a_script_added_in_page_order() {
    // The anchor the script adds exists only in the rendered DOM, so a plain
    // fetch of this page could not list it.
    let page = "<html><body><p>Words.</p>\n\
        <a href=\"https://docs.invalid/one\">One</a>\n\
        <a href=\"https://docs.invalid/two\">Two</a>\n\
        <script>document.body.insertAdjacentHTML('beforeend', \
        '<p><a href=\"https://docs.invalid/js\">Added by script</a></p>');</script>\n\
        </body></html>";
    let (stdout, _) = run(page, &["--format", "compact"], Mode::Render);
    assert_eq!(
        list_part(&stdout),
        [
            "[One](https://docs.invalid/one)",
            "[Two](https://docs.invalid/two)",
            "[Added by script](https://docs.invalid/js)",
            "(3 links)",
        ],
        "{stdout}"
    );
}

#[test]
#[ignore = "needs NAB_TEST_CHROME and a non-loopback interface; run by exact name"]
fn render_links_of_a_redirected_page_warns_once_about_a_lookalike_link() {
    // The render ends on another URL than the one asked for; the list and its
    // one warning are made from the page as it ended.
    let page = "<html><body><p>Words.</p>\n\
        <a href=\"http://xn--pple-43d.com/login\">Sign in</a>\n\
        </body></html>";
    let (stdout, stderr) = run_from(
        page,
        Start::Redirect,
        &["--format", "compact"],
        Mode::Render,
    );
    assert!(has_line(&stdout, "(1 links)"), "{stdout}");
    let warnings: Vec<&str> = stderr
        .lines()
        .filter(|line| line.contains("apple.com"))
        .collect();
    assert_eq!(warnings.len(), 1, "{stderr}");
}

/// Tokens of the printed row of link `n`: its bytes and a newline, four to a
/// token, rounded up (`estimate_tokens` in `src/content/budget.rs`).
fn row_cost(n: usize) -> usize {
    (format!("[Link {n}](https://docs.invalid/p{n})").len() + 1).div_ceil(4)
}

#[test]
#[ignore = "needs NAB_TEST_CHROME and a non-loopback interface; run by exact name"]
fn render_links_budget_cuts_the_rows_and_says_how_many() {
    use std::fmt::Write as _;

    let mut page = String::from("<html><body>\n\n");
    for n in 1..=200 {
        let _ = write!(
            page,
            "<p><a href=\"https://docs.invalid/p{n}\">Link {n}</a> and some words.</p>\n\n"
        );
    }
    page.push_str("</body></html>");
    let (stdout, stderr) = run(
        &page,
        &["--format", "compact", "--max-output-tokens", "300"],
        Mode::Render,
    );
    let shown = stdout
        .lines()
        .filter(|line| line.starts_with("[Link "))
        .count();
    assert!(shown > 0 && shown < 200, "{shown} rows: {stdout}");
    assert!(
        has_line(&stdout, &format!("(200 links, {shown} shown)")),
        "{stdout}"
    );

    // 300 tokens less the 20% output headroom.
    let ceiling = 240;
    let cost: usize = (1..=shown).map(row_cost).sum();
    assert!(cost <= ceiling, "{shown} rows cost {cost}, over {ceiling}");
    assert!(
        cost + row_cost(shown + 1) > ceiling,
        "row {} would fit",
        shown + 1
    );

    let cuts: Vec<&str> = stderr
        .lines()
        .filter(|line| line.starts_with("[truncated: shown "))
        .collect();
    let total: usize = (1..=200).map(row_cost).sum();
    assert_eq!(
        cuts,
        [format!("[truncated: shown {cost} of {total} tokens]")],
        "{stderr}"
    );
}
