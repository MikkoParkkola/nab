//! The skill step of `nab mcp install --client claude-code`: write nab's skill
//! to `~/.claude/skills/nab/SKILL.md`.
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
    /// The line a dry run prints: the same facts, in the conditional.
    pub(crate) fn would_line(&self) -> String {
        match self {
            Self::Written { path } => format!("Would install the nab skill: {}", path.display()),
            Self::Unchanged { path } => format!(
                "The nab skill is already installed: {} (would not change)",
                path.display()
            ),
            Self::Replaced { path, moved_to } => format!(
                "Would install the nab skill: {} (your different SKILL.md would be kept as {})",
                path.display(),
                moved_to.display()
            ),
        }
    }

    /// The line the skill step prints.
    pub(crate) fn line(&self) -> String {
        match self {
            Self::Written { path } => format!("Installed the nab skill: {}", path.display()),
            Self::Unchanged { path } => {
                format!("The nab skill is already installed: {}", path.display())
            }
            Self::Replaced { path, moved_to } => format!(
                "Installed the nab skill: {} (your different SKILL.md is kept as {})",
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

/// Write `bytes` to a temporary file in `folder` and sync it, not yet in place.
/// Dropped, it deletes itself, so a later failure leaves no stray file.
fn synced_temp(folder: &Path, bytes: &[u8]) -> Result<tempfile::NamedTempFile> {
    use std::io::Write as _;
    let mut temp = tempfile::NamedTempFile::new_in(folder)
        .with_context(|| format!("cannot write in {}", folder.display()))?;
    temp.write_all(bytes)?;
    temp.as_file().sync_all()?;
    Ok(temp)
}

/// Rename the temporary file over `path`: the one step that changes the
/// working skill, and an atomic one.
fn rename_over(temp: tempfile::NamedTempFile, path: &Path) -> Result<()> {
    temp.persist(path)
        .map_err(|error| error.error)
        .with_context(|| format!("cannot write {}", path.display()))?;
    Ok(())
}

/// Copy `bytes` to `path` without replacing anything: the name must be free.
fn create_new_synced(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write as _;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .with_context(|| format!("cannot keep a copy at {}", path.display()))?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

/// `~/.claude/skills/nab`, checking each component from the home directory down
/// without following links and creating the missing ones one level at a time.
/// A path swapped between this check and the rename needs a hostile process in
/// the user's own home: out of scope.
fn skill_folder(home: &Path) -> Result<PathBuf> {
    let mut folder = home.to_path_buf();
    for part in [".claude", "skills", "nab"] {
        folder.push(part);
        if !exists_plainly(&folder, true)? {
            std::fs::create_dir(&folder)
                .with_context(|| format!("cannot create {}", folder.display()))?;
        }
    }
    Ok(folder)
}

/// Install `bytes` as `~/.claude/skills/nab/SKILL.md` below `home`.
///
/// Identical bytes change nothing. Otherwise the new bytes go to a temporary
/// file and are synced; a different old file is kept as a copy
/// `SKILL.md.replaced-<first 8 hex of its sha256>` while the original is still
/// in place (a name already taken by other bytes aborts first, naming both
/// paths); only then does the rename replace the original. A failure at any
/// step leaves the working skill where it was. Any link on the path is refused.
pub(crate) fn install_into(home: &Path, bytes: &[u8]) -> Result<Installed> {
    install_steps(home, bytes, &mut |_| Ok(()))
}

/// The steps of an install in order, so a test can fail between them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    /// The new bytes written to a temporary file and synced.
    WriteTemp,
    /// The old file copied aside while the original is still in place.
    PreserveOld,
    /// The temporary file renamed over the original.
    RenameOver,
}

/// [`install_into`] with `hook` told each step just before it runs; an error
/// from the hook stops the install there.
pub(crate) fn install_steps(
    home: &Path,
    bytes: &[u8],
    hook: &mut dyn FnMut(Step) -> Result<()>,
) -> Result<Installed> {
    let folder = skill_folder(home)?;
    let path = folder.join("SKILL.md");
    if !exists_plainly(&path, false)? {
        hook(Step::WriteTemp)?;
        let temp = synced_temp(&folder, bytes)?;
        hook(Step::RenameOver)?;
        rename_over(temp, &path)?;
        return Ok(Installed::Written { path });
    }
    let current =
        std::fs::read(&path).with_context(|| format!("cannot read {}", path.display()))?;
    if current == bytes {
        return Ok(Installed::Unchanged { path });
    }
    let moved_to = folder.join(format!("SKILL.md.replaced-{}", short_hash(&current)));
    let kept = aside_is_free_or_ours(&path, &moved_to, &current)?;
    hook(Step::WriteTemp)?;
    let temp = synced_temp(&folder, bytes)?;
    hook(Step::PreserveOld)?;
    if !kept {
        create_new_synced(&moved_to, &current)?;
    }
    hook(Step::RenameOver)?;
    rename_over(temp, &path)?;
    Ok(Installed::Replaced { path, moved_to })
}

/// What [`install_into`] would do, with every refusal it would make and nothing
/// created or changed.
pub(crate) fn plan_into(home: &Path, bytes: &[u8]) -> Result<Installed> {
    let mut folder = home.to_path_buf();
    let mut present = true;
    for part in [".claude", "skills", "nab"] {
        folder.push(part);
        if present {
            present = exists_plainly(&folder, true)?;
        }
    }
    let path = folder.join("SKILL.md");
    if !present || !exists_plainly(&path, false)? {
        return Ok(Installed::Written { path });
    }
    let current =
        std::fs::read(&path).with_context(|| format!("cannot read {}", path.display()))?;
    if current == bytes {
        return Ok(Installed::Unchanged { path });
    }
    let moved_to = folder.join(format!("SKILL.md.replaced-{}", short_hash(&current)));
    aside_is_free_or_ours(&path, &moved_to, &current)?;
    Ok(Installed::Replaced { path, moved_to })
}

/// Whether the copy's name is already taken by the very bytes being kept
/// (`Ok(true)`, nothing to copy), free (`Ok(false)`), or taken by other bytes,
/// which aborts naming both paths before anything changes.
fn aside_is_free_or_ours(path: &Path, moved_to: &Path, current: &[u8]) -> Result<bool> {
    if !exists_plainly(moved_to, false)? {
        return Ok(false);
    }
    if std::fs::read(moved_to).with_context(|| format!("cannot read {}", moved_to.display()))?
        != current
    {
        bail!(
            "{} already exists with other bytes; not touching {}",
            moved_to.display(),
            path.display()
        );
    }
    Ok(true)
}

/// The skill step of `nab mcp install --client claude-code`, reported as its
/// own line. The target is always `~/.claude/skills/nab`; `dry_run` prints the
/// plan and writes nothing. `--force` is not an input here: it governs the
/// config entry only, and no refusal below can be bypassed.
pub(crate) fn install_for_claude_code(dry_run: bool) -> Result<()> {
    let home = dirs::home_dir().ok_or_else(|| anyhow::anyhow!("cannot resolve home directory"))?;
    let line = if dry_run {
        plan_into(&home, SKILL_MD)?.would_line()
    } else {
        install_into(&home, SKILL_MD)?.line()
    };
    super::output::write_stdout_line(&format!("skill: {line}"))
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

    #[test]
    fn a_plan_names_what_an_install_would_do_and_writes_nothing() {
        let home = tempfile::tempdir().unwrap();
        let planned = plan_into(home.path(), NEW).expect("plans");
        assert_eq!(
            planned,
            Installed::Written {
                path: target(home.path())
            }
        );
        assert!(
            !home.path().join(".claude").exists(),
            "a plan makes nothing"
        );

        std::fs::create_dir_all(folder(home.path())).unwrap();
        std::fs::write(target(home.path()), NEW).unwrap();
        assert_eq!(
            plan_into(home.path(), NEW).unwrap(),
            Installed::Unchanged {
                path: target(home.path())
            }
        );

        std::fs::write(target(home.path()), OLD).unwrap();
        let aside = aside_of(home.path(), OLD);
        assert_eq!(
            plan_into(home.path(), NEW).unwrap(),
            Installed::Replaced {
                path: target(home.path()),
                moved_to: aside.clone()
            }
        );
        assert_eq!(std::fs::read(target(home.path())).unwrap(), OLD);
        assert!(!aside.exists(), "a plan keeps no copy");
    }

    #[test]
    fn a_plan_refuses_what_an_install_refuses() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(folder(home.path())).unwrap();
        std::fs::write(target(home.path()), OLD).unwrap();
        let aside = aside_of(home.path(), OLD);
        std::fs::write(&aside, b"somebody else's file").unwrap();
        let error = plan_into(home.path(), NEW).expect_err("the aside name is taken");
        assert!(
            error.to_string().contains(&aside.display().to_string()),
            "{error}"
        );
    }

    #[test]
    fn the_dry_run_line_is_in_the_conditional() {
        let path = PathBuf::from("/h/.claude/skills/nab/SKILL.md");
        let moved_to = PathBuf::from("/h/.claude/skills/nab/SKILL.md.replaced-00112233");
        let fresh = Installed::Written { path: path.clone() }.would_line();
        assert!(fresh.contains("Would install the nab skill"), "{fresh}");
        assert!(fresh.contains(&path.display().to_string()), "{fresh}");
        let same = Installed::Unchanged { path: path.clone() }.would_line();
        assert!(same.contains("already installed"), "{same}");
        let replaced = Installed::Replaced {
            path,
            moved_to: moved_to.clone(),
        }
        .would_line();
        assert!(
            replaced.contains(&moved_to.display().to_string()),
            "{replaced}"
        );
        assert!(replaced.contains("would"), "{replaced}");
    }
}
