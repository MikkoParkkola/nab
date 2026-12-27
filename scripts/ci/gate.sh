#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
# nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.

# The CI Gate rule (MIK-11224). Inputs, all from the environment so that no
# value is ever spliced into a shell command:
#   CHANGES_RESULT  result of the change-detector job
#   CODE            its `code` output
#   CHROME_RESULT   result of the browser-chrome job
#   OTHER_RESULTS   space-separated results of every upstream job
#
# A job that was skipped passes, except the real-Chrome proof: it may be skipped
# only for a diff the detector classified, explicitly, as docs-only.
set -euo pipefail

fail() {
  echo "::error::$1"
  exit 1
}

# An unclassified diff (the detector skipped, failed, was cancelled or gave no
# answer) is never docs-only.
[ "${CHANGES_RESULT:-}" = "success" ] ||
  fail "the change detector reported '${CHANGES_RESULT:-}', not success: the diff was not classified, so it counts as code"

docs_only=false
[ "${CODE:-}" = "false" ] && docs_only=true

# Only an explicit "false" is docs-only; "true", an empty or an absent value, or
# anything else counts as code, and then the Chrome proof must have succeeded.
if [ "${docs_only}" != "true" ]; then
  [ "${CHROME_RESULT:-}" = "success" ] ||
    fail "browser-chrome reported '${CHROME_RESULT:-}' on a diff classified as '${CODE:-}' (code); it must be success"
fi

for r in ${OTHER_RESULTS:-} "${CHROME_RESULT:-}"; do
  case "${r}" in
    failure | cancelled) fail "A CI job reported '${r}': gate fails." ;;
  esac
done
echo "gate ok: detector=${CHANGES_RESULT} code=${CODE:-} chrome=${CHROME_RESULT:-}"
