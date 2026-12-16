//! The skill step of `nab mcp install --client claude-code`: write nab's skill
//! to `~/.claude/skills/nab/SKILL.md`.
//!
//! The bytes are the plugin's own `SKILL.md`, embedded at build time, the same
//! file the MCP server serves (`nab-mcp`, Skills extension), so the installed
//! copy is the served copy. Needed where a client does not load served skills
//! (headless runs and sessions behind a custom `ANTHROPIC_BASE_URL`).
//!
//! The rule: the installer replaces only a file it wrote itself, tracked by a
//! marker dotfile in the same folder holding the sha256 of the bytes it last
//! wrote. Any other existing file is left alone and reported; nothing is ever
//! moved, copied, renamed away or deleted, and there are no backup files.
//!
//! RED stub (MIK-11110): installs and plans nothing.
#![allow(dead_code)] // RED stub: the fix uses every item

use std::path::{Path, PathBuf};

use anyhow::{Result, bail};

/// The skill file, embedded at build time.
const SKILL_MD: &[u8] = include_bytes!("../../plugin/skills/nab/SKILL.md");

/// The marker's file name, next to `SKILL.md`: the sha256 the installer last wrote.
pub(crate) const MARKER: &str = ".nab-skill.sha256";

/// Why an existing file was left alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// Its sha256 differs from the marker's: the user edited it.
    Edited,
    /// There is no marker: this tool did not write it.
    NoMarker,
}

/// What an install did, or would do.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// The file was absent and was written.
    Written { path: PathBuf },
    /// The file was this tool's own unmodified copy and was replaced.
    Replaced { path: PathBuf },
    /// The file already holds these bytes.
    Unchanged { path: PathBuf },
    /// A file this tool did not write (or that was edited) was left alone.
    Refused { path: PathBuf, why: Refusal },
}

impl Outcome {
    /// Whether the skill ended up not installed.
    pub(crate) fn is_refusal(&self) -> bool {
        matches!(self, Self::Refused { .. })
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

/// The steps of an install in order, so a test can fail between them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    /// The new bytes written to a temporary file and synced.
    WriteTemp,
    /// The temporary file renamed over the skill file.
    RenameOver,
    /// The marker written the same way.
    WriteMarker,
}

/// Install `bytes` below `home`.
pub(crate) fn install_into(home: &Path, bytes: &[u8]) -> Result<Outcome> {
    install_steps(home, bytes, &mut |_| Ok(()))
}

/// [`install_into`] with `hook` told each step just before it runs.
pub(crate) fn install_steps(
    home: &Path,
    bytes: &[u8],
    hook: &mut dyn FnMut(Step) -> Result<()>,
) -> Result<Outcome> {
    let _ = (home, bytes, hook);
    bail!("not implemented")
}

/// What [`install_into`] would do, with every refusal it would make.
pub(crate) fn plan_into(home: &Path, bytes: &[u8]) -> Result<Outcome> {
    let _ = (home, bytes);
    bail!("not implemented")
}

/// The skill step of `nab mcp install --client claude-code`.
pub(crate) fn install_for_claude_code(dry_run: bool) -> Result<()> {
    let _ = dry_run;
    let _ = SKILL_MD;
    bail!("not implemented")
}

#[cfg(test)]
#[path = "skill_tests.rs"]
mod tests;
