// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Offline tests for the installer rule: an existing skill file is never replaced
//! unless the user passes `--force`.

use super::*;

const OLD: &[u8] = b"---\nname: nab\n---\nan older or edited skill\n";
const NEW: &[u8] = b"---\nname: nab\n---\nthe skill this build ships\n";

fn folder(home: &Path) -> PathBuf {
    home.join(".claude").join("skills").join("nab")
}

fn skill(home: &Path) -> PathBuf {
    folder(home).join("SKILL.md")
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

fn put(home: &Path, bytes: &[u8]) {
    std::fs::create_dir_all(folder(home)).unwrap();
    std::fs::write(skill(home), bytes).unwrap();
}

#[test]
fn an_absent_skill_is_written_and_nothing_else_is_left() {
    for force in [false, true] {
        let home = tempfile::tempdir().unwrap();
        let done = install_into(home.path(), NEW, force).expect("installs");
        assert_eq!(
            done,
            Outcome::Written {
                path: skill(home.path())
            }
        );
        assert_eq!(std::fs::read(skill(home.path())).unwrap(), NEW);
        assert_eq!(
            names(&folder(home.path())),
            ["SKILL.md"],
            "no temp, marker or backup"
        );
        assert!(!done.is_failure());
    }
}

#[test]
fn identical_bytes_are_up_to_date_with_or_without_force() {
    for force in [false, true] {
        let home = tempfile::tempdir().unwrap();
        put(home.path(), NEW);
        let done = install_into(home.path(), NEW, force).unwrap();
        assert_eq!(
            done,
            Outcome::UpToDate {
                path: skill(home.path())
            }
        );
        assert!(!done.is_failure());
        assert_eq!(names(&folder(home.path())), ["SKILL.md"]);
    }
}

#[test]
fn a_differing_file_is_left_alone_without_force_and_the_step_fails() {
    let home = tempfile::tempdir().unwrap();
    put(home.path(), OLD);
    let done = install_into(home.path(), NEW, false).expect("a report, not an error");
    assert_eq!(
        done,
        Outcome::Differs {
            path: skill(home.path())
        }
    );
    assert!(done.is_failure(), "a script can tell a partial install");
    assert_eq!(
        std::fs::read(skill(home.path())).unwrap(),
        OLD,
        "byte for byte"
    );
    assert_eq!(
        names(&folder(home.path())),
        ["SKILL.md"],
        "no backup, no marker"
    );
}

#[test]
fn a_differing_file_is_replaced_with_force() {
    let home = tempfile::tempdir().unwrap();
    put(home.path(), OLD);
    let done = install_into(home.path(), NEW, true).expect("replaces");
    assert_eq!(
        done,
        Outcome::Replaced {
            path: skill(home.path())
        }
    );
    assert!(!done.is_failure());
    assert_eq!(std::fs::read(skill(home.path())).unwrap(), NEW);
    assert_eq!(
        names(&folder(home.path())),
        ["SKILL.md"],
        "nothing kept aside"
    );
}

#[test]
fn the_lines_name_the_path_and_the_two_ways_forward() {
    let path = PathBuf::from("/h/.claude/skills/nab/SKILL.md");
    let differs = Outcome::Differs { path: path.clone() }.line();
    assert!(differs.contains(&path.display().to_string()), "{differs}");
    assert!(differs.contains("--force"), "{differs}");
    assert!(differs.contains("move"), "{differs}");
    assert!(
        differs.contains("not replaced") || differs.contains("differs"),
        "{differs}"
    );
    assert!(
        Outcome::Written { path: path.clone() }
            .line()
            .contains("nstalled")
    );
    assert!(
        Outcome::UpToDate { path: path.clone() }
            .line()
            .contains("up to date")
    );
    assert!(
        Outcome::Replaced { path: path.clone() }
            .line()
            .contains("eplaced")
    );
    let would = [
        (Outcome::Written { path: path.clone() }, "Would install"),
        (Outcome::UpToDate { path: path.clone() }, "up to date"),
        (Outcome::Differs { path: path.clone() }, "--force"),
        (Outcome::Replaced { path }, "Would replace"),
    ];
    for (outcome, word) in would {
        let line = outcome.would_line();
        assert!(line.contains(word), "{outcome:?}: {line}");
    }
}

/// Every component from home down, the file included, is checked without
/// following links; any link is an error naming its path, force or not.
#[cfg(unix)]
#[test]
fn a_symlink_at_any_component_is_an_error_naming_the_path() {
    use std::os::unix::fs::symlink;
    for force in [false, true] {
        for part in [
            ".claude",
            ".claude/skills",
            ".claude/skills/nab",
            ".claude/skills/nab/SKILL.md",
        ] {
            let home = tempfile::tempdir().unwrap();
            let elsewhere = tempfile::tempdir().unwrap();
            let real = elsewhere.path().join("target");
            std::fs::write(&real, b"untouched").unwrap();
            let link = home.path().join(part);
            std::fs::create_dir_all(link.parent().unwrap()).unwrap();
            if part.ends_with("SKILL.md") {
                symlink(&real, &link).unwrap();
            } else {
                symlink(elsewhere.path(), &link).unwrap();
            }
            let error = install_into(home.path(), NEW, force).expect_err(part);
            assert!(
                error.to_string().contains(&link.display().to_string()),
                "{part}: {error}"
            );
            assert_eq!(
                std::fs::read(&real).unwrap(),
                b"untouched",
                "{part} force={force}"
            );
            let planned = plan_into(home.path(), NEW, force).expect_err(part);
            assert!(
                planned.to_string().contains(&link.display().to_string()),
                "{part}: {planned}"
            );
        }
    }
}

#[test]
fn a_skill_path_that_is_not_a_regular_file_is_an_error_naming_it() {
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(skill(home.path())).unwrap();
    let error = install_into(home.path(), NEW, true).expect_err("a folder as the skill file");
    assert!(
        error
            .to_string()
            .contains(&skill(home.path()).display().to_string()),
        "{error}"
    );
}

#[test]
fn a_plan_reports_each_case_and_writes_nothing() {
    let home = tempfile::tempdir().unwrap();
    assert_eq!(
        plan_into(home.path(), NEW, false).unwrap(),
        Outcome::Written {
            path: skill(home.path())
        }
    );
    assert!(
        !home.path().join(".claude").exists(),
        "a plan makes nothing"
    );
    put(home.path(), NEW);
    assert_eq!(
        plan_into(home.path(), NEW, false).unwrap(),
        Outcome::UpToDate {
            path: skill(home.path())
        }
    );
    put(home.path(), OLD);
    assert_eq!(
        plan_into(home.path(), NEW, false).unwrap(),
        Outcome::Differs {
            path: skill(home.path())
        }
    );
    assert_eq!(
        plan_into(home.path(), NEW, true).unwrap(),
        Outcome::Replaced {
            path: skill(home.path())
        }
    );
    assert_eq!(
        std::fs::read(skill(home.path())).unwrap(),
        OLD,
        "still the old bytes"
    );
}

#[test]
fn a_failed_write_leaves_the_old_file_in_place() {
    for stop in [Step::WriteTemp, Step::RenameOver] {
        let home = tempfile::tempdir().unwrap();
        put(home.path(), OLD);
        let mut seen = Vec::new();
        let result = install_steps(home.path(), NEW, true, &mut |step| {
            seen.push(step);
            if step == stop {
                anyhow::bail!("injected failure before {step:?}");
            }
            Ok(())
        });
        assert!(result.is_err(), "{stop:?}");
        assert_eq!(std::fs::read(skill(home.path())).unwrap(), OLD, "{stop:?}");
        assert_eq!(
            names(&folder(home.path())),
            ["SKILL.md"],
            "{stop:?}: no stray temp file"
        );
        let want: &[Step] = if stop == Step::WriteTemp {
            &[Step::WriteTemp]
        } else {
            &[Step::WriteTemp, Step::RenameOver]
        };
        assert_eq!(seen, want, "the order is write the temp file, then rename");
    }
}

/// A FIFO (or any other special file) at the skill path is refused by path;
/// opening it would block, so the install runs on a thread with a deadline.
#[cfg(unix)]
#[test]
fn a_special_file_at_the_skill_path_is_refused_not_opened() {
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(folder(home.path())).unwrap();
    let made = std::process::Command::new("mkfifo")
        .arg(skill(home.path()))
        .status()
        .expect("run mkfifo");
    assert!(made.success(), "mkfifo");
    let path = home.path().to_path_buf();
    let (done, answer) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = done.send(install_into(&path, NEW, true).map_err(|e| e.to_string()));
    });
    let result = answer
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("the install returned instead of blocking on the FIFO");
    let error = result.expect_err("a FIFO is not a regular file");
    assert!(
        error.contains(&skill(home.path()).display().to_string()),
        "{error}"
    );
}
