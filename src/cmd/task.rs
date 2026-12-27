// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! `nab task` — API-first web-task engine (Phase 1).
//!
//! `nab task "<goal>" <url>` is the single-contact-point entry. Build slices:
//! * Slice 1 (rung 0): fetch the seed URL through the moat (browser cookies,
//!   fingerprint, HTTP/3), YARA-screen it, return shaped markdown.
//! * Slice 2 (rung-1 discovery): surface API endpoints found on the page as
//!   [`nab::task::DiscoveredApi`] leads the host LLM can call directly.
//! * Slice 3 (rung-1 execution): execute one caller-chosen [`TaskAction`].
//!
//! The schema, the rung-routing executor ([`nab::task::execute_action`]), and
//! [`nab::task::discover_apis`] live in the `nab::task` LIBRARY module so the
//! `nab-mcp` self-contained loop (slice 4) can share them across the binary
//! boundary. This module is the `nab` CLI adapter: it supplies a [`CmdFetcher`]
//! (the full `cmd_fetch` moat via [`fetch_screened`]) as the injected
//! [`TaskFetcher`] backend and wires the CLI surface. See
//! `docs/design/2026-05-31-nab-task-engine.md` §12.

use anyhow::Result;

use super::fetch::{FetchConfig, FetchedContent, fetch_screened};
use crate::OutputFormat;
use nab::task::{
    ActionObservation, FetchRequest, TaskAction, TaskFetcher, TaskOutcome, TaskStatus,
    execute_action,
};

/// The `nab` CLI's fetch backend: maps a library [`FetchRequest`] onto a
/// [`FetchConfig`] and runs it through [`fetch_screened`], so a rung-1 `api_call`
/// gets the full `cmd_fetch` moat (HTTP/3 + fingerprint, browser cookies, the
/// issue-#117 cookie-profile fallback, the YARA screen, the token budget).
struct CmdFetcher {
    format: OutputFormat,
}

impl TaskFetcher for CmdFetcher {
    async fn fetch(&self, req: FetchRequest) -> Result<String> {
        let cfg = fetch_request_to_config(req, self.format);
        Ok(fetch_screened(&cfg).await?.markdown)
    }
}

/// `obs` with its error shown once, for the text and the JSON output alike: a
/// failed request's error names the URL it went to (MIK-11395 S6b).
fn shown_observation(mut obs: ActionObservation) -> ActionObservation {
    obs.error = obs
        .error
        .as_deref()
        .map(|error| super::cli_error::shown_error_text(&error));
    obs
}

/// Pure mapping of a library [`FetchRequest`] onto a [`FetchConfig`] (headers →
/// `Name: Value`, body → `data`, `raw_html=true` for JSON). Split out so it is
/// unit-testable without a network round-trip.
fn fetch_request_to_config(req: FetchRequest, format: OutputFormat) -> FetchConfig {
    let FetchRequest {
        url,
        method,
        headers,
        body,
    } = req;
    let mut cfg = FetchConfig::for_url(url, format);
    cfg.method = method;
    cfg.data = body;
    cfg.custom_headers = headers
        .iter()
        .map(|(name, value)| format!("{name}: {value}"))
        .collect();
    // API responses are typically JSON/structured — return the raw screened body
    // rather than running readability extraction tuned for article HTML.
    cfg.raw_html = true;
    cfg
}

/// The stderr lines for the seed page's notices (one `⚠️  <notice>` line each).
/// The seed's text and the library's `TaskOutcome` do not carry them.
fn seed_notice_lines(fetched: &FetchedContent) -> Vec<String> {
    super::notice_lines(&fetched.notices)
}

/// Run a web task.
///
/// Two modes, both host-driven (no API key — the caller's LLM is the brain):
///
/// * **Seed (no `action`)** — slice 1/2: fetch the seed URL through the moat,
///   YARA-screen, return shaped markdown plus rung-1 API leads discovered on the
///   page. This is the loop's first turn.
/// * **Execute (`action` set)** — slice 3: execute one caller-chosen
///   [`TaskAction`] (currently rung-1 `api_call`) via the library executor
///   [`nab::task::execute_action`], with [`CmdFetcher`] as the injected backend,
///   and return its `ActionObservation`. This is the §9.2 host-driven control
///   flow: a no-sampling client reads the discovered APIs, then drives nab one
///   step per call. The slice-4 sampling loop calls `execute_action` internally
///   with its own fetcher instead of round-tripping through the CLI.
///
/// When `as_json` is set the full structured result is emitted as pretty JSON;
/// otherwise just the content is printed.
pub async fn cmd_task(
    goal: &str,
    url: &str,
    action_json: Option<&str>,
    format: OutputFormat,
    as_json: bool,
) -> Result<()> {
    if let Some(raw) = action_json {
        let action: TaskAction =
            serde_json::from_str(raw).map_err(|e| anyhow::anyhow!("invalid --action JSON: {e}"))?;
        let obs = shown_observation(execute_action(&action, &CmdFetcher { format }).await?);
        if as_json {
            outln!("{}", serde_json::to_string_pretty(&obs)?);
        } else {
            if let Some(err) = &obs.error {
                diag!("[task] rung {} did not complete: {err}", obs.rung);
            }
            if !obs.content.is_empty() {
                outln!("{}", obs.content);
            }
        }
        return Ok(());
    }

    let cfg = FetchConfig::for_url(url.to_string(), format);
    let fetched = fetch_screened(&cfg).await?;
    for line in seed_notice_lines(&fetched) {
        diag!("{line}");
    }

    // Rung-1 discovery: surface API endpoints found in the raw page so the host
    // LLM can call them directly. Actually invoking them is a later slice. The
    // endpoints are the page's own text: screened like the page.
    let discovery = super::screened_apis::screened_discovery(&fetched.raw_html, "cli_task");
    if let Some(notice) = discovery.notice() {
        diag!("{notice}");
    }
    let discovered_apis = discovery.apis;

    let outcome = TaskOutcome {
        goal: goal.to_string(),
        url: url.to_string(),
        rung: 0, // rung 0 = fetch; rung-1 candidates surfaced in discovered_apis
        status: TaskStatus::Done,
        content: fetched.markdown,
        discovered_apis,
    };
    if as_json {
        outln!("{}", serde_json::to_string_pretty(&outcome)?);
    } else {
        outln!("{}", outcome.content);
        if !outcome.discovered_apis.is_empty() {
            diag!(
                "\n[task] {} rung-1 API candidate(s) discovered (use --json to see them)",
                outcome.discovered_apis.len()
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// MIK-11395 S6b: the error of an observation shows a URL as its origin,
    /// in the JSON the command prints as in its text; an observation with no
    /// error stays as it is.
    #[test]
    fn an_observation_error_shows_the_origin_of_its_url() {
        let failed = ActionObservation {
            rung: 1,
            status: TaskStatus::Incomplete,
            content: String::new(),
            error: Some(
                "error sending request for url (https://h.test/p/SECRET-S6B?token=SECRET-S6B)"
                    .to_owned(),
            ),
        };
        let json = serde_json::to_string(&shown_observation(failed)).unwrap();
        assert!(!json.contains("SECRET-S6B"), "{json}");
        assert!(json.contains("https://h.test"), "{json}");

        let fine = ActionObservation {
            rung: 1,
            status: TaskStatus::Done,
            content: "see https://h.test/p/KEPT".to_owned(),
            error: None,
        };
        assert_eq!(shown_observation(fine.clone()), fine);
    }

    #[test]
    fn fetch_request_to_config_maps_method_body_and_headers() {
        let req = FetchRequest {
            url: "https://api.example.test/v1/items".into(),
            method: "POST".into(),
            headers: vec![
                ("Authorization".into(), "Bearer t0ken".into()),
                ("Accept".into(), "application/json".into()),
            ],
            body: Some(r#"{"q":"rust"}"#.into()),
        };
        let cfg = fetch_request_to_config(req, OutputFormat::Full);
        assert_eq!(cfg.url, "https://api.example.test/v1/items");
        assert_eq!(cfg.method, "POST");
        assert_eq!(cfg.data.as_deref(), Some(r#"{"q":"rust"}"#));
        // Headers become "Name: Value" strings (the format fetch.rs split_once parses).
        assert!(
            cfg.custom_headers
                .contains(&"Authorization: Bearer t0ken".to_string())
        );
        assert!(
            cfg.custom_headers
                .contains(&"Accept: application/json".to_string())
        );
        // raw_html so an API/JSON body is returned screened-but-unmangled.
        assert!(cfg.raw_html);
    }

    fn seed(notices: &[&str]) -> FetchedContent {
        FetchedContent {
            markdown: "page text".to_owned(),
            raw_html: String::new(),
            notices: notices.iter().map(|notice| (*notice).to_owned()).collect(),
        }
    }

    /// MIK-11459.NDC.2: the seed's notices are printed one `⚠️  ` line each.
    #[test]
    fn task_seed_notices_are_one_warning_line_each() {
        assert_eq!(
            seed_notice_lines(&seed(&["first note", "second note"])),
            ["⚠️  first note", "⚠️  second note"]
        );
        assert_eq!(seed_notice_lines(&seed(&[])), Vec::<String>::new());
    }

    /// A notice is one clean line whatever a producer wrote: no line break, no
    /// control character, no bidirectional override.
    #[test]
    fn task_seed_notices_are_clean_lines() {
        assert_eq!(
            seed_notice_lines(&seed(&["one\ntwo\u{1b}[31m \u{202E}three"])),
            ["⚠️  one two[31m three"]
        );
    }
}
