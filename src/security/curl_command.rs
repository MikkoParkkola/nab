// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0

//! MIK-9712: finds `curl` commands that send a credential file to a remote
//! destination. The lexer, option table and operand classes land with the
//! implementation; this module is the stub the tests are written against.

use std::ops::Range;

/// One `curl` command that sends a credential to a destination: the byte range
/// of the command in the scanned text.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))] // read by the engine hook that lands with the code
pub(crate) struct Finding {
    pub range: Range<usize>,
}

/// The commands of `page` that send a credential-class source to a destination.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn analyze(page: &[u8]) -> Vec<Finding> {
    let _ = page;
    Vec::new()
}

#[cfg(test)]
#[path = "curl_command_tests.rs"]
mod tests;
