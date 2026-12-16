//! `nab mcp install --client claude-code` also writes nab's skill to
//! `~/.claude/skills/nab/SKILL.md` (MIK-11110). Each case runs the built `nab`
//! against a throwaway home directory, so nothing touches the real one.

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

#[test]
fn claude_code_gets_the_config_entry_and_the_skill() {
    let home = tempfile::tempdir().unwrap();
    let out = nab(home.path(), &["--client", "claude-code"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(home.path().join(".claude.json").is_file(), "the MCP entry");
    assert_eq!(std::fs::read(skill(home.path())).unwrap(), embedded());
    let said = text(&out);
    assert!(
        said.contains("skill"),
        "the skill is reported on its own line: {said}"
    );
    assert!(
        said.contains(&skill(home.path()).display().to_string()),
        "{said}"
    );
}

#[test]
fn the_skill_is_independent_of_an_entry_that_is_already_there() {
    let home = tempfile::tempdir().unwrap();
    assert!(
        nab(home.path(), &["--client", "claude-code"])
            .status
            .success()
    );
    std::fs::remove_file(skill(home.path())).unwrap();
    let again = nab(home.path(), &["--client", "claude-code"]);
    assert!(again.status.success(), "{}", text(&again));
    assert!(
        text(&again).contains("already installed"),
        "the entry was there"
    );
    assert_eq!(
        std::fs::read(skill(home.path())).unwrap(),
        embedded(),
        "the skill is written even though the entry is not"
    );
}

#[test]
fn a_dry_run_prints_both_plans_and_writes_nothing() {
    let home = tempfile::tempdir().unwrap();
    let out = nab(home.path(), &["--client", "claude-code", "--dry-run"]);
    assert!(out.status.success(), "{}", text(&out));
    let said = text(&out);
    assert!(said.contains("Would write to"), "the config plan: {said}");
    assert!(
        said.contains("Would install the nab skill"),
        "the skill plan: {said}"
    );
    assert!(
        !home.path().join(".claude.json").exists(),
        "no config written"
    );
    assert!(
        !home.path().join(".claude").exists(),
        "no skill folder made"
    );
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

#[test]
fn an_edited_skill_is_reported_not_installed_and_the_exit_status_says_so() {
    let home = tempfile::tempdir().unwrap();
    assert!(
        nab(home.path(), &["--client", "claude-code"])
            .status
            .success()
    );
    std::fs::write(skill(home.path()), b"my own skill").unwrap();
    let again = nab(home.path(), &["--client", "claude-code"]);
    assert!(!again.status.success(), "the skill was not installed");
    let said = text(&again);
    assert!(said.contains("not installed"), "{said}");
    assert!(
        said.contains(&skill(home.path()).display().to_string()),
        "{said}"
    );
    assert!(
        said.contains("already installed"),
        "the config part reports itself: {said}"
    );
    assert_eq!(std::fs::read(skill(home.path())).unwrap(), b"my own skill");
}

#[test]
fn a_file_not_written_by_nab_is_left_alone() {
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(skill(home.path()).parent().unwrap()).unwrap();
    std::fs::write(skill(home.path()), b"somebody else's skill").unwrap();
    let out = nab(home.path(), &["--client", "claude-code"]);
    assert!(!out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("not installed"), "{}", text(&out));
    assert_eq!(
        std::fs::read(skill(home.path())).unwrap(),
        b"somebody else's skill"
    );
    assert!(
        std::fs::read_dir(skill(home.path()).parent().unwrap())
            .unwrap()
            .count()
            == 1,
        "no marker, no backup"
    );
}

#[cfg(unix)]
#[test]
fn force_does_not_bypass_the_skill_refusals() {
    use std::os::unix::fs::symlink;
    let home = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join(".claude/skills")).unwrap();
    let link = home.path().join(".claude/skills/nab");
    symlink(elsewhere.path(), &link).unwrap();
    let out = nab(home.path(), &["--client", "claude-code", "--force"]);
    assert!(!out.status.success(), "a symlinked skill folder is refused");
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
