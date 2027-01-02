#!/usr/bin/env bash
# Install security tools at pinned versions into target/sec-tools/bin, and print
# that path on the last line:
#   tools.sh              the five scanners `just check sec` runs
#   tools.sh <tool>...    only these; also syft (SBOMs) and cosign (signatures),
#                         which image.yml uses on the published images
# Every download is checked against the sha256 written
# below before it is unpacked; a mismatch stops the install.
#
# Why binaries and not the vendors' GitHub Actions: in March 2026 an attacker
# force-pushed 76 of 77 tags of aquasecurity/trivy-action (CVE-2026-33634), so
# every workflow that ran `trivy-action@<tag>` ran their code. A hash written
# here cannot be moved by anyone upstream.
#
# Picking a version: take a release at least two weeks old, so a compromised
# release has had time to be found. Betterleaks, Trivy, cargo-deny,
# Syft and cosign publish checksum files and the hashes below match them. Opengrep and zizmor publish
# none, so their hashes are of the files downloaded when the pin was set.
#
# Bump: change the version and both hashes together, then run
# `just check sec` once on macOS and let CI run it on Linux.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
BIN="$ROOT/target/sec-tools/bin"
TMP="$ROOT/target/sec-tools/dl"
mkdir -p "$BIN" "$TMP"

case "$(uname -s)-$(uname -m)" in
  Linux-x86_64) PLAT=linux-x64 ;;
  Darwin-arm64) PLAT=darwin-arm64 ;;
  *) echo "error: no pinned scanner builds for $(uname -s)-$(uname -m); add them to scripts/sec/tools.sh" >&2; exit 1 ;;
esac

OPENGREP_VERSION=v2.1.0
BETTERLEAKS_VERSION=1.10.1
TRIVY_VERSION=0.77.0
ZIZMOR_VERSION=v1.33.1
CARGO_DENY_VERSION=0.22.3
SYFT_VERSION=1.58.0
COSIGN_VERSION=v3.1.7
# Not installed here: deploy/kind/api-test.sh (`just test api`) reads this line
# and runs the image in the kind cluster. Dependabot does not watch it. 4.36.5,
# of 2026-12-22, is two weeks old on 2027-01-05.
# shellcheck disable=SC2034
SCHEMATHESIS_IMAGE=schemathesis/schemathesis:4.36.2@sha256:ccccf0d63018d7905cab8bb507f54fe92242cc30788c49cd31d2da5f63669cee

# name  url  sha256  member-in-archive (empty: the download is the binary)
spec() {
  local gh=https://github.com
  case "$1-$PLAT" in
    opengrep-linux-x64)
      echo "$gh/opengrep/opengrep/releases/download/$OPENGREP_VERSION/opengrep_linux_x86 d6a68a84c01a3d8ee933f60847decf1b4d0fd7791a26833b32b95922baf28974 -" ;;
    opengrep-darwin-arm64)
      echo "$gh/opengrep/opengrep/releases/download/$OPENGREP_VERSION/opengrep_osx_arm64 0beb60121c3f1702c0aee34c0a7ca02599902f16676f54e4a95f317838f19bdd -" ;;
    betterleaks-linux-x64)
      echo "$gh/betterleaks/betterleaks/releases/download/v$BETTERLEAKS_VERSION/betterleaks_${BETTERLEAKS_VERSION}_linux_x64.tar.gz c174b42d7aa60caf58c0c3e555c0e4bed01fe6b0d99a412bce777b5af4ce913e betterleaks" ;;
    betterleaks-darwin-arm64)
      echo "$gh/betterleaks/betterleaks/releases/download/v$BETTERLEAKS_VERSION/betterleaks_${BETTERLEAKS_VERSION}_darwin_arm64.tar.gz ca91eb3b006f15478411f235b5e2712fb15cea74f6701ebadc2364efe0af1403 betterleaks" ;;
    trivy-linux-x64)
      echo "$gh/aquasecurity/trivy/releases/download/v$TRIVY_VERSION/trivy_${TRIVY_VERSION}_Linux-64bit.tar.gz c9504e6ff8184b91e8e7266c84ad8538f76347f1e5488e07cb083855883cd9a6 trivy" ;;
    trivy-darwin-arm64)
      echo "$gh/aquasecurity/trivy/releases/download/v$TRIVY_VERSION/trivy_${TRIVY_VERSION}_macOS-ARM64.tar.gz 83a0ed9b360e31c07b9bdfed3dadea01136f83fbe3b7f6f57112b2aa033783c5 trivy" ;;
    zizmor-linux-x64)
      echo "$gh/zizmorcore/zizmor/releases/download/$ZIZMOR_VERSION/zizmor-x86_64-unknown-linux-gnu.tar.gz 3e6a301c7a820a2501915f5a9de8c0486da82bdec7965f068477538a98743d43 zizmor" ;;
    zizmor-darwin-arm64)
      echo "$gh/zizmorcore/zizmor/releases/download/$ZIZMOR_VERSION/zizmor-aarch64-apple-darwin.tar.gz 68516d45723aac36e9c87c47d56e8418009fcb919c6ceb44514d85b9d0c1c011 zizmor" ;;
    cargo-deny-linux-x64)
      echo "$gh/EmbarkStudios/cargo-deny/releases/download/$CARGO_DENY_VERSION/cargo-deny-$CARGO_DENY_VERSION-x86_64-unknown-linux-musl.tar.gz f035cdae94653ba549241b4ef9e442b35649e9f7f5c1ee462381571763a9ff8c cargo-deny-$CARGO_DENY_VERSION-x86_64-unknown-linux-musl/cargo-deny" ;;
    cargo-deny-darwin-arm64)
      echo "$gh/EmbarkStudios/cargo-deny/releases/download/$CARGO_DENY_VERSION/cargo-deny-$CARGO_DENY_VERSION-aarch64-apple-darwin.tar.gz be9bf38764d7b87998a27cd1897e507161bd6ac18fca12609cb292b6853ba4c9 cargo-deny-$CARGO_DENY_VERSION-aarch64-apple-darwin/cargo-deny" ;;
    syft-linux-x64)
      echo "$gh/anchore/syft/releases/download/v$SYFT_VERSION/syft_${SYFT_VERSION}_linux_amd64.tar.gz 8bf6b1b9f1cd0b9eaca595f8f4b45f5d2815850a5b0f78d31fac0023772d24e8 syft" ;;
    syft-darwin-arm64)
      echo "$gh/anchore/syft/releases/download/v$SYFT_VERSION/syft_${SYFT_VERSION}_darwin_arm64.tar.gz 24818be31c9473ad791e80802412e0942da8a2747facb53432b0c3053a699053 syft" ;;
    cosign-linux-x64)
      echo "$gh/sigstore/cosign/releases/download/$COSIGN_VERSION/cosign-linux-amd64 51c91de4d1a42872db0067b48518175e8cb08f6c1d53c21bdc8cb1c552f53afe -" ;;
    cosign-darwin-arm64)
      echo "$gh/sigstore/cosign/releases/download/$COSIGN_VERSION/cosign-darwin-arm64 b631fe3891235e5359c0564b789b958862b36cb16ef476954caac7e57c150522 -" ;;
    *) return 1 ;;
  esac
}

sha256() { if command -v sha256sum >/dev/null; then sha256sum "$1"; else shasum -a 256 "$1"; fi | cut -d' ' -f1; }

(( $# )) || set -- opengrep betterleaks trivy zizmor cargo-deny
for tool in "$@"; do
  line="$(spec "$tool")" || { echo "error: no pinned tool named $tool" >&2; exit 1; }
  read -r url want member <<<"$line"
  stamp="$BIN/.$tool.sha256"
  if [[ -x "$BIN/$tool" && -f "$stamp" && "$(cat "$stamp")" == "$want" ]]; then
    continue
  fi
  file="$TMP/$(basename "$url")"
  echo "==> $tool: $(basename "$url")"
  curl -fsSL --retry 3 -o "$file" "$url"
  got="$(sha256 "$file")"
  if [[ "$got" != "$want" ]]; then
    echo "error: $tool sha256 mismatch: got $got, want $want ($url)" >&2
    rm -f "$file"
    exit 1
  fi
  if [[ "$member" == "-" ]]; then
    install -m 0755 "$file" "$BIN/$tool"
  else
    tar -xzf "$file" -C "$TMP" "$member"
    install -m 0755 "$TMP/$member" "$BIN/$tool"
  fi
  echo "$want" > "$stamp"
done
echo "$BIN"
