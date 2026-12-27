#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
# nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.

# Run a cargo test command and fail unless it ran the tests it should have.
#
#   run_counted_test.sh --min N -- cargo test <cargo arguments>
#
# `cargo test` exits 0 when a filter matches nothing and when a test is
# ignored. This wrapper closes those two gaps for a CI row that has to run its
# tests for real (MIK-11443). It checks the harness's counts, not what happens
# inside a test: one that returns early for want of a prerequisite is counted
# as passed, so such a test must fail by itself when the row demands the
# prerequisite (the pdf tests do, under NAB_REQUIRE_PDFIUM). Its only
# options are the floor and the cargo arguments; every call is the feature's
# own, so an ignored test in a counted call is always a failure.
#
#   1. It lists what the command selects (`-- --list`, then `-- --list
#      --ignored`). The listing must run; any ignored test fails the call.
#   2. The listed count must be at least N, the literal floor in the workflow:
#      today's count, so removing a test fails and adding one needs no edit. A
#      floor below 1 is refused, and a zero-match selection fails the floor.
#   3. It runs the command and requires it to exit 0 and the sum of the `passed`
#      counts of its harness result lines to equal the listed count.
#
# The cargo arguments are given literally on the workflow line, so a reader
# (and the feature checker of MIK-11443 S4) sees which features and targets the
# row selects without opening this script.
set -euo pipefail

usage() {
  echo "usage: run_counted_test.sh --min N -- cargo test <arguments>   (N >= 1)" >&2
  exit 2
}

[ "${1:-}" = "--min" ] || usage
min="${2:-}"
case "${min}" in
  '' | *[!0-9]*) usage ;;
esac
[ "${min}" -ge 1 ] || usage
shift 2
[ "${1:-}" = "--" ] || usage
shift
[ "$#" -ge 2 ] || usage
command=("$@")

# The command with `harness_args` for the test binary: after an existing `--`,
# or after a new one appended to the end. NUL-separated.
with_harness_args() {
  local i
  for i in "${!command[@]}"; do
    if [ "${command[$i]}" = "--" ]; then
      printf '%s\0' "${command[@]}" "$@"
      return
    fi
  done
  printf '%s\0' "${command[@]}" -- "$@"
}

# list_to FILE HARNESS_ARGS...: run the listing into FILE; it must succeed (its
# stderr stays visible, so a compile error is in the log).
list_to() {
  local file="$1" args=() word
  shift
  while IFS= read -r -d '' word; do args+=("${word}"); done < <(with_harness_args "$@")
  if ! "${args[@]}" >"${file}"; then
    echo "::error::the test listing failed: ${command[*]}" >&2
    exit 1
  fi
}

work="$(mktemp -d)"
trap 'rm -rf "${work}"' EXIT

# count_tests FILE: the number of `: test` lines of a listing. An empty listing
# is 0; a file that cannot be read fails the wrapper (grep exits 2 then).
count_tests() {
  local count status=0
  count="$(grep -c ': test$' "$1")" || status=$?
  if [ "${status}" -gt 1 ]; then
    echo "::error::cannot read the test listing $1" >&2
    exit 1
  fi
  echo "${count}"
}

list_to "${work}/all" --list --format terse
list_to "${work}/ignored" --list --format terse --ignored
listed="$(count_tests "${work}/all")"
ignored="$(count_tests "${work}/ignored")"

if [ "${ignored}" -ne 0 ]; then
  echo "::error::${ignored} ignored test(s) in a counted selection: ${command[*]}" >&2
  exit 1
fi
if [ "${listed}" -lt "${min}" ]; then
  echo "::error::the command selects ${listed} test(s), fewer than the floor of ${min}: ${command[*]}" >&2
  exit 1
fi

set +e
"${command[@]}" 2>&1 | tee "${work}/log"
status="${PIPESTATUS[0]}"
set -e
if [ "${status}" -ne 0 ]; then
  echo "::error::test command failed (exit ${status}): ${command[*]}" >&2
  exit 1
fi

passed=0
while IFS= read -r line; do
  n="${line#*ok. }"
  passed=$((passed + ${n%% passed*}))
done < <(grep -E '^test result: ok\. [0-9]+ passed' "${work}/log" || true)

if [ "${passed}" -ne "${listed}" ]; then
  echo "::error::${passed} test(s) passed but ${listed} were selected to run: ${command[*]}" >&2
  exit 1
fi
echo "counted: ${passed} passed of ${listed} selected, ${ignored} ignored (floor ${min})"
