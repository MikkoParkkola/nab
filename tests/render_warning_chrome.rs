// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-8749 AC8 and AC9 against a real headless Chrome: `nab fetch --render`
//! warns, once, about a link on the page the browser ended with; with `--links`
//! plus a format or a file that prints no list, the warning is still said once.
//!
//! These tests need `NAB_TEST_CHROME` (the Chrome binary). The page server,
//! the browser launcher and the command line come from `tests/common/chrome.rs`.
//! CI runs each test by its exact name.

mod common;

use common::chrome::{Mode, Start, fetch};

/// `apple.com` written with a Cyrillic letter, as punycode, and `paypal.com`
/// the same way.
const APPLE: &str = "xn--pple-43d.com";
const PAYPAL: &str = "xn--pypal-4ve.com";

/// How many stderr lines say a link imitates `domain`.
fn warnings_naming(stderr: &str, domain: &str) -> usize {
    stderr
        .lines()
        .filter(|line| line.contains("written to look like") && line.contains(domain))
        .count()
}

/// Renders `page` with `extra` arguments and returns what `nab` wrote to stderr.
fn run(page: &str, extra: &[&str]) -> String {
    run_from(page, Start::Page, extra)
}

/// [`run`] with the address the render starts from chosen; `Start::Redirect`
/// makes the address the browser ends on differ from the one asked for.
fn run_from(page: &str, start: Start, extra: &[&str]) -> String {
    let rendered = fetch(page, start, Mode::Render, extra);
    let text = String::from_utf8_lossy(&rendered.output.stderr).to_string();
    assert!(
        rendered.output.status.success(),
        "nab exited with an error:\n{text}"
    );
    text
}

/// A page whose static link imitates apple.com and which a script rewrites to
/// imitate paypal.com before the render is read.
fn script_swapped_page() -> String {
    format!(
        "<html><body><p>Sign in below.</p>\n\
         <a id=\"go\" href=\"http://{APPLE}/login\">Sign in</a>\n\
         <script>document.getElementById('go').setAttribute('href', \
         'http://{PAYPAL}/login');</script>\n\
         </body></html>"
    )
}

#[test]
#[ignore = "real Chrome via NAB_TEST_CHROME, and an interface that is not loopback"]
fn render_warns_once_about_the_link_the_rendered_page_has() {
    // The one warning must come from the rendered page: it names paypal (what
    // the script wrote) and never apple (what the static page said).
    let stderr = run(&script_swapped_page(), &["--format", "compact"]);
    assert_eq!(warnings_naming(&stderr, "paypal.com"), 1, "{stderr}");
    assert_eq!(warnings_naming(&stderr, "apple.com"), 0, "{stderr}");
}

#[test]
#[ignore = "real Chrome via NAB_TEST_CHROME, and an interface that is not loopback"]
fn render_warns_once_after_a_redirect() {
    // The same page, reached through a redirect: the warning is the rendered
    // page's, once.
    let stderr = run_from(
        &script_swapped_page(),
        Start::Redirect,
        &["--format", "compact"],
    );
    assert_eq!(warnings_naming(&stderr, "paypal.com"), 1, "{stderr}");
    assert_eq!(warnings_naming(&stderr, "apple.com"), 0, "{stderr}");
}

#[test]
#[ignore = "real Chrome via NAB_TEST_CHROME, and an interface that is not loopback"]
fn render_with_links_and_json_warns_once() {
    // `--format json` prints no list, so the carried warning is the only one.
    let page = format!(
        "<html><body><p>Sign in below.</p>\n\
         <a href=\"http://{APPLE}/login\">Sign in</a>\n\
         </body></html>"
    );
    let stderr = run(&page, &["--links", "--format", "json"]);
    assert_eq!(warnings_naming(&stderr, "apple.com"), 1, "{stderr}");
}

#[test]
#[ignore = "real Chrome via NAB_TEST_CHROME, and an interface that is not loopback"]
fn render_with_links_and_a_file_warns_once() {
    // `-o FILE` saves the page and prints no list: one warning, from the carried
    // notice.
    let page = format!(
        "<html><body><p>Sign in below.</p>\n\
         <a href=\"http://{APPLE}/login\">Sign in</a>\n\
         </body></html>"
    );
    let file = std::env::temp_dir().join(format!("nab-8749-{}.md", std::process::id()));
    let path = file.to_string_lossy().into_owned();
    let stderr = run(&page, &["--links", "--format", "compact", "-o", &path]);
    let saved = std::fs::read_to_string(&file).unwrap_or_default();
    let _ = std::fs::remove_file(&file);
    assert!(
        saved.contains("Sign in below"),
        "nothing was saved: {saved}"
    );
    assert_eq!(warnings_naming(&stderr, "apple.com"), 1, "{stderr}");
}
