#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
# nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.

"""Decide whether a red head failed the way it was meant to (MIK-11443.RED.1).

Run by .github/workflows/red-proof.yml from the TRUSTED checkout of the default
branch; every value comes from the environment, none is spliced into a shell
line: RP_SHA, RP_FEATURES, RP_TARGET, RP_EXPECTED, RP_BUILD_RC, RP_RUN_RC and
RP_LOG (the path of the cargo test output). Exit 0 and one `ok:` line, or exit 1
and one `fail:` line naming the reason.

Scope, said plainly: this proves an HONEST red head. A test that prints forged
libtest lines, or code that rewrites this script as the same user, can fool it,
and libtest on stable cannot tell an assertion from another panic: the panic
message of each expected failure is printed so the reviewer reads it.
"""

import os
import re
import sys
from pathlib import Path

SHA = re.compile(r"[0-9a-f]{40}")
FEATURE = re.compile(r"[a-z0-9][a-z0-9_-]*")
TARGET = re.compile(r"lib|(bin|test):[A-Za-z0-9_-]+")
NAME = re.compile(r"[\w:]+")
MAX_EXPECTED = 50


class Fail(Exception):
    """A reason the proof does not hold, as one line."""


def validate(env):
    """The checked inputs: (sha, features, target, expected names)."""
    sha = env.get("RP_SHA", "")
    if not SHA.fullmatch(sha):
        raise Fail("the sha is not 40 lowercase hex digits")
    features = [f for f in env.get("RP_FEATURES", "").split(",") if f]
    for feature in features:
        if not FEATURE.fullmatch(feature):
            raise Fail(f"feature {feature!r} is not a plain feature name")
    target = env.get("RP_TARGET", "")
    if not TARGET.fullmatch(target):
        raise Fail("the target is not lib, bin:NAME or test:NAME")
    expected = [n.strip() for n in env.get("RP_EXPECTED", "").splitlines() if n.strip()]
    if not expected or len(expected) > MAX_EXPECTED:
        raise Fail(f"the expected list must hold 1 to {MAX_EXPECTED} test names")
    for name in expected:
        if not NAME.fullmatch(name):
            raise Fail(f"expected test name {name!r} is not a plain test path")
    if len(set(expected)) != len(expected):
        raise Fail("the expected list names a test twice")
    return sha, features, target, expected


START = re.compile(r"^\s*(Running |Doc-tests )")
# Colour codes: a log made with CARGO_TERM_COLOR=always colours the `Running` word.
ANSI = re.compile(r"\x1b\[[0-9;]*m")
RESULT_LINE = re.compile(r"^test (\S+)(?: - should panic)? \.\.\. (ok|FAILED|ignored)\b")
SUMMARY = re.compile(r"^test result: (ok|FAILED)\. (\d+) passed; (\d+) failed; (\d+) ignored")
BLOCK = re.compile(r"^---- (\S+) stdout ----$")
PANIC = re.compile(r"^thread '(.*)'(?: \(\d+\))? panicked at ")
# Cargo's own words for a test process that was killed or crashed after libtest
# may already have printed a result line.
CRASH = re.compile(r"process didn't exit successfully:.*\((?:signal: |exit status: (?!101\)))")


def panic_of(line, test):
    """Whether `line` is the panic line of the thread that ran `test`."""
    m = PANIC.match(line.strip())
    return bool(m) and m.group(1) == test


def failed_of(current):
    """The names of the tests of this binary that failed, from its result lines."""
    return {n for n, state in current["tests"].items() if state == "FAILED"}


def closes_block(lines, i, current):
    """Whether the `failures:` line at lines[i], inside a failure block, is
    libtest's own closing list: indented names that are exactly the tests of
    this binary that failed. Any other `failures:` line is text the test printed."""
    names = []
    for line in lines[i + 1:]:
        if not line.startswith("    ") or not line.strip():
            break
        names.append(line.strip())
    return bool(names) and set(names) == failed_of(current) and len(names) == len(set(names))


def parse_log(text):
    """The test binaries of a cargo test log, in order: each a dict with its
    `tests` (name to ok/FAILED/ignored), its `panics` (name to the first panic
    line of its own failure block) and its `summary` ((passed, failed) or None
    when the binary printed none). Only lines starting in column 0 count; a
    binary starts at cargo's `Running` or `Doc-tests` line."""
    binaries, current, block, reports = [], None, None, False
    open_panic = None
    lines = ANSI.sub("", text).splitlines()
    for i, line in enumerate(lines):
        if START.match(line) and block is None:
            # A binary starts outside a failure block only, so a diagnostic that
            # begins with `Running ` inside one does not start a binary.
            current = {"tests": {}, "panics": {}, "summary": None, "ambiguous": set()}
            binaries.append(current)
            block, reports, open_panic = None, False, None
        elif current is None:
            continue
        elif (m := BLOCK.match(line)) and m.group(1) in failed_of(current):
            # A block header names a test of this binary that failed; a nested
            # run's own `---- name stdout ----` line is text of the block. The
            # same header twice (a nested run with a test of that very name) is
            # ambiguous: the panic shown could be the nested one.
            if m.group(1) in current["panics"] or m.group(1) in current.setdefault("seen", set()):
                current["ambiguous"].add(m.group(1))
            current.setdefault("seen", set()).add(m.group(1))
            block, open_panic = m.group(1), None
        elif line.startswith("failures:") and (block is None or closes_block(lines, i, current)):
            # Inside a block only libtest's closing list ends it; a `failures:`
            # line a test printed (a nested cargo run) is text of the block.
            block, reports, open_panic = None, True, None
        elif block and block in current["panics"] and panic_of(line, block):
            current["ambiguous"].add(block)  # a second panic line of that thread
        elif block and block not in current["panics"] and panic_of(line, block):
            # The panic of the test itself: libtest names the thread after the
            # test, so a nested run's panic (another thread name) is not it.
            current["panics"][block] = [line.strip()]
            open_panic = block
        elif open_panic and line.strip() and len(current["panics"][open_panic]) < 8:
            # The message and values of the panic: up to seven lines after it.
            current["panics"][open_panic].append(line.strip())
        elif open_panic and not line.strip():
            if len(current["panics"][open_panic]) > 1:
                open_panic = None
            # else: the message starts after a blank line; keep reading
        elif block is None and (m := SUMMARY.match(line)):
            current["summary"] = (int(m.group(2)), int(m.group(3)))
        elif not reports and block is None and (m := RESULT_LINE.match(line)):
            # After the `failures:` header only reports follow, so a test that
            # prints a result-looking line into its own failure block is not read.
            current["tests"][m.group(1)] = m.group(2)
    for each in binaries:
        each["panics"] = {name: " | ".join(lines) for name, lines in each["panics"].items()}
    return binaries


def decide(expected, binaries, build_rc, run_rc):
    """The panic line of each expected test, or a Fail naming the first thing
    that does not hold: the build, a binary without its summary, a run that
    ran nothing, an expected test that is absent, ambiguous or did not fail, a
    failure outside the list, a count that disagrees with the lines, a missing
    panic message, or a cargo exit status other than 101."""
    if build_rc != 0:
        raise Fail(f"the selection did not compile (cargo exit {build_rc})")
    if not binaries:
        raise Fail("no test binary ran")
    if any(b["summary"] is None for b in binaries):
        raise Fail("a test binary printed no result line (it crashed or was cut off)")
    ran = [(name, state) for b in binaries for name, state in b["tests"].items()
           if state != "ignored"]
    if not ran:
        raise Fail("zero tests ran")
    failed = [name for b in binaries for name, state in b["tests"].items()
              if state == "FAILED"]
    if sum(b["summary"][1] for b in binaries) != len(failed):
        raise Fail("the result lines and the failed counts disagree")
    panics = {}
    for name in expected:
        seen = [(b, b["tests"][name]) for b in binaries if name in b["tests"]]
        if not seen:
            raise Fail(f"expected test {name} matches no test that ran")
        if len(seen) > 1:
            raise Fail(f"expected test {name} is in {len(seen)} binaries: ambiguous")
        binary, state = seen[0]
        if state != "FAILED":
            raise Fail(f"expected test {name} did not fail (it was {state})")
        if name in binary["ambiguous"]:
            raise Fail(f"expected test {name} has more than one failure header or panic line: ambiguous")
        if name not in binary["panics"]:
            raise Fail(f"expected test {name} failed with no panic message")
        panics[name] = binary["panics"][name]
    extra = sorted(set(failed) - set(expected))
    if extra:
        raise Fail(f"unexpected failure: {', '.join(extra)}")
    if run_rc != 101:
        raise Fail(f"cargo exited {run_rc}, not 101 (a failed test run)")
    return panics


def exit_code(env, name):
    """An exit status from the environment, or a Fail when it is not a number."""
    value = env.get(name, "")
    if not re.fullmatch(r"\d{1,3}", value):
        raise Fail(f"{name} is not an exit status")
    return int(value)


def main(env=None, out=None, argv=None):
    env, out = env if env is not None else os.environ, out or sys.stdout
    validate_only = "--validate" in (sys.argv[1:] if argv is None else argv)
    try:
        sha, features, target, expected = validate(env)
        if validate_only:
            print(f"ok: inputs are valid (sha {sha}, target {target})", file=out)
            return 0
        build_rc, run_rc = exit_code(env, "RP_BUILD_RC"), exit_code(env, "RP_RUN_RC")
        text = Path(env.get("RP_LOG", "")).read_text(errors="replace")
        if CRASH.search(ANSI.sub("", text)):
            raise Fail("cargo reported a test process that did not exit normally (a crash or a signal)")
        panics = decide(expected, parse_log(text), build_rc, run_rc)
    except Fail as reason:
        print(f"fail: {reason}", file=out)
        return 1
    except OSError as error:
        print(f"fail: the test log cannot be read ({error.__class__.__name__})", file=out)
        return 1
    print(f"ok: {len(expected)} expected test(s) failed, nothing else did; "
          f"sha {sha}, features [{','.join(features)}], target {target}", file=out)
    for name, panic in panics.items():
        print(f"  {name}: {panic}", file=out)
    return 0


if __name__ == "__main__":
    sys.exit(main())
