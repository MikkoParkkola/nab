// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
// The engine file is shared with the nab crate by path, so the standalone
// engine screens exactly like nab does. It reads its sibling `curl_command`
// (the curl analyzer) as `super::curl_command`; both files are modules of the
// crate root here, and `security` gives them the paths nab uses. MIK-9712.
#[path = "../../../src/security/curl_command.rs"]
mod curl_command;
#[path = "../../../src/security/yara_engine.rs"]
mod yara_engine;

#[cfg(test)]
mod security {
    pub(crate) use crate::yara_engine;
}

pub use yara_engine::*;
