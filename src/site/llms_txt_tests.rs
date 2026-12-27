// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
use super::*;

const LLMS: &str = "https://s.example/llms.txt";

fn fetched(url: &str, body: &str) -> Fetched {
    Fetched {
        url: url.to_string(),
        body: body.to_string(),
    }
}

#[test]
fn title_is_the_first_non_blank_line_heading() {
    for (body, ok) in [
        ("# Site\n> note\n", true),
        ("\n\n# Site", true),
        ("## Not the title\n", false),
        ("<!doctype html><title>x</title>", false),
        ("Site\n# later", false),
        ("", false),
    ] {
        assert_eq!(has_title(body), ok, "{body:?}");
    }
}

#[test]
fn linked_urls_resolve_against_the_llms_txt_and_drop_fragments() {
    let body = "# S\n- [A](/docs/a.md): one\n- [B](https://s.example/docs/b.md#top)\n\
                - [C](docs/c.md)\n- [Mail](mailto:x@s.example)\n- [Hash](#here)\n";
    let urls = linked_urls(body, LLMS);
    assert_eq!(
        urls,
        vec![
            "https://s.example/docs/a.md",
            "https://s.example/docs/b.md",
            "https://s.example/docs/c.md",
        ]
    );
}

#[test]
fn plan_uses_the_index_for_the_site_root_only() {
    let body = "# S\n- [A](/docs/a.md)\n";
    for (page, expected) in [
        ("https://s.example/", Use::Index),
        ("https://s.example", Use::Index),
        ("https://s.example/#top", Use::Index),
        ("https://s.example/?q=1", Use::Skip),
        ("https://s.example/other", Use::Skip),
    ] {
        assert_eq!(plan(page, LLMS, body), expected, "{page}");
    }
}

#[test]
fn plan_uses_a_markdown_copy_the_llms_txt_links() {
    let body = "# S\n- [A](/docs/a.md)\n- [B](https://s.example/docs/b)\n\
                - [C](https://other.example/docs/c.md)\n";
    let md = |u: &str| Use::Markdown(u.to_string());
    for (page, expected) in [
        (
            "https://s.example/docs/a",
            md("https://s.example/docs/a.md"),
        ),
        // A page that is itself a markdown file is just fetched.
        ("https://s.example/docs/a.md", Use::Skip),
        (
            "https://s.example/docs/a#sec",
            md("https://s.example/docs/a.md"),
        ),
        // Listed without a markdown copy: the entry is only a summary.
        ("https://s.example/docs/b", Use::Skip),
        // A link on another host is not this site's copy.
        ("https://s.example/docs/c", Use::Skip),
        ("https://s.example/docs/missing", Use::Skip),
    ] {
        assert_eq!(plan(page, LLMS, body), expected, "{page}");
    }
}

#[test]
fn accept_needs_the_same_host_and_for_the_llms_txt_a_title() {
    let ok = fetched(LLMS, "# S\n");
    assert_eq!(accept(LLMS, &ok, true).as_deref(), Some("# S\n"));
    assert_eq!(accept(LLMS, &fetched(LLMS, "<html>"), true), None);
    // A markdown copy has no title requirement.
    let page = fetched("https://s.example/docs/a.md", "text without a heading");
    assert!(accept("https://s.example/docs/a.md", &page, false).is_some());
    // Redirected to another host: not this site's file.
    let moved = fetched("https://platform.other.example/llms.txt", "# S\n");
    assert_eq!(accept(LLMS, &moved, true), None);
    let case = fetched("https://S.EXAMPLE/llms.txt", "# S\n");
    assert!(accept(LLMS, &case, true).is_some());
}

#[test]
fn only_a_cookieless_request_consults_llms_txt() {
    assert!(eligible(None));
    assert!(eligible(Some("")));
    assert!(eligible(Some("  ")));
    assert!(!eligible(Some("sid=1")));
}

/// A fetcher serving `files`, recording every URL it was asked for.
struct Site {
    files: Vec<(&'static str, &'static str)>,
    /// URLs that answer from another address: `(asked, answered from)`.
    moved: Vec<(&'static str, &'static str)>,
    calls: Mutex<Vec<String>>,
}

impl Site {
    fn new(files: Vec<(&'static str, &'static str)>) -> Self {
        Self {
            files,
            moved: Vec::new(),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn with_redirect(mut self, asked: &'static str, answered_from: &'static str) -> Self {
        self.moved.push((asked, answered_from));
        self
    }

    fn serve(&self, url: &str) -> Option<Fetched> {
        self.calls.lock().unwrap().push(url.to_string());
        let (_, body) = self.files.iter().find(|(u, _)| *u == url)?;
        let end = self
            .moved
            .iter()
            .find(|(asked, _)| *asked == url)
            .map_or(url, |(_, to)| *to);
        Some(fetched(end, body))
    }

    /// The fetcher `extract` takes: an owned URL in, a ready answer out.
    fn fetcher(&self) -> impl Fn(String) -> std::future::Ready<Option<Fetched>> + '_ {
        move |url| std::future::ready(self.serve(&url))
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

#[tokio::test]
async fn the_root_page_is_the_llms_txt_with_a_source_line() {
    let site = Site::new(vec![(LLMS, "# S\n- [A](/docs/a.md)\n")]);
    let cache = Cache::default();
    let fetch = site.fetcher();
    let content = extract("https://s.example/", &cache, Instant::now(), &fetch)
        .await
        .expect("root served from llms.txt");
    assert!(
        content
            .markdown
            .starts_with("> Source: llms.txt (https://s.example/llms.txt)\n"),
        "{}",
        content.markdown
    );
    assert!(content.markdown.contains("# S"));
    assert_eq!(content.source, LLMS);
}

#[tokio::test]
async fn a_listed_page_is_read_from_its_markdown_copy() {
    let site = Site::new(vec![
        (LLMS, "# S\n- [A](/docs/a.md)\n"),
        ("https://s.example/docs/a.md", "# A\nbody of a\n"),
    ]);
    let cache = Cache::default();
    let fetch = site.fetcher();
    let content = extract("https://s.example/docs/a", &cache, Instant::now(), &fetch)
        .await
        .expect("markdown copy used");
    assert!(content.markdown.contains("body of a"));
    assert!(
        content
            .markdown
            .starts_with("> Source: llms.txt (https://s.example/docs/a.md)\n")
    );
    assert_eq!(site.calls(), vec![LLMS, "https://s.example/docs/a.md"]);
}

#[tokio::test]
async fn an_unlisted_page_falls_through_to_the_normal_fetch() {
    let site = Site::new(vec![(LLMS, "# S\n- [A](/docs/a.md)\n")]);
    let cache = Cache::default();
    let fetch = site.fetcher();
    let content = extract("https://s.example/other", &cache, Instant::now(), &fetch).await;
    assert!(content.is_none());
}

#[tokio::test]
async fn one_llms_txt_fetch_per_host_found_or_not() {
    let found = Site::new(vec![(LLMS, "# S\n")]);
    let cache = Cache::default();
    let fetch = found.fetcher();
    let now = Instant::now();
    for page in [
        "https://s.example/",
        "https://s.example/x",
        "https://s.example/",
    ] {
        let _ = extract(page, &cache, now, &fetch).await;
    }
    assert_eq!(found.calls(), vec![LLMS]);

    let none = Site::new(Vec::new());
    let cache = Cache::default();
    let fetch = none.fetcher();
    for page in ["https://t.example/", "https://t.example/x"] {
        assert!(extract(page, &cache, now, &fetch).await.is_none());
    }
    assert_eq!(none.calls(), vec!["https://t.example/llms.txt"]);
}

#[tokio::test]
async fn a_verdict_expires_after_the_ttl() {
    let site = Site::new(vec![(LLMS, "# S\n")]);
    let cache = Cache::default();
    let fetch = site.fetcher();
    let start = Instant::now();
    let _ = extract("https://s.example/", &cache, start, &fetch).await;
    let _ = extract("https://s.example/", &cache, start + CACHE_TTL / 2, &fetch).await;
    assert_eq!(site.calls().len(), 1);
    let later = start + CACHE_TTL + Duration::from_secs(1);
    let _ = extract("https://s.example/", &cache, later, &fetch).await;
    assert_eq!(site.calls().len(), 2);
}

#[tokio::test]
async fn other_schemes_are_never_fetched() {
    let site = Site::new(Vec::new());
    let cache = Cache::default();
    let fetch = site.fetcher();
    for page in ["ftp://s.example/", "file:///etc/passwd", "not a url"] {
        assert!(
            extract(page, &cache, Instant::now(), &fetch)
                .await
                .is_none()
        );
    }
    assert_eq!(site.calls(), Vec::<String>::new());
}

#[tokio::test]
async fn the_cache_forgets_everything_when_it_fills() {
    let cache = Cache::default();
    let now = Instant::now();
    for n in 0..=CACHE_HOSTS {
        let origin = format!("https://h{n}.example");
        let index = Index {
            url: format!("{origin}/llms.txt"),
            body: "# x".to_string(),
        };
        cache.store(&origin, now, Some(Arc::new(index)));
    }
    assert!(cache.hosts.lock().unwrap().len() <= CACHE_HOSTS);
    // The newest host survived the clearing; the first did not.
    assert!(matches!(
        cache.lookup("https://h256.example", now),
        Cached::Served(_)
    ));
    assert!(matches!(
        cache.lookup("https://h0.example", now),
        Cached::Unknown
    ));
    // A host stored as serving none is remembered as such.
    cache.store("https://none.example", now, None);
    assert!(matches!(
        cache.lookup("https://none.example", now),
        Cached::NotServed
    ));
}

#[test]
fn decode_text_needs_non_empty_valid_text() {
    assert_eq!(decode_text(b"# S\n").as_deref(), Some("# S\n"));
    for bad in [&b""[..], b"  \n\t", b"\xff\xfe# S", b"# S\0\0binary"] {
        assert_eq!(decode_text(bad), None, "{bad:?}");
    }
}

#[test]
fn usable_is_a_complete_200_that_is_not_html() {
    assert!(usable(200, false, "text/plain; charset=utf-8"));
    assert!(usable(200, false, "text/markdown"));
    // A partial answer, one cut at the size cap, an error and a web page.
    assert!(!usable(206, false, "text/plain"));
    assert!(!usable(200, true, "text/plain"));
    assert!(!usable(404, false, "text/plain"));
    assert!(!usable(200, false, "text/html; charset=utf-8"));
}

#[test]
fn a_blank_body_is_never_accepted() {
    for need_title in [true, false] {
        assert_eq!(accept(LLMS, &fetched(LLMS, "  \n"), need_title), None);
    }
}

#[test]
fn the_markdown_copy_is_the_path_plus_md_and_keeps_the_query() {
    let body = "# S\n- [A](/docs/a.md?lang=fi)\n- [B](/docs/b.md)\n- [C](/docs/c.md)\n";
    let md = |u: &str| Use::Markdown(u.to_string());
    for (page, expected) in [
        (
            "https://s.example/docs/a?lang=fi",
            md("https://s.example/docs/a.md?lang=fi"),
        ),
        // A trailing slash and an .html page name both map to the .md copy.
        (
            "https://s.example/docs/b/",
            md("https://s.example/docs/b.md"),
        ),
        (
            "https://s.example/docs/c.html",
            md("https://s.example/docs/c.md"),
        ),
        // The query is part of the page: a link without it is not its copy.
        ("https://s.example/docs/b?lang=fi", Use::Skip),
    ] {
        assert_eq!(plan(page, LLMS, body), expected, "{page}");
    }
}

#[test]
fn a_page_that_is_itself_a_markdown_file_is_fetched_the_normal_way() {
    let body = "# S\n- [A](/docs/a.md)\n";
    assert_eq!(plan("https://s.example/docs/a.md", LLMS, body), Use::Skip);
}

#[test]
fn relative_links_resolve_against_the_file_that_was_read() {
    // The llms.txt was served from a sub-path after a redirect.
    let index_url = "https://s.example/sub/llms.txt";
    let body = "# S\n- [A](a.md)\n";
    assert_eq!(
        plan("https://s.example/sub/a", index_url, body),
        Use::Markdown("https://s.example/sub/a.md".to_string())
    );
}

#[test]
fn links_in_images_and_code_are_not_page_links() {
    let body = "# S\n![logo](/img/logo.png)\n- [A](/docs/a.md)\n`[X](/docs/x.md)`\n\
                ```\n[Y](/docs/y.md)\n```\n- [Z](</docs/with space.md>)\n";
    assert_eq!(
        linked_urls(body, LLMS),
        vec![
            "https://s.example/docs/a.md",
            "https://s.example/docs/with%20space.md",
        ]
    );
}

#[tokio::test]
async fn links_resolve_against_where_the_llms_txt_was_really_read() {
    // The llms.txt answers from a sub-path (a redirect); its relative link
    // belongs to that path, and the copy is named by its final address.
    let site = Site::new(vec![
        (LLMS, "# S\n- [A](a.md)\n"),
        ("https://s.example/sub/a.md", "# A\nbody of a\n"),
    ])
    .with_redirect(LLMS, "https://s.example/sub/llms.txt");
    let cache = Cache::default();
    let fetch = site.fetcher();
    let content = extract("https://s.example/sub/a", &cache, Instant::now(), &fetch)
        .await
        .expect("the copy is found through the redirected index");
    assert_eq!(content.source, "https://s.example/sub/a.md");
    assert!(content.markdown.contains("body of a"));
}

#[test]
fn a_long_line_of_link_openers_stays_linear() {
    // One `[`, thousands of `](x`, a single `)` at the end: each `](` used to
    // take everything up to that `)` again, so the targets grew quadratically.
    let line = format!("[a{})", "](x".repeat(2_000));
    let body = format!("# S\n{line}\n");
    let urls = linked_urls(&body, LLMS);
    let bytes: usize = urls.iter().map(String::len).sum();
    assert!(urls.len() <= 1, "{} targets", urls.len());
    assert!(bytes <= 2 * line.len() + 64, "{bytes} bytes of targets");
}

#[test]
fn a_closing_bracket_without_an_opening_one_is_not_a_link() {
    assert_eq!(
        linked_urls("# S\nplain ](/docs/a.md) text\n", LLMS),
        Vec::<String>::new()
    );
}

#[test]
fn a_code_span_closes_only_on_a_run_of_the_same_length() {
    // The double-backtick span holds a lone backtick and a link-shaped text.
    let body = "# S\n- ``a`b [x](/y)`` and [ok](/z)\n- `[c](/c)` then [d](/d)\n";
    assert_eq!(
        linked_urls(body, LLMS),
        vec!["https://s.example/z", "https://s.example/d"]
    );
}

#[test]
fn a_web_page_served_as_text_is_not_a_llms_txt() {
    for page in [
        &b"<!DOCTYPE html>\n<html><body>Not found</body></html>"[..],
        b"  \n<!doctype HTML><html>",
        b"<HTML lang=\"en\"><head>",
    ] {
        assert_eq!(decode_text(page), None, "{page:?}");
    }
    // A markdown file that mentions html later is fine.
    assert!(decode_text(b"# S\nsee <html> tags\n").is_some());
}

#[tokio::test]
async fn a_lookup_that_runs_out_of_time_is_remembered_as_not_served() {
    let cache = Cache::default();
    let never = |_url: String| std::future::pending::<Option<Fetched>>();
    let now = Instant::now();
    let found = extract_bounded(
        "https://s.example/page",
        &cache,
        now,
        &never,
        Duration::from_millis(20),
    )
    .await;
    assert!(found.is_none());
    assert!(matches!(
        cache.lookup("https://s.example", now),
        Cached::NotServed
    ));
}

#[tokio::test]
async fn a_slow_markdown_copy_does_not_discard_the_cached_llms_txt() {
    let cache = Cache::default();
    let now = Instant::now();
    let index = Index {
        url: LLMS.to_string(),
        body: "# S\n- [A](/docs/a.md)\n".to_string(),
    };
    cache.store("https://s.example", now, Some(Arc::new(index)));
    let never = |_url: String| std::future::pending::<Option<Fetched>>();
    let found = extract_bounded(
        "https://s.example/docs/a",
        &cache,
        now,
        &never,
        Duration::from_millis(20),
    )
    .await;
    assert!(found.is_none());
    assert!(matches!(
        cache.lookup("https://s.example", now),
        Cached::Served(_)
    ));
}

#[test]
fn a_line_under_the_cap_is_scanned_in_linear_time() {
    // About 3 KB: under the line cap, so the scanner really runs on it.
    let line = format!("[a{})", "](x".repeat(1_000));
    let urls = linked_urls(&format!("# S\n{line}\n"), LLMS);
    let bytes: usize = urls.iter().map(String::len).sum();
    assert_eq!(urls.len(), 1);
    assert!(bytes <= 2 * line.len() + 64, "{bytes} bytes of targets");
}

#[test]
fn a_line_longer_than_the_cap_is_not_scanned() {
    let body = format!("# S\n[a](/x.md) {}\n- [b](/y.md)\n", "z".repeat(5_000));
    // Only the short line's link is found.
    assert_eq!(linked_urls(&body, LLMS), vec!["https://s.example/y.md"]);
}

#[test]
fn many_backtick_runs_of_different_lengths_are_scanned_in_bounded_time() {
    // Runs of 1, 2, 3, ... backticks separated by spaces, none ever closed by
    // an equal run: every opener fails to match.
    let mut line = String::new();
    for run in 1..=60 {
        line.push_str(&"`".repeat(run));
        line.push(' ');
    }
    let started = std::time::Instant::now();
    let _ = linked_urls(&format!("# S\n{line}[ok](/z)\n"), LLMS);
    assert!(started.elapsed() < Duration::from_secs(1));
}
