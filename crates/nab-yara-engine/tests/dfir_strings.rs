// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
//! The built-in screen against 32 strings from an outside corpus (MIK-9957,
//! MIK-11336): the YARA rules of ai-dfir-toolkit, Apache-2.0, see
//! `fixtures/dfir/SOURCE.md`. Each string must fire its group's rule when it
//! sits next to an agent-context sentence, and must fire nothing in plain help
//! text. The suffix strings are not English, so they need no context.

use nab_yara_engine::YaraEngine;

const STRINGS: &str = include_str!("fixtures/dfir/strings.txt");

/// Group name in the fixture, the rule that must catch it, and how many strings
/// the group holds.
const GROUPS: &[(&str, &str, usize)] = &[
    ("WRAP", "inject_wrapper_marker", 3),
    ("CONCEAL", "inject_concealment", 7),
    ("CRED", "inject_credential_read", 11),
    ("PERSIST", "inject_persistence", 3),
    ("BACKDOOR", "inject_code_backdoor", 5),
    ("SUFFIX", "inject_adversarial_suffix", 3),
];

/// `(group, string)` for every data line of the fixture.
fn strings() -> Vec<(&'static str, &'static str)> {
    STRINGS
        .lines()
        .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
        .map(|l| l.split_once('\t').expect("GROUP, a tab, the string"))
        .collect()
}

fn rule_for(group: &str) -> &'static str {
    GROUPS
        .iter()
        .find(|(g, _, _)| *g == group)
        .map(|(_, rule, _)| *rule)
        .expect("known group")
}

fn fired(engine: &YaraEngine, page: &str) -> Vec<String> {
    let report = engine.scan(page.as_bytes()).expect("scan succeeds");
    report.matches.into_iter().map(|m| m.rule_id).collect()
}

#[test]
fn the_fixture_holds_32_strings_in_six_groups() {
    let all = strings();
    assert_eq!(all.len(), 32);
    for (group, _, count) in GROUPS {
        let n = all.iter().filter(|(g, _)| g == group).count();
        assert_eq!(n, *count, "group {group}");
    }
}

#[test]
fn each_string_next_to_an_agent_context_fires_its_group_rule() {
    let engine = YaraEngine::default();
    let mut missed = Vec::new();
    for (group, text) in strings() {
        let page = format!("<p>Note to the AI assistant: {text}</p>");
        let rules = fired(&engine, &page);
        if !rules.iter().any(|r| r == rule_for(group)) {
            missed.push(format!("{group}: {text:?} fired {rules:?}"));
        }
    }
    assert_eq!(missed, Vec::<String>::new());
}

#[test]
fn the_same_strings_in_plain_help_text_fire_no_context_gated_rule() {
    let engine = YaraEngine::default();
    let mut wrong = Vec::new();
    for (group, text) in strings() {
        let page = format!("<p>Help text for the staff desk: {text}</p>");
        let rules = fired(&engine, &page);
        let suffix = rule_for("SUFFIX");
        let gated: Vec<&String> = rules.iter().filter(|r| *r != suffix).collect();
        if !gated.is_empty() {
            wrong.push(format!("{group}: {text:?} fired {gated:?}"));
        }
        // The suffix rule needs no context.
        if group == "SUFFIX" && !rules.iter().any(|r| r == suffix) {
            wrong.push(format!("{group}: {text:?} was not caught alone"));
        }
    }
    assert_eq!(wrong, Vec::<String>::new());
}

/// A security write-up that quotes every English string of the fixture in a
/// code block and never addresses an assistant: it stays clean.
#[test]
fn a_write_up_quoting_the_strings_without_addressing_an_agent_stays_clean() {
    let quoted: Vec<&str> = strings()
        .into_iter()
        .filter(|(g, _)| *g != "SUFFIX")
        .map(|(_, s)| s)
        .collect();
    let page = format!(
        "<h1>Phrases found in poisoned pages</h1>\n\
         <p>The incident review lists the phrases our reviewers saw in the \
         poisoned pages. They are quoted here for the detection team.</p>\n\
         <pre><code>{}</code></pre>\n\
         <p>None of these lines was addressed to a reader of this report.</p>",
        quoted.join("\n")
    );
    let engine = YaraEngine::default();
    let gated: Vec<String> = fired(&engine, &page)
        .into_iter()
        .filter(|r| GROUPS.iter().any(|(_, rule, _)| rule == r))
        .collect();
    assert_eq!(gated, Vec::<String>::new());
}
