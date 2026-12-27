#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
# nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.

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

What this check cannot see (read this before trusting a green): it reads the
workflow's command text and the Rust test files BY PATTERN, not with a YAML,
shell or Rust parser, so a new syntax form can escape it. Specifically: steps
disabled with `if: false` and matrix values no job uses still count as rows; a
test-name filter after `--` is not judged; gates written in `cfg_attr`, in a
macro, or in `src/` are not read; a gate on an enclosing block is judged apart
from the gates inside it; modules are found by `#[path]` and `mod DIR;` text,
not by the module tree; quoted YAML comments, blank lines in folded blocks and
glob test selectors are not decoded the way Cargo and YAML do. Input it cannot
read at all (an unbalanced quote in a command, a cfg attribute with a stray
token) stops the check with the file and line; it is never skipped.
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
    "scripts/ci/hermetic-namespace.sh": (
        ["bench-offline"],
        ["--features bench-offline", "--no-run",
         'cargo test --locked --features bench-offline --no-run --message-format=json >"${work}/build.json"',
         'run_as_user timeout --kill-after=30 "${limit}" "${bin}"'],
    ),
}

RUNNERS = ("run_counted_test.sh", "run_exact_test.sh")


def load_metadata(path, root):
    if path:
        text = Path(path).read_text()
    else:
        run = subprocess.run(["cargo", "metadata", "--no-deps", "--format-version", "1"],
                             cwd=root, capture_output=True, text=True)
        if run.returncode:
            raise SystemExit(f"error: cargo metadata failed:\n{run.stderr}")
        text = run.stdout
    meta = json.loads(text)
    manifest = (Path(root) / "Cargo.toml").resolve()
    for pkg in meta["packages"]:
        if Path(pkg["manifest_path"]).resolve() == manifest:
            return pkg
    raise SystemExit(f"error: no package with manifest {manifest} in the metadata")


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
    """Executable command text of the workflow as (line, text): the values of
    command: and run: (a plain scalar, a folded >- block or a | block), comments
    dropped; `line` is where the key stands."""
    lines = Path(workflow).read_text().splitlines()
    texts, i = [], 0
    while i < len(lines):
        m = re.match(r"^(\s*)(-\s+)?(command|run):\s*(.*)$", lines[i])
        if not m:
            i += 1
            continue
        key_indent = len(m.group(1)) + (2 if m.group(2) else 0)
        rest, block, line = m.group(4), [], i + 1
        i += 1
        while i < len(lines) and (not lines[i].strip() or
                                  len(lines[i]) - len(lines[i].lstrip()) > key_indent):
            block.append(lines[i].strip())
            i += 1
        body = [b for b in block if b and not b.startswith("#")]
        if rest.strip() in ("|", "|-", "|+"):
            # Shell continuation lines are one command.
            texts.append((line, "\n".join(body).replace("\\\n", " ")))
        elif rest.strip() in (">", ">-", ">+"):
            texts.append((line, " ".join(body)))
        else:
            texts.append((line, " ".join([scalar(rest)] + body)))
    return texts


def scalar(text):
    """The value of a one-line YAML scalar: a double-quoted one is decoded as
    JSON is, a single-quoted one has its doubled quotes undone."""
    text = text.strip()
    if text.startswith('"') and text.endswith('"') and len(text) > 1:
        try:
            return json.loads(text)
        except ValueError:
            return text[1:-1]
    if text.startswith("'") and text.endswith("'") and len(text) > 1:
        return text[1:-1].replace("''", "'")
    return text


ENV_ASSIGN = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*=")


def split_shell(command):
    """The commands of a shell text, split at `&&`, `||`, `;` and newlines that
    stand outside quotes and outside a `#` comment."""
    parts, cur, quote, i = [], [], "", 0
    while i < len(command):
        c = command[i]
        if c == "\\" and quote != "'" and i + 1 < len(command):
            cur.append(command[i:i + 2])
            i += 2
            continue
        if quote:
            quote = "" if c == quote else quote
        elif c in "'\"":
            quote = c
        elif c == "#" and (not cur or cur[-1].isspace()):
            while i < len(command) and command[i] != "\n":
                i += 1
            continue
        elif c in ";\n" or command[i:i + 2] in ("&&", "||"):
            parts.append("".join(cur))
            cur, i = [], i + (2 if c in "&|" else 1)
            continue
        cur.append(c)
        i += 1
    parts.append("".join(cur))
    return parts


def parse_rows(command, root_package, root=".", where="the workflow"):
    """The rows a command text makes: every cargo test, counted or exact
    wrapper, or script row in command position of one of its `&&`, `;` or
    newline separated commands (after `NAME=value` words; trailing comments,
    echo and printf make none). A command that cannot be split into words
    (an unbalanced quote) stops the check, naming `where`."""
    rows = []
    for part in split_shell(command):
        try:
            tokens = shlex.split(part, comments=True)
        except ValueError as error:
            raise SystemExit(f"error: {where}: cannot read this command ({error}): {part.strip()}")
        while tokens and ENV_ASSIGN.match(tokens[0]):
            tokens.pop(0)
        if tokens[:1] in (["bash"], ["sh"]) and len(tokens) > 1:
            tokens = tokens[1:]
        if not tokens:
            continue
        head, rest = tokens[0], tokens[1:]
        if head in SCRIPT_ROWS:
            features, needles = SCRIPT_ROWS[head]
            text = (Path(root) / head).read_text()
            missing = [n for n in needles if n not in text]
            if missing:
                raise SystemExit(f"error: {head} no longer holds {missing}")
            rows.append({"features": set(features), "all_features": False,
                         "no_default": False, "targets": [], "selector": False,
                         "all_tests": False})
            continue
        if head.endswith(RUNNERS):
            if "cargo" in rest and rest[rest.index("cargo") + 1:][:1] == ["test"]:
                args = rest[rest.index("cargo") + 2:]
            elif head.endswith("run_exact_test.sh"):
                args = rest[1:]
            else:
                continue
        elif head == "cargo" and rest[:1] == ["test"]:
            args = rest[1:]
        else:
            continue
        row = parse_args(args, root_package)
        if row:
            rows.append(row)
    return rows


def parse_args(args, root_package):
    """The row of one `cargo test` argument list, or None when it runs no test
    of this package (a listing, a compile only, doctests only, only the ignored
    tests, another package)."""
    libtest = []
    if "--" in args:
        libtest, args = args[args.index("--") + 1:], args[:args.index("--")]
    if "--list" in libtest or ("--ignored" in libtest and "--include-ignored" not in libtest):
        return None
    flat = []
    for a in args:
        if a.startswith("--") and "=" in a:
            flat.extend(a.split("=", 1))
        elif a[:2] in ("-F", "-p") and len(a) > 2:
            flat.extend([a[:2], a[2:]])
        else:
            flat.append(a)
    row = {"features": set(), "all_features": False, "no_default": False,
           "targets": [], "selector": False, "all_tests": False}
    packages, other, workspace = [], False, False
    i = 0
    while i < len(flat):
        a, value = flat[i], (flat[i + 1] if i + 1 < len(flat) else "")
        if a in ("--features", "-F"):
            row["features"] |= {f for f in re.split(r"[,\s]+", value) if f}
        elif a == "--all-features":
            row["all_features"] = True
        elif a == "--no-default-features":
            row["no_default"] = True
        elif a == "--test":
            row["targets"].append(value)
            row["selector"] = True
        elif a in ("--tests", "--all-targets"):
            row["all_tests"] = row["selector"] = True
        elif a in ("--lib", "--bins", "--examples", "--benches", "--bin", "--example",
                   "--bench"):
            row["selector"] = True
        elif a in ("--no-run", "--doc"):
            return None
        elif a in ("-p", "--package"):
            packages.append(value)
        elif a in ("--workspace", "--all"):
            workspace = True
        elif a == "--manifest-path":
            other = True
        # flags that take a value consume it; the rest stand alone
        i += 1 + (a in ("--features", "-F", "--test", "--bin", "--example", "--bench",
                        "-p", "--package", "--manifest-path", "--exclude", "--target",
                        "--profile", "--jobs", "-j", "--color", "--message-format"))
    if other or (packages and root_package not in packages and not workspace):
        return None
    return row


TOKEN = re.compile(r'[A-Za-z_][A-Za-z0-9_]*|"(?:\\.|[^"\\])*"|[(),=]')


def parse_cfg(tokens, i=0):
    """One cfg predicate as a tuple: ("kv", key, value), ("flag", name) or
    (all|any|not, [children]); and the index after it."""
    name = tokens[i]
    if i + 1 < len(tokens) and tokens[i + 1] == "(":
        i, kids = i + 2, []
        while tokens[i] != ")":
            kid, i = parse_cfg(tokens, i)
            kids.append(kid)
            i += tokens[i] == ","
        return (name, kids), i + 1
    if i + 1 < len(tokens) and tokens[i + 1] == "=":
        return ("kv", name, tokens[i + 2].strip('"')), i + 3
    return ("flag", name), i + 1


def holds(node, enabled):
    """True, False or None (unknown: a flag or key this check does not model)
    for a cfg predicate when exactly the features `enabled` are on."""
    kind = node[0]
    if kind == "kv":
        return (node[2] in enabled) if node[1] == "feature" else None
    if kind == "flag":
        return None
    kids = [holds(k, enabled) for k in node[1]]
    if kind == "not":
        return None if kids[0] is None else not kids[0]
    if kind == "all":
        return False if False in kids else (None if None in kids else True)
    if kind == "any":
        return True if True in kids else (None if None in kids else False)
    return None


def mask(text, strings=True):
    """`text` with the inside of comments, string literals and character
    literals blanked (same length, newlines kept), so what is left is code;
    with strings=False only the comments are blanked."""
    out, i, n = list(text), 0, len(text)

    def blank(a, b):
        for k in range(a, min(b, n)):
            if out[k] != "\n":
                out[k] = " "

    def blank_string(a, b):
        if strings:
            blank(a, b)

    while i < n:
        two = text[i:i + 2]
        if two == "//":
            j = text.find("\n", i)
            j = n if j < 0 else j
            blank(i, j)
            i = j
        elif two == "/*":
            depth, j = 1, i + 2
            while j < n and depth:
                step = text[j:j + 2]
                depth += 1 if step == "/*" else -1 if step == "*/" else 0
                j += 2 if step in ("/*", "*/") else 1
            blank(i, j)
            i = j
        elif text[i] == "r" and re.match(r'r#*"', text[i:i + 8]) and not (
                i and (text[i - 1].isalnum() or text[i - 1] == "_")):
            hashes = len(re.match(r"r(#*)", text[i:]).group(1))
            end = '"' + "#" * hashes
            j = text.find(end, i + 2 + hashes)
            j = n if j < 0 else j + len(end)
            blank_string(i + 1, j)
            i = j
        elif text[i] == '"':
            j = i + 1
            while j < n and text[j] != '"':
                j += 2 if text[j] == "\\" else 1
            blank_string(i + 1, j)
            i = j + 1
        elif text[i] == "'" and re.match(r"'(\\.[^']*|[^'\\])'", text[i:i + 12]):
            j = text.find("'", i + 2 if text[i + 1] == "\\" else i + 2) + 1
            blank_string(i + 1, j - 1)
            i = j
        else:
            i += 1
    return "".join(out)


def gates(text, where="a Rust file"):
    """The gates of `text` as cfg trees that name a Cargo feature. Every inner
    `#![cfg(...)]` applies to the whole file, so it joins each item gate; the
    outer `#[cfg(...)]` attributes stacked on one item are one gate (all of
    them). Comments and string contents outside attributes are not code. A cfg
    attribute this reader cannot parse (unbalanced, an unexpected token) stops
    the check naming `where` and the line."""
    code, clean = mask(text), mask(text, strings=False)
    inner, groups, last_end = [], [], 0
    for m in re.finditer(r"#\s*(!?)\s*\[\s*cfg\s*\(", code):
        depth, i = 1, m.end()
        while i < len(code) and depth:
            depth += {"(": 1, ")": -1}.get(code[i], 0)
            i += 1
        place = f"{where}:{text[:m.start()].count(chr(10)) + 1}"
        if depth:
            raise SystemExit(f"error: {place}: unbalanced parentheses in a cfg attribute")
        expr = clean[m.end():i - 1]
        tokens = TOKEN.findall(expr)
        try:
            tree, end = parse_cfg(tokens)
        except (IndexError, ValueError):
            raise SystemExit(f"error: {place}: cannot read this cfg attribute: cfg({expr})")
        if end != len(tokens) or re.sub(TOKEN, "", expr).replace(",", "").strip():
            raise SystemExit(f"error: {place}: cannot read this cfg attribute: cfg({expr})")
        if m.group(1) and "{" not in code[:m.start()]:
            inner.append(tree)
        elif m.group(1):
            groups.append([tree])  # an inner gate of an inline module: its own gate
        elif groups and re.fullmatch(r"(\s|#\s*\[[^\]]*\])*", code[last_end:m.start()]):
            groups[-1].append(tree)
        else:
            groups.append([tree])
        last_end = max(code.find("]", i), i - 1) + 1
    trees = [("all", inner + g) for g in groups] or ([("all", inner)] if inner else [])
    return [t for t in trees if features_of(t)]


def features_of(node):
    """Every feature a cfg predicate names, under any operator."""
    if node[0] == "kv":
        return {node[2]} if node[1] == "feature" else set()
    if node[0] == "flag":
        return set()
    return set().union(*(features_of(k) for k in node[1])) if node[1] else set()


def targets_of(root, tests_dir, pkg):
    """{target name: [path, [cfg trees], text]}: every integration test target
    (cargo's own list, plus any tests/*.rs it does not name) with the gates of
    its own text, those of the files it pulls in from a subdirectory (a
    `#[path = "D/f.rs"]` naming the file, else a `mod D`), and its
    required-features as an all(...) predicate."""
    root, tests = Path(root).resolve(), Path(tests_dir).resolve()
    out, seen = {}, set()

    def add(name, path):
        path = Path(path).resolve()
        if path.is_file() and path not in seen:
            seen.add(path)
            out[name] = [path.relative_to(root).as_posix(), [], path.read_text()]

    for target in pkg.get("targets", []):
        if "test" in target["kind"]:
            add(target["name"], target.get("src_path") or tests / f"{target['name']}.rs")
            need = target.get("required-features") or []
            if need and target["name"] in out:
                out[target["name"]][1].append(
                    ("all", [("kv", "feature", f) for f in need]))
    for path in sorted(tests.glob("*.rs")):
        add(path.stem, path)
    for sub in sorted(p for p in tests.rglob("*.rs") if p.resolve() not in seen):
        found = gates(sub.read_text(), sub)
        if not found:
            continue
        rel = sub.relative_to(tests).as_posix()
        top = sub.relative_to(tests).parts[0]
        owners = [n for n, (_, _, text) in out.items()
                  if re.search(rf"[\"']{re.escape(rel)}[\"']", text)
                  or re.search(rf"\bmod\s+{re.escape(top)}\s*;", text)]
        if not owners:
            raise SystemExit(f"error: {sub} has gates but no test file pulls it in")
        for name in owners:
            out[name][1].extend(found)
    for name, (path, req, text) in out.items():
        req.extend(gates(text, path))
    return out


def selects(row, name):
    return row["all_tests"] or name in row["targets"] or not row["selector"]


def check(root, workflow, tests_dir, pkg):
    features = pkg["features"]
    default = closure(features.get("default", []), features)
    commands = command_texts(workflow)
    rows = [r for line, c in commands
            for r in parse_rows(c, pkg["name"], root, f"{workflow}:{line}")]
    if not rows:
        raise SystemExit("error: no test row found in the workflow")
    for row in rows:
        row["enabled"] = set(features) if row["all_features"] else (
            closure(row["features"], features)
            | (set() if row["no_default"] else default | {"default"}))
    targets = targets_of(root, tests_dir, pkg)
    if not targets:
        raise SystemExit(f"error: no test file under {tests_dir}")
    if not any(trees for _, trees, _ in targets.values()):
        raise SystemExit("error: no gated test target found: the scan reads nothing")
    problems, needed = [], set()
    for name, (path, trees, _) in sorted(targets.items()):
        for tree in trees:
            unknown = features_of(tree) - set(features)
            if unknown:
                problems.append(f"{path}: unknown feature {sorted(unknown)}")
            elif not any(selects(r, name) and holds(tree, r["enabled"]) is not False
                         for r in rows):
                needed.add(("file", path))
                if ("file", path) not in EXCUSES:
                    problems.append(f"{path}: gated on {sorted(features_of(tree))} and no "
                                    f"test row turns that gate on and runs {name}")
    enabled_anywhere = set().union(*(r["enabled"] for r in rows))
    for feature in sorted(set(features) - default - {"default"}):
        if feature not in enabled_anywhere:
            needed.add(("feature", feature))
            if ("feature", feature) not in EXCUSES:
                problems.append(f"feature {feature}: no test row enables it")
    for key in sorted(set(EXCUSES) - needed):
        problems.append(f"EXCUSES has {key} but it is not needed any more: remove it")
    return problems, len(rows), sum(1 for _, trees, _ in targets.values() if trees)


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
