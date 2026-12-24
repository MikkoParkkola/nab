#!/usr/bin/env python3
"""Validate the nab Claude Code plugin package for MIK-3402."""

from __future__ import annotations

import json
import re
import stat
import sys
from pathlib import Path


ROOT = Path(__file__).resolve().parents[1]
PLUGIN = ROOT / "plugin"
MANIFEST = PLUGIN / ".claude-plugin" / "plugin.json"
REQUIRED_SKILLS = ("url-insight", "research", "wayback", "ia", "oreilly")
# The launch command (MIK-7615): npx runs the launcher package at one exact version. The registry
# flags override a project's .npmrc; --prefix moves npm's project lookup to the plugin folder, which
# a project cannot plant into (measured: without it npx runs a copy of the package found in the
# opened project's node_modules).
REGISTRY_FLAGS = (
    "--registry=https://registry.npmjs.org/",
    "--@mikkoparkkola:registry=https://registry.npmjs.org/",
)
PREFIX_FLAG = "--prefix=${CLAUDE_PLUGIN_ROOT}"
FIXED_ARGS = ["-y", "--prefer-offline", PREFIX_FLAG, *REGISTRY_FLAGS]


class Checks:
    def __init__(self) -> None:
        self.failures: list[str] = []

    def check(self, label: str, condition: bool, detail: str) -> None:
        status = "PASS" if condition else "FAIL"
        print(f"{status} {label}: {detail}")
        if not condition:
            self.failures.append(label)


def load_json(path: Path, checks: Checks, label: str) -> dict:
    if not path.exists():
        checks.check(label, False, f"{path.relative_to(ROOT)} exists")
        return {}
    try:
        return json.loads(path.read_text())
    except json.JSONDecodeError as exc:
        checks.check(label, False, f"{path.relative_to(ROOT)} parses as JSON: {exc}")
        return {}


def is_executable(path: Path) -> bool:
    return path.exists() and bool(path.stat().st_mode & stat.S_IXUSR)


def text(path: Path) -> str:
    return path.read_text() if path.exists() else ""


def validate_manifest(checks: Checks) -> dict:
    manifest = load_json(MANIFEST, checks, "MIK-3402.PLUG.1")
    checks.check("MIK-3402.PLUG.1", bool(manifest), "plugin.json is not empty")

    checks.check("MIK-3402.PLUG.1", manifest.get("name") == "nab", "manifest name is nab")
    # No number to keep by hand (MIK-7615): without a version Claude Code
    # versions the plugin by the commit of the installed directory.
    checks.check(
        "MIK-7615.VER.1",
        "version" not in manifest,
        "plugin.json carries no hand-kept version",
    )
    checks.check(
        "MIK-7616.LIC.1",
        manifest.get("license") == "MIT",
        "plugin.json states the licence of the plugin files: MIT",
    )
    checks.check(
        "MIK-3402.PLUG.1",
        manifest.get("skills") == "./skills/",
        "plugin.json declares the skills directory",
    )
    checks.check(
        "MIK-3402.PLUG.1",
        "./commands/nab.md" in manifest.get("commands", []),
        "plugin.json declares the /nab command entry point",
    )
    checks.check(
        "MIK-3402.PLUG.1",
        manifest.get("hooks") == "./hooks/hooks.json",
        "plugin.json declares hooks/hooks.json",
    )
    checks.check(
        "MIK-3402.PLUG.1",
        manifest.get("mcpServers") == "./.mcp.json",
        "plugin.json declares .mcp.json",
    )
    author = manifest.get("author", {})
    checks.check(
        "MIK-3402.PLUG.1",
        "MikkoParkkola" in json.dumps(author) and "claude-elite" in json.dumps(manifest),
        "manifest carries nab and claude-elite attribution",
    )
    return manifest


def validate_skills(checks: Checks) -> None:
    for skill in REQUIRED_SKILLS:
        checks.check(
            "MIK-3402.SKILL.1",
            (PLUGIN / "skills" / skill / "SKILL.md").exists(),
            f"bundles skill {skill}",
        )
    sources = text(PLUGIN / "SOURCES.md")
    checks.check(
        "MIK-3402.SKILL.1",
        all(skill in sources for skill in REQUIRED_SKILLS) and "claude-elite" in sources,
        "SOURCES.md records skill provenance",
    )


def validate_command(checks: Checks) -> None:
    body = text(PLUGIN / "commands" / "nab.md")
    expected = (
        "/nab fetch <url>",
        "/nab fetch --cookies brave <url>",
        "/nab archive <url>",
        "/nab research <topic>",
    )
    checks.check(
        "MIK-3402.CMD.1",
        all(example in body for example in expected),
        "command documents fetch, Brave-cookie fetch, archive, and research entry points",
    )
    checks.check(
        "MIK-3402.CMD.1",
        "nab fetch" in body and "nab-mcp" in body and "$ARGUMENTS" in body,
        "command routes arguments to nab MCP or CLI fallback",
    )


def validate_hook(checks: Checks) -> None:
    hooks_path = PLUGIN / "hooks" / "hooks.json"
    hooks = load_json(hooks_path, checks, "MIK-3402.HOOK.1")
    hook_text = json.dumps(hooks)
    script = PLUGIN / "hooks" / "nab-yara-edge.sh"
    script_body = text(script)
    checks.check(
        "MIK-3402.HOOK.1",
        "PreToolUse" in hooks.get("hooks", {}) and "nab-yara-edge.sh" in hook_text,
        "PreToolUse hook invokes nab-yara-edge",
    )
    # The plugin path is quoted (MIK-7615): a path with a space must not split
    # the command into several words.
    commands = [
        hook.get("command", "")
        for entry in hooks.get("hooks", {}).get("PreToolUse", [])
        for hook in entry.get("hooks", [])
    ]
    checks.check(
        "MIK-7615.HOOK.2",
        bool(commands)
        and all(c.startswith('"') and c.endswith('"') and "${CLAUDE_PLUGIN_ROOT}" in c for c in commands),
        "hook commands are quoted around the plugin path",
    )
    checks.check(
        "MIK-3402.HOOK.1",
        is_executable(script),
        "nab-yara-edge hook stub is executable",
    )
    checks.check(
        "MIK-3402.HOOK.1",
        all(token in script_body for token in ("WARN", "YARA-X", "MIK-3390")),
        "nab-yara-edge stub warns and cross-references MIK-3390",
    )


def validate_mcp(checks: Checks) -> None:
    mcp_path = PLUGIN / ".mcp.json"
    mcp = load_json(mcp_path, checks, "MIK-3402.MCP.1")
    server = mcp.get("mcpServers", {}).get("nab", {})
    # One launch command (MIK-7615): the copy under the other name is gone.
    checks.check(
        "MIK-7615.LAUNCH.1",
        bool(mcp) and not (PLUGIN / "mcp.json").exists(),
        ".mcp.json is the only MCP config of the plugin",
    )
    checks.check(
        "MIK-7615.LAUNCH.2",
        not (PLUGIN / "bin" / "nab-mcp-wrapper").exists() and server.get("command") == "npx",
        ".mcp.json starts the server with npx and the plugin has no wrapper script",
    )
    args = server.get("args", [])
    pin = args[-1] if args and isinstance(args[-1], str) else ""
    checks.check(
        "MIK-7615.LAUNCH.3",
        re.fullmatch(r"@mikkoparkkola/nab@(\d+)\.(\d+)\.(\d+)(-[0-9A-Za-z.-]+)?", pin) is not None,
        f"the package is @mikkoparkkola/nab at one exact version (no range, no tag): {pin or 'missing'}",
    )
    checks.check(
        "MIK-7615.LAUNCH.4",
        all(flag in args for flag in REGISTRY_FLAGS),
        "both registry flags pin npm's own registry for the package and its scope",
    )
    checks.check(
        "MIK-7615.LAUNCH.5",
        PREFIX_FLAG in args,
        "--prefix is the plugin folder, so a package of that name in the opened project is never run",
    )
    checks.check(
        "MIK-7615.LAUNCH.6",
        args == [*FIXED_ARGS, pin],
        "the arguments are exactly the fixed flags and the pinned package, nothing else",
    )


def validate_package(checks: Checks) -> None:
    """One manifest, one marketplace entry, one licence pointer (MIK-7615, MIK-7616)."""
    checks.check(
        "MIK-7615.MANIFEST.1",
        not (ROOT / ".claude-plugin" / "plugin.json").exists(),
        "the repository root holds no second plugin manifest",
    )
    market = load_json(ROOT / ".claude-plugin" / "marketplace.json", checks, "MIK-7615.MARKET.1")
    entries = market.get("plugins", [])
    checks.check(
        "MIK-7615.MARKET.1",
        market.get("name") == "nab"
        and len(entries) == 1
        and entries[0].get("name") == "nab"
        and entries[0].get("source") == "./plugin"
        and "version" not in entries[0],
        "marketplace.json lists the one plugin nab from ./plugin with no hand-kept version",
    )
    pointer = text(PLUGIN / "LICENSE.md")
    # The marketplace installs plugin/ only, so the MIT text travels inside it.
    checks.check(
        "MIK-7616.LIC.1",
        (PLUGIN / "LICENSE").exists()
        and (PLUGIN / "LICENSE").read_bytes() == (ROOT / "LICENSE").read_bytes(),
        "plugin/LICENSE is a byte-identical copy of the root LICENSE (MIT)",
    )
    checks.check(
        "MIK-7616.LIC.1",
        all(f"`{name}`" in pointer for name in ("LICENSE", "LICENSE.md", "LICENSE-EE.md")),
        "plugin/LICENSE.md points to the root licence files",
    )


def validate_readme(checks: Checks) -> None:
    readme = text(PLUGIN / "README.md")
    checks.check(
        "MIK-3402.AUTH.1",
        all(token in readme for token in ("--cookies brave", "1Password", "auth-aware")),
        "README documents Brave cookies and 1Password auth-aware fetch",
    )
    checks.check(
        "MIK-7615.README.1",
        all(token in readme for token in ("Node 18", "NAB_MCP_BIN", "downloads itself", "Windows")),
        "README says the server needs Node 18 or later, downloads itself on first start, names NAB_MCP_BIN and what was tested on Windows",
    )
    checks.check(
        "MIK-3402.SHIP.1",
        all(
            token in readme
            for token in (
                "claude --plugin-dir ./plugin",
                "Authenticated Fetch",
                "Archived Snapshot Retrieval",
                "Multi-Source Research",
            )
        ),
        "README includes install instructions and three worked examples",
    )


def main() -> int:
    checks = Checks()
    validate_manifest(checks)
    validate_skills(checks)
    validate_command(checks)
    validate_hook(checks)
    validate_mcp(checks)
    validate_package(checks)
    validate_readme(checks)

    if checks.failures:
        print(f"\nMIK-3402 plugin validation failed: {len(checks.failures)} checks")
        return 1
    print("\nMIK-3402 plugin validation passed")
    return 0


if __name__ == "__main__":
    sys.exit(main())
