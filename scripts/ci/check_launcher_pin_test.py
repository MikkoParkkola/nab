#!/usr/bin/env python3
"""Tests of scripts/ci/check_launcher_pin.py (MIK-7615): the plugin's pinned launcher version
must be the package npm serves, byte for byte as the tagged release run built it."""

import json
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import check_launcher_pin as pin  # noqa: E402

INTEGRITY = "sha512-" + "A" * 86 + "=="
OTHER = "sha512-" + "B" * 86 + "=="
GOOD_ARGS = ["-y", "--prefer-offline", "--prefix=${CLAUDE_PLUGIN_ROOT}",
             "--registry=https://registry.npmjs.org/", "--@mikkoparkkola:registry=https://registry.npmjs.org/",
             "@mikkoparkkola/nab@0.15.0"]
HASHES = f"tarball: mikkoparkkola-nab-0.15.0.tgz\nversion: 0.15.0\nsha256: {'a' * 64}\nintegrity: {INTEGRITY}\n"


def mcp(path, args=GOOD_ARGS):
    path.write_text(json.dumps({"mcpServers": {"nab": {"command": "npx", "args": args}}}))
    return path


class Fakes:
    def __init__(self, npm=INTEGRITY, hashes=HASHES):
        self.npm_answer = npm
        self.hashes_answer = hashes
        self.asked = []

    def npm(self, name, version):
        self.asked.append(("npm", name, version))
        if self.npm_answer is None:
            raise pin.PinError(f"{name}@{version} is not on npm")
        return self.npm_answer

    def hashes(self, tag):
        self.asked.append(("run", tag))
        if self.hashes_answer is None:
            raise pin.PinError(f"no launcher artifact for {tag}")
        return self.hashes_answer


class ReadPin(unittest.TestCase):
    def read(self, args):
        with tempfile.TemporaryDirectory() as tmp:
            return pin.read_pin(mcp(Path(tmp) / ".mcp.json", args))

    def test_an_exact_version_is_read(self):
        self.assertEqual(self.read(GOOD_ARGS), ("@mikkoparkkola/nab", "0.15.0"))
        self.assertEqual(self.read(GOOD_ARGS[:-1] + ["@mikkoparkkola/nab@4.0.0-beta.1"]), ("@mikkoparkkola/nab", "4.0.0-beta.1"))

    def test_a_range_a_tag_or_another_name_is_refused(self):
        for bad in ("@mikkoparkkola/nab@^0.15.0", "@mikkoparkkola/nab@latest", "@mikkoparkkola/nab", "nab@0.15.0",
                    "@evil/nab@0.15.0", "@mikkoparkkola/nab@0.15.0@1"):
            with self.assertRaises(pin.PinError, msg=bad):
                self.read(GOOD_ARGS[:-1] + [bad])

    def test_a_missing_file_or_entry_is_refused(self):
        with tempfile.TemporaryDirectory() as tmp:
            with self.assertRaises(pin.PinError):
                pin.read_pin(Path(tmp) / "missing.json")
            empty = Path(tmp) / ".mcp.json"
            empty.write_text(json.dumps({"mcpServers": {}}))
            with self.assertRaises(pin.PinError):
                pin.read_pin(empty)


class Hashes(unittest.TestCase):
    def test_the_integrity_line_is_read(self):
        self.assertEqual(pin.recorded_integrity(HASHES), INTEGRITY)

    def test_a_missing_or_doubled_or_malformed_line_is_refused(self):
        for text in ("version: 0.15.0\n", HASHES + f"integrity: {OTHER}\n", "integrity: md5-abc\n", ""):
            with self.assertRaises(pin.PinError, msg=text):
                pin.recorded_integrity(text)


class Check(unittest.TestCase):
    def run_check(self, fakes, args=GOOD_ARGS):
        with tempfile.TemporaryDirectory() as tmp:
            return pin.check(mcp(Path(tmp) / ".mcp.json", args), fakes.npm, fakes.hashes)

    def test_equal_integrity_passes_and_asks_about_exactly_the_pinned_version(self):
        fakes = Fakes()
        self.assertEqual(self.run_check(fakes), "@mikkoparkkola/nab@0.15.0")
        self.assertEqual(fakes.asked, [("run", "v0.15.0"), ("npm", "@mikkoparkkola/nab", "0.15.0")])

    def test_a_different_integrity_fails_and_names_both(self):
        with self.assertRaisesRegex(pin.PinError, f"{OTHER}.*{INTEGRITY}|{INTEGRITY}.*{OTHER}"):
            self.run_check(Fakes(npm=OTHER))

    def test_a_version_npm_does_not_serve_fails(self):
        with self.assertRaisesRegex(pin.PinError, "not on npm"):
            self.run_check(Fakes(npm=None))

    def test_a_tag_without_a_launcher_artifact_fails(self):
        with self.assertRaisesRegex(pin.PinError, "no launcher artifact"):
            self.run_check(Fakes(hashes=None))

    def test_a_bad_pin_fails_before_anything_is_asked(self):
        fakes = Fakes()
        with self.assertRaises(pin.PinError):
            self.run_check(fakes, GOOD_ARGS[:-1] + ["@mikkoparkkola/nab@^0.15.0"])
        self.assertEqual(fakes.asked, [])


if __name__ == "__main__":
    unittest.main()
