#!/usr/bin/env bash
# Pin the copies of Scarab's clone and build libraries that core's tests and
# the kind stack use, to commits of the repositories they live in.
#
#   scripts/pin_libraries.sh <scarab-ci/source commit> <scarab-ci/image commit>
#
# The libraries live in github.com/scarab-ci/source (clone.yaml, and the
# clone image it pins) and github.com/scarab-ci/image (build.yaml). Core's
# tests read the copies in crates/scarab-testkit/fixtures/libraries/: the
# compiler, admission and launch tests, and the cluster tests that run the
# build library against a live BuildKit. The kind stack seeds the same copies
# into its Forgejo and installs them. pins.env there names the commits; this
# script rewrites the copies and pins.env from full commits of each
# repository. Run `just test e2e` on a re-pin before tagging those
# repositories. Commit the result.
set -euo pipefail
source_commit="${1:?usage: scripts/pin_libraries.sh <source commit> <image commit>}"
image_commit="${2:?usage: scripts/pin_libraries.sh <source commit> <image commit>}"
for c in "$source_commit" "$image_commit"; do
  [[ "$c" =~ ^[0-9a-f]{40}$ ]] || { echo "error: '$c' is not a full commit" >&2; exit 1; }
done
root="$(cd "$(dirname "$0")/.." && pwd)"
dir="$root/crates/scarab-testkit/fixtures/libraries"

fetch() { # REPO FILE COMMIT OUT
  local tmp
  tmp="$(mktemp)"
  curl -fsSL -m 60 --retry 2 "https://raw.githubusercontent.com/scarab-ci/$1/$3/$2" -o "$tmp"
  grep -q '^kind: library' "$tmp" || { echo "error: $1/$2@$3 is not a library" >&2; rm -f "$tmp"; exit 1; }
  mv "$tmp" "$4"
}
fetch source clone.yaml "$source_commit" "$dir/clone.yaml"
fetch image build.yaml "$image_commit" "$dir/build.yaml"
cat > "$dir/pins.env" <<PINS
# Written by scripts/pin_libraries.sh. clone.yaml is
# github.com/scarab-ci/source//clone.yaml at SOURCE_COMMIT, build.yaml is
# github.com/scarab-ci/image//build.yaml at IMAGE_COMMIT.
SOURCE_COMMIT=$source_commit
IMAGE_COMMIT=$image_commit
PINS
echo "pinned clone.yaml to scarab-ci/source@$source_commit, build.yaml to scarab-ci/image@$image_commit"
