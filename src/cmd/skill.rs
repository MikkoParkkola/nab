// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! The skill step of `nab mcp install --client claude-code`: write nab's skill
//! to `~/.claude/skills/nab/SKILL.md`.
//!
//! The bytes are the plugin's own `SKILL.md`, embedded at build time, the same
//! file the MCP server serves (`nab-mcp`, Skills extension), so the installed
//! copy is the served copy. Needed where a client does not load served skills
//! (headless runs and sessions behind a custom `ANTHROPIC_BASE_URL`).
//!
//! The rule: an existing skill file is never replaced on the installer's own
//! judgment. It is written when absent, left alone when identical, reported
//! when it differs, and replaced only when the user passes `--force`. No
//! backup files, no marker, nothing moved or deleted.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

/// The skill file, embedded at build time.
const SKILL_MD: &[u8] = include_bytes!("../../plugin/skills/nab/SKILL.md");

/// What an install did, or would do.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// The file was absent and was written.
    Written { path: PathBuf },
    /// The file already holds these bytes.
    UpToDate { path: PathBuf },
    /// The file differs and was left alone (no `--force`).
    Differs { path: PathBuf },
    /// The file differed and `--force` replaced it.
    Replaced { path: PathBuf },
}

impl Outcome {
    /// Whether a differing file was left in place: the step failed.
    pub(crate) fn is_failure(&self) -> bool {
        matches!(self, Self::Differs { .. })
    }

    /// The line the skill step prints.
    pub(crate) fn line(&self) -> String {
        match self {
            Self::Written { path } => format!("Installed the nab skill: {}", path.display()),
            Self::UpToDate { path } => {
                format!("The nab skill is up to date: {}", path.display())
            }
            Self::Differs { path } => differs_line(path),
            Self::Replaced { path } => format!("Replaced the nab skill: {}", path.display()),
        }
    }

    /// The line a dry run prints: the same facts, in the conditional.
    pub(crate) fn would_line(&self) -> String {
        match self {
            Self::Written { path } => format!("Would install the nab skill: {}", path.display()),
            Self::UpToDate { path } => format!(
                "The nab skill is up to date: {} (would not change)",
                path.display()
            ),
            Self::Differs { path } => differs_line(path),
            Self::Replaced { path } => format!("Would replace the nab skill: {}", path.display()),
        }
    }
}

/// An existing file that is not this version's skill is left alone: say so, and
/// the two ways forward.
fn differs_line(path: &Path) -> String {
    format!(
        "The nab skill differs from this version and was not replaced: {} \
         (an older copy, or your edits). Run again with --force to replace it, \
         or move the file away first.",
        path.display()
    )
}

/// The steps of a write in order, so a test can fail between them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    /// The new bytes written to a temporary file and synced.
    WriteTemp,
    /// The temporary file renamed over the skill file.
    RenameOver,
}

/// Refuse a link (looked at without following it) or anything that is not the
/// expected kind, a folder or a regular file (a FIFO or device is refused, never
/// opened); `Ok(false)` when the path does not exist. The check runs from the
/// home directory down: the home directory itself is given by the system and
/// may be a link by design, so it is not examined.
fn exists_plainly(path: &Path, want_dir: bool) -> Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            bail!(
                "{} is a symlink; refusing to write through it",
                path.display()
            )
        }
        Ok(meta)
            if !(if want_dir {
                meta.is_dir()
            } else {
                meta.is_file()
            }) =>
        {
            bail!(
                "{} is not a {}",
                path.display(),
                if want_dir { "folder" } else { "regular file" }
            )
        }
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).with_context(|| format!("cannot inspect {}", path.display())),
    }
}

/// What the skill folder holds, every component from the home directory down
/// checked without following links.
struct Found {
    folder: PathBuf,
    folder_exists: bool,
    skill: PathBuf,
    current: Option<Vec<u8>>,
}

fn inspect(home: &Path) -> Result<Found> {
    let mut folder = home.to_path_buf();
    let mut folder_exists = true;
    for part in [".claude", "skills", "nab"] {
        folder.push(part);
        if folder_exists {
            folder_exists = exists_plainly(&folder, true)?;
        }
    }
    let skill = folder.join("SKILL.md");
    let mut current = None;
    if folder_exists && exists_plainly(&skill, false)? {
        current = Some(
            std::fs::read(&skill).with_context(|| format!("cannot read {}", skill.display()))?,
        );
    }
    Ok(Found {
        folder,
        folder_exists,
        skill,
        current,
    })
}

/// What happens to the file found: absent is written, identical is current, a
/// different one is replaced only on request.
fn outcome(found: &Found, bytes: &[u8], force: bool) -> Outcome {
    let path = found.skill.clone();
    match &found.current {
        None => Outcome::Written { path },
        Some(current) if current == bytes => Outcome::UpToDate { path },
        Some(_) if force => Outcome::Replaced { path },
        Some(_) => Outcome::Differs { path },
    }
}

/// Make the missing folders, one level at a time.
fn create_folders(home: &Path) -> Result<()> {
    let mut folder = home.to_path_buf();
    for part in [".claude", "skills", "nab"] {
        folder.push(part);
        if !exists_plainly(&folder, true)? {
            std::fs::create_dir(&folder)
                .with_context(|| format!("cannot create {}", folder.display()))?;
        }
    }
    Ok(())
}

/// The new bytes in a temporary file next to the skill, synced; the file
/// removes itself if a later step fails.
fn synced_temp(folder: &Path, bytes: &[u8]) -> Result<tempfile::NamedTempFile> {
    use std::io::Write as _;
    let mut temp = tempfile::NamedTempFile::new_in(folder)
        .with_context(|| format!("cannot write in {}", folder.display()))?;
    temp.write_all(bytes)?;
    temp.as_file().sync_all()?;
    Ok(temp)
}

/// Install `bytes` below `home`; `force` replaces a differing file.
///
/// Absent: written. Identical: nothing to do. Different: untouched unless
/// `force`. A write goes through a synced temporary file and a rename, so the
/// old file stays whole if anything fails. A change made by another process
/// between the checks and the rename is not guarded against.
pub(crate) fn install_into(home: &Path, bytes: &[u8], force: bool) -> Result<Outcome> {
    install_steps(home, bytes, force, &mut |_| Ok(()))
}

/// [`install_into`] with `hook` told each step just before it runs.
pub(crate) fn install_steps(
    home: &Path,
    bytes: &[u8],
    force: bool,
    hook: &mut dyn FnMut(Step) -> Result<()>,
) -> Result<Outcome> {
    let found = inspect(home)?;
    let done = outcome(&found, bytes, force);
    if matches!(done, Outcome::Written { .. } | Outcome::Replaced { .. }) {
        if !found.folder_exists {
            create_folders(home)?;
        }
        hook(Step::WriteTemp)?;
        let temp = synced_temp(&found.folder, bytes)?;
        hook(Step::RenameOver)?;
        temp.persist(&found.skill)
            .map_err(|error| error.error)
            .with_context(|| format!("cannot write {}", found.skill.display()))?;
    }
    Ok(done)
}

/// What [`install_into`] would do, with every link refusal it would make.
pub(crate) fn plan_into(home: &Path, bytes: &[u8], force: bool) -> Result<Outcome> {
    let found = inspect(home)?;
    Ok(outcome(&found, bytes, force))
}

/// The skill step of `nab mcp install --client claude-code`: its own line. The
/// target is always `~/.claude/skills/nab`; `dry_run` prints the plan and writes
/// nothing; `force` replaces a differing file. A differing file left in place
/// makes a real run end with an error, so a script can tell.
pub(crate) fn install_for_claude_code(dry_run: bool, force: bool) -> Result<()> {
    let home = dirs::home_dir().ok_or_else(|| anyhow::anyhow!("cannot resolve home directory"))?;
    let done = if dry_run {
        plan_into(&home, SKILL_MD, force)?
    } else {
        install_into(&home, SKILL_MD, force)?
    };
    let line = if dry_run {
        done.would_line()
    } else {
        done.line()
    };
    super::output::write_stdout_line(&format!("skill: {line}"))?;
    if done.is_failure() && !dry_run {
        bail!("the nab skill differs and was not replaced");
    }
    Ok(())
}

#[cfg(test)]
#[path = "skill_tests.rs"]
mod tests;
