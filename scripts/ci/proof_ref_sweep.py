#!/usr/bin/env python3
"""Sweep of stale proof/* branches (MIK-11538).

The red proof and lint proof workflows need their commit on the remote, so
lanes push a `proof/...` branch per run and nothing removes it. This script,
run daily by .github/workflows/proof-ref-sweep.yml, deletes the ones that are
stale. It is stdlib only and does its I/O through one injected `call`, so the
selection rule is tested without a real ref (proof_ref_sweep_test.py).

A ref is deleted only if ALL of these hold:
  * its full name is `refs/heads/proof/` plus a plain name (see `valid_ref`);
  * it was last used more than two days ago (newest push or creation recorded
    for it; the tip commit's date only when the repository has no record);
  * it is not the head or base of an open pull request of this repository;
  * no Red proof or Lint proof run is queued, in progress, waiting or pending
    (a dispatch run does not show its `sha` input, so a run for THIS tip
    cannot be told from another: any run in flight keeps every ref).
Anything that cannot be established keeps the ref.

    proof_ref_sweep.py [--dry-run true|false]    (default true; needs GH_TOKEN
                                                  and GITHUB_REPOSITORY)
"""

import json
import os
import re
import subprocess
import sys
from datetime import datetime, timedelta, timezone

PREFIX = "refs/heads/proof/"
MAX_AGE = timedelta(days=2)
WORKFLOWS = ("red-proof.yml", "lint-proof.yml")
IN_FLIGHT = ("queued", "in_progress", "waiting", "pending", "requested")
NAME = re.compile(r"^refs/heads/proof/[A-Za-z0-9._/-]+$")
PER_PAGE = 100


def valid_ref(name):
    """A proof ref this script may touch: the exact prefix, plain characters,
    and none of the shapes git or a URL path would read as something else."""
    if not NAME.match(name):
        return False
    rest = name[len(PREFIX):]
    return (
        ".." not in rest
        and "//" not in rest
        and not rest.endswith("/")
        and not rest.endswith(".lock")
        and not any(part.startswith(".") for part in rest.split("/"))
    )


def parse_time(text):
    return datetime.fromisoformat(text.replace("Z", "+00:00"))


def plan(refs, now, busy, open_pr_refs, last_use):
    """One (action, name, sha, reason) per ref, action DELETE or KEEP.

    `busy` is None when no proof run is in flight, else the reason to keep
    everything; `open_pr_refs` the full names used by open pull requests;
    `last_use(name, sha)` the datetime of its last use or None (unknown)."""
    rows = []
    for ref in refs:
        name, sha = ref["name"], ref["sha"]
        if not valid_ref(name):
            rows.append(("KEEP", name, sha, "not a plain proof/ ref"))
        elif busy:
            rows.append(("KEEP", name, sha, busy))
        elif name in open_pr_refs:
            rows.append(("KEEP", name, sha, "head or base of an open pull request"))
        else:
            used = last_use(name, sha)
            if used is None:
                rows.append(("KEEP", name, sha, "age unknown"))
            elif now - used <= MAX_AGE:
                hours = int((now - used).total_seconds() // 3600)
                rows.append(("KEEP", name, sha, f"used {hours} h ago"))
            else:
                days = (now - used).days
                rows.append(("DELETE", name, sha, f"last used {days} days ago"))
    return rows


def delete_ref(call, repo, name):
    """The only delete in this file. It refuses any name that is not a proof ref
    before anything is sent."""
    if not valid_ref(name):
        raise ValueError(f"refusing to delete {name!r}: not a plain proof/ ref")
    call("DELETE", f"repos/{repo}/git/{name}")


def gh_call(method, path, **params):
    """gh api with the job token; returns parsed JSON or None for no body."""
    cmd = ["gh", "api", "-X", method, path]
    for key, value in params.items():
        cmd += ["-f", f"{key}={value}"]
    done = subprocess.run(cmd, capture_output=True, text=True, check=True)
    return json.loads(done.stdout) if done.stdout.strip() else None


def pages(call, path, key=None, **params):
    """Every item of a paged list. With `key` (a function giving an item's
    identity) it also stops when a page brings nothing new, so an endpoint that
    ignores `page` cannot loop forever."""
    page, seen = 1, set()
    while True:
        batch = call("GET", path, per_page=PER_PAGE, page=page, **params)
        if not batch:
            return
        fresh = [item for item in batch if key is None or key(item) not in seen]
        if not fresh:
            return
        if key:
            seen.update(key(item) for item in fresh)
        yield from fresh
        if len(batch) < PER_PAGE:
            return
        page += 1


def busy_reason(call, repo):
    """Why no ref may go today, or None. A failed read counts as busy."""
    try:
        for workflow in WORKFLOWS:
            for status in IN_FLIGHT:
                runs = call(
                    "GET",
                    f"repos/{repo}/actions/workflows/{workflow}/runs",
                    status=status,
                    per_page=1,
                )
                if runs["total_count"] > 0:
                    return f"a {workflow} run is {status}"
    except Exception as error:  # fail closed: an unread state is not an idle one
        return f"proof runs could not be read ({error})"
    return None


def open_pr_refs(call, repo):
    names = set()
    for pull in pages(call, f"repos/{repo}/pulls", state="open"):
        names.add("refs/heads/" + pull["base"]["ref"])
        head_repo = (pull["head"].get("repo") or {}).get("full_name")
        if head_repo == repo:
            names.add("refs/heads/" + pull["head"]["ref"])
    return names


def make_last_use(call, repo):
    def last_use(name, sha):
        try:
            activity = call("GET", f"repos/{repo}/activity", ref=name, per_page=1)
            if activity:
                return parse_time(activity[0]["timestamp"])
            commit = call("GET", f"repos/{repo}/commits/{sha}")
            return parse_time(commit["commit"]["committer"]["date"])
        except Exception:
            return None

    return last_use


def run(call, repo, now, dry_run, out=print):
    """List, plan, delete (unless dry). Returns the number of failed deletes."""
    refs = [
        {"name": item["ref"], "sha": item["object"]["sha"]}
        for item in pages(
            call,
            f"repos/{repo}/git/matching-refs/heads/proof/",
            key=lambda item: item["ref"],
        )
    ]
    rows = plan(
        refs,
        now,
        busy_reason(call, repo),
        open_pr_refs(call, repo),
        make_last_use(call, repo),
    )
    failed = deleted = 0
    for action, name, sha, reason in rows:
        if action == "KEEP":
            out(f"KEEP {name} {sha} {reason}")
            continue
        if dry_run:
            out(f"WOULD DELETE {name} {sha} {reason}")
            continue
        try:
            current = call("GET", f"repos/{repo}/git/{name.replace('refs/', 'ref/', 1)}")
            if current["object"]["sha"] != sha:
                out(f"KEEP {name} {sha} moved to {current['object']['sha']} since it was read")
                continue
            delete_ref(call, repo, name)
            deleted += 1
            out(f"DELETE {name} {sha} {reason}")
        except Exception as error:
            failed += 1
            out(f"FAILED {name} {sha} {error}")
    kept = sum(1 for row in rows if row[0] == "KEEP")
    out(f"{len(rows)} proof refs: {len(rows) - kept} eligible, {deleted} deleted, "
        f"{failed} failed, dry run {dry_run}")
    return failed


def main(argv):
    dry_run = True
    if len(argv) == 3 and argv[1] == "--dry-run":
        dry_run = argv[2] != "false"
    elif len(argv) != 1:
        print("usage: proof_ref_sweep.py [--dry-run true|false]", file=sys.stderr)
        return 2
    repo = os.environ["GITHUB_REPOSITORY"]
    failed = run(gh_call, repo, datetime.now(timezone.utc), dry_run)
    # A live run that failed a delete ends red, so a sweep that stopped working
    # is noticed; a dry run never does.
    return 1 if failed and not dry_run else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
