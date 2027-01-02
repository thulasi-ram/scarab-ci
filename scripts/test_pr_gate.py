#!/usr/bin/env python3
"""Tests for scripts/pr_gate.py: python3 -I scripts/test_pr_gate.py

Each gives the gate an answer of GitHub's for one PR and the repository's own
.github/required-checks.txt, and reads its exit code.
"""

import contextlib
import io
import json
import sys
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import pr_gate  # noqa: E402

PARTS = ("e2e-a", "e2e-b", "e2e-c")


def suite(workflow, jobs, status="COMPLETED", at="2027-01-02T10:00:00Z", conclusion="SUCCESS"):
    """One workflow run. `jobs`: {name: conclusion}, None for one still running."""
    return {
        "status": status,
        "conclusion": conclusion,
        "createdAt": at,
        "workflowRun": {"workflow": {"name": workflow}},
        "checkRuns": {
            "pageInfo": {"hasNextPage": False},
            "nodes": [
                {"name": n, "status": "COMPLETED" if c else "IN_PROGRESS", "conclusion": c, "startedAt": at}
                for n, c in jobs.items()
            ],
        },
    }


def e2e(final="SUCCESS", **parts):
    jobs = {p: parts.get(p[-1], "SUCCESS") for p in PARTS}
    jobs["e2e-whole"] = "SKIPPED"
    if final != "absent":
        jobs["e2e"] = final
    return suite("e2e", jobs)


REST = [
    suite("ci", {j: "SUCCESS" for j in (
        "changes", "test-and-coverage", "clippy", "openapi-drift", "ui-tests", "docs-build", "ui-e2e")}),
    suite("image", {"changes": "SUCCESS", "chart": "SUCCESS"}),
    suite("security", {"scan": "SUCCESS"}),
]


def gate(*suites, labels=()):
    """Return (exit code, output) for a PR with these workflow runs."""
    pull = {
        "labels": {"nodes": [{"name": n} for n in labels]},
        "commits": {"nodes": [{"commit": {
            "oid": "0" * 40,
            "checkSuites": {"pageInfo": {"hasNextPage": False}, "nodes": list(suites)},
        }}]},
    }
    answer = mock.Mock(returncode=0, stdout=json.dumps({"data": {"repository": {"pullRequest": pull}}}))
    out = io.StringIO()
    with mock.patch.object(pr_gate.subprocess, "run", return_value=answer), contextlib.redirect_stdout(out):
        return pr_gate.main(["pr_gate.py", "1"]), out.getvalue()


class PrGateTest(unittest.TestCase):
    def assert_gate(self, given, code, *said, labels=()):
        got, out = gate(*given, labels=labels)
        self.assertEqual(got, code, out)
        for text in said:
            self.assertIn(text, out)

    def test_every_check_green(self):
        self.assert_gate([*REST, e2e()], 0)

    def test_without_ci_full_every_e2e_job_skips(self):
        skipped = {p[-1]: "SKIPPED" for p in PARTS}
        self.assert_gate([*REST, e2e("SKIPPED", **skipped)], 0)
        self.assert_gate(REST, 0)

    def test_a_part_that_did_not_pass_as_the_final_job_reports_it(self):
        for result in ("FAILURE", "CANCELLED", "SKIPPED"):
            with self.subTest(result):
                self.assert_gate([*REST, e2e("FAILURE", b=result)], 1, "e2e/e2e-b", "e2e/e2e")

    def test_a_part_that_did_not_pass_and_a_final_job_that_hides_it(self):
        for result in ("FAILURE", "CANCELLED", "SKIPPED"):
            for final in ("SUCCESS", "SKIPPED"):
                with self.subTest(part=result, final=final):
                    self.assert_gate([*REST, e2e(final, b=result)], 1, "not green: e2e/e2e-b")

    def test_the_final_job_did_not_pass(self):
        for result in ("FAILURE", "CANCELLED", "SKIPPED"):
            with self.subTest(result):
                self.assert_gate([*REST, e2e(result)], 1, "not green: e2e/e2e\n")

    def test_the_final_job_is_not_made_yet(self):
        started = e2e("absent")
        started["status"] = "IN_PROGRESS"
        self.assert_gate([*REST, started], 8, "still running: e2e/e2e\n")
        # An earlier run on the commit, without ci:full, skipped it.
        before = e2e("SKIPPED", **{p[-1]: "SKIPPED" for p in PARTS})
        self.assert_gate([*REST, before, started], 8, "still running: e2e/e2e\n")
        # The run ended and there never was one.
        self.assert_gate([*REST, e2e("absent")], 1, "not green: e2e/e2e\n")

    def test_a_later_run_that_skips_hides_no_failure(self):
        later = suite("e2e", {j: "SKIPPED" for j in (*PARTS, "e2e")}, at="2027-01-02T11:00:00Z")
        self.assert_gate([*REST, e2e("FAILURE", a="FAILURE"), later], 1, "e2e/e2e-a")

    def test_ci_full_and_no_e2e_job_ran(self):
        skipped = e2e("SKIPPED", **{p[-1]: "SKIPPED" for p in PARTS})
        for given in (REST, [*REST, skipped]):
            self.assert_gate(given, 8, "still running: e2e/e2e-a", "did not run on this", labels=["ci:full"])
        self.assert_gate([*REST, e2e()], 0, labels=["ci:full"])

    def test_a_workflow_that_did_not_start(self):
        for name in ("e2e", ".github/workflows/e2e.yml"):
            for labels in ([], ["ci:full"]):
                refused = suite(name, {}, conclusion="STARTUP_FAILURE")
                self.assert_gate([*REST, refused], 1, "without starting a job: e2e", labels=labels)
        # Cancelled before its first job, and replaced by a run that passed.
        replaced = suite("e2e", {}, conclusion="CANCELLED")
        self.assert_gate([*REST, replaced, e2e()], 0)
        later = suite("e2e", {}, conclusion="STARTUP_FAILURE", at="2027-01-02T11:00:00Z")
        self.assert_gate([*REST, e2e(), later], 1, "without starting a job: e2e")

    def test_a_run_a_newer_one_replaced(self):
        # A PR opened with ci:full starts two runs; the second cancels the first,
        # whose final job then fails.
        replaced = e2e("FAILURE", a="CANCELLED", b="CANCELLED", c="CANCELLED")
        self.assert_gate([*REST, replaced], 1, "not green: e2e/e2e-a")
        later = "2027-01-02T10:00:09Z"
        running = suite("e2e", dict.fromkeys(PARTS), status="IN_PROGRESS", at=later)
        self.assert_gate([*REST, replaced, running], 8, "still running: e2e/e2e-a", labels=["ci:full"])
        done = suite("e2e", dict.fromkeys((*PARTS, "e2e"), "SUCCESS"), at=later)
        self.assert_gate([*REST, replaced, done], 0, labels=["ci:full"])

    def test_a_whole_run_that_failed(self):
        whole = suite("e2e", {**{j: "SKIPPED" for j in (*PARTS, "e2e")}, "e2e-whole": "FAILURE"})
        for given in ([whole, e2e()], [e2e(), whole]):
            self.assert_gate([*REST, *given], 1, "not green: e2e/e2e-whole\n")

    def test_of_two_runs_in_one_second_the_one_that_did_not_pass_counts(self):
        cancelled = e2e("CANCELLED", a="CANCELLED")
        for given in ([cancelled, e2e()], [e2e(), cancelled]):
            self.assert_gate([*REST, *given], 1, "e2e/e2e-a")

    def test_the_skip_label(self):
        self.assert_gate([*REST, e2e()], 1, "ci:skip", labels=["ci:skip"])


if __name__ == "__main__":
    unittest.main()
