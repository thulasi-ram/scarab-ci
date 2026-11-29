#!/usr/bin/env bash
# Pin the Argo CD plugin the e2e Argo CD pass runs (deploy/kind/plugin-verify.sh)
# to one commit of github.com/scarab-ci/plugin-argocd.
#
#   scripts/pin_plugin_argocd.sh <full commit>
#
# Writes deploy/kind/plugins/argocd.env (the commit and the digests of the
# plugin and fake Argo CD images that commit's image workflow published as
# `sha-<commit>`) and deploy/kind/plugins/argocd-manifest.json (that commit's
# manifest.json). The pass installs the plugin from that manifest copy and
# runs both images by digest, so `just test e2e` reads nothing from GitHub;
# the kind node pulls the two images from ghcr.io. Commit the result.
set -euo pipefail
commit="${1:?usage: scripts/pin_plugin_argocd.sh <full commit>}"
case "$commit" in
  ????????????????????????????????????????) ;;
  *) echo "error: give the full 40-character commit, not '$commit'" >&2; exit 1 ;;
esac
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
fake="ghcr.io/scarab-ci/fake-argocd"
plugin_digest="$(digest "$plugin:sha-$commit")"
fake_digest="$(digest "$fake:sha-$commit")"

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
FAKE_ARGOCD_IMAGE=$fake@$fake_digest
ENV
echo "pinned the Argo CD plugin to $commit"
cat "$dir/argocd.env"
