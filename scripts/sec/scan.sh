#!/usr/bin/env bash
# `just check sec`: run the security scanners over the checkout and write
#   target/sec/sarif/<tool>.sarif   one SARIF file per tool (CI uploads these
#                                   to the repository's Security tab)
#   target/sec/report.html          every finding in one page, no external assets
#   target/sec/summary.md           a count per tool and severity
#
# Tools (pinned in scripts/sec/tools.sh):
#   opengrep     Scarab's own rules in .opengrep/rules (their tests run first)
#   betterleaks  secrets in git history (.betterleaks.toml)
#   cargo-deny   RustSec advisories, licenses and crate sources (deny.toml)
#   trivy        known CVEs in Cargo.lock and the npm lockfiles; misconfigured
#                Dockerfiles, the Helm chart and the demo manifests
#   zizmor       GitHub Actions workflows
# CodeQL runs only in CI (.github/workflows/security.yml).
#
# What fails this script (exit 1), and so the CI job:
#   * any Betterleaks finding: a secret in the history must be rotated now;
#   * a license outside deny.toml's allow list, or a crate from outside crates.io;
#   * an Opengrep rule test that fails, or a scanner that crashes (exit 2).
# Every other finding is reported, not failed on: the tree starts with a
# backlog, and on a pull request GitHub code scanning flags the alerts the PR
# adds. See docs/security-scanning.md.
#
# Environment:
#   SEC_BASE_SHA  scan only the commits after this one for secrets, with
#                 .betterleaks.toml and .betterleaksignore as they are at that
#                 commit and inline allow comments off (CI sets the PR base, so
#                 a PR cannot exempt the secret it adds)
#   GH_TOKEN      lets zizmor check actions against GitHub's advisories;
#                 without it zizmor runs its offline audits only
#   SEC_BLOB_URL  link findings to https://github.com/<owner>/<repo>/blob/<sha>
set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$ROOT"
BIN="$("$ROOT/scripts/sec/tools.sh" | tail -1)" || exit 2
OUT="$ROOT/target/sec"
SARIF="$OUT/sarif"
rm -rf "$SARIF"
mkdir -p "$SARIF"
gate=0

step() { echo; echo "==> $*"; }

step "opengrep: rule tests"
if ! "$BIN/opengrep" scan --test .opengrep/rules; then
  echo "error: an Opengrep rule test failed (.opengrep/rules/scarab.rs)" >&2
  exit 2
fi

step "opengrep: scan"
"$BIN/opengrep" scan --quiet --config .opengrep/rules/scarab.yaml \
  --exclude tests --exclude tests.rs --exclude test.rs --exclude .opengrep \
  --sarif-output="$SARIF/opengrep.sarif" crates

step "betterleaks: secrets in git history"
leaks_args=(--config "$ROOT/.betterleaks.toml" --log-opts="--full-history HEAD")
if [[ -n "${SEC_BASE_SHA:-}" ]]; then
  # A pull request: scan its commits with the BASE's config and ignore list,
  # and without inline `betterleaks:allow` comments, so nothing the PR adds
  # can exempt a secret the PR adds. With no config on the base yet, the
  # built-in rules apply.
  base="$OUT/betterleaks-base"
  rm -rf "$base" && mkdir -p "$base"
  git show "$SEC_BASE_SHA:.betterleaks.toml" > "$base/config.toml" 2>/dev/null \
    || printf '[extend]\nuseDefault = true\n' > "$base/config.toml"
  git show "$SEC_BASE_SHA:.betterleaksignore" > "$base/.betterleaksignore" 2>/dev/null || : > "$base/.betterleaksignore"
  leaks_args=(--config "$base/config.toml" --gitleaks-ignore-path "$base" --ignore-gitleaks-allow
              --log-opts="$SEC_BASE_SHA..HEAD")
fi
"$BIN/betterleaks" git . --no-banner --redact --exit-code 0 "${leaks_args[@]}" \
  --report-format sarif --report-path "$SARIF/betterleaks.sarif"

step "cargo-deny: advisories, licenses, sources"
"$BIN/cargo-deny" --locked --format sarif check advisories licenses sources > "$SARIF/cargo-deny.sarif" 2>/dev/null
if ! "$BIN/cargo-deny" --locked check licenses sources; then
  echo "error: cargo-deny licenses/sources failed: a license outside deny.toml's allow list or a crate from outside crates.io" >&2
  gate=1
fi

step "trivy: dependencies and configuration"
# deploy/kind, deploy/local*, deploy/test-services and dev/ run only on a
# developer's machine; their manifests trade hardening for a quick start.
# .trivyignore.yaml lists the checks that do not apply, each with its reason.
"$BIN/trivy" fs --quiet --scanners vuln,misconfig --ignorefile .trivyignore.yaml \
  --skip-dirs target --skip-dirs .workspaces --skip-dirs '**/node_modules' \
  --skip-dirs deploy/kind --skip-dirs 'deploy/local*' --skip-dirs deploy/test-services --skip-dirs dev \
  --format sarif --output "$SARIF/trivy.sarif" .

step "zizmor: GitHub Actions workflows"
zizmor_args=(--format sarif --no-exit-codes --no-progress)
[[ -z "${GH_TOKEN:-}" ]] && zizmor_args+=(--no-online-audits)
"$BIN/zizmor" "${zizmor_args[@]}" .github/ > "$SARIF/zizmor.sarif"

step "report"
ref="$(git rev-parse --abbrev-ref HEAD) @ $(git rev-parse --short HEAD)"
python3 "$ROOT/scripts/sec/report.py" "$SARIF" --root "$ROOT" \
  --html "$OUT/report.html" --summary "$OUT/summary.md" --ref "$ref" \
  ${SEC_BLOB_URL:+--blob-url "$SEC_BLOB_URL"} \
  --expect opengrep --expect betterleaks --expect cargo-deny --expect trivy --expect zizmor \
  --tool-version "betterleaks=$(sed -n 's/^BETTERLEAKS_VERSION=//p' "$ROOT/scripts/sec/tools.sh")" \
  --fail-on betterleaks
status=$?
echo
echo "report: $OUT/report.html"
if (( status == 2 )); then exit 2; fi
if (( status != 0 || gate != 0 )); then exit 1; fi
