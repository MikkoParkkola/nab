#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
# nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.

"""Builds and checks the npm tarball of the launcher (@mikkoparkkola/nab).

    launcher_package.py build --tag vX.Y.Z --cargo Cargo.toml \
        --release-sums checksums-sha256.txt --package-dir npm --out DIR
    launcher_package.py check --tarball T.tgz --tag vX.Y.Z --cargo Cargo.toml \
        --release-sums checksums-sha256.txt

build stamps the version (tag, Cargo.toml and the manifest must agree), bundles
the seven nab-mcp checksum lines of this release run, packs with `npm pack`,
checks the tarball and writes launcher-hashes.txt (SHA-256 and the SHA-512
integrity string npm reports). Nothing here publishes: publishing is the
operator's command.
"""

import argparse
import base64
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tarfile
import tomllib
ASSETS = [
    "nab-mcp-aarch64-apple-darwin",
    "nab-mcp-aarch64-unknown-linux-gnu",
    "nab-mcp-aarch64-unknown-linux-musl",
    "nab-mcp-x86_64-apple-darwin",
    "nab-mcp-x86_64-pc-windows-msvc.exe",
    "nab-mcp-x86_64-unknown-linux-gnu",
    "nab-mcp-x86_64-unknown-linux-musl",
]
EXPECTED_FILES = {
    "package/package.json",
    "package/bin/nab-mcp.js",
    "package/lib/core.js",
    "package/checksums-sha256.txt",
}
SEMVER = r"\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?"
# Repository licence texts, packed byte for byte beside the launcher (MIK-11557).
LICENCE_FILES = ["LICENSE", "NOTICE", "THIRD-PARTY-LICENSES", "COPYRIGHT-library.html"]
EXPECTED_FILES |= {f"package/{name}" for name in LICENCE_FILES}
FORBIDDEN_FIELDS = [
    "scripts", "dependencies", "devDependencies", "optionalDependencies",
    "peerDependencies", "bundleDependencies", "bundledDependencies",
]


class PackageError(Exception):
    pass


def parse_sums(text):
    """name -> hash from a sha256sum file; two different hashes for a name are an error."""
    found = {}
    for line in text.replace("\r\n", "\n").split("\n"):
        match = re.match(r"^([0-9a-fA-F]{64})[ \t]+\*?(.+)$", line.strip())
        if not match:
            continue
        digest, name = match.group(1).lower(), match.group(2)
        if found.setdefault(name, digest) != digest:
            raise PackageError(f"duplicate checksum lines for {name} (ambiguous)")
    return found


def bundle_lines(release_sums):
    """The text bundled in the package: the seven nab-mcp lines of this release, sorted."""
    sums = parse_sums(release_sums)
    missing = [name for name in ASSETS if name not in sums]
    if missing:
        raise PackageError("the release checksums have no line for: " + ", ".join(missing))
    return "".join(f"{sums[name]}  {name}\n" for name in sorted(ASSETS))


def cargo_version(text):
    try:
        version = tomllib.loads(text).get("package", {}).get("version")
    except tomllib.TOMLDecodeError as error:
        raise PackageError(f"Cargo.toml does not parse: {error}") from error
    if not isinstance(version, str):
        raise PackageError("no [package] version in Cargo.toml")
    return version


def resolve_version(tag, cargo):
    match = re.fullmatch(rf"v({SEMVER})", tag)
    if not match:
        raise PackageError(f"{tag!r} is not an exact version tag")
    if match.group(1) != cargo:
        raise PackageError(f"tag {tag} does not match the Cargo.toml version {cargo}")
    return cargo


def stamp(manifest, version):
    for field in FORBIDDEN_FIELDS:
        if field in manifest:
            raise PackageError(f"the manifest has {field}; the launcher has none")
    return {**manifest, "version": version}


def check_tarball(path, tag, cargo, release_sums, licence_dir):
    """Pack-and-compare: contents, stamped version, bundled hashes against the release."""
    version = resolve_version(tag, cargo)
    with tarfile.open(path, "r:gz") as tar:
        members = tar.getmembers()
        names = [member.name for member in members]
        if sorted(names) != sorted(EXPECTED_FILES) or not all(member.isreg() for member in members):
            raise PackageError(f"unexpected tarball contents: {sorted(names)}")
        manifest = json.load(tar.extractfile("package/package.json"))
        bundled = tar.extractfile("package/checksums-sha256.txt").read().decode()
        for name in LICENCE_FILES:
            with open(os.path.join(licence_dir, name), "rb") as handle:
                if tar.extractfile(f"package/{name}").read() != handle.read():
                    raise PackageError(f"packed {name} differs from the repository's {name}")
    if manifest.get("version") != version:
        raise PackageError(f"stamped version {manifest.get('version')} is not the release version {version}")
    for field in FORBIDDEN_FIELDS:
        if field in manifest:
            raise PackageError(f"the packed manifest has {field}")
    canonical = bundle_lines(release_sums)
    if bundled != canonical:
        expected, actual = parse_sums(canonical), parse_sums(bundled)
        for name in sorted(set(expected) | set(actual)):
            if expected.get(name) != actual.get(name):
                raise PackageError(f"bundled checksums differ from the release for {name}")
        raise PackageError("bundled checksums are not the canonical seven-line text of the release")
    return version


def hashes(path):
    with open(path, "rb") as handle:
        data = handle.read()
    return hashlib.sha256(data).hexdigest(), "sha512-" + base64.b64encode(hashlib.sha512(data).digest()).decode()


def build(args):
    with open(args.cargo, encoding="utf-8") as handle:
        version = resolve_version(args.tag, cargo_version(handle.read()))
    with open(args.release_sums, encoding="utf-8") as handle:
        release_sums = handle.read()
    # npm runs inside the stage folder, so a relative --out must be made absolute first.
    args.out = os.path.abspath(args.out)
    stage = os.path.join(args.out, "stage")
    shutil.rmtree(stage, ignore_errors=True)
    for part in ("bin", "lib"):
        shutil.copytree(os.path.join(args.package_dir, part), os.path.join(stage, part))
    with open(os.path.join(args.package_dir, "package.json"), encoding="utf-8") as handle:
        manifest = stamp(json.load(handle), version)
    with open(os.path.join(stage, "package.json"), "w", encoding="utf-8") as handle:
        json.dump(manifest, handle, indent=2)
        handle.write("\n")
    with open(os.path.join(stage, "checksums-sha256.txt"), "w", encoding="utf-8") as handle:
        handle.write(bundle_lines(release_sums))
    licence_dir = os.path.dirname(os.path.abspath(args.cargo))
    for name in LICENCE_FILES:
        shutil.copyfile(os.path.join(licence_dir, name), os.path.join(stage, name))
    try:
        cmd = ["npm", "pack", "--pack-destination", args.out]
        packed = subprocess.run(cmd, cwd=stage, check=True, capture_output=True, text=True)
    except subprocess.CalledProcessError as failure:
        raise PackageError(f"npm pack exited {failure.returncode}: {failure.stderr.strip()}") from failure
    tarball = os.path.join(args.out, packed.stdout.strip().splitlines()[-1])
    check_tarball(tarball, args.tag, version, release_sums, licence_dir)
    sha256, integrity = hashes(tarball)
    with open(os.path.join(args.out, "launcher-hashes.txt"), "w", encoding="utf-8") as handle:
        handle.write(f"tarball: {os.path.basename(tarball)}\nversion: {version}\nsha256: {sha256}\nintegrity: {integrity}\n")
    print(f"packed {tarball}\nsha256 {sha256}\nintegrity {integrity}")


def check(args):
    with open(args.cargo, encoding="utf-8") as cargo, open(args.release_sums, encoding="utf-8") as sums:
        version = check_tarball(args.tarball, args.tag, cargo_version(cargo.read()), sums.read(),
                                os.path.dirname(os.path.abspath(args.cargo)))
    print(f"ok: {args.tarball} is launcher {version}")


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)
    for name in ("build", "check"):
        p = sub.add_parser(name)
        p.add_argument("--tag", required=True)
        p.add_argument("--cargo", required=True)
        p.add_argument("--release-sums", required=True)
        if name == "build":
            p.add_argument("--package-dir", required=True)
            p.add_argument("--out", required=True)
        else:
            p.add_argument("--tarball", required=True)
    args = parser.parse_args(argv)
    try:
        (build if args.command == "build" else check)(args)
    except PackageError as error:
        print(f"::error::{error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
