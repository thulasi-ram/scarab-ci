#!/usr/bin/env python3
"""Did every pass of `just test e2e` run, and run tests? (.github/workflows/e2e.yml)

Usage:
    e2e_parts.py count <log>            # tests that passed, as a pass's output shows them
    e2e_parts.py part <part> <record>   # one job: its record has all its passes, once
    e2e_parts.py union                  # the last job: $NEEDS, from `toJSON(needs)`

The passes and their parts come from `deploy/kind/e2e.sh --list`, which reads the
table e2e.sh itself runs (deploy/kind/e2e-passes.sh). A record is what e2e.sh
writes to SCARAB_E2E_RECORD: `<pass>=<tests>` for each pass that passed.

`part` prints the record on one line, for the job's output. `union` fails unless
every job in $NEEDS ended with `success`, there is one job `e2e-<part>` for each
part and no other, and their records together are the table: each pass once, each
depot-authz gate once in every part, and no pass without a test.

Exit codes:  0 all of it ran  ·  1 it did not  ·  2 usage error
"""

import json
import os
import re
import subprocess
import sys
from pathlib import Path

E2E = Path(__file__).resolve().parent.parent / "deploy" / "kind" / "e2e.sh"
GATE = "depot-authz-"
ANSI = re.compile(r"\x1b\[[0-9;]*m")
# What one passed test looks like in the output of nextest and of Playwright (a
# summary line each), and of plugin-verify.sh (a line for each check).
COUNTS = (
    re.compile(r"^\s*Summary \[.*?\] .*?\b(\d+) passed\b"),
    re.compile(r"^\s*(\d+) passed \(\d"),
)
CHECK = re.compile(r"^    ok: ")


def count(text):
    total = 0
    for line in ANSI.sub("", text).splitlines():
        for pattern in COUNTS:
            if found := pattern.match(line):
                total += int(found[1])
        total += bool(CHECK.match(line))
    return total


def table():
    """Return {pass: its parts, as a string of letters}."""
    out = subprocess.run(["bash", str(E2E), "--list"], capture_output=True, text=True)
    if out.returncode != 0:
        sys.exit(f"{E2E.name} --list failed: {out.stderr.strip()}")
    return dict(line.split() for line in out.stdout.splitlines())


def parse_record(text):
    """Return [(pass, tests)], in order; a name can be there twice."""
    return [(name, int(tests)) for name, tests in (word.split("=") for word in text.split())]


def compare(where, expected, record):
    """What is wrong with one job's record, as a list of sentences."""
    wrong = []
    names = [name for name, _ in record]
    for name in expected:
        if name not in names:
            wrong.append(f"{where}: the pass {name} did not run, or did not pass")
    for name in sorted(set(names)):
        if name not in expected:
            wrong.append(f"{where}: ran {name}, which is not one of its passes")
        if names.count(name) > 1:
            wrong.append(f"{where}: ran {name} {names.count(name)} times")
    wrong += [f"{where}: the pass {name} ran no test" for name, tests in record if tests < 1]
    return wrong


def passes_of(part, passes):
    return [name for name, parts in passes.items() if part == "all" or part in parts]


def union(needs, passes):
    """Return (what is wrong, {pass: tests} over every part)."""
    wrong, total, ran = [], {}, []
    parts = sorted(set("".join(passes.values())))
    if set(needs) != {f"e2e-{part}" for part in parts}:
        wrong.append(f"the last job needs {sorted(needs)}, and the parts are {parts}")
    for job, need in sorted(needs.items()):
        if need.get("result") != "success":
            newer = ". A newer run of this workflow on the same commit counts instead, if there is one"
            why = newer if need.get("result") == "cancelled" else ""
            wrong.append(f"{job} ended with `{need.get('result')}`, not `success`{why}")
            continue
        part = job.removeprefix("e2e-")
        record = parse_record((need.get("outputs") or {}).get("passes") or "")
        wrong += compare(job, passes_of(part, passes), record)
        ran += [name for name, _ in record]
        for name, tests in record:
            total[name] = total.get(name, 0) + tests
    # The parts add up: a whole run has each of these once.
    for name in passes:
        times = ran.count(name)
        want = len(parts) if name.startswith(GATE) else 1
        if times != want:
            wrong.append(f"the parts together ran {name} {times} time(s), not {want}")
    return wrong, total


def report(wrong, lines):
    text = "\n".join(lines)
    print(text)
    if path := os.environ.get("GITHUB_STEP_SUMMARY"):
        with open(path, "a") as f:
            f.write(text + "\n" + "".join(f"- {w}\n" for w in wrong))
    for w in wrong:
        print(f"::error::{w}")
    return 1 if wrong else 0


def main(argv):
    match argv[1:]:
        case ["count", log]:
            print(count(Path(log).read_text(errors="replace")))
            return 0
        case ["part", part, record]:
            text = Path(record).read_text()
            wrong = compare(f"part {part}", passes_of(part, table()), parse_record(text))
            for w in wrong:
                print(f"::error::{w}", file=sys.stderr)
            print(" ".join(text.split()))
            return 1 if wrong else 0
        case ["union"]:
            wrong, total = union(json.loads(os.environ["NEEDS"]), table())
            lines = ["| pass | tests |", "|---|---|"]
            lines += [f"| {name} | {tests} |" for name, tests in total.items()]
            lines += [f"| all | {sum(total.values())} |", ""]
            return report(wrong, lines)
    print(__doc__, file=sys.stderr)
    return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv))
