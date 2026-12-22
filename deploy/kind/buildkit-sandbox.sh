#!/usr/bin/env bash
# Whether rootless BuildKit runs with its process sandbox in a user-namespaced
# Pod on the kind node, and what a Dockerfile RUN then sees in /proc (git-bug
# dfa1b5f, 6f54105): `just test buildkit-sandbox`.
#
# Against the kind stack's cluster through its own kubeconfig (kc). When this
# checkout has no deploy/kind/.kubeconfig, it is exported from the running kind
# cluster the way up.sh does; the stack itself is not touched. The script:
#   - creates the namespace scarab-buildkit-probe (deleted first if a run that
#     did not finish left it) with a ConfigMap holding the probe script, the
#     Dockerfile and a replacement /etc/subuid;
#   - for every variant below, and for one Pod that is restricted-compliant
#     apart from hostUsers: false + procMount: Unmasked, sends a dry-run create
#     with the namespace's Pod Security enforce level at restricted, baseline
#     and privileged, and prints each answer;
#   - runs each variant at the lowest level that admitted it, reads back the
#     fields the API server stored, and prints the Pod's log or, when it did
#     not run, its waiting state and events.
#
# Each Pod runs the build library's BuildKit image (the digest in
# crates/scarab-testkit/fixtures/libraries/build.yaml) as the executor runs a
# `rootless-buildkit` sandbox (crates/scarab-executor-k8s/src/pod/process_sandbox.rs,
# sandbox_security_context and the AppArmor annotation). The build is
# `FROM scratch` + a busybox copied from the image, so nothing is pulled; its
# one RUN prints `ls /proc`, /proc/1/cmdline and the cmdline of every pid it
# can see. Variants:
#   a                today: --oci-worker-no-process-sandbox, host user namespace
#   b                hostUsers: false + procMount: Unmasked, no flag
#   b-subuid         b with /etc/subuid and /etc/subgid replaced by a range
#                    inside the Pod's 65536 ids (the image's 100000:65536 is
#                    outside it)
#   b-subuid-seccomp-default   b-subuid with seccomp RuntimeDefault
#   b-subuid-apparmor-default  b-subuid without the AppArmor annotation
#   b-subuid-confined          b-subuid with seccomp RuntimeDefault and no
#                              AppArmor annotation (what baseline admits)
#   executor         the Pod the executor makes with the process sandbox on
#                    (crates/scarab-executor-k8s/src/pod/process_sandbox.rs,
#                    with_buildkit_process_sandbox): b-subuid, with the
#                    subordinate ids read from a Pod annotation through a
#                    downward API volume instead of the ConfigMap, and the
#                    executor's two ranges (1000:1:999, 1000:1001:64535) where
#                    the b-subuid variants keep the one range user:1001:64535
#                    measured on 2026-12-03
#   userns-only      hostUsers: false and nothing else (seccomp RuntimeDefault,
#                    no procMount, no AppArmor annotation, the flag kept): the
#                    cluster's own user-namespace support, without BuildKit's
#                    needs
#
# `just test buildkit-sandbox <variant>...` runs only the named variants.
# A Pod still not started after two minutes is reported with `kubectl
# describe` and the kind node's kubelet and containerd log lines for it.
#
# Measured 2026-12-01 (kind node: containerd 2.3.1, kernel 6.8, Kubernetes
# 1.36.1): `a` builds and its RUN sees every outer process. Every Pod with
# hostUsers: false, userns-only included, never starts: runc cannot mount
# sysfs for the Pod sandbox ("error mounting "sysfs" to rootfs at "/sys": ...
# operation not permitted"), so the b variants say nothing about BuildKit on
# this cluster. The likely cause is the kind node itself: its /sys has files
# bind-mounted over it (/sys/devices/virtual/dmi/id/product_{name,uuid}), and
# the kernel refuses a fresh sysfs mount in a user namespace unless sysfs is
# mounted somewhere with nothing over it. `just test e2e` makes such a mount
# (/run/scarab-sysfs, deploy/kind/e2e.sh), and it stays until the node restarts:
# on a node that has it, Pods with hostUsers: false can start and the variants
# measure something else than the results above. `docker exec <node> mountpoint
# /run/scarab-sysfs` tells which node this is.
#
# Output: stdout, and deploy/kind/.state/buildkit-sandbox/ (one file per
# variant). Deletes the namespace on exit; nothing else in the cluster changes.
# No probe Pod carries scarab.io/run, so the stack's mode switch does not count
# them.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=deploy/kind/lib.sh
. "$here/lib.sh"

need kubectl; need kind; need docker

pns=scarab-buildkit-probe
out="$here/.state/buildkit-sandbox"
mkdir -p "$out"

if [ ! -f "$kubeconfig" ]; then
  kind get clusters 2>/dev/null | grep -qx "$cluster" || die "kind cluster '$cluster' is not running ('just stack up')"
  echo "==> exporting the kubeconfig of kind cluster '$cluster' to deploy/kind/.kubeconfig"
  kind export kubeconfig --name "$cluster" --kubeconfig "$kubeconfig" >/dev/null
  chmod 600 "$kubeconfig"
fi
verify_kubeconfig

image="$(sed -nE 's/^[[:space:]]*image:[[:space:]]*(moby\/buildkit:rootless@sha256:[0-9a-f]{64})$/\1/p' "$libraries_dir/build.yaml")"
[ "$(printf '%s\n' "$image" | grep -c .)" = 1 ] || die "$libraries_dir/build.yaml: expected one moby/buildkit:rootless image line"
flag="$(sed -nE 's/^[[:space:]]*- \[BUILDKITD_FLAGS, (.*)\]$/\1/p' "$libraries_dir/build.yaml")"
[ "$flag" = --oci-worker-no-process-sandbox ] || die "build.yaml's BUILDKITD_FLAGS is '$flag'; update this probe"

cleanup() { kc delete namespace "$pns" --ignore-not-found --timeout=120s >/dev/null 2>&1 || true; }
trap cleanup EXIT
kc delete namespace "$pns" --ignore-not-found --timeout=120s >/dev/null

{
  echo "date: $(date -u +%Y-%m-%dT%H:%M:%SZ)"
  echo "kubernetes: $(kc version -o json | sed -nE 's/.*"gitVersion": "([^"]+)".*/\1/p' | tail -n 1)"
  echo "node: $(docker exec "$node" sh -c 'uname -r; containerd --version' | tr '\n' ' ')"
  echo "yama ptrace_scope: $(docker exec "$node" cat /proc/sys/kernel/yama/ptrace_scope)"
  echo "image: $image"
} | tee "$out/environment.txt"

kc create namespace "$pns" >/dev/null

# The probe the build container runs: the state it starts in, then one build.
cat > "$out/probe.sh" <<'PROBE'
set -u
echo "== outer id: $(id)"
echo "== outer uid_map:"; cat /proc/self/uid_map
echo "== outer /etc/subuid: $(cat /etc/subuid)"
echo "== outer $(grep -E '^(Seccomp|NoNewPrivs|CapEff):' /proc/self/status | tr '\t\n' '  ')"
echo "== outer apparmor: $(cat /proc/self/attr/current 2>&1)"
echo "== outer proc mounts:"; grep -E ' /proc[ /]' /proc/self/mountinfo
echo "== outer BUILDKITD_FLAGS='${BUILDKITD_FLAGS:-}'"
ctx=/tmp/ctx
mkdir -p "$ctx/rootfs/bin" "$ctx/rootfs/lib"
cp /bin/busybox "$ctx/rootfs/bin/"
for l in $(ldd /bin/busybox 2>/dev/null | grep -o '/[^ ]*'); do cp -L "$l" "$ctx/rootfs/lib/"; done
cp -a /lib/ld-musl-* /lib/libc.musl-* "$ctx/rootfs/lib/" 2>/dev/null || true
for a in sh ls cat tr id; do ln -s busybox "$ctx/rootfs/bin/$a"; done
cat > "$ctx/Dockerfile" <<'DOCKERFILE'
FROM scratch
COPY rootfs/ /
RUN echo "== RUN id: $(id)"; \
    echo "== RUN uid_map:"; cat /proc/self/uid_map; \
    echo "== RUN ls /proc:"; ls /proc | tr '\n' ' '; echo; \
    echo "== RUN /proc/1/cmdline: $(tr '\000' ' ' < /proc/1/cmdline)"; \
    for p in /proc/[0-9]*; do echo "== RUN pid ${p#/proc/}: $(tr '\000' ' ' < $p/cmdline 2>&1)"; done; \
    echo "== RUN end"
DOCKERFILE
buildctl-daemonless.sh build --frontend dockerfile.v0 \
  --local context="$ctx" --local dockerfile="$ctx" --progress=plain
echo "== build exit: $?"
PROBE
kc -n "$pns" create configmap probe \
  --from-literal=subuid='user:1001:64535' --from-file=probe.sh="$out/probe.sh" >/dev/null

# pod NAME HOSTUSERS PROCMOUNT SECCOMP APPARMOR FLAGS SUBUID: a probe Pod.
# HOSTUSERS is true|false|- (unset), PROCMOUNT Unmasked|- (unset), SECCOMP
# Unconfined|RuntimeDefault, APPARMOR unconfined|- (no annotation), SUBUID
# yes|no|downward (mount the ConfigMap's subuid over /etc/subuid and
# /etc/subgid; nothing; or the executor's way, the Pod annotation
# scarab.io/buildkit-subid through a downward API volume).
pod() {
  local name="$1" hu="$2" pm="$3" sc="$4" aa="$5" flags="$6" sub="$7"
  cat <<EOF
apiVersion: v1
kind: Pod
metadata:
  name: $name
  labels: { scarab.io/buildkit-probe: "$name" }
EOF
  if [ "$aa" != - ] || [ "$sub" = downward ]; then
    echo "  annotations:"
    [ "$aa" = - ] || echo "    container.apparmor.security.beta.kubernetes.io/step: $aa"
    [ "$sub" != downward ] || echo '    scarab.io/buildkit-subid: "1000:1:999\n1000:1001:64535"'
  fi
  cat <<EOF
spec:
  restartPolicy: Never
  activeDeadlineSeconds: 300
  automountServiceAccountToken: false
EOF
  [ "$hu" = - ] || echo "  hostUsers: $hu"
  cat <<EOF
  containers:
    - name: step
      image: $image
      imagePullPolicy: IfNotPresent
      command: [/bin/sh, /probe/probe.sh]
      env:
        - { name: BUILDKITD_FLAGS, value: "$flags" }
      securityContext:
        privileged: false
        allowPrivilegeEscalation: true
        runAsNonRoot: true
        runAsUser: 1000
        seccompProfile: { type: $sc }
EOF
  [ "$pm" = - ] || echo "        procMount: $pm"
  cat <<EOF
      volumeMounts:
        - { name: probe, mountPath: /probe }
EOF
  case "$sub" in
    yes) cat <<EOF
        - { name: probe, mountPath: /etc/subuid, subPath: subuid }
        - { name: probe, mountPath: /etc/subgid, subPath: subuid }
EOF
      ;;
    downward) cat <<EOF
        - { name: subid, mountPath: /etc/subuid, subPath: subid, readOnly: true }
        - { name: subid, mountPath: /etc/subgid, subPath: subid, readOnly: true }
EOF
      ;;
  esac
  cat <<EOF
  volumes:
    - name: probe
      configMap: { name: probe }
EOF
  [ "$sub" != downward ] || cat <<EOF
    - name: subid
      downwardAPI:
        items:
          - path: subid
            fieldRef: { fieldPath: "metadata.annotations['scarab.io/buildkit-subid']" }
EOF
}

# A Pod that meets restricted except for hostUsers: false + procMount:
# Unmasked, to see what those two do to admission alone.
procmount_only() {
  cat <<EOF
apiVersion: v1
kind: Pod
metadata: { name: procmount-only }
spec:
  hostUsers: false
  containers:
    - name: step
      image: $image
      securityContext:
        procMount: Unmasked
        allowPrivilegeEscalation: false
        runAsNonRoot: true
        runAsUser: 1000
        capabilities: { drop: [ALL] }
        seccompProfile: { type: RuntimeDefault }
EOF
}

variant() { # the pod() arguments of a variant
  case "$1" in
    a)                         echo "$1 - - Unconfined unconfined $flag no" ;;
    b)                         echo "$1 false Unmasked Unconfined unconfined '' no" ;;
    b-subuid)                  echo "$1 false Unmasked Unconfined unconfined '' yes" ;;
    b-subuid-seccomp-default)  echo "$1 false Unmasked RuntimeDefault unconfined '' yes" ;;
    b-subuid-apparmor-default) echo "$1 false Unmasked Unconfined - '' yes" ;;
    b-subuid-confined)         echo "$1 false Unmasked RuntimeDefault - '' yes" ;;
    userns-only)               echo "$1 false - RuntimeDefault - $flag no" ;;
    executor)                  echo "$1 false Unmasked Unconfined unconfined '' downward" ;;
    *) die "no probe variant '$1'" ;;
  esac
}
manifest() { # manifest NAME: the variant's Pod, or the procmount-only Pod
  if [ "$1" = procmount-only ]; then procmount_only; return; fi
  eval "pod $(variant "$1")"
}
variants="${*:-a b b-subuid b-subuid-seccomp-default b-subuid-apparmor-default b-subuid-confined userns-only executor}"
for v in $variants; do variant "$v" >/dev/null; done

# Pod Security labels apply once the admission plugin's namespace cache sees
# them: two sentinel Pods (a root Pod, which only restricted refuses, and a
# privileged Pod, which only privileged admits) show when it has.
sentinel() {
  cat <<EOF
apiVersion: v1
kind: Pod
metadata: { name: sentinel-$1 }
spec:
  containers:
    - name: s
      image: $image
EOF
  [ "$1" = root ] || printf '      securityContext: { privileged: true }\n'
}
admits() { "$@" | kc -n "$pns" create --dry-run=server -f - >/dev/null 2>&1; }
set_level() {
  local lvl="$1" want_root want_priv
  kc label namespace "$pns" --overwrite \
    "pod-security.kubernetes.io/enforce=$lvl" "pod-security.kubernetes.io/enforce-version=latest" >/dev/null
  case "$lvl" in restricted) want_root=no; want_priv=no ;; baseline) want_root=yes; want_priv=no ;; *) want_root=yes; want_priv=yes ;; esac
  for _ in $(seq 1 60); do
    got_root=no; admits sentinel root && got_root=yes
    got_priv=no; admits sentinel priv && got_priv=yes
    [ "$got_root$got_priv" = "$want_root$want_priv" ] && return 0
    sleep 1
  done
  die "Pod Security level $lvl did not take effect in $pns"
}

echo "==> admission (server dry-run) at each Pod Security level"
for lvl in restricted baseline privileged; do
  set_level "$lvl"
  echo "--- namespace labels: $(kc get namespace "$pns" -o jsonpath='{.metadata.labels}')"
  for v in procmount-only $variants; do
    # The API server's deprecation warning for the AppArmor annotation is
    # dropped, so each answer is one line.
    if ans="$(manifest "$v" | kc -n "$pns" create --dry-run=server -f - 2>&1)"; then ok=ADMITTED; else ok=REFUSED; fi
    echo "$lvl $v: $ok: $(printf '%s\n' "$ans" | grep -v 'deprecated since' | tr '\n' ' ')"
  done
done | tee "$out/admission.txt"
for v in $variants; do
  # The lowest level that admitted the variant (restricted is tried first).
  lvl="$(awk -v v="$v" '$2 == v":" && $3 == "ADMITTED:" { print $1; exit }' "$out/admission.txt")"
  f="$out/$v.txt"
  if [ -z "$lvl" ]; then
    echo "==> $v: admitted at no level; not run" | tee "$f"
    continue
  fi
  echo "==> $v at Pod Security $lvl"
  set_level "$lvl"
  {
    echo "level: $lvl"
    echo "--- manifest"
    manifest "$v"
    kc -n "$pns" create -f <(manifest "$v") 2>&1
    echo "--- stored: hostUsers=$(kc -n "$pns" get pod "$v" -o jsonpath='{.spec.hostUsers}')" \
      "procMount=$(kc -n "$pns" get pod "$v" -o jsonpath='{.spec.containers[0].securityContext.procMount}')" \
      "seccomp=$(kc -n "$pns" get pod "$v" -o jsonpath='{.spec.containers[0].securityContext.seccompProfile.type}')" \
      "appArmorProfile=$(kc -n "$pns" get pod "$v" -o jsonpath='{.spec.containers[0].securityContext.appArmorProfile.type}')"
    phase=""
    started=$(date +%s)
    for _ in $(seq 1 110); do
      phase="$(kc -n "$pns" get pod "$v" -o jsonpath='{.status.phase}')"
      waiting="$(kc -n "$pns" get pod "$v" -o jsonpath='{.status.containerStatuses[0].state.waiting.reason}')"
      case "$phase" in Succeeded|Failed) break ;; esac
      case "$waiting" in CreateContainerError|CreateContainerConfigError|RunContainerError|ErrImagePull|ImagePullBackOff|InvalidImageName) break ;; esac
      [ "$phase" != Pending ] || [ $(( $(date +%s) - started )) -lt 120 ] || break
      # A sandbox that failed to start three times will not start.
      fails="$(kc -n "$pns" get events --field-selector "involvedObject.name=$v,reason=FailedCreatePodSandBox" -o jsonpath='{.items[0].count}' 2>/dev/null || true)"
      [ "$phase" != Pending ] || [ "${fails:-0}" -lt 3 ] || break
      sleep 3
    done
    echo "--- phase: $phase"
    echo "--- container state: $(kc -n "$pns" get pod "$v" -o jsonpath='{.status.containerStatuses[0].state}')"
    echo "--- log"
    kc -n "$pns" logs "$v" 2>&1 || true
    echo "--- events"
    kc -n "$pns" get events --field-selector "involvedObject.name=$v" \
      -o custom-columns=REASON:.reason,MESSAGE:.message --no-headers 2>&1 || true
    if [ "$phase" = Pending ]; then
      echo "--- not started after $(( $(date +%s) - started ))s"
      echo "--- first error: $(kc -n "$pns" get events --field-selector "involvedObject.name=$v" -o jsonpath='{range .items[*]}{.message}{"\n"}{end}' | grep -o 'runc create failed.*' | head -n 1 || true)"
      echo "--- describe"
      kc -n "$pns" describe pod "$v" 2>&1 | sed -n '/^Events:/,$p;/State:/,/Ready:/p'
      uid="$(kc -n "$pns" get pod "$v" -o jsonpath='{.metadata.uid}')"
      echo "--- kubelet and containerd log lines for pod uid $uid"
      docker exec "$node" sh -c "journalctl -u kubelet -u containerd --since '-5 min' --no-pager | grep -E '$uid|$pns' | grep -iE 'error|fail|warn' | tail -n 6" 2>&1 || true
    fi
    kc -n "$pns" delete pod "$v" --wait=false >/dev/null 2>&1 || true
  } > "$f" 2>&1
  grep -E '^(level|--- stored|--- phase|--- container state|--- not started|--- first error)|== (outer|RUN|build exit)|ERROR' "$f" || true
done
echo "==> done; full output in deploy/kind/.state/buildkit-sandbox/"
