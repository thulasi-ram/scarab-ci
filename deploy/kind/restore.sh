#!/usr/bin/env bash
# The restore pass of `just test e2e` (deploy/kind/e2e.sh runs it; alone:
# `just test e2e restore`): a dump of the e2e database and a copy of its bucket,
# started as a second Scarab beside the first. What it proves it prints as
# `PROVED`, in the words of the docs page get-started/backup-and-restore.
#
#   1. in the e2e release: a Run that finished, two with a Step running, one at a
#      Gate, a stored secret, a person with a role, two tokens and two sessions
#      (crates/scarab-e2e/tests/restore.rs), and `scarab config export`;
#   2. pg_dump. Then another Run, and the role, one token and one session ended.
#      Then the bucket is copied. So the dump is older than the bucket, as the
#      page tells the reader to do it;
#   3. pg_restore into an empty database, and the Helm release `scarab-restore`:
#      a. another master key: the server must report unreadable secrets;
#      b. on the same database, so that it shows a. harmed nothing stored: the
#         right key, `role: api` and login on: the checks of the page, and every
#         session and token of the copy ended;
#      c. `role: converged`: the Runs go on;
#      d. a pack taken out of the copy: `depot verify` must find it.
#
# The second release shares nothing with the first but Postgres and MinIO, where
# it has its own database and bucket. A NetworkPolicy keeps its server and Depot
# from everything else: the dump holds the forge connections of the e2e release,
# and a server talks to its forges in every role. Its Runs are looked for in its
# own step namespace, so it cannot take over a Pod of the first.
#
# However the pass ends it removes what it made, each by the name written here:
#   the release, and its admission policy     scarab-restore
#   the namespaces                            scarab-restore, scarab-restore-steps
#   the database                              scarab_restore
#   the bucket                                scarab-restore
#   in namespace scarab                       the Pod scarab-restore-mc
#   in the Postgres Pod                       /tmp/scarab-restore.dump
# The rows and objects of the Runs it made in the e2e release stay, as with every
# other pass.
#
# SCARAB_RESTORE_TRIALS=<an older version> adds two trials (restore-trials.sh).
#
# It proves a dump and a copy. It does not prove point-in-time recovery, bucket
# versioning or the tools of a cloud.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=deploy/kind/lib.sh
. "$here/lib.sh"
# shellcheck source=deploy/kind/test-env.sh
. "$here/test-env.sh"
# shellcheck source=deploy/kind/restore-trials.sh
. "$here/restore-trials.sh"
state="$here/.state"
chart="$repo_root/deploy/helm/scarab"
copy=scarab-restore   # the second release, its namespace and its bucket
dump=/tmp/scarab-restore.dump

need curl; need python3; need cargo
step() { echo "==> restore: $*"; }
proved=()
proved() { echo "PROVED $1: $2"; proved+=("$1: $2"); }

[ "$(cat "$state/mode" 2>/dev/null || true)" = e2e ] \
  || die "the release is not in e2e mode; run this through \`just test e2e restore\`"
source_url="${SCARAB_E2E_URL:?run this through \`just test e2e restore\`}"
cli="${SCARAB_E2E_CLI_BIN:?}"
source_steps="${SCARAB_E2E_STEP_NAMESPACE:?}"
unset SCARAB_TOKEN SCARAB_SERVER

trials="${SCARAB_RESTORE_TRIALS:-}"
[[ "$trials" =~ ^([0-9]+\.[0-9]+\.[0-9]+)?$ ]] || die "SCARAB_RESTORE_TRIALS is '$trials'; it takes a version such as 0.37.0"

umask 077
mkdir -p "$state"
# A killed run leaves its directory, with the release's values and a token in it.
rm -rf "$state"/restore.*
work="$(mktemp -d "$state/restore.XXXXXX")"

pg() { kc exec -n "$ns" deploy/scarab-postgres -- "$@"; }
sql() { # $1 database, $2 statement
  pg psql -U scarab -d "$1" -v ON_ERROR_STOP=1 -qtAc "$2"
}
# mc_pod SCRIPT: run a script of `mc` against MinIO, as `local`, in a Pod. The
# keys come from the release's Secret, so they are in no argument list.
mc_image="$(sed -n 's/^ *image: *\(pgsty\/mc:[^ #]*\).*/\1/p' "$here/minio.yaml")"
mc_pod() {
  local phase=""
  kc delete pod scarab-restore-mc -n "$ns" --ignore-not-found >/dev/null
  V_IMAGE="$mc_image" V_SECRET="$release" V_SCRIPT="$1" python3 -I -c '
import json, os, sys
e = os.environ
key = lambda name, of: {"name": name, "valueFrom": {"secretKeyRef": {"name": e["V_SECRET"], "key": of}}}
json.dump({"apiVersion": "v1", "kind": "Pod", "metadata": {"name": "scarab-restore-mc"}, "spec": {
    "restartPolicy": "Never", "automountServiceAccountToken": False,
    "containers": [{"name": "mc", "image": e["V_IMAGE"], "command": ["/bin/sh", "-ec",
        "export MC_HOST_local=\"http://$ACCESS:$SECRET@scarab-minio:9000\"\n" + e["V_SCRIPT"]],
        "env": [key("ACCESS", "SCARAB_S3_ACCESS_KEY"), key("SECRET", "SCARAB_S3_SECRET_KEY")]}]}},
    sys.stdout)' | kc apply -n "$ns" -f - >/dev/null
  for _ in $(seq 1 300); do
    phase="$(kc get pod scarab-restore-mc -n "$ns" -o jsonpath='{.status.phase}')"
    case "$phase" in Succeeded|Failed) break ;; esac
    sleep 2
  done
  kc logs -n "$ns" scarab-restore-mc || true
  kc delete pod scarab-restore-mc -n "$ns" --wait=false >/dev/null
  [ "$phase" = Succeeded ] || { echo "the mc Pod ended as '$phase'" >&2; return 1; }
}

# put_away: what this pass makes, each by its name. At the start it removes what
# a killed run left. The server and the Depot go first, so that nothing writes to
# the database and the bucket that go after them.
put_away() {
  local name rc=0
  if hc status "$copy" -n "$copy" >/dev/null 2>&1; then
    hc uninstall "$copy" -n "$copy" --wait --timeout 120s >/dev/null || rc=1
  fi
  # Cluster-wide, so gone with the release and not with the namespaces.
  name="scarab-step-pods.$copy.$copy"
  kc delete validatingadmissionpolicybinding "$name" --ignore-not-found >/dev/null || rc=1
  kc delete validatingadmissionpolicy "$name" --ignore-not-found >/dev/null || rc=1
  kc delete namespace scarab-restore scarab-restore-steps --ignore-not-found --wait=true --timeout=180s >/dev/null || rc=1
  pg rm -f "$dump" || rc=1
  pg dropdb -U scarab --if-exists --force scarab_restore || rc=1
  mc_pod 'if mc ls local/scarab-restore >/dev/null 2>&1; then mc rb --force local/scarab-restore; fi' >/dev/null || rc=1
  return "$rc"
}
# Cluster calls run in subshells: kc exits when the cluster is gone.
# `ns` again, as an exit inside forward_http sees the copy's.
cleanup() {
  local code=$? ns=scarab
  stop_forwards
  if [ "$code" -ne 0 ]; then
    echo "---- the copy's server log ----" >&2
    ( kc logs -n "$copy" deploy/"$copy" --tail=100 >&2 ) || true
    ( kc get pods -n "$copy" >&2 ) || true
  fi
  # A Run that still runs or waits refuses the next mode switch.
  if [ -f "$work/runs" ]; then
    while read -r run; do
      curl -s -m 10 -o /dev/null -X POST "$source_url/v1/runs/$run/cancel" || true
    done < "$work/runs"
  fi
  step "removing the release scarab-restore, its namespaces, its database and its bucket"
  if ! ( put_away ); then
    echo "FAIL: not everything was removed; the next \`just test e2e restore\` does it first" >&2
    [ "$code" -ne 0 ] || code=1
  fi
  rm -rf "$work"
  if [ "${#proved[@]}" -gt 0 ]; then
    echo "==> restore: proved in this run"
    printf '    %s\n' "${proved[@]}"
  fi
  exit "$code"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

forward scarab-postgres 5432
pg_url="postgres://scarab:scarab@127.0.0.1:$fwd_port"
# A test of crates/scarab-e2e/tests/restore.rs, by name.
part() { # $1 name, $2 the release's URL, $3 its database, $4 its step namespace
  SCARAB_RESTORE_DIR="$work" SCARAB_E2E_URL="$2" SCARAB_E2E_DATABASE_URL="$pg_url/$3" \
  SCARAB_E2E_STEP_NAMESPACE="$4" \
    cargo nextest run --no-capture --no-tests=fail -p scarab-e2e --test restore \
      --run-ignored all -E "test(=$1)"
}
# The settings of the Runs' org. 3 is an export with a part left out, which it
# names, so the comparison covers that too.
export_settings() { # $1 the release's URL, $2 file
  local code=0
  "$cli" config export e2e --server "$1" > "$2" || code=$?
  case "$code" in 0|3) ;; *) die "\`scarab config export\` ended with $code" ;; esac
}

step "removing what an earlier run left"
( put_away ) || die "what an earlier run left could not be removed"

# --- 1. the e2e release -----------------------------------------------------------
step "Runs, a secret, a role, a token and a session in the e2e release"
part before_the_dump "$source_url" scarab_e2e "$source_steps"
export_settings "$source_url" "$work/settings-before.yaml"
# The test's Environment, so that two empty exports are no match. By its name:
# an export leaves out what somebody wrote as its description.
grep -qx -- '- name: restore' "$work/settings-before.yaml" \
  || die "\`scarab config export\` does not have the Environment that was just made"

# --- 2. the backup: the database, then the bucket --------------------------------
step "pg_dump"
pg sh -c "umask 077; pg_dump -U scarab -Fc -f $dump scarab_e2e"
step "after the dump: a Run more, and the role, the token and the session ended"
part after_the_dump "$source_url" scarab_e2e "$source_steps"
step "copying the bucket"
# Twice at most: the server can delete an old object between the list and the copy.
mc_pod 'mc mb local/scarab-restore
  mc mirror --quiet local/scarab-e2e local/scarab-restore >/dev/null \
    || mc mirror --quiet local/scarab-e2e local/scarab-restore >/dev/null
  mc du local/scarab-restore' || die "the bucket was not copied"

# --- 3. the restore -----------------------------------------------------------------
step "pg_restore into the empty database scarab_restore"
pg createdb -U scarab scarab_restore
pg pg_restore -U scarab --exit-on-error --no-owner -d scarab_restore "$dump"

kc create namespace "$copy" >/dev/null
ip_of() { kc get service "$1" -n "$2" -o jsonpath='{.spec.clusterIP}'; }
forge_ip="$(ip_of scarab-forgejo "$ns")"
postgres_ip="$(ip_of scarab-postgres "$ns")"
apiserver_ip="$(ip_of kubernetes default)"
node_ip="$(kc get node "$node" -o jsonpath='{range .status.addresses[?(@.type=="InternalIP")]}{.address}{"\n"}{end}' | grep -v : | head -n 1)"
for ip in "$forge_ip" "$postgres_ip" "$apiserver_ip" "$node_ip"; do
  [[ "$ip" =~ ^[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "an address of the cluster could not be read (got '$ip')"
done
kc apply -n "$copy" -f - >/dev/null <<YAML
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata:
  name: no-forge
spec:
  podSelector: {}
  policyTypes: [Egress]
  egress:
    - to: [{ podSelector: {} }]
    - to:
        - namespaceSelector: { matchLabels: { kubernetes.io/metadata.name: $ns } }
          podSelector: { matchLabels: { app: scarab-postgres } }
      ports: [{ port: 5432, protocol: TCP }]
    - to:
        - namespaceSelector: { matchLabels: { kubernetes.io/metadata.name: $ns } }
          podSelector: { matchLabels: { app: scarab-minio } }
      ports: [{ port: 9000, protocol: TCP }]
    - to: [{ namespaceSelector: { matchLabels: { kubernetes.io/metadata.name: kube-system } } }]
      ports: [{ port: 53, protocol: UDP }, { port: 53, protocol: TCP }]
    - to: [{ ipBlock: { cidr: $apiserver_ip/32 } }, { ipBlock: { cidr: $node_ip/32 } }]
      ports: [{ port: 443, protocol: TCP }, { port: 6443, protocol: TCP }]
YAML

hc get values "$release" -n "$ns" -o json > "$work/source-values.json"
# Random: a client secret, which login needs and nobody uses, and a wrong key.
head -c 32 /dev/urandom | base64 | tr -d '\n' > "$work/client-secret"
head -c 32 /dev/urandom | base64 | tr -d '\n' > "$work/wrong-key"
kc create secret generic nobody -n "$copy" --from-file="client-secret=$work/client-secret" >/dev/null
# values FILE: Helm values of the copy. From the environment: V_ROLE, V_LOGIN (1
# or 0), V_KEY (a file with another master key) and V_VERIFY (a read limit for
# the `depot verify` Job in MB a second, where another number is another Job).
values() {
  V_ROLE="${V_ROLE:-api}" V_LOGIN="${V_LOGIN:-1}" V_KEY="${V_KEY:-}" V_VERIFY="${V_VERIFY:-}" V_NS="$ns" \
  python3 -I - "$work/source-values.json" > "$1" <<'PY'
import json, os, sys
e = os.environ
v = json.load(open(sys.argv[1]))
s = v["scarab"]
for key in ("publicUrl", "placement", "namespace"):
    s.pop(key, None)
for key in ("SSL_CERT_FILE", "SSL_CERT_DIR"):
    s.get("extraEnv", {}).pop(key, None)
v["podAnnotations"].pop("scarab.dev/forgejo-ca-sha256", None)
at = v["secrets"]["databaseUrl"]
assert at.endswith("@scarab-postgres:5432/scarab_e2e"), "not the values of the e2e mode"
v["secrets"]["databaseUrl"] = at.replace(
    "@scarab-postgres:5432/scarab_e2e", "@scarab-postgres." + e["V_NS"] + ".svc:5432/scarab_restore")
s["s3"].update(bucket="scarab-restore", endpoint="http://scarab-minio." + e["V_NS"] + ".svc:9000")
v["service"] = {"type": "ClusterIP"}
v["plugins"] = {"enabled": False}
v["retention"] = {"depotExpiry": "report"}
v["workspace"]["persistence"] = {"size": "1Gi"}
v["workspace"]["warmBudgetBytes"] = "268435456"
s["role"] = e["V_ROLE"]
if e["V_LOGIN"] == "1":
    s.update(devInsecure=False, uiUrl="http://localhost", oauth={"owners": ["restore:nobody"], "providers": [{
        "id": "restore", "name": "Nobody", "clientId": "restore",
        "authorizeUrl": "https://login.invalid/authorize",
        "tokenUrl": "https://login.invalid/token",
        "userinfoUrl": "https://login.invalid/userinfo",
        "clientSecret": {"name": "nobody", "key": "client-secret"}}]})
if e["V_KEY"]:
    v["secrets"]["masterKey"] = open(e["V_KEY"]).read()
if e["V_VERIFY"]:
    v["depotVerify"] = {"enabled": True, "maxMbps": int(e["V_VERIFY"])}
json.dump(v, sys.stdout)
PY
}
# start: install or upgrade the copy with the values above, and wait for both of
# its parts. Sets copy_url.
start() {
  values "$work/values.json"
  install_values
}
install_values() {
  hc upgrade --install "$copy" "$chart" -n "$copy" -f "$work/values.json" --force-conflicts >/dev/null
  kc rollout status -n "$copy" deploy/"$copy" --timeout=180s
  kc rollout status -n "$copy" statefulset/"$copy-workspace" --timeout=180s
  ns="$copy" forward_http "$copy" 80 /readyz
  copy_url="http://127.0.0.1:$fwd_port"
}
unreadable() {
  kc get --raw "/api/v1/namespaces/$copy/services/$copy-metrics:9090/proxy/metrics" | awk '$1 == "scarab_secrets_rows_under_nonactive_key" { print $2 }'
}
# verified: wait for the `depot verify` Job of the values just installed, keep
# what it says in $work/verify, print the end of it, and set verify_code.
verified() {
  local job pod=""
  job="$(hc get manifest "$copy" -n "$copy" | sed -n "s/^  name: \($copy-depot-verify-[0-9a-f]*\)\$/\1/p")"
  [ -n "$job" ] || die "the copy has no \`depot verify\` Job"
  for _ in $(seq 1 300); do
    pod="$(kc get pods -n "$copy" -l "batch.kubernetes.io/job-name=$job" -o name)"
    verify_code="$([ -z "$pod" ] || kc get -n "$copy" "$pod" -o jsonpath='{.status.containerStatuses[0].state.terminated.exitCode}' || true)"
    [ -z "$verify_code" ] || break
    sleep 2
  done
  [ -n "$verify_code" ] || die "\`depot verify\` did not end in 10 minutes"
  kc logs -n "$copy" "$pod" --tail=-1 > "$work/verify"
  tail -n 20 "$work/verify" | sed 's/^/    /'
}
# status_posts: how many commit statuses the copy could not post, from its log and
# its counter, and the errors. Its forges are out of reach, and each such post waits
# for a timeout, beside the scheduler's cycle. It only prints.
status_posts() {
  local lines
  lines="$(kc logs -n "$copy" deploy/"$copy" --tail=-1 | grep -F 'forge set_status failed' || true)"
  echo "    failed status posts in the copy's log: $(printf '%s' "$lines" | grep -c . || true)"
  printf '%s' "$lines" | grep -o '"error":"[^"]*"' | sort | uniq -c | sort -rn | head -n 5 | sed 's/^/    /' || true
  kc get --raw "/api/v1/namespaces/$copy/services/$copy-metrics:9090/proxy/metrics" | grep '^scarab_forge_status_failures_total ' | sed 's/^/    /' \
    || echo "    the copy's counter of failed status posts could not be read"
}
reach() { # $1 namespace, $2 deployment, $3 address, $4 port
  # shellcheck disable=SC2016 # bash in the Pod expands them
  kc exec -n "$1" deploy/"$2" -- bash -c \
    'if timeout 3 bash -c "exec 3<>/dev/tcp/$0/$1" 2>/dev/null; then echo REACHED; else echo UNREACHED; fi' "$3" "$4"
}

# --- 3a. a wrong master key -----------------------------------------------------------
step "a. role api, login on, another master key (the first check that must fail)"
V_KEY="$work/wrong-key" start
count="$(unreadable)"
[ "${count:-0}" -gt 0 ] || die "with another master key the gauge is '${count:-missing}', so it finds nothing"
proved 1 "a dump restored into an empty database starts on the same version of Scarab"
proved 6 "with another master key the server starts all the same, and scarab_secrets_rows_under_nonactive_key is above 0 (here $count)"
# What keeps the copy from the forges, and that the same address answers otherwise.
[ "$(reach "$ns" "$release" "$forge_ip" 3000)" = REACHED ] || die "Forgejo does not answer, so the isolation cannot be proved"
[ "$(reach "$copy" "$copy" "$postgres_ip" 5432)" = REACHED ] || die "the copy does not reach Postgres"
[ "$(reach "$copy" "$copy" "$forge_ip" 3000)" = UNREACHED ] \
  || die "the copy reaches the Forgejo of the e2e release: the cluster's network plugin does not apply the NetworkPolicy no-forge"

# --- 3b. the checks of the page -----------------------------------------------------------
step "b. role api, login on, the right master key"
V_VERIFY=50 start
count="$(unreadable)"
[ "$count" = 0 ] || die "with the right master key scarab_secrets_rows_under_nonactive_key is '${count:-missing}'.
  Either the server of a. stored something under its key, or the key is not the right one."
proved 6 "with the right master key and a restart the gauge is 0, so the start with the other key left every stored secret readable"
ns="$copy" forward_http "$copy-workspace" 80 /readyz
verified
[ "$verify_code" = 0 ] || die "\`depot verify\` ended with $verify_code on the copy.
  If the e2e release had the damage before the dump, its own \`depot verify\` finds it too."
proved 2 "with the database dumped first and the bucket copied second, \`depot verify\` ends with 0, also when a Run started in between"
part the_copy_holds_what_the_dump_held "$copy_url" scarab_restore scarab-restore-steps
pods="$(kc get pods -n scarab-restore-steps -o name)"
[ -z "$pods" ] || die "a Step started in role api: $pods"
proved 3 "in role api the Runs of the dump stand still, a new Run waits and gets no Attempt, and no Step Pod starts (watched for 60 seconds)"
proved 3 "a Run cancelled in role api has ended at once"
proved 7 "the Depot starts on an empty volume, and the log, the artifact and the workspace file of an old Run have the same bytes as before"
proved 8 "a token, a session and a role that were ended after the dump work again; the token reads nothing once the role is taken away in the copy"
kc exec -n "$copy" deploy/"$copy" -- /opt/scarab/bin/scarab-server \
  admin end-access --reason "just test e2e restore"
SCARAB_RESTORE_SOURCE_DATABASE_URL="$pg_url/scarab_e2e" \
  part every_access_of_the_copy_ended "$copy_url" scarab_restore scarab-restore-steps
proved 8 "\`scarab-server admin end-access\` ends the sessions and tokens of the copy, and none of the release that runs beside it"
step "scarab-server admin repair list"
kc exec -n "$copy" deploy/"$copy" -- /opt/scarab/bin/scarab-server admin repair list

# --- 3c. the Runs go on -----------------------------------------------------------------
step "c. role converged, no login"
V_ROLE=converged V_LOGIN=0 start
export_settings "$copy_url" "$work/settings-after.yaml"
diff "$work/settings-before.yaml" "$work/settings-after.yaml" || die "\`scarab config export\` is not what it was before the dump"
proved 14 "\`scarab config export\` gives the same bytes before the dump and after the restore"
part the_copy_goes_on "$copy_url" scarab_restore scarab-restore-steps
# Here, as d. starts the server again with an empty log and a counter at 0.
step "commit statuses the copy could not post while its Runs went on"
status_posts
proved 3 "in role converged the Run that waited goes on, and the cancelled one does not"
proved 4 "a Step that ran at the dump is retried when its Step has a \`retry:\`, and fails when it has none (the times are above)"
proved 5 "a Gate that waited at the dump can be approved, and its Run ends"
proved 7 "a Step rerun after the restore reads the stored secret and the workspace of a Step from before the dump"

# --- 3d. a pack is gone ------------------------------------------------------------------
step "d. one pack less in the copy (the second check that must fail)"
finished="$(python3 -I -c 'import json, sys; print(json.load(open(sys.argv[1]))["finished"])' "$work/kept.json")"
[[ "$finished" =~ ^[0-9a-f-]{36}$ ]] || die "no id of the finished Run"
pack="$(sql scarab_restore "SELECT p.pack_key FROM depot_packs p JOIN depot_drain_records r USING (fence_key)
  WHERE r.run = '$finished' AND p.kind = 'body' ORDER BY p.bytes DESC LIMIT 1")"
[[ "$pack" =~ ^packs/[A-Za-z0-9._/-]+$ ]] || die "the Run's pack was not found (got '$pack')"
mc_pod "mc rm 'local/scarab-restore/$pack'"
V_ROLE=converged V_LOGIN=0 V_VERIFY=49 start
verified
[ "$verify_code" = 1 ] || die "a pack is gone and \`depot verify\` ended with $verify_code, not 1"
grep -qF "BAD PACK $pack: missing from the bucket" "$work/verify" \
  || die "\`depot verify\` ended with 1 and does not name the pack $pack"
proved 2 "when a pack is missing from the bucket, \`depot verify\` ends with 1 and names the pack"
if [ -n "$trials" ]; then trials; fi
step "done"
