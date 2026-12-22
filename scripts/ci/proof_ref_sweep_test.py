#!/usr/bin/env python3
"""Self-test of proof_ref_sweep.py: which refs the sweep may delete, and that
nothing else can be reached. No network: `call` is a fake API."""

import sys
import unittest
from datetime import datetime, timedelta, timezone
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import proof_ref_sweep as sweep  # noqa: E402

NOW = datetime(2026, 12, 22, 12, 0, tzinfo=timezone.utc)
SHA = "a" * 40
REPO = "owner/repo"


def ref(name, sha=SHA):
    return {"name": name, "sha": sha}


def table(refs, ages, busy=None, open_prs=frozenset()):
    """Actions by ref name; `ages` maps a name to its age (None = unknown)."""
    def last_use(name, _sha):
        age = ages.get(name)
        return None if age is None else NOW - age

    rows = sweep.plan(refs, NOW, busy, set(open_prs), last_use)
    return {name: (action, reason) for action, name, _sha, reason in rows}


class Plan(unittest.TestCase):
    def test_age_boundary_is_strictly_older_than_two_days(self):
        refs = [ref("refs/heads/proof/a"), ref("refs/heads/proof/b"), ref("refs/heads/proof/c")]
        got = table(refs, {
            "refs/heads/proof/a": timedelta(days=1),
            "refs/heads/proof/b": timedelta(days=2),
            "refs/heads/proof/c": timedelta(days=2, seconds=1),
        })
        self.assertEqual(got["refs/heads/proof/a"][0], "KEEP")
        self.assertEqual(got["refs/heads/proof/b"][0], "KEEP")
        self.assertEqual(got["refs/heads/proof/c"][0], "DELETE")

    def test_names_that_are_not_plain_proof_refs_are_never_deleted(self):
        bad = [
            "refs/heads/main",
            "refs/heads/proofs/x",
            "refs/heads/proof",
            "refs/heads/proof/",
            "refs/heads/proof/a b",
            "refs/heads/proof/../main",
            "refs/heads/proof/a//b",
            "refs/heads/proof/a/",
            "refs/heads/proof/.hidden",
            "refs/heads/proof/x.lock",
            "refs/tags/proof/x",
            "refs/heads/Proof/x",
            "proof/x",
        ]
        old = timedelta(days=30)
        got = table([ref(n) for n in bad], {n: old for n in bad})
        for name in bad:
            self.assertEqual(got[name][0], "KEEP", name)
        for good in ("refs/heads/proof/11463-a1-red", "refs/heads/proof/a.b_c-d/e"):
            self.assertEqual(table([ref(good)], {good: old})[good][0], "DELETE", good)

    def test_a_proof_run_in_flight_keeps_everything(self):
        name = "refs/heads/proof/old"
        got = table([ref(name)], {name: timedelta(days=30)}, busy="a red-proof.yml run is queued")
        self.assertEqual(got[name], ("KEEP", "a red-proof.yml run is queued"))

    def test_an_open_pull_request_branch_is_kept(self):
        name = "refs/heads/proof/pr-head"
        got = table([ref(name)], {name: timedelta(days=30)}, open_prs={name})
        self.assertEqual(got[name][0], "KEEP")

    def test_unknown_age_is_kept(self):
        name = "refs/heads/proof/unknown"
        self.assertEqual(table([ref(name)], {name: None})[name], ("KEEP", "age unknown"))


class Guard(unittest.TestCase):
    def test_delete_refuses_a_name_outside_proof_and_sends_nothing(self):
        sent = []
        for name in ("refs/heads/main", "refs/tags/v1", "refs/heads/proof/../main", "main"):
            with self.assertRaises(ValueError):
                sweep.delete_ref(lambda *a, **k: sent.append(a), REPO, name)
        self.assertEqual(sent, [])

    def test_delete_sends_one_delete_for_a_proof_ref(self):
        sent = []
        sweep.delete_ref(lambda *a, **k: sent.append(a), REPO, "refs/heads/proof/x")
        self.assertEqual(sent, [("DELETE", f"repos/{REPO}/git/refs/heads/proof/x")])


class Api:
    """A fake of the REST calls the script makes."""

    def __init__(self, refs, ages, runs_in_flight=False, prs=(), moved=(), fail=(), runs_error=False):
        self.refs = refs  # name -> sha
        self.ages = ages  # name -> timedelta | None
        self.runs_in_flight = runs_in_flight
        self.prs = list(prs)
        self.moved = set(moved)
        self.fail = set(fail)
        self.runs_error = runs_error
        self.deleted = []
        self.log = []

    def __call__(self, method, path, **params):
        self.log.append((method, path))
        if method == "DELETE":
            name = path.split("/git/", 1)[1]
            if name in self.fail:
                raise RuntimeError("HTTP 422")
            self.deleted.append(name)
            return None
        if path.endswith("/git/matching-refs/heads/proof/"):
            return [{"ref": n, "object": {"sha": s}} for n, s in self.refs.items()]
        if "/actions/workflows/" in path:
            if self.runs_error:
                raise RuntimeError("HTTP 500")
            busy = self.runs_in_flight and "red-proof" in path and params["status"] == "queued"
            return {"total_count": 1 if busy else 0}
        if path.endswith("/pulls"):
            return self.prs
        if path.endswith("/activity"):
            age = self.ages.get(params["ref"])
            if age is None:
                raise RuntimeError("HTTP 500")
            return [{"timestamp": (NOW - age).isoformat()}]
        if "/git/ref/" in path:
            name = "refs/" + path.split("/git/ref/", 1)[1]
            sha = "b" * 40 if name in self.moved else self.refs[name]
            return {"object": {"sha": sha}}
        raise AssertionError(f"unexpected call {method} {path}")


OLD = timedelta(days=9)
REFS = {
    "refs/heads/proof/old": SHA,
    "refs/heads/proof/new": SHA,
    "refs/heads/proof/moved": SHA,
}
AGES = {"refs/heads/proof/old": OLD, "refs/heads/proof/new": timedelta(hours=3), "refs/heads/proof/moved": OLD}


class Run(unittest.TestCase):
    def go(self, api, dry_run=False):
        lines = []
        failed = sweep.run(api, REPO, NOW, dry_run, out=lines.append)
        return failed, lines

    def test_live_deletes_only_the_eligible_ref(self):
        api = Api(REFS, AGES, moved={"refs/heads/proof/moved"})
        failed, lines = self.go(api)
        self.assertEqual(failed, 0)
        self.assertEqual(api.deleted, ["refs/heads/proof/old"])
        self.assertTrue(any("moved to" in line for line in lines))

    def test_a_dry_run_sends_no_delete(self):
        api = Api(REFS, AGES)
        failed, lines = self.go(api, dry_run=True)
        self.assertEqual((failed, api.deleted), (0, []))
        self.assertTrue(any(line.startswith("WOULD DELETE refs/heads/proof/old") for line in lines))

    def test_a_run_in_flight_deletes_nothing(self):
        api = Api(REFS, AGES, runs_in_flight=True)
        self.go(api)
        self.assertEqual(api.deleted, [])

    def test_unreadable_runs_delete_nothing(self):
        api = Api(REFS, AGES, runs_error=True)
        self.go(api)
        self.assertEqual(api.deleted, [])

    def test_an_open_pull_request_head_is_not_deleted(self):
        prs = [{"base": {"ref": "main"}, "head": {"ref": "proof/old", "repo": {"full_name": REPO}}}]
        old = "refs/heads/proof/old"
        api = Api({old: SHA}, {old: OLD}, prs=prs)
        self.go(api)
        self.assertEqual(api.deleted, [])

    def test_a_failed_delete_is_counted_and_the_rest_go_on(self):
        refs = {"refs/heads/proof/a": SHA, "refs/heads/proof/b": SHA}
        ages = {"refs/heads/proof/a": OLD, "refs/heads/proof/b": OLD}
        api = Api(refs, ages, fail={"refs/heads/proof/a"})
        failed, lines = self.go(api)
        self.assertEqual(failed, 1)
        self.assertEqual(api.deleted, ["refs/heads/proof/b"])
        self.assertTrue(any(line.startswith("FAILED refs/heads/proof/a") for line in lines))

    def test_unknown_age_deletes_nothing(self):
        api = Api({"refs/heads/proof/x": SHA}, {"refs/heads/proof/x": None})
        self.go(api)
        self.assertEqual(api.deleted, [])


class Paging(unittest.TestCase):
    def test_an_endpoint_that_ignores_page_cannot_loop_forever(self):
        refs = {f"refs/heads/proof/r{n}": SHA for n in range(250)}
        ages = {name: OLD for name in refs}
        api = Api(refs, ages)  # answers every page with the same 250 refs
        lines = []
        failed = sweep.run(api, REPO, NOW, True, out=lines.append)
        self.assertEqual(failed, 0)
        self.assertEqual(sum(1 for line in lines if line.startswith("WOULD DELETE")), 250)
        self.assertLess(len(api.log), 2000)

    def test_a_list_that_pages_is_read_to_the_end(self):
        everything = [{"n": n} for n in range(230)]

        def call(method, path, **params):
            start = (params["page"] - 1) * sweep.PER_PAGE
            return everything[start:start + sweep.PER_PAGE]

        self.assertEqual(list(sweep.pages(call, "x", key=lambda item: item["n"])), everything)


if __name__ == "__main__":
    unittest.main()
