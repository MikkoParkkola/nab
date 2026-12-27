#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
# nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.

"""Refresh the bundled browser versions in nab's fingerprint source.

The bump-fingerprint workflow downloads the vendors' version JSON and calls:

    bump_fingerprint.py SOURCE.rs CHROME.json FIREFOX.json

The Chrome and Firefox lists of the `Default` block are rewritten and the
"Last refreshed" stamp moves to today. Nothing is written when no version
changed. `BUMP_FINGERPRINT_TODAY` (YYYY-MM-DD) overrides the stamp, for tests.
"""

import datetime
import json
import os
import re
import sys

CHROME_KEEP = 5
FIREFOX_KEEP = 4
INDENT = " " * 16


def chrome_lines(payload):
    """Newest-first (major, full) pairs, one per major, as Rust tuple lines."""
    first_full = {}
    for entry in payload.get("versions", []):
        full = entry.get("version", "")
        major = full.split(".")[0]
        if major and major not in first_full:
            first_full[major] = full
    majors = sorted(first_full, key=int, reverse=True)[:CHROME_KEEP]
    return majors, [f'{INDENT}("{m}".into(), "{first_full[m]}".into()),' for m in majors]


def firefox_lines(payload):
    """The latest FIREFOX_KEEP majors as Rust string lines."""
    newest = int(payload.get("LATEST_FIREFOX_VERSION", "0.0").split(".")[0])
    if newest == 0:
        return 0, []
    return newest, [f'{INDENT}"{newest - i}.0".into(),' for i in range(FIREFOX_KEEP)]


CLOSING_LINE = re.compile(r"^ {12}\],[ \t]*(?://[^\n]*)?\n", re.MULTILINE)


def replace_list(source, field, lines, next_field):
    """Replace one list body: the lines between its `vec![` and its closing line.

    The closing line is `],` alone, or followed by a comment. The list must
    appear exactly once, have a closing line, and be followed by the list named
    `next_field`, or the run stops: a bump that cannot find a field where it
    expects one must fail, not edit around it.
    """
    opener = f"            {field}: vec![\n"
    found = source.count(opener)
    if found != 1:
        raise SystemExit(f"{field}: expected exactly one list, found {found}")
    start = source.index(opener) + len(opener)
    closing = CLOSING_LINE.search(source, start)
    if closing is None:
        raise SystemExit(f"{field}: the list has no closing line")
    if not source.startswith(f"            {next_field}: vec![\n", closing.end()):
        raise SystemExit(f"{field}: the list is not followed by {next_field}")
    return source[:start] + "\n".join(lines) + "\n" + source[closing.start() :]


def rewrite(source, chrome, firefox):
    """The source with the Chrome and Firefox lists replaced, Safari untouched."""
    source = replace_list(source, "chrome", chrome, "firefox")
    return replace_list(source, "firefox", firefox, "safari")


def load(name, path):
    """The parsed JSON at `path`; unreadable JSON stops the run naming `name`."""
    with open(path) as handle:
        try:
            return json.load(handle)
        except json.JSONDecodeError as error:
            raise SystemExit(f"{name} version data is not valid JSON ({error}); nothing patched")


def main(argv):
    source_path, chrome_path, firefox_path = argv[1:4]
    majors, chrome = chrome_lines(load("Chrome", chrome_path))
    newest, firefox = firefox_lines(load("Firefox", firefox_path))
    empty = [name for name, lines in (("Chrome", chrome), ("Firefox", firefox)) if not lines]
    if empty:
        # A download that succeeded but holds no versions; stopping keeps the
        # weekly job from reporting "already current" while versions go stale.
        raise SystemExit(f"no {' or '.join(empty)} versions in the input; nothing patched")
    with open(source_path) as handle:
        before = handle.read()
    after = rewrite(before, chrome, firefox)
    if after == before:
        print("versions unchanged")
        return 0
    today = os.environ.get("BUMP_FINGERPRINT_TODAY") or datetime.datetime.now(
        datetime.timezone.utc
    ).strftime("%Y-%m-%d")
    after = re.sub(r"(Last refreshed: )\d{4}-\d{2}-\d{2}", rf"\g<1>{today}", after)
    with open(source_path, "w") as handle:
        handle.write(after)
    print(f"patched {source_path}: Chrome {majors[0]}, Firefox {newest}, {today}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
