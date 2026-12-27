// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! The completeness tests of the CLI sink table.

use clap::{Command, CommandFactory as _};

use super::rows::ROWS;
use super::{Row, SOURCES};
use crate::cmd::sink_check::{duplicates, real_test};

/// The command paths that need a row: every command with no subcommand, and
/// every command that can run without one. The `help` pseudo-command is not a
/// command of nab.
fn paths_needing_a_row(command: &Command, prefix: &str, out: &mut Vec<String>) {
    for sub in command.get_subcommands().filter(|s| s.get_name() != "help") {
        let path = if prefix.is_empty() {
            sub.get_name().to_owned()
        } else {
            format!("{prefix} {}", sub.get_name())
        };
        let has_children = sub.get_subcommands().any(|s| s.get_name() != "help");
        if !has_children || !sub.is_subcommand_required_set() {
            out.push(path.clone());
        }
        paths_needing_a_row(sub, &path, out);
    }
}

fn sink_of(row: &Row) -> super::Sink {
    match row {
        Row::Screened { sink, .. } | Row::NoServerText { sink, .. } | Row::Limit { sink, .. } => {
            *sink
        }
    }
}

/// Every command path has a row and no row names a path that does not exist:
/// a new command fails this test with its path.
#[test]
fn every_command_path_has_a_row_and_no_row_is_stale() {
    let mut paths = Vec::new();
    paths_needing_a_row(&crate::Cli::command(), "", &mut paths);
    assert!(paths.len() >= 30, "the command tree looks empty: {paths:?}");

    let twice = duplicates(paths.iter().map(String::as_str));
    assert!(twice.is_empty(), "a command path occurs twice: {twice:?}");

    let wanted: std::collections::BTreeSet<&str> = paths.iter().map(String::as_str).collect();
    let rowed: std::collections::BTreeSet<&str> = ROWS.iter().map(Row::path).collect();
    let missing: Vec<&&str> = wanted.difference(&rowed).collect();
    let stale: Vec<&&str> = rowed.difference(&wanted).collect();
    assert!(
        missing.is_empty(),
        "commands with no row in cli_sink_table_tests/rows.rs (classify their output): {missing:?}"
    );
    assert!(
        stale.is_empty(),
        "rows for commands that do not exist: {stale:?}"
    );
}

/// One route has one row.
#[test]
fn no_route_has_two_rows() {
    let keys: Vec<String> = ROWS
        .iter()
        .map(|row| format!("{} / {:?}", row.path(), sink_of(row)))
        .collect();
    let twice = duplicates(keys.iter().map(String::as_str));
    assert!(twice.is_empty(), "two rows for one route: {twice:?}");
}

/// Each named test exists as a real test; the other rows say what they rest on.
#[test]
fn every_named_test_exists_and_the_other_rows_say_why() {
    let mut problems = Vec::new();
    for row in ROWS {
        let (path, sink) = (row.path(), sink_of(row));
        match row {
            Row::Screened { tests, .. } => {
                if tests.is_empty() {
                    problems.push(format!("{path} / {sink:?}: no test named"));
                }
                for id in *tests {
                    let Some((file, function)) = id.split_once("::") else {
                        problems.push(format!("{path}: `{id}` is not file::function"));
                        continue;
                    };
                    if let Some((_, source)) = SOURCES.iter().find(|(known, _)| *known == file) {
                        if let Err(why) = real_test(source, function) {
                            problems.push(format!("{path}: {file}: {why}"));
                        }
                    } else {
                        problems.push(format!("{path}: no source `{file}` in SOURCES"));
                    }
                }
            }
            Row::NoServerText { fields, .. } if fields.trim().is_empty() => {
                problems.push(format!("{path} / {sink:?}: NoServerText names no fields"));
            }
            Row::Limit { reason, .. } if reason.trim().is_empty() => {
                problems.push(format!("{path} / {sink:?}: a Limit gives no reason"));
            }
            Row::NoServerText { .. } | Row::Limit { .. } => {}
        }
    }
    assert!(problems.is_empty(), "{problems:#?}");
}
