#!/usr/bin/env python3
"""Self-test for release_signing_check.py: the real release workflow must pass,
and each small breakage of it must be named (MIK-11553)."""

import os
import re
import sys
import unittest

SCRIPTS = os.path.dirname(os.path.realpath(__file__))
sys.path.append(SCRIPTS)
import release_signing_check as rsc  # noqa: E402

WORKFLOW = os.path.join(SCRIPTS, os.pardir, os.pardir, ".github", "workflows", "release.yml")


def real():
    with open(WORKFLOW, encoding="utf-8") as handle:
        return handle.read()


def broken(old, new, regex=False):
    text = real()
    changed = re.sub(old, new, text, count=1) if regex else text.replace(old, new, 1)
    assert changed != text, f"the breakage did not apply: {old!r}"
    return changed


class RealWorkflow(unittest.TestCase):
    def test_the_release_workflow_passes(self):
        self.assertEqual(rsc.problems_of(real()), [])


class Breakages(unittest.TestCase):
    def assert_problem(self, text, fragment):
        found = rsc.problems_of(text)
        self.assertTrue(any(fragment in p for p in found), f"{fragment!r} not in {found}")

    def test_a_soft_failing_attest_step_is_refused(self):
        text = broken("        uses: actions/attest-build-provenance@",
                      "        continue-on-error: true\n        uses: actions/attest-build-provenance@")
        self.assert_problem(text, "must not have continue-on-error")

    def test_an_attest_step_that_can_be_skipped_is_refused(self):
        text = broken("        uses: actions/attest-build-provenance@",
                      "        if: always()\n        uses: actions/attest-build-provenance@")
        self.assert_problem(text, "must not have continue-on-error or if")

    def test_an_attest_action_not_pinned_by_sha_is_refused(self):
        text = broken(r"attest-build-provenance@[0-9a-f]{40}", "attest-build-provenance@v4", regex=True)
        self.assert_problem(text, "not pinned")

    def test_a_workflow_default_that_writes_is_refused(self):
        text = broken("\npermissions:\n  contents: read\n", "\npermissions:\n  contents: write\n")
        self.assert_problem(text, "workflow-level")

    def test_a_build_job_with_write_rights_is_refused(self):
        text = broken("  build:\n    name:", "  build:\n    permissions:\n      contents: write\n    name:")
        self.assert_problem(text, "build: token rights")

    def test_a_job_missing_from_the_table_is_refused(self):
        self.assert_problem(real().rstrip("\n") + "\n\n  extra:\n    runs-on: ubuntu-latest\n", "'extra'")

    def test_a_release_without_the_bundle_file_is_refused(self):
        text = broken("release/nab-attestations.jsonl", "release/other.jsonl")
        self.assert_problem(text, "nab-attestations.jsonl")

    def test_a_publish_job_that_does_not_wait_for_release_is_refused(self):
        text = broken("    name: Publish to crates.io\n    needs: release", "    name: Publish to crates.io\n    needs: build")
        self.assert_problem(text, "publish: must have `needs: release`")

    def test_the_launcher_attest_after_the_operators_artifact_is_refused(self):
        pin = "b" * 40
        steps = [
            "      - uses: actions/upload-artifact@x",
            f"      - uses: actions/attest-build-provenance@{pin}\n        with:\n          subject-path: launcher/*.tgz",
        ]
        found = []
        rsc.check_attest("launcher", steps, found, "launcher/*.tgz", r"actions/upload-artifact|gh release upload")
        self.assertTrue(any("must come before" in p for p in found), found)

    def test_the_attest_step_after_its_publisher_is_refused(self):
        pin = "a" * 40
        steps = [
            "      - uses: softprops/action-gh-release@x",
            f"      - uses: actions/attest-build-provenance@{pin}\n        with:\n          subject-path: release/*",
        ]
        found = []
        rsc.check_attest("release", steps, found, "release/*", r"softprops/action-gh-release")
        self.assertTrue(any("must come before" in p for p in found), found)


if __name__ == "__main__":
    unittest.main()
