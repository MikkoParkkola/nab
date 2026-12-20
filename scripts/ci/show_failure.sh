#!/usr/bin/env bash
# What the job log shows for a test binary that failed (MIK-11443 WRAP.1).
#
#   bash scripts/ci/show_failure.sh LOGFILE
#
# A failing binary's own output ends in dependency debug lines, so its last 60
# lines hold no reason for the failure: the panic line and the assertion message
# sit above them. This prints, first, each failing test's block of libtest's
# "failures:" section (its "---- NAME stdout ----" header, the panic line and the
# message; at most 40 lines each), then the last 60 lines of the log, as before.
# A log with no such block (a crash, a timeout, a compile error) prints the tail
# alone.
set -euo pipefail

[ "$#" -eq 1 ] && [ -r "$1" ] || {
  echo "usage: show_failure.sh LOGFILE" >&2
  exit 2
}
log="$1"

excerpt="$(awk -v max=40 '
  /^---- .* stdout ----$/ { inblock = 1; n = 0 }
  /^failures:$/ { inblock = 0 }
  inblock && n < max { print; n++ }
' "${log}")"

if [ -n "${excerpt}" ]; then
  printf '%s\n' "${excerpt}"
  echo "---- the last 60 lines of the log follow ----"
fi
tail -n 60 "${log}"
