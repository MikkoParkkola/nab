#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
# nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.

"""Self-test of red_proof_decide.py: a green only when every expected test fails
by panic, and a red for every other way a run can end."""

import io
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import red_proof_decide as rp  # noqa: E402

SHA = "a" * 40


def binary(header, tests, failed=(), panics=None, summary=True):
    """The libtest output of one binary: `tests` is {name: state}."""
    lines = [f"     Running {header}", "", f"running {len(tests)} tests"]
    lines += [f"test {name} ... {state}" for name, state in tests.items()]
    if failed:
        lines += ["", "failures:", ""]
        for name in failed:
            message = (panics or {}).get(name, f"thread '{name}' panicked at src/x.rs:1:1:")
            lines += [f"---- {name} stdout ----", message, "boom", ""]
        lines += ["failures:"] + [f"    {name}" for name in failed]
    if summary:
        count = sum(1 for s in tests.values() if s == "FAILED")
        lines += ["", f"test result: {'FAILED' if count else 'ok'}. "
                  f"{len(tests) - count} passed; {count} failed; 0 ignored; 0 measured"]
    return "\n".join(lines) + "\n"


def run(expected, log, build_rc=0, run_rc=101, **env):
    """(exit code, printed text) of one decision."""
    with tempfile.TemporaryDirectory() as tmp:
        path = Path(tmp) / "log.txt"
        path.write_text(log)
        values = {"RP_SHA": SHA, "RP_FEATURES": "pdf", "RP_TARGET": "lib",
                  "RP_EXPECTED": "\n".join(expected), "RP_BUILD_RC": str(build_rc),
                  "RP_RUN_RC": str(run_rc), "RP_LOG": str(path)}
        values.update(env)
        out = io.StringIO()
        return rp.main(values, out), out.getvalue()


ONE = binary("unittests src/lib.rs (target/debug/deps/nab-1)",
             {"a::red": "FAILED", "a::fine": "ok"}, failed=["a::red"])

FIXTURES = Path(__file__).resolve().parent / "red_proof_fixtures"
# The four tests that failed in the real log of PR 681.
REAL_FOUR = [f"http_client::tests::{name}" for name in (
    "a_loggable_url_is_its_origin_or_a_placeholder",
    "a_request_span_has_the_origin_of_its_url_only",
    "the_invalid_url_error_does_not_repeat_the_argument",
    "the_response_line_does_not_carry_the_content_encoding_value")]


def real(name):
    """A log captured from a real CI run; <ESC> is the escape character."""
    return (FIXTURES / name).read_text().replace("<ESC>", "\x1b")


class Decide(unittest.TestCase):
    def passes(self, *args, **kwargs):
        code, out = run(*args, **kwargs)
        self.assertEqual(code, 0, out)
        return out

    def fails(self, expect, *args, **kwargs):
        code, out = run(*args, **kwargs)
        self.assertEqual(code, 1, out)
        self.assertTrue(out.startswith("fail: "), out)
        self.assertIn(expect, out)
        self.assertEqual(len(out.strip().splitlines()), 1, out)

    def test_every_expected_test_failing_is_ok_and_prints_its_panic(self):
        out = self.passes(["a::red"], ONE)
        self.assertIn("a::red: thread 'a::red' panicked at", out)

    def test_an_expected_test_that_passes_fails(self):
        log = binary("unittests src/lib.rs (x)", {"a::red": "ok", "b": "FAILED"}, ["b"])
        self.fails("did not fail", ["a::red", "b"], log)

    def test_an_unexpected_failure_fails(self):
        log = binary("unittests src/lib.rs (x)",
                     {"a::red": "FAILED", "other": "FAILED"}, ["a::red", "other"])
        self.fails("unexpected failure: other", ["a::red"], log)

    def test_a_compile_error_fails(self):
        self.fails("did not compile", ["a::red"], "error[E0308]: mismatched types\n",
                   build_rc=101, run_rc=0)

    def test_zero_tests_fails(self):
        log = binary("unittests src/lib.rs (x)", {})
        self.fails("zero tests ran", ["a::red"], log, run_rc=0)

    def test_a_name_that_matches_nothing_fails(self):
        self.fails("matches no test", ["a::typo"], ONE)

    def test_an_ignored_expected_test_fails(self):
        log = binary("unittests src/lib.rs (x)", {"a::red": "ignored", "b": "ok"})
        self.fails("did not fail (it was ignored)", ["a::red"], log, run_rc=0)

    def test_a_prefix_of_another_name_is_not_a_match(self):
        log = binary("unittests src/lib.rs (x)", {"a::red_more": "FAILED"}, ["a::red_more"])
        self.fails("matches no test", ["a::red"], log)

    def test_a_binary_without_a_result_line_fails(self):
        log = ONE + binary("tests/t.rs (y)", {"z": "ok"}, summary=False)
        self.fails("printed no result line", ["a::red"], log)

    def test_a_clean_binary_next_to_the_failing_one_is_ok(self):
        log = binary("tests/clean.rs (y)", {"z": "ok"}) + ONE
        self.passes(["a::red"], log)

    def test_the_same_name_in_two_binaries_is_ambiguous(self):
        other = binary("tests/t.rs (y)", {"a::red": "FAILED"}, ["a::red"])
        self.fails("ambiguous", ["a::red"], ONE + other)

    def test_a_failure_without_a_panic_message_fails(self):
        log = binary("unittests src/lib.rs (x)", {"a::red": "FAILED"}, ["a::red"],
                     panics={"a::red": "killed by signal"})
        self.fails("no panic message", ["a::red"], log)

    def test_cargo_exiting_zero_or_another_status_fails(self):
        self.fails("not 101", ["a::red"], ONE, run_rc=0)
        self.fails("not 101", ["a::red"], ONE, run_rc=2)

    def test_counts_that_disagree_with_the_lines_fail(self):
        log = ONE.replace("1 failed", "0 failed")
        self.fails("disagree", ["a::red"], log)

    def test_a_result_looking_line_in_a_failure_block_is_not_read(self):
        forged = ONE.replace("boom", "test a::fine ... FAILED")
        self.passes(["a::red"], forged)
        later = ONE.replace("boom\n", "boom\n\ntest a::fine ... FAILED\n")
        self.passes(["a::red"], later)

    def test_invalid_inputs_fail_before_anything_is_read(self):
        for key, value in (("RP_SHA", "main"), ("RP_SHA", "A" * 40),
                           ("RP_FEATURES", "pdf,--config"), ("RP_FEATURES", "pdf;rm"),
                           ("RP_TARGET", "all"), ("RP_TARGET", "test:a b"),
                           ("RP_TARGET", "bin:../x"), ("RP_EXPECTED", "a b"),
                           ("RP_EXPECTED", "a\na"), ("RP_EXPECTED", ""),
                           ("RP_BUILD_RC", "x")):
            code, out = run(["a::red"], ONE, **{key: value})
            self.assertEqual(code, 1, (key, value, out))

    def test_the_panic_message_and_values_are_printed(self):
        log = binary("unittests src/lib.rs (x)", {"a::red": "FAILED"}, ["a::red"]).replace(
            "boom", "assertion `left == right` failed\n  left: 1\n right: 2")
        out = self.passes(["a::red"], log)
        self.assertIn("assertion `left == right` failed | left: 1 | right: 2", out)

    def test_a_should_panic_label_does_not_hide_the_test(self):
        log = binary("unittests src/lib.rs (x)", {"a::red - should panic": "FAILED"},
                     ["a::red"])
        self.passes(["a::red"], log)

    def test_a_running_line_inside_a_failure_block_starts_no_binary(self):
        log = ONE.replace("boom", "     Running something (x)")
        self.passes(["a::red"], log)

    def test_a_crashed_binary_before_the_next_one_is_still_seen(self):
        crashed = binary("tests/a.rs (y)", {"z": "ok"}, summary=False)
        self.fails("printed no result line", ["a::red"], crashed + ONE)

    def test_underscore_features_and_unicode_names_are_valid(self):
        log = binary("unittests src/lib.rs (x)", {"a::größe": "FAILED"}, ["a::größe"])
        self.passes(["a::größe"], log, RP_FEATURES="pdf,wasm_providers")

    def test_a_real_log_with_all_expected_tests_failing_is_ok(self):
        out = self.passes(REAL_FOUR, real("real_four_failures.log"), RP_FEATURES="")
        self.assertIn("assertion `left == right` failed", out)
        self.assertIn("Invalid URL", out)

    def test_a_real_log_with_an_unexpected_failure_fails(self):
        self.fails("unexpected failure: http_client::tests::the_response_line",
                   REAL_FOUR[:3], real("real_four_failures.log"))

    def test_a_real_compile_error_log_fails(self):
        self.fails("did not compile", REAL_FOUR, real("real_compile_error.log"),
                   build_rc=101)

    def test_a_nested_failures_line_in_captured_output_does_not_end_the_block(self):
        # A test that runs a subprocess whose own libtest output is captured: its
        # "failures:" header and its "Running" line are text of the outer block,
        # printed before the outer panic.
        inner = ("     Running inner (x)\nfailures:\n    inner::name\n"
                 "test result: FAILED. 5 passed; 7 failed; 0 ignored")
        log = binary("unittests src/lib.rs (x)", {"a::red": "FAILED"}, ["a::red"]).replace(
            "---- a::red stdout ----\n", f"---- a::red stdout ----\n{inner}\n")
        out = self.passes(["a::red"], log)
        self.assertIn("a::red: thread 'a::red' panicked at", out)
        self.passes(["a::red"], log + binary("tests/clean.rs (y)", {"z": "ok"}))

    def test_a_nested_transcript_with_its_own_block_header_keeps_the_outer_panic(self):
        # The nested run prints a header and a panic of its own BEFORE the outer
        # panic; the inner names are not tests of this binary.
        inner = ("---- inner::test stdout ----\n"
                 "thread 'inner::test' panicked at inner.rs:1:1:\n"
                 "inner message\n"
                 "failures:\n    inner::test")
        log = binary("unittests src/lib.rs (x)", {"a::red": "FAILED"}, ["a::red"]).replace(
            "---- a::red stdout ----\n", f"---- a::red stdout ----\n{inner}\n")
        out = self.passes(["a::red"], log)
        self.assertIn("a::red: thread 'a::red' panicked at src/x.rs", out)
        self.assertNotIn("inner message", out.split("a::red:")[1].split("\n")[0])

    def test_a_nested_list_naming_only_some_of_the_failures_does_not_close_the_block(self):
        log = binary("unittests src/lib.rs (x)", {"a::red": "FAILED", "b::red": "FAILED"},
                     ["a::red", "b::red"]).replace(
            "---- a::red stdout ----\n",
            "---- a::red stdout ----\nfailures:\n    b::red\ntext after the nested list\n")
        out = self.passes(["a::red", "b::red"], log)
        self.assertIn("a::red: thread 'a::red' panicked at", out)

    def test_the_same_failure_header_twice_is_ambiguous(self):
        # A nested run with a test of that very name: which panic is the outer one?
        twice = ONE.replace("failures:\n    a::red",
                            "---- a::red stdout ----\nthread 'a::red' panicked at inner.rs:2:2:\nfailures:\n    a::red")
        self.fails("ambiguous", ["a::red"], twice)

    def test_two_panic_lines_of_the_same_thread_are_ambiguous(self):
        twice = ONE.replace("boom", "thread 'a::red' panicked at src/y.rs:9:9:\nboom")
        self.fails("ambiguous", ["a::red"], twice)

    def test_a_process_that_crashed_after_its_summary_fails(self):
        for tail in ("Caused by:\n  process didn't exit successfully: `deps/nab-1` (signal: 11, SIGSEGV)\n",
                     "Caused by:\n  process didn't exit successfully: `deps/nab-1` (exit status: 134)\n"):
            self.fails("did not exit normally", ["a::red"], ONE + tail)
        ok = "Caused by:\n  process didn't exit successfully: `deps/nab-1` (exit status: 101)\n"
        self.passes(["a::red"], ONE + ok)

    def test_a_panic_message_that_starts_with_a_blank_line_is_printed(self):
        log = binary("unittests src/lib.rs (x)", {"a::red": "FAILED"}, ["a::red"]).replace(
            "boom", "\nthe message after a blank line")
        out = self.passes(["a::red"], log)
        self.assertIn("the message after a blank line", out)

    def test_the_workflow_prints_its_ref_and_the_verifier_sha_and_pins_the_colour(self):
        text = (Path(__file__).resolve().parents[2] / ".github/workflows/red-proof.yml").read_text()
        self.assertIn("github.workflow_ref", text)
        self.assertIn("rev-parse HEAD", text)
        self.assertIn("CARGO_TERM_COLOR: never", text)

    def test_the_acceptance_rule_is_in_the_workflow_and_in_the_lanes_doc(self):
        root = Path(__file__).resolve().parents[2]
        for path in (".github/workflows/red-proof.yml", "docs/ci-red-proof.md"):
            text = " ".join((root / path).read_text().split())
            self.assertIn("counts as a red proof only when", text, path)
            self.assertIn("refs/heads/main", text, path)

    def test_a_log_with_no_test_binary_fails(self):
        self.fails("no test binary ran", ["a::red"], "something else entirely\n")

    def test_an_expected_name_listed_twice_fails(self):
        self.fails("twice", ["a::red", "a::red"], ONE)

    def test_a_missing_log_fails_with_a_reason(self):
        code, out = run(["a::red"], ONE, RP_LOG="/nonexistent/log.txt")
        self.assertEqual(code, 1)
        self.assertIn("cannot be read", out)


if __name__ == "__main__":
    unittest.main()
