#!/usr/bin/env bash
# Scan published images for known CVEs, by digest:
#   scripts/sec/image_scan.sh <image>[:tag|@digest]...
#
# A tag is resolved to its digest first, and the scan names the digest. Both
# published platforms are scanned: the Debian and Alpine packages, and the Rust
# crates cargo-auditable lists in each binary (docker/*/Dockerfile).
#
# Exit 1: a critical finding that has a fix. Exit 2: an image could not be
# scanned. Critical findings without a fix are not listed and do not fail. An
# exemption goes in .trivyignore.yaml, with its reason.
#
# Callers: image.yml's `scan` job (each image, before a release tag names it),
# image-scan.yml (the newest release, weekly) and `just check images`. In CI
# the table also goes to the job summary.
set -uo pipefail

(( $# )) || { echo "usage: image_scan.sh <image ref>..." >&2; exit 2; }
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$ROOT" || exit 2
TRIVY="$(scripts/sec/tools.sh trivy | tail -1)/trivy" || exit 2
OUT="$ROOT/target/sec/images"
mkdir -p "$OUT"
SUMMARY="${GITHUB_STEP_SUMMARY:-/dev/null}"

found=0 broken=0
for ref in "$@"; do
  case "$ref" in
    *@sha256:*) image="${ref%@*}" digest="${ref#*@}" ;;
    *)
      image="${ref%:*}"
      if ! digest="$(docker buildx imagetools inspect "$ref" --format '{{.Manifest.Digest}}')"; then
        echo "error: cannot read $ref" >&2
        broken=1
        continue
      fi
      ;;
  esac
  for platform in linux/amd64 linux/arm64; do
    echo "==> $ref $digest $platform"
    "$TRIVY" image --quiet --image-src remote --platform "$platform" \
      --scanners vuln --severity CRITICAL --ignore-unfixed --ignorefile .trivyignore.yaml \
      --exit-code 10 --exit-on-eol 11 --output "$OUT/table.txt" "$image@$digest"
    status=$?
    cat "$OUT/table.txt" 2>/dev/null
    case "$status" in
      0) verdict="no critical finding with a fix" ;;
      10) verdict="**critical finding with a fix**"; found=1 ;;
      # A distribution past its end of life gets no fixes, so "no finding with a
      # fix" would say nothing about it.
      11) verdict="**base image past its end of life**"; broken=1 ;;
      *) verdict="**not scanned**"; broken=1 ;;
    esac
    echo "- \`$ref\` \`$digest\` $platform: $verdict" >> "$SUMMARY"
    if (( status == 10 )); then
      { echo '```'; cat "$OUT/table.txt"; echo '```'; } >> "$SUMMARY"
    fi
    rm -f "$OUT/table.txt"
  done
done

if (( broken )); then echo "error: an image was not scanned, or its base is past its end of life" >&2; exit 2; fi
if (( found )); then echo "error: a critical finding has a fix (docs/security-scanning.md)" >&2; exit 1; fi
