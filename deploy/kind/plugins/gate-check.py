"""The gate part of the e2e Argo CD pass (plugin-verify.sh runs it): two Runs
wait on the plugin's `wait-live` gate while the fake Argo CD (fake-argocd.py)
moves their applications through a rollout.

  passes  names the connection `second`. Its application goes live.
  fails   names no connection, so it uses `default`. Its rollout is given up.

Each application can be read with the token of its own connection only, so a
gate that is read through the wrong one never gets its answer.

What it proves that the plugin's tests with a fake broker cannot: the Run's
chosen connection reaches Argo CD with its own credential, the gate stays shut
while Argo CD says "healthy" about the old image, and the answer resolves the
Step and decides the Steps after it.
"""

import base64
import json
import os
import sys
import time
import urllib.error
import urllib.parse
import urllib.request

API = os.environ["GATE_API"]
ORG = os.environ["GATE_ORG"]
PLUGIN = os.environ["GATE_PLUGIN"]
CONNECTION = os.environ["GATE_CONNECTION"]
FAKE = os.environ["GATE_FAKE"]
FORGEJO = os.environ["GATE_FORGEJO"] + "/api/v1"
FORGEJO_AUTH = {"authorization": "token " + os.environ["GATE_FORGEJO_TOKEN"]}
REPO = "verify-gate"
OLD, NEW = "registry.test/web:1", "registry.test/web:2"
REVISION = "8d3e4f5a6b7c8d9e0f1a2b3c4d5e6f7a8b9c0d1e"
GAVE_UP = 'Deployment "web" exceeded its progress deadline'
READERS = {"passes": "second", "fails": "first"}
CONNECTIONS = {"passes": ", connections: { argocd: second }", "fails": ""}
# The plugin looks at its open gates every 15 s.
PASS_LIMIT_S = 90


def call(method, url, body=None, headers=None, allow=()):
    request = urllib.request.Request(
        url,
        method=method,
        data=None if body is None else json.dumps(body).encode(),
        headers={"content-type": "application/json", **(headers or {})},
    )
    try:
        with urllib.request.urlopen(request, timeout=30) as response:
            text = response.read().decode()
    except urllib.error.HTTPError as e:
        if e.code in allow:
            return None
        sys.exit(f"{method} {url} answered {e.code}: {e.read().decode()[:500]}")
    return json.loads(text) if text[:1] in ("{", "[") else text


def pipeline(name):
    return f"""on: {{ manual: {{}} }}
steps:
  - id: live
    invoke: {{ plugin: {PLUGIN}/wait-live{CONNECTIONS[name]} }}
    with: {{ app: {name}, image: "{NEW}" }}
    gate: {{ expires_after: 300 }}
  - id: after
    needs: [live]
    image: busybox:latest
    security: {{ run_as_root: true }}
    env: [[REVISION, "${{{{ outputs.live.revision }}}}"]]
    command: [sh, -c, 'test "$REVISION" = {REVISION}']
"""


def push_pipelines():
    call("DELETE", f"{FORGEJO}/repos/{ORG}/{REPO}", headers=FORGEJO_AUTH, allow=(404,))
    call(
        "POST",
        f"{FORGEJO}/admin/users/{ORG}/repos",
        {"name": REPO, "auto_init": True, "default_branch": "main"},
        FORGEJO_AUTH,
    )
    for name in READERS:
        content = base64.b64encode(pipeline(name).encode()).decode()
        call(
            "POST",
            f"{FORGEJO}/repos/{ORG}/{REPO}/contents/.scarab/{name}.yaml",
            {"content": content, "message": name, "branch": "main"},
            FORGEJO_AUTH,
        )
    call(
        "POST",
        f"{API}/v1/connections/{CONNECTION}/repos",
        {"owner": ORG, "name": REPO, "register_webhook": False},
    )


def set_app(name, version, image, health, message=None):
    """What Argo CD says about an application: always synced, as during a
    rollout, with `image` in its manifests."""
    identity = {"group": "apps", "kind": "Deployment", "namespace": name, "name": "web"}
    state = {"status": health, **({"message": message} if message else {})}
    manifest = {
        "apiVersion": "apps/v1",
        "kind": "Deployment",
        "metadata": {"name": "web", "namespace": name},
        "spec": {"template": {"spec": {"containers": [{"name": "web", "image": image}]}}},
    }
    application = {
        "metadata": {"name": name, "namespace": "argocd", "resourceVersion": str(version)},
        "spec": {"project": "default", "syncPolicy": {"automated": {}}},
        "status": {
            "sync": {"status": "Synced", "revision": REVISION},
            "health": {"status": health},
            "operationState": {
                "phase": "Succeeded",
                "operation": {"sync": {"revision": REVISION}},
                "syncResult": {"revision": REVISION, "resources": []},
            },
            "resources": [{**identity, "version": "v1", "status": "Synced", "health": state}],
        },
    }
    managed = {"items": [{**identity, "targetState": json.dumps(manifest)}]}
    call(
        "PUT",
        f"{FAKE}/_fake/apps/{name}",
        {"reader": READERS[name], "application": application, "managed": managed},
    )


def reads(name):
    path = f"/api/v1/applications/{name}"
    seen = call("GET", f"{FAKE}/_fake/requests")
    return sum(1 for r in seen if r["path_and_query"].split("?")[0] == path)


def until(what, done):
    end = time.time() + PASS_LIMIT_S
    while not done():
        if time.time() > end:
            sys.exit(f"gave up after {PASS_LIMIT_S} s: {what}")
        time.sleep(1)


def read_again():
    """Two more reads of each application: the first may have begun before the
    last change, the second did not, and by then the first was judged."""
    before = {name: reads(name) for name in READERS}
    until(
        "the plugin reads both applications twice",
        lambda: all(reads(name) >= before[name] + 2 for name in READERS),
    )


def step(run, name):
    return next(s for s in run["steps"] if s["id"] == name)


def main():
    push_pipelines()
    policy = call(
        "POST",
        f"{API}/v1/orgs/{ORG}/policies",
        {
            "policy": {
                "name": PLUGIN,
                "checkpoint": "run.create",
                "mode": "enforce",
                "setting": {"plugins_allowed": {"installations": [PLUGIN]}},
            }
        },
    )
    try:
        check()
    finally:
        call(
            "DELETE",
            f"{API}/v1/orgs/{ORG}/policies/{policy['id']}?expected_version={policy['version']}",
        )


def check():
    for name in READERS:
        set_app(name, 1, OLD, "Healthy")
    runs = {
        name: call(
            "POST",
            f"{API}/v1/repos/{ORG}/{REPO}/dispatch",
            {"ref": "main", "pipeline": name, "params": {}},
        )["id"]
        for name in READERS
    }

    def run(name):
        return call("GET", f"{API}/v1/runs/{runs[name]}")

    def still_waiting(when):
        for name in READERS:
            got = run(name)
            if got["status"] != "suspended" or step(got, "live")["status"] != "pending":
                sys.exit(f"{when}: Run `{name}` is {got['status']}, not waiting: {json.dumps(step(got, 'live'))}")
        print(f"    ok: {when}, both gates wait")

    read_again()
    still_waiting("healthy with the old image")
    for name in READERS:
        set_app(name, 2, NEW, "Progressing", "Waiting for rollout to finish")
    read_again()
    still_waiting("in the rollout of the new image")

    set_app("passes", 3, NEW, "Healthy")
    set_app("fails", 3, NEW, "Degraded", GAVE_UP)
    ended = ("succeeded", "failed", "dead_lettered", "cancelled")
    until("both Runs end", lambda: all(run(name)["status"] in ended for name in READERS))

    want = {"passes": ("succeeded",) * 3, "fails": ("failed", "failed", "skipped")}
    for name in READERS:
        got = run(name)
        states = (got["status"], step(got, "live")["status"], step(got, "after")["status"])
        if states != want[name]:
            sys.exit(f"Run `{name}` ended {states}, expected {want[name]}")
    reason = step(run("fails"), "live")["gate_resolution"]["reason"]
    if GAVE_UP not in reason:
        sys.exit(f"the failed gate says {reason!r}, not Argo CD's reason")
    print("    ok: the live rollout passed its gate, the next Step got the revision")
    print(f"    ok: the other failed its gate ({reason}), the next Step was skipped")


main()
