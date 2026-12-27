// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11489 PR 1: `nab fetch --1password` refuses, before any request, each
//! case that used to fetch without a login and say nothing about it.
//!
//! A shell script named by `NAB_OP_BIN` plays the 1Password CLI: it serves the
//! items a test gives it and records every call, so a test can assert that
//! `op` was never run. The site is a documentation-range address (192.0.2.1):
//! a refusal comes before any request, and a wrongly made request would reach
//! nothing. No proxy variable is set here, because refusing a proxy is a test
//! of its own. Unix only (the stand-in is `sh`).

#![cfg(unix)]

mod common;

use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::PathBuf;
use std::process::Output;

use common::bench::PROXY_ENV_VARS;

const HOST_URL: &str = "https://192.0.2.1/page";
/// The canonical origin that messages name.
const ORIGIN: &str = "https://192.0.2.1";
const PASSWORD: &str = "pw-hunter2-11489";

/// One item held by the stand-in `op`.
struct Item {
    id: &'static str,
    category: &'static str,
    /// Saved website URLs; the first is the primary one.
    urls: Vec<&'static str>,
    username: Option<&'static str>,
    password: Option<&'static str>,
}

impl Item {
    /// A login for the site, with a username and a password.
    fn login(id: &'static str) -> Self {
        Self {
            id,
            category: "LOGIN",
            urls: vec!["https://192.0.2.1"],
            username: Some("ada"),
            password: Some(PASSWORD),
        }
    }

    fn urls_json(&self) -> String {
        let urls: Vec<String> = self
            .urls
            .iter()
            .enumerate()
            .map(|(i, href)| format!(r#"{{"href":"{href}","primary":{}}}"#, i == 0))
            .collect();
        format!("[{}]", urls.join(","))
    }

    fn list_json(&self) -> String {
        format!(r#"{{"id":"{}","urls":{}}}"#, self.id, self.urls_json())
    }

    fn get_json(&self) -> String {
        let mut fields = Vec::new();
        if let Some(user) = self.username {
            fields.push(format!(r#"{{"id":"username","value":"{user}"}}"#));
        }
        if let Some(password) = self.password {
            fields.push(format!(r#"{{"id":"password","value":"{password}"}}"#));
        }
        format!(
            r#"{{"id":"{}","title":"Fixture {}","category":"{}","urls":{},"fields":[{}]}}"#,
            self.id,
            self.id,
            self.category,
            self.urls_json(),
            fields.join(",")
        )
    }
}

/// How the stand-in `op` behaves.
enum Op {
    /// `op account list` fails: not installed, locked or not signed in.
    Unavailable,
    /// `op item list` fails.
    ListFails,
    /// Serves these items; an id in the second list cannot be read.
    Holds(Vec<Item>, Vec<&'static str>),
}

/// The stand-in `op` and its call log.
struct FakeOp {
    dir: tempfile::TempDir,
}

impl FakeOp {
    fn new(behaviour: &Op) -> Self {
        let dir = tempfile::TempDir::new().expect("temp directory");
        let calls = dir.path().join("calls.log");
        let (account, list, getters) = match behaviour {
            Op::Unavailable => (1, "[]".to_owned(), String::new()),
            Op::ListFails => (0, String::new(), String::new()),
            Op::Holds(items, unreadable) => {
                let rows: Vec<String> = items.iter().map(Item::list_json).collect();
                let arms: String = items
                    .iter()
                    .map(|item| {
                        if unreadable.contains(&item.id) {
                            format!(
                                "  \"{}\") echo 'item read failed' >&2; exit 1 ;;\n",
                                item.id
                            )
                        } else {
                            format!(
                                "  \"{}\") printf '%s\\n' '{}' ;;\n",
                                item.id,
                                item.get_json()
                            )
                        }
                    })
                    .collect();
                (0, format!("[{}]", rows.join(",")), arms)
            }
        };
        let list_line = if list.is_empty() {
            "echo 'vault Private is locked' >&2; exit 1".to_owned()
        } else {
            // printf, not echo: a shell's echo may turn a JSON escape (the tab
            // of the unusable-password case) into a raw control character.
            format!("printf '%s\\n' '{list}'")
        };
        let script = format!(
            "#!/bin/sh\n\
             echo \"$*\" >> \"{calls}\"\n\
             case \"$1 $2\" in\n\
             \"account list\") exit {account} ;;\n\
             \"item list\") {list_line} ;;\n\
             \"item get\")\n  case \"$3\" in\n{getters}  *) exit 1 ;;\n  esac ;;\n\
             *) exit 1 ;;\n\
             esac\n",
            calls = calls.display(),
        );
        // Created executable in one step, so no later chmod is needed.
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o755)
            .open(dir.path().join("op"))
            .expect("create the stand-in op");
        file.write_all(script.as_bytes())
            .expect("fill the stand-in op");
        drop(file);
        Self { dir }
    }

    /// A stand-in that holds one login for the site.
    fn with_login() -> Self {
        Self::new(&Op::Holds(vec![Item::login("i1")], Vec::new()))
    }

    fn path(&self) -> PathBuf {
        self.dir.path().join("op")
    }

    /// What `op` was called with, one entry per call.
    fn calls(&self) -> Vec<String> {
        std::fs::read_to_string(self.dir.path().join("calls.log"))
            .map(|log| log.lines().map(str::to_owned).collect())
            .unwrap_or_default()
    }
}

/// Run `nab fetch URL --1password EXTRA...` with no proxy variable set.
fn run(op: &FakeOp, url: &str, extra: &[&str]) -> Output {
    let mut command = common::nab();
    for var in PROXY_ENV_VARS {
        command.env_remove(var);
    }
    command
        .env("NAB_OP_BIN", op.path())
        .args(["fetch", url, "--1password", "--cookies", "none"])
        .args(extra)
        .output()
        .unwrap()
}

/// A stream's bytes as text.
fn lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// The command was refused: it failed, stdout is empty, stderr says `reason`
/// after the shared prefix, and no secret appears.
fn assert_refused(output: &Output, reason: &str) {
    let (stdout, stderr) = (lossy(&output.stdout), lossy(&output.stderr));
    assert!(!output.status.success(), "not refused: {stdout} {stderr}");
    assert!(stdout.is_empty(), "stdout on a refusal: {stdout}");
    assert!(stderr.contains("--1password: refused"), "{stderr}");
    assert!(stderr.contains(reason), "expected '{reason}' in: {stderr}");
    for secret in [PASSWORD, "ada", "Fixture"] {
        assert!(!stderr.contains(secret), "{secret} leaked: {stderr}");
    }
}

/// The refusal ends with exactly this origin: not a longer host or port that
/// merely starts with it.
fn assert_names_origin(output: &Output, origin: &str) {
    let stderr = lossy(&output.stderr);
    let ends_with_it = stderr
        .lines()
        .any(|line| line.ends_with(&format!(": {origin}")));
    assert!(ends_with_it, "no line ends with ': {origin}' in: {stderr}");
}

/// A local refusal: `op` was never run.
fn assert_refused_before_op(op: &FakeOp, output: &Output, reason: &str) {
    assert_refused(output, reason);
    assert_eq!(
        op.calls(),
        Vec::<String>::new(),
        "op ran before a local refusal"
    );
}

// ── refused before `op` is run: what the request itself says ─────────────────

#[test]
fn a_url_that_is_not_https_is_refused() {
    let op = FakeOp::with_login();
    let output = run(&op, "http://192.0.2.1/page", &[]);
    assert_refused_before_op(&op, &output, "the URL is not https");
}

#[test]
fn a_url_with_user_info_is_refused() {
    let op = FakeOp::with_login();
    let output = run(&op, "https://bob:hunter3@192.0.2.1/page", &[]);
    assert_refused_before_op(&op, &output, "the URL has user info");
}

#[test]
fn a_typed_authorization_or_host_header_is_refused() {
    for header in [
        "Authorization: Basic eDp5",
        "authorization: Bearer t",
        "Host: other.example",
    ] {
        let op = FakeOp::with_login();
        let output = run(&op, HOST_URL, &["--add-header", header]);
        assert_refused_before_op(&op, &output, "a typed Authorization or Host header");
    }
}

#[test]
fn a_proxy_or_tor_is_refused() {
    for extra in [vec!["--proxy", "http://192.0.2.9:3128"], vec!["--tor"]] {
        let op = FakeOp::with_login();
        let output = run(&op, HOST_URL, &extra);
        assert_refused_before_op(&op, &output, "a proxy or Tor");
    }
}

#[test]
fn a_proxy_variable_in_the_environment_is_refused() {
    for var in ["HTTPS_PROXY", "ALL_PROXY"] {
        let op = FakeOp::with_login();
        let output = common::nab()
            .env("NAB_OP_BIN", op.path())
            .env(var, "http://192.0.2.9:3128")
            .args(["fetch", HOST_URL, "--1password", "--cookies", "none"])
            .output()
            .unwrap();
        assert_refused_before_op(&op, &output, "a proxy or Tor");
    }
}

#[test]
fn batch_render_and_warm_up_are_refused() {
    let list = tempfile::NamedTempFile::new().expect("a batch file");
    let batch = list.path().to_string_lossy().into_owned();
    for extra in [
        vec!["--render"],
        vec!["--render-dom"],
        vec!["--interactive"],
        vec!["--warmup-url", "https://192.0.2.1/warm"],
        vec!["--batch", batch.as_str()],
    ] {
        let op = FakeOp::with_login();
        let output = run(&op, HOST_URL, &extra);
        assert_refused_before_op(
            &op,
            &output,
            "--batch, --render, --render-dom, --interactive and --warmup-url",
        );
    }
}

#[test]
fn an_x_article_is_refused_before_op_is_asked() {
    let op = FakeOp::with_login();
    let output = run(&op, "https://x.com/i/article/123", &[]);
    assert_refused_before_op(&op, &output, "does not support X Article URLs");
}

#[test]
fn a_method_other_than_get_is_refused() {
    for method in ["POST", "PUT", "DELETE", "HEAD", "get", "head"] {
        let op = FakeOp::with_login();
        let output = run(&op, HOST_URL, &["-X", method]);
        assert_refused_before_op(&op, &output, "only GET");
    }
}

// ── refused after `op` was asked: what the vault says ────────────────────────

/// An option the request with the login would ignore is refused up front, with
/// a message that names it and `--1password`, rather than dropped.
#[test]
fn an_option_the_login_request_would_drop_is_refused_naming_both() {
    let cases: [(&[&str], &str); 10] = [
        (
            &["--add-header", "X-Trace: 1"],
            "--add-header cannot be combined",
        ),
        (&["--auto-referer"], "--auto-referer cannot be combined"),
        (&["--data", "a=b"], "--data cannot be combined"),
        (&["--diff"], "--diff cannot be combined"),
        (&["--links"], "--links cannot be combined"),
        (&["--headers"], "--headers cannot be combined"),
        (
            &["--capture-cookies"],
            "--capture-cookies cannot be combined",
        ),
        (&["--waf-mode", "replay"], "--waf-mode cannot be combined"),
        (&["--waf-mode", "browser"], "--waf-mode cannot be combined"),
        (
            &["--browser-cdp-url", "ws://127.0.0.1:1"],
            "--browser-cdp-url cannot be combined",
        ),
    ];
    for (args, reason) in cases {
        let op = FakeOp::with_login();
        let output = run(&op, HOST_URL, args);
        assert_refused_before_op(&op, &output, reason);
        assert!(
            lossy(&output.stderr).contains("--1password"),
            "the message names both options: {args:?}"
        );
    }
}

/// Serve `items` (all readable) and fetch the site.
fn with_items(items: Vec<Item>) -> (FakeOp, Output) {
    let op = FakeOp::new(&Op::Holds(items, Vec::new()));
    let output = run(&op, HOST_URL, &[]);
    (op, output)
}

#[test]
fn an_op_that_is_unavailable_is_refused_and_asked_nothing_more() {
    let op = FakeOp::new(&Op::Unavailable);
    let output = run(&op, HOST_URL, &[]);
    assert_refused(&output, "1Password is not available or not signed in");
    assert_eq!(op.calls(), ["account list"]);
}

/// What a missing login and a vault that could not be read both say: the two
/// cannot be told apart, so the message says both.
const NO_LOGIN: &str =
    "no saved login for this exact origin was found, or 1Password could not be read";

#[test]
fn a_list_that_fails_reads_like_no_login_and_repeats_nothing_from_op() {
    let op = FakeOp::new(&Op::ListFails);
    // Verbose, so the warn and debug lines would show a leak too.
    let output = run(&op, HOST_URL, &["-v"]);
    assert_refused(&output, NO_LOGIN);
    // The raw text of `op` is not repeated, in the refusal or in a log line.
    let stderr = lossy(&output.stderr);
    assert!(!stderr.contains("Private"), "{stderr}");
}

#[test]
fn an_item_that_cannot_be_read_reads_like_no_login_and_repeats_nothing_from_op() {
    let op = FakeOp::new(&Op::Holds(vec![Item::login("i1")], vec!["i1"]));
    let output = run(&op, HOST_URL, &["-v"]);
    assert_refused(&output, NO_LOGIN);
    let stderr = lossy(&output.stderr);
    assert!(!stderr.contains("item read failed"), "{stderr}");
}

#[test]
fn no_saved_login_is_refused_naming_the_origin() {
    let (_op, output) = with_items(Vec::new());
    assert_refused(&output, NO_LOGIN);
    assert_names_origin(&output, ORIGIN);
}

#[test]
fn the_origin_named_keeps_a_port_that_is_not_the_default() {
    let op = FakeOp::with_login();
    let output = run(&op, "https://192.0.2.1:8443/page", &[]);
    assert_refused(&output, NO_LOGIN);
    assert_names_origin(&output, "https://192.0.2.1:8443");
}

#[test]
fn a_login_saved_for_a_parent_domain_is_not_used() {
    let mut item = Item::login("i1");
    item.urls = vec!["https://shop.test"];
    let op = FakeOp::new(&Op::Holds(vec![item], Vec::new()));
    let output = run(&op, "https://app.shop.test/page", &[]);
    assert_refused(&output, NO_LOGIN);
    assert_names_origin(&output, "https://app.shop.test");
}

#[test]
fn a_login_whose_primary_url_is_another_port_or_scheme_is_refused() {
    for saved in ["https://192.0.2.1:8443", "http://192.0.2.1"] {
        let mut item = Item::login("i1");
        item.urls = vec![saved];
        let (_op, output) = with_items(vec![item]);
        assert_refused(&output, NO_LOGIN);
        assert_names_origin(&output, ORIGIN);
        // Only the canonical origin asked for is named, never the saved text.
        let stderr = lossy(&output.stderr);
        assert!(!stderr.contains(saved), "{saved} in {stderr}");
    }
}

#[test]
fn a_matching_url_that_is_not_the_primary_one_is_refused() {
    // A stated limit of this version: only the primary URL is matched.
    let mut item = Item::login("i1");
    item.urls = vec!["https://other.test", "https://192.0.2.1"];
    let (_op, output) = with_items(vec![item]);
    assert_refused(&output, NO_LOGIN);
}

#[test]
fn a_login_without_a_username_or_a_password_is_refused() {
    let mut no_user = Item::login("i1");
    no_user.username = None;
    let mut no_password = Item::login("i2");
    no_password.password = None;
    for item in [no_user, no_password] {
        let (_op, output) = with_items(vec![item]);
        assert_refused(&output, "has no username or no password");
    }
}

#[test]
fn an_unusable_username_or_password_is_refused() {
    let mut empty = Item::login("i1");
    empty.username = Some("");
    let mut colon = Item::login("i2");
    colon.username = Some("ada:lovelace");
    let mut control = Item::login("i3");
    control.password = Some(r"pw\tx");
    for item in [empty, colon, control] {
        let (_op, output) = with_items(vec![item]);
        assert_refused(&output, "username or password is not usable");
    }
}

#[test]
fn more_than_one_matching_login_is_refused() {
    let (_op, output) = with_items(vec![Item::login("i1"), Item::login("i2")]);
    assert_refused(&output, "more than one login matches");
}
