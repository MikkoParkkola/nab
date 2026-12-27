// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! `nab fetch URL --pages N`, run again after a stop, asks the site only for
//! the pages it lacks (MIK-11841).

// Windows ignores the profile a test sets, so there the tests would share, and
// change, the real cache folder.
#![cfg(not(windows))]

mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use common::bench::{Bench, ORIGIN_URL, PROXY_ENV_VARS, http_bytes_response};
use common::nab_in;

/// A list of three pages. The third answers 503 while `shut` is set.
struct Shop {
    bench: Bench,
    shut: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
    home: tempfile::TempDir,
}

impl Shop {
    /// `extra` is one more header line of every page but the first.
    fn new(extra: &'static str) -> Self {
        let shut = Arc::new(AtomicBool::new(false));
        let closed = Arc::new(AtomicBool::new(false));
        let (is_shut, is_closed) = (shut.clone(), closed.clone());
        let bench = Bench::with_handler(Arc::new(move |request: &str| {
            let line = request.lines().next().unwrap_or_default();
            if line.contains("/robots.txt") {
                let rules: &[u8] = if is_closed.load(Ordering::SeqCst) {
                    b"User-agent: *\nDisallow: /lamps/page/2/\n"
                } else {
                    b"User-agent: *\nAllow: /\n"
                };
                return http_bytes_response("200 OK", Some("text/plain"), rules);
            }
            let number = (2..=3).find(|page| line.contains(&format!("/page/{page}/")));
            let number = number.unwrap_or(1);
            if number == 3 && is_shut.load(Ordering::SeqCst) {
                return http_bytes_response("503 Service Unavailable", None, b"");
            }
            let lamps: Vec<String> = (1..=3)
                .map(|lamp| {
                    format!(
                        "<li><a href='/item/{number}{lamp}'>Lamp {number}{lamp}</a> in stock</li>"
                    )
                })
                .collect();
            let next = match number {
                3 => String::new(),
                _ => format!("<a rel='next' href='/lamps/page/{}/'>next</a>", number + 1),
            };
            let extra = if number == 1 { "" } else { extra };
            let body = format!(
                "<html><body><h1>All our lamps</h1><ul class='lamps'>{}</ul>\
                 <p>Page {number} of 3</p>{next}</body></html>",
                lamps.concat()
            );
            let length = body.len();
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n{extra}\
                 Content-Length: {length}\r\nConnection: close\r\n\r\n{body}"
            )
            .into_bytes()
        }));
        let home = tempfile::tempdir().expect("a home folder");
        Self {
            bench,
            shut,
            closed,
            home,
        }
    }

    /// Runs the command; the pages it asked the site for, stdout and stderr.
    fn run(&self, options: &[&str]) -> (Vec<usize>, String, String) {
        let before = self.bench.requests().len();
        let mut command = nab_in(&self.home);
        for name in PROXY_ENV_VARS {
            command.env_remove(name);
        }
        command.env("NAB_NO_TELEMETRY", "1");
        command.args(["fetch", &format!("{ORIGIN_URL}/lamps/")]);
        command.args(["--proxy", &self.bench.url(), "--cookies", "none"]);
        let command = command.args(options).timeout(Duration::from_secs(60));
        let output = command.output().expect("nab runs");
        let asked = self.bench.requests().split_off(before);
        let pages = asked.iter().filter(|line| line.contains("/lamps/"));
        let pages = pages.map(|line| match () {
            () if line.contains("/page/2/") => 2,
            () if line.contains("/page/3/") => 3,
            () => 1,
        });
        let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
        (pages.collect(), text(&output.stdout), text(&output.stderr))
    }

    /// The files that hold pages.
    fn files(&self) -> Vec<PathBuf> {
        files(self.home.path())
            .into_iter()
            .filter(|file| {
                file.components()
                    .any(|part| part.as_os_str() == "list-pages")
            })
            .collect()
    }
}

fn files(folder: &Path) -> Vec<PathBuf> {
    let entries = std::fs::read_dir(folder).into_iter().flatten().flatten();
    entries
        .flat_map(|entry| match entry.path() {
            path if path.is_dir() => files(&path),
            path => vec![path],
        })
        .collect()
}

#[track_caller]
fn assert_whole(text: &str) {
    for lamp in [11, 13, 21, 23, 31, 33] {
        assert_eq!(text.matches(&format!("Lamp {lamp}")).count(), 1, "{text}");
    }
}

#[test]
fn a_run_after_a_refusal_asks_only_for_the_rest() {
    let shop = Shop::new("");
    shop.shut.store(true, Ordering::SeqCst);
    let (asked, _, said) = shop.run(&["--pages", "9"]);
    assert_eq!(asked, [1, 2, 3], "{said}");
    assert_eq!(shop.files().len(), 2);

    shop.shut.store(false, Ordering::SeqCst);
    let (asked, text, said) = shop.run(&["--pages", "9"]);
    assert_eq!(asked, [3], "{said}");
    assert_whole(&text);
    assert!(
        said.contains("Read 3 pages (2 from the run less than a minute ago), to the end"),
        "{said}"
    );

    assert_eq!(
        shop.files(),
        Vec::<PathBuf>::new(),
        "a finished list is kept"
    );
    let (asked, ..) = shop.run(&["--pages", "9"]);
    assert_eq!(asked, [1, 2, 3], "a finished list starts anew");
}

#[test]
fn a_larger_limit_goes_on_and_the_same_one_starts_anew() {
    let shop = Shop::new("");
    assert_eq!(shop.run(&["--pages", "2"]).0, [1, 2]);
    assert_eq!(shop.run(&["--pages", "2"]).0, [1, 2]);
    let (asked, text, _) = shop.run(&["--pages", "3", "--format", "json"]);
    assert_eq!(asked, [3]);
    let answer: serde_json::Value = serde_json::from_str(&text).expect("one JSON object");
    assert_eq!(answer["pages"]["read"], 3);
    assert_eq!(answer["pages"]["from_disk"], 2);
    assert_whole(answer["markdown"].as_str().unwrap());
}

#[test]
fn what_may_not_be_kept_is_not() {
    for (extra, option, kept) in [
        ("Cache-Control: no-store\r\n", None, 1),
        ("Cache-Control: max-age=0, Private\r\n", None, 1),
        ("", Some("--no-save"), 0),
        ("", Some("--add-header=X-Key: 1"), 0),
    ] {
        let shop = Shop::new(extra);
        let mut options = vec!["--pages", "2"];
        options.extend(option);
        let (asked, _, said) = shop.run(&options);
        assert_eq!(asked, [1, 2], "{extra}{option:?}: {said}");
        assert_eq!(shop.files().len(), kept, "{extra}{option:?}");

        options[1] = "9";
        assert_eq!(shop.run(&options).0.last(), Some(&3));
        assert_eq!(shop.files(), Vec::<PathBuf>::new(), "read to its end");
    }
}

#[test]
fn another_proxy_does_not_get_these_pages() {
    let shop = Shop::new("");
    shop.run(&["--pages", "2"]);
    let mut other = Shop::new("");
    other.home = shop.home;
    assert_eq!(other.run(&["--pages", "3"]).0, [1, 2, 3]);
    assert_eq!(other.files().len(), 2, "the first list is still there");
}

#[test]
fn a_page_robots_txt_has_closed_since_is_not_used() {
    let shop = Shop::new("");
    shop.run(&["--pages", "2"]);
    shop.closed.store(true, Ordering::SeqCst);
    let (asked, text, said) = shop.run(&["--pages", "3"]);
    assert_eq!(asked, Vec::<usize>::new(), "{said}");
    assert!(
        text.contains("Lamp 11") && !text.contains("Lamp 21"),
        "{text}"
    );
}

#[test]
fn old_and_broken_pages_are_asked_for_again() {
    let shop = Shop::new("");
    shop.run(&["--pages", "2"]);
    let mut files = shop.files();
    files.sort();
    std::fs::write(&files[1], "no page").unwrap();
    assert_eq!(shop.run(&["--pages", "3"]).0, [2, 3]);

    shop.run(&["--pages", "2"]);
    let first = shop.files().into_iter().find(|file| file.ends_with("1"));
    let first = std::fs::File::options().write(true).open(first.unwrap());
    let old = SystemTime::now() - Duration::from_secs(3700);
    first.unwrap().set_modified(old).unwrap();
    assert_eq!(shop.run(&["--pages", "3"]).0, [1, 2, 3]);
}
