#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
# nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.

# Self-test of show_failure.sh (MIK-11443 WRAP.1): what a failing test binary's
# log shows in the CI job log. The logs here are made up: libtest's own layout
# (a "failures:" section with one "---- NAME stdout ----" block per failed test,
# then a closing list), with dependency debug output after it.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
script="${here}/show_failure.sh"
work="$(mktemp -d)"
trap 'rm -rf "${work}"' EXIT

fail() { echo "FAIL: $*" >&2; exit 1; }

# noise N: N lines of dependency debug output.
noise() {
  local i
  for ((i = 1; i <= $1; i++)); do echo "DEBUG hyper_util::client: connection ${i} pooled"; done
}

# 1. The panic sits 500 lines above the end of the log: the output still shows
#    the failing test's header, its panic line and its assertion message.
{
  echo "running 2 tests"
  echo "test a::passes ... ok"
  echo "test a::breaks ... FAILED"
  echo
  echo "failures:"
  echo
  echo "---- a::breaks stdout ----"
  echo "thread 'a::breaks' panicked at src/a.rs:7:5:"
  echo "assertion failed: left == right"
  echo "  left: 1"
  echo " right: 2"
  echo
  echo "failures:"
  echo "    a::breaks"
  echo
  echo "test result: FAILED. 1 passed; 1 failed; 0 ignored"
  noise 500
} >"${work}/one.log"
bash "${script}" "${work}/one.log" >"${work}/one.out" 2>&1 || fail "show_failure.sh exited non-zero on a failing log"
grep -q -F -e '---- a::breaks stdout ----' "${work}/one.out" || fail "the failing test's header is missing"
grep -q -F -e "thread 'a::breaks' panicked at src/a.rs:7:5:" "${work}/one.out" || fail "the panic line is missing"
grep -q -F -e 'assertion failed: left == right' "${work}/one.out" || fail "the assertion message is missing"
# The tail still follows the excerpt, as before: the last line of the log is there.
grep -q -F -e 'connection 500 pooled' "${work}/one.out" || fail "the tail of the log is missing"

# 2. Two failing tests: both blocks are shown.
{
  echo "failures:"
  echo
  echo "---- b::one stdout ----"
  echo "thread 'b::one' panicked at src/b.rs:1:1:"
  echo "first message"
  echo
  echo "---- b::two stdout ----"
  echo "thread 'b::two' panicked at src/b.rs:2:1:"
  echo "second message"
  echo
  echo "failures:"
  echo "    b::one"
  echo "    b::two"
  noise 100
} >"${work}/two.log"
bash "${script}" "${work}/two.log" >"${work}/two.out" 2>&1
for name in b::one b::two; do
  grep -q -F -e "---- ${name} stdout ----" "${work}/two.out" || fail "the block of ${name} is missing"
done
grep -q -F -e 'first message' "${work}/two.out" || fail "first message missing"
grep -q -F -e 'second message' "${work}/two.out" || fail "second message missing"

# 3. A block is bounded: only its first 40 lines are shown.
{
  echo "failures:"
  echo
  echo "---- c::long stdout ----"
  for i in $(seq 1 80); do echo "long block line ${i}"; done
  echo
  echo "failures:"
  echo "    c::long"
  noise 100
} >"${work}/long.log"
bash "${script}" "${work}/long.log" >"${work}/long.out" 2>&1
shown="$(grep -c -F -e 'long block line' "${work}/long.out" || true)"
# 40 lines of the block (the header counts as the first): 39 body lines. The
# tail shows no "long block line" (the log ends in 100 noise lines).
[ "${shown}" -eq 39 ] || fail "expected 39 body lines of a 40-line excerpt, got ${shown}"

# 4. A log with no failure block (a crash, a compile error, a timeout): nothing
#    extra is printed; the output is the tail alone, as before.
{
  noise 200
  echo "error: process didn't exit successfully (signal: 11, SIGSEGV)"
} >"${work}/none.log"
bash "${script}" "${work}/none.log" >"${work}/none.out" 2>&1
tail -n 60 "${work}/none.log" >"${work}/none.expected"
cmp -s "${work}/none.out" "${work}/none.expected" || fail "a log with no failure block must print the tail alone"

# 5. A test that prints more than the excerpt holds before it panics: the panic
#    line and its message still show (a short window after each "panicked at").
{
  echo "failures:"
  echo
  echo "---- d::chatty stdout ----"
  for i in $(seq 1 100); do echo "chatty line ${i}"; done
  echo "thread 'd::chatty' panicked at src/d.rs:9:9:"
  echo "the late assertion message"
  echo "  left: 3"
  echo
  echo "failures:"
  echo "    d::chatty"
  noise 100
} >"${work}/chatty.log"
bash "${script}" "${work}/chatty.log" >"${work}/chatty.out" 2>&1
grep -q -F -e "thread 'd::chatty' panicked at src/d.rs:9:9:" "${work}/chatty.out" || fail "a late panic line is missing"
grep -q -F -e 'the late assertion message' "${work}/chatty.out" || fail "a late assertion message is missing"
shown="$(grep -c -F -e 'chatty line' "${work}/chatty.out" || true)"
[ "${shown}" -eq 39 ] || fail "the chatty lines must still be bounded at 39, got ${shown}"

# 6. A panic that starts just inside the 40-line excerpt keeps its message,
#    which falls after the cutoff.
{
  echo "failures:"
  echo
  echo "---- e::edge stdout ----"
  for i in $(seq 1 36); do echo "edge line ${i}"; done
  echo "thread 'e::edge' panicked at src/e.rs:3:3:"
  echo "straddle message one"
  echo "straddle message two"
  echo "straddle message three"
  echo "straddle message four"
  echo
  echo "failures:"
  echo "    e::edge"
  noise 100
} >"${work}/edge.log"
bash "${script}" "${work}/edge.log" >"${work}/edge.out" 2>&1
grep -q -F -e 'straddle message four' "${work}/edge.out" || fail "a panic message that straddles the cutoff is cut"

# 7. A missing log file is an error, not a silent pass.
if bash "${script}" "${work}/missing.log" >/dev/null 2>&1; then
  fail "a missing log file must fail"
fi

echo "show_failure self-test passed"
