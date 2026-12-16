//! Offline tests for the installer rule: it replaces only a file it wrote itself.

use super::*;
use sha2::{Digest, Sha256};
use std::fmt::Write as _;

const OLD: &[u8] = b"---\nname: nab\n---\nan older skill this tool wrote\n";
const NEW: &[u8] = b"---\nname: nab\n---\nthe skill this build ships\n";

fn hex(bytes: &[u8]) -> String {
    let mut text = String::new();
    for byte in Sha256::digest(bytes) {
        let _ = write!(text, "{byte:02x}");
    }
    text
}

fn folder(home: &Path) -> PathBuf {
    home.join(".claude").join("skills").join("nab")
}

fn skill(home: &Path) -> PathBuf {
    folder(home).join("SKILL.md")
}

fn marker(home: &Path) -> PathBuf {
    folder(home).join(MARKER)
}

fn names(folder: &Path) -> Vec<String> {
    let mut found: Vec<String> = std::fs::read_dir(folder)
        .expect("folder")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    found.sort();
    found
}

fn marker_text(home: &Path) -> String {
    std::fs::read_to_string(marker(home))
        .unwrap()
        .trim()
        .to_string()
}

#[test]
fn an_absent_skill_is_written_with_its_marker_and_nothing_else() {
    let home = tempfile::tempdir().unwrap();
    let done = install_into(home.path(), NEW).expect("installs");
    assert_eq!(
        done,
        Outcome::Written {
            path: skill(home.path())
        }
    );
    assert_eq!(std::fs::read(skill(home.path())).unwrap(), NEW);
    assert_eq!(marker_text(home.path()), hex(NEW));
    assert_eq!(
        names(&folder(home.path())),
        [MARKER, "SKILL.md"],
        "no temp or backup file"
    );
}

#[test]
fn an_own_unmodified_copy_is_replaced_and_the_marker_follows() {
    let home = tempfile::tempdir().unwrap();
    install_into(home.path(), OLD).unwrap();
    let done = install_into(home.path(), NEW).expect("replaces our own file");
    assert_eq!(
        done,
        Outcome::Replaced {
            path: skill(home.path())
        }
    );
    assert_eq!(std::fs::read(skill(home.path())).unwrap(), NEW);
    assert_eq!(marker_text(home.path()), hex(NEW));
    assert_eq!(names(&folder(home.path())), [MARKER, "SKILL.md"]);
}

#[test]
fn identical_bytes_write_nothing_and_a_missing_or_stale_marker_is_set_right() {
    let home = tempfile::tempdir().unwrap();
    install_into(home.path(), NEW).unwrap();
    assert_eq!(
        install_into(home.path(), NEW).unwrap(),
        Outcome::Unchanged {
            path: skill(home.path())
        }
    );
    for marker_before in [None, Some("0".repeat(64))] {
        match &marker_before {
            None => std::fs::remove_file(marker(home.path())).unwrap(),
            Some(stale) => std::fs::write(marker(home.path()), stale).unwrap(),
        }
        let done = install_into(home.path(), NEW).unwrap();
        assert_eq!(
            done,
            Outcome::Unchanged {
                path: skill(home.path())
            }
        );
        assert_eq!(marker_text(home.path()), hex(NEW), "{marker_before:?}");
    }
}

#[test]
fn an_edited_file_is_refused_and_left_byte_for_byte() {
    let home = tempfile::tempdir().unwrap();
    install_into(home.path(), OLD).unwrap();
    let edited = b"---\nname: nab\n---\nmy own edits\n";
    std::fs::write(skill(home.path()), edited).unwrap();
    let before = marker_text(home.path());
    let done = install_into(home.path(), NEW).expect("a refusal is not an error");
    assert_eq!(
        done,
        Outcome::Refused {
            path: skill(home.path()),
            why: Refusal::Edited
        }
    );
    assert!(done.is_refusal());
    assert_eq!(std::fs::read(skill(home.path())).unwrap(), edited);
    assert_eq!(
        marker_text(home.path()),
        before,
        "the marker is not touched either"
    );
    assert_eq!(names(&folder(home.path())), [MARKER, "SKILL.md"]);
}

#[test]
fn a_file_with_no_marker_was_not_written_by_this_tool_and_is_left_alone() {
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(folder(home.path())).unwrap();
    std::fs::write(skill(home.path()), OLD).unwrap();
    let done = install_into(home.path(), NEW).expect("a refusal is not an error");
    assert_eq!(
        done,
        Outcome::Refused {
            path: skill(home.path()),
            why: Refusal::NoMarker
        }
    );
    assert_eq!(std::fs::read(skill(home.path())).unwrap(), OLD);
    assert_eq!(
        names(&folder(home.path())),
        ["SKILL.md"],
        "no marker is invented"
    );
}

#[test]
fn a_refusal_names_the_path_the_reason_and_the_one_manual_step() {
    let path = PathBuf::from("/h/.claude/skills/nab/SKILL.md");
    for why in [Refusal::Edited, Refusal::NoMarker] {
        let line = Outcome::Refused {
            path: path.clone(),
            why,
        }
        .line();
        assert!(line.contains("not installed"), "{line}");
        assert!(line.contains(&path.display().to_string()), "{line}");
        assert!(line.contains("move"), "the manual step: {line}");
    }
    let edited = Outcome::Refused {
        path: path.clone(),
        why: Refusal::Edited,
    }
    .line();
    let unknown = Outcome::Refused {
        path,
        why: Refusal::NoMarker,
    }
    .line();
    assert_ne!(edited, unknown, "the two reasons read differently");
}

#[test]
fn the_dry_run_lines_are_in_the_conditional() {
    let path = PathBuf::from("/h/.claude/skills/nab/SKILL.md");
    let fresh = Outcome::Written { path: path.clone() }.would_line();
    assert!(fresh.contains("Would install the nab skill"), "{fresh}");
    let replaced = Outcome::Replaced { path: path.clone() }.would_line();
    assert!(replaced.contains("Would"), "{replaced}");
    let same = Outcome::Unchanged { path: path.clone() }.would_line();
    assert!(same.contains("already installed"), "{same}");
    let refused = Outcome::Refused {
        path,
        why: Refusal::Edited,
    }
    .would_line();
    assert!(refused.contains("not installed"), "{refused}");
}

/// Every component from home down, the file and the marker included, is checked
/// without following links; any link is a refusal that names its path.
#[cfg(unix)]
#[test]
fn a_symlink_at_any_component_is_an_error_naming_the_path() {
    use std::os::unix::fs::symlink;
    for part in [
        ".claude",
        ".claude/skills",
        ".claude/skills/nab",
        ".claude/skills/nab/SKILL.md",
        ".claude/skills/nab/.nab-skill.sha256",
    ] {
        let home = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let link = home.path().join(part);
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        let real = elsewhere.path().join("target");
        std::fs::write(&real, b"untouched").unwrap();
        if part.ends_with("nab") || part.ends_with("skills") || part.ends_with(".claude") {
            symlink(elsewhere.path(), &link).unwrap();
        } else {
            symlink(&real, &link).unwrap();
        }
        let error = install_into(home.path(), NEW).expect_err(part);
        assert!(
            error.to_string().contains(&link.display().to_string()),
            "{part}: {error}"
        );
        assert_eq!(std::fs::read(&real).unwrap(), b"untouched", "{part}");
        let planned = plan_into(home.path(), NEW).expect_err(part);
        assert!(
            planned.to_string().contains(&link.display().to_string()),
            "{part}: {planned}"
        );
    }
}

#[test]
fn a_marker_that_is_not_a_regular_file_is_an_error_naming_it() {
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(marker(home.path())).unwrap();
    let error = install_into(home.path(), NEW).expect_err("a folder as marker");
    assert!(
        error
            .to_string()
            .contains(&marker(home.path()).display().to_string()),
        "{error}"
    );
}

#[test]
fn a_plan_reports_what_an_install_would_do_and_writes_nothing() {
    let home = tempfile::tempdir().unwrap();
    assert_eq!(
        plan_into(home.path(), NEW).unwrap(),
        Outcome::Written {
            path: skill(home.path())
        }
    );
    assert!(
        !home.path().join(".claude").exists(),
        "a plan makes nothing"
    );
    install_into(home.path(), OLD).unwrap();
    assert_eq!(
        plan_into(home.path(), NEW).unwrap(),
        Outcome::Replaced {
            path: skill(home.path())
        }
    );
    assert_eq!(std::fs::read(skill(home.path())).unwrap(), OLD);
    assert_eq!(marker_text(home.path()), hex(OLD));
    std::fs::write(skill(home.path()), b"edited").unwrap();
    assert_eq!(
        plan_into(home.path(), NEW).unwrap(),
        Outcome::Refused {
            path: skill(home.path()),
            why: Refusal::Edited
        }
    );
}

#[test]
fn a_failed_write_leaves_the_old_file_and_a_failed_marker_heals_on_the_next_run() {
    for stop in [Step::WriteTemp, Step::RenameOver] {
        let home = tempfile::tempdir().unwrap();
        install_into(home.path(), OLD).unwrap();
        let result = install_steps(home.path(), NEW, &mut |step| {
            if step == stop {
                anyhow::bail!("injected failure before {step:?}");
            }
            Ok(())
        });
        assert!(result.is_err(), "{stop:?}");
        assert_eq!(std::fs::read(skill(home.path())).unwrap(), OLD, "{stop:?}");
        assert_eq!(marker_text(home.path()), hex(OLD), "{stop:?}");
        assert_eq!(
            names(&folder(home.path())),
            [MARKER, "SKILL.md"],
            "{stop:?}: no stray temp file"
        );
    }
    let home = tempfile::tempdir().unwrap();
    install_into(home.path(), OLD).unwrap();
    let result = install_steps(home.path(), NEW, &mut |step| {
        if step == Step::WriteMarker {
            anyhow::bail!("injected failure before the marker");
        }
        Ok(())
    });
    assert!(result.is_err());
    assert_eq!(
        std::fs::read(skill(home.path())).unwrap(),
        NEW,
        "the file was replaced"
    );
    let healed = install_into(home.path(), NEW).unwrap();
    assert_eq!(
        healed,
        Outcome::Unchanged {
            path: skill(home.path())
        }
    );
    assert_eq!(
        marker_text(home.path()),
        hex(NEW),
        "the stale marker is set right"
    );
}
