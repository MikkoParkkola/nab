#!/usr/bin/env bash
# Self-test of run_counted_test.sh against a stub `cargo`: a valid run passes,
# and a zero-match run, a failing test, a short count and a count under the
# floor each fail. The stub prints what libtest prints for --list and for a run.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
wrapper="${here}/run_counted_test.sh"
stub_dir="$(mktemp -d)"
trap 'rm -rf "${stub_dir}"' EXIT

cat >"${stub_dir}/cargo" <<'STUB'
#!/usr/bin/env bash
# Behaviour by $SCENARIO; --list / --list --ignored / a real run.
ignored=0
listing=0
for arg in "$@"; do
  [ "${arg}" = "--list" ] && listing=1
  [ "${arg}" = "--ignored" ] && ignored=1
done
if [ "${listing}" = 1 ]; then
  case "${SCENARIO}" in
    valid)
      if [ "${ignored}" = 1 ]; then echo "t::ignored_one: test"; else
        printf '%s\n' "t::a: test" "t::b: test" "t::ignored_one: test"; fi ;;
    zero) ;;
    failing)
      [ "${ignored}" = 1 ] || printf '%s\n' "t::a: test" "t::b: test" ;;
    short)
      [ "${ignored}" = 1 ] || printf '%s\n' "t::a: test" "t::b: test" "t::c: test" ;;
  esac
  exit 0
fi
case "${SCENARIO}" in
  valid) echo "test result: ok. 2 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out" ;;
  zero) echo "test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 5 filtered out" ;;
  failing) echo "test result: FAILED. 1 passed; 1 failed; 0 ignored"; exit 101 ;;
  short) echo "test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out" ;;
esac
STUB
chmod +x "${stub_dir}/cargo"

run() { # scenario, min -> exit status of the wrapper
  PATH="${stub_dir}:${PATH}" SCENARIO="$1" bash "${wrapper}" --min "$2" -- cargo test --locked --lib x >/dev/null 2>&1
}

expect_ok() {
  if ! run "$1" "$2"; then echo "FAIL: scenario $1 (min $2) should pass" >&2; exit 1; fi
}
expect_fail() {
  if run "$1" "$2"; then echo "FAIL: scenario $1 (min $2) should fail" >&2; exit 1; fi
}

expect_ok valid 2        # 3 listed, 1 ignored, 2 passed
expect_fail valid 3      # fewer runnable tests than the floor
expect_fail zero 1       # a filter that matches nothing
expect_fail failing 1    # a failing test
expect_fail short 1      # 3 selected, only 2 passed
echo "run_counted_test self-test passed"
