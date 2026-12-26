#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
# nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.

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
        text = broken("            release/nab-attestations.jsonl\n", "")
        self.assert_problem(text, "must be in the release files")

    def test_a_sha_only_in_a_comment_does_not_pin_the_action(self):
        text = broken("uses: actions/attest-build-provenance@4d101475d8b20a2381f78447822ac1eab6504dd8",
                      "uses: actions/attest-build-provenance@v4\n        # 4d101475d8b20a2381f78447822ac1eab6504dd8")
        self.assert_problem(text, "not pinned")

    def test_a_subject_path_only_in_a_comment_does_not_count(self):
        text = broken("          subject-path: release/*", "          subject-path: dist/*\n          # release/*")
        self.assert_problem(text, "must sign release/*")

    def test_an_inline_write_all_is_refused(self):
        text = broken("  security-gate:\n    name:", "  security-gate:\n    permissions: write-all\n    name:")
        self.assert_problem(text, "security-gate: token rights")

    def test_an_extra_right_after_a_comment_in_the_block_is_refused(self):
        text = broken("      contents: write\n      id-token: write\n      attestations: write\n",
                      "      contents: write\n      # comment\n      id-token: write\n      attestations: write\n      packages: write\n")
        self.assert_problem(text, "release: token rights")

    def test_a_job_on_the_release_path_with_an_if_is_refused(self):
        text = broken("    name: Publish to crates.io\n    needs: release", "    name: Publish to crates.io\n    needs: release\n    if: always()")
        self.assert_problem(text, "publish: a job on the release path must not have if")

    def test_the_launcher_job_writing_to_the_published_release_is_refused(self):
        text = broken("      - name: Keep the package as an artifact of this run\n",
                      "      - name: Copy to the release\n        run: gh release upload \"${GITHUB_REF_NAME}\" launcher/*.tgz\n\n      - name: Keep the package as an artifact of this run\n")
        self.assert_problem(text, "must not write to the release")

    def test_the_licence_files_must_be_in_the_checksum_command(self):
        text = broken("sha256sum nab-* LICENSE NOTICE THIRD-PARTY-LICENSES", "sha256sum nab-*")
        self.assert_problem(text, "licence files in the checksum command")

    def test_every_licence_asset_is_required_on_its_own(self):
        # "LICENSE" is also a part of "THIRD-PARTY-LICENSES": dropping the bare one must still be caught.
        text = broken("            release/LICENSE\n", "")
        self.assert_problem(text, "licence files in the release files")
        text = broken("sha256sum nab-* LICENSE NOTICE", "sha256sum nab-* NOTICE")
        self.assert_problem(text, "licence files in the checksum command")

    def test_the_licence_job_must_really_run_the_check(self):
        text = broken("run: python3 scripts/ci/third_party_licenses.py --check", "run: echo skipped")
        self.assert_problem(text, "licenses: the job must run")
        text = broken("      - name: Check the third-party licence file\n", "      - name: Check the third-party licence file\n        continue-on-error: true\n")
        self.assert_problem(text, "licenses: step")

    def test_a_licence_job_that_may_fail_softly_is_refused(self):
        text = broken("    name: Third-party licences\n", "    name: Third-party licences\n    continue-on-error: true\n")
        self.assert_problem(text, "licenses: a job on the release path must not have if or continue-on-error")

    def test_a_build_job_that_may_run_after_a_failed_licence_check_is_refused(self):
        text = broken("    name: Build ${{ matrix.target }}\n", "    name: Build ${{ matrix.target }}\n    if: always()\n")
        self.assert_problem(text, "build: a job on the release path must not have if or continue-on-error")

    def test_a_quoted_soft_failure_key_is_still_seen(self):
        for spelling in ("\"continue-on-error\": true", "'continue-on-error' : true", "continue-on-error : true"):
            text = broken("    name: Third-party licences\n", f"    name: Third-party licences\n    {spelling}\n")
            self.assert_problem(text, "licenses: a job on the release path must not have if or continue-on-error")

    def test_the_rust_library_notices_are_checksummed_and_released(self):
        text = broken(" NOTICE THIRD-PARTY-LICENSES COPYRIGHT-library.html > checksums-sha256.txt 2>/dev/null",
                      " NOTICE THIRD-PARTY-LICENSES > checksums-sha256.txt 2>/dev/null")
        self.assert_problem(text, "licence files in the checksum command")
        text = broken("            release/COPYRIGHT-library.html\n", "")
        self.assert_problem(text, "licence files in the release files")

    def test_the_build_must_keep_the_rust_library_notices_and_fail_when_they_are_missing(self):
        text = broken("          if-no-files-found: error\n          path: rust-notices/COPYRIGHT-library.html\n",
                      "          if-no-files-found: ignore\n          path: rust-notices/COPYRIGHT-library.html\n")
        self.assert_problem(text, "build: the Rust library notices")

    def test_the_licence_files_must_be_in_the_release_files(self):
        text = broken("            release/THIRD-PARTY-LICENSES\n", "")
        self.assert_problem(text, "licence files in the release files")

    def test_a_build_that_does_not_wait_for_the_licence_check_is_refused(self):
        text = broken("needs: [test, security-gate, licenses]", "needs: [test, security-gate]")
        self.assert_problem(text, "build: must wait for the licenses job")

    def test_a_missing_licence_job_is_refused(self):
        text = broken("  licenses:\n", "  licensesx:\n")
        self.assert_problem(text, "'licensesx'")

    def test_a_launcher_artifact_without_the_tarball_is_refused(self):
        text = broken("            launcher/*.tgz\n            launcher/launcher-hashes.txt\n", "            launcher/launcher-hashes.txt\n")
        self.assert_problem(text, "must carry launcher/*.tgz")

    def test_a_launcher_job_with_release_write_rights_is_refused(self):
        head = "    needs: release\n    runs-on: ubuntu-latest\n    permissions:\n      contents: "
        tail = "\n      id-token: write\n      attestations: write\n"
        text = broken(head + "read" + tail, head + "write" + tail)
        self.assert_problem(text, "launcher: token rights")

    def test_a_missing_bundle_verify_step_is_refused(self):
        self.assert_problem(broken("gh attestation verify", "echo"), "needs the attest, bundle copy, bundle verify")

    def test_the_release_order_is_attest_copy_verify_publish(self):
        pin = "c" * 40
        steps = [
            f"      - uses: actions/attest-build-provenance@{pin}",
            "      - run: gh attestation verify x --bundle y",
            "      - run: cp $B release/nab-attestations.jsonl  # bundle-path",
            "      - uses: softprops/action-gh-release@x\n        with:\n          files: release/nab-attestations.jsonl",
        ]
        found = []
        rsc.check_release_steps(steps, found)
        self.assertTrue(any("the order must be" in p for p in found), found)

    def test_a_publisher_that_can_run_after_a_failure_is_refused(self):
        text = broken("      - name: Create GitHub Release\n", "      - name: Create GitHub Release\n        if: always()\n")
        self.assert_problem(text, "must not have `if`")

    def test_a_soft_failing_bundle_verify_step_is_refused(self):
        text = broken("      - name: Check the release the way a user does\n",
                      "      - name: Check the release the way a user does\n        continue-on-error: true\n")
        self.assert_problem(text, "must not have continue-on-error")

    def test_a_bundle_verify_step_without_the_tag_pin_is_refused(self):
        text = broken('            --source-ref "${REF}"\n', "")
        self.assert_problem(text, "must carry --source-ref")

    def test_an_unfiltered_artifact_download_in_release_is_refused(self):
        text = broken("          pattern: nab-*\n", "")
        self.assert_problem(text, "pattern: nab-*")

    def test_an_inline_comment_in_a_permissions_block_does_not_hide_a_right(self):
        text = broken("      contents: write\n      id-token: write\n      attestations: write\n",
                      "      contents: write # needed\n      id-token: write\n      attestations: write\n      packages: write\n")
        self.assert_problem(text, "release: token rights")

    def test_a_tag_pin_that_is_not_on_the_verify_command_is_refused(self):
        text = broken('            --source-ref "${REF}"\n', '\n          echo "--source-ref ${REF}"\n')
        self.assert_problem(text, "must carry --source-ref")

    def test_a_preflight_without_the_one_file_pipeline_is_refused(self):
        text = broken("          grep ' nab-x86_64-unknown-linux-gnu$' checksums-sha256.txt | sha256sum -c -\n", "")
        self.assert_problem(text, "one-file")

    def test_a_preflight_without_the_full_manifest_check_is_refused(self):
        text = broken("          sha256sum -c checksums-sha256.txt\n", "")
        self.assert_problem(text, "full manifest")

    def test_an_upload_before_the_attest_step_in_release_is_refused(self):
        pin = "d" * 40
        steps = [
            "      - uses: actions/upload-artifact@x",
            f"      - uses: actions/attest-build-provenance@{pin}\n        with:\n          subject-path: release/*",
            "      - uses: softprops/action-gh-release@x",
        ]
        found = []
        rsc.check_attest("release", steps, found, "release/*", r"softprops/action-gh-release|actions/upload-artifact")
        self.assertTrue(any("must come before every step" in p for p in found), found)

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
