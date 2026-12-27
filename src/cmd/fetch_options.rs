// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Which options each browser or batch route honours (MIK-11463 A1).
//!
//! Covers `--render` (and `--interactive`), `--render-dom`, `--batch` and
//! `--pages`.
//! On an X Article address `--render-dom` takes only this table's refusals,
//! which come before the build's feature is mentioned; that route has its own
//! routing and unsupported-option checks after them, and no "not used" note.
//! Routes the URL itself picks, and the browser escalation
//! after a challenge keep their own rules. The routing guard, the `--diff`
//! refusal and the `--1password` rules run first and win over this table.
//!
//! A row exists for every `fetch` argument (a test fails otherwise). An option
//! counts when the user set it, per clap's value source in
//! `FetchConfig::set_options`, to a non-neutral value: a typed `--method GET`
//! or `--cookies auto` changes nothing. Cells were read from `browser_config`
//! (render), `cmd_fetch_render_dom` with `shown_with_diff`, and
//! `cmd_fetch_batch`.

use super::fetch::FetchConfig;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Route {
    Render,
    RenderDom,
    Batch,
    /// Asks for its pages as a batch does: the batch column holds, except for
    /// the cells in `PAGES`.
    Pages,
    /// The routes the URL picks for the user (MIK-11463 A2). They never refuse
    /// a run: a request-shape option makes media and the reader step aside, the
    /// X Article keeps its own refusals. They only name what they do not use.
    Media,
    Reader,
    Article,
}

impl Route {
    const fn flag(self) -> &'static str {
        match self {
            Self::Render => "--render",
            Self::RenderDom => "--render-dom",
            Self::Batch => "--batch",
            Self::Pages => "--pages",
            Self::Media => "the media route",
            Self::Reader => "the site reader",
            Self::Article => "the X Article route",
        }
    }

    const fn index(self) -> usize {
        match self {
            Self::Render | Self::Media => 0,
            Self::RenderDom | Self::Reader => 1,
            Self::Batch | Self::Pages | Self::Article => 2,
        }
    }

    /// The table that holds the route's column.
    const fn rows(self) -> &'static [(&'static str, [Cell; 3])] {
        match self {
            Self::Render | Self::RenderDom | Self::Batch | Self::Pages => TABLE,
            Self::Media | Self::Reader | Self::Article => AUTO_TABLE,
        }
    }

    /// What the route does with the option of a row.
    fn cell(self, id: &str, cells: [Cell; 3]) -> Cell {
        let own = PAGES
            .iter()
            .find(|(own, _)| self == Self::Pages && *own == id);
        own.map_or(cells[self.index()], |(_, cell)| *cell)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Cell {
    /// Read by the route.
    Used,
    /// Never read: named in the note when set.
    NotUsed,
    /// Cannot be honoured: the run stops before any request.
    Refuses,
    /// Settled earlier (guard, `--diff` refusal, `--1password`, another route).
    Elsewhere,
}

use Cell::{Elsewhere as E, NotUsed as N, Refuses as R, Used as U};

/// Clap id, then the cells for render, render-dom, batch.
const TABLE: &[(&str, [Cell; 3])] = &[
    ("headers", [N, N, N]),
    ("body", [N, N, U]),
    ("format", [U, U, U]),
    ("output", [U, U, N]),
    ("cookies", [R, R, U]),
    ("use_1password", [E, E, E]),
    ("raw_html", [N, N, U]),
    ("links", [U, U, N]),
    ("max_body", [U, U, U]),
    ("readability", [U, N, U]),
    ("max_output_tokens", [U, U, U]),
    ("focus", [U, U, N]),
    ("add_headers", [R, R, U]),
    ("auto_referer", [N, N, U]),
    ("warmup_url", [N, N, N]),
    ("method", [R, R, U]),
    ("data", [R, R, U]),
    ("capture_cookies", [N, N, N]),
    // A page load follows redirects, so an explicit do-not-follow cannot hold.
    ("no_redirect", [R, R, U]),
    ("no_spa", [U, N, U]),
    ("remote_fallback", [U, N, U]),
    ("no_fallback", [U, N, U]),
    ("render", [U, N, E]),
    ("render_dom", [E, U, E]),
    ("interactive", [U, N, E]),
    ("browser_cdp_url", [U, N, N]),
    ("browser_headers_env", [U, N, N]),
    ("browser_wait_ms", [U, N, N]),
    ("batch", [E, E, U]),
    ("pages", [R, R, R]),
    ("parallel", [N, N, U]),
    ("proxy", [E, E, U]),
    ("tor", [E, E, U]),
    // `--stealth` is its own route and runs first; it refuses a browser or
    // batch route itself (src/cmd/fetch_stealth.rs), so none of them runs.
    ("stealth", [E, E, E]),
    ("diff", [U, U, E]),
    ("no_save", [N, N, N]),
    ("pictures", [N, N, N]),
    ("no_ocr", [N, N, N]),
    ("no_transcribe", [N, N, N]),
    ("no_diarize", [N, N, N]),
    ("language", [N, N, N]),
    ("detect_labyrinth", [U, N, N]),
    ("waf_mode", [N, N, N]),
    // The private-address policy is enforced on every route without these:
    // `--render` takes the flags through its config; `--render-dom` ignores
    // them and reads the policy from the environment only (src/browser.rs
    // `render_options`), and its render session checks the target and every
    // request through a forward proxy (src/render_session.rs,
    // src/render_proxy.rs). So a typed flag is dropped there, and the policy
    // that holds is the environment's (deny-private unless it says otherwise).
    ("allow_private_ips", [U, N, U]),
    ("allow_private_ip", [U, N, U]),
];

/// Where `--pages` differs from `--batch`: it reads pages by plain requests and
/// gives one text.
const PAGES: &[(&str, Cell)] = &[
    ("pages", U),
    ("output", U),
    ("focus", U),
    ("body", N),
    ("parallel", N),
    ("method", R),
    ("data", R),
    ("raw_html", R),
    ("links", R),
    ("diff", R),
    ("no_redirect", R),
];

/// The routes the URL picks, one row per `fetch` argument, cells for media,
/// the site reader and the X Article (in that order). Read from each route's
/// code in `cmd_fetch`: media from its branch (language, diarization, saving,
/// the size cap, links, the diff, the output file); the reader from its branch
/// (the cookie, the guarded client, the cap, links, the diff, the output file);
/// the X Article from `article_blocker`, with a test that the two agree.
/// `Elsewhere` is an option that makes the route not run (a route picked by the
/// user, `--raw-html`, a proxy for media) or steps it aside (the request shape);
/// only `NotUsed` cells are ever named, and `Refuses` cells are the article's,
/// which `article_blocker` enforces.
const AUTO_TABLE: &[(&str, [Cell; 3])] = &[
    ("headers", [N, N, R]),
    ("body", [N, N, N]),
    ("format", [N, N, R]),
    ("output", [U, U, U]),
    ("cookies", [N, U, U]),
    ("use_1password", [E, E, R]),
    ("raw_html", [E, E, N]),
    ("links", [U, U, U]),
    ("max_body", [U, U, U]),
    ("readability", [N, N, N]),
    ("max_output_tokens", [U, U, U]),
    ("focus", [U, U, U]),
    ("add_headers", [E, E, R]),
    ("auto_referer", [N, N, R]),
    ("warmup_url", [U, U, R]),
    ("method", [E, E, R]),
    ("data", [E, E, R]),
    ("capture_cookies", [N, N, R]),
    ("no_redirect", [N, N, R]),
    ("no_spa", [N, N, N]),
    ("remote_fallback", [N, N, N]),
    ("no_fallback", [N, N, N]),
    ("render", [E, E, E]),
    ("render_dom", [E, E, E]),
    ("interactive", [E, E, E]),
    ("browser_cdp_url", [N, N, N]),
    ("browser_headers_env", [N, N, N]),
    ("browser_wait_ms", [N, N, N]),
    ("batch", [E, E, E]),
    ("pages", [E, E, N]),
    ("parallel", [N, N, N]),
    ("proxy", [E, U, R]),
    ("tor", [E, U, R]),
    ("stealth", [E, E, E]),
    ("diff", [U, U, R]),
    ("no_save", [U, N, N]),
    ("pictures", [U, U, N]),
    ("no_ocr", [N, N, N]),
    ("no_transcribe", [E, N, N]),
    ("no_diarize", [U, N, N]),
    ("language", [U, N, N]),
    ("detect_labyrinth", [N, N, R]),
    ("waf_mode", [N, N, R]),
    ("allow_private_ips", [N, U, N]),
    ("allow_private_ip", [N, U, N]),
];

/// Whether the typed request is more than a plain GET of the page: a method
/// other than GET (any case: the plain fetch reads `get` as a GET too), a body
/// or a header. A route the URL picks (media, the site reader) steps aside for
/// it, so the request that is sent is the one typed.
pub(super) fn request_shape_set(cfg: &FetchConfig) -> bool {
    !cfg.method.eq_ignore_ascii_case("GET") || cfg.data.is_some() || !cfg.custom_headers.is_empty()
}

/// The option as typed on the command line.
fn flag_of(id: &str) -> String {
    match id {
        "add_headers" => "--add-header".to_owned(),
        "use_1password" => "--1password".to_owned(),
        other => format!("--{}", other.replace('_', "-")),
    }
}

/// Whether `id` was set by the user to a value other than the neutral one.
fn effective(route: Route, id: &str, cfg: &FetchConfig) -> bool {
    if !cfg.set_options.iter().any(|set| set == id) {
        return false;
    }
    match id {
        // Only the exact `GET` is neutral: the request path treats the method
        // as typed, so a lower-case `get` is a different method.
        "method" => cfg.method != "GET",
        "cookies" => match route {
            // `--render` honours `--cookies none`: it sends no cookie.
            Route::Render => {
                !cfg.cookies.eq_ignore_ascii_case("auto")
                    && !cfg.cookies.eq_ignore_ascii_case("none")
            }
            // `--render-dom` always copies the browser's own cookies, so
            // `none` is the one value it cannot honour.
            Route::RenderDom => cfg.cookies.eq_ignore_ascii_case("none"),
            Route::Batch | Route::Pages | Route::Reader | Route::Article => false,
            // The transcriber takes no cookie, so any named source is unused.
            Route::Media => !cfg.cookies.eq_ignore_ascii_case("auto"),
        },
        // `--format full` is the default and decides nothing.
        "format" => !matches!(cfg.format, crate::OutputFormat::Full),
        "waf_mode" => !matches!(cfg.waf_mode, super::fetch::WafMode::Auto),
        _ => true,
    }
}

/// The message for an option the route cannot honour.
fn refusal_text(route: Route, id: &str, cfg: &FetchConfig) -> String {
    let flag = route.flag();
    let problem = match (route, id) {
        (Route::Render, "cookies") => format!(
            "{flag} sends the browser's own cookies, so --cookies {} cannot apply",
            cfg.cookies
        ),
        (Route::RenderDom, "cookies") => format!(
            "{flag} always copies the browser's own cookies, so --cookies none cannot apply"
        ),
        (_, "pages") => format!("{flag} cannot be combined with --pages"),
        (Route::Pages, other) => format!(
            "{flag} gives the text of a list, so {} cannot apply",
            flag_of(other)
        ),
        (_, "method") => format!(
            "{flag} makes a plain page load, so --method {} cannot apply",
            cfg.method
        ),
        (_, other) => format!(
            "{flag} makes a plain page load, so {} cannot apply",
            flag_of(other)
        ),
    };
    let remedy = match (route, id) {
        (Route::Render, "cookies") => {
            "Remove --cookies (--cookies none is fine), or skip the browser route to choose a cookie source"
        }
        (Route::RenderDom, "cookies") => "Remove --cookies none",
        (Route::Pages, _) | (_, "pages") => "Remove one of the two",
        _ => "Remove the option, or skip the browser route",
    };
    format!("{problem}; refused before any request. {remedy}")
}

/// The methods a batch entry is sent with: matched ASCII case-insensitively and
/// sent in capitals. Any other typed method is refused. Read by the run's
/// refusal and by the batch request builder, so the two cannot disagree.
const BATCH_METHODS: [&str; 6] = ["GET", "HEAD", "POST", "PUT", "PATCH", "DELETE"];

/// The batch's name for a typed method: the capital spelling from the list, or
/// None. ASCII case only, so a look-alike letter never matches. The refusal and
/// the request builder both ask this, so they cannot disagree.
pub(super) fn batch_method(typed: &str) -> Option<&'static str> {
    BATCH_METHODS
        .iter()
        .copied()
        .find(|name| name.eq_ignore_ascii_case(typed))
}

/// The refusal for a method the batch cannot send, if one was typed.
fn batch_method_refusal(route: Route, cfg: &FetchConfig) -> Option<String> {
    let typed = route == Route::Batch && effective(route, "method", cfg);
    if !typed || batch_method(&cfg.method).is_some() {
        return None;
    }
    // Escaped with {:?}: a line break or control character in the method must
    // not start a line of its own on stderr.
    Some(format!(
        "{} sends {}, so --method {:?} cannot apply; refused before any request. \
         Use one of those methods, or remove --method",
        route.flag(),
        BATCH_METHODS.join(", "),
        cfg.method
    ))
}

/// The first option set that `route` refuses, as the message to print.
pub(super) fn refusal(route: Route, cfg: &FetchConfig) -> Option<String> {
    route
        .rows()
        .iter()
        .find(|(id, cells)| {
            let cell = route.cell(id, *cells);
            cell == Cell::Refuses && effective(route, id, cfg)
        })
        .map(|(id, _)| refusal_text(route, id, cfg))
        .or_else(|| batch_method_refusal(route, cfg))
}

/// One note naming the options set that `route` ignores, if any.
pub(super) fn ignored_note(route: Route, cfg: &FetchConfig) -> Option<String> {
    let ignored: Vec<String> = route
        .rows()
        .iter()
        .filter(|(id, cells)| route.cell(id, *cells) == Cell::NotUsed && effective(route, id, cfg))
        .map(|(id, _)| flag_of(id))
        .collect();
    if ignored.is_empty() {
        return None;
    }
    let names = ignored.join(", ");
    Some(match route {
        Route::Media => format!(
            "note: this URL was transcribed (media route); it does not use {names}. \
             --no-transcribe skips the transcription; add --raw-html for the page as sent"
        ),
        Route::Reader => format!(
            "note: this URL was read by a site reader; it does not use {names}. \
             Add --raw-html for the page as sent"
        ),
        Route::Article => {
            format!("note: this X Article was read through your browser; it does not use {names}")
        }
        _ => format!("note: {} does not use {names}", route.flag()),
    })
}

/// Every id of the second table, in order (read by the test that drives each
/// one through `article_blocker`).
#[cfg(test)]
pub(super) fn auto_table_ids() -> Vec<&'static str> {
    AUTO_TABLE.iter().map(|(id, _)| *id).collect()
}

/// The ids the X Article column refuses (read by the test that checks it
/// against `article_blocker`).
#[cfg(test)]
pub(super) fn article_refused_ids() -> Vec<&'static str> {
    AUTO_TABLE
        .iter()
        .filter(|(_, cells)| cells[Route::Article.index()] == Cell::Refuses)
        .map(|(id, _)| *id)
        .collect()
}

/// Printed where a `--links` run writes JSON, which has no link list.
pub(super) const LINKS_WITH_JSON_NOTE: &str = "note: --links: the JSON output carries no link list";

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    /// Every `fetch` argument has exactly one row and every row names one.
    #[test]
    fn every_fetch_argument_has_exactly_one_row() {
        let command = crate::Cli::command();
        let fetch = command.find_subcommand("fetch").expect("the fetch command");
        let mut declared: Vec<String> = fetch
            .get_arguments()
            .map(|arg| arg.get_id().to_string())
            .filter(|id| !matches!(id.as_str(), "help" | "version" | "url"))
            .collect();
        declared.sort();
        let mut rows: Vec<String> = TABLE.iter().map(|(id, _)| (*id).to_owned()).collect();
        rows.sort();
        let mut unique = rows.clone();
        unique.dedup();
        assert_eq!(unique, rows, "a row is listed twice");
        assert_eq!(rows, declared, "the rows and the fetch arguments differ");
    }

    /// The routes the URL picks have the same rows as the picked routes' table,
    /// and that table is checked against the clap definitions above, so every
    /// argument has a cell on every route.
    #[test]
    fn the_routes_the_url_picks_have_a_row_for_every_argument() {
        let ids = |table: &[(&str, [Cell; 3])]| -> Vec<String> {
            let mut ids: Vec<String> = table.iter().map(|(id, _)| (*id).to_owned()).collect();
            ids.sort();
            ids
        };
        assert_eq!(ids(AUTO_TABLE), ids(TABLE));
        let mut unique = ids(AUTO_TABLE);
        unique.dedup();
        assert_eq!(unique.len(), AUTO_TABLE.len(), "a row is listed twice");
    }

    /// Only a plain GET (exact method, no body, no header) is not request shape.
    #[test]
    fn a_method_a_body_or_a_header_is_request_shape() {
        assert!(!request_shape_set(&cfg_with(&[], |_| {})));
        for change in [
            (|c: &mut FetchConfig| c.method = "POST".into()) as fn(&mut FetchConfig),
            |c| c.method = "HEAD".into(),
            |c| c.method = "post".into(),
            |c| c.method = "Post".into(),
            |c| c.data = Some("a=b".into()),
            |c| c.custom_headers = vec!["X-A: 1".into()],
        ] {
            assert!(request_shape_set(&cfg_with(&[], change)));
        }
        // The plain fetch reads a lower-case `get` as a GET, so it is not shaped.
        assert!(!request_shape_set(
            &cfg_with(&[], |c| c.method = "get".into())
        ));
    }

    /// The media and reader notes name only what was typed and not used, in one
    /// line; defaults decide nothing; a used option is not named.
    #[test]
    fn the_notes_of_the_routes_the_url_picks_name_what_was_typed() {
        let cookies = cfg_with(&["cookies"], |c| c.cookies = "chrome".into());
        let media = ignored_note(Route::Media, &cookies).expect("media ignores a cookie source");
        assert!(media.starts_with("note: this URL was transcribed (media route); "));
        assert!(media.contains("--cookies"), "{media}");
        assert!(media.contains("--no-transcribe") && media.contains("--raw-html"));
        assert_eq!(
            ignored_note(Route::Reader, &cookies),
            None,
            "the reader uses it"
        );
        let auto = cfg_with(&["cookies"], |c| c.cookies = "auto".into());
        assert_eq!(ignored_note(Route::Media, &auto), None);
        let full = cfg_with(&["format"], |_| {});
        assert_eq!(
            ignored_note(Route::Media, &full),
            None,
            "full is the default"
        );
        let ocr = cfg_with(&["no_ocr"], |_| {});
        let reader = ignored_note(Route::Reader, &ocr).expect("the reader ignores --no-ocr");
        assert!(reader.starts_with("note: this URL was read by a site reader; "));
        assert!(reader.contains("--no-ocr"), "{reader}");
        assert_eq!(ignored_note(Route::Media, &cfg_with(&[], |_| {})), None);
    }

    /// A route's own flag is `Used` by that route.
    #[test]
    fn a_route_flag_is_used_by_its_own_route() {
        let cell = |id: &str, route: Route| {
            TABLE
                .iter()
                .find(|(row, _)| *row == id)
                .map(|(_, cells)| cells[route.index()])
        };
        assert_eq!(cell("render", Route::Render), Some(Cell::Used));
        assert_eq!(cell("render_dom", Route::RenderDom), Some(Cell::Used));
        assert_eq!(cell("batch", Route::Batch), Some(Cell::Used));
    }

    /// `--pages` reads one list by plain requests: it cannot be one of a batch
    /// or of a browser route, and options that change the request or ask for
    /// something else than text are refused.
    #[test]
    fn pages_is_refused_by_the_other_routes_and_refuses_what_it_cannot_do() {
        let pages = cfg_with(&["pages"], |c| c.pages = Some(3));
        for route in [Route::Render, Route::RenderDom, Route::Batch] {
            let said = refusal(route, &pages).expect("refused");
            assert!(
                said.contains("--pages") && said.contains(route.flag()),
                "{said}"
            );
        }
        assert_eq!(refusal(Route::Pages, &pages), None);
        for id in ["data", "raw_html", "links", "diff", "no_redirect"] {
            let said = refusal(Route::Pages, &cfg_with(&[id], |_| {})).expect(id);
            assert!(
                said.contains(&flag_of(id)) && said.contains("--pages"),
                "{said}"
            );
        }
        let post = cfg_with(&["method"], |c| c.method = "POST".into());
        assert!(refusal(Route::Pages, &post).is_some());
        assert!(ignored_note(Route::Pages, &cfg_with(&["parallel"], |_| {})).is_some());
        let used = cfg_with(&["output", "focus", "format"], |_| {});
        assert_eq!(ignored_note(Route::Pages, &used), None);
    }

    fn cfg_with(set: &[&str], change: impl FnOnce(&mut FetchConfig)) -> FetchConfig {
        let mut cfg =
            FetchConfig::for_url("https://example.com/".to_owned(), crate::OutputFormat::Full);
        cfg.set_options = set.iter().map(|id| (*id).to_owned()).collect();
        change(&mut cfg);
        cfg
    }

    /// `--cookies <browser>` adds cookies on `--render-dom` and is refused by
    /// `--render`, which has no way to take another browser's cookies.
    #[test]
    fn a_named_cookie_source_is_refused_by_render_only() {
        let cfg = cfg_with(&["cookies"], |c| c.cookies = "firefox".into());
        assert!(
            refusal(Route::Render, &cfg).is_some_and(|text| text.contains("--cookies firefox"))
        );
        assert_eq!(refusal(Route::RenderDom, &cfg), None);
        assert_eq!(refusal(Route::Batch, &cfg), None);
    }

    /// `--cookies none` is honoured by `--render` and refused by `--render-dom`.
    #[test]
    fn cookies_none_is_honoured_by_render_and_refused_by_render_dom() {
        let cfg = cfg_with(&["cookies"], |c| c.cookies = "none".into());
        assert_eq!(refusal(Route::Render, &cfg), None);
        assert!(
            refusal(Route::RenderDom, &cfg).is_some_and(|text| text.contains("--cookies none"))
        );
    }

    /// A spelled-out default decides nothing, and an option that was not set
    /// is never named, whatever its value.
    #[test]
    fn a_spelled_out_default_and_an_unset_option_decide_nothing() {
        for route in [Route::Render, Route::RenderDom, Route::Batch] {
            let defaults = cfg_with(&["method", "cookies"], |_| {});
            assert_eq!(refusal(route, &defaults), None, "{route:?}");
            assert_eq!(ignored_note(route, &defaults), None, "{route:?}");
            let unset = cfg_with(&[], |c| {
                c.show_headers = true;
                c.data = Some("a=b".into());
            });
            assert_eq!(refusal(route, &unset), None, "{route:?}");
            assert_eq!(ignored_note(route, &unset), None, "{route:?}");
        }
    }

    /// Only the exact `GET` is neutral: a lower-case method is another method.
    #[test]
    fn a_lower_case_get_is_a_method_of_its_own() {
        let cfg = cfg_with(&["method"], |c| c.method = "get".into());
        assert!(refusal(Route::Render, &cfg).is_some());
    }

    /// The batch's method name is the capital spelling, read in ASCII only; a
    /// look-alike letter, a line break or an unknown word is not a method.
    #[test]
    fn the_batch_method_name_is_ascii_and_exact() {
        assert_eq!(batch_method("post"), Some("POST"));
        assert_eq!(batch_method("Delete"), Some("DELETE"));
        assert_eq!(batch_method("po\u{17f}t"), None);
        assert_eq!(batch_method("POST\n"), None);
        assert_eq!(batch_method("OPTIONS"), None);
        let cfg = cfg_with(&["method"], |c| c.method = "PU\nRGE".into());
        let said = refusal(Route::Batch, &cfg).expect("refused");
        assert!(!said.contains('\n') || said.lines().count() == 1, "{said}");
        assert!(said.contains("\\n"), "{said}");
    }

    /// The batch sends GET, HEAD, POST, PUT, PATCH and DELETE (any case) and
    /// refuses every other typed method; an unset method decides nothing.
    #[test]
    fn the_batch_refuses_a_method_it_cannot_send() {
        for method in ["OPTIONS", "TRACE", "CONNECT", "PURGE"] {
            let cfg = cfg_with(&["method"], |c| c.method = method.into());
            let said = refusal(Route::Batch, &cfg).expect(method);
            assert!(said.contains("--batch") && said.contains(method), "{said}");
            assert!(said.contains("before any request"), "{said}");
        }
        let sent = [
            "GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "post", "Delete",
        ];
        for method in sent {
            let cfg = cfg_with(&["method"], |c| c.method = method.into());
            assert_eq!(refusal(Route::Batch, &cfg), None, "{method}");
        }
        let unset = cfg_with(&[], |c| c.method = "OPTIONS".into());
        assert_eq!(refusal(Route::Batch, &unset), None);
    }

    /// The note lists the options set that the route ignores, once.
    #[test]
    fn the_note_names_the_ignored_options_set_by_the_user() {
        let cfg = cfg_with(&["headers", "parallel", "format"], |_| {});
        assert_eq!(
            ignored_note(Route::Render, &cfg).as_deref(),
            Some("note: --render does not use --headers, --parallel")
        );
        assert_eq!(
            ignored_note(Route::Batch, &cfg).as_deref(),
            Some("note: --batch does not use --headers")
        );
    }
}
