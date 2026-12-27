#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
# nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.

"""The third-party licence file of the nab downloads (MIK-11557).

    third_party_licenses.py --check    regenerate and compare with THIRD-PARTY-LICENSES (CI, release)
    third_party_licenses.py --write    regenerate the file

Reads `cargo metadata --locked` once per release target (the table below equals the
release workflow's matrix), keeps what is linked into a binary (normal dependencies
of the `nab` package, vendored path crates included, workspace members left out),
unions the targets, and prints one text: every package with its licence expression
and source, then each distinct licence or notice text once. A package whose licence
is not permissive, or that ships no text, is an error until a reviewed row exists.
Standard library only; cargo itself does the resolving.
"""

import hashlib
import json
import os
import re
import subprocess
import sys

SCRIPTS = os.path.dirname(os.path.realpath(__file__))
ROOT = os.path.normpath(os.path.join(SCRIPTS, os.pardir, os.pardir))
OUTPUT = os.path.join(ROOT, "THIRD-PARTY-LICENSES")

REDUCED = ["--no-default-features", "--features", "cli,http3,analyze,browser-launcher,js-dom-full"]
# Each release target with the cargo arguments of its build (release.yml matrix).
TARGETS = {
    "aarch64-apple-darwin": [],
    "x86_64-apple-darwin": [],
    "x86_64-unknown-linux-gnu": [],
    "aarch64-unknown-linux-gnu": REDUCED,
    "x86_64-unknown-linux-musl": REDUCED,
    "aarch64-unknown-linux-musl": REDUCED,
    "x86_64-pc-windows-msvc": [],
}
PERMISSIVE = {
    "MIT", "MIT-0", "Apache-2.0", "BSD-2-Clause", "BSD-3-Clause", "ISC", "Zlib", "Unicode-3.0", "Unicode-DFS-2016",
    "Unlicense", "0BSD", "CC0-1.0", "CDLA-Permissive-2.0", "BSL-1.0",
}
EXCEPTION_IDS = {"LLVM-exception"}
# The registry a package must come from (cargo reports either form of the crates.io index);
# a path crate (source None) is vendored in this repository. Anything else is refused.
CRATES_IO = "registry+https://github.com/rust-lang/crates.io-index"
CRATES_IO_SOURCES = {CRATES_IO, "sparse+https://index.crates.io/"}
# Phrases that must all appear in a licence's text, and one that must not, so "used under X" is only
# claimed when a shipped file really holds X's terms (and not a close relative's).
MARKERS = {
    "MIT": ("permission is hereby granted", "above copyright notice"), "MIT-0": ("permission is hereby granted",),
    "Apache-2.0": ("apache license", "terms and conditions for use, reproduction"),
    "BSD-2-Clause": ("redistribution and use in source and binary forms",),
    "BSD-3-Clause": ("redistribution and use in source and binary forms", "neither the name of"),
    "ISC": ("permission to use, copy, modify", "above copyright notice"), "0BSD": ("permission to use, copy, modify",),
    "Zlib": ("altered source versions",), "Unicode-3.0": ("unicode license v3",),
    "Unicode-DFS-2016": ("unicode, inc. license agreement",), "Unlicense": ("unencumbered",),
    "CC0-1.0": ("creative commons",), "CDLA-Permissive-2.0": ("community data license",),
    "BSL-1.0": ("boost software license",), "MPL-2.0": ("mozilla public license", "version 2.0"),
}
FORBIDDEN = {"MIT-0": "above copyright notice", "BSD-2-Clause": "neither the name of", "0BSD": "above copyright notice"}
# The text that an exception adds to the licence it modifies.
EXCEPTION_MARKERS = {"LLVM-exception": ("llvm exceptions to the apache 2.0 license", "embedded into an object form")}
RUST_STD = "https://github.com/rust-lang/rust/tree/20ddd01716a87c0fcf06ae4752d85a4abc15bcdf (release 1.100.1)"
# Reviewed packages whose licence is not permissive: (name, version) -> reason. A new version is a new review.
MPL = "MPL-2.0, file-level copyleft: the unmodified crates.io release, its source address is printed in THIRD-PARTY-LICENSES; inside nab also used under AGPL-3.0 (MPL section 3.3)"
EXCEPTIONS = {
    ("cssparser", "0.36.0"): MPL,
    ("cssparser", "0.38.0"): MPL,
    ("cssparser-macros", "0.6.1"): MPL,
    ("cssparser-macros", "0.7.1"): MPL,
    ("dtoa-short", "0.3.5"): MPL,
    ("option-ext", "0.2.0"): MPL,
    ("selectors", "0.33.0"): MPL,
    ("selectors", "0.41.0"): MPL,
}
TEXT_NAME = re.compile(r"^(LICEN[CS]E|COPYING|COPYRIGHT|PATENTS|UNLICENSE|NOTICE)", re.IGNORECASE)
TEXT_DIRS = ("LICENSES", "licenses", "LICENSE", "license")


class LicenceError(Exception):
    pass


def uses_musl(target):
    return target.endswith("-musl")


def tokens(expr):
    return re.findall(r"\(|\)|/|[^\s()/]+", expr)


def alternatives(expr):
    """The permissive ways to satisfy an SPDX expression, each a tuple of licence ids that must all apply
    (OR adds a way; AND combines). Empty when no permissive way exists or the expression does not parse."""
    toks = tokens(expr)
    pos = 0

    def peek():
        return toks[pos] if pos < len(toks) else None

    def take():
        nonlocal pos
        if pos >= len(toks):
            raise ValueError("unexpected end")
        pos += 1
        return toks[pos - 1]

    def atom():
        tok = peek()
        if tok is None:
            raise ValueError("empty")
        if tok == "(":
            take()
            value = disjunction()
            if peek() != ")":
                raise ValueError("unclosed")
            take()
            return value
        take()
        ok = tok in PERMISSIVE
        chosen_id = tok
        if peek() == "WITH":
            take()
            exception = take()  # consume it even when the licence already failed
            ok = ok and exception in EXCEPTION_IDS
            chosen_id = f"{tok} WITH {exception}"
        return [(chosen_id,)] if ok else []

    def conjunction():
        value = atom()
        while peek() == "AND":
            take()
            right = atom()
            value = [left + more for left in value for more in right]
        return value

    def disjunction():
        value = conjunction()
        while peek() in ("OR", "/"):
            take()
            value = value + conjunction()
        return value

    try:
        value = disjunction()
    except ValueError:
        return []
    return value if pos == len(toks) else []


def permissive(expr):
    """True when the SPDX expression can be satisfied by permissive terms only."""
    return bool(alternatives(expr))


def flat(text):
    """Lower-case text on one line, comment markers at line starts dropped, so a phrase wrapped over
    lines or written as a source comment still matches."""
    text = re.sub(r"(?m)^\s*(//+|#+|\*+)", " ", text.lower())
    return " ".join(text.split())


def holds(flats, licence_id):
    """True when one of the flattened texts `flats` holds the terms of the licence id (`X` or `X WITH E`);
    the exception's text may be in another file. A text with a phrase the licence forbids does not count."""
    base, _, exception = licence_id.partition(" WITH ")
    if not any(all(p in one for p in MARKERS[base]) and FORBIDDEN.get(base, "\0") not in one for one in flats):
        return False
    return not exception or any(all(p in one for p in EXCEPTION_MARKERS[exception]) for one in flats)


def chosen(expr, texts):
    """The first permissive alternative whose licence texts the package really ships, or None."""
    flats = [flat(text) for text in texts.values()]
    for ids in alternatives(expr):
        if all(holds(flats, i) for i in ids):
            return ids
    return None


NATIVE_SOURCE = re.compile(r"\.(c|cc|cpp|cxx|c\+\+|h|hh|hpp|hxx|inl|S|s|asm)$")
SKIP_DIRS = {"test", "tests", "examples", "benches", "fuzz", "target", ".git"}


def native_notices(folder):
    """Relative path -> notice files anywhere below `folder` (test and example folders aside), but only
    when the package ships C, C++ or assembly sources: those are the vendored libraries that are linked
    into the binary and carry their own terms (aws-lc, BoringSSL, zstd, ring's fiat)."""
    notices, has_native = [], False
    for root, dirs, files in os.walk(folder):
        dirs[:] = sorted(d for d in dirs if d not in SKIP_DIRS)
        has_native = has_native or any(NATIVE_SOURCE.search(f) for f in files)
        if root != folder:
            notices += [os.path.relpath(os.path.join(root, f), folder) for f in sorted(files) if TEXT_NAME.match(f)]
    return notices if has_native else []


def text_files(folder, license_file):
    """Relative name -> text of every licence or notice file a package ships (top level, one level of
    LICENSES-style folders, the manifest's `license-file`, and the notices of vendored native code)."""
    names = []
    for entry in sorted(os.listdir(folder)):
        path = os.path.join(folder, entry)
        if os.path.isfile(path) and TEXT_NAME.match(entry):
            names.append(entry)
        elif os.path.isdir(path) and entry in TEXT_DIRS:
            names += [f"{entry}/{inner}" for inner in sorted(os.listdir(path)) if os.path.isfile(os.path.join(path, inner))]
    names += [n for n in native_notices(folder) if n not in names]
    if license_file and license_file not in names and os.path.isfile(os.path.join(folder, license_file)):
        names.append(license_file)
    found = {}
    for name in names:
        with open(os.path.join(folder, name), encoding="utf-8", errors="replace") as handle:
            found[name] = handle.read()
    return found


def collect(documents):
    """(name, version) -> package facts, unioned over the cargo metadata documents (one per target)."""
    found = {}
    for doc in documents:
        packages = {p["id"]: p for p in doc["packages"]}
        # First-party workspace members are not third-party code; one under third_party/ of this
        # checkout is, even if cargo enrols it as a member.
        def first_party(manifest):
            path = os.path.normpath(manifest)
            if path.startswith(ROOT + os.sep):
                path = os.path.relpath(path, ROOT)
            return "third_party" not in path.replace(os.sep, "/").split("/")
        members = {m for m in doc["workspace_members"] if first_party(packages[m]["manifest_path"])}
        nodes = {n["id"]: n for n in doc["resolve"]["nodes"]}
        seen, stack = set(), [doc["resolve"]["root"]]
        while stack:
            pid = stack.pop()
            if pid in seen:
                continue
            seen.add(pid)
            stack += [dep["pkg"] for dep in nodes[pid]["deps"] if any(k["kind"] is None for k in dep["dep_kinds"])]
        for pid in seen - members:
            p = packages[pid]
            key = (p["name"], p["version"])
            source = p.get("source")
            if key in found:
                if found[key]["source"] != source:
                    raise LicenceError(f"{key[0]} {key[1]} comes from two sources: {found[key]['source']} and {source}")
                continue
            folder = os.path.dirname(p["manifest_path"])
            found[key] = {
                "license": p.get("license"), "source": source,
                "texts": text_files(folder, p.get("license_file")),
                "repository": p.get("repository"),
            }
    return found


def normal(text):
    return text.replace("\r\n", "\n").strip() + "\n"


HEADER = """\
nab third-party licences

nab is licensed under AGPL-3.0-only (LICENSE, NOTICE). The release binaries also contain the packages
listed below, each under the licence shown, and the code in the section "Native code".
The list is the union over the seven release targets: a package that only one platform needs
is listed once, and is not necessarily in every download. Build-time tools (build dependencies)
are not distributed and are not listed.
The full text of every licence and notice file those packages ship follows the list.
This file is generated by scripts/ci/third_party_licenses.py from Cargo.lock; do not edit it."""


def source_of(name, version, info):
    if info["source"] is None:
        return "vendored in the nab repository (third_party/)"
    return f"https://crates.io/crates/{name}/{version}"


def load_upstream(folder=None):
    """(name, version) -> (source address, text) from INDEX in third_party/licenses/upstream: licence files
    taken from a crate's own repository at the released version. Every file is checked against its sha256."""
    folder = folder or os.path.join(ROOT, "third_party", "licenses", "upstream")
    index = os.path.join(folder, "INDEX")
    if not os.path.isfile(index):
        return {}
    found = {}
    with open(index, encoding="utf-8") as handle:
        rows = [line.split() for line in handle if line.strip() and not line.startswith("#")]
    for name, version, kind, address, digest, filename in rows:
        if kind not in ("text", "statement"):
            raise LicenceError(f"{name} {version}: kind {kind!r} in the upstream INDEX is neither text nor statement")
        with open(os.path.join(folder, filename), "rb") as handle:
            data = handle.read()
        if hashlib.sha256(data).hexdigest() != digest:
            raise LicenceError(f"{name} {version}: the file {filename} does not match its sha256 in the upstream INDEX")
        found[(name, version)] = (kind, address, data.decode("utf-8"))
    return found


def load_standard():
    """licence id -> the one standard text, for crates that offer that licence but ship no file."""
    found = {}
    for licence in ("Apache-2.0", "Apache-2.0 WITH LLVM-exception", "MIT-permission"):
        path = os.path.join(ROOT, "third_party", "licenses", licence.replace(" ", "-"))
        if os.path.isfile(path):
            with open(path, encoding="utf-8") as handle:
                found[licence] = handle.read()
    return found


def statement_text(expr, address, statement, permission):
    """For a crate whose project publishes no licence text: the declaration, what the project does
    publish word for word, then the bare permission text. No copyright line is composed."""
    return (f"declared licence: {expr}; the project publishes no licence text or copyright line\n\n"
            f"what the project publishes ({address}):\n\n{normal(statement)}\n"
            f"the {expr} permission text, without a copyright line:\n\n{normal(permission)}")


def entry(name, version, info, exceptions, standard, upstream):
    """(listing lines, {text name: text}) of one package, or LicenceError saying what is missing."""
    expr = info["license"] or ""
    if info["source"] is not None and info["source"] not in CRATES_IO_SOURCES:
        raise LicenceError(f"{name} {version}: source {info['source']} is neither crates.io nor this repository; "
                           f"only those two are reviewed")
    reviewed = exceptions.get((name, version)) if info["source"] in CRATES_IO_SOURCES and expr == "MPL-2.0" else None
    if not permissive(expr) and not reviewed:
        raise LicenceError(f"{name} {version}: licence {expr!r} is not permissive; replace the crate, or add a reviewed "
                           f"row to EXCEPTIONS in scripts/ci/third_party_licenses.py")
    texts = dict(info["texts"])
    line = f"{name} {version} | {expr or 'no SPDX expression'} | {source_of(name, version, info)}"
    if permissive(expr):
        used = chosen(expr, texts)
        note = ""
        if used is None:
            held = "no licence file" if not texts else "no licence file holding its terms"
            standard_id = next((ids[0] for ids in alternatives(expr) if len(ids) == 1 and ids[0] in standard
                                and ids[0] != "MIT-permission"), None)
            if standard_id:
                used, note = (standard_id,), f"; the package ships {held}"
                texts = {**texts, f"{standard_id} (standard text)": standard[standard_id]}
            elif (name, version) in upstream and info["source"] in CRATES_IO_SOURCES:
                kind, address, text = upstream[(name, version)]
                if kind == "statement":
                    if ("MIT",) not in alternatives(expr) or "MIT-permission" not in standard:
                        raise LicenceError(f"{name} {version}: a statement-only row needs an MIT licence and the MIT-permission "
                                           f"text in third_party/licenses/")
                    used, note = ("MIT",), "; declared licence only, the project publishes no licence text"
                    texts = {**texts, "statement": statement_text(expr, address, text, standard["MIT-permission"])}
                else:
                    used = chosen(expr, {**texts, "upstream licence file": text})
                    if used is None:
                        raise LicenceError(f"{name} {version}: the upstream file {address} and the shipped files "
                                           f"({', '.join(sorted(texts)) or 'none'}) do not hold the terms of {expr!r}")
                    texts, note = {**texts, "upstream licence file": text}, f"; licence text from {address}"
            else:
                raise LicenceError(f"{name} {version}: the package ships {held} for {expr!r} (files seen: "
                                   f"{', '.join(sorted(texts)) or 'none'}); add its upstream licence file "
                                   f"(name, version, address, sha256) to third_party/licenses/upstream/INDEX")
        if note or any(word in ("OR", "/", "WITH") for word in tokens(expr)):
            line += f"\n    used under: {' AND '.join(used)}{note}"
    elif not holds([flat(t) for t in texts.values()], "MPL-2.0"):
        if (name, version) in upstream and upstream[(name, version)][0] == "text" and info["source"] in CRATES_IO_SOURCES:
            address, text = upstream[(name, version)][1:]
            texts = {**texts, "upstream licence file": text}
            line += f"\n    licence text: {address}"
        else:
            raise LicenceError(f"{name} {version}: no licence text found in the package; add a reviewed text for it")
    if reviewed:
        line += f"\n    reviewed: {reviewed}"
        line += f"\n    source of this version: https://static.crates.io/crates/{name}/{name}-{version}.crate"
    return line, texts


def problems(packages, exceptions=None, standard=None, upstream=None):
    """Every package that fails, as a message each (the whole list, not only the first)."""
    exceptions = EXCEPTIONS if exceptions is None else exceptions
    standard = load_standard() if standard is None else standard
    upstream = load_upstream() if upstream is None else upstream
    found = []
    for (name, version), info in sorted(packages.items()):
        try:
            entry(name, version, info, exceptions, standard, upstream)
        except LicenceError as error:
            found.append(str(error))
    return found


def render(packages, native, header=HEADER, exceptions=None, standard=None, upstream=None):
    """The whole file for `packages` (from collect) and the `native` runtimes [(name, licence, text)]."""
    exceptions = EXCEPTIONS if exceptions is None else exceptions
    standard = load_standard() if standard is None else standard
    upstream = load_upstream() if upstream is None else upstream
    lines, texts = [], {}
    for (name, version), info in sorted(packages.items()):
        line, own = entry(name, version, info, exceptions, standard, upstream)
        lines.append(line)
        for text in own.values():
            texts.setdefault(hashlib.sha256(normal(text).encode()).hexdigest(), (normal(text), set()))[1].add(f"{name} {version}")
    out = [header.rstrip("\n"), "", f"PACKAGES ({len(lines)})", "", *lines, "", "LICENCE AND NOTICE TEXTS", ""]
    for text, users in sorted(texts.values(), key=lambda pair: sorted(pair[1])[0]):
        out += ["=" * 78, "Used by: " + ", ".join(sorted(users)), "=" * 78, text.rstrip("\n"), ""]
    if native:
        out += ["NATIVE CODE", ""]
        for name, licence, text in native:
            out += ["=" * 78, f"{name} | {licence}", "=" * 78, normal(text).rstrip("\n"), ""]
    return "\n".join(out) + "\n"


def compare(new, path):
    """(exit code, message): 0 when the committed file equals `new`."""
    try:
        with open(path, encoding="utf-8") as handle:
            old = handle.read()
    except FileNotFoundError:
        old = None
    if old == new:
        return 0, ""
    why = "does not exist" if old is None else "is out of date with Cargo.lock"
    return 1, f"THIRD-PARTY-LICENSES {why}; run: python3 scripts/ci/third_party_licenses.py --write"


def metadata(target, args):
    done = subprocess.run(["cargo", "metadata", "--locked", "--format-version", "1", "--filter-platform", target, *args],
                          cwd=ROOT, capture_output=True, text=True, check=False)
    if done.returncode:
        raise LicenceError(f"cargo metadata failed for {target}: {done.stderr.strip()[:400]}")
    return json.loads(done.stdout)


def generate():
    packages = collect([metadata(target, args) for target, args in TARGETS.items()])
    native = []
    if any(uses_musl(t) for t in TARGETS):
        musl = os.path.join(ROOT, "third_party", "licenses", "musl-COPYRIGHT")
        if not os.path.isfile(musl) or os.path.getsize(musl) == 0:
            raise LicenceError("third_party/licenses/musl-COPYRIGHT is missing or empty: put musl's own COPYRIGHT file there "
                               "(upstream https://git.musl-libc.org/cgit/musl/plain/COPYRIGHT, the release Rust links); "
                               "the static musl binaries contain that code")
        with open(musl, encoding="utf-8") as handle:
            native.append(("musl libc (linked into the two static Linux musl binaries)", "MIT", handle.read()))
    # The Rust standard library is linked statically into every binary and is not in Cargo.lock.
    # Its project's own files, taken from the repository at a release commit (see RUST_STD).
    parts = []
    for name in ("COPYRIGHT", "LICENSE-MIT"):
        path = os.path.join(ROOT, "third_party", "licenses", "rust-std", name)
        if not os.path.isfile(path) or os.path.getsize(path) == 0:
            raise LicenceError(f"third_party/licenses/rust-std/{name} is missing or empty: take it from {RUST_STD}")
        with open(path, encoding="utf-8") as handle:
            parts.append(handle.read())
    apache = load_standard().get("Apache-2.0")
    if apache:
        parts.append(apache)
    native.append((f"Rust standard library (linked statically into every binary; files from {RUST_STD}; "
                   f"the notices of its third-party parts are published with each release as COPYRIGHT-library.html)",
                   "MIT OR Apache-2.0", "\n\n".join(parts)))
    return render(packages, native)


def main(argv):
    if len(argv) != 2 or argv[1] not in ("--check", "--write", "--report"):
        print("usage: third_party_licenses.py --check | --write | --report", file=sys.stderr)
        return 2
    if argv[1] == "--report":
        # Every package that cannot be listed yet, all at once, so one run names everything to fix.
        try:
            found = problems(collect([metadata(target, args) for target, args in TARGETS.items()]))
        except LicenceError as error:
            print(f"::error::{error}", file=sys.stderr)
            return 1
        print("\n".join(found) if found else "ok: every package can be listed")
        return 1 if found else 0
    try:
        text = generate()
    except LicenceError as error:
        print(f"::error::{error}", file=sys.stderr)
        return 1
    if argv[1] == "--write":
        with open(OUTPUT, "w", encoding="utf-8") as handle:
            handle.write(text)
        return 0
    code, message = compare(text, OUTPUT)
    if message:
        print(f"::error::{message}", file=sys.stderr)
    return code


if __name__ == "__main__":
    sys.exit(main(sys.argv))

