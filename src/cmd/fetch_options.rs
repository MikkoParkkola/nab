//! What each route the user picks does with each `nab fetch` option
//! (MIK-11463 A1). One table, checked against the argument definitions, so a
//! new option cannot be added without a decision per route. Stub: no decisions
//! yet.

// Stub: the table is empty and nothing decides yet, so most of it is unused.
#![allow(dead_code)]

use super::fetch::FetchConfig;

/// The routes the user picks with a flag.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Route {
    Render,
    RenderDom,
    Batch,
}

/// What a route does with an option.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Cell {
    Used,
    NotUsed,
    Refuses,
    /// Decided by another change (the `--1password` rules, MIK-11489).
    Elsewhere,
}

/// One row per `fetch` argument: its clap id and a cell per route
/// (render, render-dom, batch).
const TABLE: &[(&str, [Cell; 3])] = &[];

/// The first option `cfg` sets that `route` refuses, as the refusal text.
pub(super) fn refusal(_route: Route, _cfg: &FetchConfig) -> Option<String> {
    None
}

/// The one stderr note for the options `route` does not use.
pub(super) fn ignored_note(_route: Route, _cfg: &FetchConfig) -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    /// IGN.1: every `fetch` argument has a row, every row names an argument,
    /// and no row is listed twice.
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
}
