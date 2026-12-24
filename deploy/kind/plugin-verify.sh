#!/usr/bin/env bash
# The Argo CD plugin pass of `just test e2e` (deploy/kind/e2e.sh runs it): the
# Argo CD Plugin on a REAL cluster (ADR-0072), on the kind release in its e2e
# mode, which e2e.sh brought up with plugins on and the dev tag knob:
#
#   the published plugin image, pinned by digest in
#   deploy/kind/plugins/argocd.env (scripts/pin_plugin_argocd.sh) → a fake
#   Argo CD (deploy/kind/plugins/fake-argocd.py) as a Pod and Service in the
#   release namespace (the broker, in the server Pod, reads it at its Service
#   address) → install the plugin through
#   the API as an org admin installs any plugin: read its manifest from
#   `<org>/scarab-libs` on the in-cluster Forgejo (forgejo.sh seeds it from
#   deploy/kind/plugins/argocd-manifest.json, the pinned commit's copy)
#   through the org's connection (libs.sh), then install with that manifest's
#   hash and the image by digest → bind its connection → wait for the
#   isolation probe and the Pod →
#   wait until the Pod has read Argo CD through the broker's read proxy (its
#   standby check) → two Runs wait on its gate through two connections, one
#   passes and one fails with the rollout (plugins/gate-check.py) → a Pod that is no plugin workload cannot reach the broker
#   port → kill switch: the broker answers 403 and the workload is scaled to
#   zero.
#
# What it proves that the plugin's own tests and core's broker tests cannot: the image runs under the
# restricted profile on a read-only root, the projected token verifies through
# TokenReview, the NetworkPolicy lets the Pod reach the broker (and the probe
# proves it reaches nothing else), and the kill switch stops a live Pod.
#
# ADR-0074 removed the Deployment record, so this no longer drives report
# ingest, an Environment's Deployments or a DeploymentGate.
#
# Idempotent: every run installs a NEW installation (names are never reused in
# an org). It runs as its own process, so its EXIT trap (below) deletes the
# fake Argo CD and stops the port-forwards however the pass ends, and e2e.sh's
# trap is not replaced.
#
# Every cluster command goes through kc (deploy/kind/lib.sh): the stack's own
# kubeconfig, checked against the kind cluster before each call.

set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=deploy/kind/lib.sh
. "$here/lib.sh"
# shellcheck source=deploy/kind/test-env.sh
. "$here/test-env.sh"

org="${PLUGIN_VERIFY_ORG:-acme}"
# The plugin image, by digest, from one commit of
# github.com/scarab-ci/plugin-argocd.
# shellcheck source=deploy/kind/plugins/argocd.env
. "$here/plugins/argocd.env"
image="$PLUGIN_ARGOCD_IMAGE"
# The fake Argo CD: plugins/fake-argocd.py in a stock python image.
fake_image="python:3.13-alpine@sha256:9ef1a599f863231c3d91e941389bfdc4a2d6070557243d54df1a4e57015b960e"
state="$here/.state"
# The manifest's copy on the in-cluster Forgejo, at the commit forgejo.sh
# seeded (an org reads its own repositories through its own connection).
libs_commit="$(cat "$state/libs/$org.commit" 2>/dev/null || true)"
forgejo_host="scarab-forgejo.$ns.svc.cluster.local"
manifest_source="$forgejo_host/$org/scarab-libs//argocd/manifest.json@$libs_commit"

need kubectl; need curl; need python3

step() { echo "==> $*"; }
fail() { echo "FAIL: $*" >&2; exit 1; }

# JSON helpers: `jq`-free, python3 is already a dev-stack requirement.
json() { python3 -I -c "import json,sys; d=json.load(sys.stdin); print(eval(sys.argv[1], {'d': d}))" "$1"; }

# The release e2e.sh brought up, plugins on.
[ "$(cat "$state/mode" 2>/dev/null || true)" = e2e ] \
  || fail "the release is not in e2e mode; run this through \`just test e2e\`"

# --- 1. the release ------------------------------------------------------------
scarab_addr
api="$base"
plugins_ns=scarab-plugins
echo "    plugin-argocd at $PLUGIN_ARGOCD_COMMIT: $image"

# --- 2. the fake Argo CD in the cluster -------------------------------------
# plugins/fake-argocd.py, from a ConfigMap, as a Pod and a Service in the
# release namespace. The broker, in the server Pod, reads it at the
# Service's address; this script reads its record of requests (`/_fake/…`)
# through a port-forward. Its startup probe reads /_fake/healthz, so Ready
# means the server answers, not only that the container started; nothing
# probes it after that, so a slow answer later cannot take it out of the
# Service.
fake_name=fake-argocd
# Set before the fake starts, so no exit path leaves it running. The cluster
# calls run in subshells, because kc exits when the cluster is gone and that
# must not skip the rest.
cleanup() {
  local code=$?
  stop_forwards
  ( kc -n "$ns" delete pod,service,configmap "$fake_name" --ignore-not-found --wait=false >/dev/null 2>&1 ) || true
  if [ "$code" -ne 0 ]; then
    echo "---- tail of the server log ----" >&2
    ( kc logs -n "$ns" deploy/"$release" --tail=60 >&2 ) || true
    if [ -n "${id:-}" ]; then
      echo "---- plugin Pod (installation $id) ----" >&2
      ( kc -n "$plugins_ns" get pods -l "scarab.io/plugin-installation=$id" -o wide >&2 ) || true
      ( kc -n "$plugins_ns" logs -l "scarab.io/plugin-installation=$id" --all-containers --tail=60 >&2 ) || true
    fi
  fi
  exit "$code"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
# A run that failed left its plugin enabled. Its Pod reads the fake every
# minute with that run's token, which this run would count as a request without
# the credential.
for old in $(curl -sf "$api/v1/orgs/$org/plugins" | python3 -I -c '
import json, re, sys
d = json.load(sys.stdin)
rows = d if isinstance(d, list) else next(v for v in d.values() if isinstance(v, list))
print("\n".join(r["name"] for r in rows if r["state"] == "enabled" and re.fullmatch(r"argo-\d+", r["name"])))
'); do
  step "stopping $old, which an earlier failed run left enabled"
  curl -sf -X POST "$api/v1/orgs/$org/plugins/$old/kill" -H 'content-type: application/json' -d '{}' >/dev/null \
    || fail "could not stop $old"
done
argo_token="verify-$(date +%s)-$RANDOM"
argo_second_token="second-$argo_token"
step "starting the fake Argo CD"
kc -n "$ns" delete pod,service,configmap "$fake_name" --ignore-not-found --wait=true >/dev/null
kc -n "$ns" create configmap "$fake_name" --from-file=fake-argocd.py="$here/plugins/fake-argocd.py" >/dev/null
kc -n "$ns" run "$fake_name" --restart=Never --image="$fake_image" \
  --labels="app=$fake_name" --port=18080 --overrides='{
    "spec": {
      "securityContext": {"runAsNonRoot": true, "runAsUser": 65532, "seccompProfile": {"type": "RuntimeDefault"}},
      "containers": [{
        "name": "'"$fake_name"'", "image": "'"$fake_image"'",
        "command": ["python3", "-I", "/fake/fake-argocd.py", "--port", "18080"],
        "env": [
          {"name": "FAKE_ARGOCD_TOKEN", "value": "'"$argo_token"'"},
          {"name": "FAKE_ARGOCD_SECOND_TOKEN", "value": "'"$argo_second_token"'"},
          {"name": "PYTHONDONTWRITEBYTECODE", "value": "1"}
        ],
        "ports": [{"containerPort": 18080}],
        "startupProbe": {"httpGet": {"path": "/_fake/healthz", "port": 18080}, "periodSeconds": 1, "failureThreshold": 120},
        "volumeMounts": [{"name": "script", "mountPath": "/fake", "readOnly": true}],
        "securityContext": {"allowPrivilegeEscalation": false, "readOnlyRootFilesystem": true, "capabilities": {"drop": ["ALL"]}}
      }],
      "volumes": [{"name": "script", "configMap": {"name": "'"$fake_name"'"}}]
    }}' >/dev/null
kc -n "$ns" expose pod "$fake_name" --port=18080 --target-port=18080 >/dev/null
kc -n "$ns" wait --for=condition=Ready "pod/$fake_name" --timeout=180s >/dev/null \
  || { ( kc -n "$ns" describe pod "$fake_name" | tail -20 >&2 ) || true; fail "the fake Argo CD Pod did not become Ready"; }
# The startup probe above makes Ready mean the server answers; the forward
# still gets a minute, the time the cluster tests give a new Pod on kind.
forward_http "$fake_name" 18080 /_fake/healthz 60
fake="http://127.0.0.1:$fwd_port"
fake_for_server="http://$fake_name.$ns.svc.cluster.local:18080"
# The broker's port, for the whoami checks from the host.
forward "$release-broker" 8090
broker="http://127.0.0.1:$fwd_port"

# --- 3. install and bind -------------------------------------------------------
name="argo-$(date +%s)"
[ -n "$libs_commit" ] || fail "forgejo.sh seeded no $org/scarab-libs; run this through \`just test e2e\`"
# The e2e cases before this pass reclaim every connection to the in-cluster
# Forgejo, so the org's connection is made here.
manifest_conn="$(bash "$here/libs.sh" connection "$org")" || fail "making $org's Forgejo connection"
step "reading the plugin manifest from $manifest_source"
fetched="$(curl -sf -X POST "$api/v1/orgs/$org/plugin-fetch" -H 'content-type: application/json' \
  -d '{"source":"'"$manifest_source"'","connection":"'"$manifest_conn"'"}')" || fail "fetching the manifest refused"
sha="$(echo "$fetched" | json 'd["manifest_sha256"]')"
[ "$(echo "$fetched" | json 'd["manifest"]["plugin"]')" = argocd ] || fail "the manifest is not argocd's"
step "installing the plugin as $org/$name (manifest $sha)"
installed="$(curl -sf -X POST "$api/v1/orgs/$org/plugins" -H 'content-type: application/json' \
  -d '{"name":"'"$name"'","image":"'"$image"'","source":"'"$manifest_source"'","connection":"'"$manifest_conn"'","manifest_sha256":"'"$sha"'"}')" \
  || fail "install refused"
id="$(echo "$installed" | json 'd["id"]')"
echo "    installation id $id (ServiceAccount plugin-$id)"
curl -sf -X PUT "$api/v1/orgs/$org/plugins/$name/connections/argocd" -H 'content-type: application/json' \
  -d '{"base_url":"'"$fake_for_server"'","credential":"'"$argo_token"'"}' >/dev/null || fail "binding the connection"
# A second connection in the same slot, with a token of its own (ADR 0097).
curl -sf -X PUT "$api/v1/orgs/$org/plugins/$name/slots/argocd/connections/second" -H 'content-type: application/json' \
  -d '{"base_url":"'"$fake_for_server"'","credential":"'"$argo_second_token"'"}' >/dev/null || fail "binding the second connection"

step "waiting for the isolation probe and the plugin Pod"
for i in $(seq 1 150); do
  st="$(curl -sf "$api/v1/orgs/$org/plugins/$name")"
  status="$(echo "$st" | json 'd["runtime_status"]')"
  probed="$(echo "$st" | json 'd["probe_passed_at"] is not None')"
  if [ "$status" = running ] && [ "$probed" = True ]; then break; fi
  case "$status" in probe_failed|error)
    fail "runtime_status=$status: $(echo "$st" | json 'd["runtime_message"]')" ;;
  esac
  [ "$i" = 150 ] && fail "never running with a passed probe (runtime_status=$status, probe passed: $probed)"
  sleep 2
done
echo "    probe passed; runtime_status=running"

# --- 4. the Pod reads Argo CD through the broker --------------------------------
# The plugin's standby check reads `GET /api/version` through the read proxy at
# start and then every minute; the fake records every request it serves.
step "waiting for the Pod's read of Argo CD through the broker (up to 3 min)"
for i in $(seq 1 180); do
  seen="$(curl -sf "$fake/_fake/requests" | json 'any(r["path_and_query"].startswith("/api/version") for r in d)' || echo False)"
  [ "$seen" = True ] && break
  [ "$i" = 180 ] && fail "the plugin Pod never read /api/version through the broker"
  sleep 1
done
echo "    ok: the Pod read Argo CD through the broker's read proxy"

step "every Argo request came through the broker with the bound credential"
curl -sf "$fake/_fake/requests" | python3 -I -c '
import json, sys
seen = json.load(sys.stdin)
bad = [r for r in seen if not r["authorized"]]
assert seen, "no request reached the fake Argo CD"
assert not bad, bad
print("    ok: %d requests, all authorized" % len(seen))
' || fail "a request reached Argo without the credential"

# --- 4a. the gate -------------------------------------------------------------
# Two Runs wait on `wait-live`, each through its own connection, while the fake
# moves their applications through a rollout (plugins/gate-check.py).
step "a gate waits for the rollout, passes when it is live and fails when it is given up"
forward scarab-forgejo 3000
GATE_API="$api" GATE_ORG="$org" GATE_PLUGIN="$name" GATE_CONNECTION="$manifest_conn" \
GATE_FAKE="$fake" GATE_FORGEJO="http://127.0.0.1:$fwd_port" \
GATE_FORGEJO_TOKEN="$(env_get "$state/forgejo.env" SCARAB_TEST_FORGEJO_TOKEN)" \
  python3 -I "$here/plugins/gate-check.py" || fail "the wait-live gate"

# --- 4b. the broker port refuses a Pod that is no plugin workload ------------
# The chart's broker-ingress NetworkPolicy (git-bug da0af59): only plugin
# workloads in the plugin namespace reach the broker port; the API port stays
# open to everyone. A throwaway Pod in the release namespace dials both on the
# server Service's ClusterIPs (by IP, so no DNS policy is in the way): the API
# must answer (the network works), the broker must not.
step "the broker port refuses a Pod that is no plugin workload"
reach_image="$(kc -n "$plugins_ns" get deploy -l "scarab.io/plugin-installation=$id" -o jsonpath='{.items[0].spec.template.spec.initContainers[0].image}')"
api_ip="$(kc -n "$ns" get svc "$release" -o jsonpath='{.spec.clusterIP}')"
api_port="$(kc -n "$ns" get svc "$release" -o jsonpath='{.spec.ports[0].port}')"
broker_ip="$(kc -n "$ns" get svc "$release-broker" -o jsonpath='{.spec.clusterIP}')"
reach() {
  local pod="broker-reach-$RANDOM" url="$1" verdict
  kc -n "$ns" run "$pod" --restart=Never --image="$reach_image" --overrides='{
    "spec": {
      "securityContext": {"runAsNonRoot": true, "runAsUser": 65534, "seccompProfile": {"type": "RuntimeDefault"}},
      "containers": [{
        "name": "'"$pod"'", "image": "'"$reach_image"'",
        "command": ["sh", "-c", "if wget -q -T 5 -O- '"$url"' >/dev/null 2>&1; then echo reached; else echo unreached; fi"],
        "securityContext": {"allowPrivilegeEscalation": false, "capabilities": {"drop": ["ALL"]}}
      }]
    }}' >/dev/null
  kc -n "$ns" wait --for=jsonpath='{.status.phase}'=Succeeded "pod/$pod" --timeout=90s >/dev/null \
    || { kc -n "$ns" delete pod "$pod" --wait=false >/dev/null 2>&1; fail "the reach Pod for $url did not finish"; }
  verdict="$(kc -n "$ns" logs "$pod" | tail -1)"
  kc -n "$ns" delete pod "$pod" --wait=false >/dev/null 2>&1 || true
  echo "$verdict"
}
[ "$(reach "http://$api_ip:$api_port/healthz")" = reached ] \
  || fail "a Pod in $ns could not reach the API port: the check proves nothing"
[ "$(reach "http://$broker_ip:8090/_scarab/plugin/v1/healthz")" = unreached ] \
  || fail "a Pod in $ns that is no plugin workload reached the broker port"
echo "    ok: the API port answers it, the broker port does not"

# --- 5. kill switch ------------------------------------------------------------
step "kill switch"
pod="$(kc -n "$plugins_ns" get pods -l "scarab.io/plugin-installation=$id" \
  --field-selector=status.phase=Running -o jsonpath='{.items[0].metadata.name}')"
uid="$(kc -n "$plugins_ns" get pod "$pod" -o jsonpath='{.metadata.uid}')"
# A token bound to the live Pod, like its projected one: TokenReview accepts it.
token="$(kc -n "$plugins_ns" create token "plugin-$id" --audience scarab-broker \
  --bound-object-kind Pod --bound-object-name "$pod" --bound-object-uid "$uid" --duration 10m)"
code="$(curl -s -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $token" "$broker/_scarab/plugin/v1/whoami")"
[ "$code" = 200 ] || fail "whoami before the kill answered $code, expected 200"
curl -sf -X POST "$api/v1/orgs/$org/plugins/$name/kill" -H 'content-type: application/json' -d '{}' >/dev/null \
  || fail "the kill call failed"
# The token's verdict is still cached (≤30 s), so this is the kill switch's own
# per-request check answering — not a token that died with its Pod.
code="$(curl -s -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $token" "$broker/_scarab/plugin/v1/whoami")"
[ "$code" = 403 ] || fail "whoami after the kill answered $code, expected 403"
echo "    ok: the broker refuses the killed installation (403)"
for i in $(seq 1 60); do
  replicas="$(kc -n "$plugins_ns" get deployment -l "scarab.io/plugin-installation=$id" -o jsonpath='{.items[0].spec.replicas}' 2>/dev/null || echo gone)"
  [ "$replicas" = 0 ] && break
  [ "$i" = 60 ] && fail "plugin $id Deployment still has replicas=$replicas a minute after the kill"
  sleep 2
done
echo "    ok: plugin $id scaled to 0"

echo "==> plugin-argocd PASSED ($org/$name, installation $id; the killed installation stays recorded)"
