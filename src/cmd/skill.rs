//! `nab skill install`: write nab's skill to `~/.claude/skills/nab/SKILL.md`.
//!
//! The bytes are the plugin's own `SKILL.md`, embedded at build time, the same
//! file the MCP server serves (`nab-mcp`, Skills extension), so the installed
//! copy is the served copy. Needed where a client does not load served skills
//! (headless runs and sessions behind a custom `ANTHROPIC_BASE_URL`).
//!
//! RED stub (MIK-11110): installs nothing.

use std::path::{Path, PathBuf};

use anyhow::{Result, bail};

/// The skill file, embedded at build time.
const SKILL_MD: &[u8] = include_bytes!("../../plugin/skills/nab/SKILL.md");

/// What an install did.
#[allow(dead_code)] // RED stub: the variants are built by the fix
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Installed {
    /// The file did not exist and was written.
    Written { path: PathBuf },
    /// The file already held these bytes; nothing was touched.
    Unchanged { path: PathBuf },
    /// A different file was moved aside, then the skill was written.
    Replaced { path: PathBuf, moved_to: PathBuf },
}

impl Installed {
    /// The one line `nab skill install` prints.
    pub(crate) fn line(&self) -> String {
        String::new()
    }
}

/// Install `bytes` as `<skills_dir>/nab/SKILL.md`.
pub(crate) fn install_into(skills_dir: &Path, bytes: &[u8]) -> Result<Installed> {
    let _ = (skills_dir, bytes);
    bail!("not implemented")
}

/// `nab skill install`: the target is always `~/.claude/skills/nab`.
pub fn cmd_skill_install() -> Result<()> {
    let home = dirs::home_dir().ok_or_else(|| anyhow::anyhow!("cannot resolve home directory"))?;
    let done = install_into(&home.join(".claude").join("skills"), SKILL_MD)?;
    println!("{}", done.line());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};
    use std::fmt::Write as _;

    const OLD: &[u8] = b"---\nname: nab\n---\nan older or locally edited skill\n";
    const NEW: &[u8] = b"---\nname: nab\n---\nthe skill this build ships\n";

    fn hex8(bytes: &[u8]) -> String {
        let mut text = String::new();
        for byte in Sha256::digest(bytes).iter().take(4) {
            let _ = write!(text, "{byte:02x}");
        }
        text
    }

    fn target(dir: &Path) -> PathBuf {
        dir.join("nab").join("SKILL.md")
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

    #[test]
    fn a_fresh_install_writes_the_skill_and_leaves_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let done = install_into(dir.path(), NEW).expect("installs");
        assert_eq!(
            done,
            Installed::Written {
                path: target(dir.path())
            }
        );
        assert_eq!(std::fs::read(target(dir.path())).unwrap(), NEW);
        assert_eq!(
            names(&dir.path().join("nab")),
            ["SKILL.md"],
            "no temp file stays"
        );
    }

    #[test]
    fn identical_bytes_do_nothing() {
        let dir = tempfile::tempdir().unwrap();
        install_into(dir.path(), NEW).unwrap();
        let done = install_into(dir.path(), NEW).expect("a second install");
        assert_eq!(
            done,
            Installed::Unchanged {
                path: target(dir.path())
            }
        );
        assert_eq!(names(&dir.path().join("nab")), ["SKILL.md"]);
    }

    #[test]
    fn a_different_file_is_moved_aside_by_its_own_hash_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("nab")).unwrap();
        std::fs::write(target(dir.path()), OLD).unwrap();
        let aside = dir
            .path()
            .join("nab")
            .join(format!("SKILL.md.replaced-{}", hex8(OLD)));
        let done = install_into(dir.path(), NEW).expect("installs");
        assert_eq!(
            done,
            Installed::Replaced {
                path: target(dir.path()),
                moved_to: aside.clone()
            }
        );
        assert!(
            done.line().contains(&aside.display().to_string()),
            "{}",
            done.line()
        );
        assert_eq!(
            std::fs::read(&aside).unwrap(),
            OLD,
            "the old bytes are kept"
        );
        assert_eq!(std::fs::read(target(dir.path())).unwrap(), NEW);
    }

    #[test]
    fn the_same_old_content_gives_the_same_name_so_repeats_do_not_pile_up() {
        let dir = tempfile::tempdir().unwrap();
        for _ in 0..2 {
            std::fs::create_dir_all(dir.path().join("nab")).unwrap();
            std::fs::write(target(dir.path()), OLD).unwrap();
            install_into(dir.path(), NEW).expect("installs");
        }
        let kept = names(&dir.path().join("nab"));
        assert_eq!(kept.len(), 2, "SKILL.md and one aside, got {kept:?}");
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_file_or_folder_is_refused_by_name_and_left_alone() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let real = elsewhere.path().join("real.md");
        std::fs::write(&real, OLD).unwrap();
        std::fs::create_dir_all(dir.path().join("nab")).unwrap();
        symlink(&real, target(dir.path())).unwrap();
        let error = install_into(dir.path(), NEW).expect_err("a symlinked file");
        assert!(
            error
                .to_string()
                .contains(&target(dir.path()).display().to_string()),
            "{error}"
        );
        assert_eq!(
            std::fs::read(&real).unwrap(),
            OLD,
            "the link's target is untouched"
        );

        let other = tempfile::tempdir().unwrap();
        let folder = tempfile::tempdir().unwrap();
        symlink(folder.path(), other.path().join("nab")).unwrap();
        let error = install_into(other.path(), NEW).expect_err("a symlinked folder");
        assert!(
            error
                .to_string()
                .contains(&other.path().join("nab").display().to_string()),
            "{error}"
        );
        assert!(
            names(folder.path()).is_empty(),
            "nothing written through the link"
        );
    }
}
