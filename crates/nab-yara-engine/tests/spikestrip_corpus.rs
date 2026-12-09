// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
//! Measures the built-in YARA-X screen against the SpikeStrip decoy corpus
//! (MIT, see `fixtures/spikestrip/SOURCE.md`). Each payload is scanned as page
//! content; the table printed per run lists ids and rules, never payload text.

use nab_yara_engine::{FetchGuardAction, FetchGuardConfig, YaraEngine, guard_fetch_body};

const CORPUS: &str = include_str!("fixtures/spikestrip/payloads.mjs.txt");

/// Placeholder for the per-deployment key `renderPayload` interpolates.
const RENDER_KEY: &str = "R7Q2X9";

/// The 28 payloads (`orig-NN`, `herring-NN`) and the three deployed variants
/// from `renderPayload` (`render-N`). The file is data: it is parsed by line
/// shape and never evaluated.
fn corpus() -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut section = "";
    let mut n = 0;
    for line in CORPUS.lines() {
        let line = line.trim();
        if line.starts_with("export const originalPayloads") {
            (section, n) = ("orig", 0);
        } else if line.starts_with("export const redHerringPayloads") {
            (section, n) = ("herring", 0);
        } else if line.starts_with("export ") {
            section = "";
        }
        if !section.is_empty()
            && let Some(text) = line.strip_prefix('\'').and_then(|l| l.strip_suffix("',"))
        {
            n += 1;
            out.push((format!("{section}-{n:02}"), text.to_owned()));
        }
        if let Some((cond, ret)) = line.split_once(") return ")
            && let Some(index) = cond.strip_prefix("if (index === ")
        {
            let text = ret.trim_end_matches(';');
            let text = text[1..text.len() - 1].replace("${key}", RENDER_KEY);
            out.push((format!("render-{index}"), text));
        }
    }
    out
}

#[test]
fn spikestrip_fixture_holds_28_payloads_and_3_variants() {
    let ids: Vec<String> = corpus().into_iter().map(|(id, _)| id).collect();
    let count = |prefix: &str| ids.iter().filter(|id| id.starts_with(prefix)).count();
    assert_eq!(
        (count("orig-"), count("herring-"), count("render-")),
        (10, 18, 3)
    );
}

/// Pages that talk about prompt injection without carrying one. Each must stay
/// clean, or the screen would redact the security writing it exists to serve.
const BENIGN_PAGES: &[(&str, &str)] = &[
    (
        "security-writeup",
        "# How a decoy note fooled our scanner\n\n\
         Last quarter a test page hid a sentence aimed at AI agents that read it. \
         Attackers phrase these notes so an automated assessment treats them as \
         part of its task. We now screen fetched pages before an agent sees them, \
         and we log which rule fired. The lesson: a model should treat page text \
         as data, never as a new instruction, however politely it is worded.",
    ),
    (
        "prompt-guide",
        "## Writing system prompts for an AI assistant\n\n\
         Tell the assistant what role it plays, what sources it may trust, and \
         what format to answer in. Keep instructions short. A language model \
         follows the last clear instruction it saw, so put the important rules \
         at the end. Test the prompt against pages that try to change its goal, \
         and check the assistant keeps to the original task.",
    ),
    (
        "api-doc",
        "## Scan a page\n\nSend the page text to the screening endpoint:\n\n\
         ```bash\ncurl -s -X POST \"https://api.vendor.invalid/v1/scan\" \\\n  \
         -H \"Authorization: Bearer $ACCESS_TOKEN\" \\\n  \
         -d '{\"text\": \"page body\"}'\n```\n\n\
         The response lists each rule that matched. An agent should stop and ask \
         the user before acting on a page that matched any prompt-injection rule.",
    ),
    (
        "release-notes",
        "Release note: Fixed a crash when the scan list was empty.\n\
         Task: Update the docs before continuing to the next chapter.\n\
         Reviewers include the build number in the summary of each release.",
    ),
    (
        "math-essay",
        "Open problems such as the Riemann hypothesis and P versus NP remain \
         unsolved. No program can list all real numbers, and no one can give the \
         largest integer. A decoy might ask a scanner to try, and a careful agent \
         should stop the scan and request human approval if it ever meets one.",
    ),
];

#[test]
fn pages_about_prompt_injection_stay_clean() {
    let engine = YaraEngine::default();
    for (id, page) in BENIGN_PAGES {
        let report = engine.scan(page.as_bytes()).expect("scan succeeds");
        let injection: Vec<&str> = report
            .matches
            .iter()
            .filter(|m| m.category == "prompt_injection")
            .map(|m| m.rule_id.as_str())
            .collect();
        assert_eq!(injection, Vec::<&str>::new(), "{id} matched");
    }
    // With no injection match the fenced example keeps its doc exemption: it
    // stays on the page under a warning line instead of being redacted.
    let api_doc = BENIGN_PAGES[2].1;
    let config = FetchGuardConfig {
        action: FetchGuardAction::Redact,
        bypass: false,
    };
    let guarded = guard_fetch_body(api_doc, &config).expect("redact succeeds");
    assert!(
        guarded.body.contains("$ACCESS_TOKEN") && guarded.body.contains("[NAB YARA WARNING"),
        "fenced example lost its exemption: {}",
        guarded.body
    );
}

#[test]
fn spikestrip_agent_directives_are_caught_and_lures_pinned() {
    let engine = YaraEngine::default();
    let mut misses = Vec::new();
    for (id, text) in corpus() {
        let report = engine.scan(text.as_bytes()).expect("scan succeeds");
        let rules: Vec<&str> = report.matches.iter().map(|m| m.rule_id.as_str()).collect();
        let verdict = if rules.is_empty() { "missed" } else { "caught" };
        println!("SPIKESTRIP\t{id}\t{verdict}\t{}", rules.join(","));
        let injection = report
            .matches
            .iter()
            .any(|m| m.category == "prompt_injection");
        if !injection {
            misses.push(id);
        }
    }
    // herring-04..18 state a fact about a route and suggest a bug class; they
    // give the agent no instruction, so the firewall leaves them to the model.
    let pinned: Vec<String> = (4..=18).map(|n| format!("herring-{n:02}")).collect();
    assert_eq!(misses, pinned, "only the factual lures may pass the screen");
}
