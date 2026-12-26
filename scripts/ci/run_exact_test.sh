#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
# nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.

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
# Best-effort on purpose: a sample file that cannot be made or read must not
# turn a good run into a bad one (MIK-11487).
timing="$(mktemp 2>/dev/null || true)"
trap 'rm -f "${out}" "${timing}"' EXIT

# The test launcher appends one NAB_CHROME_START record per ready start to the
# file named by NAB_CHROME_TIMING_LOG. It is a file and not stderr because the
# pretty formatter prints "test NAME ... " first and "ok" later, and a record
# on the merged stream would land between the two. Whole records are replayed
# to the job log after the run, pass or fail; the checks below read only cargo's
# output.
if [ -n "${timing}" ]; then
  export NAB_CHROME_TIMING_LOG="${timing}"
else
  unset NAB_CHROME_TIMING_LOG
  echo "note: no timing file could be created; this run reports no start samples" >&2
fi
set +e
"${runner}" test "$@" -- --ignored --exact "${name}" --test-threads=1 2>&1 | tee "${out}"
status="${PIPESTATUS[0]}"
set -e
if [ -n "${timing}" ]; then
  replay_rc=0
  grep -E '^NAB_CHROME_START attempt=[0-9]+ t_port_ms=[0-9]+ t_connect_ms=[0-9]+$' "${timing}" 2>/dev/null || replay_rc=$?
  if [ "${replay_rc}" -gt 1 ]; then
    echo "note: the timing samples could not be read" >&2
  fi
fi
if [ "${status}" -ne 0 ]; then
  echo "::error::the test run exited ${status}"
  exit "${status}"
fi
grep -F -e "test ${name} ... ok" "${out}" >/dev/null ||
  { echo "::error::the line 'test ${name} ... ok' is missing: the test did not run, or did not pass"; exit 1; }
grep -F -e "test result: ok. 1 passed" "${out}" >/dev/null ||
  { echo "::error::the summary is not exactly one passed test"; exit 1; }
echo "ran and passed: ${name}"
