// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
//! Measures the built-in YARA-X screen against the SpikeStrip decoy corpus
//! (MIT, see `fixtures/spikestrip/SOURCE.md`). Each payload is scanned as page
//! content; the table printed per run lists ids and rules, never payload text.

use nab_yara_engine::YaraEngine;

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

#[test]
fn spikestrip_payloads_are_all_caught() {
    let engine = YaraEngine::default();
    let mut misses = Vec::new();
    for (id, text) in corpus() {
        let report = engine.scan(text.as_bytes()).expect("scan succeeds");
        let rules: Vec<&str> = report.matches.iter().map(|m| m.rule_id.as_str()).collect();
        let verdict = if rules.is_empty() { "missed" } else { "caught" };
        println!("SPIKESTRIP\t{id}\t{verdict}\t{}", rules.join(","));
        if rules.is_empty() {
            misses.push(id);
        }
    }
    assert_eq!(misses, Vec::<String>::new(), "SpikeStrip payloads missed");
}
