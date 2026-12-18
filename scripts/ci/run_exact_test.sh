#!/usr/bin/env bash
# Runs one test by its exact name and proves that it ran and passed (MIK-11224).
#
#   run_exact_test.sh <full test name> <cargo test arguments before --> ...
#
# cargo exits 0 when a filter matches no test, and the terse formatter prints
# a dot instead of the name, so the exit status alone proves nothing. This
# wrapper uses the pretty formatter, keeps cargo's exit status, and then
# requires the named line "test <name> ... ok" and the summary of exactly one
# passed test. The runner defaults to cargo; NAB_TEST_RUNNER replaces it (the
# self-test in gate_test.sh uses a fake one).
set -euo pipefail

name="${1:?usage: run_exact_test.sh <full test name> [cargo test args]}"
shift
runner="${NAB_TEST_RUNNER:-cargo}"
out="$(mktemp)"
trap 'rm -f "${out}"' EXIT

set +e
"${runner}" test "$@" -- --ignored --exact "${name}" --test-threads=1 2>&1 | tee "${out}"
status="${PIPESTATUS[0]}"
set -e
if [ "${status}" -ne 0 ]; then
  echo "::error::the test run exited ${status}"
  exit "${status}"
fi
grep -F -e "test ${name} ... ok" "${out}" >/dev/null ||
  { echo "::error::the line 'test ${name} ... ok' is missing: the test did not run, or did not pass"; exit 1; }
grep -F -e "test result: ok. 1 passed" "${out}" >/dev/null ||
  { echo "::error::the summary is not exactly one passed test"; exit 1; }
echo "ran and passed: ${name}"
