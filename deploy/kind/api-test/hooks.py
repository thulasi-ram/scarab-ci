"""Scarab's own check for Schemathesis (SCHEMATHESIS_HOOKS, api-test.sh): who
may get a 2xx. It also writes down which operations gave one, for
`run.py answered`.

A known failure of this check is matched by the file and line of its `raise`
(known-failures.json), so moving one makes it new.
"""

import os

import schemathesis

import run

STAGE = os.environ["API_STAGE"]
PLAN = run.plan()
OTHER_ORG = run.seed()["other_org"]
# The names and texts of what the seed put into the other org hold this, and
# no request does.
OTHER_ORGS = run.seed()["other_mark"]
seen = set()


@schemathesis.check
def access_rules(ctx, response, case):
    with_login = STAGE not in run.WITHOUT_LOGIN
    if with_login and OTHER_ORGS in response.text.lower().replace("_", "-"):
        raise AssertionError("the answer has something of an org the caller has no role in")
    if not 200 <= response.status_code < 300:
        return
    op = case.operation.definition.raw["operationId"]
    if op not in seen:
        seen.add(op)
        with open(run.WORK / f"answered-{STAGE}", "a") as file:
            file.write(op + "\n")
    marks = PLAN[op][1]
    if not with_login or case.method.upper() in run.READS or "own" in marks or "public" in marks:
        return
    if STAGE == "reader":
        raise AssertionError("2xx to a Reader on an operation that changes something")
    # A read of the other org can be a list with nothing in it.
    body = case.body if isinstance(case.body, dict) else {}
    if OTHER_ORG in (str((case.path_parameters or {}).get("org")), str(body.get("org"))):
        raise AssertionError("a change in an org the caller has no role in")
