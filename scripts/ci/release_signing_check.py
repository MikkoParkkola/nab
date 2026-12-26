#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
# nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.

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
# The launcher job never writes to the release: immutable releases refuse an upload
# after publication (MIK-11207), and npm plus the run's artifact are its channels.
ATTEST_ONLY = {"contents": "read", "id-token": "write", "attestations": "write"}
# What each job may do with the GitHub token (the table of the design note).
RIGHTS = {
    "security-gate": READ,
    "test": READ,
    "build": READ,
    "licenses": READ,
    "release": SIGN,
    "launcher": ATTEST_ONLY,
    "publish": READ,
    "publish-mcp-registry": {"contents": "read", "id-token": "write"},
    "tap": READ,
}
ATTEST = re.compile(r"actions/attest-build-provenance@([0-9a-f]{40})\b")
# Shipped next to the binaries: copied from the tag's checkout, checksummed, attested (MIK-11557).
LICENCE_FILES = ["LICENSE", "NOTICE", "THIRD-PARTY-LICENSES", "COPYRIGHT-library.html"]
# A failed `release` must skip everything after it: the jobs and what each waits for.
NEEDS = {
    "release": "build",
    "launcher": "release",
    "publish": "release",
    "tap": "release",
    "publish-mcp-registry": "publish",
}


def permission_block(lines, indent):
    """{key: value} of a `permissions:` entry whose key sits at `indent` spaces, or None.

    Fails closed: an inline form (`permissions: write-all`) comes back as {"inline": value},
    which equals no expected rights. Trailing comments are ignored."""
    lines = [re.sub(r"\s+#.*$", "", line) for line in lines]
    for i, line in enumerate(lines):
        m = re.fullmatch(" " * indent + r"permissions:\s*(.*?)\s*", line)
        if not m:
            continue
        if m.group(1):
            return {"inline": m.group(1)}
        found = {}
        for body in lines[i + 1:]:
            if not body.strip():
                continue
            kv = re.match(r"^" + " " * (indent + 2) + r"([a-z-]+):\s*(\S+)\s*$", body)
            if not kv:
                break
            found[kv.group(1)] = kv.group(2)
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


def uses_of(step):
    m = re.search(r"^(?:      - |        )uses:\s*(\S+)", step, re.M)
    return m.group(1) if m else ""


def attest_index(steps):
    return [i for i, step in enumerate(steps) if uses_of(step).startswith("actions/attest-build-provenance@")]


def check_attest(job, steps, problems, subject, publisher):
    """One attest step, pinned, hard-failing, before EVERY step matching `publisher`."""
    found = attest_index(steps)
    if len(found) != 1:
        problems.append(f"{job}: expected exactly one attest step, found {len(found)}")
        return
    text = steps[found[0]]
    if not ATTEST.fullmatch(uses_of(text)):
        problems.append(f"{job}: the attest action is not pinned by a 40-hex commit sha")
    if re.search(r"^(      - |        )(continue-on-error|if):", text, re.M):
        problems.append(f"{job}: the attest step must not have continue-on-error or if")
    if not re.search(r"^          subject-path:\s*" + re.escape(subject) + r"\s*$", text, re.M):
        problems.append(f"{job}: the attest step must sign {subject}")
    later = [i for i, step in enumerate(steps) if re.search(publisher, step)]
    if not later or min(later) < found[0]:
        problems.append(f"{job}: the attest step must come before every step matching {publisher}")


def check_release_steps(steps, problems):
    """In `release`: attest, then copy the bundle, then verify it with the README's own command, then publish."""
    attest = attest_index(steps)
    copy = [i for i, s in enumerate(steps) if "bundle-path" in s and "nab-attestations.jsonl" in s]
    verify = [i for i, s in enumerate(steps) if "gh attestation verify" in s and "--bundle" in s]
    publish = [i for i, s in enumerate(steps) if "softprops/action-gh-release" in uses_of(s)]
    if not (attest and copy and verify and publish):
        problems.append("release: needs the attest, bundle copy, bundle verify and release steps")
        return
    if not attest[0] < copy[0] < verify[0] < publish[0]:
        problems.append("release: the order must be attest, bundle copy, bundle verify, create release")
    if "nab-attestations.jsonl" not in steps[publish[0]]:
        problems.append("release: nab-attestations.jsonl must be in the release files")
    command = re.search(r"gh attestation verify(?:[^\n]*\\\n)*[^\n]*", steps[verify[0]])
    for flag in ("--bundle", "--repo", "--signer-workflow", "--source-ref"):
        if flag not in command.group(0):
            problems.append(f"release: the `gh attestation verify` command itself must carry {flag}")
    prepare = next((s for s in steps if "sha256sum nab-*" in s), "")
    # Both the sha256sum command and its shasum fallback must list every licence file.
    sums = [part for ln in prepare.splitlines() for part in ln.split("||") if "sha256sum nab-*" in part or "shasum -a 256 nab-*" in part]
    if len(sums) < 2 or not all(name in part.split() for part in sums for name in LICENCE_FILES):
        problems.append("release: all licence files in the checksum command are required: " + " ".join(LICENCE_FILES))
    listed = {line.strip() for line in steps[publish[0]].splitlines()}
    if not all(f"release/{name}" in listed for name in LICENCE_FILES):
        problems.append("release: all licence files in the release files are required: " + " ".join(LICENCE_FILES))
    if not re.search(r"^\s*sha256sum -c checksums-sha256\.txt\s*$", steps[verify[0]], re.M):
        problems.append("release: the bundle verify step must run the full manifest check")
    if not re.search(r"grep '[^']*\$' checksums-sha256\.txt \| sha256sum -c -", steps[verify[0]]):
        problems.append("release: the bundle verify step must run the README's one-file pipeline")
    download = [s for s in steps if "actions/download-artifact" in uses_of(s)]
    if not download or not re.search(r"^          pattern:\s*nab-\*\s*$", download[0], re.M):
        problems.append("release: the artifact download must be limited with `pattern: nab-*` (a retry must not pull the launcher artifact in)")


def check_hard_steps(job, steps, problems, soft_ok=()):
    """No step of a signing job may be skipped (`if`) or soft-failing, except the named ones."""
    for step in steps:
        label = re.search(r"^(?:      - |        )name:\s*(.*)$", step, re.M)
        label = label.group(1) if label else uses_of(step)
        if re.search(r"^(      - |        )if:", step, re.M):
            problems.append(f"{job}: step {label!r} must not have `if`")
        if re.search(r"^(      - |        )continue-on-error:", step, re.M) and not any(ok in step for ok in soft_ok):
            problems.append(f"{job}: step {label!r} must not have continue-on-error")


def problems_of(text):
    # Comment-only lines carry no behaviour: drop them so a sha or path in a comment counts for nothing.
    lines = [line for line in text.splitlines() if not line.lstrip().startswith("#")]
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
        publishers = r"softprops/action-gh-release|actions/upload-artifact|gh release (create|upload)"
        check_attest("release", steps, problems, "release/*", publishers)
        check_release_steps(steps, problems)
        check_hard_steps("release", steps, problems, soft_ok=("name: release-checksums",))
    if "launcher" in jobs:
        steps = split_steps(jobs["launcher"])
        check_hard_steps("launcher", steps, problems)
        publishers = r"actions/upload-artifact"
        check_attest("launcher", steps, problems, "launcher/*.tgz", publishers)
        if not any("actions/upload-artifact" in step for step in steps):
            problems.append("launcher: the step that uploads the artifact is missing")
        for step in steps:
            if "actions/upload-artifact" in uses_of(step) and not re.search(r"^\s+launcher/\*\.tgz\s*$", step, re.M):
                problems.append("launcher: the artifact upload must carry launcher/*.tgz (the operator's only source for npm)")
        for step in steps:
            if re.search(r"gh release|softprops/action-gh-release", step):
                problems.append("launcher: must not write to the release (immutable releases refuse it)")
    if "build" in jobs:
        body = "\n".join(jobs["build"])
        # The notices of the Rust standard library come from the toolchain that builds the release.
        if not re.search(r"if-no-files-found:\s*error\s*\n\s*path:\s*rust-notices/COPYRIGHT-library\.html", body):
            problems.append("build: the Rust library notices must be uploaded with if-no-files-found: error")
    if "licenses" in jobs:
        steps = split_steps(jobs["licenses"])
        check_hard_steps("licenses", steps, problems)
        if not any(re.search(r"^\s+run:\s*python3 scripts/ci/third_party_licenses\.py --check\s*$", s, re.M) for s in steps):
            problems.append("licenses: the job must run `python3 scripts/ci/third_party_licenses.py --check`")
    if "build" in jobs and not re.search(r"^    needs:.*\blicenses\b", "\n".join(jobs["build"]), re.M):
        problems.append("build: must wait for the licenses job (a stale THIRD-PARTY-LICENSES stops the release)")
    for name in sorted(set(NEEDS) | {"release", "launcher", "licenses", "build"}):
        if name not in jobs:
            continue
        body = "\n".join(jobs[name])
        if re.search(r"""^    ["']?(if|continue-on-error)["']?\s*:""", body, re.M):
            problems.append(f"{name}: a job on the release path must not have if or continue-on-error")
        need = NEEDS.get(name)
        if need and not re.search(rf"^    needs:\s*{re.escape(need)}\s*$", body, re.M):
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
