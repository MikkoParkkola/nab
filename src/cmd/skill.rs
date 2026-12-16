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
//!
//! RED stub (MIK-11110): installs and plans nothing.
#![allow(dead_code)] // RED stub: the fix uses every item

use std::path::{Path, PathBuf};

use anyhow::{Result, bail};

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
        String::new()
    }

    /// The line a dry run prints: the same facts, in the conditional.
    pub(crate) fn would_line(&self) -> String {
        String::new()
    }
}

/// The steps of a write in order, so a test can fail between them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    /// The new bytes written to a temporary file and synced.
    WriteTemp,
    /// The temporary file renamed over the skill file.
    RenameOver,
}

/// Install `bytes` below `home`; `force` replaces a differing file.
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
    let _ = (home, bytes, force, hook);
    bail!("not implemented")
}

/// What [`install_into`] would do, with every link refusal it would make.
pub(crate) fn plan_into(home: &Path, bytes: &[u8], force: bool) -> Result<Outcome> {
    let _ = (home, bytes, force);
    bail!("not implemented")
}

/// The skill step of `nab mcp install --client claude-code`.
pub(crate) fn install_for_claude_code(dry_run: bool, force: bool) -> Result<()> {
    let _ = (dry_run, force, SKILL_MD);
    bail!("not implemented")
}

#[cfg(test)]
#[path = "skill_tests.rs"]
mod tests;
