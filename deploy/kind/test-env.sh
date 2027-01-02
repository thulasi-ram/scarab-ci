# Helpers deploy/kind/e2e.sh (`just test e2e`) and deploy/kind/forgejo.sh source
# after deploy/kind/lib.sh. The tests run on the
# host and drive the release in the kind cluster; these give them what the
# host cannot reach on its own.
#
#   forward SVC PORT   kubectl port-forward of svc/SVC:PORT in namespace $ns to
#                      a free loopback port, through kc (the stack's own
#                      kubeconfig); sets fwd_port. stop_forwards ends them all,
#                      and the probe listener below; the recipes call it from
#                      their EXIT trap.
#   forward_http SVC PORT PATH [SECS]
#                      forward, then wait until GET PATH through it answers
#                      2xx, for SECS (60 by default). A port-forward that
#                      exits meanwhile is started again on the same port; on
#                      failure its output is printed.
#   probe_pod_host     the host name or address a Pod reaches the host at, for
#                      a test that is itself a server (a fake forge, a results
#                      listener); sets pod_host.
#   read_step_ns       the namespace the release launches step Pods into, as
#                      the running server is configured (its ConfigMap's
#                      SCARAB_NAMESPACE, the chart's `<release ns>-steps` by
#                      default); sets step_ns. Never guessed: a harness that
#                      looks for step Pods in the wrong namespace finds none.
#   fresh_depot_counts restart the Depot when it has already counted a read
#                      outside its token's roots (the control of an earlier
#                      `depot-authz` gate leaves one). The Depot logs only the
#                      1st, 101st, ... of a process, so without this the gate
#                      could count such a read and not say whose it was.
# shellcheck shell=bash

fwd_pids=""

free_port() {
  python3 -I -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])'
}

# Start a port-forward of svc/$1:$2 on $fwd_port, its output appended to $3,
# and wait until kubectl prints `Forwarding from`: its listener is open. Sets
# fwd_pid. Returns 1 when the process exits first or nothing is printed in
# 15 s. Waiting on the line rather than connecting to the port matters: a
# connection opens a stream to the Pod, and kubectl can exit when that stream
# fails, as it may while the Pod's server is still starting (git-bug 68dc9de).
forward_open() { # $1 Service name, $2 its port, $3 log
  local from
  from=$(($(wc -l <"$3") + 1))
  kc port-forward -n "$ns" "svc/$1" "$fwd_port:$2" --address 127.0.0.1 >>"$3" 2>&1 9>&- &
  fwd_pid=$!
  fwd_pids="$fwd_pids $fwd_pid"
  for _ in $(seq 1 30); do
    tail -n +"$from" "$3" | grep -q '^Forwarding from' && return 0
    kill -0 "$fwd_pid" 2>/dev/null || return 1
    sleep 0.5
  done
  return 1
}

forward() { # $1 Service name, $2 its port
  local log
  fwd_port="$(free_port)"
  log="$kind_dir/.state/forward-$1.log"
  : >"$log"
  forward_open "$1" "$2" "$log" && return 0
  cat "$log" >&2
  die "the port-forward to svc/$1:$2 did not open 127.0.0.1:$fwd_port"
}

forward_http() { # $1 Service name, $2 its port, $3 path, $4 seconds (default 60)
  local log secs="${4:-60}" deadline
  forward "$1" "$2"
  log="$kind_dir/.state/forward-$1.log"
  deadline=$((SECONDS + secs))
  while :; do
    curl -sf -m 5 -o /dev/null "http://127.0.0.1:$fwd_port$3" && return 0
    [ "$SECONDS" -lt "$deadline" ] || break
    if ! kill -0 "$fwd_pid" 2>/dev/null; then
      echo "---- the port-forward exited; starting it again ----" >>"$log"
      forward_open "$1" "$2" "$log" || true
    fi
    sleep 1
  done
  echo "---- the port-forward's output ----" >&2
  cat "$log" >&2
  die "svc/$1:$2 did not answer $3 through 127.0.0.1:$fwd_port in ${secs}s"
}

read_step_ns() {
  step_ns="$(kc get configmap "$release" -n "$ns" -o jsonpath='{.data.SCARAB_NAMESPACE}')"
  [ -n "$step_ns" ] || die "configmap $release in $ns has no SCARAB_NAMESPACE: the step namespace is unknown"
}

fresh_depot_counts() {
  local pod n
  for pod in $(kc get pods -n "$ns" -l "app.kubernetes.io/component=workspace,app.kubernetes.io/instance=$release" -o name); do
    n="$(kc get --raw "/api/v1/namespaces/$ns/pods/${pod#pod/}:8080/proxy/metrics" \
      | awk '/^scarab_depot_blob_authz_would_deny_total[{]/ { n += $2 } END { print n + 0 }')"
    [ "$n" = 0 ] && continue
    echo "==> ${pod#pod/} has already counted $n read(s) outside their token's roots; restarting the Depot"
    kc rollout restart statefulset/"$release-workspace" -n "$ns" >/dev/null
    kc rollout status statefulset/"$release-workspace" -n "$ns" --timeout=180s
    return 0
  done
}

stop_forwards() {
  local p
  for p in $fwd_pids; do kill "$p" 2>/dev/null || true; done
  fwd_pids=""
}

# A Pod cannot reach the host at 127.0.0.1. On Linux the kind network's
# gateway is a host address; on macOS docker runs in a VM, the gateway is the
# VM's, and the host is `host.docker.internal`. Rather than guess per
# platform, a one-shot listener on the host is asked for from a real Pod and
# the first candidate that answers wins. The listener binds 0.0.0.0 for the
# few seconds of the probe; the tests' own listeners do the same. The Pod also
# reports the IPv4 address the winner resolved to (`pod_host_ip`): a name such
# as host.docker.internal resolves only inside the cluster, and a NetworkPolicy
# ipBlock needs the address.
probe_pod_host() {
  local port pid cands gw pod phase
  port="$(free_port)"
  python3 -I -c '
import http.server, sys
class H(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200); self.end_headers(); self.wfile.write(b"ok")
    def log_message(self, *a):
        pass
http.server.HTTPServer(("0.0.0.0", int(sys.argv[1])), H).serve_forever()
' "$port" 9>&- &
  pid=$!
  # Killed by stop_forwards too, so a probe that dies (no candidate answers,
  # `kc run` fails under set -e) does not leave it serving on 0.0.0.0.
  fwd_pids="$fwd_pids $pid"
  cands="host.docker.internal"
  for gw in $(docker network inspect kind -f '{{range .IPAM.Config}}{{.Gateway}} {{end}}' 2>/dev/null || true); do
    case "$gw" in *:*|'') ;; *) cands="$cands $gw" ;; esac
  done
  cands="$cands host.lima.internal"
  pod="pod-host-probe-$$"
  kc delete pod "$pod" -n "$ns" --ignore-not-found >/dev/null 2>&1 || true
  kc run "$pod" -n "$ns" --image=busybox:1.36 --restart=Never --command -- sh -c \
    "for h in $cands; do if wget -q -T 4 -O /dev/null http://\$h:$port/; then echo POD_HOST=\$h; echo POD_HOST_IP=\$(nslookup \$h 2>/dev/null | awk '/^Name:/{n=1} n && /^Address/ && \$NF ~ /^[0-9]+[.][0-9]+[.][0-9]+[.][0-9]+\$/ {print \$NF; exit}'); exit 0; fi; done; echo POD_HOST=none" \
    >/dev/null
  for _ in $(seq 1 60); do
    phase="$(kc get pod "$pod" -n "$ns" -o jsonpath='{.status.phase}' 2>/dev/null || true)"
    case "$phase" in Succeeded|Failed) break ;; esac
    sleep 1
  done
  pod_host="$(kc logs "$pod" -n "$ns" 2>/dev/null | sed -n 's/^POD_HOST=//p' | tr -d '\r' | head -n 1 || true)"
  pod_host_ip="$(kc logs "$pod" -n "$ns" 2>/dev/null | sed -n 's/^POD_HOST_IP=//p' | tr -d '\r' | head -n 1 || true)"
  # An address needs no resolving.
  case "$pod_host" in *[!0-9.]*|'') ;; *) pod_host_ip="$pod_host" ;; esac
  kc delete pod "$pod" -n "$ns" --ignore-not-found --wait=false >/dev/null 2>&1 || true
  kill "$pid" 2>/dev/null || true
  case "$pod_host" in
    ''|none) die "no host address a Pod can reach was found (tried: $cands; probe Pod phase: ${phase:-none})" ;;
  esac
}
