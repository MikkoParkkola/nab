#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
# nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.

"""Tests of scripts/validate_nab_plugin.py for the launcher switch (MIK-7615).

The validator runs on a copy of the real plugin folder with one thing broken at a
time, so every rule shows red before it shows green (red proof, as PR 757 did)."""

import importlib.util
import json
import os
import shutil
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]

spec = importlib.util.spec_from_file_location("validate_nab_plugin", ROOT / "scripts" / "validate_nab_plugin.py")
validator = importlib.util.module_from_spec(spec)
spec.loader.exec_module(validator)

GOOD_ARGS = [
    "-y",
    "--prefer-offline",
    "--prefix=${CLAUDE_PLUGIN_ROOT}",
    "--registry=https://registry.npmjs.org/",
    "--@mikkoparkkola:registry=https://registry.npmjs.org/",
    "@mikkoparkkola/nab@0.15.0",
]


def run_on(tree):
    """Failure labels of the validator on `tree` (a folder laid out like the repository)."""
    saved = (validator.ROOT, validator.PLUGIN, validator.MANIFEST)
    validator.ROOT = tree
    validator.PLUGIN = tree / "plugin"
    validator.MANIFEST = tree / "plugin" / ".claude-plugin" / "plugin.json"
    try:
        checks = validator.Checks()
        import contextlib
        import io
        with contextlib.redirect_stdout(io.StringIO()):
            validator.validate_manifest(checks)
            validator.validate_skills(checks)
            validator.validate_command(checks)
            validator.validate_hook(checks)
            validator.validate_mcp(checks)
            validator.validate_package(checks)
            validator.validate_readme(checks)
        return checks.failures
    finally:
        validator.ROOT, validator.PLUGIN, validator.MANIFEST = saved


class Tree(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.tree = Path(self._tmp.name)
        shutil.copytree(ROOT / "plugin", self.tree / "plugin", symlinks=True)
        shutil.copytree(ROOT / ".claude-plugin", self.tree / ".claude-plugin")
        for name in ("LICENSE", "NOTICE"):
            shutil.copy(ROOT / name, self.tree / name)

    def tearDown(self):
        self._tmp.cleanup()

    def write_mcp(self, command="npx", args=None):
        entry = {"command": command}
        if args is not None:
            entry["args"] = args
        (self.tree / "plugin" / ".mcp.json").write_text(json.dumps({"mcpServers": {"nab": entry}}))

    def failures(self):
        return run_on(self.tree)


class RealTree(unittest.TestCase):
    def test_the_repository_plugin_passes(self):
        self.assertEqual(run_on(ROOT), [])


class Launcher(Tree):
    def test_the_good_form_passes(self):
        self.write_mcp(args=GOOD_ARGS)
        self.assertEqual(self.failures(), [])

    def test_a_wrapper_left_in_the_plugin_fails(self):
        self.write_mcp(args=GOOD_ARGS)
        (self.tree / "plugin" / "bin").mkdir(exist_ok=True)
        (self.tree / "plugin" / "bin" / "nab-mcp-wrapper").write_text("#!/bin/sh\n")
        self.assertIn("MIK-7615.LAUNCH.2", self.failures())

    def test_the_old_wrapper_command_fails(self):
        self.write_mcp(command="${CLAUDE_PLUGIN_ROOT}/bin/nab-mcp-wrapper")
        self.assertIn("MIK-7615.LAUNCH.2", self.failures())

    def test_a_version_range_or_a_tag_instead_of_an_exact_version_fails(self):
        for bad in ("^0.15.0", "~0.15.0", ">=0.15.0", "latest", "0.15", "0.15.x", "next", "*", ""):
            self.write_mcp(args=GOOD_ARGS[:-1] + [f"@mikkoparkkola/nab@{bad}"])
            self.assertIn("MIK-7615.LAUNCH.3", self.failures(), msg=bad)
        self.write_mcp(args=GOOD_ARGS[:-1] + ["@mikkoparkkola/nab"])
        self.assertIn("MIK-7615.LAUNCH.3", self.failures())

    def test_a_prerelease_exact_version_is_allowed(self):
        self.write_mcp(args=GOOD_ARGS[:-1] + ["@mikkoparkkola/nab@4.0.0-beta.1"])
        self.assertEqual(self.failures(), [])

    def test_a_wrong_package_name_fails(self):
        for bad in ("nab@0.15.0", "@mikkoparkkola/nab-mcp@0.15.0", "@evil/nab@0.15.0", "@mikkoparkkola/nab@0.15.0@1.0.0"):
            self.write_mcp(args=GOOD_ARGS[:-1] + [bad])
            self.assertIn("MIK-7615.LAUNCH.3", self.failures(), msg=bad)

    def test_both_registry_flags_are_required_and_exact(self):
        for index in (3, 4):
            args = GOOD_ARGS[:index] + GOOD_ARGS[index + 1:]
            self.write_mcp(args=args)
            self.assertIn("MIK-7615.LAUNCH.4", self.failures(), msg=GOOD_ARGS[index])
        other = [a.replace("registry.npmjs.org", "registry.example.org") for a in GOOD_ARGS]
        self.write_mcp(args=other)
        self.assertIn("MIK-7615.LAUNCH.4", self.failures())

    def test_the_prefix_flag_keeps_a_project_package_out(self):
        for args in (GOOD_ARGS[:2] + GOOD_ARGS[3:], [a.replace("${CLAUDE_PLUGIN_ROOT}", ".") for a in GOOD_ARGS]):
            self.write_mcp(args=args)
            self.assertIn("MIK-7615.LAUNCH.5", self.failures())

    def test_no_other_argument_and_no_other_command_is_allowed(self):
        self.write_mcp(args=GOOD_ARGS[:-1] + ["--ignore-scripts=false", GOOD_ARGS[-1]])
        self.assertIn("MIK-7615.LAUNCH.6", self.failures())
        self.write_mcp(command="node", args=GOOD_ARGS)
        self.assertIn("MIK-7615.LAUNCH.2", self.failures())

    def test_the_server_entry_must_exist(self):
        (self.tree / "plugin" / ".mcp.json").write_text(json.dumps({"mcpServers": {}}))
        self.assertIn("MIK-7615.LAUNCH.6", self.failures())


class Readme(Tree):
    def readme(self, text):
        (self.tree / "plugin" / "README.md").write_text(text)

    def test_the_install_section_names_node_and_the_escape_hatch(self):
        self.write_mcp(args=GOOD_ARGS)
        good = (ROOT / "plugin" / "README.md").read_text()
        self.assertEqual(self.failures(), [])
        for token in ("Node 18", "NAB_MCP_BIN", "downloads itself", "Windows"):
            self.readme(good.replace(token, "XX"))
            self.assertIn("MIK-7615.README.1", self.failures(), msg=token)


if __name__ == "__main__":
    unittest.main()
