#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
# nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.

"""Check the plugin's launcher pin against npm (MIK-7615).

`plugin/.mcp.json` pins `@mikkoparkkola/nab` at one exact version. The release run of that
version's tag built the launcher tarball and recorded its SHA-512 integrity in the
`launcher` artifact (`launcher-hashes.txt`). This check fails unless the package npm
serves for exactly that version has the same integrity: what was published is what the
tagged run built. It also fails on a range, a tag name or another package name.

    check_launcher_pin.py [plugin/.mcp.json]

Needs `npm` and `gh` on the path and GH_TOKEN in the environment (the workflow gives both).
"""

import json
import os
import re
import subprocess
import sys
import tempfile
from pathlib import Path

PACKAGE = "@mikkoparkkola/nab"
REPO = "MikkoParkkola/nab"
ROOT = Path(__file__).resolve().parents[2]
PIN = re.compile(r"(@mikkoparkkola/nab)@(\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?)")
INTEGRITY = re.compile(r"sha512-[A-Za-z0-9+/]{86}==")


class PinError(Exception):
    pass


def read_pin(path):
    """(name, version) of the pinned launcher in an .mcp.json."""
    try:
        document = json.loads(Path(path).read_text())
    except (OSError, json.JSONDecodeError) as error:
        raise PinError(f"{path} cannot be read: {error}") from error
    args = document.get("mcpServers", {}).get("nab", {}).get("args", [])
    last = args[-1] if args and isinstance(args[-1], str) else ""
    match = PIN.fullmatch(last)
    if not match:
        raise PinError(f"the pin {last!r} is not {PACKAGE} at one exact version")
    return match.group(1), match.group(2)


def recorded_integrity(hashes_text):
    """The integrity line of a launcher-hashes.txt: exactly one, in npm's form."""
    found = [line.split(":", 1)[1].strip() for line in hashes_text.splitlines() if line.startswith("integrity:")]
    if len(found) != 1 or not INTEGRITY.fullmatch(found[0]):
        raise PinError(f"launcher-hashes.txt has {len(found)} integrity lines, or one that is not sha512 in npm's form")
    return found[0]


def check(path, npm_integrity, run_hashes):
    """The pin that was checked, or PinError. `npm_integrity(name, version)` and
    `run_hashes(tag)` return npm's integrity and the text of the tagged run's launcher-hashes.txt."""
    name, version = read_pin(path)
    built = recorded_integrity(run_hashes(f"v{version}"))
    served = npm_integrity(name, version)
    if served != built:
        raise PinError(f"{name}@{version}: npm serves integrity {served}, the tagged run built {built}")
    return f"{name}@{version}"


def npm_integrity(name, version):
    done = subprocess.run(["npm", "view", f"{name}@{version}", "dist.integrity"], capture_output=True, text=True, check=False)
    value = done.stdout.strip()
    if done.returncode or not value:
        raise PinError(f"{name}@{version} is not on npm (npm view says: {done.stderr.strip()[:200] or 'nothing'})")
    return value


class Done:
    """The result of one gh call: exit code, stdout, stderr."""

    def __init__(self, code, out, err):
        self.returncode, self.stdout, self.stderr = code, out, err


def gh(args):
    done = subprocess.run(["gh", *args], capture_output=True, text=True, check=False)
    return Done(done.returncode, done.stdout, done.stderr)


def run_hashes(tag, run=gh):
    """launcher-hashes.txt of the release run of `tag` (the artifact lives 30 days).

    The run may be red overall: the Homebrew tap job is red until its token exists, and that
    must not hide a good package. What counts is the `launcher` artifact, which the launcher job
    uploads only after it has attested the tarball. Newest run first; the first one that has it."""
    listed = run(["run", "list", "-R", REPO, "--workflow", "release.yml", "--branch", tag, "--event", "push",
                  "--limit", "10", "--json", "databaseId,conclusion", "--jq", r'.[]|"\(.databaseId)\t\(.conclusion)"'])
    runs = [line.split("\t")[0] for line in listed.stdout.splitlines() if line.strip()]
    if listed.returncode or not runs:
        raise PinError(f"no release run for {tag}")
    for run_id in runs:
        with tempfile.TemporaryDirectory() as tmp:
            done = run(["run", "download", run_id, "-R", REPO, "-n", "launcher", "-D", tmp])
            hashes = Path(tmp) / "launcher-hashes.txt"
            if done.returncode == 0 and hashes.is_file():
                return hashes.read_text()
    raise PinError(f"no launcher artifact for {tag} in {len(runs)} release run(s) (artifacts are kept 30 days)")


def main(argv):
    path = argv[1] if len(argv) > 1 else str(ROOT / "plugin" / ".mcp.json")
    try:
        pinned = check(path, npm_integrity, run_hashes)
    except PinError as error:
        print(f"::error::{error}", file=sys.stderr)
        return 1
    print(f"ok: {pinned} is the package its tagged run built")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
