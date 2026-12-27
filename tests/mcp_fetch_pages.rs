// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! The MCP tool `fetch` with `pages` reads a list that is spread over pages as
//! one list (MIK-11842).

mod common;

use std::sync::Arc;

use common::bench::{Bench, ORIGIN_URL, http_bytes_response};
use common::call_mcp_tool;
use serde_json::{Value, json};

/// A list of three pages with three lamps each. A page `shut` names is answered
/// with 429, one `closed` names is forbidden by robots.txt.
fn shop(shut: Option<usize>, closed: Option<usize>) -> Bench {
    Bench::with_handler(Arc::new(move |request: &str| {
        let line = request.lines().next().unwrap_or_default();
        if line.contains("/robots.txt") {
            let closed = closed.map(|page| format!("Disallow: /lamps/page/{page}/\n"));
            let rules = format!("User-agent: *\n{}", closed.unwrap_or_default());
            return http_bytes_response("200 OK", Some("text/plain"), rules.as_bytes());
        }
        let page = (2..=3).find(|page| line.contains(&format!("/page/{page}/")));
        let page = page.unwrap_or(1);
        if shut == Some(page) {
            return http_bytes_response("429 Too Many Requests", None, b"");
        }
        let lamps: Vec<String> = (1..=3)
            .map(|lamp| {
                format!("<li><a href='/item/{page}{lamp}'>Lamp {page}{lamp}</a> in stock</li>")
            })
            .collect();
        let next = page + 1;
        let next = match page {
            3 => String::new(),
            _ => format!("<a rel='next' href='/lamps/page/{next}/'>next</a>"),
        };
        let body = format!(
            "<html><body><h1>All our lamps</h1><ul class='lamps'>{}</ul>\
             <p>Page {page} of 3</p>{next}</body></html>",
            lamps.concat()
        );
        http_bytes_response("200 OK", Some("text/html"), body.as_bytes())
    }))
}

fn fetch(bench: &Bench, mut arguments: Value) -> Value {
    arguments["url"] = format!("{ORIGIN_URL}/lamps/").into();
    arguments["cookies"] = "none".into();
    call_mcp_tool(bench, "fetch", &arguments)
}

/// The page text and the notices of a result.
#[track_caller]
fn read(result: &Value) -> (String, String) {
    assert_ne!(result["isError"], true, "{result}");
    let answer = &result["structuredContent"];
    let notices = answer["screen_notices"].as_array();
    let notices = notices.into_iter().flatten().filter_map(Value::as_str);
    let notices: Vec<&str> = notices.collect();
    let text = answer["content"].as_str().expect("the page text");
    (text.to_owned(), notices.join("\n"))
}

fn asked(bench: &Bench) -> usize {
    let requests = bench.requests();
    let lamps = requests.iter().filter(|line| line.contains("/lamps/"));
    lamps.count()
}

#[test]
fn the_pages_come_back_as_one_list_and_the_notice_names_the_next() {
    let bench = shop(None, None);
    let result = fetch(&bench, json!({ "pages": 2 }));
    let (text, said) = read(&result);
    for lamp in [11, 13, 21, 23] {
        assert_eq!(text.matches(&format!("Lamp {lamp}")).count(), 1, "{text}");
    }
    assert!(!text.contains("Lamp 31"), "{text}");
    assert!(said.contains("Read 2 pages, the limit."), "{said}");
    assert!(said.contains("it goes on at") && said.contains("/lamps/page/3/"));
    let block = result["content"][0]["text"].as_str().expect("a text block");
    assert!(block.contains("/lamps/page/3/"), "{block}");
    assert_eq!(asked(&bench), 2);
}

#[test]
fn without_the_option_one_page_is_read() {
    let bench = shop(None, None);
    let (text, _) = read(&fetch(&bench, json!({})));
    assert!(text.contains("Lamp 13") && !text.contains("Lamp 21"));
    assert_eq!(asked(&bench), 1);
}

#[test]
fn the_token_limit_holds_and_the_next_address_survives_it() {
    let bench = shop(None, None);
    let result = fetch(&bench, json!({ "pages": 3, "max_tokens": 5 }));
    let (text, said) = read(&result);
    assert!(text.len() < 5 * 4 + 100, "{text}");
    let block = result["content"][0]["text"].as_str().expect("a text block");
    for place in [said.as_str(), block] {
        assert!(place.contains("/lamps/page/2/"), "{place}");
    }
}

#[test]
fn a_refusal_ends_the_list_and_is_named() {
    let bench = shop(Some(2), None);
    let (text, said) = read(&fetch(&bench, json!({ "pages": 3 })));
    assert!(text.contains("Lamp 13"), "{text}");
    assert!(said.contains("refused the next one (HTTP 429)"), "{said}");
    assert_eq!(asked(&bench), 2);
}

#[test]
fn a_page_robots_txt_closes_is_not_asked_for() {
    let bench = shop(None, Some(2));
    let (_, said) = read(&fetch(&bench, json!({ "pages": 3 })));
    assert!(said.contains("Read 1 page, "), "{said}");
    assert_eq!(asked(&bench), 1);
}

#[test]
fn a_session_is_refused_before_any_request() {
    let bench = shop(None, None);
    let result = fetch(&bench, json!({ "pages": 2, "session": "lamps" }));
    assert_eq!(result["isError"], true, "{result}");
    assert_eq!(bench.requests(), Vec::<String>::new());
}
