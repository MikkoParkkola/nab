// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Tests of the `--stealth` route's decisions, with a recorder at the boundary
//! the route sends through (MIK-6365).

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Mutex;

use super::*;
use crate::OutputFormat;

const LISTED: &str = "https://www.partner.test/page";

fn list() -> Vec<String> {
    vec!["partner.test".to_owned()]
}

fn cfg(url: &str) -> FetchConfig {
    FetchConfig::for_url(url.to_owned(), OutputFormat::Full)
}

/// The transport that records what the route asks of it.
struct Recorder {
    calls: Mutex<Vec<String>>,
    address_fails: bool,
    pinned: Mutex<Option<SocketAddr>>,
}

/// The address the recorder's policy "approves".
fn approved() -> SocketAddr {
    SocketAddr::from(([203, 0, 113, 9], 443))
}

impl Recorder {
    fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            address_fails: false,
            pinned: Mutex::new(None),
        }
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

impl Stealth for Recorder {
    #[allow(clippy::unused_async_trait_impl)] // the trait's methods are async; this recorder awaits nothing
    async fn address_ok(&self, url: &str) -> Result<SocketAddr> {
        self.calls.lock().unwrap().push(format!("address_ok {url}"));
        if self.address_fails {
            bail!("address refused");
        }
        Ok(approved())
    }

    #[allow(clippy::unused_async_trait_impl)] // see above
    async fn send(&self, url: &str, _cookies: Option<&str>, pinned: SocketAddr) -> Result<Sent> {
        self.calls.lock().unwrap().push(format!("send {url}"));
        *self.pinned.lock().unwrap() = Some(pinned);
        Ok(Sent {
            status: 200,
            content_type: "text/html".to_owned(),
            body: "hello".to_owned(),
        })
    }
}

// ── the route ────────────────────────────────────────────────────────────────

#[test]
fn without_the_flag_every_host_takes_the_ordinary_client() {
    for url in [
        LISTED,
        "https://unlisted.test/",
        "https://www.linkedin.com/in/x",
    ] {
        assert_eq!(
            route(false, url, &list()).unwrap(),
            Route::Ordinary,
            "{url}"
        );
    }
}

#[test]
fn with_the_flag_a_listed_host_takes_the_impersonating_client() {
    for url in [
        LISTED,
        "https://partner.test/",
        "https://a.b.partner.test/x?y=z",
    ] {
        assert_eq!(
            route(true, url, &list()).unwrap(),
            Route::Impersonating,
            "{url}"
        );
    }
}

#[test]
fn with_the_flag_anything_else_is_refused_and_the_message_names_the_setting() {
    let refused = [
        ("https://unlisted.test/", "NAB_STEALTH_ALLOWLIST"),
        ("https://evil-partner.test/", "NAB_STEALTH_ALLOWLIST"),
        ("https://www.linkedin.com/in/x", "NAB_STEALTH_ALLOWLIST"),
        ("http://www.partner.test/", "not https"),
        ("https://ada:secret@www.partner.test/", "user info"),
    ];
    for (url, reason) in refused {
        let message = route(true, url, &list()).unwrap_err().to_string();
        assert!(
            message.starts_with("--stealth: refused,"),
            "{url}: {message}"
        );
        assert!(message.contains(reason), "{url}: {message}");
        assert!(!message.contains("secret"), "{message}");
    }
    // An empty list refuses even the host the library knows by itself.
    assert!(route(true, "https://www.linkedin.com/in/x", &[]).is_err());
}

#[test]
fn the_list_reads_host_names_and_skips_everything_else() {
    let parsed = parse_allowlist(
        "Partner.test, docs.example.org. ,, https://x.test, a b, user@h.test, h.test:8443, /p",
    );
    assert_eq!(parsed, ["partner.test", "docs.example.org"]);
    assert_eq!(parse_allowlist(""), Vec::<String>::new());
    assert_eq!(parse_allowlist(" , ,"), Vec::<String>::new());
}

#[test]
fn an_entry_without_a_dot_is_skipped_and_matches_nothing() {
    // A typo or a bare suffix must not list a whole suffix.
    assert_eq!(
        parse_allowlist("com, test, localhost, ok.test"),
        ["ok.test"]
    );
    let bare = vec!["com".to_owned(), "test".to_owned()];
    assert!(!listed(&bare, "example.com"));
    assert!(!listed(&bare, "a.b.test"));
    assert!(route(true, "https://example.com/", &bare).is_err());
}

// ── the whole route, through the recorder ────────────────────────────────────

#[tokio::test]
async fn a_listed_host_sends_once_after_the_address_check_to_the_approved_address() {
    let recorder = Recorder::new();
    let sent = run(&cfg(LISTED), &list(), None, || None, &recorder)
        .await
        .unwrap();
    assert_eq!(sent.body, "hello");
    assert_eq!(
        recorder.calls(),
        [format!("address_ok {LISTED}"), format!("send {LISTED}")]
    );
    assert_eq!(*recorder.pinned.lock().unwrap(), Some(approved()));
}

#[tokio::test]
async fn an_unlisted_host_is_refused_before_any_address_check_or_send() {
    let recorder = Recorder::new();
    let error = run(
        &cfg("https://unlisted.test/"),
        &list(),
        None,
        || None,
        &recorder,
    )
    .await
    .err()
    .expect("must refuse");
    assert!(
        error.to_string().starts_with("--stealth: refused,"),
        "{error}"
    );
    assert!(recorder.calls().is_empty(), "{:?}", recorder.calls());
}

#[tokio::test]
async fn a_refused_address_ends_the_route_before_the_send_and_the_cookie_lookup() {
    let recorder = Recorder {
        address_fails: true,
        ..Recorder::new()
    };
    let looked_up = Mutex::new(false);
    let outcome = run(
        &cfg(LISTED),
        &list(),
        None,
        || {
            *looked_up.lock().unwrap() = true;
            None
        },
        &recorder,
    )
    .await;
    assert!(outcome.is_err());
    assert_eq!(recorder.calls(), [format!("address_ok {LISTED}")]);
    assert!(
        !*looked_up.lock().unwrap(),
        "browser cookies read for a refused request"
    );
}

#[tokio::test]
async fn a_local_refusal_comes_before_everything_else() {
    let recorder = Recorder::new();
    let mut with_render = cfg(LISTED);
    with_render.render = true;
    let error = run(&with_render, &list(), None, || None, &recorder)
        .await
        .err()
        .expect("must refuse");
    assert!(error.to_string().contains("--render"), "{error}");
    assert!(recorder.calls().is_empty(), "{:?}", recorder.calls());
}

// ── what the command line may say ────────────────────────────────────────────

#[test]
fn options_a_text_response_cannot_honour_are_refused_before_any_request() {
    type Change = fn(&mut FetchConfig);
    let changes: [(&str, Change); 21] = [
        ("a method other than GET", |c| c.method = "POST".to_owned()),
        ("a method other than GET", |c| c.method = "get".to_owned()),
        ("--headers", |c| c.show_headers = true),
        ("--capture-cookies", |c| c.capture_cookies = true),
        ("-o is not supported", |c| {
            c.output_file = Some(PathBuf::from("page.md"));
        }),
        ("--render", |c| c.render = true),
        ("--render", |c| c.render_dom = true),
        ("--render", |c| c.interactive = true),
        ("--batch", |c| c.batch_file = Some("urls.txt".to_owned())),
        ("--warmup-url", |c| {
            c.warmup_url = Some("https://w.test/".to_owned());
        }),
        ("a proxy", |c| {
            c.proxy = Some("http://192.0.2.9:3128".to_owned());
        }),
        ("a proxy", |c| c.tor = true),
        ("--data", |c| c.data = Some("a=b".to_owned())),
        ("--add-header", |c| {
            c.custom_headers = vec!["X-Thing: 1".to_owned()];
        }),
        ("--1password", |c| c.use_1password = true),
        ("--raw-html", |c| c.raw_html = true),
        ("--links", |c| c.links = true),
        ("--focus", |c| c.focus = Some("pricing".to_owned())),
        ("--diff", |c| c.show_diff = true),
        ("--max-output-tokens", |c| c.max_output_tokens = Some(100)),
        ("--detect-labyrinth", |c| c.detect_labyrinth = true),
    ];
    for (needle, change) in changes {
        let mut config = cfg(LISTED);
        change(&mut config);
        let message = local_refusal(&config, None).unwrap_or_default();
        assert!(
            message.starts_with("--stealth: refused,"),
            "{needle}: {message}"
        );
        assert!(message.contains(needle), "{needle}: {message}");
    }
    let message = local_refusal(&cfg(LISTED), Some("HTTPS_PROXY")).unwrap_or_default();
    assert!(message.contains("a proxy"), "{message}");
}

#[test]
fn a_plain_get_has_no_local_refusal_and_no_redirect_option_is_needed() {
    assert_eq!(local_refusal(&cfg(LISTED), None), None);
    // This route follows no redirect whatever is asked, so --no-redirect is met.
    let mut no_redirect = cfg(LISTED);
    no_redirect.no_redirect = true;
    assert_eq!(local_refusal(&no_redirect, None), None);
}
