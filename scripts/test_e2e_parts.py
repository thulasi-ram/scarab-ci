#!/usr/bin/env python3
"""Tests for scripts/e2e_parts.py and the table of passes: python3 -I scripts/test_e2e_parts.py"""

import re
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import e2e_parts  # noqa: E402

ROOT = Path(__file__).resolve().parent.parent


def needs(passes, **results):
    """What GitHub gives the last job: every part green, but for `results`."""
    out = {}
    for part in "abc":
        record = " ".join(f"{n}=1" for n in e2e_parts.passes_of(part, passes))
        result = results.get(part, "success")
        out[f"e2e-{part}"] = {
            "result": result,
            "outputs": {"passes": record} if result == "success" else {},
        }
    return out


class UnionTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.passes = e2e_parts.table()

    def wrong(self, given):
        return "\n".join(e2e_parts.union(given, self.passes)[0])

    def test_all_parts_green(self):
        wrong, total = e2e_parts.union(needs(self.passes), self.passes)
        self.assertEqual(wrong, [])
        self.assertEqual(set(total), set(self.passes))

    def test_a_part_that_did_not_succeed(self):
        for result in ("failure", "cancelled", "skipped"):
            with self.subTest(result):
                self.assertIn(f"e2e-b ended with `{result}`", self.wrong(needs(self.passes, b=result)))

    def test_a_part_is_not_needed(self):
        given = needs(self.passes)
        del given["e2e-c"]
        self.assertIn("the parts are ['a', 'b', 'c']", self.wrong(given))
        self.assertIn("ran crash_resume 0 time(s)", self.wrong(given))

    def test_a_green_part_without_a_record(self):
        given = needs(self.passes)
        given["e2e-a"]["outputs"] = {}
        self.assertIn("e2e-a: the pass cluster did not run", self.wrong(given))

    def test_a_pass_missing_twice_or_empty(self):
        given = needs(self.passes)
        b = given["e2e-b"]["outputs"]
        record = b["passes"]
        b["passes"] = record.replace("restore=1", "")
        self.assertIn("the pass restore did not run", self.wrong(given))
        b["passes"] = record + " cluster=46"
        self.assertIn("ran cluster 2 time(s), not 1", self.wrong(given))
        b["passes"] = record.replace("restore=1", "restore=0")
        self.assertIn("the pass restore ran no test", self.wrong(given))


class CountTest(unittest.TestCase):
    def test_what_each_kind_of_pass_prints(self):
        for text, tests in (
            ("\x1b[32;1m     Summary\x1b[0m [ 253.436s] \x1b[1m46\x1b[0m tests run: \x1b[1m46\x1b[0m "
             "\x1b[32;1mpassed\x1b[0m (\x1b[1m4\x1b[0m slow), \x1b[1m0\x1b[0m skipped", 46),
            ("     Summary [   0.039s] 1 test run: 1 passed, 2 skipped", 1),
            ("     Summary [   0.000s] 0 tests run: 0 passed, 7 skipped", 0),
            ("  2 passed (8.9s)\n     Summary [  13.130s] 1 test run: 1 passed, 0 skipped", 3),
            ("    ok: 2 requests, all authorized\n    ok: plugin scaled to 0", 2),
            ("==> pass: web-ui\nnothing to do", 0),
        ):
            with self.subTest(text):
                self.assertEqual(e2e_parts.count(text), tests)


class TableTest(unittest.TestCase):
    """e2e.sh has a command for each pass, and the workflow a job for each part."""

    def test_every_pass_has_a_command(self):
        script = (ROOT / "deploy/kind/e2e.sh").read_text()
        body = script[script.index("run_pass() {"):script.index("run_recorded() {")]
        commands = [n for line in re.findall(r"^    ([\w|-]+)\) ", body, re.M) for n in line.split("|")]
        self.assertEqual(sorted(commands), sorted(e2e_parts.table()))

    def setUp(self):
        self.jobs_of_parts = [f"e2e-{p}" for p in sorted(set("".join(e2e_parts.table().values())))]

    def test_every_part_is_a_required_check(self):
        spec = (ROOT / ".github/required-checks.txt").read_text()
        for job in (*self.jobs_of_parts, "e2e", "e2e-whole"):
            self.assertRegex(spec, rf"(?m)^required-if-run +e2e/{job} ")
        together = re.search(r"(?m)^together +(.*)$", spec)[1].split()
        self.assertEqual(together, [f"e2e/{j}" for j in (*self.jobs_of_parts, "e2e")])

    def test_the_jobs_of_the_workflow(self):
        """As text: the runner's python3 need not have a YAML parser."""
        text = (ROOT / ".github/workflows/e2e.yml").read_text()
        parts = re.split(r"(?m)^  ([\w-]+):\n", text[text.index("\njobs:\n"):])
        jobs = dict(zip(parts[1::2], parts[2::2]))
        self.assertEqual(sorted(jobs), sorted([*self.jobs_of_parts, "e2e", "e2e-whole"]))
        for alias in re.finditer(r"(?m)^[^#\n]*: \*(\w+)$", text):
            self.assertIn(f": &{alias[1]}", text[:alias.start()])

        def condition(job, anchor=""):
            found = re.search(rf"(?m)^    if: {anchor}>-\n((?:      .*\n)+)", jobs[job])
            return " ".join(found[1].split())

        first, *others = self.jobs_of_parts
        self.assertEqual(condition("e2e"), "always() && " + condition(first, "&labelled "))
        self.assertIn(f"    needs: [{', '.join(self.jobs_of_parts)}]\n", jobs["e2e"])
        self.assertIn("    if: github.event_name != 'pull_request'\n", jobs["e2e-whole"])
        for job in others:
            self.assertIn("    if: *labelled\n", jobs[job])
        for job in (*self.jobs_of_parts, "e2e-whole"):
            with self.subTest(job):
                part = "all" if job == "e2e-whole" else job[-1]
                self.assertIn(f"      E2E_PART: {part}\n", jobs[job])
                for line in ("outputs: {}passes", "steps: {}steps"):
                    self.assertIn("    " + line.format("&" if job == first else "*") + "\n", jobs[job])
        self.assertIn('run: just test e2e "part=$E2E_PART"\n', jobs[first])
        self.assertIn("run: python3 -I scripts/e2e_parts.py union\n", jobs["e2e"])


if __name__ == "__main__":
    unittest.main()
