// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Deep pages: converted on a large stack, or refused, never cut.
//!
//! The converter, the readability crate and nab's own clean-ups walk the DOM
//! recursively, so a page nested thousands of elements deep would overflow
//! the stack and abort the process. [`guarded`] runs a conversion after
//! measuring the page: shallow pages run as before, deeper ones on a thread
//! whose stack holds [`HARD_LIMIT`] levels, and a page deeper than that is
//! refused with [`Refused`]. The depth comes from html5ever's own parse, fed
//! in chunks, so it is exact, and a page that nests past the limit stops the
//! parse early instead of making it crawl (its cost grows with the square of
//! the depth).

use std::cell::Cell;

use html5ever::tendril::TendrilSink;
use scraper::{Html, HtmlTreeSink};

/// Deepest element nesting converted. Real pages stay far below it.
pub(crate) const HARD_LIMIT: usize = 4_096;

/// Up to this depth a conversion runs on the caller's stack (a runtime
/// worker's 2 MiB converts 512 levels in a debug build).
const SHALLOW: usize = 200;

/// Depth a raw conversion may reach in place on the caller's stack: above
/// [`SHALLOW`], since clean-ups and wrappers can add a few levels to a page
/// that just passed, and well under the 512 levels a 2 MiB stack converts.
const IN_PLACE_ROOM: usize = 300;

/// Stack of the thread a deeper page converts on. A level costs about 3 KB
/// of stack in a debug build (measured: 2 MiB overflowed at 768 levels), so
/// [`HARD_LIMIT`] levels need about 12 MiB; this leaves a wide margin.
const DEEP_STACK: usize = 64 << 20;

/// Bytes fed to the parser between two depth checks.
const CHUNK: usize = 16 << 10;

/// Why a page was not converted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Refused {
    /// Its elements nest deeper than [`HARD_LIMIT`].
    TooDeep,
    /// It needs the large-stack thread and none could be started.
    NoThread,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refused::TooDeep => write!(
                f,
                "page not converted: its elements nest deeper than {HARD_LIMIT} levels"
            ),
            Refused::NoThread => write!(
                f,
                "page not converted: no thread could be started for its deep nesting"
            ),
        }
    }
}

impl std::error::Error for Refused {}

thread_local! {
    /// Set on the large-stack thread: a nested guard there (HTML carried in
    /// the page's data) still measures, but needs no thread of its own.
    static ON_DEEP_STACK: Cell<bool> = const { Cell::new(false) };
}

/// Deepest element nesting of a parsed page, without recursion.
fn element_depth(document: &Html) -> usize {
    use ego_tree::iter::Edge;
    let (mut depth, mut deepest) = (0usize, 0usize);
    for edge in document.tree.root().traverse() {
        match edge {
            Edge::Open(n) if n.value().is_element() => {
                depth += 1;
                deepest = deepest.max(depth);
            }
            Edge::Close(n) if n.value().is_element() => depth -= 1,
            _ => {}
        }
    }
    deepest
}

/// The element depth of `html`, parsed by html5ever in [`CHUNK`]s; the whole
/// tree is measured after every chunk, so the parse stops as soon as any
/// branch passes [`HARD_LIMIT`].
fn measure(html: &str) -> Result<usize, Refused> {
    let sink = HtmlTreeSink::new(Html::new_document());
    let mut parser = html5ever::driver::parse_document(sink, html5ever::ParseOpts::default());
    let mut start = 0;
    while start < html.len() {
        // The walk visits the whole tree, so its spacing grows with the page
        // (a 64th of what is parsed): the total stays linear in the page size.
        let step = CHUNK.max(start / 64);
        let mut end = (start + step).min(html.len());
        while !html.is_char_boundary(end) {
            end += 1;
        }
        parser.process(html[start..end].into());
        if element_depth(&parser.tokenizer.sink.sink.0.borrow()) > HARD_LIMIT {
            return Err(Refused::TooDeep);
        }
        start = end;
    }
    let depth = element_depth(&parser.finish());
    if depth > HARD_LIMIT {
        return Err(Refused::TooDeep);
    }
    Ok(depth)
}

/// `work` on `html`, run in place, never on a thread of its own: for a
/// function that holds only part of a conversion (code blocks are stashed
/// per thread and restored by its caller). `html` within the depth this
/// stack is proven for ([`HARD_LIMIT`] on the large stack, [`IN_PLACE_ROOM`]
/// elsewhere) runs; deeper is refused, which such a caller treats as a miss.
pub(crate) fn in_place<T>(html: &str, work: impl FnOnce() -> T) -> Result<T, Refused> {
    let depth = measure(html)?;
    let room = if ON_DEEP_STACK.with(Cell::get) {
        HARD_LIMIT
    } else {
        IN_PLACE_ROOM
    };
    if depth > room {
        return Err(Refused::TooDeep);
    }
    Ok(work())
}

/// Whether this is the large-stack thread, so the page is a deep one.
pub(crate) fn on_deep_stack() -> bool {
    ON_DEEP_STACK.with(Cell::get)
}

/// `work` (a conversion of `html`) run where the depth of `html` allows: on
/// this thread when shallow or already on the large stack, on a scoped
/// thread with [`DEEP_STACK`] when deeper, refused beyond [`HARD_LIMIT`].
/// Every call measures `html` itself, so HTML carried inside a page (a
/// JSON-LD or SPA string, one text node to the page's own measurement) is
/// measured too. The page is never changed.
pub(crate) fn guarded<T: Send>(html: &str, work: impl FnOnce() -> T + Send) -> Result<T, Refused> {
    let depth = measure(html)?;
    if depth <= SHALLOW || ON_DEEP_STACK.with(Cell::get) {
        return Ok(work());
    }
    let run = move || {
        ON_DEEP_STACK.with(|on| on.set(true));
        work()
    };
    let joined = std::thread::scope(|scope| {
        std::thread::Builder::new()
            .name("nab-deep-page".into())
            .stack_size(DEEP_STACK)
            .spawn_scoped(scope, run)
            .map(std::thread::ScopedJoinHandle::join)
    });
    match joined {
        Ok(Ok(out)) => Ok(out),
        Ok(Err(panic)) => std::panic::resume_unwind(panic),
        // No thread for it (out of memory or threads): refused, not aborted.
        Err(_) => Err(Refused::NoThread),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::content::ContentRouter;

    /// A deep page whose article is the deep text, so every path keeps it.
    pub(crate) fn deep_article(prefix: &str, depth: usize, inner: &str) -> String {
        let prose = "This sentence is ordinary article prose that a reader would keep. ".repeat(8);
        format!(
            "<html><body><article><p>MARKER-BEFORE {prose}</p>{prefix}{}<p>MARKER-INNER {inner} {prose}</p>{}<p>MARKER-AFTER {prose}</p></article></body></html>",
            "<div>".repeat(depth),
            "</div>".repeat(depth)
        )
    }

    fn router(html: &str) -> anyhow::Result<String> {
        let url = Some("https://example.org/deep");
        ContentRouter::new()
            .convert_with_url(html.as_bytes(), "text/html", url)
            .map(|r| r.markdown)
    }

    /// The deep cases, run by [`deep_pages_in_a_subprocess`] in a child
    /// process on a runtime worker's 2 MiB stack: an overflow would abort
    /// only the child.
    #[test]
    #[ignore = "run by deep_pages_in_a_subprocess"]
    fn deep_pages_child() {
        let run = std::thread::Builder::new()
            .stack_size(2 << 20)
            .spawn(|| {
                for depth in [190, 300, 1_000, 4_000] {
                    let md = router(&deep_article("", depth, "")).expect("converted");
                    assert!(md.contains("MARKER-INNER"), "{depth}: inner text lost");
                }
                // Hidden text deep in the page is still removed.
                let hidden = "<span style=\"display:none\">HIDDEN-SECRET</span>";
                let md = router(&deep_article("", 1_000, hidden)).expect("converted");
                assert!(md.contains("MARKER-INNER"), "{md}");
                assert!(!md.contains("HIDDEN-SECRET"), "{md}");
                // Too deep: refused fast, with the limit named.
                let started = std::time::Instant::now();
                let err = router(&deep_article("", 20_000, "")).expect_err("refused");
                assert!(err.to_string().contains("4096"), "{err}");
                // Shapes a pre-parse scan misread: the parser decides.
                for prefix in ["<svg><style>", "<!-- x --!>", "<noscript>", "<a title=\"x>"] {
                    let _ = router(&deep_article(prefix, 20_000, ""));
                }
                let took = started.elapsed();
                assert!(took.as_secs() < 30, "deep pages took {took:?}");
                // A table without its optional end tags is the same table.
                let rows = |close: &str| {
                    (0..1_000)
                        .map(|i| format!("<tr><td>r{i}a{close}<td>r{i}b{close}"))
                        .collect::<Vec<_>>()
                        .concat()
                };
                let open = router(&format!("<table>{}</table>", rows(""))).expect("open");
                let closed = router(&format!("<table>{}</table>", rows("</td>"))).expect("closed");
                assert_eq!(open, closed);
                assert!(open.contains("r999b"), "rows lost");
                embedded_deep_content();
                edges_of_the_measurement();
            })
            .expect("spawn");
        run.join().expect("deep cases");
    }

    /// Foster parenting, a comment at the limit, and code blocks of an
    /// article converted on the large stack.
    fn edges_of_the_measurement() {
        // Shapes whose deep branch is not the tree's last one are refused
        // early too.
        let shapes = [
            "<html><body><table>",
            "<html><body></body></html><!--x-->",
            "<html><body></body><!--x-->",
            "<template>",
        ];
        for shape in shapes {
            let started = std::time::Instant::now();
            let page = format!("{shape}{}x", "<div>".repeat(30_000));
            let err = router(&page).expect_err("refused");
            assert!(err.to_string().contains("4096"), "{shape}: {err}");
            let took = started.elapsed();
            // A parse that crawls (the cost grows with the square of the
            // depth) takes far longer than this at 30,000 levels.
            assert!(took.as_secs() < 10, "{shape} took {took:?}");
        }
        // Exactly the limit, a comment in the deepest element: converted
        // (html and body are two of the levels).
        let at_limit = format!(
            "<html><body>{}<!-- c -->AT-LIMIT{}</body></html>",
            "<div>".repeat(HARD_LIMIT - 2),
            "</div>".repeat(HARD_LIMIT - 2)
        );
        assert!(router(&at_limit).expect("converted").contains("AT-LIMIT"));
        // An article converted alone keeps its code across the thread.
        let article = crate::content::readability::Article {
            title: "T".into(),
            content_html: format!(
                "{}<pre><code class=\"language-rust\">fn deep() {{}}</code></pre><p>after</p>{}",
                "<div>".repeat(1_000),
                "</div>".repeat(1_000)
            ),
            excerpt: String::new(),
            text_content: "fn deep() {} after".into(),
            source: crate::content::readability::ArticleSource::Generic,
        };
        let md = crate::content::readability::article_to_markdown(&article);
        assert!(md.contains("```rust\nfn deep() {}\n```"), "code lost: {md}");
    }

    /// HTML carried inside the page's data (JSON-LD, SPA payloads) is one
    /// flat text node to the page's measurement: it is measured on its own.
    fn embedded_deep_content() {
        let nested = |depth: usize, marker: &str| {
            let (open, close) = ("<div>".repeat(depth), "</div>".repeat(depth));
            format!("{open}<p>{marker}</p>{close}")
        };
        for depth in [1_000, 20_000] {
            // Converted, the embedded text must come through, so that page
            // has no text of its own (with some, nab prefers the page's text
            // at any depth); refused, the page's own text must remain.
            let own = if depth == 1_000 {
                ""
            } else {
                "This sentence is the page's own text."
            };
            let pages = [
                (
                    "description",
                    format!(
                        "<html><head><script type=\"application/ld+json\">{{\"@type\":\"Article\",\"headline\":\"H\",\"description\":\"{}\"}}</script></head><body></body></html>",
                        nested(depth, "DEEP-DESC")
                    ),
                    "DEEP-DESC",
                ),
                (
                    "articleBody",
                    format!(
                        "<html><head><script type=\"application/ld+json\">{{\"@type\":\"Article\",\"headline\":\"H\",\"articleBody\":\"{}\"}}</script></head><body><article><p>{own}</p></article></body></html>",
                        nested(depth, "DEEP-BODY")
                    ),
                    "DEEP-BODY",
                ),
                (
                    "spa",
                    format!(
                        "<html><body><div id=\"__next\"><p>{own}</p></div><script id=\"__NEXT_DATA__\" type=\"application/json\">{{\"props\":{{\"pageProps\":{{\"post\":{{\"title\":\"T\",\"content\":\"{}\"}}}}}}}}</script></body></html>",
                        nested(depth, "DEEP-SPA")
                    ),
                    "DEEP-SPA",
                ),
            ];
            for (name, page, marker) in pages {
                let md = router(&page).unwrap_or_else(|e| panic!("{name} {depth}: {e}"));
                let case = format!("{name} {depth}");
                assert!(!md.contains("not converted"), "{case}: refusal as text");
                if depth == 1_000 {
                    // Converted: the embedded text itself is there.
                    assert!(md.contains(marker), "{case}: {md}");
                } else if name != "description" {
                    // Refused: a miss, so the page's own text is used.
                    assert!(md.contains("page's own text"), "{case}: {md}");
                }
            }
        }
    }

    /// Pages that measure exactly 199, 200 and 201 levels: the first two run
    /// on the caller's stack, where the clean-ups and the article wrapper may
    /// add levels; text and code survive every time.
    #[test]
    fn pages_at_the_shallow_limit_keep_text_and_code() {
        let prose = "Ordinary article prose a reader keeps. ".repeat(8);
        // `levels` of divs, then pre > code (2) and a paragraph (1).
        let body = |levels: usize| {
            let (open, close) = ("<div>".repeat(levels), "</div>".repeat(levels));
            let code = "<pre><code>fn edge() {}</code></pre>";
            format!("{open}{code}<p>MARKER-INNER {prose}</p>{close}")
        };
        for depth in [SHALLOW - 1, SHALLOW, SHALLOW + 1] {
            // html, body, article and pre > code around the divs.
            let inner = body(depth - 5);
            let page = format!("<html><body><article>{inner}</article></body></html>");
            assert_eq!(measure(&page), Ok(depth));
            let md = router(&page).expect("converted");
            assert!(md.contains("MARKER-INNER"), "{depth}: router text lost");
            assert!(md.contains("fn edge() {}"), "{depth}: router code lost");
            // The fragment gains html and body when parsed.
            let fragment = body(depth - 4);
            assert_eq!(measure(&fragment), Ok(depth));
            let article = crate::content::readability::Article {
                title: "T".into(),
                content_html: fragment,
                excerpt: String::new(),
                text_content: "fn edge() {} MARKER-INNER".into(),
                source: crate::content::readability::ArticleSource::Generic,
            };
            let md = crate::content::readability::article_to_markdown(&article);
            let case = format!("{depth}: article");
            assert!(md.contains("MARKER-INNER"), "{case} text lost: {md}");
            let fence = "```\nfn edge() {}\n```";
            assert!(md.contains(fence), "{case} code lost: {md}");
        }
    }

    #[test]
    fn deep_pages_in_a_subprocess() {
        use std::io::{Read, Seek};
        // Files, not pipes: a long failure report cannot block the child.
        let mut out = tempfile::tempfile().expect("stdout file");
        let mut err = tempfile::tempfile().expect("stderr file");
        let mut child = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args(["--exact", "--include-ignored", "--test-threads=1"])
            .args([
                "content::depth::tests::deep_pages_child",
                "site::css_extractor::tests::deep_page_child",
            ])
            .stdout(out.try_clone().expect("stdout handle"))
            .stderr(err.try_clone().expect("stderr handle"))
            .spawn()
            .expect("run the child");
        // A stuck child (a parse that crawls) is killed, not waited for.
        let deadline = std::time::Instant::now() + std::time::Duration::from_mins(15);
        let status = loop {
            if let Some(status) = child.try_wait().expect("child state") {
                break status;
            }
            if std::time::Instant::now() > deadline {
                child.kill().expect("kill the stuck child");
                panic!("the deep-page child ran past its deadline");
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        };
        let (mut report, mut errors) = (String::new(), String::new());
        out.rewind().expect("rewind stdout");
        out.read_to_string(&mut report).expect("child stdout");
        err.rewind().expect("rewind stderr");
        err.read_to_string(&mut errors).expect("child stderr");
        assert!(status.success(), "{report}{errors}");
        assert!(report.contains("2 passed"), "{report}");
    }

    /// Shapes whose deep branch is not the last one in the tree: the
    /// measurement sees them all.
    #[test]
    fn the_measurement_sees_every_branch() {
        let prefixes = [
            "<html><body><table>",
            "<html><body></body></html><!--x-->",
            "<html><body></body><!--x-->",
            "<template>",
        ];
        for prefix in prefixes {
            let html = format!("{prefix}{}x", "<div>".repeat(3_000));
            let document = Html::parse_document(&html);
            let depth = element_depth(&document);
            assert!(depth >= 3_000, "{prefix}: measured {depth}");
        }
    }

    #[test]
    fn a_nested_guard_measures_its_own_html_and_stays_on_the_large_stack() {
        let page = deep_article("", 300, "");
        let on_deep = guarded(&page, || ON_DEEP_STACK.with(Cell::get));
        assert_eq!(on_deep, Ok(true));
        assert!(!ON_DEEP_STACK.with(Cell::get));
        // A nested guard refuses its own too-deep HTML, whatever the page.
        let deep = format!("{}x", "<div>".repeat(HARD_LIMIT + 10));
        let nested = guarded("<p>shallow</p>", || guarded(&deep, || ()));
        assert_eq!(nested, Ok(Err(Refused::TooDeep)));
        assert!(Refused::NoThread.to_string().contains("thread"));
    }
}
