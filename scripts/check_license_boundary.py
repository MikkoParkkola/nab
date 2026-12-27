#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
# nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.

"""One licence for the whole of nab (MIK-11565): every tracked file is under
AGPL-3.0-only, apart from third-party files that keep their own terms."""

import hashlib
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
HEADER = (
    "SPDX-License-Identifier: AGPL-3.0-only",
    "nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.",
)
# The text as the FSF publishes it: https://www.gnu.org/licenses/agpl-3.0.txt
LICENSE_SHA256 = "0d96a4ff68ad6d4b6f1f30f713b18d5184912ba8dd389f86aa7710db079abcb0"

# Third-party test data keeps its own licence; each folder ships it.
THIRD_PARTY = (
    "crates/nab-yara-engine/tests/fixtures/spikestrip/",
    "crates/nab-yara-engine/tests/fixtures/dfir/",
    "tests/fixtures/mcp-spec-2026-07-28/",
)
# Pages and files the tests read: data, covered by NOTICE.
DATA = ("tests/fixtures/", "scripts/release/fixtures/")
# These name other licences because that is their subject.
ABOUT_LICENCES = {
    "LICENSE", "NOTICE", "plugin/LICENSE", "plugin/NOTICE", "THIRD-PARTY-LICENSES", "CHANGELOG.md",
    "scripts/check_license_boundary.py",
    "scripts/ci/third_party_licenses.py", "scripts/ci/third_party_licenses_test.py",
    # The rule for licences of dependencies, not of nab.
    "plugin/skills/url-insight/session-learnings-2026-05-02.md",
}
WITH_HEADER = {".rs", ".py", ".sh", ".js", ".rb", ".toml", ".yar", ".wit"}
OTHER_TERMS = re.compile(
    r"SPDX-License-Identifier: (?!AGPL-3\.0-only\s*$)[^\n]+|PolyForm|LICENSE-EE|(?:LICENSE|COMMERCIAL)\.md"
    r"|[Ll]icensed under (?:the )?(?:MIT|Apache|BSD|PolyForm)",
    re.MULTILINE,
)
FIELDS = {
    "Cargo.toml": 'license = "AGPL-3.0-only"',
    "crates/nab-yara-engine/Cargo.toml": 'license = "AGPL-3.0-only"',
    "python/pyproject.toml": 'license = "AGPL-3.0-only"',
    "npm/package.json": '"license": "AGPL-3.0-only"',
    "HomebrewFormula/nab.rb": 'license "AGPL-3.0-only"',
    "CITATION.cff": 'license: "AGPL-3.0-only"',
}


def problems(root, names):
    """What is wrong with the files `names` under `root`, one line each."""
    found = []
    for name in names:
        path = root / name
        if not path.is_file():
            continue
        try:
            text = path.read_text(encoding="utf-8")
        except UnicodeDecodeError:
            continue
        if name.startswith(("third_party/", *THIRD_PARTY)):
            found += [f"{name}: a third-party file with the header of nab"] if HEADER[1] in text else []
            continue
        data = name.startswith(DATA)
        if path.suffix in WITH_HEADER and not data:
            top = "\n".join(text.split("\n")[:5])
            found += [f"{name}: no line '{line}' at the top" for line in HEADER if line not in top]
        if not data and name not in ABOUT_LICENCES:
            found += [f"{name}: names other terms: {hit.group()}" for hit in OTHER_TERMS.finditer(text)]
    if hashlib.sha256((root / "LICENSE").read_bytes()).hexdigest() != LICENSE_SHA256:
        found.append("LICENSE: not the unchanged text of the AGPL, version 3")
    if '"nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab"' not in (root / "NOTICE").read_text(encoding="utf-8"):
        found.append("NOTICE: the author credit is missing")
    for name, line in FIELDS.items():
        if line not in (root / name).read_text(encoding="utf-8"):
            found.append(f"{name}: no {line}")
    for folder in THIRD_PARTY:
        if not any((root / folder / name).is_file() for name in ("LICENSE", "LICENSE.txt")):
            found.append(f"{folder}: third-party files without their licence")
    return found


def main():
    listed = subprocess.run(["git", "ls-files", "-z"], cwd=ROOT, capture_output=True, text=True, check=True)
    found = problems(ROOT, listed.stdout.split("\0"))
    print("\n".join(found) or "one licence: ok")
    return 1 if found else 0


if __name__ == "__main__":
    sys.exit(main())
