// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
#![allow(clippy::format_push_string)] // small fixtures: readable beats fast

use std::cell::RefCell;

use super::*;

const SITE: &str = "https://shop.test/lamps/";

fn page(url: &str, content_type: &str, body: &str) -> Page {
    Page {
        url: Url::parse(url).unwrap(),
        content_type: content_type.into(),
        link: None,
        body: Bytes::copy_from_slice(body.as_bytes()),
        crawl_delay: None,
        age: None,
    }
}

fn html(url: &str, body: &str) -> Page {
    let body = format!("<html><body class='at-{}'>{body}</body></html>", url.len());
    page(url, "text/html", &body)
}

/// What a run gave, and what it asked for and waited.
struct Run {
    joined: Joined,
    asked: Vec<String>,
    waited: Vec<Duration>,
}

impl Run {
    fn body(&self) -> String {
        String::from_utf8(self.joined.body.to_vec()).unwrap()
    }

    fn note(&self) -> String {
        self.joined.note()
    }

    /// How often `text` stands in the joined page.
    fn count(&self, text: &str) -> usize {
        self.body().matches(text).count()
    }
}

/// Reads the first of `pages` and lets the others be fetched by address.
fn run_with(pages: &[Page], misses: &[(&str, Miss)], limit: usize, room: Option<usize>) -> Run {
    let asked = RefCell::new(Vec::new());
    let waited = RefCell::new(Vec::new());
    let fetch = |url: Url| {
        asked.borrow_mut().push(url.to_string());
        let miss = misses.iter().find(|(address, _)| *address == url.as_str());
        let answer = match miss {
            Some((_, miss)) => Err(miss.clone()),
            None => pages
                .iter()
                .find(|page| page.url == url)
                .cloned()
                .ok_or_else(|| Miss::Failed("HTTP 404".into())),
        };
        std::future::ready(answer)
    };
    let sleep = |time| {
        waited.borrow_mut().push(time);
        std::future::ready(())
    };
    let joined = futures::executor::block_on(read(pages[0].clone(), limit, room, fetch, sleep));
    Run {
        joined,
        asked: asked.into_inner(),
        waited: waited.into_inner(),
    }
}

fn run(pages: &[Page], limit: usize) -> Run {
    run_with(pages, &[], limit, None)
}

fn address(number: usize) -> String {
    match number {
        1 => SITE.to_owned(),
        number => format!("{SITE}page/{number}/"),
    }
}

/// A page of a shop: a menu, a heading, the lamps, the way on and a footer.
fn lamps(number: usize, last: usize, lamps: &[&str]) -> Page {
    let mut body = String::from(
        "<nav><a href='/'>Home</a><a href='/chairs'>Chairs</a><a href='/lamps/'>Lamps</a></nav>\
         <h1>All lamps</h1><p>We ship every day.</p><div><div class='grid'>",
    );
    let up = if number > 1 { "../../" } else { "" };
    for lamp in lamps {
        body.push_str(&format!(
            "<div class='card'><h3><a href='{up}item/{lamp}'>Lamp {lamp}</a></h3><p>In stock</p></div>"
        ));
    }
    body.push_str(&format!("</div><p>Page {number} of {last}</p>"));
    if number < last {
        let next = address(number + 1);
        body.push_str(&format!("<a href='{next}'>next</a>"));
    }
    body.push_str("</div><footer><p>Written by the shop</p></footer>");
    html(&address(number), &body)
}

fn three_pages() -> [Page; 3] {
    [
        lamps(1, 3, &["a1", "a2", "a3", "a4"]),
        lamps(2, 3, &["b1", "b2", "b3", "b4"]),
        lamps(3, 3, &["c1"]),
    ]
}

#[test]
fn three_pages_come_back_as_one_list_with_the_rest_of_the_page_once() {
    let run = run(&three_pages(), 10);
    let order: Vec<usize> = [
        "Lamp a1",
        "Lamp a4",
        "Lamp b1",
        "Lamp b4",
        "Lamp c1",
        "Written by",
    ]
    .iter()
    .map(|text| run.body().find(text).unwrap_or(usize::MAX))
    .collect();
    assert!(order.is_sorted() && order[5] < usize::MAX, "{order:?}");
    assert_eq!(run.count("In stock"), 9);
    assert_eq!(run.count("All lamps"), 1);
    assert_eq!(run.count("Chairs"), 1);
    assert_eq!(run.count("Written by the shop"), 1);
    // A link of page 2 still leads to where page 2 led.
    assert!(run.body().contains("https://shop.test/lamps/item/b1"));
    assert_eq!(run.asked, [address(2), address(3)]);
    assert_eq!(run.waited, [PAUSE, PAUSE]);
    assert_eq!(run.note(), "Read 3 pages, to the end of the list.");
    assert_eq!(run.joined.complete(), Some(true));
    assert_eq!((run.joined.read, run.joined.stopped()), (3, "end"));
}

#[test]
fn the_limit_stops_the_run_and_says_where_the_list_goes_on() {
    let run = run(&three_pages(), 2);
    assert_eq!(run.asked, [address(2)]);
    assert!(run.count("Lamp b4") == 1 && run.count("Lamp c1") == 0);
    assert_eq!(
        run.note(),
        "Read 2 pages, the limit. The list is not complete; it goes on at \
         https://shop.test/lamps/page/3/. The page says there are 3 pages."
    );
    assert_eq!(run.joined.complete(), Some(false));
}

#[test]
fn a_refusal_or_an_error_keeps_what_was_read_and_stops_at_once() {
    let third = address(3);
    for (miss, why, word) in [
        (
            Miss::Refused("HTTP 429, asks to wait 60 s".into()),
            "then the site refused the next one (HTTP 429, asks to wait 60 s)",
            "refused",
        ),
        (
            Miss::Failed("HTTP 500".into()),
            "the next one could not be read (HTTP 500)",
            "error",
        ),
    ] {
        let run = run_with(&three_pages(), &[(&third, miss)], 10, None);
        assert_eq!(run.asked.len(), 2);
        assert_eq!(run.count("Lamp b4"), 1);
        assert!(run.note().starts_with(&format!("Read 2 pages, {why}. ")));
        assert!(run.note().contains("not complete; it goes on at"));
        assert_eq!(run.joined.stopped(), word);
        assert_eq!(run.joined.complete(), Some(false));
    }
}

#[test]
fn a_page_without_a_next_one_is_left_as_it_was_sent() {
    let only = html(SITE, "<ul><li>One</li><li>Two</li><li>Three</li></ul>");
    let run = run(std::slice::from_ref(&only), 5);
    assert_eq!(run.joined.body, only.body);
    assert_eq!(run.note(), "Read 1 page, which names no next page.");
    assert_eq!(run.joined.complete(), None);
}

#[test]
fn a_page_that_says_it_is_not_the_last_is_never_called_complete() {
    let mut pages = three_pages();
    pages[1] = html(
        &address(2),
        "<h1>All lamps</h1><div class='grid'><div class='card'><a href='item/b1'>Lamp b1</a>\
         </div></div><p>Page 2 of 50</p>",
    );
    let run = run(&pages, 10);
    assert_eq!(
        run.note(),
        "Read 2 pages, the last one names no next page. The list is not complete. \
         The page says there are 50 pages."
    );
}

#[test]
fn an_entry_that_speaks_of_pages_does_not_end_the_list() {
    let mut pages = three_pages();
    pages[1] = html(
        &address(2),
        "<h1>All lamps</h1><div class='grid'><div class='card'><a href='item/b1'>Lamp b1</a>\
         <p>Manual, page 2 of 2</p></div></div><p>Page 2 of 3</p>",
    );
    let run = run(&pages, 10);
    assert_eq!((run.joined.read, run.joined.complete()), (2, None));
}

#[test]
fn a_table_stays_one_table_with_one_head() {
    let teams = |number: usize, rows: &[&str]| {
        let mut body = String::from("<h1>Teams</h1><table><tr><th>Team</th><th>Wins</th></tr>");
        for row in rows {
            body.push_str(&format!("<tr><td>{row}</td><td>7</td></tr>"));
        }
        body.push_str("</table><ul class='pages'>");
        for link in 1..=9 {
            body.push_str(&format!("<li><a href='?page={link}'>{link}</a></li>"));
        }
        body.push_str("</ul>");
        html(&format!("https://shop.test/teams?page={number}"), &body)
    };
    let pages = [
        teams(1, &["Bears", "Lions", "Wolves"]),
        teams(2, &["Owls", "Crows", "Hawks"]),
    ];
    let run = run(&pages, 2);
    assert_eq!(run.count("<table>"), 1);
    assert_eq!(run.count("Wins"), 1);
    assert_eq!(run.count("<tr><td>"), 6);
    let (last, end) = (run.body().find("Hawks"), run.body().find("</table>"));
    assert!(last.is_some() && last < end);
}

#[test]
fn an_entry_that_moved_to_the_next_page_comes_once_and_stays_whole() {
    let news = |number: usize, stories: &[usize]| {
        let mut body = String::from("<table><tr class='pin'><td>Rules of the site</td></tr>");
        for story in stories {
            body.push_str(&format!(
                "<tr class='title'><td><a href='https://news.test/{story}'>Story {story}</a></td>\
                 </tr><tr><td>5 points <a href='item?id={story}'>talk</a></td></tr>\
                 <tr class='gap'></tr>"
            ));
        }
        body.push_str(&format!(
            "<tr><td><a href='?p={}'>More</a></td></tr></table>",
            number + 1
        ));
        html(&format!("https://shop.test/news?p={number}"), &body)
    };
    let pages = [news(1, &[1, 2, 3]), news(2, &[3, 4, 5]), news(3, &[6, 7])];
    let run = run(&pages, 3);
    for story in 1..=7 {
        assert_eq!(run.count(&format!(">Story {story}<")), 1, "story {story}");
        assert_eq!(run.count(&format!("item?id={story}")), 1, "story {story}");
    }
    assert_eq!(run.count("5 points"), 7);
    assert_eq!(run.count("Rules of the site"), 1);
    assert_eq!(run.count(">More<"), 0, "the way on is not an entry");
}

#[test]
fn a_page_with_nothing_new_ends_the_run() {
    let mut pages = three_pages();
    // Past its end the shop shows the first page again.
    pages[2] = lamps(3, 3, &["a1", "a2", "a3", "a4"]);
    let again = run(&pages, 10);
    assert_eq!(again.count("Lamp a1"), 1);
    assert_eq!(again.joined.stopped(), "repeats");
    assert_eq!((again.joined.read, again.joined.next), (2, None));
}

#[test]
fn a_page_whose_list_cannot_be_told_stops_the_run() {
    let two_lists = |number: usize| {
        let mut body = String::new();
        for side in ["left", "right"] {
            body.push_str(&format!("<ul id='{side}'>"));
            for entry in 1..=4 {
                body.push_str(&format!("<li>{side} entry {number}{entry}</li>"));
            }
            body.push_str("</ul>");
        }
        body.push_str(&format!("<a href='?page={}'>next</a>", number + 1));
        html(&format!("https://shop.test/two?page={number}"), &body)
    };
    let first = run(&[two_lists(1), two_lists(2)], 5);
    assert_eq!((first.joined.read, first.joined.stopped()), (1, "unclear"));
    assert_eq!(first.joined.complete(), Some(false));

    // A login page in place of page 3.
    let mut pages = three_pages();
    pages[2] = html(&address(3), "<h1>Please log in</h1><p>Your name</p>");
    let third = run(&pages, 5);
    assert_eq!((third.joined.read, third.joined.stopped()), (2, "unclear"));
    assert_eq!(third.joined.next.unwrap().as_str(), address(3));
}

#[test]
fn a_page_on_another_site_is_not_read() {
    let mut pages = three_pages();
    pages[1].url = Url::parse("https://other.test/lamps/").unwrap();
    let away = |url: Url| {
        assert_eq!(url.as_str(), address(2));
        std::future::ready(Ok(pages[1].clone()))
    };
    let sleep = |_| std::future::ready(());
    let joined = futures::executor::block_on(read(pages[0].clone(), 5, None, away, sleep));
    assert_eq!((joined.read, joined.stopped()), (1, "error"));

    let mut linked = html(SITE, "<p>One page</p>");
    linked.link = Some("<https://other.test/2>; rel=\"next\"".into());
    let run = run(&[linked], 5);
    assert_eq!(run.asked, Vec::<String>::new());
    assert!(run.note().contains("it is on another site"));
}

#[test]
fn the_wait_a_site_asks_for_is_kept_up_to_a_minute() {
    let mut pages = three_pages();
    pages[0].crawl_delay = Some(Duration::from_secs(5));
    assert_eq!(run(&pages, 10).waited, [Duration::from_secs(5); 2]);
    pages[0].crawl_delay = Some(Duration::from_secs(61));
    let slow = run(&pages, 10);
    assert!(slow.asked.is_empty() && slow.waited.is_empty());
    assert_eq!(slow.joined.stopped(), "wait");
    assert!(slow.note().contains("asks for 61 s between two pages"));
}

/// A shop whose products the page reader took for clutter gave three pages of
/// nothing but "2 reviews".
#[test]
fn the_list_stands_alone_under_its_heading_when_the_reader_loses_it() {
    let joined = run(&three_pages(), 10).body();
    let (page, list) = marked_list(&joined).expect("the list is marked");
    assert!(page.contains("Written by the shop") && !page.contains("nab-following-pages"));
    for text in ["All lamps", "Lamp a1", "Lamp b4", "Lamp c1"] {
        assert_eq!(list.matches(text).count(), 1, "{text}: {list}");
    }
    assert!(!list.contains("Chairs") && !list.contains("Written by"));
    assert!(!list.contains("nab-following-pages"));
    assert!(marked_list(&page).is_none());
}

#[test]
fn a_list_of_rows_keeps_its_table() {
    let rows = |from: usize| -> String {
        let rows = (from..from + 4).map(|n| {
            format!("<tr><td><a href='/team/{n}'>Team {n}</a></td><td>{n} wins</td></tr>")
        });
        rows.collect::<Vec<_>>().concat()
    };
    let page = |number: usize, next: &str| {
        let body = format!(
            "<h1>Teams</h1><table><thead><tr><th>Name</th><th>Won</th></tr></thead>\
             <tbody>{}</tbody></table>{next}",
            rows(number * 10)
        );
        html(&address(number), &body)
    };
    let next = format!("<a href='{}'>next</a>", address(2));
    let joined = run(&[page(1, &next), page(2, "")], 5).body();
    let (_, list) = marked_list(&joined).expect("the list is marked");
    assert!(
        list.contains("<th>Won</th>") && list.contains("Team 23"),
        "{list}"
    );
}

#[test]
fn pages_from_disk_need_no_pause_and_are_named() {
    let mut pages = three_pages();
    pages[0].age = Some(Duration::from_secs(490));
    pages[1].age = pages[0].age;
    let two = run(&pages, 10);
    assert!(
        two.waited.is_empty(),
        "the site was not asked before page 3"
    );
    assert!(
        two.note()
            .contains("Read 3 pages (2 from the run 8 minutes ago)")
    );
    pages[1].age = None;
    assert_eq!(run(&pages, 10).waited.len(), 1, "page 2 came from the site");
}

#[test]
fn a_page_that_does_not_fit_is_left_out_and_named() {
    let run = run_with(&three_pages(), &[], 10, Some(160));
    assert_eq!((run.joined.read, run.joined.stopped()), (2, "size"));
    assert_eq!(run.joined.next.as_ref().unwrap().as_str(), address(3));
    assert_eq!((run.count("Lamp b4"), run.count("Lamp c1")), (1, 0));
}

#[test]
fn markup_that_shows_nothing_is_counted_too() {
    let mut pages = three_pages();
    let filler = format!("<div class='card' data-x='{}'", "x".repeat(MAX_MARKUP / 4));
    let second = String::from_utf8(pages[1].body.to_vec()).unwrap();
    pages[1].body = second.replace("<div class='card'", &filler).into();
    let run = run(&pages, 10);
    assert_eq!((run.joined.read, run.joined.stopped()), (1, "size"));
    assert_eq!(run.joined.next.as_ref().unwrap().as_str(), address(2));
}

fn json(url: &str, body: &str) -> Page {
    page(url, "application/json; charset=utf-8", body)
}

#[test]
fn a_data_service_gives_one_list() {
    let api = "https://api.test/people";
    let pages = [
        json(
            api,
            r#"{"count":5,"errors":[],"info":{"next":"https://api.test/people?page=2"},
                "data":{"items":[{"id":1},{"id":2}]}}"#,
        ),
        json(
            "https://api.test/people?page=2",
            r#"{"count":5,"errors":[],"info":{"next":"/people?page=3"},
                "data":{"items":[{"id":2},{"id":3}]}}"#,
        ),
        json(
            "https://api.test/people?page=3",
            r#"{"count":5,"errors":[],"info":{"next":null},"data":{"items":[]}}"#,
        ),
    ];
    let run = run(&pages, 10);
    assert_eq!(run.body(), r#"[{"id":1},{"id":2},{"id":3}]"#);
    assert_eq!((run.joined.read, run.joined.stopped()), (2, "repeats"));
}

#[test]
fn a_link_header_leads_on_and_the_answer_can_be_the_list() {
    let mut first = json("https://api.test/repos", r#"[{"id":1}]"#);
    first.link = Some(
        "<https://api.test/repos?page=9>; rel=\"last\", <https://api.test/repos?page=2>; rel=\"next\""
            .into(),
    );
    let second = json("https://api.test/repos?page=2", r#"[{"id":2}]"#);
    let run = run(&[first, second], 10);
    assert_eq!(run.body(), r#"[{"id":1},{"id":2}]"#);
    assert_eq!(run.joined.complete(), None);
}

#[test]
fn two_lists_that_change_in_one_answer_are_not_guessed_between() {
    let answer = |n: usize| {
        let body = format!(
            r#"{{"data":[{{"id":{n}}}],"included":[{{"id":"x{n}"}}],"links":{{"next":{{"href":"?page={}"}}}}}}"#,
            n + 1
        );
        json(&format!("https://api.test/all?page={n}"), &body)
    };
    let pages = [answer(1), answer(2)];
    let run = run(&pages, 10);
    assert_eq!((run.joined.read, run.joined.stopped()), (1, "unclear"));
    assert_eq!(run.joined.body, pages[0].body);
}

#[test]
fn a_word_is_not_taken_for_an_address() {
    let own = Url::parse("https://api.test/all").unwrap();
    for body in [
        r#"{"next":"b2Zmc2V0"}"#,
        r#"{"next":3}"#,
        r#"{"next":null}"#,
    ] {
        assert_eq!(json::next(body.as_bytes(), &own), None, "{body}");
    }
}

#[test]
fn a_login_in_the_address_does_not_reach_the_links() {
    let mut pages = three_pages();
    pages[0].url = Url::parse("https://alice:secret@shop.test/lamps/").unwrap();
    let run = run(&pages, 3);
    assert_eq!(run.joined.read, 3, "{}", run.note());
    assert!(run.body().contains("https://shop.test/lamps/item/a1"));
    assert_eq!(run.count("secret"), 0);
}

#[test]
fn a_long_first_entry_is_not_taken_for_the_list() {
    let stories = |number: usize| {
        let long = |part: usize| format!("<p>Part {part} of the long story {number}, told.</p>");
        let long: String = (1..=5).map(long).collect();
        let short = |story: usize| format!("<article class='card'>Tale {number}{story}</article>");
        let short: String = (1..=3).map(short).collect();
        let next = number + 1;
        let body = format!(
            "<main><div id='all'><article class='card first'>{long}</article>{short}</div>\
             <a href='?page={next}'>next</a></main>"
        );
        html(&format!("https://shop.test/tales?page={number}"), &body)
    };
    let run = run(&[stories(1), stories(2)], 2);
    assert_eq!(run.joined.read, 2, "{}", run.note());
    assert_eq!(run.count("long story 2"), 5);
    for story in ["Tale 13", "Tale 21", "Tale 22", "Tale 23"] {
        assert_eq!(run.count(story), 1, "{story}");
    }
}

#[test]
fn posts_with_a_number_in_the_address_are_not_ways_to_other_pages() {
    let posts = |number: usize| {
        let post = |post: usize| {
            let id = number * 10 + post;
            format!("<li><a href='/?p={id}'>Post {id} about lamps</a></li>")
        };
        let posts: String = (1..=4).map(post).collect();
        let next = number + 1;
        let body =
            format!("<ul class='posts'>{posts}</ul><a href='/?paged={next}'>Older posts</a>");
        html(&format!("https://blog.test/?paged={number}"), &body)
    };
    let run = run(&[posts(1), posts(2), posts(3)], 3);
    assert_eq!(run.joined.read, 3, "{}", run.note());
    assert_eq!(run.count("about lamps"), 12);
}

#[test]
fn a_last_page_that_is_sent_again_is_not_added_again() {
    let page = |number: usize, rows: &str| {
        let next = number + 1;
        let body = format!("<table>{rows}</table><a href='?page={next}'>next</a>");
        html(&format!("https://shop.test/score?page={number}"), &body)
    };
    let row = |team: &str| format!("<tr><td>{team}</td><td>7</td></tr>");
    let first = [row("Ants"), row("Bees"), row("Cats")].concat();
    let last = [row("Dogs"), row("Eels")].concat();
    let run = run(&[page(1, &first), page(2, &last), page(3, &last)], 9);
    assert_eq!((run.joined.read, run.joined.stopped()), (2, "repeats"));
    assert_eq!(run.count("Dogs"), 1);
}

#[test]
fn events_that_say_the_same_are_all_kept() {
    let events = |number: usize, body: &str| {
        let next = number + 1;
        let body = format!(r#"{{"events":{body},"next":"/log?page={next}"}}"#);
        json(&format!("https://api.test/log?page={number}"), &body)
    };
    let pages = [
        events(1, r#"[{"event":"on"},{"event":"off"}]"#),
        events(2, r#"[{"event":"off"},{"event":"on"}]"#),
        events(3, r#"[{"event":"off"},{"event":"on"}]"#),
    ];
    let run = run(&pages, 9);
    assert_eq!(run.count("event"), 4);
    assert_eq!((run.joined.read, run.joined.stopped()), (2, "repeats"));
}

#[test]
fn a_rough_total_that_is_reached_proves_nothing() {
    for (words, complete) in [
        ("5-8 of over 8", None),
        ("5-8 of 8+", None),
        ("5-8 of about 90", Some(false)),
        ("5-8 of 8", Some(true)),
    ] {
        let mut pages = three_pages();
        pages[1] = lamps(2, 2, &["b1", "b2", "b3", "b4"]);
        let body = String::from_utf8(pages[1].body.to_vec()).unwrap();
        pages[1].body = body.replace("Page 2 of 2", words).into();
        let run = run(&pages, 9);
        let came = (run.joined.read, run.joined.complete());
        assert_eq!(came, (2, complete), "{words}");
    }
}

#[test]
fn a_rough_total_does_not_end_the_list() {
    let is_last = |text: &str| {
        let page = scraper::Html::parse_document(&format!("<body><p>{text}</p></body>"));
        more_pages::said(&page).unwrap().is_last()
    };
    assert_eq!(is_last("1-10 of 10"), Some(true));
    for rough in ["over 10", "10+", "10 +", "10 or more"] {
        assert_eq!(is_last(&format!("1-10 of {rough}")), None, "{rough}");
    }
}

#[test]
fn a_list_in_one_of_three_changing_cards_keeps_every_entry() {
    let cards = |number: usize| {
        let mut entries = String::new();
        for entry in 1..=6 {
            entries += &format!("<li>Offer {number}{entry} for the garden</li>");
        }
        html(
            &format!("https://shop.test/offers?page={number}"),
            &format!(
                "<div class='row'><div class='card'><ul>{entries}</ul></div>\
                 <div class='card'><p>Tip {number}</p></div>\
                 <div class='card'><p>Seen {number}</p></div></div>\
                 <a href='?page={}'>next</a>",
                number + 1
            ),
        )
    };
    let run = run(&[cards(1), cards(2)], 2);
    for entry in [11, 16, 21, 26] {
        assert_eq!(run.count(&format!("Offer {entry} ")), 1, "offer {entry}");
    }
}
