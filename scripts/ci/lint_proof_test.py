#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
# nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.

"""Self-test of scripts/ci/lint.sh and of the files that call it (MIK-11443.LINT.1).

lint.sh is run against stub cargo, ruby and python3 programs (and a stub vendor
lint cap installer) that log what they are called with, so the exact command
lines, their order, the environment they get and every way a failure could be
swallowed are checked without a toolchain."""

import os
import re
import stat
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
LINT = ROOT / "scripts/ci/lint.sh"
CI = ROOT / ".github/workflows/ci.yml"
PROOF = ROOT / ".github/workflows/lint-proof.yml"

FORMAT_CALLS = [
    "cargo fmt --all --check",
    "ruby scripts/release/update-nab-formula_test.rb",
    "python3 scripts/ci/check_feature_tests_test.py",
    "python3 scripts/ci/check_feature_tests.py",
]
CLIPPY_CALLS = [
    "cargo clippy --locked --all-targets -- -D warnings",
    "cargo clippy --locked --features bench-offline --test bench_hermetic -- -D warnings",
    "cargo clippy --locked --all-targets --features browser,task -- -D warnings",
    "cargo clippy --locked --all-targets --features pdf -- -D warnings",
    "cargo clippy --locked --all-targets --features wasm-providers -- -D warnings",
]


def stub(path, text):
    path.write_text(text)
    path.chmod(path.stat().st_mode | stat.S_IEXEC)


def run_lint(mode_args, fail="", installer_prints=None):
    """(exit code, [calls], [environments]) of one lint.sh run in a stub project.
    `fail` is the call text (prefix) that exits 1; `installer_prints` replaces
    the path the stub installer prints (None = a real executable path)."""
    with tempfile.TemporaryDirectory() as tmp:
        base = Path(tmp)
        bindir, project, log = base / "bin", base / "project", base / "calls.log"
        bindir.mkdir()
        (project / "scripts").mkdir(parents=True)
        wrapper = base / "cap-vendor-lints"
        stub(wrapper, "#!/bin/sh\nexec \"$@\"\n")
        body = (
            "#!/bin/sh\n"
            f'printf "%s %s|RUSTFLAGS=%s|RUSTC_WRAPPER=%s\\n" "$(basename "$0")" "$*" '
            f'"$RUSTFLAGS" "$RUSTC_WRAPPER" >> "{log}"\n'
            f'if [ -n "$STUB_FAIL" ]; then case "$(basename "$0") $*" in "$STUB_FAIL"*) exit 1;; esac; fi\n'
        )
        for name in ("cargo", "ruby", "python3"):
            stub(bindir / name, body)
        printed = str(wrapper) if installer_prints is None else installer_prints
        stub(project / "scripts/install-vendor-lint-cap.sh",
             f'#!/bin/sh\nprintf "install-vendor-lint-cap|||\\n" >> "{log}"\n'
             f'case "$STUB_FAIL" in install*) exit 1;; esac\n'
             f'printf "%s\\n" "{printed}"\n')
        env = {"PATH": f"{bindir}:/usr/bin:/bin", "STUB_FAIL": fail, "HOME": str(base)}
        proc = subprocess.run(["bash", str(LINT), *mode_args], cwd=project, env=env,
                              capture_output=True, text=True)
        lines = log.read_text().splitlines() if log.exists() else []
        calls = [line.split("|")[0] for line in lines]
        envs = [line.split("|")[1:] for line in lines]
        return proc.returncode, calls, envs, proc.stderr


class LintScript(unittest.TestCase):
    def test_format_runs_the_four_commands_in_order(self):
        code, calls, envs, _ = run_lint(["format"])
        self.assertEqual(code, 0)
        self.assertEqual(calls, FORMAT_CALLS)

    def test_clippy_installs_the_cap_then_runs_the_five_clippy_lines(self):
        code, calls, envs, _ = run_lint(["clippy"])
        self.assertEqual(code, 0)
        self.assertEqual(calls, ["install-vendor-lint-cap"] + CLIPPY_CALLS)

    def test_the_log_shows_every_command_line_as_run(self):
        _, _, _, err = run_lint(["format"])
        for call in FORMAT_CALLS:
            self.assertIn("+ " + call, err)
        _, _, _, err = run_lint(["clippy"])
        self.assertIn("bash scripts/install-vendor-lint-cap.sh", err)
        for call in CLIPPY_CALLS:
            self.assertIn("+ " + call, err)

    def test_every_cargo_call_gets_the_warnings_flag_and_clippy_gets_the_cap(self):
        _, calls, envs, _ = run_lint(["clippy"])
        self.assertEqual(len(calls), 6)
        for call, env in zip(calls[1:], envs[1:]):
            self.assertIn("RUSTFLAGS=-Dwarnings", env, call)
            self.assertRegex(env[1], r"RUSTC_WRAPPER=/.+/cap-vendor-lints", call)
        _, fcalls, fenvs, _ = run_lint(["format"])
        self.assertEqual(len(fcalls), 4)
        for call, env in zip(fcalls, fenvs):
            self.assertIn("RUSTFLAGS=-Dwarnings", env, call)

    def test_the_first_failing_command_stops_the_run_and_fails_it(self):
        for index, failing in enumerate(FORMAT_CALLS):
            code, calls, _, _ = run_lint(["format"], fail=failing)
            self.assertNotEqual(code, 0, failing)
            self.assertEqual(calls, FORMAT_CALLS[:index + 1], failing)
        for index, failing in enumerate(CLIPPY_CALLS):
            code, calls, _, _ = run_lint(["clippy"], fail=failing)
            self.assertNotEqual(code, 0, failing)
            self.assertEqual(calls, ["install-vendor-lint-cap"] + CLIPPY_CALLS[:index + 1])

    def test_the_second_python_check_runs_only_after_the_first_passed(self):
        code, calls, _, _ = run_lint(["format"], fail="python3 scripts/ci/check_feature_tests_test.py")
        self.assertNotEqual(code, 0)
        self.assertEqual(calls, FORMAT_CALLS[:3])
        self.assertNotIn("python3 scripts/ci/check_feature_tests.py", calls)

    def test_a_failing_installer_fails_clippy_and_runs_no_clippy(self):
        code, calls, _, _ = run_lint(["clippy"], fail="install")
        self.assertNotEqual(code, 0)
        self.assertEqual(calls, ["install-vendor-lint-cap"])

    def test_an_installer_that_prints_no_executable_fails_clippy(self):
        for printed in ("", "/nonexistent/cap"):
            code, calls, _, _ = run_lint(["clippy"], installer_prints=printed)
            self.assertNotEqual(code, 0, printed)
            self.assertEqual(calls, ["install-vendor-lint-cap"], printed)

    def test_an_unknown_missing_or_extra_mode_fails_and_runs_nothing(self):
        for args in ([], ["fromat"], ["all"], [""], ["format", "clippy"]):
            code, calls, _, stderr = run_lint(args)
            self.assertNotEqual(code, 0, args)
            self.assertEqual(calls, [], args)
            self.assertIn("usage", stderr.lower(), args)

    def test_the_mode_list_is_exactly_format_and_clippy(self):
        text = LINT.read_text()
        modes = re.findall(r"^\s{2}([a-z]+)\)\s*$", text, flags=re.M)
        self.assertEqual(sorted(modes), ["clippy", "format"])


def job_block(text, job):
    """The lines of one top-level job of a workflow file."""
    lines, out, inside = text.splitlines(), [], False
    for line in lines:
        if re.match(rf"^  {re.escape(job)}:\s*$", line):
            inside = True
        elif inside and re.match(r"^  [A-Za-z0-9_-]+:\s*$", line):
            break
        elif inside and re.match(r"^\S", line):
            break
        if inside:
            out.append(line)
    return out


def run_lines(block):
    return [m.group(1).strip().strip('"') for line in block
            if (m := re.match(r"^\s*(?:- )?run:\s*(.+)$", line))]


def uses_lines(block):
    return [m.group(1).strip() for line in block
            if (m := re.match(r"^\s*- uses:\s*(\S.*)$", line))]


class CallersAndProof(unittest.TestCase):
    def setUp(self):
        self.ci = CI.read_text()
        self.assertTrue(PROOF.exists(), "lint-proof.yml does not exist")
        self.proof = PROOF.read_text()

    def test_the_two_lint_jobs_of_ci_call_the_script_with_their_mode(self):
        self.assertEqual(run_lines(job_block(self.ci, "fmt")), ["bash scripts/ci/lint.sh format"])
        self.assertEqual(run_lines(job_block(self.ci, "clippy")), ["bash scripts/ci/lint.sh clippy"])

    def test_no_other_ci_job_runs_the_lint_command_lines_any_more(self):
        # (the wasm example's own `cargo fmt --manifest-path ...` is another job)
        for line in self.ci.splitlines():
            if re.match(r"^\s*(- )?run:", line):
                self.assertNotRegex(line, r"cargo (fmt --all|clippy)", line)

    def test_the_toolchain_cache_and_checkout_pins_of_the_proof_equal_ci(self):
        fmt, clippy = (uses_lines(job_block(self.ci, j)) for j in ("fmt", "clippy"))
        checkout, toolchain = fmt[0], fmt[1]
        cache = clippy[2]
        self.assertTrue(toolchain.startswith("dtolnay/rust-toolchain@"))
        self.assertTrue(cache.startswith("Swatinem/rust-cache@"))
        for pin in (checkout, toolchain, cache):
            self.assertIn(f"- uses: {pin}", self.proof)
        self.assertEqual(self.proof.count(f"- uses: {checkout}"), 2)

    def test_the_proof_has_one_job_with_a_matrix_of_the_two_modes_and_their_components(self):
        self.assertRegex(self.proof, r"mode: format\s*\n\s*components: rustfmt")
        self.assertRegex(self.proof, r"mode: clippy\s*\n\s*components: clippy")
        self.assertIn("components: ${{ matrix.components }}", self.proof)
        self.assertIn("../trusted/scripts/ci/lint.sh ${MODE}", self.proof.replace('"', ""))

    def test_the_proof_can_neither_write_nor_read_secrets_nor_save_a_cache(self):
        self.assertNotIn("secrets.", self.proof)
        self.assertRegex(self.proof, r"(?m)^permissions:\n  contents: read\n")
        self.assertEqual(self.proof.count("persist-credentials: false"), 2)
        self.assertIn("save-if: false", self.proof)
        self.assertRegex(self.proof, r"(?m)^on:\n  workflow_dispatch:")
        self.assertNotRegex(self.proof, r"(?m)^  (push|pull_request|schedule):")

    def test_the_proof_says_it_is_advisory_and_refuses_a_non_default_ref(self):
        self.assertRegex(self.proof, r"(?m)^name: Lint proof \(advisory, not a required check\)")
        self.assertIn("refs/heads/${DEFAULT_BRANCH}", self.proof)

    def test_a_pr_that_changes_the_lint_commands_fails_the_proof(self):
        self.assertIn("cmp -s trusted/scripts/ci/lint.sh candidate/scripts/ci/lint.sh", self.proof)
        self.assertIn("cannot vouch", self.proof)

    def test_the_proof_prints_the_candidate_sha_and_its_tree(self):
        self.assertIn("rev-parse HEAD^{tree}", self.proof)


if __name__ == "__main__":
    unittest.main()
