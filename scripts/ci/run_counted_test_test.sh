#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
# nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.

# Self-test of run_counted_test.sh against a stub `cargo`. The stub prints what
# libtest prints for --list, --list --ignored and a run, by $SCENARIO.
# A valid run passes; each way a green could hide a problem fails:
# a zero-match selection, a floor of 0, a failing test, a short count, a count
# under the floor, an ignored test, a listing that fails.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
wrapper="${here}/run_counted_test.sh"
stub_dir="$(mktemp -d)"
trap 'rm -rf "${stub_dir}"' EXIT

cat >"${stub_dir}/cargo" <<'STUB'
#!/usr/bin/env bash
ignored=0
listing=0
for arg in "$@"; do
  [ "${arg}" = "--list" ] && listing=1
  [ "${arg}" = "--ignored" ] && ignored=1
done
if [ "${listing}" = 1 ]; then
  case "${SCENARIO}" in
    valid | multi | failing)
      [ "${ignored}" = 1 ] || printf '%s\n' "t::a: test" "t::b: test" ;;
    short)
      [ "${ignored}" = 1 ] || printf '%s\n' "t::a: test" "t::b: test" "t::c: test" ;;
    withignored)
      if [ "${ignored}" = 1 ]; then echo "t::ignored_one: test"; else
        printf '%s\n' "t::a: test" "t::b: test" "t::ignored_one: test"; fi ;;
    zero) ;;
    listfail) echo "error: could not compile the tests" >&2; exit 101 ;;
  esac
  exit 0
fi
case "${SCENARIO}" in
  valid) echo "test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out" ;;
  multi)
    echo "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out"
    echo "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out" ;;
  failing) echo "test result: FAILED. 1 passed; 1 failed; 0 ignored"; exit 101 ;;
  short) echo "test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out" ;;
  withignored) echo "test result: ok. 2 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out" ;;
  zero) echo "test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 5 filtered out" ;;
esac
STUB
chmod +x "${stub_dir}/cargo"

# run SCENARIO MIN -> the wrapper's exit status; its output goes to ${stub_dir}/out.
run() {
  PATH="${stub_dir}:${PATH}" SCENARIO="$1" \
    bash "${wrapper}" --min "$2" -- cargo test --locked --lib x >"${stub_dir}/out" 2>&1
}

expect_ok() {
  if ! run "$1" "$2"; then echo "FAIL: scenario $1 (min $2) should pass" >&2; cat "${stub_dir}/out" >&2; exit 1; fi
}
expect_fail() { # scenario, min, a phrase the failure message must contain
  if run "$1" "$2"; then echo "FAIL: scenario $1 (min $2) should fail" >&2; exit 1; fi
  if ! grep -q -- "$3" "${stub_dir}/out"; then
    echo "FAIL: scenario $1 failed without saying '$3':" >&2; cat "${stub_dir}/out" >&2; exit 1
  fi
}

expect_ok valid 2                                   # 2 listed, 2 passed
expect_ok multi 2                                   # two harnesses, summed
expect_fail valid 3 "fewer than the floor"          # under the floor
expect_fail zero 1 "fewer than the floor"           # a filter that matches nothing
expect_fail failing 1 "test command failed"         # a failing test, reported by the wrapper
expect_fail short 1 "were selected to run"          # 3 selected, 2 passed
expect_fail withignored 1 "ignored"                 # an ignored test in a counted call
expect_fail listfail 1 "listing"                    # a listing that does not run
if PATH="${stub_dir}:${PATH}" SCENARIO=valid bash "${wrapper}" --min 0 -- cargo test >/dev/null 2>&1; then
  echo "FAIL: a floor of 0 should be refused" >&2; exit 1
fi
echo "run_counted_test self-test passed"
