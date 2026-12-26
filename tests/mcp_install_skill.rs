// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! `nab mcp install --client claude-code` also writes nab's skill to
//! `~/.claude/skills/nab/SKILL.md` (MIK-11110). Each case runs the built `nab`
//! against a throwaway home directory, so nothing touches the real one.
//!
//! The skill is written when absent, up to date when identical, reported (and
//! the exit status non-zero) when it differs, and replaced only with `--force`.
//!
//! Unix only: these cases point the child at a throwaway home through
//! environment variables, and the Windows home lookup does not read them, so
//! there they could touch the real Claude config. The installer's own unit
//! tests take the home as an argument and run everywhere.

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn nab(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_nab"))
        .args(["mcp", "install"])
        .args(args)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("APPDATA", home)
        .env_remove("NAB_BROWSER_CDP_WS")
        .output()
        .expect("run nab")
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn skill(home: &Path) -> PathBuf {
    home.join(".claude/skills/nab/SKILL.md")
}

fn embedded() -> Vec<u8> {
    std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("plugin/skills/nab/SKILL.md"))
        .expect("plugin skill")
}

const MINE: &[u8] = b"my own skill";

#[test]
fn claude_code_gets_the_config_entry_and_the_skill() {
    let home = tempfile::tempdir().unwrap();
    let out = nab(home.path(), &["--client", "claude-code"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(home.path().join(".claude.json").is_file(), "the MCP entry");
    assert_eq!(std::fs::read(skill(home.path())).unwrap(), embedded());
    let said = text(&out);
    assert!(said.contains("skill"), "its own line: {said}");
    assert!(
        said.contains(&skill(home.path()).display().to_string()),
        "{said}"
    );
    assert_eq!(
        std::fs::read_dir(skill(home.path()).parent().unwrap())
            .unwrap()
            .count(),
        1,
        "no marker, no backup"
    );
}

#[test]
fn a_dry_run_prints_both_plans_and_writes_nothing_in_every_case() {
    for state in ["absent", "identical", "differs"] {
        let home = tempfile::tempdir().unwrap();
        if state != "absent" {
            std::fs::create_dir_all(skill(home.path()).parent().unwrap()).unwrap();
            let bytes = if state == "identical" {
                embedded()
            } else {
                MINE.to_vec()
            };
            std::fs::write(skill(home.path()), &bytes).unwrap();
        }
        let before = std::fs::read(skill(home.path())).ok();
        let out = nab(
            home.path(),
            &["--client", "claude-code", "--dry-run", "--force"],
        );
        assert!(out.status.success(), "{state}: {}", text(&out));
        let said = text(&out);
        assert!(
            said.contains("Would write to"),
            "{state}: the config plan: {said}"
        );
        assert!(said.contains("skill"), "{state}: the skill plan: {said}");
        assert!(
            !home.path().join(".claude.json").exists(),
            "{state}: no config written"
        );
        assert_eq!(
            std::fs::read(skill(home.path())).ok(),
            before,
            "{state}: skill untouched"
        );
    }
}

#[test]
fn other_clients_do_not_write_the_skill() {
    for client in ["claude-desktop", "cursor", "windsurf"] {
        let home = tempfile::tempdir().unwrap();
        let out = nab(home.path(), &["--client", client]);
        assert!(out.status.success(), "{client}: {}", text(&out));
        assert!(
            !home.path().join(".claude").exists(),
            "{client} wrote the skill"
        );
    }
}

/// Every combination of config result and skill result: the exit status is
/// non-zero when the config failed or the skill differs and was not replaced,
/// the skill file ends as the rule says, and each part reports itself.
#[test]
fn the_exit_status_for_every_config_and_skill_combination() {
    for config in ["fresh", "present", "broken"] {
        for skill_state in ["absent", "identical", "differs"] {
            for force in [false, true] {
                let home = tempfile::tempdir().unwrap();
                let case = format!("config {config}, skill {skill_state}, force {force}");
                if config == "present" {
                    assert!(
                        nab(home.path(), &["--client", "claude-code"])
                            .status
                            .success()
                    );
                }
                if config == "broken" {
                    std::fs::write(home.path().join(".claude.json"), "{ not json").unwrap();
                }
                let _ = std::fs::remove_file(skill(home.path()));
                if skill_state != "absent" {
                    std::fs::create_dir_all(skill(home.path()).parent().unwrap()).unwrap();
                    let bytes = if skill_state == "identical" {
                        embedded()
                    } else {
                        MINE.to_vec()
                    };
                    std::fs::write(skill(home.path()), bytes).unwrap();
                }
                let args: &[&str] = if force {
                    &["--client", "claude-code", "--force"]
                } else {
                    &["--client", "claude-code"]
                };
                let out = nab(home.path(), args);
                let not_replaced = skill_state == "differs" && !force;
                let want_failure = config == "broken" || not_replaced;
                assert_eq!(
                    !out.status.success(),
                    want_failure,
                    "{case}: {}",
                    text(&out)
                );
                let after = std::fs::read(skill(home.path())).unwrap();
                let want = if not_replaced {
                    MINE.to_vec()
                } else {
                    embedded()
                };
                assert_eq!(after, want, "{case}: the skill file");
                let said = text(&out);
                assert!(
                    said.contains("skill"),
                    "{case}: the skill reports itself: {said}"
                );
                if not_replaced {
                    assert!(
                        said.contains("--force"),
                        "{case}: names the way forward: {said}"
                    );
                }
                if config == "broken" && not_replaced {
                    assert!(said.contains("parse"), "{case}: the config error: {said}");
                    assert!(
                        said.contains("was not replaced"),
                        "{case}: the skill error is not dropped: {said}"
                    );
                }
                if config == "present" && !force {
                    assert!(said.contains("already installed"), "{case}: {said}");
                }
            }
        }
    }
}

#[cfg(unix)]
#[test]
fn force_does_not_override_a_symlink_refusal() {
    use std::os::unix::fs::symlink;
    for force in [false, true] {
        let home = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join(".claude/skills")).unwrap();
        let link = home.path().join(".claude/skills/nab");
        symlink(elsewhere.path(), &link).unwrap();
        let args: &[&str] = if force {
            &["--client", "claude-code", "--force"]
        } else {
            &["--client", "claude-code"]
        };
        let out = nab(home.path(), args);
        assert!(
            !out.status.success(),
            "force={force}: a symlinked folder is refused"
        );
        assert!(
            text(&out).contains(&link.display().to_string()),
            "{}",
            text(&out)
        );
        assert!(
            std::fs::read_dir(elsewhere.path())
                .unwrap()
                .next()
                .is_none(),
            "nothing written through the link"
        );
    }
}
