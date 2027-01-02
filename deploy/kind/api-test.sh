#!/usr/bin/env bash
# `just test api [seed]`: tests the API from openapi.json on the kind release,
# with Schemathesis and a sweep of our own. CI runs it weekly
# (.github/workflows/api-test.yml), never on a pull request.
#
#   1. up.sh api: the release in its api mode, on an empty database and an empty
#      bucket of its own, so that a seed sends the same requests, ids apart. It
#      starts under NetworkPolicies (api-egress.yaml): the server and the Depot
#      reach the stack and nothing else, and Forgejo reaches the server alone;
#   2. crates/scarab-e2e/tests/api_seed.rs fills it while Runs still run;
#   3. the test's Pod, with a policy that leaves it the server alone. Before the
#      first request, after each restart of the server and when a Pod was
#      replaced, the recipe proves the policies: what each Pod needs answers,
#      and a listener on this host, which the test's Pod reached before it had
#      its policy, does not;
#   4. the server with login on and `scarab.role: api`, which starts no Run, so a
#      request may create one. The sweep (api-test/run.py) calls the operations
#      without a good credential, and as a Reader who lacks the role; then
#      Schemathesis as nobody (what is public), as a Reader and as an Admin.
#      api-test/hooks.py has the rules on who may get a 2xx;
#   5. the server with no login, where nothing needs a passkey: Schemathesis
#      once over what it tested before (`deep`), and then over what takes access
#      or data away (`last`). api-test/operations.txt says which is which;
#   6. the report is searched for credentials, and kept in target/api-test only
#      when there is none.
#
# api-test/known-failures.json has the failures that are accepted, each with a
# `reason` and a day it `expires`. SCARAB_API_RECORD=1 adds the failures of this
# run to a copy of it in target/api-test, for a person to give both.
#
# The recipe takes no address. Every cluster call goes through lib.sh's kc and
# hc. At the end it removes what it made, by name, and leaves the server of api
# mode running under its policies: only up.sh takes those away, after it stopped
# that server. `just stack up` starts dev mode again. A lock (lib.sh) keeps a
# second run, and `just stack up`, out.
#
# Exit: 0 no new failure; 1 a finding; 2 the API was not tested, or not all of
# it, or the report has a credential.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=deploy/kind/lib.sh
. "$here/lib.sh"
# shellcheck source=deploy/kind/test-env.sh
. "$here/test-env.sh"
die() { echo "error: $*" >&2; exit 2; }
step() { echo "==> $*"; }

seed="${1:-1}"
case "$seed" in ''|*[!0-9]*) die "the seed must be a number, got '$seed'" ;; esac
need docker; need python3; need cargo
cd "$repo_root"
state="$here/.state"
kit="$here/api-test"
chart="$repo_root/deploy/helm/scarab"
report="$repo_root/target/api-test"
tns=scarab-api-test            # the namespace of the test's Pod
login=scarab-api-test-login    # the Secret of a login provider nobody uses
pod=api-test

# --- the list of accepted failures, before anything is started ------------------
# Schemathesis makes a missing list from what it finds, and passes.
[ -f "$kit/known-failures.json" ] || die "$kit/known-failures.json is missing"
python3 -I - "$kit/known-failures.json" <<'PY' || die "correct $kit/known-failures.json"
import datetime, json, re, sys
doc = json.load(open(sys.argv[1]))
today, wrong = datetime.date.today(), []
if doc.get("format_version") != 1 or not isinstance(doc.get("entries"), list):
    wrong.append("it needs `format_version` 1 and a list of `entries`")
for e in doc.get("entries") or []:
    name = f"{e.get('operation')} {e.get('check')} {e.get('signature')}"
    server_error = e.get("check") == "not_a_server_error" or re.match(r"5\d\d", str(e.get("signature")))
    days = 30 if server_error else 90
    if not str(e.get("reason") or "").strip():
        wrong.append(f"{name}: no `reason`")
    try:
        if (datetime.date.fromisoformat(e.get("expires") or "") - today).days > days:
            wrong.append(f"{name}: `expires` is more than {days} days away")
    except ValueError:
        wrong.append(f"{name}: no day it `expires`")
print("\n".join(wrong), file=sys.stderr)
sys.exit(bool(wrong))
PY

lock_stack || die "another \`just test api\` or \`just stack up\` uses the stack: wait for it to end"
# up.sh runs under this lock.
export SCARAB_STACK_LOCKED=1
# mktemp makes it for this user alone: it holds the tokens.
work="$(mktemp -d "$state/api-test.XXXXXX")"
mkdir "$work/seed" "$work/report"
made=0
tested=0
server_pods() {
  kc get pods -n "$ns" -l "app.kubernetes.io/name=scarab,app.kubernetes.io/instance=$release" -o name
}
# put_away: what this recipe made in the cluster, each by its name. The test's
# Pod goes first. The policies of the server stay, as the server does.
put_away() {
  kc delete namespace "$tns" --ignore-not-found --wait=true --timeout=120s >/dev/null
  kc delete secret "$login" -n "$ns" --ignore-not-found >/dev/null
}
# Cluster calls run in subshells: kc exits when the cluster is gone.
cleanup() {
  local code=$?
  # A command that fails under `set -e` is not a finding.
  [ "$tested" = 1 ] || [ "$code" -ge 128 ] || code=2
  stop_forwards
  if [ "$made" = 1 ]; then
    step "removing $tns (\`just stack up\` starts dev mode)"
    ( put_away ) || echo "warning: not everything was removed; the next \`just stack up\` does it" >&2
  fi
  rm -rf "$work"
  exit "$code"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

# --- 1. the release, and the tools -----------------------------------------------
bash "$here/up.sh" api
[ "$(cat "$state/mode")" = api ] || die "the release is not in api mode"
made=1
scarab_addr   # base
tools="$(bash "$repo_root/scripts/sec/tools.sh" betterleaks | tail -n 1)"
pinned="$(sed -n 's/^SCHEMATHESIS_IMAGE=//p' "$repo_root/scripts/sec/tools.sh")"
case "$pinned" in *:*@sha256:*) ;; *) die "scripts/sec/tools.sh pins no SCHEMATHESIS_IMAGE" ;; esac
# A tag of ours: the archive load_image makes has one platform and not the
# digest the pin names, so the node would pull the pinned name again.
image="scarab-schemathesis:$(printf '%s' "${pinned%@*}" | sed 's/.*://')"
pull_image "$pinned"
docker tag "$pinned" "$image"
load_image "$image"

# --- 2. the seed --------------------------------------------------------------------
step "seeding the database scarab_api"
SCARAB_E2E_UI_ORG="$(env_get "$state/forgejo.env" SCARAB_E2E_UI_ORG)"
SCARAB_E2E_UI_REPO="$(env_get "$state/forgejo.env" SCARAB_E2E_UI_REPO)"
export SCARAB_E2E_UI_ORG SCARAB_E2E_UI_REPO
forward scarab-postgres 5432
SCARAB_E2E_URL="$base" \
SCARAB_E2E_DATABASE_URL="postgres://scarab:scarab@127.0.0.1:$fwd_port/scarab_api" \
SCARAB_API_SEED_DIR="$work/seed" \
  cargo nextest run --no-tests=fail -p scarab-e2e --test api_seed --run-ignored all
stop_forwards
[ -s "$work/seed/seed.json" ] || die "the seed wrote no seed.json"
# A new Pod can get the address of a finished one, and with it that one's
# policies (lib.sh). The test's Pod must not.
clear_finished_step_pods scarab_api keep-failed

# --- 3. the test's Pod, its policy, and the proof ------------------------------------
step "the test's Pod ($tns/$pod, $image)"
kc create namespace "$tns" >/dev/null
for _ in $(seq 1 30); do
  kc get serviceaccount default -n "$tns" >/dev/null 2>&1 && break
  sleep 1
done
kc create configmap kit -n "$tns" --from-file="$kit" --from-file="$work/seed/seed.json" >/dev/null
# From files: a token is in no argument list.
kc create secret generic tokens -n "$tns" --from-file="$work/seed/tokens" >/dev/null
kc apply -n "$tns" -f - >/dev/null <<EOF
apiVersion: v1
kind: Pod
metadata:
  name: $pod
spec:
  automountServiceAccountToken: false
  enableServiceLinks: false
  terminationGracePeriodSeconds: 1
  securityContext:
    runAsNonRoot: true
    runAsUser: 1000
    fsGroup: 1000
    seccompProfile: { type: RuntimeDefault }
  containers:
    - name: test
      image: $image
      imagePullPolicy: Never
      command: ["sleep", "10800"]
      workingDir: /work
      env:
        - { name: HOME, value: /work }
        - { name: PYTHONPATH, value: /kit }
        - { name: PYTHONDONTWRITEBYTECODE, value: "1" }
        - { name: SCHEMATHESIS_HOOKS, value: /kit/hooks.py }
        - { name: SCHEMATHESIS_COVERAGE, value: "false" }
      securityContext:
        allowPrivilegeEscalation: false
        readOnlyRootFilesystem: true
        capabilities: { drop: [ALL] }
      volumeMounts:
        - { name: kit, mountPath: /kit, readOnly: true }
        - { name: tokens, mountPath: /tokens, readOnly: true }
        - { name: work, mountPath: /work }
        - { name: tmp, mountPath: /tmp }
  volumes:
    - { name: kit, configMap: { name: kit } }
    - { name: tokens, secret: { secretName: tokens } }
    - { name: work, emptyDir: {} }
    - { name: tmp, emptyDir: {} }
EOF
kc wait -n "$tns" --for=condition=Ready "pod/$pod" --timeout=120s >/dev/null

cluster_ip() { kc get service "$1" -n "$2" -o jsonpath='{.spec.clusterIP}'; }
server_ip="$(cluster_ip "$release" "$ns")"
postgres_ip="$(cluster_ip scarab-postgres "$ns")"
for ip in "$server_ip" "$postgres_ip"; do
  [[ "$ip" =~ ^[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "an address of the cluster could not be read (got '$ip')"
done

# reach FROM IP PORT: REACHED or UNREACHED, from the test's Pod, the server's,
# the Depot's or Forgejo's.
reach() {
  case "$1" in
    test) kc exec -n "$tns" "$pod" -- python -I -c '
import socket, sys
try:
    socket.create_connection((sys.argv[1], int(sys.argv[2])), 3).close()
    print("REACHED")
except OSError:
    print("UNREACHED")' "$2" "$3" ;;
    *)
      local of="deploy/$release"
      case "$1" in depot) of="statefulset/$release-workspace" ;; forgejo) of=deploy/scarab-forgejo ;; esac
      # shellcheck disable=SC2016 # bash in the Pod expands them
      kc exec -n "$ns" "$of" -- bash -c \
        'if timeout 3 bash -c "exec 3<>/dev/tcp/$0/$1" 2>/dev/null; then echo REACHED; else echo UNREACHED; fi' "$2" "$3" ;;
  esac
}
# expect FROM IP PORT WANT NAME: tries for 30 s, as kindnet applies a policy a
# moment after it is made.
expect() {
  local got=""
  for _ in $(seq 1 30); do
    got="$(reach "$1" "$2" "$3")" || got="no answer from the Pod"
    [ "$got" != "$4" ] || return 0
    sleep 1
  done
  die "from the $1's Pod, $5 is '$got' and has to be $4: nothing was tested"
}

# A listener on this host stands for every address outside the cluster.
probe_pod_host   # pod_host_ip
[ -n "$pod_host_ip" ] || die "the address a Pod reaches this host at is unknown, so the isolation cannot be proved"
host_port="$(free_port)"
python3 -I -c '
import socket, sys
s = socket.create_server(("0.0.0.0", int(sys.argv[1])))
while True:
    s.accept()[0].close()
' "$host_port" 9>&- &
fwd_pids="$fwd_pids $!"
step "proving the isolation (a listener on this host at $pod_host_ip:$host_port)"
# Both answer before the policy, so that it is the policy that stops them. The
# others have had theirs since they started.
expect test "$pod_host_ip" "$host_port" REACHED "this host, before the policy"
expect test "$postgres_ip" 5432 REACHED "Postgres, before the policy"

kc apply -f - >/dev/null <<EOF
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata:
  name: server-only
  namespace: $tns
spec:
  podSelector: {}
  policyTypes: [Ingress, Egress]
  egress:
    - to:
        - namespaceSelector: { matchLabels: { kubernetes.io/metadata.name: $ns } }
          podSelector: { matchLabels: { app.kubernetes.io/name: scarab, app.kubernetes.io/instance: $release } }
      ports: [{ port: 8080, protocol: TCP }]
EOF

# The Pods the proof holds for, by uid.
pods_now() {
  kc get pods -n "$tns" -o jsonpath='{range .items[*]}{.metadata.uid}{"\n"}{end}'
  kc get pods -n "$ns" -l 'app.kubernetes.io/name in (scarab,scarab-workspace)' -o jsonpath='{range .items[*]}{.metadata.uid}{"\n"}{end}'
  kc get pods -n "$ns" -l app=scarab-forgejo -o jsonpath='{range .items[*]}{.metadata.uid}{"\n"}{end}'
}
proved=""
prove() {
  proved="$(pods_now)"
  expect test "$server_ip" 80 REACHED "the server"
  expect test "$postgres_ip" 5432 UNREACHED "Postgres"
  expect test "$pod_host_ip" "$host_port" UNREACHED "this host"
  for from in server depot; do
    expect "$from" "$postgres_ip" 5432 REACHED "Postgres"
    expect "$from" "$pod_host_ip" "$host_port" UNREACHED "this host"
  done
  expect forgejo "$server_ip" 80 REACHED "the server"
  expect forgejo "$pod_host_ip" "$host_port" UNREACHED "this host"
  # The listener must still be there, or "unreached" says nothing.
  python3 -I -c 'import socket,sys; socket.create_connection(("127.0.0.1", int(sys.argv[1])), 3)' "$host_port" \
    || die "the listener on this host is gone: nothing was tested"
  echo "    proved: the test reaches the server alone; the server, the Depot and Forgejo do not leave the cluster"
}

# --- 4 and 5. the stages ----------------------------------------------------------------
hc get values "$release" -n "$ns" -o json > "$work/values.json"
head -c 32 /dev/urandom | od -An -tx1 | tr -d ' \n' > "$work/client-secret"
kc create secret generic "$login" -n "$ns" --from-file="client-secret=$work/client-secret" \
  --dry-run=client -o yaml | kc apply -f - >/dev/null
cat > "$work/open.json" <<'EOF'
{"scarab": {"role": "api"}}
EOF
# The provider is there because login needs one. Nobody signs in: the people and
# their tokens are in the database.
cat > "$work/login.json" <<EOF
{"scarab": {"role": "api", "devInsecure": false, "uiUrl": "http://localhost",
  "oauth": {"owners": ["api:owner"], "providers": [{
    "id": "api", "name": "Nobody", "clientId": "api-test",
    "authorizeUrl": "https://login.invalid/authorize",
    "tokenUrl": "https://login.invalid/token",
    "userinfoUrl": "https://login.invalid/userinfo",
    "clientSecret": {"name": "$login", "key": "client-secret"}}]}}}
EOF
restart() { # $1 a file of Helm values to put over those of api mode
  hc upgrade "$release" "$chart" -n "$ns" -f "$work/values.json" -f "$1" --force-conflicts >/dev/null
  kc rollout status -n "$ns" deploy/"$release" --timeout=180s
  # The old Pod answers until it is gone.
  for _ in $(seq 1 60); do
    [ "$(server_pods | wc -l | tr -d ' ')" != 1 ] || break
    sleep 2
  done
  [ "$(server_pods | wc -l | tr -d ' ')" = 1 ] || die "the server's old Pod did not stop"
  prove
}
in_pod() { kc exec -n "$tns" "$pod" -- "$@"; }
server_log() { # the lines that say why an answer was a 5xx
  kc logs -n "$ns" deploy/"$release" --tail=-1 > "$work/server.log"
  matching -E 'ERROR|WARN|panicked' "$work/server.log" > "$work/report/server-$1.log"
}
# matching: grep, where no match is no error, and an error is one.
matching() {
  local code=0
  grep "$@" || code=$?
  [ "$code" -le 1 ] || die "grep could not read its files (exit $code)"
}

rc=0
worst() { # $1 an exit code: 2 stays over 1, and 1 over 0
  case "$1" in 0) ;; 1) [ "$rc" = 2 ] || rc=1 ;; *) rc=2 ;; esac
}
# stage NAME MINUTES. NAME is none, a caller, or deep or last. After MINUTES it
# gets the signal of Ctrl-C, on which Schemathesis writes its report and ends;
# the report then says that it is not complete. The sum of the minutes, the
# tokens (api_seed.rs) and the limit of the CI job go together.
# What Schemathesis prints can hold an answer of the server, so it goes to the
# report, and is shown after the search below.
stage() {
  local code=0
  step "Schemathesis: $1 (at most $2 minutes)"
  # shellcheck disable=SC2016 # sh in the Pod expands them
  in_pod sh -euc '
    export API_STAGE="$1"
    case "$1" in reader|admin) API_TOKEN="$(cat "/tokens/$1")"; export API_TOKEN ;; esac
    python /kit/run.py config "$1" > "/work/$1.toml"
    code=0
    timeout -s INT -k 60 "$5" schemathesis --config-file "/work/$1.toml" run /work/openapi.json \
      --url "http://$2" --no-color --seed "$3" --generation-database none \
      --phases coverage,fuzzing --max-examples 20 \
      --baseline /work/known-failures.json ${4:+--baseline-update} \
      --report json --report-json-path "/work/report/$1.json" || code=$?
    echo "schemathesis ended with $code"
    python /kit/run.py verdict "$1"
  ' sh "$1" "$server_ip" "$seed" "${SCARAB_API_RECORD:+update}" "$(($2 * 60))" > "$work/report/$1.txt" 2>&1 || code=$?
  case "$code" in
    0|1) ;;
    *) echo "    not all of it was tested; the end of its output, below, says why" ;;
  esac
  worst "$code"
  if [ "$(pods_now)" != "$proved" ]; then
    echo "    a Pod was replaced during this stage, so what it tested, and under which policy, is not known"
    worst 2
    prove
  fi
}

step "login on, role api"
restart "$work/login.json"
# shellcheck disable=SC2016 # sh in the Pod expands them
in_pod sh -euc '
  mkdir /work/report
  cp /kit/known-failures.json /work/
  python -I -c "import sys, urllib.request; sys.stdout.buffer.write(urllib.request.urlopen(sys.argv[1], timeout=10).read())" \
    "http://$1/openapi.json" > /work/openapi.json' sh "$server_ip"
# Before the callers and after them: a token may end in between.
in_pod env API_HOST="$server_ip" python /kit/run.py signed-in || die "the callers are not signed in"
step "the sweep: without a good credential, and as a Reader"
code=0
in_pod env API_HOST="$server_ip" python /kit/run.py sweep > "$work/report/sweep.txt" 2>&1 || code=$?
worst "$code"
# It prints routes and statuses, and no answer of the server.
cat "$work/report/sweep.txt"
stage none 3
stage reader 12
stage admin 12
in_pod env API_HOST="$server_ip" python /kit/run.py signed-in \
  || { echo "    a caller's token stopped working during the run"; worst 2; }
server_log login

step "no login, role api"
restart "$work/open.json"
stage deep 12
stage last 6
server_log open
code=0
in_pod python /kit/run.py answered > "$work/report/answered.txt" 2>&1 || code=$?
worst "$code"

# --- 6. the report ------------------------------------------------------------------------
in_pod tar -C /work/report -cf - . | tar -C "$work/report" -xf -
[ -z "${SCARAB_API_RECORD:-}" ] || in_pod cat /work/known-failures.json > "$work/report/known-failures.json"
step "searching the report for credentials"
for token in "$work"/seed/tokens/*; do cat "$token"; echo; done > "$work/patterns"
{ cat "$work/client-secret"; echo; } >> "$work/patterns"
found="$(matching -rlF -f "$work/patterns" "$work/report")"
found="$found$(matching -rlE '(scarab_(pat|sat|oat|ort|dch)_|whsec_)[A-Za-z0-9]{16}' "$work/report")"
if [ -n "$found" ]; then
  printf '%s\n' "${found//"$work"\//}"
  die "these files hold a credential, so the report is not kept: an operation that answers one belongs to the class \`sweep\`"
fi
"$tools/betterleaks" dir "$work/report" --no-banner --no-color --redact --config "$repo_root/.betterleaks.toml" \
  || die "Betterleaks found a credential in the report, or could not search it, so it is not kept"

rm -rf "$report"
mkdir -p "$(dirname "$report")"
mv "$work/report" "$report"
chmod -R u+rwX,go+rX "$report"
for caller in none reader admin deep last; do
  echo "---- $caller ----"
  tail -n 15 "$report/$caller.txt"
done
cat "$report/answered.txt"
tested=1
step "report: $report (the seed was $seed)"
case "$rc" in
  0) echo "PASS: no failure that is not in deploy/kind/api-test/known-failures.json" ;;
  1) echo "FAIL: read the failures in the report; fix each, or accept it with a reason (deploy/kind/README.md)" ;;
  *) echo "NOT TESTED: a part of the run did not finish" ;;
esac
exit "$rc"
