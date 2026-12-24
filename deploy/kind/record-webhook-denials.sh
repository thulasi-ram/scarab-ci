#!/usr/bin/env bash
# Record the denials Kyverno, Gatekeeper and a ResourceQuota with a scope
# answer a Pod create with, for the executor's k8s_overlay classifier tests
# (git-bug 1d983fd): `just test record-webhook-denials`.
#
# record-denials.sh records the policies built into Kubernetes on the kind
# stack's cluster. Kyverno and Gatekeeper install CRDs, ClusterRoles and
# webhooks for the whole cluster, so this script uses a kind cluster of its
# own, `scarab-denials`, with its own kubeconfig
# (.state/denials.kubeconfig). lib.sh's kc and hc check before each call that
# the kubeconfig names that cluster's API port, so nothing here reaches
# `scarab-dev`.
#
# The script:
#   - creates the cluster `scarab-denials`, or reuses it;
#   - installs the Kyverno and Gatekeeper charts pinned below by version and
#     sha256, with their webhooks at `failurePolicy: Ignore`;
#   - for each case, in a namespace of its own, sends the create and the
#     dry-run create (`?dryRun=All`) of a Pod and writes each answer's Status
#     body to crates/scarab-executor-k8s/tests/fixtures/denials/<case>.json
#     and <case>.dry_run.json:
#       kyverno            a ValidatingPolicy (policies.kyverno.io; Kyverno
#                          1.20 no longer enforces a ClusterPolicy) that wants
#                          1 CPU per container; its message has the words
#                          "exceeded quota", which are not the ResourceQuota
#                          plugin's
#       gatekeeper         a constraint with the same rule and message
#       quota_scoped       a ResourceQuota of limits.cpu 1 with the scope
#                          NotTerminating
#       quota_scoped_unset the same quota, for a Pod that sets no memory
#                          limit, which the quota counts too
#     Each case first checks that a Pod its policy does not cover passes a
#     dry run in the same namespace;
#   - writes the versions and the date to recorded_from_webhooks.json.
#
# It deletes nothing. What stays is the cluster `scarab-denials`; the last
# lines printed are the command that deletes it. Needs network access: the two
# charts and their images. Review the diff before committing it.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=deploy/kind/lib.sh
. "$here/lib.sh"
# shellcheck source=deploy/kind/test-env.sh
. "$here/test-env.sh"   # free_port
state="$here/.state"

need curl; need docker; need helm; need kind; need kubectl; need python3; need shasum

# lib.sh's names, which kc and hc read, for the cluster of this script.
# shellcheck disable=SC2034 # node: read by lib.sh's api_url
{ cluster=scarab-denials; node="$cluster-control-plane"; kubeconfig="$state/denials.kubeconfig"; }

kyverno_version=v1.20.0
kyverno_chart=https://kyverno.github.io/kyverno/kyverno-3.10.0.tgz
kyverno_sha256=55961392dc0821eb367323f0e9585c061dd4407ef7ada921bd56ea1642c2a301
gatekeeper_version=v3.24.0
gatekeeper_chart=https://open-policy-agent.github.io/gatekeeper/charts/gatekeeper-3.24.0.tgz
gatekeeper_sha256=f27fd9b217c8f6743418acbd9f6d5e9940c8f4d56791370b627e7cc71966c28b

pod=record-denials
message="this team exceeded quota of 1 CPU per container"
out="$repo_root/crates/scarab-executor-k8s/tests/fixtures/denials"

mkdir -p "$state" "$out"
work="$(mktemp -d "$state/record-webhook-denials.XXXXXX")"
proxy_pid=""
cleanup() {
  [ -z "$proxy_pid" ] || kill "$proxy_pid" 2>/dev/null || true
  rm -rf "$work"
}
trap cleanup EXIT

if kind get clusters 2>/dev/null | grep -qx "$cluster"; then
  echo "==> reusing kind cluster '$cluster'"
  kind export kubeconfig --name "$cluster" --kubeconfig "$kubeconfig" >/dev/null
else
  echo "==> creating kind cluster '$cluster'"
  kind create cluster --name "$cluster" --kubeconfig "$kubeconfig" --wait 120s
fi
chmod 600 "$kubeconfig"

chart() { # $1 url, $2 sha256, $3 file
  curl -fsSL -o "$3" "$1"
  [ "$(shasum -a 256 "$3" | cut -d' ' -f1)" = "$2" ] || die "$1 does not have the pinned sha256"
}

echo "==> Kyverno $kyverno_version"
chart "$kyverno_chart" "$kyverno_sha256" "$work/kyverno.tgz"
cat >"$work/kyverno.yaml" <<YAML
backgroundController: {enabled: false}
cleanupController: {enabled: false}
reportsController: {enabled: false}
webhooksCleanup: {enabled: false}
policyReportsCleanup: {enabled: false}
crds: {migration: {enabled: false}}
upgrade: {legacyPolicyCheck: {enabled: false}}
config:
  webhooks:
    namespaceSelector:
      matchExpressions:
        - {key: kubernetes.io/metadata.name, operator: In, values: [scarab-record-kyverno]}
features:
  protectGenerationLabels: {enabled: false}
YAML
hc upgrade --install kyverno "$work/kyverno.tgz" -n kyverno --create-namespace \
  -f "$work/kyverno.yaml" --wait --timeout 5m >/dev/null

echo "==> Gatekeeper $gatekeeper_version"
chart "$gatekeeper_chart" "$gatekeeper_sha256" "$work/gatekeeper.tgz"
cat >"$work/gatekeeper.yaml" <<'YAML'
replicas: 1
disableMutation: true
# The audit Pod stays: it also makes each constraint's CRD from its template.
validatingWebhookFailurePolicy: Ignore
validatingWebhookCheckIgnoreFailurePolicy: Ignore
upgradeCRDs: {enabled: false}
postInstall: {labelNamespace: {enabled: false}, probeWebhook: {enabled: false}}
postUpgrade: {labelNamespace: {enabled: false}}
YAML
hc upgrade --install gatekeeper "$work/gatekeeper.tgz" -n gatekeeper-system --create-namespace \
  -f "$work/gatekeeper.yaml" --wait --timeout 5m >/dev/null

port="$(free_port)"
kc proxy --address 127.0.0.1 --port "$port" >"$work/proxy.log" 2>&1 &
proxy_pid=$!
for _ in $(seq 1 30); do
  (exec 3<>"/dev/tcp/127.0.0.1/$port") 2>/dev/null && break
  sleep 0.5
done
api="http://127.0.0.1:$port"
curl -sf "$api/version" >"$work/version.json" || { cat "$work/proxy.log" >&2; die "kubectl proxy did not answer"; }
version="$(python3 -I -c 'import json,sys;print(json.load(open(sys.argv[1]))["gitVersion"])' "$work/version.json")"

# write_pod FILE LIMITS [SPEC]: a Pod whose one container has the resource
# limits LIMITS (JSON), and the extra spec fields SPEC.
write_pod() {
  cat >"$work/$1" <<JSON
{
  "apiVersion": "v1",
  "kind": "Pod",
  "metadata": {"name": "$pod"},
  "spec": {
    ${3:-}
    "restartPolicy": "Never",
    "containers": [{
      "name": "step",
      "image": "busybox:1.36",
      "command": ["true"],
      "resources": {"limits": $2}
    }]
  }
}
JSON
}
write_pod over.json '{"cpu": "2", "memory": "16Mi"}'
write_pod within.json '{"cpu": "1", "memory": "16Mi"}'
write_pod no-memory.json '{"cpu": "1"}'
# A Pod with a deadline is Terminating, outside the scope of the quota below.
write_pod terminating.json '{"cpu": "2", "memory": "16Mi"}' '"activeDeadlineSeconds": 60,'

post() { # $1 namespace, $2 Pod file, $3 query, $4 the file the answer goes to; prints the HTTP code
  curl -s -o "$4" -w '%{http_code}' -X POST -H 'content-type: application/json' \
    --data-binary @"$work/$2" "$api/api/v1/namespaces/$1/pods$3"
}

namespace() {
  kc create namespace "$1" --dry-run=client -o yaml | kc apply -f - >/dev/null
  # A Pod is refused before the namespace's default ServiceAccount exists.
  for _ in $(seq 1 30); do
    kc get serviceaccount default -n "$1" >/dev/null 2>&1 && return 0
    sleep 1
  done
  die "namespace $1 has no default ServiceAccount after 30 s"
}

pretty() { # $1 in, $2 out
  python3 -I -c 'import json,sys;json.dump(json.load(open(sys.argv[1])),sys.stdout,indent=2);print()' \
    "$1" >"$2"
}

# record CASE NAMESPACE POD WORDS: write the two answers to POD. WORDS must be
# in both, so another policy's denial is never recorded under this name. A
# webhook at `failurePolicy: Ignore` admits until it serves, hence the wait.
record() {
  local code=""
  for _ in $(seq 1 90); do
    code="$(post "$2" "$3" '?dryRun=All' "$work/dry_run.json")"
    [ "$code" != 201 ] && grep -qF "$4" "$work/dry_run.json" && break
    code=""
    sleep 1
  done
  [ -n "$code" ] || { cat "$work/dry_run.json" >&2; die "$1: no dry-run denial with '$4' in 90 s"; }
  code="$(post "$2" "$3" '' "$work/create.json")"
  [ "$code" != 201 ] || die "$1: the API server admitted the Pod; it stays in namespace $2 of $cluster"
  grep -qF "$4" "$work/create.json" || { cat "$work/create.json" >&2; die "$1: the create's denial has no '$4'"; }
  pretty "$work/create.json" "$out/$1.json"
  pretty "$work/dry_run.json" "$out/$1.dry_run.json"
  echo "    wrote $out/$1.json and $1.dry_run.json"
}
passes() { # $1 namespace, $2 a Pod file the policy there does not cover
  local code
  code="$(post "$1" "$2" '?dryRun=All' "$work/probe.json")"
  [ "$code" = 201 ] || { cat "$work/probe.json" >&2; die "a dry run of $2 in $1 answered $code, not 201"; }
}

echo "==> kyverno"
namespace scarab-record-kyverno
kc apply -f - >/dev/null <<YAML
apiVersion: policies.kyverno.io/v1
kind: ValidatingPolicy
metadata:
  name: scarab-record-denials
spec:
  failurePolicy: Ignore
  validationActions: [Deny]
  evaluation:
    background:
      enabled: false
  matchConstraints:
    namespaceSelector:
      matchLabels:
        kubernetes.io/metadata.name: scarab-record-kyverno
    resourceRules:
      - apiGroups: [""]
        apiVersions: ["v1"]
        operations: ["CREATE"]
        resources: ["pods"]
  validations:
    - expression: "object.spec.containers.all(c, c.resources.limits.cpu == '1')"
      message: "$message"
YAML
record kyverno scarab-record-kyverno over.json "$message"
passes scarab-record-kyverno within.json

echo "==> gatekeeper"
namespace scarab-record-gatekeeper
kc apply -f - >/dev/null <<YAML
apiVersion: templates.gatekeeper.sh/v1
kind: ConstraintTemplate
metadata:
  name: scarabmaxcpu
spec:
  crd:
    spec:
      names:
        kind: ScarabMaxCpu
  targets:
    - target: admission.k8s.gatekeeper.sh
      rego: |
        package scarabmaxcpu
        violation[{"msg": msg}] {
          input.review.object.spec.containers[_].resources.limits.cpu != "1"
          msg := "$message"
        }
YAML
# Gatekeeper makes the constraint's CRD from the template.
for _ in $(seq 1 60); do
  kc get crd scarabmaxcpu.constraints.gatekeeper.sh >/dev/null 2>&1 && break
  sleep 1
done
kc wait --for=condition=Established crd/scarabmaxcpu.constraints.gatekeeper.sh --timeout=60s >/dev/null
kc apply -f - >/dev/null <<'YAML'
apiVersion: constraints.gatekeeper.sh/v1beta1
kind: ScarabMaxCpu
metadata:
  name: scarab-record-denials
spec:
  enforcementAction: deny
  match:
    kinds:
      - apiGroups: [""]
        kinds: [Pod]
    namespaces: [scarab-record-gatekeeper]
YAML
record gatekeeper scarab-record-gatekeeper over.json "$message"
passes scarab-record-gatekeeper within.json

echo "==> quota_scoped, quota_scoped_unset"
namespace scarab-record-quota
kc apply -n scarab-record-quota -f - >/dev/null <<'YAML'
apiVersion: v1
kind: ResourceQuota
metadata:
  name: record-denials
spec:
  scopes: [NotTerminating]
  hard:
    limits.cpu: "1"
    limits.memory: 1Gi
YAML
# Until the quota controller fills in status.hard, admission answers "status
# unknown for quota", which has none of the words `record` waits for.
record quota_scoped scarab-record-quota over.json "requested: limits.cpu=2"
record quota_scoped_unset scarab-record-quota no-memory.json "must specify limits.memory"
passes scarab-record-quota terminating.json

python3 -I - "$out/recorded_from_webhooks.json" \
  "Kubernetes $version, Kyverno $kyverno_version, Gatekeeper $gatekeeper_version, deploy/kind/record-webhook-denials.sh, $(date -u +%Y-%m-%d)" <<'PY'
import json, sys
path, recorded_from = sys.argv[1:]
with open(path, "w") as f:
    json.dump({"recorded_from": recorded_from}, f, indent=2)
    f.write("\n")
PY
echo "    wrote $out/recorded_from_webhooks.json"
echo "==> done: review \`git diff $out\` and commit the recording"
echo "    The cluster '$cluster' stays. To delete it:"
echo "      kind delete cluster --name $cluster --kubeconfig $kubeconfig"
