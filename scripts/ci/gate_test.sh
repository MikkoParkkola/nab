#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
# nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.

# Self-test of the CI Gate rule and of the exact-test wrapper (MIK-11224).
# Each case states what must happen; the script fails on the first surprise.
set -euo pipefail
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
tmp="$(mktemp -d)"
trap 'rm -rf "${tmp}"' EXIT

passes() {
  local label="$1"
  shift
  if ! env "$@" bash "${here}/gate.sh" >/dev/null 2>&1; then
    echo "FAIL: ${label}: the gate failed but must pass"
    exit 1
  fi
  echo "ok: ${label}"
}
fails() {
  local label="$1"
  shift
  if env "$@" bash "${here}/gate.sh" >/dev/null 2>&1; then
    echo "FAIL: ${label}: the gate passed but must fail"
    exit 1
  fi
  echo "ok: ${label}"
}

# (a) a valid docs-only classification passes, with the Chrome job skipped.
passes "docs-only, Chrome skipped" CHANGES_RESULT=success CODE=false \
  CHROME_RESULT=skipped "OTHER_RESULTS=success skipped skipped"
# (b) a missing classification fails: absent and empty count as code.
fails "no classification, Chrome skipped" CHANGES_RESULT=success CODE= \
  CHROME_RESULT=skipped "OTHER_RESULTS=success skipped"
fails "classification absent, Chrome skipped" -u CODE CHANGES_RESULT=success \
  CHROME_RESULT=skipped "OTHER_RESULTS=success skipped"
# (c) a skipped Chrome job on a code change fails; a successful one passes.
fails "code change, Chrome skipped" CHANGES_RESULT=success CODE=true \
  CHROME_RESULT=skipped "OTHER_RESULTS=success success"
passes "code change, Chrome succeeded" CHANGES_RESULT=success CODE=true \
  CHROME_RESULT=success "OTHER_RESULTS=success success"
# The detector itself must have succeeded: a skipped or failed one fails.
fails "detector skipped" CHANGES_RESULT=skipped CODE=false CHROME_RESULT=skipped \
  "OTHER_RESULTS=skipped"
fails "detector failed" CHANGES_RESULT=failure CODE=false CHROME_RESULT=skipped \
  "OTHER_RESULTS=failure"
# Any other job failing still fails the gate.
fails "another job failed" CHANGES_RESULT=success CODE=true CHROME_RESULT=success \
  "OTHER_RESULTS=success failure"

# (d) an exact filter that matches zero tests fails the wrapper, although the
# runner (like cargo) exits 0; a missing summary fails; a real pass passes.
runner() {
  # $1: what the fake `cargo test` prints; $2: its exit status; $3 (optional):
  # shell lines it runs first.
  printf '#!/usr/bin/env bash\n%s\ncat <<"OUT"\n%s\nOUT\nexit %s\n' "${3:-}" "$1" "$2" >"${tmp}/fake"
  chmod +x "${tmp}/fake"
}
zero=$'running 0 tests\n\ntest result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out'
real=$'running 1 test\ntest a::b::c ... ok\n\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured'
runner "${zero}" 0
if NAB_TEST_RUNNER="${tmp}/fake" bash "${here}/run_exact_test.sh" a::b::c >/dev/null 2>&1; then
  echo "FAIL: a filter matching zero tests passed the wrapper"
  exit 1
fi
echo "ok: an exact filter matching zero tests fails"
runner "${real}" 101
if NAB_TEST_RUNNER="${tmp}/fake" bash "${here}/run_exact_test.sh" a::b::c >/dev/null 2>&1; then
  echo "FAIL: a failing run passed the wrapper"
  exit 1
fi
echo "ok: cargo's exit status is kept"
runner "${real}" 0
NAB_TEST_RUNNER="${tmp}/fake" bash "${here}/run_exact_test.sh" a::b::c >/dev/null
echo "ok: a named test that ran and passed passes"

# The Chrome launcher's timing lines (MIK-11487): the runner appends them to the
# file named by NAB_CHROME_TIMING_LOG; the wrapper replays them to the log
# beside the cargo output, and a run that wrote none shows none. A passing test
# with a line still passes (the line is not in the stream the checks read).
timing_line='NAB_CHROME_START attempt=1 t_port_ms=412 t_connect_ms=655'
# ${NAB_CHROME_TIMING_LOG} in the strings below is for the fake to expand.
# shellcheck disable=SC2016
write_good='printf "%s\n" "'"${timing_line}"'" >>"${NAB_CHROME_TIMING_LOG}"'
runner "${real}" 0 "${write_good}"
shown="$(NAB_TEST_RUNNER="${tmp}/fake" bash "${here}/run_exact_test.sh" a::b::c 2>&1)"
case "${shown}" in
  *"${timing_line}"*"ran and passed: a::b::c"* | *"ran and passed: a::b::c"*"${timing_line}"*) ;;
  *)
    echo "FAIL: the timing line of a passing test is not in the wrapper's output"
    exit 1
    ;;
esac
echo "ok: a passing test shows its timing line and still passes"
runner "${real}" 0
shown="$(NAB_TEST_RUNNER="${tmp}/fake" bash "${here}/run_exact_test.sh" a::b::c 2>&1)"
case "${shown}" in
  *NAB_CHROME_START*)
    echo "FAIL: a run that wrote no timing line shows one"
    exit 1
    ;;
esac
echo "ok: a run that wrote no timing line shows none"
runner "${real}" 101
shown="$(NAB_TEST_RUNNER="${tmp}/fake" bash "${here}/run_exact_test.sh" a::b::c 2>&1 || true)"
case "${shown}" in
  *NAB_CHROME_START*)
    echo "FAIL: a refused start shows a timing line"
    exit 1
    ;;
esac
echo "ok: a refused start shows no timing line"

# A measurement aid never adds a failure to the run it measures (MIK-11487): a
# timing sample beside a failing cargo keeps cargo's status and is replayed;
# a timing file that cannot be created, or that vanishes, leaves a passing test
# passing; only whole records are replayed, not a truncated or embedded one.
runner "${real}" 101 "${write_good}"
rc=0
shown="$(NAB_TEST_RUNNER="${tmp}/fake" bash "${here}/run_exact_test.sh" a::b::c 2>&1)" || rc=$?
case "${rc}:${shown}" in
  101:*"${timing_line}"*) ;;
  *)
    echo "FAIL: a failing cargo with a sample must exit 101 and replay it (rc=${rc})"
    exit 1
    ;;
esac
echo "ok: a sample beside a failing cargo keeps cargo's status and is replayed"
mkdir -p "${tmp}/bin"
printf '#!/usr/bin/env bash\nif [ -e "%s/mk-count" ]; then exit 1; fi\n: >"%s/mk-count"\nexec "%s" "$@"\n' \
  "${tmp}" "${tmp}" "$(command -v mktemp)" >"${tmp}/bin/mktemp"
chmod +x "${tmp}/bin/mktemp"
rm -f "${tmp}/mk-count"
# The caller already names a timing file; the wrapper could not make its own,
# so the runner must see the variable unset, not the caller's file.
# shellcheck disable=SC2016
runner "${real}" 0 'echo "seen=${NAB_CHROME_TIMING_LOG-unset}"'
shown="$(PATH="${tmp}/bin:${PATH}" NAB_CHROME_TIMING_LOG="${tmp}/caller-file" NAB_TEST_RUNNER="${tmp}/fake" bash "${here}/run_exact_test.sh" a::b::c 2>&1)" || {
  echo "FAIL: a timing file that cannot be created failed a passing test"
  exit 1
}
case "${shown}" in
  *"seen=unset"*) ;;
  *)
    echo "FAIL: the runner saw the caller's timing file after the wrapper could not make its own"
    exit 1
    ;;
esac
echo "ok: a timing file that cannot be created leaves a passing test passing, the variable unset"
# shellcheck disable=SC2016
runner "${real}" 0 'rm -f "${NAB_CHROME_TIMING_LOG}"'
NAB_TEST_RUNNER="${tmp}/fake" bash "${here}/run_exact_test.sh" a::b::c >/dev/null 2>&1 || {
  echo "FAIL: a timing file that vanished failed a passing test"
  exit 1
}
echo "ok: a timing file that vanished leaves a passing test passing"
# shellcheck disable=SC2016
runner "${real}" 0 'printf "%s\n" "NAB_CHROME_START attempt=1 t_port_ms=5" "x '"${timing_line}"'" "'"${timing_line}"'" >>"${NAB_CHROME_TIMING_LOG}"'
shown="$(NAB_TEST_RUNNER="${tmp}/fake" bash "${here}/run_exact_test.sh" a::b::c 2>&1)"
case "${shown}" in
  *"NAB_CHROME_START attempt=1 t_port_ms=5"$'\n'* | *"x ${timing_line}"*)
    echo "FAIL: a truncated or prefixed record was replayed"
    exit 1
    ;;
esac
case "${shown}" in
  *"${timing_line}"*) ;;
  *)
    echo "FAIL: the whole record was not replayed"
    exit 1
    ;;
esac
echo "ok: only whole records are replayed"
runner $'running 1 test\ntest other::name ... ok\n\ntest result: ok. 1 passed; 0 failed' 0
if NAB_TEST_RUNNER="${tmp}/fake" bash "${here}/run_exact_test.sh" a::b::c >/dev/null 2>&1; then
  echo "FAIL: a different test passing satisfied the wrapper"
  exit 1
fi
echo "ok: a different test passing does not satisfy the named one"
# The red-proof decision script (MIK-11443.RED.1): its own self-test.
python3 "${here}/red_proof_decide_test.py"
echo "ok: the red-proof decision self-test passed"
# The lint script and what calls it (MIK-11443.LINT.1): stub-command self-test.
python3 "${here}/lint_proof_test.py"
echo "ok: the lint script and lint proof self-test passed"
# The launcher's release-side package script (MIK-7615): its own self-test.
python3 "${here}/launcher_package_test.py"
python3 "${here}/validate_nab_plugin_test.py"
python3 "${here}/check_launcher_pin_test.py"
echo "ok: the launcher package script self-test passed"
# The release workflow's signing and token rights (MIK-11553): the real file must pass.
python3 "${here}/release_signing_test.py"
echo "ok: the release signing check self-test passed"
# The third-party licence file generator and its policy (MIK-11557).
python3 "${here}/third_party_licenses_test.py"
echo "ok: the third-party licences self-test passed"
# What a failing test binary shows in the job log (MIK-11443.WRAP.1).
bash "${here}/show_failure_test.sh"
echo "ok: the failure excerpt self-test passed"
echo "gate self-test passed"
