#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
# nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.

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

excerpt="$(awk -v max=40 -v budget=30 '
  /^---- .* stdout ----$/ { inblock = 1; n = 0; extra = 0; spent = 0 }
  /^failures:$/ { inblock = 0; extra = 0 }
  inblock {
    # A panic line starts a window: it and the five lines after it show, also
    # past the 40th line (a test that printed a lot before it panicked, or a
    # panic that starts just inside the limit). Past the limit the windows share
    # a budget of 30 lines per block.
    if ($0 ~ /panicked at/ && spent < budget) { extra = 6 }
    if (n < max) { print; n++; if (extra > 0) { extra-- } }
    else if (extra > 0) { print; extra--; spent++ }
  }
' "${log}")" || excerpt=""

if [ -n "${excerpt}" ]; then
  printf '%s\n' "${excerpt}"
  echo "---- the last 60 lines of the log follow ----"
fi
tail -n 60 "${log}"
