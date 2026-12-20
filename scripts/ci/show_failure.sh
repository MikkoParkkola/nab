#!/usr/bin/env bash
# What the job log shows for a test binary that failed (MIK-11443 WRAP.1).
#
#   bash scripts/ci/show_failure.sh LOGFILE
#
# A failing binary's own output ends in dependency debug lines, so its last 60
# lines hold no reason for the failure: the panic line and the assertion message
# sit above them. This prints, first, each failing test's block of libtest's
# "failures:" section (its "---- NAME stdout ----" header, the panic line and the
# message; the first 40 lines of each, and, after that, the panic line of a test
# that printed more and the five lines after it), then the last 60 lines of the
# log, as before.
# A log with no such block (a crash, a timeout, a compile error) prints the tail
# alone. Limit: a line "failures:" inside a test's own output ends its block
# early, so less is shown, never more than the log holds; the tail still follows.
set -euo pipefail

[ "$#" -eq 1 ] && [ -r "$1" ] || {
  echo "usage: show_failure.sh LOGFILE" >&2
  exit 2
}
log="$1"

excerpt="$(awk -v max=40 '
  /^---- .* stdout ----$/ { inblock = 1; n = 0; extra = 0; windows = 0 }
  /^failures:$/ { inblock = 0; extra = 0 }
  inblock {
    if (n < max) { print; n++ }
    else {
      # A test that printed a lot before it panicked: its panic line and the
      # five lines after it still show (three such windows per block at most).
      if ($0 ~ /panicked at/ && windows < 3) { extra = 6; windows++ }
      if (extra > 0) { print; extra-- }
    }
  }
' "${log}")" || excerpt=""

if [ -n "${excerpt}" ]; then
  printf '%s\n' "${excerpt}"
  echo "---- the last 60 lines of the log follow ----"
fi
tail -n 60 "${log}"
