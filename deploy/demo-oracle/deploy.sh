#!/usr/bin/env bash
# Deploy the PUBLIC Scarab demo onto the Oracle Always Free box: in-cluster
# Postgres + the Helm release (control plane + workspace service) + cloudflared.
# Reproducible; run it as many times as needed. Run it ON the box, as the
# unprivileged user bootstrap.sh gave a kubeconfig to.
#
# Config comes from deploy/demo-oracle/.env (gitignored — see .env.example). A
# real environment variable already set in your shell overrides the file for the
# IMAGE SOURCE only; everything else is file-wins. Pass an image tag to override
# IMAGE_TAG (e.g. a published `sha-<gitsha>`):
#
#   deploy/demo-oracle/deploy.sh [IMAGE_TAG]
#
# Modeled on the retired colima deploy script (deploy/local-helm/deploy.sh, in
# git history): env-file-wins loader, stable workspace token on disk, refusal
# when the workspace token equals the results token, and an "ask the image which
# roles it knows before touching the cluster" preflight. The differences are
# consequences of this box being PUBLIC and having no Docker daemon; each is
# called out where it happens.
#
# ⚠ UNVERIFIED: this has never been run against a real Oracle instance.
set -euo pipefail

# The image preflight below waits with `wait -n`, which bash 4.3 added.
if [ "${BASH_VERSINFO[0]}" -lt 4 ] || { [ "${BASH_VERSINFO[0]}" -eq 4 ] && [ "${BASH_VERSINFO[1]}" -lt 3 ]; }; then
  echo "refusing: deploy.sh needs bash 4.3 or later (for \`wait -n\`); this is bash $BASH_VERSION." >&2
  exit 1
fi

HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"

# Image SOURCE (repository + sidecar/wsfetch refs) is a per-invocation
# choice, so a caller (`just stack up demo-oracle`) may override it even though .env is
# otherwise file-wins for durable config + secrets. Capture caller-provided
# image refs now; re-apply after the .env load. There is no clone image to
# pass: checkouts run the image the installed clone library names
# (github.com/scarab-ci/source), and the server ignores SCARAB_CLONE_IMAGE.
_img_repo="${IMAGE_REPOSITORY:-}"
_img_sidecar="${SCARAB_SIDECAR_IMAGE:-}"
_img_wsfetch="${SCARAB_WSFETCH_IMAGE:-}"
_img_credential_server="${SCARAB_CREDENTIAL_SERVER_IMAGE:-}"

# Load .env. It is authoritative (file-wins) for durable config + secrets: a
# stale ambient value must NOT silently override what the public demo runs.
ENVFILE="${ENVFILE:-$HERE/.env}"
if [ -f "$ENVFILE" ]; then
  # Split on the FIRST '=' only, so base64 values that end in '=' survive
  # (IFS='=' read would truncate them) — the master key and the Cloudflare
  # tunnel token are both base64.
  while IFS= read -r line || [ -n "$line" ]; do
    case "$line" in
      ''|\#*) continue ;;   # skip blank + comment lines
      *=*) ;;               # KEY=VALUE — process
      *) continue ;;        # anything else — skip
    esac
    _k=${line%%=*}
    _v=${line#*=}
    # Strip a TRAILING inline comment, and trailing whitespace with it. This
    # file is written to be read by humans — .env.example ships
    #   IMAGE_TAG=edge      # or a published sha-<gitsha>
    # and without this the value is the tag PLUS the comment, which reaches the
    # image preflight as `...:edge   # or a published sha-<gitsha>` and fails as
    # `invalid reference format`. That was the real first-deploy failure.
    #
    # The rule is `source`'s: a '#' only opens a comment when whitespace
    # precedes it, so a '#' inside a value (a password, say) is preserved. It
    # follows that a value which must END in whitespace, or must contain
    # " #" literally, cannot be expressed here — quote it and strip the quotes
    # yourself if that day ever comes. None of the values this deployment uses
    # (hex, base64url, URLs, image refs) contains a space at all.
    case "$_v" in
      *[[:space:]]\#*) _v=${_v%%[[:space:]]\#*} ;;
    esac
    while :; do
      case "$_v" in
        *[[:space:]]) _v=${_v%?} ;;
        *) break ;;
      esac
    done
    export "$_k=$_v"
  done < "$ENVFILE"
  unset _k _v
else
  echo "missing $ENVFILE (cp deploy/demo-oracle/.env.example deploy/demo-oracle/.env and fill it)" >&2
  exit 1
fi

# Caller-provided image source wins over .env (see capture above).
[ -n "$_img_repo" ] && export IMAGE_REPOSITORY="$_img_repo"
[ -n "$_img_sidecar" ] && export SCARAB_SIDECAR_IMAGE="$_img_sidecar"
[ -n "$_img_wsfetch" ] && export SCARAB_WSFETCH_IMAGE="$_img_wsfetch"
[ -n "$_img_credential_server" ] && export SCARAB_CREDENTIAL_SERVER_IMAGE="$_img_credential_server"

# HARD GUARD: only ever touch this box's own k3s. The ambient kubeconfig and
# context are not trusted: every kubectl and helm call below names the k3s
# kubeconfig and the context, and the context must point at the k3s API on
# loopback. k3s writes /etc/rancher/k3s/k3s.yaml (readable by the deploy user's
# group, see bootstrap.sh), and bootstrap.sh copies it to ~/.kube/config.
want_ctx="${KUBE_CONTEXT:-default}"
if [ -r /etc/rancher/k3s/k3s.yaml ]; then
  KUBECONFIG_FILE=/etc/rancher/k3s/k3s.yaml
elif [ -r "$HOME/.kube/config" ]; then
  KUBECONFIG_FILE="$HOME/.kube/config"
else
  echo "refusing: neither /etc/rancher/k3s/k3s.yaml nor ~/.kube/config is readable (run bootstrap.sh first)." >&2
  exit 1
fi
export KUBECONFIG="$KUBECONFIG_FILE"
kc() { kubectl --kubeconfig "$KUBECONFIG_FILE" --context "$want_ctx" "$@"; }
hc() { helm --kubeconfig "$KUBECONFIG_FILE" --kube-context "$want_ctx" "$@"; }
# --minify keeps only the named context's cluster; an unknown context fails
# here and leaves api_server empty, which is refused below.
api_server="$(kc config view --raw --minify -o jsonpath='{.clusters[0].cluster.server}' 2>/dev/null || true)"
case "$api_server" in
  https://127.0.0.1:6443|https://localhost:6443|https://\[::1\]:6443) ;;
  *)
    echo "refusing: context '$want_ctx' in $KUBECONFIG_FILE points at '${api_server:-nothing}'," >&2
    echo "  not this box's k3s API on loopback (https://127.0.0.1:6443)." >&2
    exit 1
    ;;
esac

command -v helm >/dev/null 2>&1 || {
  echo "refusing: helm is not installed. k3s does not ship it:" >&2
  echo "  curl -fsSL https://raw.githubusercontent.com/helm/helm/main/scripts/get-helm-3 | bash" >&2
  exit 1
}

NS="${NAMESPACE:-scarab}"
TAG="${1:-${IMAGE_TAG:-edge}}"

# A tag on the command line names the release for every image, not only the
# server. The .env pins the sidecar and the fetcher to tags of their own (`edge`
# in .env.example), so without this `deploy.sh 0.3.0` would run a 0.3.0 server
# beside an `edge` sidecar. With it, `deploy.sh <ref>` deploys what
# `just stack up demo-oracle <ref>` deploys; the box has no `just`. An image the
# caller set in its environment still wins.
if [ -n "${1:-}" ]; then
  if [ -z "$_img_sidecar" ]; then
    _i="${SCARAB_SIDECAR_IMAGE:-ghcr.io/thulasi-ram/scarab-results-sidecar:edge}"
    export SCARAB_SIDECAR_IMAGE="${_i%:*}:$TAG"
  fi
  if [ -z "$_img_wsfetch" ]; then
    _i="${SCARAB_WSFETCH_IMAGE:-ghcr.io/thulasi-ram/scarab-wsfetch:edge}"
    export SCARAB_WSFETCH_IMAGE="${_i%:*}:$TAG"
  fi
  if [ -z "$_img_credential_server" ]; then
    _i="${SCARAB_CREDENTIAL_SERVER_IMAGE:-ghcr.io/thulasi-ram/scarab-credential-server:edge}"
    export SCARAB_CREDENTIAL_SERVER_IMAGE="${_i%:*}:$TAG"
  fi
  unset _i
fi

# Pin every Scarab image to the digest its tag names right now: the server (the
# Deployment and the workspace StatefulSet run it), the results sidecar and the
# wsfetch helper (both ride in Step Pods). A tag can move — a re-tagged release,
# `edge` on every push to main — and Kubernetes keys both its rollout decision
# and the node's image cache on the reference string. Deploying `:0.3.2` again
# after a re-tag rolled only the Deployment (it gets DEPLOY_NONCE below); the
# StatefulSet kept its Pod, and Step Pods started from the node's old copy. With
# `<tag>@sha256:<digest>` the string changes whenever the image does, and names
# exactly one image. A tag that cannot be resolved refuses the deploy rather
# than falling back to the mutable tag. See pin-digest.sh.
. "$HERE/pin-digest.sh"
pinned() {
  local out
  if ! out="$(pin_digest "$2")"; then
    echo "refusing: could not resolve $2 to a digest (is the tag published, and is the registry reachable?)." >&2
    exit 1
  fi
  printf -v "$1" '%s' "$out"
}
pinned SERVER_IMAGE "${IMAGE_REPOSITORY:-ghcr.io/thulasi-ram/scarab-server}:${TAG}"
pinned SCARAB_SIDECAR_IMAGE "${SCARAB_SIDECAR_IMAGE:-ghcr.io/thulasi-ram/scarab-results-sidecar:edge}"
pinned SCARAB_WSFETCH_IMAGE "${SCARAB_WSFETCH_IMAGE:-ghcr.io/thulasi-ram/scarab-wsfetch:edge}"
# The credential server rides in a Step Pod that reads a certificate cloud
# identity. The chart's own default is the release its appVersion names, which
# a `sha-<sha>` deploy has not published; so it follows the server's ref too.
pinned SCARAB_CREDENTIAL_SERVER_IMAGE "${SCARAB_CREDENTIAL_SERVER_IMAGE:-ghcr.io/thulasi-ram/scarab-credential-server:edge}"
export SCARAB_SIDECAR_IMAGE SCARAB_WSFETCH_IMAGE SCARAB_CREDENTIAL_SERVER_IMAGE
# The chart writes `<repository>:<tag>`, so the tag value carries the digest:
# `0.3.2@sha256:…` renders `ghcr.io/…/scarab-server:0.3.2@sha256:…`.
PINNED_TAG="${TAG}@${SERVER_IMAGE##*@}"
echo "==> images pinned by digest"
echo "    $SERVER_IMAGE"
echo "    $SCARAB_SIDECAR_IMAGE"
echo "    $SCARAB_WSFETCH_IMAGE"
echo "    $SCARAB_CREDENTIAL_SERVER_IMAGE"

# Force a fresh Pod on every deploy. `edge` is a MUTABLE tag — it never changes
# string-wise — so a re-run of `helm upgrade` renders a byte-identical Deployment,
# K8s sees no diff, and the old Pod keeps running the stale image (pullPolicy:
# Always only re-pulls when a container is actually (re)created). A per-deploy
# annotation changes the Pod template each run, so Helm rolls a new Pod that
# pulls `edge` fresh — and the `kubectl rollout status` calls below wait on it.
DEPLOY_NONCE="$(date +%s)"

# ---------------------------------------------------------------------------
# PUBLIC-DEMO REFUSALS. These run before anything else because getting them
# wrong on a box that is on the internet is not a config mistake, it is an
# incident.
# ---------------------------------------------------------------------------

# 1. dev-insecure makes EVERY caller — including every anonymous caller — a
#    synthetic Owner, with permission to dispatch runs and read stored secrets.
#    The chart also refuses to render it alongside scarab.oauth, but the chart's
#    error would arrive after this script had already applied Postgres and
#    cloudflared. Refuse here, where nothing has been touched.
case "${DEV_INSECURE:-}" in
  1|true|TRUE|yes|on)
    cat >&2 <<'EOF'
refusing: DEV_INSECURE is set, and this deployment is PUBLIC.

Dev-insecure downgrades the ADR-0048 security hard-fails to warnings: with no
authenticator, every caller becomes a synthetic Owner — anonymous visitors
included. On a box behind a Cloudflare tunnel with a real hostname, that is an
open control plane, not a relaxed dev setting.

Remove DEV_INSECURE from the .env and configure the OAuth login instead
(SCARAB_OAUTH_CLIENT_ID / _CLIENT_SECRET / SCARAB_OAUTH_OWNERS).
EOF
    exit 1
    ;;
esac

# 2. The two assumptions this whole mode rests on (see .env.example). There is
#    no sign-in allowlist in scarab-server: SCARAB_OAUTH_OWNERS only ELEVATES a
#    login to Owner, and every other authenticated subject is admitted as
#    Viewer — who can read every run's logs and artifacts, which is the repo's
#    source and build output. Letting arbitrary GitHub users in is only safe
#    because that content is already public.
if [ "${DEMO_ASSUME_PUBLIC_REPO:-true}" != "true" ]; then
  cat >&2 <<'EOF'
refusing: DEMO_ASSUME_PUBLIC_REPO is not "true".

This mode admits ANY GitHub user as Viewer, and a Viewer reads every run's logs
and artifacts. That is safe only while the demo repo is public.

scarab-server has no sign-in allowlist today — SCARAB_OAUTH_OWNERS elevates a
login to Owner, it does not restrict who may log in — so there is no value you
can set here that makes a private repo safe. Closing this gap is a server
feature (a subject allowlist at authenticate()), not a deploy knob.
EOF
  exit 1
fi

# ---------------------------------------------------------------------------
# Required config. `:?` so a missing value names itself instead of rendering an
# empty chart value the server then refuses to boot on 300 lines later.
# ---------------------------------------------------------------------------
: "${SCARAB_MASTER_KEY:?set SCARAB_MASTER_KEY in .env (STABLE across redeploys, or stored secrets are lost)}"
: "${SCARAB_DATABASE_URL:?set SCARAB_DATABASE_URL in .env}"
: "${SCARAB_PUBLIC_URL:?set SCARAB_PUBLIC_URL in .env (the tunnel hostname; it is also the OAuth callback base)}"
: "${SCARAB_S3_BUCKET:?set SCARAB_S3_BUCKET in .env (the object store is mandatory — ADR-0067 part 1)}"
: "${SCARAB_S3_ACCESS_KEY:?set SCARAB_S3_ACCESS_KEY in .env}"
: "${SCARAB_S3_SECRET_KEY:?set SCARAB_S3_SECRET_KEY in .env}"
: "${SCARAB_OAUTH_CLIENT_ID:?set SCARAB_OAUTH_CLIENT_ID in .env (real authn is not optional here)}"
: "${SCARAB_OAUTH_CLIENT_SECRET:?set SCARAB_OAUTH_CLIENT_SECRET in .env}"
: "${CLOUDFLARE_TUNNEL_TOKEN:?set CLOUDFLARE_TUNNEL_TOKEN in .env (there is no other ingress)}"

# An empty endpoint means AWS S3 to the client, silently — and these R2 keys are
# not AWS keys, so the first CAS write would fail with an auth error that reads
# like a wrong password. Name it here instead.
S3_ENDPOINT="${SCARAB_S3_ENDPOINT:-}"
[ -n "$S3_ENDPOINT" ] || {
  echo "refusing: SCARAB_S3_ENDPOINT is empty, which means AWS S3 — not R2." >&2
  echo "  Set https://<account_id>.r2.cloudflarestorage.com" >&2
  exit 1
}
S3_REGION="${SCARAB_S3_REGION:-auto}"

# Nobody can administer an install with no owners — including you, and there is
# no second way in: Owner is granted at login from this list only. A warning,
# not a refusal, because a deliberately read-only demo is a legitimate choice.
[ -n "${SCARAB_OAUTH_OWNERS:-}" ] || \
  echo "⚠ SCARAB_OAUTH_OWNERS is empty — EVERY login, including yours, will be a read-only Viewer." >&2

# ---------------------------------------------------------------------------
# The workspace token secret (ADR-0061).
#
# Generated once and kept on disk rather than regenerated per deploy: the
# control plane mints tokens with it and the service verifies them, so a value
# that changed on every deploy would invalidate every in-flight Step's
# credential mid-run and look exactly like the service being down.
# ---------------------------------------------------------------------------
WS_SECRET_FILE="$HERE/.workspace-token-secret"
if [ -z "${SCARAB_WORKSPACE_TOKEN_SECRET:-}" ]; then
  if [ ! -f "$WS_SECRET_FILE" ]; then
    head -c 32 /dev/urandom | base64 | tr -d '\n' > "$WS_SECRET_FILE"
    chmod 600 "$WS_SECRET_FILE"
    echo "==> generated a workspace token secret at deploy/demo-oracle/.workspace-token-secret"
  fi
  SCARAB_WORKSPACE_TOKEN_SECRET="$(cat "$WS_SECRET_FILE")"
fi
if [ "$SCARAB_WORKSPACE_TOKEN_SECRET" = "${SCARAB_RESULTS_TOKEN_SECRET:-}" ]; then
  echo "refusing: SCARAB_WORKSPACE_TOKEN_SECRET must differ from SCARAB_RESULTS_TOKEN_SECRET." >&2
  echo "  Sharing them turns a results-write credential into a content read+write" >&2
  echo "  credential and lets the workspace service forge step results (ADR-0061)." >&2
  exit 1
fi

# ---------------------------------------------------------------------------
# The OAuth refresh key (values.yaml turns the OAuth server on for the MCP
# plugin). Generated once and kept on disk like the workspace token secret:
# a new key on each deploy would end every connected app's refresh.
# ---------------------------------------------------------------------------
OAUTH_REFRESH_KEY_FILE="$HERE/.oauth-refresh-key"
if [ -z "${SCARAB_OAUTH_REFRESH_KEY:-}" ]; then
  if [ ! -f "$OAUTH_REFRESH_KEY_FILE" ]; then
    head -c 32 /dev/urandom | base64 | tr -d '\n' > "$OAUTH_REFRESH_KEY_FILE"
    chmod 600 "$OAUTH_REFRESH_KEY_FILE"
    echo "==> generated an OAuth refresh key at deploy/demo-oracle/.oauth-refresh-key"
  fi
  SCARAB_OAUTH_REFRESH_KEY="$(cat "$OAUTH_REFRESH_KEY_FILE")"
fi

# GitHub App PEM at BOOT rather than a post-boot PUT /v1/secrets: the PEM is
# mounted from a k8s Secret this script maintains from .env, so a wiped or
# restored DB no longer loses the App credential — only the installation
# registration has to be replayed (and on a publicly-reachable box, reinstalling
# the App on the repo replays it for you). Skipped when SCARAB_APP_PEM is unset.
APP_PEM_SECRET="${APP_PEM_SECRET:-scarab-github-app}"
APP_PEM_KEY=github-app.pem
PEM_VALUES=""
if [ -n "${SCARAB_APP_PEM:-}" ]; then
  [ -f "$SCARAB_APP_PEM" ] || { echo "SCARAB_APP_PEM not found: $SCARAB_APP_PEM" >&2; exit 1; }
  PEM_VALUES="  githubAppPemSecret:
    name: \"${APP_PEM_SECRET}\"
    key: \"${APP_PEM_KEY}\""
fi

OAUTH_SECRET="${OAUTH_SECRET:-scarab-oauth}"
OAUTH_SECRET_KEY=oauth-client-secret

# Render the transient half of the values from .env — secrets, per-install ids,
# and the image source. Deleted on exit: no secrets on the CLI, none left on
# disk. The DURABLE half (sizing, retention, OAuth endpoints) is the committed
# deploy/demo-oracle/values.yaml, passed first so this one wins on any overlap.
# Cloud identities (ADR-0090) are on when .env names an issuer: an https://
# URL naming this install, never fetched. The signing keys live in a Secret
# this script makes once on the box (see "cloud identity signing keys" below)
# and never replaces: each cloud trusts the keys it was given.
CLOUD_IDENTITY_SECRET=scarab-cloud-identity
CLOUD_IDENTITY_VALUES=""
if [ -n "${SCARAB_CLOUD_IDENTITY_ISSUER:-}" ]; then
  CLOUD_IDENTITY_VALUES="  cloudIdentity:
    issuer: \"${SCARAB_CLOUD_IDENTITY_ISSUER}\"
    keysSecret: \"${CLOUD_IDENTITY_SECRET}\""
fi

VALUES="$(mktemp)"
trap 'rm -f "$VALUES"' EXIT
cat > "$VALUES" <<YAML
image:
  repository: ${IMAGE_REPOSITORY:-ghcr.io/thulasi-ram/scarab-server}
  tag: "${PINNED_TAG}"
  pullPolicy: ${IMAGE_PULL_POLICY:-Always}
# Changes every deploy => Pod template differs => Helm rolls a fresh Pod that
# re-pulls the mutable tag (see DEPLOY_NONCE above).
podAnnotations:
  scarab.dev/deployed-at: "${DEPLOY_NONCE}"
scarab:
  s3:
    bucket: "${SCARAB_S3_BUCKET}"
    endpoint: "${S3_ENDPOINT}"
    region: "${S3_REGION}"
  githubAppId: "${SCARAB_GITHUB_APP_ID:-}"
  publicUrl: "${SCARAB_PUBLIC_URL}"
  sidecarImage: "${SCARAB_SIDECAR_IMAGE:-ghcr.io/thulasi-ram/scarab-results-sidecar:edge}"
  credentialServerImage: "${SCARAB_CREDENTIAL_SERVER_IMAGE}"
${CLOUD_IDENTITY_VALUES}
  oauth:
    clientId: "${SCARAB_OAUTH_CLIENT_ID}"
    # The demo signs in with GitHub, so its identities ARE GitHub accounts: a
    # forge-permission import resolves through this provider (ADR-0069).
    forgeUrl: "https://api.github.com"
    owners: [${SCARAB_OAUTH_OWNERS:+\"$(printf '%s' "$SCARAB_OAUTH_OWNERS" | sed 's/ *, */", "/g')\"}]
workspace:
  fetcherImage: "${SCARAB_WSFETCH_IMAGE:-ghcr.io/thulasi-ram/scarab-wsfetch:edge}"
secrets:
  databaseUrl: "${SCARAB_DATABASE_URL}"
  masterKey: "${SCARAB_MASTER_KEY}"
  githubWebhookSecret: "${SCARAB_GITHUB_WEBHOOK_SECRET:-}"
  resultsTokenSecret: "${SCARAB_RESULTS_TOKEN_SECRET:-}"
  workspaceTokenSecret: "${SCARAB_WORKSPACE_TOKEN_SECRET}"
  oauthRefreshKey: "${SCARAB_OAUTH_REFRESH_KEY}"
  s3AccessKey: "${SCARAB_S3_ACCESS_KEY}"
  s3SecretKey: "${SCARAB_S3_SECRET_KEY}"
  # The client secret never passes through helm values — the chart wires it in
  # by reference from a Secret this script maintains.
  oauthClientSecret:
    name: "${OAUTH_SECRET}"
    key: "${OAUTH_SECRET_KEY}"
${PEM_VALUES}
YAML

# ---------------------------------------------------------------------------
# PREFLIGHT — before the Helm release, Postgres or the tunnel is touched.
# (It does create the namespace and one throwaway Pod, because that Pod IS the
# check; nothing durable is applied until it passes.)
#
# There is no Docker daemon on a k3s box, so `docker run --rm <image> --role <nonsense>` is not available. The
# kubelet is asked instead, which is strictly better here — it proves the image
# is pullable BY THE NODE THAT WILL RUN IT (arm64 manifest included), not merely
# by some other machine, and it warms containerd's cache for the real deploy.
#
# Why it matters: the workspace service (ADR-0061) runs the SAME image as the
# server with SCARAB_ROLE=workspace, is deployed unconditionally, and its
# readiness is a hard deploy gate. Against an image whose scarab-server predates
# ADR-0061, clap rejects the role, the container exits 2, the Pod
# CrashLoopBackOffs, and `kubectl rollout status statefulset/scarab-workspace`
# sits for 180s before timing out with nothing naming the cause.
#
# Deliberately NOT a fallback: there is no flag here that disables the workspace
# service. A fast path plus a fallback path is two mental models.
# ---------------------------------------------------------------------------
# Both pinned by digest above.
WSFETCH_IMAGE="$SCARAB_WSFETCH_IMAGE"

echo "==> namespace $NS"
kc create namespace "$NS" --dry-run=client -o yaml | kc apply -f -

# Run `<image> <args…>` to completion in a throwaway Pod and echo everything it
# printed. Never fails the script — the CALLER decides what the output means,
# because "the image printed nothing" and "the image printed the wrong thing"
# want different messages.
# `name` is a caller-supplied suffix, not a nicety: two preflights run in one
# script, and a Pod left behind by a failed first attempt would make the second
# `kubectl run` fail with AlreadyExists instead of with the real problem.
#
# The Pod is not attached to (`kubectl run --attach`). With the image already in
# containerd's cache the container can exit before kubectl attaches, and then the
# output is only "pod ... terminated (Error)" (git-bug 0221524). Instead: create
# the Pod, wait for a terminal phase, and read `kubectl logs`, which keeps a
# terminated container's output until the Pod is deleted.
#
# Call it inside `$(...)`: the bare `wait -n` below waits for the next job of the
# shell it runs in, and in that subshell the two `kubectl wait`s are the only jobs.
preflight_run() {
  local name="$1" image="$2"; shift 2
  local pod="scarab-preflight-$name" out phase succeeded failed started errs
  kc delete pod -n "$NS" "$pod" --ignore-not-found --wait >/dev/null 2>&1 || true
  if ! out="$(kc run "$pod" -n "$NS" --restart=Never \
    --image-pull-policy=Always \
    --image="$image" -- "$@" 2>&1)"; then
    printf 'could not create the preflight Pod %s:\n%s\n' "$pod" "$out"
    return 0
  fi
  # One `kubectl wait` per terminal phase; the first to see its phase returns.
  # The 300s covers the image pull on a cold box. An image the node cannot pull
  # leaves the Pod Pending, so both waits time out. Each runs as `exec kubectl`
  # (the `kc` arguments, spelled out) so that `$!` is kubectl itself and the
  # `kill` below stops it. Their stderr goes to a file, read when a wait ended
  # before the 300s for a reason other than the phase (an API server error, a
  # kubectl that does not know `--for=jsonpath`).
  errs="$(mktemp -d)"
  started=$SECONDS
  (exec kubectl --kubeconfig "$KUBECONFIG_FILE" --context "$want_ctx" \
    wait -n "$NS" "pod/$pod" --for=jsonpath='{.status.phase}'=Succeeded \
    --timeout=300s >/dev/null 2>"$errs/succeeded") &
  succeeded=$!
  (exec kubectl --kubeconfig "$KUBECONFIG_FILE" --context "$want_ctx" \
    wait -n "$NS" "pod/$pod" --for=jsonpath='{.status.phase}'=Failed \
    --timeout=300s >/dev/null 2>"$errs/failed") &
  failed=$!
  wait -n || true
  kill "$succeeded" "$failed" 2>/dev/null || true
  wait "$succeeded" "$failed" 2>/dev/null || true
  # The phase read now decides, not which wait returned.
  phase="$(kc get pod -n "$NS" "$pod" -o jsonpath='{.status.phase}' 2>&1 || true)"
  case "$phase" in
    Succeeded | Failed)
      kc logs -n "$NS" "$pod" 2>&1 || true
      ;;
    *)
      if [ $((SECONDS - started)) -ge 300 ]; then
        printf 'the preflight Pod did not finish within 300s (phase: %s), so the node most likely could not pull %s. Container state:\n' \
          "${phase:-unknown}" "$image"
        kc get pod -n "$NS" "$pod" \
          -o jsonpath='{range .status.containerStatuses[*]}{.state.waiting.reason}: {.state.waiting.message}{"\n"}{end}' \
          2>&1 || true
      else
        printf 'waiting for the preflight Pod failed after %ss, before its 300s pull timeout (phase: %s). kubectl wait said:\n' \
          "$((SECONDS - started))" "${phase:-unknown}"
        cat "$errs/succeeded" "$errs/failed" 2>/dev/null || true
      fi
      ;;
  esac
  rm -rf "$errs"
  kc delete pod -n "$NS" "$pod" --ignore-not-found --wait=false >/dev/null 2>&1 || true
}

echo "==> preflight: $SERVER_IMAGE (pulling on the node; this is the slow step on a cold box)"
# `--role <nonsense>` makes clap print its possible-values list and exit
# non-zero: no configuration, no database and no network needed, and it reports
# the truth for ANY image version rather than us inferring it from a tag name.
SERVER_OUT="$(preflight_run server "$SERVER_IMAGE" --role __scarab_preflight__)"
ROLES="$(printf '%s' "$SERVER_OUT" | sed -n 's/.*\[possible values: \([^]]*\)\].*/\1/p' | tr -d ' ')"
if [ -z "$ROLES" ]; then
  cat >&2 <<EOF
refusing: could not determine which roles $SERVER_IMAGE supports.

Expected \`scarab-server --role <invalid>\` to print a clap possible-values list.
What the preflight Pod actually printed:

$SERVER_OUT

Two common causes: the node could not pull the image (check that the tag exists
and that image.yml published an arm64 manifest for it — it builds arm64 on
native runners, so it should), or IMAGE_REPOSITORY in $ENVFILE does not point at
a scarab-server image at all.
EOF
  exit 1
fi
case ",$ROLES," in
  *,workspace,*) ;;
  *)
    cat >&2 <<EOF
refusing: $SERVER_IMAGE does not support --role workspace.

  it supports: $ROLES

That image was built from a commit without the ADR-0061 workspace service. This
deploy would have rolled the control plane fine, created
statefulset/scarab-workspace from the SAME image, watched it CrashLoopBackOff on
  error: invalid value 'workspace' for '--role <ROLE>'
and then blocked for 180s on \`kubectl rollout status\` before failing with a
timeout that names none of the above.

Deploy a published tag that contains ADR-0061 (\`edge\`, or an explicit
\`sha-<gitsha>\`). There is no local-build escape hatch in this mode — see
.env.example.
EOF
    exit 1
    ;;
esac
echo "    server $SERVER_IMAGE (roles: $ROLES)"

echo "==> preflight: $WSFETCH_IMAGE"
# The wsfetch image rides in EVERY workspace Step Pod (ADR-0061 s3-drain): the
# s3-feed fetcher init container on Steps with `needs:`, and the egress
# hold/drain helper on all of them. A missing image does NOT break this deploy —
# it breaks RUNS, later, quietly: every workspace Step sits in
# Init:ImagePullBackOff long after this script printed "Deployed."
#
# An image that EXISTS but predates s3-drain fails differently and is worth
# catching here too: a stale wsfetch has no subcommand parsing, so it ignores the
# argv and tries a real fetch instead of naming the skew.
WSFETCH_OUT="$(preflight_run wsfetch "$WSFETCH_IMAGE" __scarab_preflight__)"
case "$WSFETCH_OUT" in
  *"unknown subcommand"*hold*drain*) echo "    fetcher $WSFETCH_IMAGE (fetch/hold/drain)" ;;
  *)
    cat >&2 <<EOF
refusing: $WSFETCH_IMAGE is missing or predates the ADR-0061 s3-drain helper.

What the preflight Pod printed:

$WSFETCH_OUT

Expected the binary to reject an unknown subcommand by naming \`fetch\`, \`hold\`
and \`drain\`. This would NOT have failed the deploy — it would have failed every
RUN after the fact: either Init:ImagePullBackOff on every workspace Step, or a
drain that exits 0 with NO record and fails the Attempt as a Config error naming
the skew.

Point SCARAB_WSFETCH_IMAGE at a tag that exists and matches the server image.
EOF
    exit 1
    ;;
esac

# ---------------------------------------------------------------------------
# Secrets this script owns (all re-applied every deploy, so rotating a value in
# .env is one deploy.sh away).
# ---------------------------------------------------------------------------
if [ -n "${SCARAB_APP_PEM:-}" ]; then
  echo "==> GitHub App PEM secret ($APP_PEM_SECRET)"
  kc create secret generic "$APP_PEM_SECRET" -n "$NS" \
    --from-file="$APP_PEM_KEY=$SCARAB_APP_PEM" \
    --dry-run=client -o yaml | kc apply -f -
fi

echo "==> OAuth client secret ($OAUTH_SECRET)"
kc create secret generic "$OAUTH_SECRET" -n "$NS" \
  --from-literal="$OAUTH_SECRET_KEY=$SCARAB_OAUTH_CLIENT_SECRET" \
  --dry-run=client -o yaml | kc apply -f -

echo "==> Cloudflare tunnel token (scarab-cloudflared)"
kc create secret generic scarab-cloudflared -n "$NS" \
  --from-literal="token=$CLOUDFLARE_TUNNEL_TOKEN" \
  --dry-run=client -o yaml | kc apply -f -

# Cloud identity signing keys (ADR-0090), when .env names an issuer. Made ONCE
# and never replaced or re-applied: a new key would break every cloud trust
# set up against the old one. `scarab-server identity keygen` runs in a
# throwaway Pod of the server image, and each file is read straight into the
# Secret through `kubectl exec`, so the private keys stay on this box and in no
# log. To rotate, delete the Secret on purpose and upload the new trust.
if [ -n "${SCARAB_CLOUD_IDENTITY_ISSUER:-}" ] \
   && ! kc get secret "$CLOUD_IDENTITY_SECRET" -n "$NS" >/dev/null 2>&1; then
  echo "==> cloud identity signing keys ($CLOUD_IDENTITY_SECRET): generating, once"
  keygen_pod=scarab-identity-keygen
  kc delete pod -n "$NS" "$keygen_pod" --ignore-not-found --wait >/dev/null 2>&1 || true
  kc run "$keygen_pod" -n "$NS" --restart=Never --image="$SERVER_IMAGE" \
    --command -- sh -c 'scarab-server identity keygen /tmp/keys --name scarab-demo >/dev/null && touch /tmp/keys/.done && sleep 600' >/dev/null
  kc wait -n "$NS" "pod/$keygen_pod" --for=condition=Ready --timeout=300s >/dev/null
  for _ in $(seq 1 60); do
    kc exec -n "$NS" "$keygen_pod" -- test -f /tmp/keys/.done 2>/dev/null && break
    sleep 1
  done
  keys_dir="$(mktemp -d)"
  chmod 700 "$keys_dir"
  for f in token-key.pem ca.pem ca-key.pem; do
    (umask 077; kc exec -n "$NS" "$keygen_pod" -- cat "/tmp/keys/$f" > "$keys_dir/$f")
    [ -s "$keys_dir/$f" ] || { rm -rf "$keys_dir"; echo "refusing: keygen wrote no $f" >&2; exit 1; }
  done
  kc create secret generic "$CLOUD_IDENTITY_SECRET" -n "$NS" \
    --from-file="$keys_dir/token-key.pem" --from-file="$keys_dir/ca.pem" --from-file="$keys_dir/ca-key.pem" >/dev/null
  rm -rf "$keys_dir"
  kc delete pod -n "$NS" "$keygen_pod" --wait=false >/dev/null
fi

# The nightly pg_dump CronJob's own credentials. Its OWN Secret rather than the
# chart's: a backup must not depend on chart-internal key names it does not own.
# POSTGRES_PASSWORD is not in .env.example on purpose — the credential is
# hardcoded in postgres.yaml (that Postgres has no route off the cluster and
# nothing on this box listens publicly). The override exists so changing it
# there is one place plus one env var, not a hunt.
echo "==> backup credentials (scarab-backup)"
kc create secret generic scarab-backup -n "$NS" \
  --from-literal="PGPASSWORD=${POSTGRES_PASSWORD:-scarab}" \
  --from-literal="S3_ACCESS_KEY=$SCARAB_S3_ACCESS_KEY" \
  --from-literal="S3_SECRET_KEY=$SCARAB_S3_SECRET_KEY" \
  --from-literal="S3_ENDPOINT=$S3_ENDPOINT" \
  --from-literal="S3_BUCKET=$SCARAB_S3_BUCKET" \
  --dry-run=client -o yaml | kc apply -f -

# The step namespace must exist BEFORE the Helm release: the chart renders the
# executor's Role/RoleBinding into it (scarab.namespace in values.yaml), and
# applying a Role to a namespace that does not exist fails the whole upgrade.
echo "==> step namespace + LimitRange"
kc apply -f "$ROOT/deploy/demo-oracle/steps.yaml"

# Before upgrading an existing release, dump the database under a key of its
# own, so a bad upgrade can be rolled back to the moment before it. The Job is
# made from the nightly CronJob on the cluster, with BACKUP_KEY set: the seven
# day-of-week slots are left alone. A dump that fails stops the deploy.
# These dumps are never pruned; delete old ones under pg/pre-deploy/ by hand.
predeploy_dump() {
  backup_job="scarab-predeploy-$DEPLOY_NONCE"
  backup_key="pg/pre-deploy/$(date -u +%Y%m%dT%H%M%SZ)-$TAG.dump"
  echo "==> pre-upgrade dump -> s3://$SCARAB_S3_BUCKET/$backup_key"
  kc create job "$backup_job" -n "$NS" --from=cronjob/scarab-postgres-backup \
    --dry-run=client -o yaml \
    | kc set env --local -f - -c upload "BACKUP_KEY=$backup_key" -o yaml \
    | kc apply -n "$NS" -f -
  backup_state=""
  for _ in $(seq 1 120); do
    backup_state="$(kc get job "$backup_job" -n "$NS" \
      -o jsonpath='{.status.conditions[?(@.status=="True")].type}' 2>/dev/null || true)"
    case "$backup_state" in *Complete*|*Failed*) break ;; esac
    sleep 5
  done
  case "$backup_state" in
    *Complete*) echo "    dump done" ;;
    *)
      echo "refusing to upgrade: the pre-upgrade dump did not complete (${backup_state:-still running after 10 min})." >&2
      echo "  kubectl -n $NS logs job/$backup_job --all-containers" >&2
      exit 1
      ;;
  esac
}

# The dump comes before the new Postgres manifest too: if Postgres does not
# start with it, the data is already saved. The first deploy after the CronJob
# was added, or one that repairs a Postgres that is down, dumps afterwards.
dumped=""
if hc status scarab -n "$NS" >/dev/null 2>&1; then
  pg_ready="$(kc get deploy scarab-postgres -n "$NS" -o jsonpath='{.status.readyReplicas}' 2>/dev/null || true)"
  if [ "${pg_ready:-0}" -ge 1 ] && kc get cronjob scarab-postgres-backup -n "$NS" >/dev/null 2>&1; then
    predeploy_dump
    dumped=1
  fi
fi

echo "==> in-cluster Postgres (+ nightly dump to R2)"
kc apply -n "$NS" -f "$ROOT/deploy/demo-oracle/postgres.yaml"
kc rollout status -n "$NS" deploy/scarab-postgres --timeout=180s

if [ -z "$dumped" ] && hc status scarab -n "$NS" >/dev/null 2>&1; then
  predeploy_dump
fi

# Chart 0.2.1 and earlier put the chart version in the workspace StatefulSet's
# claim template, a field Kubernetes never lets an update change, so
# `helm upgrade` fails on it. Delete the StatefulSet once and keep its Pod and
# volume, as the chart README's "Upgrading from 0.2.1 or earlier" says; the
# upgrade recreates it, and it adopts both again.
if [ -n "$(kc get sts scarab-workspace -n "$NS" \
     -o jsonpath='{.spec.volumeClaimTemplates[*].metadata.labels.helm\.sh/chart}' 2>/dev/null || true)" ]; then
  echo "==> scarab-workspace has a 0.2.1-era claim template: deleting the StatefulSet, keeping its Pod and volume"
  kc delete sts scarab-workspace -n "$NS" --cascade=orphan
fi

echo "==> scarab-server + workspace service (image: $SERVER_IMAGE)"
hc upgrade --install scarab "$ROOT/deploy/helm/scarab" -n "$NS" \
  -f "$ROOT/deploy/demo-oracle/values.yaml" -f "$VALUES"
kc rollout status -n "$NS" deploy/scarab --timeout=300s
# The workspace service is standard-path, so its readiness is a deploy gate, not
# a footnote: Ready means its PVC bound AND its /readyz passed — warm writable,
# and the R2 bucket reachable and writable. Deploying a control plane whose data
# plane never came up is the "reports success but structurally cannot work"
# shape this repo keeps finding.
echo "==> workspace service (ADR-0061)"

# Break the StatefulSet update deadlock BEFORE waiting on the rollout.
#
# A StatefulSet's RollingUpdate will not replace a Pod that has never become
# Ready. So if a template change fixes the very thing that was crash-looping,
# the controller still refuses to act: the StatefulSet carries the NEW revision,
# `scarab-workspace-0` keeps running the OLD one, and it keeps failing for a
# reason you already fixed. `rollout status` then burns its whole timeout and
# reports nothing about why — the cause is three layers down in a Pod log.
#
# Observed for real (2026-08-27): the chart was not projecting
# SCARAB_OAUTH_CLIENT_SECRET into this Pod, so it refused to boot on a partial
# OAuth provider. Fixing the chart changed nothing until the Pod was deleted by
# hand, after which it was Ready in 13 seconds.
#
# The check is exact rather than heuristic: compare the Pod's
# controller-revision-hash to the StatefulSet's updateRevision. Delete ONLY when
# they differ AND the Pod is not ready — i.e. it is provably running superseded
# spec and is not healthy, so nothing is lost by restarting it. A Pod that is
# merely slow to start is left alone.
_sts_rev=$(kc get sts scarab-workspace -n "$NS" \
  -o jsonpath='{.status.updateRevision}' 2>/dev/null || true)
_pod_rev=$(kc get pod scarab-workspace-0 -n "$NS" \
  -o jsonpath='{.metadata.labels.controller-revision-hash}' 2>/dev/null || true)
_pod_ready=$(kc get pod scarab-workspace-0 -n "$NS" \
  -o jsonpath='{.status.containerStatuses[0].ready}' 2>/dev/null || true)
if [ -n "$_pod_rev" ] && [ -n "$_sts_rev" ] && \
   [ "$_pod_rev" != "$_sts_rev" ] && [ "$_pod_ready" != "true" ]; then
  echo "    scarab-workspace-0 is stuck on a superseded revision and is not"
  echo "    ready ($_pod_rev, want $_sts_rev) — deleting it so the StatefulSet"
  echo "    can recreate it from the current spec."
  kc delete pod scarab-workspace-0 -n "$NS" --wait=false
fi
unset _sts_rev _pod_rev _pod_ready

kc rollout status -n "$NS" statefulset/scarab-workspace --timeout=300s

# cloudflared LAST, deliberately: it is the front door, and there is no point
# opening it onto a control plane that has not come up. Its readiness probe
# reads cloudflared's own /ready, which means an edge connection is registered —
# so a Ready Pod here is a real statement about the public URL working.
echo "==> cloudflared (ingress)"
kc apply -n "$NS" -f "$ROOT/deploy/demo-oracle/cloudflared.yaml"
kc rollout status -n "$NS" deploy/scarab-cloudflared --timeout=180s

cat <<EOF

Deployed. ${SCARAB_PUBLIC_URL} should serve the UI within a few seconds.

  kubectl logs -n $NS deploy/scarab -f                 # control plane
  kubectl logs -n $NS statefulset/scarab-workspace -f  # warm CAS / drains
  kubectl logs -n $NS deploy/scarab-cloudflared -f     # the tunnel
  kubectl get pods -n scarab-steps                     # step Pods live HERE

Fresh install only: install the GitHub App on the demo repo (or hit
"Recreate all" on its Advanced webhook page) — the resulting \`installation\`
delivery is what registers it. No synthetic installation event is needed: the
box is publicly reachable, so real GitHub deliveries arrive on their own.
EOF
