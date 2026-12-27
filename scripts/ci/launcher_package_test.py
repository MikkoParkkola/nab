#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
# nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.

"""Tests of scripts/ci/launcher_package.py: the stamped version, the bundled
checksums and the packed tarball of the launcher, against a real release's
checksum file (v0.14.0)."""

import base64
import hashlib
import io
import json
import os
import shutil
import subprocess
import sys
import tarfile
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)

import launcher_package as lp  # noqa: E402

REAL = os.path.join(HERE, "..", "..", "npm", "test", "fixtures", "release-v0.14.0-checksums-sha256.txt")
MCP = [
    "nab-mcp-aarch64-apple-darwin",
    "nab-mcp-aarch64-unknown-linux-gnu",
    "nab-mcp-aarch64-unknown-linux-musl",
    "nab-mcp-x86_64-apple-darwin",
    "nab-mcp-x86_64-pc-windows-msvc.exe",
    "nab-mcp-x86_64-unknown-linux-gnu",
    "nab-mcp-x86_64-unknown-linux-musl",
]


LICENCES = ["LICENSE", "NOTICE", "THIRD-PARTY-LICENSES", "COPYRIGHT-library.html"]


def licence_text(name):
    return f"text of {name}\n"


def write_licences(folder):
    """Stand-ins for the repository's licence files, in `folder`."""
    for name in LICENCES:
        with open(os.path.join(folder, name), "w", encoding="utf-8") as handle:
            handle.write(licence_text(name))


def real_sums():
    with open(REAL, encoding="utf-8") as handle:
        return handle.read()


def good_tarball(path, version="0.14.0", mutate=None):
    """A tarball shaped like `npm pack` output, from the real checksum file."""
    files = {
        "package/package.json": json.dumps({"name": "@mikkoparkkola/nab", "version": version, "bin": {"nab-mcp": "bin/nab-mcp.js"}}),
        "package/bin/nab-mcp.js": "#!/usr/bin/env node\n",
        "package/lib/core.js": "module.exports = {};\n",
        "package/checksums-sha256.txt": lp.bundle_lines(real_sums()),
    }
    files.update({f"package/{name}": licence_text(name) for name in LICENCES})
    if mutate:
        mutate(files)
    with tarfile.open(path, "w:gz") as tar:
        for name, text in files.items():
            data = text.encode()
            info = tarfile.TarInfo(name)
            info.size = len(data)
            tar.addfile(info, io.BytesIO(data))


class Bundle(unittest.TestCase):
    def test_the_bundle_has_exactly_the_seven_mcp_lines_of_the_release(self):
        text = lp.bundle_lines(real_sums())
        names = [line.split("  ", 1)[1] for line in text.strip().split("\n")]
        self.assertEqual(sorted(names), MCP)
        released = {l.split("  ", 1)[1]: l.split("  ", 1)[0] for l in real_sums().strip().split("\n")}
        for line in text.strip().split("\n"):
            digest, name = line.split("  ", 1)
            self.assertEqual(digest, released[name], name)

    def test_a_missing_asset_is_named(self):
        lines = [l for l in real_sums().split("\n") if "nab-mcp-x86_64-pc-windows-msvc.exe" not in l]
        with self.assertRaisesRegex(lp.PackageError, "nab-mcp-x86_64-pc-windows-msvc.exe"):
            lp.bundle_lines("\n".join(lines))

    def test_two_different_hashes_for_one_asset_are_refused(self):
        extra = "0" * 64 + "  nab-mcp-aarch64-apple-darwin\n"
        with self.assertRaisesRegex(lp.PackageError, "duplicate|ambiguous"):
            lp.bundle_lines(real_sums() + extra)

    def test_crlf_and_star_markers_are_read(self):
        crlf = real_sums().replace("\n", "\r\n")
        self.assertEqual(lp.bundle_lines(crlf), lp.bundle_lines(real_sums()))


class Version(unittest.TestCase):
    def test_cargo_version(self):
        self.assertEqual(lp.cargo_version('[package]\nname = "nab"\nversion = "0.14.0"\n'), "0.14.0")

    def test_cargo_version_is_the_package_tables(self):
        text = '[dependencies.other]\nversion = "9.9.9"\n\n[package]\nname = "nab"\nversion = "0.14.0"\n'
        self.assertEqual(lp.cargo_version(text), "0.14.0")
        with self.assertRaises(lp.PackageError):
            lp.cargo_version('[dependencies.other]\nversion = "9.9.9"\n')

    def test_tag_and_cargo_must_agree(self):
        self.assertEqual(lp.resolve_version("v0.14.0", "0.14.0"), "0.14.0")
        with self.assertRaisesRegex(lp.PackageError, "does not match"):
            lp.resolve_version("v0.14.1", "0.14.0")

    def test_only_exact_versions_are_stamped(self):
        for bad in ["v1.0", "latest", "^1.0.0", "1.0.0 ", "v1.0.0.0", ""]:
            with self.assertRaises(lp.PackageError, msg=bad):
                lp.resolve_version(bad, "1.0.0")
        self.assertEqual(lp.resolve_version("v1.0.0-beta.1", "1.0.0-beta.1"), "1.0.0-beta.1")

    def test_stamping_sets_the_version_and_nothing_else(self):
        manifest = {"name": "@mikkoparkkola/nab", "version": "0.0.0", "bin": {"nab-mcp": "bin/nab-mcp.js"}}
        stamped = lp.stamp(manifest, "0.14.0")
        self.assertEqual(stamped["version"], "0.14.0")
        self.assertEqual({k: v for k, v in stamped.items() if k != "version"}, {k: v for k, v in manifest.items() if k != "version"})
        with self.assertRaises(lp.PackageError):
            lp.stamp({**manifest, "scripts": {"postinstall": "x"}}, "0.14.0")


class Tarball(unittest.TestCase):
    def run_check(self, mutate=None, version="0.14.0", tag="v0.14.0", cargo="0.14.0"):
        with tempfile.TemporaryDirectory() as tmp:
            path = os.path.join(tmp, "package.tgz")
            good_tarball(path, version, mutate)
            write_licences(tmp)
            return lp.check_tarball(path, tag, cargo, real_sums(), tmp)

    def test_a_good_tarball_passes(self):
        self.assertEqual(self.run_check(), "0.14.0")

    def test_a_stamped_version_that_differs_from_the_tag_fails(self):
        with self.assertRaisesRegex(lp.PackageError, "version"):
            self.run_check(version="0.14.1")

    def test_an_extra_or_missing_file_fails(self):
        with self.assertRaisesRegex(lp.PackageError, "contents"):
            self.run_check(lambda f: f.update({"package/postinstall.js": "x"}))
        with self.assertRaisesRegex(lp.PackageError, "contents"):
            self.run_check(lambda f: f.pop("package/lib/core.js"))

    def test_a_bundled_hash_that_differs_from_the_release_fails(self):
        def tamper(files):
            files["package/checksums-sha256.txt"] = files["package/checksums-sha256.txt"].replace("c2ac70b8", "00000000", 1)
        with self.assertRaisesRegex(lp.PackageError, "nab-mcp-x86_64-unknown-linux-musl"):
            self.run_check(tamper)

    def test_a_bundled_line_missing_or_extra_fails(self):
        def drop(files):
            lines = files["package/checksums-sha256.txt"].strip().split("\n")
            files["package/checksums-sha256.txt"] = "\n".join(lines[1:]) + "\n"
        with self.assertRaisesRegex(lp.PackageError, "bundled"):
            self.run_check(drop)
        with self.assertRaisesRegex(lp.PackageError, "bundled"):
            self.run_check(lambda f: f.update({"package/checksums-sha256.txt": f["package/checksums-sha256.txt"] + "a" * 64 + "  nab-other\n"}))

    def test_scripts_or_dependencies_in_the_packed_manifest_fail(self):
        for field in ("scripts", "peerDependencies", "bundleDependencies", "bundledDependencies"):
            def add(files, field=field):
                manifest = json.loads(files["package/package.json"])
                manifest[field] = {"x": "1"}
                files["package/package.json"] = json.dumps(manifest)
            with self.assertRaisesRegex(lp.PackageError, field):
                self.run_check(add)

    def test_a_repeated_member_fails(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = os.path.join(tmp, "package.tgz")
            good_tarball(path)
            with tarfile.open(path, "r:gz") as tar:
                members = [(m, tar.extractfile(m).read()) for m in tar.getmembers()]
            with tarfile.open(path, "w:gz") as tar:
                for member, data in members + members[:1]:
                    tar.addfile(member, io.BytesIO(data))
            with self.assertRaisesRegex(lp.PackageError, "contents"):
                write_licences(tmp)
                lp.check_tarball(path, "v0.14.0", "0.14.0", real_sums(), tmp)

    def test_every_licence_file_is_packed_and_equal_to_the_repository_file(self):
        for name in LICENCES:
            with self.assertRaisesRegex(lp.PackageError, "contents", msg=name):
                self.run_check(lambda f, name=name: f.pop(f"package/{name}"))
            with self.assertRaisesRegex(lp.PackageError, f"{name}.*differs", msg=name):
                self.run_check(lambda f, name=name: f.update({f"package/{name}": "changed\n"}))

    def test_the_bundle_must_match_the_canonical_text_byte_for_byte(self):
        def bundle(files):
            return files["package/checksums-sha256.txt"]
        cases = {
            "crlf": lambda t: t.replace("\n", "\r\n"),
            "blank line": lambda t: t + "\n",
            "duplicate line": lambda t: t + t.split("\n")[0] + "\n",
            "one space": lambda t: t.replace("  nab-mcp", " nab-mcp", 1),
        }
        for label, change in cases.items():
            with self.assertRaisesRegex(lp.PackageError, "bundled", msg=label):
                self.run_check(lambda f, change=change: f.update({"package/checksums-sha256.txt": change(bundle(f))}))

    def test_a_path_outside_package_is_refused(self):
        with self.assertRaisesRegex(lp.PackageError, "contents|path"):
            self.run_check(lambda f: f.update({"../escape": "x"}))


class Hashes(unittest.TestCase):
    def test_sha256_and_sha512_integrity(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = os.path.join(tmp, "x.tgz")
            with open(path, "wb") as handle:
                handle.write(b"abc")
            sha256, integrity = lp.hashes(path)
        self.assertEqual(sha256, hashlib.sha256(b"abc").hexdigest())
        self.assertEqual(integrity, "sha512-" + base64.b64encode(hashlib.sha512(b"abc").digest()).decode())


class Build(unittest.TestCase):
    """`build` as release.yml runs it: a script subprocess, a RELATIVE --out."""

    ROOT = os.path.abspath(os.path.join(HERE, "..", ".."))

    def run_build(self, work, env=None):
        # The licence files are read from the folder holding Cargo.toml, so give the
        # build a repository stand-in: the real manifest plus stand-in licence text.
        repo = os.path.join(work, "repo")
        os.makedirs(repo)
        cargo = os.path.join(repo, "Cargo.toml")
        shutil.copy(os.path.join(self.ROOT, "Cargo.toml"), cargo)
        write_licences(repo)
        with open(cargo, encoding="utf-8") as handle:
            tag = "v" + lp.cargo_version(handle.read())
        return subprocess.run(
            [sys.executable, os.path.join(HERE, "launcher_package.py"), "build", "--tag", tag, "--cargo", cargo,
             "--release-sums", REAL, "--package-dir", os.path.join(self.ROOT, "npm"), "--out", "launcher"],
            cwd=work, env=env, capture_output=True, text=True)

    def test_a_relative_out_builds_from_another_working_directory(self):
        with tempfile.TemporaryDirectory() as work:
            result = self.run_build(work)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertTrue(os.path.exists(os.path.join(work, "launcher", "launcher-hashes.txt")))

    def test_a_failed_npm_pack_shows_npms_stderr_and_exits_1(self):
        with tempfile.TemporaryDirectory() as work, tempfile.TemporaryDirectory() as fake:
            npm = os.path.join(fake, "npm.cmd" if os.name == "nt" else "npm")
            with open(npm, "w", encoding="utf-8") as handle:
                handle.write("@echo npm exploded 1>&2\n@exit /b 254\n" if os.name == "nt" else "#!/bin/sh\necho 'npm exploded' >&2\nexit 254\n")
            os.chmod(npm, 0o755)
            result = self.run_build(work, env={**os.environ, "PATH": fake + os.pathsep + os.environ["PATH"]})
            self.assertEqual(result.returncode, 1)
            self.assertIn("::error::", result.stderr)
            self.assertIn("npm exploded", result.stderr)


if __name__ == "__main__":
    unittest.main()
