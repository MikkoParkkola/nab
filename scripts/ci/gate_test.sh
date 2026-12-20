#!/usr/bin/env bash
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
  # $1: what the fake `cargo test` prints; $2: its exit status.
  printf '#!/usr/bin/env bash\ncat <<"OUT"\n%s\nOUT\nexit %s\n' "$1" "$2" >"${tmp}/fake"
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
echo "gate self-test passed"
