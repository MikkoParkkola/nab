#!/usr/bin/env python3
"""Refresh the bundled browser versions in nab's fingerprint source.

The bump-fingerprint workflow downloads the vendors' version JSON and calls:

    bump_fingerprint.py SOURCE.rs CHROME.json FIREFOX.json

The Chrome and Firefox lists of the `Default` block are rewritten and the
"Last refreshed" stamp moves to today. Nothing is written when no version
changed.
"""

import datetime
import json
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


def rewrite(source, chrome, firefox):
    """Replace each list body: from its `vec![` line to the closing `],`."""
    for field, lines in (("chrome", chrome), ("firefox", firefox)):
        pattern = (
            rf"(            {field}: vec!\[)\n(?:[ \t]+[^\n]+\n)+(            \],)"
        )
        body = "\n".join(lines)
        source = re.sub(pattern, lambda m: f"{m.group(1)}\n{body}\n{m.group(2)}", source)
    return source


def main(argv):
    source_path, chrome_path, firefox_path = argv[1:4]
    with open(chrome_path) as handle:
        majors, chrome = chrome_lines(json.load(handle))
    with open(firefox_path) as handle:
        newest, firefox = firefox_lines(json.load(handle))
    if not chrome or not firefox:
        print("no versions found, nothing patched")
        return 0
    with open(source_path) as handle:
        before = handle.read()
    after = rewrite(before, chrome, firefox)
    if after == before:
        print("versions unchanged")
        return 0
    today = datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%d")
    after = re.sub(r"(Last refreshed: )\d{4}-\d{2}-\d{2}", rf"\g<1>{today}", after)
    with open(source_path, "w") as handle:
        handle.write(after)
    print(f"patched {source_path}: Chrome {majors[0]}, Firefox {newest}, {today}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
