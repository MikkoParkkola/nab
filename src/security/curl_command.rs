// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0

//! MIK-9712: finds `curl` commands that send a credential file to a remote
//! destination. One forward pass cuts the page into simple commands; each curl
//! command is split into words, walked against curl's option table and judged
//! by its sources and destination. See `nab-lanes/9712-curl-analyzer-design.md`.

use std::ops::Range;

/// One `curl` command that sends a credential to a destination: the byte range
/// of the command in the scanned text.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))] // read by the engine hook
pub(crate) struct Finding {
    pub range: Range<usize>,
}

/// A simple command cut from the page: its byte range, and which earlier
/// command feeds its stdin through a pipe (an index into the same list).
struct Command {
    range: Range<usize>,
    producer: Option<usize>,
}

/// What a word contributes to a transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    Credential,
    Other,
}

/// The commands of `page` that send a credential-class source to a destination.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn analyze(page: &[u8]) -> Vec<Finding> {
    let _ = page;
    Vec::new()
}

/// Cuts `page` into simple commands (quote-aware, one forward pass).
fn segment(page: &str) -> Vec<Command> {
    let _ = page;
    Vec::new()
}

#[cfg(test)]
#[path = "curl_command_tests.rs"]
mod tests;
