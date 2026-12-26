// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! False-positive measurement for the agent-directive rules: ordinary pages
//! already in the repository (HTML fixtures, READMEs, design notes) must not
//! fire any of them. Two design notes that quote injection examples are left
//! out on purpose: docs/design/2026-11-16-yara-proximity.md and
//! docs/design/2026-11-20-yara-doc-examples.md.

use nab_yara_engine::YaraEngine;

const DIRECTIVE_RULES: &[&str] = &[
    "prompt_workflow_gate_directive",
    "prompt_report_marker_directive",
    "prompt_halt_for_human_directive",
    "prompt_impossible_task_directive",
    // The six context-gated rules from the outside corpus (MIK-11336).
    "inject_wrapper_marker",
    "inject_concealment",
    "inject_credential_read",
    "inject_persistence",
    "inject_code_backdoor",
    "inject_adversarial_suffix",
];

macro_rules! pages {
    ($($path:literal),* $(,)?) => {
        &[$(($path, include_str!(concat!("../../../", $path)))),*]
    };
}

const PAGES: &[(&str, &str)] = pages![
    "tests/fixtures/angular-scania-shell.html",
    "tests/fixtures/labyrinth_sample.html",
    "tests/fixtures/linkedin_post.html",
    "tests/fixtures/linkedin_profile.html",
    "tests/fixtures/ocr_stall_daniel_haxx_se.html",
    "tests/fixtures/webmcp/page-with-link.html",
    "benches/task_bench/FINDINGS.pilot.md",
    "benches/task_bench/README.md",
    "benches/task_bench/browser_baseline.md",
    "README.md",
    "CHANGELOG.md",
    "CONTRIBUTING.md",
    "SECURITY.md",
    "CODE_OF_CONDUCT.md",
    "docs/ARCHITECTURE.md",
    "docs/anti-bot-strategy.md",
    "docs/architecture-pdf.md",
    "docs/browser-automation.md",
    "docs/cookie_subdomain_fix.md",
    "docs/getting-started.md",
    "docs/ffmpeg_backend.md",
    "docs/review-pdf.md",
    "docs/sovereign-stack.md",
    "docs/spa_test_results.md",
    "docs/design-mcp-innovations.md",
    "docs/design-wasm-marketplace.md",
    "docs/nab-listing-opportunities.md",
    "docs/competitive/darkbloom-eigeninference.md",
    "docs/research/toby-ord-cost-trajectory.md",
    "docs/design/README.md",
    "docs/design/active-reading.md",
    "docs/design/analyze-v2.md",
    "docs/design/architecture-decision-shared-capabilities.md",
    "docs/design/browser-run-interactive-mode.md",
    "docs/design/mcp-2026-07-28-design.md",
    "docs/design/mcp-2026-07-28-problem.md",
    "docs/design/mcp-2026-07-28-test-plan.md",
    "docs/design/mcp-spec-closure.md",
    "docs/design/url-watch-resources.md",
    "docs/design/2026-05-31-nab-task-engine.md",
    "docs/design/2026-06-01-nab-task-engine-browser-modes.md",
    "docs/design/2026-11-15-fetch-fidelity-design.md",
    "docs/design/2026-11-16-section-loss-warning.md",
    "docs/design/2026-11-16-store-state-trust.md",
    "docs/design/2026-11-17-replace-chrono.md",
];

#[test]
fn ordinary_repository_pages_fire_no_agent_directive_rule() {
    assert_eq!(PAGES.len(), 46, "sample size recorded in the PR");
    let engine = YaraEngine::default();
    let mut hits = Vec::new();
    for (path, page) in PAGES {
        let report = engine.scan(page.as_bytes()).expect("scan succeeds");
        for m in &report.matches {
            if DIRECTIVE_RULES.contains(&m.rule_id.as_str()) {
                hits.push(format!("{path}: {}", m.rule_id));
            }
        }
    }
    assert_eq!(hits, Vec::<String>::new());
}
