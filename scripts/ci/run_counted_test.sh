#!/usr/bin/env bash
# Run a cargo test command and fail unless it ran the tests it should have.
#
#   run_counted_test.sh --min N -- cargo test <cargo arguments>
#
# `cargo test` exits 0 when a filter matches nothing, when a test returns early
# on a missing prerequisite, and when a test is ignored. This wrapper closes
# those gaps for a CI row that must really run its tests (MIK-11443):
#
#   1. It lists what the command selects (`-- --list`, then `-- --list
#      --ignored`) and takes the difference: the tests that should run.
#   2. It requires that count to be at least N, the literal floor in the
#      workflow. A floor below today's count lets tests be added without an
#      edit, and makes a renamed module or a removed feature gate fail instead
#      of passing at zero.
#   3. It runs the command and requires every harness it printed to report
#      success, and the sum of the `passed` counts to equal the listed count.
#
# The cargo arguments are given literally on the workflow line, so a reader
# (and the feature checker of MIK-11443 S4) sees which features and targets the
# row selects without opening this script.
set -euo pipefail

usage() {
  echo "usage: run_counted_test.sh --min N -- cargo test <arguments>" >&2
  exit 2
}

[ "${1:-}" = "--min" ] || usage
min="${2:-}"
case "${min}" in
  '' | *[!0-9]*) usage ;;
esac
shift 2
[ "${1:-}" = "--" ] || usage
shift
[ "$#" -ge 2 ] || usage
command=("$@")

# Where the arguments for the test binary start: after an existing `--`, or at
# a new one appended to the end.
with_harness_args() {
  local extra=("$@") i
  for i in "${!command[@]}"; do
    if [ "${command[$i]}" = "--" ]; then
      printf '%s\0' "${command[@]}" "${extra[@]}"
      return
    fi
  done
  printf '%s\0' "${command[@]}" -- "${extra[@]}"
}

run_listing() {
  local args=()
  while IFS= read -r -d '' word; do args+=("${word}"); done < <(with_harness_args "$@")
  "${args[@]}" 2>/dev/null | grep -c ': test$' || true
}

listed_all="$(run_listing --list --format terse)"
listed_ignored="$(run_listing --list --format terse --ignored)"
expected=$((listed_all - listed_ignored))

if [ "${expected}" -lt "${min}" ]; then
  echo "::error::the command selects ${expected} runnable test(s), fewer than the floor of ${min}: ${command[*]}" >&2
  exit 1
fi

log="$(mktemp)"
trap 'rm -f "${log}"' EXIT
"${command[@]}" 2>&1 | tee "${log}"

passed=0
failed_lines=0
while IFS= read -r line; do
  n="${line#*ok. }"
  passed=$((passed + ${n%% passed*}))
done < <(grep -E '^test result: ok\. [0-9]+ passed' "${log}" || true)
failed_lines="$(grep -cE '^test result: FAILED' "${log}" || true)"

if [ "${failed_lines}" -ne 0 ]; then
  echo "::error::a test harness reported FAILED: ${command[*]}" >&2
  exit 1
fi
if [ "${passed}" -ne "${expected}" ]; then
  echo "::error::${passed} test(s) passed but ${expected} were selected to run: ${command[*]}" >&2
  exit 1
fi
echo "counted: ${passed} passed of ${expected} selected (floor ${min})"
