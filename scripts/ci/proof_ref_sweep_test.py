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


def table(refs, ages, open_prs=frozenset()):
    """Actions by ref name; `ages` maps a name to its age (None = unknown)."""
    def last_use(name, _sha):
        age = ages.get(name)
        return None if age is None else NOW - age

    rows = sweep.plan(refs, NOW, set(open_prs), last_use)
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

    def __init__(self, refs, ages, prs=(), moved=(), fail=(), later_prs=None):
        self.refs = refs  # name -> sha
        self.ages = ages  # name -> timedelta | None
        self.prs = list(prs)
        self.later_prs = later_prs  # what the second listing of pulls returns
        self.pull_listings = 0
        self.moved = set(moved)
        self.fail = set(fail)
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
        if path.endswith("/pulls"):
            if params["page"] == 1:
                self.pull_listings += 1
            if self.pull_listings > 1 and self.later_prs is not None:
                return self.later_prs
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
        # The sweep needs no Actions permission: it never asks for runs.
        self.assertFalse(any("/actions/" in path for _method, path in api.log))

    def test_a_dry_run_sends_no_delete(self):
        api = Api(REFS, AGES)
        failed, lines = self.go(api, dry_run=True)
        self.assertEqual((failed, api.deleted), (0, []))
        self.assertTrue(any(line.startswith("WOULD DELETE refs/heads/proof/old") for line in lines))

    def test_an_open_pull_request_head_is_not_deleted(self):
        prs = [
            {
                "number": 1,
                "base": {"ref": "main"},
                "head": {"ref": "proof/old", "repo": {"full_name": REPO}},
            }
        ]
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

    def test_pull_requests_are_listed_with_the_same_repeat_page_stop(self):
        # An endpoint that ignores `page` and answers a full page every time.
        many = [
            {
                "number": n,
                "base": {"ref": "main"},
                "head": {"ref": f"topic{n}", "repo": {"full_name": REPO}},
            }
            for n in range(sweep.PER_PAGE)
        ]
        calls = []

        def call(method, path, **params):
            calls.append(params["page"])
            return many

        names = sweep.open_pr_refs(call, REPO)
        self.assertIn("refs/heads/topic7", names)
        self.assertLess(len(calls), 5)


class LatePullRequests(unittest.TestCase):
    def test_a_ref_that_became_a_pull_request_head_is_kept_and_pulls_are_listed_once_more(self):
        old = "refs/heads/proof/old"
        other = "refs/heads/proof/other"
        taken = [
            {
                "number": 2,
                "base": {"ref": "main"},
                "head": {"ref": "proof/old", "repo": {"full_name": REPO}},
            }
        ]
        api = Api({old: SHA, other: SHA}, {old: OLD, other: OLD}, prs=[], later_prs=taken)
        lines = []
        failed = sweep.run(api, REPO, NOW, False, out=lines.append)
        self.assertEqual(failed, 0)
        self.assertEqual(api.deleted, [other])
        self.assertEqual(api.pull_listings, 2)  # once before planning, once before deleting
        self.assertTrue(any("since the first listing" in line for line in lines))

    def test_a_dry_run_or_nothing_to_delete_lists_pulls_once(self):
        old = "refs/heads/proof/old"
        dry = Api({old: SHA}, {old: OLD})
        sweep.run(dry, REPO, NOW, True, out=lambda _line: None)
        self.assertEqual(dry.pull_listings, 1)
        young = Api({old: SHA}, {old: timedelta(hours=1)})
        sweep.run(young, REPO, NOW, False, out=lambda _line: None)
        self.assertEqual(young.pull_listings, 1)


class DefaultBranchGuard(unittest.TestCase):
    """The default branch comes from the repository API, whatever the event:
    a scheduled run's payload has no repository object, a dispatch run's has."""

    @staticmethod
    def api(default):
        def call(method, path, **params):
            if default is None:
                raise RuntimeError("HTTP 404")
            return {"default_branch": default}

        return call

    def test_the_default_branch_passes_for_a_schedule_and_for_a_dispatch(self):
        for run_ref in ("refs/heads/main",):
            self.assertIsNone(sweep.default_branch_guard(self.api("main"), REPO, run_ref))

    def test_any_other_ref_or_an_unreadable_default_refuses(self):
        for run_ref, default in [
            ("refs/heads/feature", "main"),
            ("refs/tags/v1", "main"),
            ("", "main"),
            ("refs/heads/main", ""),
            ("refs/heads/main", None),
            ("refs/heads/", ""),
        ]:
            self.assertIsNotNone(
                sweep.default_branch_guard(self.api(default), REPO, run_ref),
                (run_ref, default),
            )

    def test_the_guard_does_not_read_the_event_payload(self):
        # The only input besides the API answer is the ref the run is on.
        import inspect

        self.assertEqual(list(inspect.signature(sweep.default_branch_guard).parameters),
                         ["call", "repo", "run_ref"])


if __name__ == "__main__":
    unittest.main()
