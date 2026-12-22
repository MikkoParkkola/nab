#!/usr/bin/env python3
"""Tests of scripts/ci/launcher_package.py: the stamped version, the bundled
checksums and the packed tarball of the launcher, against a real release's
checksum file (v0.14.0)."""

import base64
import hashlib
import io
import json
import os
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
            return lp.check_tarball(path, tag, cargo, real_sums())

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
        def add(files):
            manifest = json.loads(files["package/package.json"])
            manifest["scripts"] = {"postinstall": "node x"}
            files["package/package.json"] = json.dumps(manifest)
        with self.assertRaisesRegex(lp.PackageError, "scripts"):
            self.run_check(add)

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


if __name__ == "__main__":
    unittest.main()
