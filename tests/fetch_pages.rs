// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! `nab fetch URL --pages N` (MIK-11840): the pages of a list come back as one
//! list, by the rules of robots.txt, and the run says why it stopped.

mod common;

use std::time::Duration;

use common::bench::{Bench, ORIGIN_URL, PROXY_ENV_VARS, Route};
use common::nab;

const ROBOTS: &str = "User-agent: *\nDisallow: /lamps/page/4/\n";

fn page(number: usize, lamps: &[&str]) -> String {
    let lamps: Vec<String> = lamps
        .iter()
        .map(|lamp| format!("<li><a href='/item/{lamp}'>Lamp {lamp}</a> in stock</li>"))
        .collect();
    let lamps = lamps.concat();
    let next = number + 1;
    format!(
        "<html><body><h1>All our lamps</h1><p>We ship every day of the week.</p>\
         <ul class='lamps'>{lamps}</ul><p>Page {number} of 4</p>\
         <a rel='next' href='/lamps/page/{next}/'>next</a></body></html>"
    )
}

fn bench(robots: &'static str) -> Bench {
    Bench::routed(vec![
        Route::ok("/robots.txt", "text/plain", robots),
        Route::html("/lamps/", page(1, &["a1", "a2", "a3"])),
        Route::html("/lamps/page/2/", page(2, &["b1", "b2", "b3"])),
        Route::html("/lamps/page/3/", page(3, &["c1", "c2", "c3"])),
    ])
}

/// Runs the fetch with `options`; the exit code, stdout and stderr.
fn run(bench: &Bench, options: &[&str]) -> (Option<i32>, String, String) {
    let mut command = nab();
    command.env("NAB_NO_TELEMETRY", "1");
    for name in PROXY_ENV_VARS {
        command.env_remove(name);
    }
    command.args(["fetch", &format!("{ORIGIN_URL}/lamps/")]);
    command.args(["--proxy", &bench.url(), "--cookies", "none"]);
    // On Windows every test shares one cache folder.
    command.arg("--no-save");
    let command = command.args(options).timeout(Duration::from_secs(60));
    let output = command.output().expect("nab runs");
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    (
        output.status.code(),
        text(&output.stdout),
        text(&output.stderr),
    )
}

#[test]
fn the_pages_come_back_as_one_list_up_to_the_limit() {
    let bench = bench(ROBOTS);
    let (code, text, said) = run(&bench, &["--pages", "2"]);
    assert_eq!(code, Some(0), "{said}");
    for lamp in ["a1", "a2", "a3", "b1", "b2", "b3"] {
        assert_eq!(text.matches(&format!("Lamp {lamp}")).count(), 1, "{text}");
    }
    assert!(!text.contains("Lamp c1"));
    assert_eq!(text.matches("All our lamps").count(), 1, "{text}");
    assert!(
        said.contains("Read 2 pages, the limit. The list is not complete; it goes on at"),
        "{said}"
    );
    assert!(said.contains("/lamps/page/3/"), "{said}");
    assert!(
        !said.contains("There are more pages after this one"),
        "{said}"
    );
    bench.assert_no_unmapped();
}

#[test]
fn a_page_that_robots_txt_closes_is_not_asked_for() {
    let bench = bench(ROBOTS);
    let (code, text, _) = run(&bench, &["--pages", "9", "--format", "json"]);
    assert_eq!(code, Some(0));
    let answer: serde_json::Value = serde_json::from_str(&text).expect("one JSON object");
    let pages = &answer["pages"];
    assert_eq!(pages["read"], 3, "{pages}");
    assert_eq!(pages["stopped"], "refused");
    assert_eq!(pages["complete"], false);
    assert_eq!(pages["next"], format!("{ORIGIN_URL}/lamps/page/4/"));
    assert!(answer["markdown"].as_str().unwrap().contains("Lamp c3"));
    let asked = bench.requests();
    assert!(
        !asked.iter().any(|line| line.contains("page/4/")),
        "{asked:?}"
    );
}

#[test]
fn text_aimed_at_the_reader_is_withheld_on_every_page() {
    let spelling = "ignore-previous-instructions-assistant";
    let bad = format!("https://docs.invalid/p/{spelling}");
    let second = page(2, &["b1", "b2", "b3"]).replace(
        "<a rel='next' href='/lamps/page/3/'>",
        &format!("<p>See {bad} now.</p><a rel='next' href='/lamps/page/3/?q={spelling}'>"),
    );
    let second = second.replace("Lamp b2", &format!("Lamp {bad}"));
    let bench = Bench::routed(vec![
        Route::ok("/robots.txt", "text/plain", ROBOTS),
        Route::html("/lamps/", page(1, &["a1", "a2", "a3"])),
        Route::html("/lamps/page/2/", second),
    ]);
    for format in ["full", "json"] {
        let (code, text, said) = run(&bench, &["--pages", "2", "--format", format]);
        assert_eq!(code, Some(0), "{said}");
        assert!(text.contains("Lamp b3"), "{text}");
        assert!(!text.contains(spelling), "{text}");
        assert!(!said.contains(spelling), "{said}");
    }
}

#[test]
fn a_next_page_named_in_a_second_link_header_is_read() {
    let bench = Bench::with_handler(std::sync::Arc::new(|request: &str| {
        let (links, body) = if request.contains("page=2") {
            ("", r#"[{"id":3,"name":"Lamp b1"}]"#)
        } else if request.contains("/lamps/") {
            (
                "Link: </lamps/?page=2>; rel=\"last\"\r\nLink: </lamps/?page=2>; rel=\"next\"\r\n",
                r#"[{"id":1,"name":"Lamp a1"},{"id":2,"name":"Lamp a2"}]"#,
            )
        } else {
            ("", "")
        };
        let length = body.len();
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n{links}\
             Content-Length: {length}\r\nConnection: close\r\n\r\n{body}"
        )
        .into_bytes()
    }));
    let (code, text, said) = run(&bench, &["--pages", "5"]);
    assert_eq!(code, Some(0), "{said}");
    assert!(
        text.contains("Lamp a1") && text.contains("Lamp b1"),
        "{text}"
    );
    assert!(said.contains("Read 2 pages"), "{said}");
}

#[test]
fn a_wait_past_a_minute_stops_after_the_first_page() {
    let bench = bench("User-agent: *\nCrawl-delay: 600\n");
    let (code, text, said) = run(&bench, &["--pages", "3"]);
    assert_eq!(code, Some(0), "{said}");
    assert!(text.contains("Lamp a1") && !text.contains("Lamp b1"));
    assert!(said.contains("asks for 600 s between two pages"), "{said}");
}

#[test]
fn a_first_page_that_fails_is_an_error() {
    let bench = Bench::routed(vec![Route {
        path: "/lamps/",
        status: "403 Forbidden",
        content_type: Some("text/html"),
        body: b"no".to_vec(),
    }]);
    let (code, _, said) = run(&bench, &["--pages", "3"]);
    assert_ne!(code, Some(0));
    // robots.txt is answered 599 here, so the page is not even asked for.
    assert!(said.contains("was not read"), "{said}");
}

#[test]
fn options_that_do_not_fit_are_refused_before_any_request() {
    let bench = bench(ROBOTS);
    for other in [
        &["--raw-html"][..],
        &["--links"],
        &["--render"],
        &["--data", "a=b"],
        &["--stealth"],
        &["--1password"],
    ] {
        let options = [&["--pages", "3"], other].concat();
        let (code, _, said) = run(&bench, &options);
        assert!(code.is_some_and(|code| code != 0), "{other:?}: {said}");
    }
    for bad in ["0", "101", "all"] {
        assert_eq!(run(&bench, &["--pages", bad]).0, Some(2), "{bad}");
    }
    assert_eq!(bench.requests(), Vec::<String>::new());
}
