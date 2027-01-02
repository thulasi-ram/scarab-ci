"""What `just test api` runs in its Pod beside Schemathesis (api-test.sh).

  run.py signed-in      exit 2 unless the tokens of the callers work
  run.py config STAGE   print the Schemathesis configuration of a stage
  run.py sweep          call every operation that needs a credential without a
                        good one, and every one a Reader is refused as the
                        Reader; exit 1 when one answers something else
  run.py verdict STAGE  read the report of a stage: exit 0, or 1 for a new
                        failure, or 2 when the stage did not test all it should
  run.py answered       exit 1 when an operation marked `must` did not answer
                        2xx in a stage where it has to

It reads, beside itself, operations.txt (which has the classes and the marks)
and seed.json (what crates/scarab-e2e/tests/api_seed.rs made), the document
at /work/openapi.json, and the tokens in /tokens. Python's own library only.
"""

import base64
import http.client
import json
import os
import pathlib
import re
import sys
import urllib.parse

KIT = pathlib.Path(__file__).resolve().parent
WORK = pathlib.Path("/work")
TOKENS = pathlib.Path("/tokens")
METHODS = ("get", "put", "post", "delete", "patch", "options", "head")
READS = ("GET", "HEAD", "OPTIONS")


def plan():
    """operationId -> (class, marks), from operations.txt."""
    found = {}
    for line in (KIT / "operations.txt").read_text().splitlines():
        words = line.split("#")[0].split()
        if words:
            kind, *marks = words[1].split(",")
            found[words[0]] = (kind, set(marks))
    return found


def seed():
    return json.loads((KIT / "seed.json").read_text())


def values(path):
    """The parameters of `path` the seed has something for: name in
    Schemathesis's spelling -> the values, the best first."""
    s = seed()
    # The other org second, so that a request can ask for what the caller has no
    # role in (hooks.py wants that refused).
    found = {
        "path.org": [s["org"], s["other_org"]],
        "query.org": [s["org"], s["other_org"]],
        "path.repo": [s["repo"]],
        "path.project": [s["repo"]],
        "path.env": [s["environment"]],
        "path.step": [s["step"]],
        "path.principal": [s["person"]],
        "query.q": [s["person"][:3]],
        "query.since": [0],
    }
    for start, names in {
        "/v1/runs/{id}/gates/{step}/reject": {
            "path.id": "reject_run", "path.step": "gate", "body.attempt": "reject_attempt",
        },
        "/v1/runs/{id}/gates/": {
            "path.id": "gate_run", "path.step": "gate", "body.attempt": "gate_attempt",
        },
        "/v1/runs/{id}/artifacts/": {"path.id": "run", "path.name": "artifact"},
        "/v1/runs/{id}/steps/{step}/workspace/file": {"path.id": "run", "query.path": "file"},
        "/v1/runs/": {"path.id": "run"},
        "/v1/connections/": {"path.id": "connection"},
        "/v1/principals/": {"path.id": "person"},
        "/v1/orgs/{org}/members/": {"path.id": "person"},
        "/v1/orgs/{org}/groups/": {"path.id": "group"},
        "/v1/orgs/{org}/policies/": {"path.id": "policy"},
        "/v1/orgs/{org}/library-installations/": {"path.id": "library"},
        "/v1/orgs/{org}/library-yanks": {"path.hash": "library_hash", "body.content_hash": "library_hash"},
        "/v1/orgs/{org}/projects/{project}/policies/": {"path.id": "project_policy"},
        "/v1/orgs/{org}/cloud-identities/": {"path.id": "cloud_identity"},
        "/v1/orgs/{org}/environments/{env}/maintainers": {"body.person": "person"},
        "/v1/repos/{org}/{repo}/secrets/matrix/silenced": {"body.key": "secret", "query.key": "secret"},
        "/v1/repos/{org}/{repo}/pipelines/{name}/": {"path.name": "pipeline"},
        "/v1/repos/{org}/{repo}/environments/": {"path.name": "environment"},
        "/v1/orgs/{org}/groups": {"body.name": "new_group"},
        "/v1/repos/{org}/{repo}/dispatch": {"body.ref": "ref", "body.pipeline": "pipeline"},
        "/v1/secrets": {"body.org": "org", "body.name": "secret", "query.name": "secret"},
    }.items():
        if path.startswith(start):
            found.update({name: [s[key]] for name, key in names.items()})
            break
    return found


def document():
    return json.loads((WORK / "openapi.json").read_text())


def operations(doc):
    """(operationId, METHOD, path, the operation) for each of the document."""
    for path, item in doc["paths"].items():
        for method in METHODS:
            if method in item:
                yield item[method]["operationId"], method.upper(), path, item[method]


def in_path(path):
    return [f"path.{name}" for name in re.findall(r"{(\w+)}", path)]


# --- config ------------------------------------------------------------------

# A stage is a caller, or one of the two runs with no login, where everybody is
# an Owner and no passkey is asked for.
CALLERS = ("reader", "admin")
WITHOUT_LOGIN = ("deep", "last")
STAGES = ("none", *CALLERS, *WITHOUT_LOGIN)
CHECKS = [
    "not_a_server_error",
    "status_code_conformance",
    "content_type_conformance",
    "response_schema_conformance",
    "access_rules",
]
# A stage that ends with one of these did not test what it should.
NOT_TESTED = ("unused_openapi_auth", "unmatched_filter", "dictionary_mismatch")


def in_stage(stage, kind, marks):
    """Whether `stage` sends requests to an operation. `none` has the public
    ones: the sweep calls the others with no credential."""
    if stage == "last":
        return kind == "last"
    if stage == "none":
        return kind == "all" and "public" in marks
    return kind == "all" and (stage == "deep" or "public" not in marks)


def has_to_answer(stage, method, kind, marks):
    """Whether an operation has to answer 2xx in `stage`. A GET has to as each
    caller who may read it. `deep` changes the data, so only the others, and
    what no token may read, have to there."""
    if "must" not in marks or not in_stage(stage, kind, marks):
        return False
    if method not in READS or "owner" in marks:
        return stage in WITHOUT_LOGIN
    if stage == "reader":
        return "admin" not in marks
    return stage in ("none", "admin")


def config(stage):
    doc, known = document(), plan()
    q = json.dumps  # a JSON string or list of strings is TOML too
    out = [
        "max-redirects = 0",
        "request-timeout = 10",
        "workers = 1",
        "continue-on-failure = true",
        "cache.enabled = false",
        f"warnings = {{ fail-on = {q(list(NOT_TESTED))} }}",
        "[auth]",
        "auto-signup = false",
    ]
    if stage in CALLERS:
        out += ["[auth.openapi.apiToken]", 'bearer = "${API_TOKEN}"']
    out += ["[phases.coverage]", "unexpected-methods = []", "[checks]", "enabled = false"]
    checks = CHECKS + (["ignored_auth"] if stage in CALLERS else [])
    for check in checks:
        out += [f"[checks.{check}]", "enabled = true"]
        if check == "not_a_server_error":
            # Some operations document these. One that does not fails
            # status_code_conformance.
            out.append('expected-statuses = ["2xx", "3xx", "4xx", "501", "502", "503", "504"]')
    bound = {}
    for op_id, _, path, op in operations(doc):
        table = ["[[operations]]", f"include-operation-id = {q(op_id)}"]
        if not in_stage(stage, *known[op_id]):
            out += [*table, "enabled = false"]
            continue
        settings = []
        here = {f"{p['in']}.{p['name']}" for p in op.get("parameters", [])}
        for name, known_values in values(path).items():
            if name in here or (name.startswith("body.") and "requestBody" in op):
                key = bound.setdefault(json.dumps(known_values), f"d{len(bound)}")
                settings.append(f'parameters.{q(name)} = {{ dictionary = "{key}" }}')
        # Schemathesis refuses a table that sets nothing.
        out += [*table, *settings] if settings else []
    for known_values, key in bound.items():
        out += [f"[dictionaries.{key}]", f"values = {known_values}"]
    return "\n".join(out) + "\n"


# --- the sweep ------------------------------------------------------------------


def sample(doc, schema, depth=0):
    """The smallest JSON value that fits `schema`, near enough: a body the
    handler can read, so that it gets as far as the credential."""
    while "$ref" in schema:
        node = doc
        for part in schema["$ref"][2:].split("/"):
            node = node[part]
        schema = node
    if "enum" in schema:
        return schema["enum"][0]
    for union in ("oneOf", "anyOf"):
        if union in schema:
            best = next((s for s in schema[union] if s.get("type") != "null"), {})
            return sample(doc, best, depth + 1)
    if "allOf" in schema:
        merged = {}
        for part in schema["allOf"]:
            merged.update(sample(doc, part, depth + 1) or {})
        return merged
    kind = schema.get("type", "object")
    kind = kind if isinstance(kind, str) else next((k for k in kind if k != "null"), "null")
    if kind == "object":
        if depth > 8:
            return {}
        props = schema.get("properties", {})
        return {k: sample(doc, props.get(k, {}), depth + 1) for k in schema.get("required", [])}
    return {"string": "x", "integer": schema.get("minimum", 1), "number": 1, "boolean": False,
            "array": [], "null": None}[kind]


def request_of(doc, method, path, op):
    """(target, headers, body) of one well-formed request."""
    have = values(path)
    numbers = {
        f"path.{p['name']}" for p in op.get("parameters", [])
        if p["in"] == "path" and p["schema"].get("type") == "integer"
    }
    for name in in_path(path):
        value = str(have.get(name, [1 if name in numbers else "x1"])[0])
        path = path.replace("{" + name[5:] + "}", urllib.parse.quote(value, safe=""))
    query = {
        p["name"]: have.get(f"query.{p['name']}", [sample(doc, p["schema"])])[0]
        for p in op.get("parameters", [])
        if p["in"] == "query" and p.get("required")
    }
    headers, body = {}, None
    content = op.get("requestBody", {}).get("content", {})
    if "application/json" in content:
        fields = sample(doc, content["application/json"]["schema"])
        if "org" in fields:  # the Reader's own org, where being a Reader is why not
            fields["org"] = have["path.org"][0]
        body = json.dumps(fields)
        headers["content-type"] = "application/json"
    elif content:
        body = "x"
        headers["content-type"] = next(iter(content))
    elif method not in READS:
        # Some handlers read a body the document does not name.
        body = "{}"
        headers["content-type"] = "application/json"
    if op["operationId"] in ("attach_step", "debug_pod_step"):
        headers.update({
            "connection": "Upgrade", "upgrade": "websocket", "sec-websocket-version": "13",
            "sec-websocket-key": base64.b64encode(os.urandom(16)).decode(), "sec-websocket-protocol": "scarab.v1",
        })
    return path + ("?" + urllib.parse.urlencode(query) if query else ""), headers, body


def status(host, method, target, headers, body):
    conn = http.client.HTTPConnection(host, timeout=10)
    try:
        conn.request(method, target, body=body, headers=headers)
        return conn.getresponse().status
    except OSError as e:
        return f"no answer ({type(e).__name__})"
    finally:
        conn.close()


def signed_in():
    """A run with a token that is dead gets 401 to everything, and passes."""
    for who in CALLERS:
        token = (TOKENS / who).read_text()
        got = status(os.environ["API_HOST"], "GET", "/v1/me", {"authorization": f"Bearer {token}"}, None)
        if got != 200:
            print(f"error: the token of the {who} gets {got} from /v1/me: nothing was tested as them")
            return 2
    return 0


def sweep():
    host = os.environ["API_HOST"]
    doc, known = document(), plan()
    bad = {
        "no credential": None,
        "a made-up token": "scarab_pat_" + "0" * 32,
        "an expired token": (TOKENS / "expired").read_text(),
        "a revoked token": (TOKENS / "revoked").read_text(),
    }
    reader = (TOKENS / "reader").read_text()
    wrong, silent, calls = [], [], 0

    def call(what, want, token=None):
        nonlocal calls
        calls += 1
        signed = headers if token is None else {**headers, "authorization": f"Bearer {token}"}
        got = status(host, method, target, signed, body)
        if not isinstance(got, int):
            silent.append(f"{method} {path} ({op_id}), {what}: {got}")
        elif got not in want:
            wanted = " or ".join(map(str, sorted(want))) if len(want) < 9 else "a 4xx"
            wrong.append(f"{method} {path} ({op_id}), {what}: {got}, not {wanted}")

    for op_id, method, path, op in operations(doc):
        _, marks = known[op_id]
        target, headers, body = request_of(doc, method, path, op)
        if path.startswith("/webhooks/"):
            call("unsigned", range(400, 500))
        if "public" in marks:
            continue
        here = {int(mark) for mark in marks if mark.isdigit()}
        for what, token in bad.items():
            call(what, {401, *here}, token)
        # 401: a Step, a plugin or another system signs in there, not a person.
        if marks & {"admin", "owner"} or (method not in READS and "own" not in marks):
            call("as a Reader", {401, 403, *here}, reader)
    for line in wrong + silent:
        print(line)
    print(f"sweep: {calls} requests, {len(wrong)} wrong answers, {len(silent)} with no answer")
    return 2 if silent else 1 if wrong else 0


# --- after Schemathesis ------------------------------------------------------------


def verdict(stage):
    """Schemathesis exits 1 for a failure and for a warning that says it tested
    less than it should, and 130 when its time was up. Its report says which."""
    file = WORK / "report" / f"{stage}.json"
    if not file.exists():
        print(f"{stage}: no report: it was not tested")
        return 2
    report = json.loads(file.read_text())
    warnings = [name for name in NOT_TESTED if report["warnings"].get(name)]
    why = [f"{error['count']} x {error['title']}" for error in report["errors"]] + warnings
    if not report["complete"] or report["stop_reason"] != "completed":
        why.append("stopped before its end")
    if report["exit_code"] == 1 and not report["failures"]:
        why.append("it failed and names no failure")
    for line in why:
        print(f"{stage}: {line}")
    return 2 if why or report["exit_code"] not in (0, 1) else report["exit_code"]


def answered():
    doc, known, missing, ever = document(), plan(), 0, set()
    for stage in STAGES:
        file = WORK / f"answered-{stage}"
        got = set(file.read_text().split()) if file.exists() else set()
        ever |= got
        asked = [op for op, marks in known.items() if in_stage(stage, *marks)]
        print(f"{stage}: {len(got)} of {len(asked)} operations answered 2xx")
        for op, method, _, _ in operations(doc):
            if has_to_answer(stage, method, *known[op]) and op not in got:
                missing += 1
                print(f"  {op} has to, and did not: nothing past its refusals was tested")
    never = [op for op, (kind, _) in known.items() if kind != "sweep" and op not in ever]
    print(f"{len(never)} operations of Schemathesis answered 2xx in no stage: what they do was not tested")
    for op in never:
        print(f"  {op}")
    return 1 if missing else 0


if __name__ == "__main__":
    command = sys.argv[1]
    if command == "config":
        print(config(sys.argv[2]), end="")
    elif command == "verdict":
        sys.exit(verdict(sys.argv[2]))
    else:
        sys.exit({"signed-in": signed_in, "sweep": sweep, "answered": answered}[command]())
