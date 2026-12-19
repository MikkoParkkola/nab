#!/usr/bin/env python3
"""Fail CI when a test is gated on a Cargo feature that no CI test row enables.

    python3 scripts/ci/check_feature_tests.py [--workflow FILE] [--tests DIR]
                                              [--metadata FILE]

A test target (a file of tests/, or a [[test]] with required-features) that holds
code gated on a feature is dark in CI unless some row of the workflow runs that
target with the feature on. A build line, a clippy line, a --no-run or --list
line is not a row. The feature graph comes from `cargo metadata --no-deps`.

Rule A, per target: each positive cfg(feature = "X") gate of a target (and each
required-features set) needs one row that enables all of the gate's features
and selects the target (--test NAME, or no selector at all).
Rule B, per feature: every non-default feature is enabled by some row.
Either may be excused by one keyed line in EXCUSES, with its reason; an excuse
that is no longer needed is itself an error, so the table cannot go stale.
"""

import argparse
import json
import re
import shlex
import subprocess
import sys
from pathlib import Path

# ("file", path) excuses a test file nobody runs; ("feature", name) excuses a
# feature no test row enables. One reason each.
EXCUSES = {
    ("file", "tests/rung3_browser_live.rs"): "ignored; needs a Chrome on port 9222",
    ("feature", "analyze-sherpa"): "build row only; real use needs model weights",
    ("feature", "analyze-whisper"): "not built in CI; native toolchain and weights",
}

# Rows that are a script, not a cargo line: script -> (features, text it must hold).
SCRIPT_ROWS = {
    "scripts/ci/hermetic-namespace.sh": (["bench-offline"], "--features bench-offline"),
}

RUNNERS = ("run_counted_test.sh", "run_exact_test.sh")


def load_metadata(path, root):
    text = Path(path).read_text() if path else subprocess.run(
        ["cargo", "metadata", "--no-deps", "--format-version", "1"],
        cwd=root, check=True, capture_output=True, text=True).stdout
    meta = json.loads(text)
    manifest = (Path(root) / "Cargo.toml").resolve()
    return next(p for p in meta["packages"]
                if Path(p["manifest_path"]).resolve() == manifest)


def closure(names, features):
    out, todo = set(), list(names)
    while todo:
        name = todo.pop()
        if name in out:
            continue
        if name not in features:
            raise SystemExit(f"error: unknown feature {name!r}")
        out.add(name)
        todo.extend(f for f in features[name] if f in features)
    return out


def command_texts(workflow):
    """Executable command text of the workflow: the values of command: and run:
    (a plain scalar, a folded >- block or a | block), comments dropped."""
    lines = Path(workflow).read_text().splitlines()
    texts, i = [], 0
    while i < len(lines):
        m = re.match(r"^(\s*)(-\s+)?(command|run):\s*(.*)$", lines[i])
        if not m:
            i += 1
            continue
        key_indent = len(m.group(1)) + (2 if m.group(2) else 0)
        rest, block = m.group(4), []
        i += 1
        while i < len(lines) and (not lines[i].strip() or
                                  len(lines[i]) - len(lines[i].lstrip()) > key_indent):
            block.append(lines[i].strip())
            i += 1
        body = [b for b in block if b and not b.startswith("#")]
        if rest.strip() in ("|", "|-", "|+"):
            texts.extend(body)
        elif rest.strip() in (">", ">-", ">+"):
            texts.append(" ".join(body))
        else:
            texts.append(" ".join([rest.strip().strip('"').strip("'")] + body))
    return texts


def parse_row(command, root_package, root="."):
    """The row a command line makes, or None when it runs no test."""
    for part in re.split(r"&&|\|\||;|\n", command):
        part = part.strip()
        if not part or part.startswith(("echo", "printf", "#")):
            continue
        try:
            tokens = shlex.split(part)
        except ValueError:
            continue
        for script, (features, needle) in SCRIPT_ROWS.items():
            if any(t.endswith(script) for t in tokens):
                if needle not in (Path(root) / script).read_text():
                    raise SystemExit(f"error: {script} no longer holds {needle!r}")
                return {"features": set(features), "all_features": False,
                        "no_default": False, "targets": [], "selector": False}
        if any(t.endswith(r) for t in tokens for r in RUNNERS):
            start = next(i for i, t in enumerate(tokens) if t.endswith(RUNNERS))
            args = tokens[start + 1:]
            if "cargo" in args and "test" in args:
                args = args[args.index("test") + 1:]
            if tokens[start].endswith("run_exact_test.sh"):
                args = args[1:]
        elif "cargo" in tokens and "test" in tokens[tokens.index("cargo"):]:
            args = tokens[tokens.index("cargo") + 2:]
        else:
            continue
        return parse_args(args, root_package)
    return None


def parse_args(args, root_package):
    row = {"features": set(), "all_features": False, "no_default": False,
           "targets": [], "selector": False, "other_package": False}
    if "--" in args:
        args = args[:args.index("--")]
    if any(a in ("--no-run", "--list", "--doc") for a in args):
        return None
    i = 0
    while i < len(args):
        a = args[i]
        value = args[i + 1] if i + 1 < len(args) else ""
        if a in ("--features", "-F"):
            row["features"] |= {f for f in value.replace(" ", ",").split(",") if f}
            i += 1
        elif a.startswith("--features="):
            row["features"] |= {f for f in a[11:].split(",") if f}
        elif a == "--all-features":
            row["all_features"] = True
        elif a == "--no-default-features":
            row["no_default"] = True
        elif a == "--test":
            row["targets"].append(value)
            row["selector"] = True
            i += 1
        elif a in ("--lib", "--bin", "--bins", "--doc", "--example"):
            row["selector"] = True
            i += a in ("--bin", "--example")
        elif a in ("-p", "--package"):
            row["other_package"] = value != root_package
            i += 1
        i += 1
    return None if row["other_package"] else row


def gates(text):
    """The feature sets of the positive #[cfg(...)] and #![cfg(...)] gates in
    `text`; a gate the scan cannot assess (any(...)) is returned as None."""
    found = []
    for m in re.finditer(r"#!?\[cfg\(", text):
        depth, i = 1, m.end()
        while i < len(text) and depth:
            depth += {"(": 1, ")": -1}.get(text[i], 0)
            i += 1
        expr = text[m.end():i - 1]
        if "feature" not in expr:
            continue
        flat = re.sub(r"not\((?:[^()]|\([^()]*\))*\)", "", expr)
        feats = re.findall(r'feature\s*=\s*"([^"]+)"', flat)
        if not feats:
            continue
        found.append(None if "any(" in flat else frozenset(feats))
    return found


def targets_of(root, tests_dir, pkg):
    """{target name: (path, [required feature sets])}: each tests/*.rs file with
    the gates of its own text and of the files it pulls in from a subdirectory
    (a `mod D` or a `#[path = "D/..."]`), plus the required-features of Cargo."""
    root, tests = Path(root), Path(tests_dir)
    top = sorted(tests.glob("*.rs"))
    out = {}
    for path in top:
        out[path.stem] = [path.relative_to(root).as_posix(), [], path.read_text()]
    for target in pkg.get("targets", []):
        if "test" in target["kind"] and target["name"] in out:
            need = target.get("required-features") or []
            if need:
                out[target["name"]][1].append(frozenset(need))
    for sub in sorted(p for p in tests.rglob("*.rs") if p.parent != tests):
        sets = gates(sub.read_text())
        if not sets:
            continue
        dirname = sub.relative_to(tests).parts[0]
        owners = [n for n, (_, _, text) in out.items()
                  if re.search(rf"\bmod\s+{re.escape(dirname)}\b|[\"']{re.escape(dirname)}/", text)]
        if not owners:
            raise SystemExit(f"error: {sub} has gates but no test file pulls in {dirname}/")
        for name in owners:
            out[name][1].extend(sets)
    for name, (_, req, text) in out.items():
        req.extend(gates(text))
    return out


def selects(row, name):
    return not row["selector"] or name in row["targets"]


def check(root, workflow, tests_dir, pkg):
    features = pkg["features"]
    default = closure(features.get("default", []), features)
    commands = command_texts(workflow)
    rows = [r for r in (parse_row(c, pkg["name"], root) for c in commands) if r]
    if not rows:
        raise SystemExit("error: no test row found in the workflow")
    for row in rows:
        row["enabled"] = set(features) if row["all_features"] else (
            closure(row["features"], features) | (set() if row["no_default"] else default))
    targets = targets_of(root, tests_dir, pkg)
    if not targets:
        raise SystemExit(f"error: no test file under {tests_dir}")
    if not any(sets for _, sets, _ in targets.values()):
        raise SystemExit("error: no gated test target found: the scan reads nothing")
    problems, needed = [], set()
    for name, (path, sets, _) in sorted(targets.items()):
        for need in sets:
            if need is None:
                problems.append(f"{path}: a cfg(any(feature ...)) gate cannot be assessed; "
                                f"excuse the file in EXCUSES")
                needed.add(("file", path))
                continue
            unknown = need - set(features)
            if unknown:
                problems.append(f"{path}: unknown feature {sorted(unknown)}")
            elif not any(selects(r, name) and need <= r["enabled"] for r in rows):
                needed.add(("file", path))
                if ("file", path) not in EXCUSES:
                    problems.append(f"{path}: gated on {sorted(need)} and no test row "
                                    f"enables them and runs {name}")
    enabled_anywhere = set().union(*(r["enabled"] for r in rows))
    for feature in sorted(set(features) - default - {"default"}):
        if feature not in enabled_anywhere:
            needed.add(("feature", feature))
            if ("feature", feature) not in EXCUSES:
                problems.append(f"feature {feature}: no test row enables it")
    for key in sorted(set(EXCUSES) - needed):
        problems.append(f"EXCUSES has {key} but it is not needed any more: remove it")
    return problems, len(rows), sum(1 for _, sets, _ in targets.values() if sets)


def main(argv=None):
    ap = argparse.ArgumentParser()
    ap.add_argument("--root", default=".")
    ap.add_argument("--workflow", default=".github/workflows/ci.yml")
    ap.add_argument("--tests", default="tests")
    ap.add_argument("--metadata")
    args = ap.parse_args(argv)
    pkg = load_metadata(args.metadata, args.root)
    problems, rows, gated = check(args.root, Path(args.root) / args.workflow,
                                  Path(args.root) / args.tests, pkg)
    if problems:
        print("\n".join(problems))
        return 1
    print(f"ok: {gated} gated test targets, {rows} test rows")
    return 0


if __name__ == "__main__":
    sys.exit(main())
