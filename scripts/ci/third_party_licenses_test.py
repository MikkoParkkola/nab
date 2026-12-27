#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
# nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.

"""Self-test for third_party_licenses.py: the licence file of the downloads (MIK-11557).

All inputs are small fake `cargo metadata` documents built here; nothing runs cargo."""

import json
import os
import re
import shutil
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPTS = os.path.dirname(os.path.realpath(__file__))
sys.path += [SCRIPTS, os.path.dirname(SCRIPTS)]
import check_license_boundary as one  # noqa: E402
import third_party_licenses as tpl  # noqa: E402


class Fake:
    """A throw-away workspace: packages with licence files on disk, and metadata JSON for them."""

    def __init__(self):
        self.dir = tempfile.TemporaryDirectory()
        self.packages = {}
        self.edges = {}
        self.members = []

    def add(self, name, version="1.0.0", license="MIT", files=None, source=tpl.CRATES_IO, member=False, **extra):
        folder = os.path.join(self.dir.name, f"{name}-{version}")
        os.makedirs(folder, exist_ok=True)
        for rel, text in (files if files is not None else {"LICENSE": "Permission is hereby granted, free of charge. The above copyright notice\n"}).items():
            os.makedirs(os.path.dirname(os.path.join(folder, rel)), exist_ok=True)
            with open(os.path.join(folder, rel), "w", encoding="utf-8") as handle:
                handle.write(text)
        pid = f"{name} {version}"
        self.packages[pid] = {
            "id": pid, "name": name, "version": version, "license": license, "license_file": extra.get("license_file"),
            "source": None if member or source is None else source, "repository": extra.get("repository"),
            "manifest_path": os.path.join(folder, "Cargo.toml"), "authors": extra.get("authors", []),
            "targets": [{"kind": extra.get("kind", ["lib"])}],
        }
        if member:
            self.members.append(pid)
        return pid

    def use(self, parent, child, kinds=(None,)):
        self.edges.setdefault(parent, []).append((child, kinds))

    def metadata(self):
        nodes = [{"id": pid, "deps": [{"pkg": c, "dep_kinds": [{"kind": k, "target": None} for k in kinds]}
                                      for c, kinds in self.edges.get(pid, [])]} for pid in self.packages]
        return {"packages": list(self.packages.values()), "workspace_members": self.members,
                "resolve": {"root": self.members[0], "nodes": nodes}}


class SpdxPolicy(unittest.TestCase):
    def ok(self, expr, allowed=True):
        self.assertEqual(tpl.permissive(expr), allowed, expr)

    def test_one_permissive_alternative_of_an_or_is_enough(self):
        for expr in ["MIT", "MIT OR Apache-2.0", "MIT/Apache-2.0", "Apache-2.0 / MIT", "MIT OR GPL-3.0-or-later",
                     "Apache-2.0 WITH LLVM-exception", "Zlib OR Apache-2.0 OR MIT", "(MIT OR Apache-2.0) AND Unicode-3.0",
                     "MIT OR Apache-2.0 OR LGPL-2.1-or-later", "ISC AND (Apache-2.0 OR ISC)",
                     "GPL-2.0-only WITH Classpath-exception-2.0 OR MIT"]:
            self.ok(expr)

    def test_a_copyleft_or_unknown_licence_is_not_permissive(self):
        for expr in ["GPL-3.0+", "GPL-3.0-or-later", "AGPL-3.0", "LGPL-2.1", "MPL-2.0", "MIT AND GPL-2.0-only",
                     "SSPL-1.0", "EUPL-1.2", "CDDL-1.0", "Proprietary", "", "MIT OR"]:
            self.ok(expr, False)

    def test_an_or_with_only_copyleft_alternatives_is_not_permissive(self):
        self.ok("GPL-2.0-only OR GPL-3.0-only", False)
        self.ok("MPL-2.0 OR LGPL-2.1", False)


class Collect(unittest.TestCase):
    def build(self):
        fake = Fake()
        root = fake.add("nab", member=True, files={})
        liba = fake.add("liba")
        win = fake.add("winonly")
        devonly = fake.add("devonly")
        buildonly = fake.add("buildonly")
        vendored = fake.add("vendored", source=None)
        fake.use(root, liba)
        fake.use(root, vendored)
        fake.use(root, win)
        fake.use(root, devonly, ("dev",))
        fake.use(root, buildonly, ("build",))
        fake.use(liba, fake.add("deep"))
        return fake

    def test_only_normal_dependencies_are_collected_and_workspace_members_are_left_out(self):
        fake = self.build()
        got = tpl.collect([fake.metadata()])
        self.assertEqual(sorted(name for name, _ in got), ["deep", "liba", "vendored", "winonly"])

    def test_the_union_over_targets_keeps_a_package_one_target_has(self):
        one, two = Fake(), Fake()
        for fake, extra in ((one, None), (two, "windows-sys")):
            root = fake.add("nab", member=True, files={})
            fake.use(root, fake.add("common"))
            if extra:
                fake.use(root, fake.add(extra))
        got = tpl.collect([one.metadata(), two.metadata()])
        self.assertEqual(sorted(name for name, _ in got), ["common", "windows-sys"])

    def test_two_versions_of_one_crate_are_two_entries(self):
        fake = Fake()
        root = fake.add("nab", member=True, files={})
        fake.use(root, fake.add("dup", "1.0.0"))
        fake.use(root, fake.add("dup", "2.0.0"))
        self.assertEqual(sorted(got for got in tpl.collect([fake.metadata()])), [("dup", "1.0.0"), ("dup", "2.0.0")])


class Texts(unittest.TestCase):
    def one(self, **kw):
        fake = Fake()
        root = fake.add("nab", member=True, files={})
        fake.use(root, fake.add("dep", **kw))
        return tpl.collect([fake.metadata()])[("dep", "1.0.0")]

    def test_every_licence_and_notice_file_name_is_found(self):
        files = {"LICENSE-MIT": "m\n", "LICENSE-APACHE": "a\n", "COPYING": "c\n", "UNLICENSE": "u\n", "NOTICE": "n\n", "README.md": "no\n"}
        self.assertEqual(sorted(self.one(files=files)["texts"]), ["COPYING", "LICENSE-APACHE", "LICENSE-MIT", "NOTICE", "UNLICENSE"])

    def test_a_licences_folder_one_level_down_is_searched(self):
        got = self.one(files={"LICENSES/MIT.txt": "m\n", "src/LICENSE": "deep, not a notice of this crate\n"})
        self.assertEqual(sorted(got["texts"]), ["LICENSES/MIT.txt"])

    def test_the_license_file_key_of_the_manifest_is_honoured(self):
        got = self.one(files={"terms/ours.txt": "x\n"}, license=None, license_file="terms/ours.txt")
        self.assertEqual(sorted(got["texts"]), ["terms/ours.txt"])

    def test_a_package_with_no_text_is_an_error_naming_it(self):
        fake = Fake()
        root = fake.add("nab", member=True, files={})
        fake.use(root, fake.add("bare", files={"README.md": "x\n"}))
        with self.assertRaisesRegex(tpl.LicenceError, r"bare 1\.0\.0.*no licence file"):
            tpl.render(tpl.collect([fake.metadata()]), native=[], header="h")


class Policy(unittest.TestCase):
    def doc(self, license, name="dep"):
        fake = Fake()
        root = fake.add("nab", member=True, files={})
        text = "Mozilla Public License Version 2.0\n" if license == "MPL-2.0" else None
        fake.use(root, fake.add(name, license=license, files={"LICENSE": text} if text else None))
        return tpl.collect([fake.metadata()])

    def test_a_gpl_crate_fails_and_names_it(self):
        with self.assertRaisesRegex(tpl.LicenceError, r"html2md 1\.0\.0.*GPL-3\.0\+"):
            tpl.render(self.doc("GPL-3.0+", "html2md"), native=[], header="h")

    def test_a_reviewed_exception_lets_a_named_version_through_and_a_new_version_fails(self):
        exceptions = {("selectors", "1.0.0"): "MPL-2.0: file-level copyleft, source named in the file"}
        ok = tpl.render(self.doc("MPL-2.0", "selectors"), native=[], header="h", exceptions=exceptions)
        self.assertIn("https://static.crates.io/crates/selectors/selectors-1.0.0.crate", ok)
        with self.assertRaises(tpl.LicenceError):
            tpl.render(self.doc("MPL-2.0", "selectors"), native=[], header="h", exceptions={("selectors", "0.9.0"): "old"})


class Review(unittest.TestCase):
    """The three review points: source identity, the chosen alternative, native notices."""

    MIT_TEXT = "Permission is hereby granted, free of charge, to any person. The above copyright notice\n"
    APACHE_TEXT = "Apache License\nVersion 2.0, January 2004\nTERMS AND CONDITIONS FOR USE, REPRODUCTION, AND DISTRIBUTION\n"

    def one(self, **kw):
        fake = Fake()
        root = fake.add("nab", member=True, files={})
        fake.use(root, fake.add("dep", **kw))
        return tpl.collect([fake.metadata()])

    def test_a_package_from_a_git_or_other_registry_source_is_refused(self):
        for source in ("git+https://example.org/dep#abc", "registry+https://other.example/index"):
            with self.assertRaisesRegex(tpl.LicenceError, r"dep 1\.0\.0.*source"):
                tpl.render(self.one(source=source, files={"LICENSE": self.MIT_TEXT}), native=[], header="h")

    def test_a_reviewed_exception_does_not_cover_a_same_named_package_from_elsewhere(self):
        exceptions = {("dep", "1.0.0"): "reviewed"}
        got = self.one(license="MPL-2.0", source=None)
        with self.assertRaises(tpl.LicenceError):
            tpl.render(got, native=[], header="h", exceptions=exceptions)

    def test_one_name_and_version_from_two_sources_is_an_error(self):
        one, two = Fake(), Fake()
        for fake, source in ((one, tpl.CRATES_IO), (two, "git+https://example.org/dep#abc")):
            root = fake.add("nab", member=True, files={})
            fake.use(root, fake.add("dep", source=source))
        with self.assertRaisesRegex(tpl.LicenceError, "dep 1.0.0.*two sources"):
            tpl.collect([one.metadata(), two.metadata()])

    def test_the_alternative_a_package_is_used_under_is_recorded(self):
        both = {"LICENSE-MIT": self.MIT_TEXT, "LICENSE-APACHE": self.APACHE_TEXT}
        out = tpl.render(self.one(license="Apache-2.0 OR MIT", files=both), native=[], header="h")
        self.assertIn("used under: Apache-2.0", out)

    def test_an_alternative_without_its_text_is_skipped_for_one_that_has_it(self):
        out = tpl.render(self.one(license="Apache-2.0 OR MIT", files={"LICENSE-MIT": self.MIT_TEXT}), native=[], header="h")
        self.assertIn("used under: MIT", out)

    def test_no_alternative_with_its_text_is_an_error_naming_the_licences(self):
        with self.assertRaisesRegex(tpl.LicenceError, r"dep 1\.0\.0.*Apache-2\.0 OR MIT.*upstream"):
            tpl.render(self.one(license="Apache-2.0 OR MIT", files={"NOTICE": "only a notice\n"}), native=[], header="h", standard={}, upstream={})

    def test_an_and_needs_the_text_of_every_term(self):
        with self.assertRaisesRegex(tpl.LicenceError, "upstream"):
            tpl.render(self.one(license="MIT AND Unicode-3.0", files={"LICENSE": self.MIT_TEXT}), native=[], header="h", standard={}, upstream={})

    def test_notices_below_the_top_level_are_kept_for_a_package_with_native_sources(self):
        files = {"LICENSE": self.MIT_TEXT, "src/engine.c": "int x;\n", "vendor/lib/LICENSE": "vendor terms\n",
                 "tests/data/LICENSE": "test data\n"}
        got = self.one(files=files)[("dep", "1.0.0")]
        self.assertEqual(sorted(got["texts"]), ["LICENSE", "vendor/lib/LICENSE"])

    def test_notices_below_the_top_level_are_ignored_without_native_sources(self):
        got = self.one(files={"LICENSE": self.MIT_TEXT, "src/lib.rs": "x\n", "vendor/LICENSE": "other\n"})[("dep", "1.0.0")]
        self.assertEqual(sorted(got["texts"]), ["LICENSE"])


class Fallback(unittest.TestCase):
    """A crate that ships no licence text: Apache-2.0's one standard text if offered, else the upstream
    file kept in this repository for that exact version, else an error. Never a made-up notice."""

    STANDARD = {"Apache-2.0": "Apache License\nVersion 2.0 standard text\n"}
    MIT = "Permission is hereby granted, free of charge, upstream text, the above copyright notice\n"

    def one(self, name="dep", version="1.0.0", **kw):
        fake = Fake()
        root = fake.add("nab", member=True, files={})
        fake.use(root, fake.add(name, version, files={"README.md": "x\n"}, **kw))
        return tpl.collect([fake.metadata()])

    def sha(self, text):
        import hashlib
        return hashlib.sha256(text.encode()).hexdigest()

    def test_apache_is_used_when_offered_and_the_standard_text_is_carried_once(self):
        fake = Fake()
        root = fake.add("nab", member=True, files={})
        for name in ("a", "b"):
            fake.use(root, fake.add(name, license="MIT OR Apache-2.0", files={"README.md": "x\n"}))
        out = tpl.render(tpl.collect([fake.metadata()]), native=[], header="h", standard=self.STANDARD, upstream={})
        self.assertEqual(out.count("used under: Apache-2.0; the package ships no licence file"), 2)
        self.assertEqual(out.count("Version 2.0 standard text"), 1)
        self.assertNotIn("Copyright (c) the authors", out)

    def test_mit_only_without_text_or_upstream_file_fails_naming_the_crate(self):
        with self.assertRaisesRegex(tpl.LicenceError, r"dep 1\.0\.0.*upstream"):
            tpl.render(self.one(license="MIT"), native=[], header="h", standard=self.STANDARD, upstream={})

    def test_an_upstream_file_for_the_exact_version_is_used_and_named(self):
        upstream = {("dep", "1.0.0"): ("text", "https://example.org/dep/v1.0.0/LICENSE", self.MIT)}
        out = tpl.render(self.one(license="MIT"), native=[], header="h", standard=self.STANDARD, upstream=upstream)
        self.assertIn("used under: MIT; licence text from https://example.org/dep/v1.0.0/LICENSE", out)
        self.assertIn("upstream text", out)

    def test_an_upstream_file_for_another_version_does_not_count(self):
        upstream = {("dep", "0.9.0"): ("text", "https://example.org/dep/v0.9.0/LICENSE", self.MIT)}
        with self.assertRaisesRegex(tpl.LicenceError, r"dep 1\.0\.0"):
            tpl.render(self.one(license="MIT"), native=[], header="h", standard=self.STANDARD, upstream=upstream)

    def test_the_index_is_checked_against_the_files_by_sha256(self):
        with tempfile.TemporaryDirectory() as folder:
            with open(os.path.join(folder, "dep-1.0.0"), "w", encoding="utf-8") as handle:
                handle.write(self.MIT)
            index = os.path.join(folder, "INDEX")
            with open(index, "w", encoding="utf-8") as handle:
                handle.write(f"# name version kind source-url sha256 file\ndep 1.0.0 text https://example.org/LICENSE {self.sha(self.MIT)} dep-1.0.0\n")
            self.assertEqual(tpl.load_upstream(folder), {("dep", "1.0.0"): ("text", "https://example.org/LICENSE", self.MIT)})
            with open(index, "w", encoding="utf-8") as handle:
                handle.write(f"dep 1.0.0 text https://example.org/LICENSE {'0' * 64} dep-1.0.0\n")
            with self.assertRaisesRegex(tpl.LicenceError, r"dep 1\.0\.0.*sha256"):
                tpl.load_upstream(folder)
            with open(index, "w", encoding="utf-8") as handle:
                handle.write(f"dep 1.0.0 guess https://example.org/LICENSE {self.sha(self.MIT)} dep-1.0.0\n")
            with self.assertRaisesRegex(tpl.LicenceError, r"dep 1\.0\.0.*kind"):
                tpl.load_upstream(folder)

    def test_a_reviewed_exception_without_a_file_takes_the_upstream_text(self):
        upstream = {("dep", "1.0.0"): ("text", "https://example.org/dep/LICENSE", "Mozilla Public License Version 2.0 text\n")}
        exceptions = {("dep", "1.0.0"): "MPL-2.0, reviewed"}
        out = tpl.render(self.one(license="MPL-2.0"), native=[], header="h", exceptions=exceptions,
                         standard=self.STANDARD, upstream=upstream)
        self.assertIn("Mozilla Public License Version 2.0 text", out)
        self.assertIn("reviewed: MPL-2.0, reviewed", out)
        self.assertIn("https://static.crates.io/crates/dep/dep-1.0.0.crate", out)

    def test_a_statement_only_row_prints_the_declaration_the_statement_and_the_bare_permission_text(self):
        upstream = {("dep", "1.0.0"): ("statement", "https://example.org/dep/LICENSE.md", "These crates are under the MIT license.\n")}
        standard = {**self.STANDARD, "MIT-permission": "Permission is hereby granted, bare text\n"}
        out = tpl.render(self.one(license="MIT"), native=[], header="h", standard=standard, upstream=upstream)
        self.assertIn("used under: MIT; declared licence only, the project publishes no licence text", out)
        for part in ("declared licence: MIT; the project publishes no licence text or copyright line",
                     "https://example.org/dep/LICENSE.md", "These crates are under the MIT license.",
                     "Permission is hereby granted, bare text"):
            self.assertIn(part, out)
        self.assertNotIn("Copyright", out)

    def test_a_statement_row_needs_the_bare_permission_text(self):
        upstream = {("dep", "1.0.0"): ("statement", "https://example.org/x", "stated\n")}
        with self.assertRaisesRegex(tpl.LicenceError, "MIT-permission"):
            tpl.render(self.one(license="MIT"), native=[], header="h", standard=self.STANDARD, upstream=upstream)

    def test_the_report_lists_every_failing_crate_not_only_the_first(self):
        fake = Fake()
        root = fake.add("nab", member=True, files={})
        fake.use(root, fake.add("one", license="GPL-3.0+"))
        fake.use(root, fake.add("two", license="MIT", files={"README.md": "x\n"}))
        found = tpl.problems(tpl.collect([fake.metadata()]), standard=self.STANDARD, upstream={})
        self.assertEqual(len(found), 2)
        self.assertTrue(found[0].startswith("one 1.0.0") and found[1].startswith("two 1.0.0"))


class SeatFixes(unittest.TestCase):
    """Findings of the two review seats on head 1c864be1."""

    MIT_TEXT = "Permission is hereby granted, free of charge. The above copyright notice and this permission notice shall be included.\n"
    APACHE = "Apache License\nVersion 2.0\nTERMS AND CONDITIONS FOR USE, REPRODUCTION, AND DISTRIBUTION\n"
    LLVM = APACHE + ("---- LLVM Exceptions to the Apache 2.0 License ----\nAs an exception, if, as a result of your compiling "
                     "your source code, portions of this Software are embedded into an Object form\n")

    def one(self, **kw):
        fake = Fake()
        root = fake.add("nab", member=True, files={})
        fake.use(root, fake.add("dep", **kw))
        return tpl.collect([fake.metadata()])

    def render(self, packages, **kw):
        return tpl.render(packages, native=[], header="h", standard=kw.pop("standard", {"Apache-2.0": self.APACHE}),
                          upstream=kw.pop("upstream", {}), **kw)

    def test_a_with_exception_stays_in_the_chosen_terms(self):
        self.assertEqual(tpl.alternatives("Apache-2.0 WITH LLVM-exception"), [("Apache-2.0 WITH LLVM-exception",)])
        out = self.render(self.one(license="Apache-2.0 WITH LLVM-exception", files={"LICENSE": self.LLVM}))
        self.assertIn("used under: Apache-2.0 WITH LLVM-exception", out)

    def test_a_with_exception_needs_the_exception_text(self):
        with self.assertRaises(tpl.LicenceError):
            self.render(self.one(license="Apache-2.0 WITH LLVM-exception", files={"LICENSE": self.APACHE}), standard={})

    def test_a_fallback_text_is_added_to_the_notices_the_crate_ships(self):
        got = self.one(license="MIT OR Apache-2.0", files={"NOTICE": "Vendored code notice\n"})
        out = self.render(got)
        self.assertIn("Vendored code notice", out)
        self.assertIn("Apache License", out)

    def test_copyright_and_patents_files_are_notices(self):
        got = self.one(files={"LICENSE": self.MIT_TEXT, "COPYRIGHT": "c\n", "PATENTS": "p\n"})[("dep", "1.0.0")]
        self.assertEqual(sorted(got["texts"]), ["COPYRIGHT", "LICENSE", "PATENTS"])

    def test_a_header_only_native_package_keeps_its_subfolder_notices(self):
        got = self.one(files={"LICENSE": self.MIT_TEXT, "include/api.h": "x\n", "include/vendor/COPYRIGHT": "v\n"})[("dep", "1.0.0")]
        self.assertIn("include/vendor/COPYRIGHT", got["texts"])

    def test_similar_licences_are_told_apart(self):
        bsd2 = "Redistribution and use in source and binary forms, with or without modification, are permitted\n"
        bsd3 = bsd2 + "Neither the name of the copyright holder nor the names of its contributors\n"
        mit0 = "Permission is hereby granted, free of charge, to any person\n"
        self.assertEqual(tpl.chosen("BSD-3-Clause", {"L": bsd2}), None)
        self.assertEqual(tpl.chosen("BSD-3-Clause", {"L": bsd3}), ("BSD-3-Clause",))
        self.assertEqual(tpl.chosen("BSD-2-Clause", {"L": bsd3}), None)
        self.assertEqual(tpl.chosen("BSD-2-Clause", {"L": bsd2}), ("BSD-2-Clause",))
        self.assertEqual(tpl.chosen("MIT", {"L": mit0}), None)
        self.assertEqual(tpl.chosen("MIT", {"L": self.MIT_TEXT}), ("MIT",))
        self.assertEqual(tpl.chosen("MIT-0", {"L": self.MIT_TEXT}), None)
        self.assertEqual(tpl.chosen("MIT-0", {"L": mit0}), ("MIT-0",))

    def test_the_chosen_licence_is_named_whenever_the_expression_has_a_choice(self):
        out = self.render(self.one(license="MIT OR GPL-3.0-only", files={"LICENSE": self.MIT_TEXT}))
        self.assertIn("used under: MIT", out)

    def test_a_workspace_member_under_third_party_is_not_exempt(self):
        fake = Fake()
        root = fake.add("nab", member=True, files={})
        vendored = fake.add("vendored", member=True, files={})
        fake.packages[vendored]["manifest_path"] = os.path.join(fake.dir.name, "third_party", "vendored", "Cargo.toml")
        os.makedirs(os.path.dirname(fake.packages[vendored]["manifest_path"]))
        fake.use(root, vendored)
        self.assertEqual([name for name, _ in tpl.collect([fake.metadata()])], ["vendored"])

    def test_an_exception_applies_only_to_its_reviewed_licence_expression(self):
        exceptions = {("dep", "1.0.0"): "reviewed"}
        got = self.one(license="GPL-3.0-only", files={"LICENSE": "x\n"})
        with self.assertRaises(tpl.LicenceError):
            tpl.render(got, native=[], header="h", exceptions=exceptions, standard={}, upstream={})

    def test_the_rust_standard_library_is_listed_as_native_code_and_its_files_are_required(self):
        from unittest import mock
        with tempfile.TemporaryDirectory() as root:
            folder = os.path.join(root, "third_party", "licenses")
            os.makedirs(os.path.join(folder, "rust-std"))
            with open(os.path.join(folder, "musl-COPYRIGHT"), "w", encoding="utf-8") as handle:
                handle.write("musl terms\n")
            with mock.patch.object(tpl, "ROOT", root), mock.patch.object(tpl, "metadata", lambda *a: {}), \
                    mock.patch.object(tpl, "collect", lambda *a: {}):
                with self.assertRaisesRegex(tpl.LicenceError, "rust-std"):
                    tpl.generate()
                for name, text in (("COPYRIGHT", "Rust project copyright text\n"), ("LICENSE-MIT", "Rust MIT text\n")):
                    with open(os.path.join(folder, "rust-std", name), "w", encoding="utf-8") as handle:
                        handle.write(text)
                out = tpl.generate()
        self.assertIn("Rust standard library", out)
        self.assertIn("published with each release as COPYRIGHT-library.html", out)
        self.assertIn("Rust project copyright text", out)
        self.assertIn("Rust MIT text", out)

    def test_apache_with_llvm_exception_and_no_file_takes_the_standard_text_that_includes_the_exception(self):
        standard = {"Apache-2.0 WITH LLVM-exception": self.LLVM}
        got = self.one(license="Apache-2.0 WITH LLVM-exception", files={"README.md": "x\n"})
        out = tpl.render(got, native=[], header="h", standard=standard, upstream={})
        self.assertIn("used under: Apache-2.0 WITH LLVM-exception; the package ships no licence file", out)
        self.assertIn("LLVM Exceptions to the Apache 2.0 License", out)

    def test_headings_alone_are_not_licence_terms(self):
        self.assertIsNone(tpl.chosen("Apache-2.0", {"L": "Apache License\nVersion 2.0\n"}))
        self.assertIsNone(tpl.chosen("Apache-2.0 WITH LLVM-exception",
                                     {"L": "Apache License\nLLVM Exceptions to the Apache 2.0 License\n"}))
        self.assertEqual(tpl.chosen("Apache-2.0 WITH LLVM-exception", {"L": self.LLVM}), ("Apache-2.0 WITH LLVM-exception",))

    def test_a_reviewed_mpl_package_with_only_a_copyright_file_still_gets_its_terms(self):
        upstream = {("dep", "1.0.0"): ("text", "https://example.org/mpl", "Mozilla Public License Version 2.0\n")}
        got = self.one(license="MPL-2.0", files={"COPYRIGHT": "Copyright someone\n"})
        out = tpl.render(got, native=[], header="h", exceptions={("dep", "1.0.0"): "reviewed"}, standard={}, upstream=upstream)
        self.assertIn("Mozilla Public License Version 2.0", out)
        self.assertIn("Copyright someone", out)

    def test_an_unrelated_notice_does_not_disqualify_a_complete_licence_text(self):
        mit0 = "Permission is hereby granted, free of charge, to any person\n"
        self.assertEqual(tpl.chosen("MIT-0", {"A": mit0, "B": self.MIT_TEXT}), ("MIT-0",))

    def test_terms_split_between_shipped_and_upstream_files_are_accepted(self):
        upstream = {("dep", "1.0.0"): ("text", "https://example.org/u", "UNICODE LICENSE V3\n")}
        got = self.one(license="MIT AND Unicode-3.0", files={"LICENSE": self.MIT_TEXT})
        out = tpl.render(got, native=[], header="h", standard={}, upstream=upstream)
        self.assertIn("used under: MIT AND Unicode-3.0", out)

    def test_operators_are_found_whatever_the_whitespace(self):
        out = self.render(self.one(license="MIT\tOR GPL-3.0-only", files={"LICENSE": self.MIT_TEXT}))
        self.assertIn("used under: MIT", out)

    def test_a_member_is_third_party_by_its_place_in_the_checkout_not_by_the_checkout_path(self):
        from unittest import mock
        fake = Fake()
        root = fake.add("nab", member=True, files={})
        inner = fake.add("nab-core", member=True, files={})
        checkout = os.path.join(fake.dir.name, "third_party", "repo")
        fake.packages[inner]["manifest_path"] = os.path.join(checkout, "crates", "nab-core", "Cargo.toml")
        os.makedirs(os.path.dirname(fake.packages[inner]["manifest_path"]))
        fake.use(root, inner)
        with mock.patch.object(tpl, "ROOT", checkout):
            self.assertEqual(list(tpl.collect([fake.metadata()])), [])

    def test_a_with_without_a_licence_is_a_plain_failure_not_a_crash(self):
        self.assertEqual(tpl.alternatives("MIT OR Apache-2.0 WITH"), [])
        self.assertEqual(tpl.alternatives("MIT WITH"), [])


class Render(unittest.TestCase):
    def two(self):
        fake = Fake()
        root = fake.add("nab", member=True, files={})
        fake.use(root, fake.add("zeta", files={"LICENSE": "Permission is hereby granted, above copyright notice, same text\r\n"}))
        fake.use(root, fake.add("alpha", files={"LICENSE-MIT": "Permission is hereby granted, above copyright notice, same text\n", "LICENSE-APACHE": "other\n"}, license="MIT OR Apache-2.0"))
        return tpl.collect([fake.metadata()])

    def test_output_is_sorted_and_a_shared_text_appears_once_with_all_its_crates(self):
        out = tpl.render(self.two(), native=[], header="nab is MIT and PolyForm")
        self.assertTrue(out.startswith("nab is MIT and PolyForm"))
        self.assertLess(out.index("alpha 1.0.0"), out.index("zeta 1.0.0"))
        self.assertEqual(out.count("same text"), 1)
        self.assertRegex(out, r"alpha 1\.0\.0[^\n]*\n[^\n]*zeta 1\.0\.0|alpha 1\.0\.0, zeta 1\.0\.0")

    def test_output_is_identical_on_a_second_run(self):
        self.assertEqual(tpl.render(self.two(), native=[], header="h"), tpl.render(self.two(), native=[], header="h"))

    def test_native_runtimes_are_listed_after_the_crates(self):
        native = [("musl libc", "MIT", "musl terms\n")]
        out = tpl.render(self.two(), native=native, header="h")
        self.assertIn("musl libc", out)
        self.assertGreater(out.index("musl libc"), out.index("zeta 1.0.0"))


class Check(unittest.TestCase):
    def test_check_passes_on_a_match_and_names_the_fix_on_a_difference(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = os.path.join(tmp, "THIRD-PARTY-LICENSES")
            self.assertEqual(tpl.compare("new\n", path)[0], 1)
            with open(path, "w", encoding="utf-8") as handle:
                handle.write("new\n")
            self.assertEqual(tpl.compare("new\n", path), (0, ""))
            code, message = tpl.compare("newer\n", path)
            self.assertEqual(code, 1)
            self.assertIn("third_party_licenses.py --write", message)


class Targets(unittest.TestCase):
    def test_the_target_table_equals_the_release_matrix(self):
        release = os.path.join(SCRIPTS, os.pardir, os.pardir, ".github", "workflows", "release.yml")
        with open(release, encoding="utf-8") as handle:
            text = handle.read()
        found = {}
        for block in re.split(r"\n\s+- os: ", text)[1:]:
            target = re.search(r"target: (\S+)", block)
            if not target:
                continue
            features = re.search(r"features: '([^']*)'", block)
            found[target.group(1)] = features.group(1) if features else ""
        want = {t: " ".join(f) for t, f in tpl.TARGETS.items()}
        self.assertEqual({t: re.sub(r"\s+", " ", v) for t, v in found.items()}, want)

    def test_only_the_musl_targets_carry_the_musl_runtime(self):
        self.assertEqual(sorted(t for t in tpl.TARGETS if tpl.uses_musl(t)),
                         ["aarch64-unknown-linux-musl", "x86_64-unknown-linux-musl"])

    def test_the_committed_musl_file_holds_the_mit_terms_and_the_per_part_notices(self):
        with open(os.path.join(tpl.ROOT, "third_party", "licenses", "musl-COPYRIGHT"), encoding="utf-8") as handle:
            text = handle.read()
        for needle in ("standard MIT license", "Permission is hereby granted", "TRE regular expression",
                       "crypt_blowfish", "ARM memcpy"):
            self.assertIn(needle, text)
        self.assertIn(text.strip(), tpl.render({}, [("musl libc", "MIT", text)]))

    def test_a_missing_musl_licence_file_stops_generation_and_names_it(self):
        from unittest import mock
        with tempfile.TemporaryDirectory() as root, \
                mock.patch.object(tpl, "ROOT", root), \
                mock.patch.object(tpl, "metadata", lambda *a: {}), \
                mock.patch.object(tpl, "collect", lambda *a: []):
            with self.assertRaisesRegex(tpl.LicenceError, "musl-COPYRIGHT"):
                tpl.generate()


class OneLicence(unittest.TestCase):
    """scripts/check_license_boundary.py: nab itself has one licence (MIK-11565). One thing broken at a time."""

    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name)
        licences = [f"{part}{name}" for part in one.THIRD_PARTY for name in ("LICENSE", "LICENSE.txt")]
        for name in ["LICENSE", "NOTICE", *one.FIELDS, *licences]:
            if (one.ROOT / name).is_file():
                self.put(name, (one.ROOT / name).read_text())
        self.header = "".join(f"// {line}\n" for line in one.HEADER)

    def put(self, name, text):
        (self.root / name).parent.mkdir(parents=True, exist_ok=True)
        (self.root / name).write_text(text)

    def found(self, name, text):
        self.put(name, text)
        return one.problems(self.root, [name])

    def refused(self, says, name, text):
        found = self.found(name, text)
        self.assertTrue(any(says in line for line in found), found)

    def test_a_file_with_both_lines_passes(self):
        self.assertEqual(self.found("src/a.rs", self.header + "fn a() {}\n"), [])

    def test_a_missing_or_other_header_is_refused(self):
        self.refused("no line", "src/a.rs", "fn a() {}\n")
        self.refused("no line", "src/a.rs", self.header.split("\n")[0] + "\n")
        self.refused("names other terms", "src/a.rs", self.header + "// SPDX-License-Identifier: MIT\n")
        self.refused("names other terms", "src/a.rs", self.header.replace("only", "only OR MIT", 1))

    def test_other_terms_in_a_text_are_refused(self):
        self.refused("names other terms", "docs/a.md", "This guide is licensed under the MIT License.\n")
        self.refused("names other terms", "docs/a.md", "See PolyForm Noncommercial.\n")

    def test_third_party_files_keep_their_terms_and_need_their_licence(self):
        folder = one.THIRD_PARTY[0]
        self.assertEqual(self.found(folder + "a.rs", "// SPDX-License-Identifier: MIT\n"), [])
        self.refused("header of nab", folder + "a.rs", self.header)
        shutil.rmtree(self.root / folder)
        self.assertEqual(one.problems(self.root, []), [f"{folder}: third-party files without their licence"])

    def test_a_changed_licence_text_or_credit_is_refused(self):
        self.refused("not the unchanged text", "LICENSE", "MIT License\n")
        self.refused("credit is missing", "NOTICE", "nab\n")

    def test_a_package_file_with_another_licence_is_refused(self):
        for name, line in one.FIELDS.items():
            with self.subTest(name):
                self.refused(f"{name}: no {line}", name, line.replace("AGPL-3.0-only", "MIT"))


if __name__ == "__main__":
    unittest.main()
