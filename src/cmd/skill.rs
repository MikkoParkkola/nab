//! `nab skill install`: write nab's skill to `~/.claude/skills/nab/SKILL.md`.
//!
//! The bytes are the plugin's own `SKILL.md`, embedded at build time, the same
//! file the MCP server serves (`nab-mcp`, Skills extension), so the installed
//! copy is the served copy. Needed where a client does not load served skills
//! (headless runs and sessions behind a custom `ANTHROPIC_BASE_URL`).

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};

/// The skill file, embedded at build time.
const SKILL_MD: &[u8] = include_bytes!("../../plugin/skills/nab/SKILL.md");

/// What an install did.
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
        match self {
            Self::Written { path } => format!("Installed the nab skill: {}", path.display()),
            Self::Unchanged { path } => {
                format!("The nab skill is already installed: {}", path.display())
            }
            Self::Replaced { path, moved_to } => format!(
                "Installed the nab skill: {} (your different SKILL.md was moved to {})",
                path.display(),
                moved_to.display()
            ),
        }
    }
}

/// Refuse a symlink (checked without following it) or anything that is not the
/// expected kind; `Ok(false)` when the path does not exist.
fn exists_plainly(path: &Path, want_dir: bool) -> Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            bail!(
                "{} is a symlink; refusing to write through it",
                path.display()
            )
        }
        Ok(meta) if meta.is_dir() != want_dir => bail!(
            "{} is not a {}",
            path.display(),
            if want_dir { "folder" } else { "regular file" }
        ),
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).with_context(|| format!("cannot inspect {}", path.display())),
    }
}

/// First 8 hex characters of the SHA-256 of `bytes`.
fn short_hash(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut text = String::new();
    for byte in Sha256::digest(bytes).iter().take(4) {
        let _ = write!(text, "{byte:02x}");
    }
    text
}

/// Write `bytes` to `path` through a temporary file in the same folder and a
/// rename, so a reader never sees half a file.
fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write as _;
    let folder = path.parent().context("the skill file has no folder")?;
    let mut temp = tempfile::NamedTempFile::new_in(folder)
        .with_context(|| format!("cannot write in {}", folder.display()))?;
    temp.write_all(bytes)?;
    temp.as_file().sync_all()?;
    temp.persist(path)
        .map_err(|error| error.error)
        .with_context(|| format!("cannot write {}", path.display()))?;
    Ok(())
}

/// Install `bytes` as `<skills_dir>/nab/SKILL.md`.
///
/// Identical bytes change nothing. A different file is moved aside first, to
/// `SKILL.md.replaced-<first 8 hex of its sha256>` in the same folder (the same
/// content gives the same name, so repeats do not pile up), then the skill is
/// written. A symlinked file or folder is refused.
pub(crate) fn install_into(home: &Path, bytes: &[u8]) -> Result<Installed> {
    install_steps(home, bytes, &mut |_| Ok(()))
}

/// The steps of an install in order, so a test can fail between them.
#[allow(dead_code)] // RED stub: the fix reports each step to the hook
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    /// The new bytes written to a temporary file and synced.
    WriteTemp,
    /// The old file copied aside while the original is still in place.
    PreserveOld,
    /// The temporary file renamed over the original.
    RenameOver,
}

/// RED stub (MIK-11110): the old order (move aside, then write), a skills folder
/// below `home` checked only at `nab` and `SKILL.md`, and the hook ignored.
pub(crate) fn install_steps(
    home: &Path,
    bytes: &[u8],
    hook: &mut dyn FnMut(Step) -> Result<()>,
) -> Result<Installed> {
    let _ = hook;
    let skills_dir = home.join(".claude").join("skills");
    let folder = skills_dir.join("nab");
    let path = folder.join("SKILL.md");
    if !exists_plainly(&folder, true)? {
        std::fs::create_dir_all(&folder)
            .with_context(|| format!("cannot create {}", folder.display()))?;
    }
    if !exists_plainly(&path, false)? {
        write_atomic(&path, bytes)?;
        return Ok(Installed::Written { path });
    }
    let current =
        std::fs::read(&path).with_context(|| format!("cannot read {}", path.display()))?;
    if current == bytes {
        return Ok(Installed::Unchanged { path });
    }
    let moved_to = folder.join(format!("SKILL.md.replaced-{}", short_hash(&current)));
    if exists_plainly(&moved_to, false)? {
        std::fs::remove_file(&moved_to)
            .with_context(|| format!("cannot replace {}", moved_to.display()))?;
    }
    std::fs::rename(&path, &moved_to)
        .with_context(|| format!("cannot move {} aside", path.display()))?;
    write_atomic(&path, bytes)?;
    Ok(Installed::Replaced { path, moved_to })
}

/// `nab skill install`: the target is always `~/.claude/skills/nab`.
pub fn cmd_skill_install() -> Result<()> {
    let home = dirs::home_dir().ok_or_else(|| anyhow::anyhow!("cannot resolve home directory"))?;
    let done = install_into(&home, SKILL_MD)?;
    super::output::write_stdout_line(&done.line())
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

    /// `home` is a throwaway home directory; the skill lives below it.
    fn folder(home: &Path) -> PathBuf {
        home.join(".claude").join("skills").join("nab")
    }

    fn target(home: &Path) -> PathBuf {
        folder(home).join("SKILL.md")
    }

    fn aside_of(home: &Path, old: &[u8]) -> PathBuf {
        folder(home).join(format!("SKILL.md.replaced-{}", hex8(old)))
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
            names(&folder(dir.path())),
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
        assert_eq!(names(&folder(dir.path())), ["SKILL.md"]);
    }

    #[test]
    fn a_different_file_is_moved_aside_by_its_own_hash_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(folder(dir.path())).unwrap();
        std::fs::write(target(dir.path()), OLD).unwrap();
        let aside = aside_of(dir.path(), OLD);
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
            std::fs::create_dir_all(folder(dir.path())).unwrap();
            std::fs::write(target(dir.path()), OLD).unwrap();
            install_into(dir.path(), NEW).expect("installs");
        }
        let kept = names(&folder(dir.path()));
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
        std::fs::create_dir_all(folder(dir.path())).unwrap();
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
    }

    /// Every component below home is checked without following links.
    #[cfg(unix)]
    #[test]
    fn a_symlink_at_any_component_is_refused_by_path() {
        use std::os::unix::fs::symlink;
        for depth in [".claude", ".claude/skills", ".claude/skills/nab"] {
            let home = tempfile::tempdir().unwrap();
            let elsewhere = tempfile::tempdir().unwrap();
            let link = home.path().join(depth);
            std::fs::create_dir_all(link.parent().unwrap()).unwrap();
            symlink(elsewhere.path(), &link).unwrap();
            let error = install_into(home.path(), NEW).expect_err(depth);
            assert!(
                error.to_string().contains(&link.display().to_string()),
                "{depth}: {error}"
            );
            assert!(
                names(elsewhere.path()).is_empty(),
                "{depth}: nothing written through the link"
            );
        }
    }

    #[test]
    fn a_taken_aside_name_with_other_bytes_aborts_before_the_active_file_changes() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(folder(home.path())).unwrap();
        std::fs::write(target(home.path()), OLD).unwrap();
        let aside = aside_of(home.path(), OLD);
        std::fs::write(&aside, b"somebody else's file").unwrap();
        let error = install_into(home.path(), NEW).expect_err("the name is taken");
        let text = error.to_string();
        assert!(text.contains(&aside.display().to_string()), "{text}");
        assert!(
            text.contains(&target(home.path()).display().to_string()),
            "{text}"
        );
        assert_eq!(
            std::fs::read(target(home.path())).unwrap(),
            OLD,
            "active file kept"
        );
        assert_eq!(
            std::fs::read(&aside).unwrap(),
            b"somebody else's file",
            "not clobbered"
        );
    }

    #[test]
    fn a_failure_between_the_steps_leaves_the_working_skill_in_place() {
        for stop in [Step::WriteTemp, Step::PreserveOld, Step::RenameOver] {
            let home = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(folder(home.path())).unwrap();
            std::fs::write(target(home.path()), OLD).unwrap();
            let mut seen = Vec::new();
            let result = install_steps(home.path(), NEW, &mut |step| {
                seen.push(step);
                if step == stop {
                    anyhow::bail!("injected failure before {step:?}");
                }
                Ok(())
            });
            assert!(result.is_err(), "{stop:?}");
            assert_eq!(
                std::fs::read(target(home.path())).unwrap(),
                OLD,
                "{stop:?}: the working file is where it was"
            );
            let leftovers: Vec<String> = names(&folder(home.path()))
                .into_iter()
                .filter(|name| name != "SKILL.md" && !name.starts_with("SKILL.md.replaced-"))
                .collect();
            assert!(leftovers.is_empty(), "{stop:?}: stray files {leftovers:?}");
            assert_eq!(
                seen,
                [Step::WriteTemp, Step::PreserveOld, Step::RenameOver][..=match stop {
                    Step::WriteTemp => 0,
                    Step::PreserveOld => 1,
                    Step::RenameOver => 2,
                }],
                "the order is write, preserve, rename"
            );
        }
    }
}
