#!/usr/bin/env python3
"""Static check of .github/workflows/release.yml for release signing (MIK-11553).

    release_signing_check.py [WORKFLOW]      exit 0 clean, 1 with the problems listed

It reads the workflow's text by pattern (no YAML library, like check_feature_tests.py)
and fails unless: the token rights are the table below, the attestation steps
exist in `release` and `launcher`, run BEFORE the step that publishes what they
sign, are pinned by a full commit sha and cannot fail softly, and the one bundle
file reaches the release.
"""

import re
import sys
from pathlib import Path

READ = {"contents": "read"}
SIGN = {"contents": "write", "id-token": "write", "attestations": "write"}
# What each job may do with the GitHub token (the table of the design note).
RIGHTS = {
    "security-gate": READ,
    "test": READ,
    "build": READ,
    "release": SIGN,
    "launcher": SIGN,
    "publish": READ,
    "publish-mcp-registry": {"contents": "read", "id-token": "write"},
    "tap": READ,
}
ATTEST = re.compile(r"actions/attest-build-provenance@([0-9a-f]{40})\b")
# A failed `release` must skip everything after it: the jobs and what each waits for.
NEEDS = {
    "release": "build",
    "launcher": "release",
    "publish": "release",
    "tap": "release",
    "publish-mcp-registry": "publish",
}


def permission_block(lines, indent):
    """{key: value} of a `permissions:` block whose key sits at `indent` spaces, or None."""
    for i, line in enumerate(lines):
        if re.fullmatch(" " * indent + r"permissions:\s*", line):
            found = {}
            for body in lines[i + 1:]:
                m = re.match(r"^" + " " * (indent + 2) + r"([a-z-]+):\s*(\S+)\s*$", body)
                if not m:
                    break
                found[m.group(1)] = m.group(2)
            return found
    return None


def split_jobs(lines):
    """name -> its lines, for the entries under the top-level `jobs:`."""
    start = lines.index("jobs:") + 1
    jobs, name = {}, None
    for line in lines[start:]:
        m = re.fullmatch(r"  ([A-Za-z0-9_-]+):\s*", line)
        if m:
            name = m.group(1)
            jobs[name] = []
        elif name:
            jobs[name].append(line)
    return jobs


def split_steps(job):
    steps = []
    for line in job:
        if line.startswith("      - "):
            steps.append([line])
        elif steps and (line.startswith("        ") or not line.strip()):
            steps[-1].append(line)
    return ["\n".join(step) for step in steps]


def attest_index(steps):
    return [i for i, step in enumerate(steps) if "attest-build-provenance" in step]


def check_attest(job, steps, problems, subject, publisher):
    """One attest step, pinned, hard-failing, before the step matching `publisher`."""
    found = attest_index(steps)
    if len(found) != 1:
        problems.append(f"{job}: expected exactly one attest step, found {len(found)}")
        return
    text = steps[found[0]]
    if not ATTEST.search(text):
        problems.append(f"{job}: the attest action is not pinned by a 40-hex commit sha")
    if re.search(r"^(      - |        )(continue-on-error|if):", text, re.M):
        problems.append(f"{job}: the attest step must not have continue-on-error or if")
    if not re.search(r"subject-path:\s*" + re.escape(subject) + r"\s*$", text, re.M):
        problems.append(f"{job}: the attest step must sign {subject}")
    later = [i for i, step in enumerate(steps) if re.search(publisher, step)]
    if not later or min(later) < found[0]:
        problems.append(f"{job}: the attest step must come before the step matching {publisher}")


def problems_of(text):
    lines = text.splitlines()
    problems = []
    if permission_block(lines, 0) != READ:
        problems.append("workflow-level permissions must be exactly contents: read")
    jobs = split_jobs(lines)
    for name in sorted(set(jobs) ^ set(RIGHTS)):
        problems.append(f"job {name!r} is not in the rights table (or the table lists a job the file lacks)")
    for name, rights in RIGHTS.items():
        if name not in jobs:
            continue
        own = permission_block(jobs[name], 4)
        if (own if own is not None else READ) != rights:
            problems.append(f"{name}: token rights are {own if own is not None else 'the workflow default'}, expected {rights}")
    if "release" in jobs:
        steps = split_steps(jobs["release"])
        check_attest("release", steps, problems, "release/*", r"softprops/action-gh-release")
        release_step = next((s for s in steps if "softprops/action-gh-release" in s), "")
        if "nab-attestations.jsonl" not in release_step:
            problems.append("release: nab-attestations.jsonl must be in the release files")
        if not any("bundle-path" in s and "nab-attestations.jsonl" in s for s in steps):
            problems.append("release: no step copies the attest bundle-path to nab-attestations.jsonl")
    if "launcher" in jobs:
        publishers = r"actions/upload-artifact|gh release upload"
        check_attest("launcher", split_steps(jobs["launcher"]), problems, "launcher/*.tgz", publishers)
    for name, need in NEEDS.items():
        if name in jobs and not re.search(rf"^    needs:\s*{re.escape(need)}\s*$", "\n".join(jobs[name]), re.M):
            problems.append(f"{name}: must have `needs: {need}`")
    return problems


def main(argv):
    path = Path(argv[1] if len(argv) > 1 else ".github/workflows/release.yml")
    found = problems_of(path.read_text(encoding="utf-8"))
    for problem in found:
        print(f"::error::{problem}", file=sys.stderr)
    return 1 if found else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
