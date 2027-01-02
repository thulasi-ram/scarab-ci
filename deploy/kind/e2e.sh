#!/usr/bin/env bash
# `just test e2e [filter | part=<a|b|c>]`: every live suite against the kind release in its
# e2e mode (own database `scarab_e2e`, bucket `scarab-e2e`, plugins on, TLS in
# front of the in-cluster Forgejo). The test binaries run on the
# host; test-env.sh gives them port-forwards and the address a Pod reaches the
# host at.
#
# e2e-passes.sh has the passes as a table: their order, and the part each is in.
# CI runs the parts beside one another on a pull request, each in its own
# cluster; here and in the weekly run everything runs in one cluster. What only
# one cluster covers: restore copies what eight passes left, crash_resume
# restarts a server with the whole run's history, and signed-in comes after a
# kubelet restart.
#   e2e.sh part=b     the passes of part b, and the depot-authz gates
#   e2e.sh --list     every pass and its parts; starts nothing
# SCARAB_E2E_RECORD=<file>: each pass that passed is written there with the
# number of tests its output shows, and one that shows none has failed
# (scripts/e2e_parts.py reads it).
#
# The binaries of the release are built first. Then the cluster comes up while
# the CLI and the test binaries are built beside it; a failed build stops the run
# once the cluster is up, with its output.
#
# Passes, in order (each nextest pass takes the optional nextest filter):
#   1. crates/scarab-e2e, all but crash_resume, file_inputs and the Forgejo
#      cases
#   2. file_inputs, one test at a time: every case runs as the one
#      dev-insecure person, who may hold one file upload or file dispatch on
#      the server at a time, so two cases at once refuse each other
#   3. the Forgejo adapter against the real Forgejo (scarab-forge-forgejo live)
#   4. Forgejo onboarding through the server (one test at a time: each one
#      reclaims the Forgejo connection first)
#   5. the forge_token cases, over https
#   6. the executor's and the plugin runtime's live cluster suites, in
#      namespace scarab-kube-tests (the test process stands in for the
#      control plane, so it gets the Depot, its bucket and its token secret)
#   7. the published Argo CD plugin, pinned by digest, against a fake Argo
#      CD in the cluster (plugin-verify.sh, ADR-0072). Not nextest: it runs
#      when there is no filter or the filter is part of its name,
#      `plugin-argocd`. It is a child process with its own EXIT trap, which
#      deletes the fake Argo CD and stops its port-forwards however the pass
#      ends.
#   8. the browser cases: Playwright on Chromium against the web UI the release
#      serves (ui/scarab-web-ui/e2e-live). Runs when there is no filter or the
#      filter is part of its name, `web-ui`
#   9. a backup and a restore (restore.sh): a dump of the e2e database and a copy
#      of the bucket, started as a second release `scarab-restore` beside this
#      one. A child process, like pass 7, which removes all of it however it
#      ends; runs when there is no filter or the filter is part of its name,
#      `restore`
#  10. crash_resume, alone, one test at a time in name order: it
#      kills the server every case talks to, and restarts the kubelet and
#      containerd on the node
#  11. the cases that need a person (signed-in.sh): the release with login
#      turned on through the in-cluster Forgejo, then back on its e2e values.
#      It rolls the server twice, which would break the other passes'
#      port-forwards, so it comes after them and after the gate below. A
#      child process, like pass 7; runs when there is no filter or the filter
#      is part of its name, `signed-in`
#
# Around them, the depot-authz gate (crates/scarab-e2e/tests/depot_authz.rs):
# no Step may read a blob its workspace token does not cover, which the
# Depot counts in both modes of `workspace.blobAuthz` and refuses in
# `enforce`. It reads the Depot's counters before pass 1, after pass 8 and
# after pass 10, and then makes one such read itself, which must be counted.
# A failure names the Run, the Step and the blob. It runs when there is no
# filter or the filter is part of its name: `just test e2e depot-authz` runs
# it alone, over its own Run.
#
# At the start and before each pass, the finished step Pods of Runs that have
# ended are deleted (clear_finished_step_pods in lib.sh, git-bug b152f93):
# kind's network plugin can apply a finished Pod's policies to a new Pod that
# got its address, and the plugin runtime's cases and the Argo CD plugin's
# isolation check then fail. Once a pass has failed, every Failed Pod stays for
# whoever looks at it.
#
# All passes run; the exit code is non-zero when any failed. Zero
# auto-retries: a red run is a real bug, not flake to mask. The release stays
# in e2e mode afterwards (`just stack up` switches back).
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
root="$(cd "$here/../.." && pwd)"
part=all
filter=""
case "${1:-}" in
  part=*) part="${1#part=}" ;;
  *) filter="${1:-}" ;;
esac
cd "$root"

# shellcheck source=deploy/kind/lib.sh
. "$here/lib.sh"
# shellcheck source=deploy/kind/test-env.sh
. "$here/test-env.sh"
# shellcheck source=deploy/kind/e2e-passes.sh
. "$here/e2e-passes.sh"
rows="$(passes_of "$part")" || exit 1
if [ "$filter" = --list ]; then
  awk '{ print $1, $2 }' <<<"$rows"
  exit 0
fi
record="${SCARAB_E2E_RECORD:-}"
[ -z "$record" ] || : >"$record"
tns="${SCARAB_TEST_KUBE_NS:-scarab-kube-tests}"
# Cluster calls run in subshells: kc exits when the cluster is gone, and that
# must not replace the exit code being reported.
build_pid=""
cleanup() {
  local code=$?
  stop_forwards
  # Its own process group (below), so cargo and rustc end with it.
  [ -z "$build_pid" ] || kill -TERM -- "-$build_pid" 2>/dev/null || true
  if [ "$code" -ne 0 ]; then
    echo "==> scarab-server log (a step or pass failed):"
    ( kc logs -n "$ns" deploy/"$release" --tail 200 ) || true
  fi
  # A failed case can leave its step Pod running, and a running step Pod
  # blocks the next mode switch. The grace is the server's own for a cancel; a
  # Pod with a workspace would otherwise get 600 s (chaos.sh, git-bug 12269e7).
  ( kc delete pods -n "$tns" -l scarab.io/run --grace-period=30 --ignore-not-found --wait=false >/dev/null 2>&1 ) || true
  exit "$code"
}
trap cleanup EXIT
# Ctrl-C or a kill must still reach cleanup.
trap 'exit 130' INT
trap 'exit 143' TERM

# Plugins on for the Argo CD pass, which installs the published plugin by
# digest (deploy/kind/plugins/argocd.env). Set for the whole run, so the pass
# needs no second helm upgrade, which would roll the Pods under the other
# passes' port-forwards.
mkdir -p "$here/.state"
plugin_values="$here/.state/e2e-plugin-values.json"
cat > "$plugin_values" <<EOF
{"plugins": {"enabled": true, "trustedPublishers": ["ghcr.io/scarab-ci/plugin-mcp"]}}
EOF
# The release's binaries first: a second cargo would wait for this one's lock.
SCARAB_KIND_BUILD_ONLY=1 bash "$here/up.sh" e2e
build_log="$here/.state/e2e-build.log"
echo "==> building the CLI and the test binaries while the cluster starts (deploy/kind/.state/e2e-build.log)"
set -m
build_tests "$part" >"$build_log" 2>&1 </dev/null &
build_pid=$!
set +m
SCARAB_KIND_SKIP_BUILD=1 SCARAB_KIND_EXTRA_VALUES="$plugin_values" bash "$here/up.sh" e2e
scarab_addr
rc=0
clear_finished_pods() {
  local phase phases="Succeeded Failed"
  if [ "$rc" -eq 0 ]; then
    clear_finished_step_pods scarab_e2e
  else
    phases="Succeeded"
    clear_finished_step_pods scarab_e2e keep-failed
  fi
  # The cluster suites make the step Pods in $tns themselves, for Runs that no
  # database holds, and nothing else uses the namespace: every finished one
  # can go. It is not there yet on a first run.
  for phase in $phases; do
    ( kc delete pods -n "$tns" -l scarab.io/run --field-selector="status.phase=$phase" \
        --ignore-not-found --timeout=120s >/dev/null ) \
      || echo "warning: could not delete the $phase step Pods in namespace $tns" >&2
  done
}
clear_finished_pods
# Before the port-forwards below, which a restart would break.
fresh_depot_counts

# --- the cluster suites' namespace, images and registry -----------------------
kc create namespace "$tns" --dry-run=client -o yaml | kc apply -f - >/dev/null
# A Pod created before the namespace's `default` ServiceAccount exists is refused.
for _ in $(seq 1 30); do kc get serviceaccount default -n "$tns" >/dev/null 2>&1 && break; sleep 1; done
# The service image the uid-pinned-service case runs (git-bug 908f534), loaded
# so the node never pulls it (lib.sh's pull_image and load_image).
pull_image postgres:16
load_image postgres:16
# A second, clean sysfs mount on the node, so it starts Pods with
# `hostUsers: false` (a_dockerfile_reads_a_mounted_build_secret_and_no_other).
# kind bind-mounts files over the node's /sys, and the kernel lets a user
# namespace mount sysfs only when some sysfs mount has nothing over it
# (deploy/kind/buildkit-sandbox.sh has the measured error). The release still
# builds with the process sandbox off.
docker exec "$node" sh -c \
  'mountpoint -q /run/scarab-sysfs || { mkdir -p /run/scarab-sysfs && mount -t sysfs sysfs /run/scarab-sysfs; }'
# The plain-HTTP registry the build library case
# (the_build_library_builds_and_pushes_to_a_local_registry) pushes to, with
# its `insecure_push` input, and then reads the tag list of, from inside the
# cluster.
echo "==> ensuring an in-cluster registry in namespace $tns"
kc apply -n "$tns" -f - >/dev/null <<EOF
apiVersion: apps/v1
kind: Deployment
metadata:
  name: registry
spec:
  replicas: 1
  selector:
    matchLabels: { app: registry }
  template:
    metadata:
      labels: { app: registry }
    spec:
      containers:
        - name: registry
          image: registry:2
          ports:
            - containerPort: 5000
---
apiVersion: v1
kind: Service
metadata:
  name: registry
spec:
  selector: { app: registry }
  ports:
    - port: 5000
      targetPort: 5000
EOF
kc rollout status deployment/registry -n "$tns" --timeout=180s

# --- the build that ran beside all that ---------------------------------------
waited=$SECONDS
said=$SECONDS
while kill -0 "$build_pid" 2>/dev/null; do
  sleep 1
  if [ $((SECONDS - said)) -ge 60 ]; then
    said=$SECONDS
    echo "    waiting for the build of the CLI and the test binaries ($((SECONDS - waited)) s); the last line of its output:"
    tail -n 1 "$build_log"
  fi
done
if wait "$build_pid"; then
  build_pid=""
  grep Finished "$build_log" || true
  echo "==> the CLI and the test binaries are built (waited $((SECONDS - waited)) s for them)"
else
  build_pid=""
  cat "$build_log" >&2
  die "the CLI or a test binary did not build (the output is above)"
fi
target="$(cargo_target_dir)"

# --- what the host cannot reach on its own -----------------------------------
forward scarab-postgres 5432; pg_port="$fwd_port"
forward scarab-forgejo 3000; forgejo_port="$fwd_port"
forward "$release-workspace" 80; ws_port="$fwd_port"
forward scarab-minio 9000; s3_port="$fwd_port"
# A fake forge (happy_path), the Forgejo adapter's capture listener and the
# results listener are servers on the host that Pods call.
probe_pod_host

# --- env --------------------------------------------------------------------
set -a
# shellcheck disable=SC1091
. "$kind_dir/.state/forgejo.env"
set +a
export SCARAB_TEST_FORGEJO_URL="http://127.0.0.1:$forgejo_port"
export SCARAB_TEST_FORGEJO_CALLBACK_HOST="$pod_host"
# forgejo.env (above) also carries SCARAB_TEST_CLONE_SOURCE and _HASH: the
# clone library libs.sh installed from the in-cluster Forgejo.

export SCARAB_E2E=1
export SCARAB_E2E_URL="$base"
export SCARAB_E2E_DATABASE_URL="postgres://scarab:scarab@127.0.0.1:$pg_port/scarab_e2e"
export SCARAB_E2E_CLI_BIN="$target/debug/scarab"
export SCARAB_E2E_KUBECONFIG="$kubeconfig"
export SCARAB_E2E_NAMESPACE="$ns"
# Where the release launches step Pods (and their per-Pod Secrets): read from
# the server's ConfigMap, not assumed.
read_step_ns
export SCARAB_E2E_STEP_NAMESPACE="$step_ns"
export SCARAB_E2E_KIND_NODE="$node"
export SCARAB_E2E_POD_HOST="$pod_host"
# The same host as an IPv4 address, as the Pod resolved it ("" if it did not):
# what a NetworkPolicy ipBlock names.
export SCARAB_E2E_POD_HOST_IP="${pod_host_ip:-}"

export KUBECONFIG="$kubeconfig"
export SCARAB_TEST_KUBE=1
export SCARAB_TEST_KUBE_NS="$tns"
export SCARAB_TEST_WORKSPACE_URL="http://127.0.0.1:$ws_port"
export SCARAB_TEST_WORKSPACE_POD_URL="http://$release-workspace.$ns.svc"
SCARAB_TEST_WORKSPACE_SECRET="$(cat "$kind_dir/.state/workspace-token-secret")"
export SCARAB_TEST_WORKSPACE_SECRET
export SCARAB_TEST_WSFETCH_IMAGE=scarab-wsfetch:dev
# The clone image the pinned clone library runs, by digest (pulled by the node).
SCARAB_TEST_CLONE_IMAGE="$(clone_image)"
export SCARAB_TEST_CLONE_IMAGE
export SCARAB_TEST_SIDECAR_IMAGE=scarab-results-sidecar:dev
export SCARAB_TEST_REGISTRY="registry.$tns.svc.cluster.local:5000"
export SCARAB_TEST_HOST_IP="$pod_host"
# The step Pod admission policy case (git-bug 07f0de3) creates Pods as the
# server's ServiceAccount in the release's step namespace (the chart's
# `<release namespace>-steps`), and the chart names the ServiceAccount after
# the release.
export SCARAB_TEST_STEP_NAMESPACE="$step_ns"
export SCARAB_TEST_SERVER_USER="system:serviceaccount:$ns:$release"
# The Depot's cold store: the e2e mode's bucket, through the port-forward.
export SCARAB_S3_BUCKET=scarab-e2e
export SCARAB_S3_ENDPOINT="http://127.0.0.1:$s3_port"
export SCARAB_S3_REGION=us-east-1
export SCARAB_S3_ACCESS_KEY=scarab
export SCARAB_S3_SECRET_KEY=scarabsecret
# The clone cases fetch THIS repo at a SHA that must exist ON THE FORGE, so the
# default is origin/main and not HEAD (which may be unpushed). CI passes the
# commit it checked out.
if [ -z "${SCARAB_TEST_CLONE_SHA:-}" ]; then
  SCARAB_TEST_CLONE_SHA="$(git rev-parse origin/main)" || die "set SCARAB_TEST_CLONE_SHA (no origin/main here)"
fi
export SCARAB_TEST_CLONE_SHA
SCARAB_TEST_CLONE_TOKEN="${SCARAB_TEST_CLONE_TOKEN:-$(gh auth token 2>/dev/null || true)}"
export SCARAB_TEST_CLONE_TOKEN

echo "==> e2e against $base (Pods reach the host at $pod_host; Forgejo via 127.0.0.1:$forgejo_port and $SCARAB_TEST_FORGEJO_HTTPS_URL)"
pass_failed() { # $1 name, $2 its exit code
  rc="$2"
  echo "==> pass FAILED: $1"
  # Now, not only at the end: a later pass replaces the server, and its log.
  echo "==> scarab-server warnings (pass $1 failed):"
  ( kc logs -n "$ns" deploy/"$release" --tail 20000 | grep -E '"level":"(WARN|ERROR)"' | tail -n 100 ) || true
}
export SCARAB_E2E_DEPOT_AUTHZ="$here/.state/e2e-depot-authz.json"
rm -f "$SCARAB_E2E_DEPOT_AUTHZ"

# A pass with no test in it is a mistake, unless a filter left it none.
no_tests=fail
[ -z "$filter" ] || no_tests=pass
suite() { # a nextest pass: the selection of its row ($sel), and these arguments
  # shellcheck disable=SC2086 # the selection is several words
  cargo nextest run --no-fail-fast --no-tests="$no_tests" $sel "$@" ${filter:+"$filter"}
}
# One test of the depot-authz gate, by its exact name. --no-tests=fail: a gate
# test that was renamed must not vanish.
gate() { # $1 the test's name
  # shellcheck disable=SC2086 # the selection is several words
  cargo nextest run --no-capture --no-tests=fail $sel --run-ignored all -E "test(=$1)"
}
# The UI's tests need its node_modules and a Chromium (the first run downloads
# it, as `just test ui` does).
web_ui() {
  local ui="$root/ui/scarab-web-ui"
  command -v npm >/dev/null 2>&1 || { echo "error: 'npm' not found on PATH" >&2; return 1; }
  [ -d "$ui/node_modules" ] || npm --prefix "$ui" ci || return 1
  ( cd "$ui" && npx playwright install chromium ) || return 1
  # The passes above reclaim every connection to the in-cluster Forgejo.
  SCARAB_E2E_UI_CONNECTION="$(bash "$here/libs.sh" connection "$SCARAB_E2E_UI_ORG")" || return 1
  export SCARAB_E2E_UI_CONNECTION
  npm --prefix "$ui" run test:e2e-live -- runs.spec.ts
}
# What each pass of the table runs.
run_pass() { # $1 name, $2 its selection
  local sel="$2"
  case "$1" in
    depot-authz-before) gate the_counters_before_the_suite ;;
    depot-authz-reads) gate no_read_fell_outside_its_token ;;
    depot-authz-control) gate no_read_fell_outside_its_token_and_a_foreign_one_is_counted ;;
    e2e) suite -E 'not (binary(crash_resume) | binary(depot_authz) | binary(file_inputs) | binary(forgejo_onboarding) | binary(forgejo_https) | binary(restore))' ;;
    # --test-threads 1: the cases are one person, who may hold one file slot on
    # the server at a time (the upload endpoint's per-person limit).
    file-inputs) suite --test-threads 1 ;;
    # --test-threads 1: the hook test and the compare test both commit to main of
    # SCARAB_TEST_FORGEJO_HOOK_REPO, and Forgejo rejects the second of two
    # concurrent commits ("incorrect old value provided").
    forgejo-adapter) suite --test-threads 1 ;;
    forgejo-onboarding|forgejo-https) suite --run-ignored all --test-threads 1 ;;
    cluster) suite --run-ignored all ;;
    plugin-argocd) bash "$here/plugin-verify.sh" ;;
    web-ui) web_ui ;;
    restore) bash "$here/restore.sh" ;;
    # --success-output: the log cases print how long the Step still had to print
    # when the fault was over, which says how short that log may become.
    crash_resume) suite --test-threads 1 --success-output immediate ;;
    signed-in) bash "$here/signed-in.sh" ;;
    *) echo "error: e2e.sh does not know how to run the pass $1" >&2; return 1 ;;
  esac
}
# run_recorded: run_pass, and with SCARAB_E2E_RECORD count the tests in its output.
run_recorded() { # $1 name, $2 its selection
  local log="$here/.state/e2e-pass.log" count
  [ -n "$record" ] || { run_pass "$1" "$2"; return; }
  run_pass "$1" "$2" 2>&1 | tee "$log" || return
  count="$(python3 -I "$root/scripts/e2e_parts.py" count "$log")" || return 1
  [ "$count" -gt 0 ] || { echo "error: the output of the pass $1 shows no test that ran" >&2; return 1; }
  echo "$1=$count" >>"$record"
}

for row in "${e2e_passes[@]}"; do
  read -r name parts selection <<<"$row"
  case "$part:$parts" in all:*) ;; *) case "$parts" in *"$part"*) ;; *) continue ;; esac ;; esac
  # A nextest pass hands the filter to nextest; the others are run or not.
  case "$name" in
    depot-authz-*) whole_name=depot-authz ;;
    plugin-argocd|web-ui|restore|signed-in) whole_name="$name" ;;
    *) whole_name="" ;;
  esac
  if [ -n "$whole_name" ] && [[ "$whole_name" != *"$filter"* ]]; then
    echo "==> pass: $name skipped (the filter '$filter' is not part of '$whole_name')"
    continue
  fi
  echo "==> pass: $name"
  [ "$whole_name" = depot-authz ] || clear_finished_pods
  run_recorded "$name" "$selection" || pass_failed "$name" $?
done
exit "$rc"
