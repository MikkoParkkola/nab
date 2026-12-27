#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
# nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.

"""Self-test of check_feature_tests.py: each case builds a small repository in a
temporary directory (a workflow, a tests/ tree, a feature table) and runs the
checker on it. A complete one passes; every way a green could hide a dark test
fails: no row, a row for another target, a build-only or --no-run line, a
comment or an echo, a split required-features set, a stale excuse, and the
guards against reading nothing."""

import io
import json
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import check_feature_tests as checker  # noqa: E402

FEATURES = {
    "default": ["cli"], "cli": [], "pdf": [], "browser": ["chromiumoxide"],
    "chromiumoxide": [], "task": [], "analyze": [], "sherpa": ["analyze"],
    "bench-offline": [],
}
HEADER = "jobs:\n  test:\n    strategy:\n      matrix:\n        include:\n"
SCRIPT = (
    "cargo test --locked --features bench-offline --no-run --message-format=json "
    '>"${work}/build.json"\n'
    'run_as_user timeout --kill-after=30 "${limit}" "${bin}" </dev/null\n'
)


def row(command, name="r"):
    return f"          - name: {name}\n            command: {command}\n"


def run_case(tests, workflow, features=None, targets=None, script=SCRIPT,
             excuses=None, uncovered=()):
    """(exit code or SystemExit text, printed text) of one fixture repository.
    Every optional feature gets a `--lib` row of its own (it enables the feature
    and selects no test file), except those named in `uncovered`, so rule B is
    met unless a case is about it."""
    features = features or FEATURES
    default = checker.closure(features.get("default", []), features)
    workflow += "".join(
        row(f"cargo test --features {f} --lib", f"cover-{f}")
        for f in features
        if f not in default and f != "default" and f not in uncovered
    )
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        (root / "Cargo.toml").write_text("")
        (root / ".github/workflows").mkdir(parents=True)
        (root / ".github/workflows/ci.yml").write_text(workflow)
        (root / "scripts/ci").mkdir(parents=True)
        (root / "scripts/ci/hermetic-namespace.sh").write_text(script)
        for name, text in tests.items():
            path = root / "tests" / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(text)
        (root / "tests").mkdir(exist_ok=True)
        pkg = {"name": "nab", "manifest_path": str(root / "Cargo.toml"),
               "features": features or FEATURES,
               "targets": [{"kind": ["test"], "name": n, "required-features": r}
                           for n, r in (targets or {}).items()]}
        meta = root / "meta.json"
        meta.write_text(json.dumps({"packages": [pkg]}))
        out = io.StringIO()
        with redirect_stdout(out), mock.patch.object(checker, "EXCUSES", excuses or {}):
            try:
                code = checker.main(["--root", str(root), "--metadata", str(meta)])
            except SystemExit as exit_:
                code = str(exit_)
        return code, out.getvalue()


PDF = {"pdf_tests.rs": '#![cfg(feature = "pdf")]\n#[test] fn a() {}\n'}
BASE = row("cargo test --locked")


class Checker(unittest.TestCase):
    def passes(self, *args, **kwargs):
        code, out = run_case(*args, **kwargs)
        self.assertEqual(code, 0, out)

    def fails(self, expect, *args, **kwargs):
        code, out = run_case(*args, **kwargs)
        self.assertNotEqual(code, 0, out)
        self.assertIn(expect, f"{code}{out}")

    def test_a_gated_file_with_a_row_passes(self):
        self.passes(PDF, HEADER + BASE + row("cargo test --features pdf --test pdf_tests"),
                    features={**FEATURES})

    def test_a_gated_file_with_no_row_fails_naming_file_and_feature(self):
        self.fails("tests/pdf_tests.rs", PDF, HEADER + BASE)
        self.fails("pdf", PDF, HEADER + BASE)

    def test_a_row_that_selects_another_target_fails(self):
        self.fails("tests/pdf_tests.rs", PDF,
                   HEADER + BASE + row("cargo test --features pdf --test other"))

    def test_a_build_line_is_not_a_row(self):
        self.fails("tests/pdf_tests.rs", PDF,
                   HEADER + BASE + row("cargo build --features pdf"))

    def test_a_no_run_line_is_not_a_row(self):
        self.fails("tests/pdf_tests.rs", PDF,
                   HEADER + BASE + row("cargo test --features pdf --no-run"))

    def test_a_comment_or_an_echo_is_not_a_row(self):
        text = HEADER + BASE + "          # cargo test --features pdf --test pdf_tests\n"
        self.fails("tests/pdf_tests.rs", PDF, text)
        echo = HEADER + BASE + row("echo cargo test --features pdf --test pdf_tests")
        self.fails("tests/pdf_tests.rs", PDF, echo)

    def test_a_row_for_another_package_is_not_a_row(self):
        self.fails("tests/pdf_tests.rs", PDF,
                   HEADER + BASE + row("cargo test --features pdf -p other-crate"))

    def test_a_feature_row_covers_what_the_feature_enables(self):
        tests = {"t.rs": '#![cfg(feature = "analyze")]\n'}
        self.passes(tests, HEADER + BASE + row("cargo test --features sherpa"))
        self.fails("tests/t.rs", tests, HEADER + BASE)

    def test_no_default_features_removes_the_default_set(self):
        tests = {"t.rs": '#![cfg(feature = "cli")]\n'}
        self.passes(tests, HEADER + BASE, features={**FEATURES, "task": []})
        self.fails("tests/t.rs", tests,
                   HEADER + row("cargo test --no-default-features --features task"))

    def test_a_negated_gate_needs_no_row(self):
        # t.rs runs without pdf; g.rs keeps the "reads nothing" guard quiet.
        tests = {"t.rs": '#![cfg(not(feature = "pdf"))]\n', "g.rs": '#![cfg(feature = "task")]\n'}
        flow = HEADER + BASE + row("cargo test --features task --test g")
        self.passes(tests, flow, uncovered=("pdf",), excuses={("feature", "pdf"): "x"})

    def test_a_compound_gate_names_its_feature(self):
        tests = {"t.rs": '#[cfg(all(feature = "browser", unix))]\nfn f() {}\n'}
        self.fails("tests/t.rs", tests, HEADER + BASE)
        self.passes(tests, HEADER + BASE + row("cargo test --features browser"))

    def test_an_any_gate_needs_a_row_that_turns_one_branch_on(self):
        tests = {"t.rs": '#[cfg(any(feature = "pdf", feature = "task"))]\nfn f() {}\n'}
        self.fails("tests/t.rs", tests, HEADER + BASE)
        self.passes(tests, HEADER + BASE + row("cargo test --features pdf"))

    def test_a_gate_with_a_negated_feature_needs_a_row_that_keeps_it_off(self):
        tests = {"t.rs": '#![cfg(all(feature = "pdf", not(feature = "task")))]\n'}
        both = row("cargo test --features pdf,task")
        self.fails("tests/t.rs", tests, HEADER + BASE + both)
        self.passes(tests, HEADER + BASE + both + row("cargo test --features pdf"))

    def test_a_gate_in_a_comment_or_a_string_is_not_a_gate(self):
        tests = {"t.rs": '// #[cfg(feature = "pdf")]\n/* #![cfg(feature = "pdf")] */\n'
                         'const S: &str = "#[cfg(feature = \\"pdf\\")]";\n',
                 "g.rs": '#[ cfg ( feature = "task" ) ]\nfn f() {}\n'}
        self.passes(tests, HEADER + BASE + row("cargo test --features task"))
        self.fails("tests/g.rs", tests, HEADER + BASE)

    def test_a_row_with_an_environment_prefix_or_a_trailing_comment(self):
        env = row("FOO=1 BAR=x cargo test --features pdf --test pdf_tests")
        self.passes(PDF, HEADER + BASE + env)
        echo = row("FOO=1 echo cargo test --features pdf --test pdf_tests")
        self.fails("tests/pdf_tests.rs", PDF, HEADER + BASE + echo)
        late = row("cargo test --lib # --features pdf --test pdf_tests")
        self.fails("tests/pdf_tests.rs", PDF, HEADER + BASE + late)

    def test_cargo_spellings_are_normalised(self):
        for spelling in ("--features=pdf --test=pdf_tests", "-Fpdf --test pdf_tests",
                         '--features "pdf task" --test pdf_tests',
                         "--features pdf --tests", "--features pdf --all-targets"):
            self.passes(PDF, HEADER + BASE + row(f"cargo test {spelling}"))
        for spelling in ("--features pdf --test=other", "--features pdf --examples",
                         "--features pdf -- --list", "--features pdf -- --ignored",
                         "--features pdf --manifest-path other/Cargo.toml",
                         "--package=other --features pdf"):
            self.fails("tests/pdf_tests.rs", PDF, HEADER + BASE + row(f"cargo test {spelling}"))

    def test_a_later_command_of_a_chain_is_still_a_row(self):
        chain = row("cargo build --features pdf && cargo test --features pdf --test pdf_tests")
        self.passes(PDF, HEADER + BASE + chain)

    def test_a_double_quoted_yaml_command_is_decoded(self):
        self.passes(PDF, HEADER + BASE +
                    row('"cargo test --features pdf --test pdf_tests"'))

    def test_a_shell_continuation_in_a_literal_block_is_one_command(self):
        block = ("    steps:\n      - run: |\n          cargo test --features pdf \\\n"
                 "            --test pdf_tests\n")
        self.passes(PDF, block + HEADER + BASE)

    def test_a_default_feature_gate_is_met_by_a_default_row(self):
        tests = {"t.rs": '#![cfg(feature = "default")]\n'}
        self.passes(tests, HEADER + BASE)

    def test_a_split_required_features_set_fails_and_one_row_passes(self):
        tests = {"t.rs": "#[test] fn a() {}\n"}
        needs = {"t": ["pdf", "browser"]}
        split = row("cargo test --features pdf --test t") + \
            row("cargo test --features browser --test t")
        self.fails("tests/t.rs", tests, HEADER + BASE + split, targets=needs)
        both = row("cargo test --features pdf,browser --test t")
        # a file with a required set but no cfg gate is not a gated file, so one
        # gate keeps the zero guard quiet
        tests = {"t.rs": "#[test] fn a() {}\n", "g.rs": '#![cfg(feature = "task")]\n'}
        self.passes(tests, HEADER + BASE + both + row("cargo test --features task --test g"),
                    targets=needs)

    def test_a_script_row_counts_with_its_features(self):
        tests = {"t.rs": "#[test] fn a() {}\n", "g.rs": '#![cfg(feature = "task")]\n'}
        needs = {"t": ["bench-offline"]}
        flow = HEADER + BASE + row("bash scripts/ci/hermetic-namespace.sh") + \
            row("cargo test --features task --test g")
        self.passes(tests, flow, targets=needs)
        self.fails("tests/t.rs", tests, HEADER + BASE + row("cargo test --features task --test g"),
                   targets=needs)

    def test_a_script_that_lost_its_feature_fails_loudly(self):
        tests = {"g.rs": '#![cfg(feature = "task")]\n'}
        flow = HEADER + BASE + row("bash scripts/ci/hermetic-namespace.sh")
        self.fails("no longer holds", tests, flow, script="cargo test --no-run\n")

    def test_the_counted_and_exact_wrappers_are_rows(self):
        counted = row("bash scripts/ci/run_counted_test.sh --min 3 -- "
                      "cargo test --locked --features pdf --test pdf_tests")
        self.passes(PDF, HEADER + BASE + counted)
        exact = row("bash scripts/ci/run_exact_test.sh some::test --locked "
                    "--features pdf --test pdf_tests")
        self.passes(PDF, HEADER + BASE + exact)

    def test_a_folded_command_over_several_lines_is_one_row(self):
        folded = ("          - name: f\n            command: >-\n"
                  "              cargo test --locked --features pdf\n"
                  "              --test pdf_tests\n")
        self.passes(PDF, HEADER + BASE + folded)

    def test_a_literal_block_run_step_is_read_line_by_line(self):
        block = ("    steps:\n      - name: s\n        run: |\n"
                 "          echo hello\n          cargo test --features pdf --test pdf_tests\n")
        self.passes(PDF, block + HEADER + BASE)

    def test_a_module_of_a_subdirectory_counts_for_the_file_that_pulls_it_in(self):
        tests = {"m.rs": '#[path = "sub/x.rs"]\nmod x;\n',
                 "sub/x.rs": '#[cfg(feature = "task")]\nfn f() {}\n'}
        self.fails("tests/m.rs", tests, HEADER + BASE)
        self.passes(tests, HEADER + BASE + row("cargo test --features task --test m"))

    def test_a_gate_in_a_subdirectory_nobody_pulls_in_fails(self):
        tests = {"sub/x.rs": '#[cfg(feature = "task")]\nfn f() {}\n'}
        self.fails("pulls it in", tests, HEADER + BASE)

    def test_a_gate_on_an_unknown_feature_fails(self):
        tests = {"t.rs": '#![cfg(feature = "tsak")]\n'}
        self.fails("unknown feature", tests, HEADER + BASE)

    def test_an_optional_feature_no_row_enables_fails_and_an_excuse_passes(self):
        tests = PDF
        flow = HEADER + BASE + row("cargo test --features pdf --test pdf_tests")
        self.fails("feature task", tests, flow, uncovered=("task",))
        excuse = {("feature", "task"): "no test needs it"}
        self.passes(tests, flow, uncovered=("task",), excuses=excuse)

    def test_an_excuse_that_is_not_needed_any_more_fails(self):
        flow = HEADER + BASE + row("cargo test --features pdf --test pdf_tests")
        stale = {("feature", "pdf"): "old reason", ("file", "tests/gone.rs"): "old"}
        self.fails("not needed any more", PDF, flow, excuses=stale)

    def test_a_file_excuse_covers_a_dark_file(self):
        excuse = {("file", "tests/pdf_tests.rs"): "ignored; needs a service"}
        self.passes(PDF, HEADER + BASE, excuses=excuse)

    def test_stacked_attributes_need_one_row_that_turns_all_of_them_on(self):
        tests = {"t.rs": '#[cfg(feature = "pdf")]\n#[test]\n#[cfg(feature = "task")]\nfn f() {}\n'}
        split = row("cargo test --features pdf --test t") + row("cargo test --features task --test t")
        self.fails("tests/t.rs", tests, HEADER + BASE + split)
        self.passes(tests, HEADER + BASE + row("cargo test --features pdf,task --test t"))

    def test_an_inner_gate_joins_the_item_gates_of_its_file(self):
        tests = {"t.rs": '#![cfg(feature = "pdf")]\n#[cfg(feature = "task")]\nfn f() {}\n'}
        split = row("cargo test --features pdf --test t") + row("cargo test --features task --test t")
        self.fails("tests/t.rs", tests, HEADER + BASE + split)
        self.passes(tests, HEADER + BASE + row("cargo test --features pdf,task --test t"))

    def test_two_separate_gates_in_one_file_may_run_in_two_rows(self):
        tests = {"t.rs": '#[cfg(feature = "pdf")]\nfn a() {}\n\nfn b() {}\n#[cfg(feature = "task")]\nfn c() {}\n'}
        split = row("cargo test --features pdf --test t") + row("cargo test --features task --test t")
        self.passes(tests, HEADER + BASE + split)

    def test_a_cargo_text_inside_quotes_or_a_comment_is_not_a_row(self):
        quoted = row('echo "x && cargo test --features pdf --test pdf_tests"')
        self.fails("tests/pdf_tests.rs", PDF, HEADER + BASE + quoted)
        commented = row("cargo test --lib # && cargo test --features pdf --test pdf_tests")
        self.fails("tests/pdf_tests.rs", PDF, HEADER + BASE + commented)

    def test_a_comment_inside_a_gate_is_not_part_of_it(self):
        tests = {"t.rs": '#[cfg(all(feature = "pdf", /* feature = "task" */ unix))]\nfn f() {}\n'}
        self.passes(tests, HEADER + BASE + row("cargo test --features pdf --test t"))

    def test_a_target_feature_gate_is_not_a_cargo_feature_gate(self):
        tests = {"t.rs": '#[cfg(target_feature = "avx")]\nfn f() {}\n'}
        self.fails("no gated test target", tests, HEADER + BASE)

    def test_a_module_reached_by_two_targets_is_judged_for_both(self):
        tests = {"a.rs": '#[path = "sub/x.rs"]\nmod x;\n', "b.rs": "mod sub;\n",
                 "sub/x.rs": '#[cfg(feature = "task")]\nfn f() {}\n'}
        only_a = row("cargo test --features task --test a")
        self.fails("tests/b.rs", tests, HEADER + BASE + only_a)

    def test_an_escaped_quote_does_not_open_a_quoted_string(self):
        inside = row(r'echo "a \" b && cargo test --features pdf --test pdf_tests"')
        self.fails("tests/pdf_tests.rs", PDF, HEADER + BASE + inside)
        after = row(r"echo \" && cargo test --features pdf --test pdf_tests")
        self.passes(PDF, HEADER + BASE + after)

    def test_a_hermetic_build_line_with_extra_arguments_is_not_the_row(self):
        narrowed = SCRIPT.replace("--message-format=json ",
                                  "--message-format=json --test bench_hermetic ")
        tests = {"g.rs": '#![cfg(feature = "task")]\n'}
        flow = HEADER + BASE + row("bash scripts/ci/hermetic-namespace.sh")
        self.fails("no longer holds", tests, flow, script=narrowed)

    def test_a_comment_inside_an_attribute_does_not_split_stacked_gates(self):
        tests = {"t.rs": '#[cfg(feature = "pdf") /* note */]\n#[cfg(feature = "task")]\nfn f() {}\n'}
        split = row("cargo test --features pdf --test t") + row("cargo test --features task --test t")
        self.fails("tests/t.rs", tests, HEADER + BASE + split)

    def test_an_inner_gate_of_an_inline_module_is_its_own_gate(self):
        tests = {"t.rs": 'mod m {\n    #![cfg(feature = "pdf")]\n}\n#[cfg(feature = "task")]\nfn b() {}\n'}
        split = row("cargo test --features pdf --test t") + row("cargo test --features task --test t")
        self.passes(tests, HEADER + BASE + split)

    def test_an_inline_module_of_the_same_name_is_not_an_owner(self):
        tests = {"a.rs": '#[path = "sub/x.rs"]\nmod x;\n', "b.rs": "mod sub { }\n",
                 "sub/x.rs": '#[cfg(feature = "task")]\nfn f() {}\n'}
        self.passes(tests, HEADER + BASE + row("cargo test --features task --test a"))

    def test_a_nested_block_comment_hides_a_gate_to_its_outer_end(self):
        tests = {"t.rs": '/* outer /* inner */ #[cfg(feature = "pdf")] */\nfn f() {}\n',
                 "g.rs": '#![cfg(feature = "task")]\n'}
        self.passes(tests, HEADER + BASE + row("cargo test --features task --test g"))

    def test_input_the_reader_cannot_parse_fails_naming_the_file_and_line(self):
        # A command with an unbalanced quote: the check stops, it does not skip.
        broken = HEADER + BASE + row('echo "unterminated cargo test --features pdf')
        self.fails("ci.yml:", PDF, broken)
        self.fails("cannot read this command", PDF, broken)
        # A cfg attribute it cannot read: unbalanced, empty, or with a stray token.
        for source in ('#[cfg(all(feature = "pdf"]\nfn f() {}\n',
                       '\n#[cfg(feature = )]\nfn f() {}\n',
                       '#[cfg(feature = "pdf" feature = "task")]\nfn f() {}\n'):
            code, out = run_case({"t.rs": source}, HEADER + BASE)
            self.assertNotEqual(code, 0, source)
            self.assertIn("tests/t.rs:", f"{code}{out}", source)

    def test_reading_nothing_fails(self):
        self.fails("error: no test row found", PDF, "name: CI\njobs: {}\n",
                   uncovered=tuple(FEATURES))
        self.fails("no test file", {}, HEADER + BASE)
        self.fails("no gated test target", {"t.rs": "fn a() {}\n"}, HEADER + BASE)


if __name__ == "__main__":
    unittest.main()
