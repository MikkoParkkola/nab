//! Which options each browser or batch route honours (MIK-11463 A1).
//!
//! Covers `--render` (and `--interactive`), `--render-dom` on an ordinary
//! page, and `--batch`. The routes the URL picks and the browser escalation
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
}

impl Route {
    const fn flag(self) -> &'static str {
        match self {
            Self::Render => "--render",
            Self::RenderDom => "--render-dom",
            Self::Batch => "--batch",
        }
    }

    const fn index(self) -> usize {
        match self {
            Self::Render => 0,
            Self::RenderDom => 1,
            Self::Batch => 2,
        }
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
    ("focus", [U, N, N]),
    ("add_headers", [R, R, U]),
    ("auto_referer", [N, N, U]),
    ("warmup_url", [N, N, N]),
    ("method", [R, R, U]),
    ("data", [R, R, U]),
    ("capture_cookies", [N, N, N]),
    ("no_redirect", [N, N, U]),
    ("no_spa", [U, N, U]),
    ("remote_fallback", [U, N, U]),
    ("no_fallback", [U, N, U]),
    ("render", [U, E, E]),
    ("render_dom", [E, U, E]),
    ("interactive", [U, E, E]),
    ("browser_cdp_url", [U, N, N]),
    ("browser_headers_env", [U, N, N]),
    ("browser_wait_ms", [U, N, N]),
    ("batch", [E, E, U]),
    ("parallel", [N, N, U]),
    ("proxy", [E, E, U]),
    ("tor", [E, E, U]),
    ("diff", [U, U, E]),
    ("no_save", [N, N, N]),
    ("no_ocr", [N, N, N]),
    ("no_transcribe", [N, N, N]),
    ("no_diarize", [N, N, N]),
    ("language", [N, N, N]),
    ("detect_labyrinth", [U, N, N]),
    ("waf_mode", [N, N, N]),
    ("allow_private_ips", [U, N, U]),
    ("allow_private_ip", [U, N, U]),
];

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
        "method" => !cfg.method.eq_ignore_ascii_case("GET"),
        "cookies" => match route {
            // `--render` honours `--cookies none`: it sends no cookie.
            Route::Render => {
                !cfg.cookies.eq_ignore_ascii_case("auto")
                    && !cfg.cookies.eq_ignore_ascii_case("none")
            }
            // `--render-dom` always copies the browser's own cookies, so
            // `none` is the one value it cannot honour.
            Route::RenderDom => cfg.cookies.eq_ignore_ascii_case("none"),
            Route::Batch => false,
        },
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
        _ => "Remove the option, or skip the browser route",
    };
    format!("{problem}; refused before any request. {remedy}")
}

/// The first option set that `route` refuses, as the message to print.
pub(super) fn refusal(route: Route, cfg: &FetchConfig) -> Option<String> {
    TABLE
        .iter()
        .find(|(id, cells)| cells[route.index()] == Cell::Refuses && effective(route, id, cfg))
        .map(|(id, _)| refusal_text(route, id, cfg))
}

/// One note naming the options set that `route` ignores, if any.
pub(super) fn ignored_note(route: Route, cfg: &FetchConfig) -> Option<String> {
    let ignored: Vec<String> = TABLE
        .iter()
        .filter(|(id, cells)| cells[route.index()] == Cell::NotUsed && effective(route, id, cfg))
        .map(|(id, _)| flag_of(id))
        .collect();
    if ignored.is_empty() {
        return None;
    }
    Some(format!(
        "note: {} does not use {}",
        route.flag(),
        ignored.join(", ")
    ))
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
}
