#!/usr/bin/env bash
# Pin the Argo CD plugin the e2e Argo CD pass runs (deploy/kind/plugin-verify.sh)
# to one release or commit of github.com/scarab-ci/plugin-argocd.
#
#   scripts/pin_plugin_argocd.sh <release, such as 0.3.0> | <full commit>
#
# Writes deploy/kind/plugins/argocd.env (the commit and the digest of the
# plugin image: a release's is tagged with its version, a commit's with
# `sha-<commit>`) and
# deploy/kind/plugins/argocd-manifest.json (that commit's manifest.json). The
# pass installs the plugin from that manifest copy and runs the image by
# digest, so `just test e2e` reads nothing from GitHub; the kind node pulls
# the image from ghcr.io. Commit the result.
set -euo pipefail
pin="${1:?usage: scripts/pin_plugin_argocd.sh <release, such as 0.3.0> | <full commit>}"
if [[ "$pin" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  tag="$pin"
  # The line that ends in ^{} is the commit of an annotated tag.
  commit="$(git ls-remote https://github.com/scarab-ci/plugin-argocd "refs/tags/v$pin" "refs/tags/v$pin^{}" \
    | tail -n 1 | cut -f 1)"
  [ -n "$commit" ] || { echo "error: plugin-argocd has no tag v$pin" >&2; exit 1; }
elif [[ "$pin" =~ ^[0-9a-f]{40}$ ]]; then
  tag="sha-$pin"
  commit="$pin"
else
  echo "error: give a release (0.3.0) or a full 40-character commit, not '$pin'" >&2
  exit 1
fi
root="$(cd "$(dirname "$0")/.." && pwd)"
dir="$root/deploy/kind/plugins"

digest() {
  local ref="$1" d
  d="$(docker buildx imagetools inspect "$ref" --format '{{json .Manifest}}' \
    | python3 -I -c 'import json,sys; print(json.load(sys.stdin)["digest"])')"
  case "$d" in
    sha256:????????????????????????????????????????????????????????????????) echo "$d" ;;
    *) echo "error: $ref has no manifest digest (got '$d')" >&2; exit 1 ;;
  esac
}
plugin="ghcr.io/scarab-ci/plugin-argocd"
plugin_digest="$(digest "$plugin:$tag")"

mkdir -p "$dir"
curl -sfL "https://raw.githubusercontent.com/scarab-ci/plugin-argocd/$commit/manifest.json" \
  -o "$dir/argocd-manifest.json.new"
python3 -I - "$dir/argocd-manifest.json.new" "$plugin" <<'PY'
import json, sys
m = json.load(open(sys.argv[1]))
if m.get("plugin") != "argocd" or m.get("image") != sys.argv[2]:
    sys.exit(f"error: the manifest is not the Argo CD plugin's at {sys.argv[2]}")
PY
mv "$dir/argocd-manifest.json.new" "$dir/argocd-manifest.json"
cat > "$dir/argocd.env" <<ENV
# Written by scripts/pin_plugin_argocd.sh: the Argo CD plugin the e2e Argo CD
# pass runs, at one commit of github.com/scarab-ci/plugin-argocd.
# argocd-manifest.json beside this file is that commit's manifest.json.
PLUGIN_ARGOCD_COMMIT=$commit
PLUGIN_ARGOCD_IMAGE=$plugin@$plugin_digest
ENV
echo "pinned the Argo CD plugin to $pin"
cat "$dir/argocd.env"
