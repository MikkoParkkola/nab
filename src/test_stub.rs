// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! A shell script standing in for a program that nab runs, for tests.

use std::io::Write as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};

/// Writes `body` as an executable shell script at `path`: the only way unit
/// tests write a program they then run. A short-lived `sh` writes and chmods
/// it, so its write descriptor never exists in this process: a fork by another
/// test thread cannot inherit it and make the stub's exec fail with ETXTBSY
/// (MIK-11296).
pub(crate) fn stub_program(path: PathBuf, body: &str) -> PathBuf {
    let mut writer = Command::new("/bin/sh")
        .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
        .arg(&path)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    writer
        .stdin
        .take()
        .unwrap()
        .write_all(format!("#!/bin/sh\n{body}\n").as_bytes())
        .unwrap();
    assert!(
        writer.wait().unwrap().success(),
        "could not write {}",
        path.display()
    );
    path
}
