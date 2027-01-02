# `just check [<recipe>]`: compile checks and the CI gates that are not test
# suites. Recipes run from the repository root.
set working-directory := '..'

# `just check` with no recipe.
[default]
[doc('cargo check --workspace')]
default:
    cargo check --workspace

# Install the repository's git hooks (.githooks): pre-commit runs
# `cargo check --tests` on each crate a commit touches. Applies to every
# worktree of this clone. Skip one commit with --no-verify or
# SCARAB_SKIP_PRECOMMIT=1; undo with `git config --unset core.hooksPath`.
[doc('Install the git hooks: pre-commit cargo-checks the crates a commit touches')]
hooks:
    git config core.hooksPath .githooks
    @echo "core.hooksPath = .githooks (pre-commit: cargo check --tests on touched crates)"

# The CI `clippy` job: every clippy warning is an error, tests included. The
# clippy version is pinned by rust-toolchain.toml. `cargo clippy --fix` makes
# the changes it is sure of. A lint that is wrong for one place gets
# `#[allow(clippy::<lint>)]` there, with the reason beside it.
[doc('cargo clippy on the workspace and its tests; a warning fails it')]
clippy:
    cargo clippy --workspace --all-targets -- -D warnings

# What CI checks besides the test suites: `cargo check`, clippy, then the contract gate
# (the CI `openapi-drift` job: rustfmt, then spec and client drift), the chart guard (a step of the CI `chart`
# job), the chart render check, and the tests of the merge gate (a step of the CI
# `changes` job), in that order; the first failure stops it.
# The chart recipes need helm + yq v4.
[doc('cargo check, then the clippy, fmt, openapi-drift, chart-immutable, chart-render and merge-gate gates')]
all: default clippy _fmt _openapi-drift _chart-immutable _chart-render _gate-tests

# The tests of `just pr` (scripts/pr_gate.py) and of the check that CI's three
# parts of `just test e2e` add up to all of it (scripts/e2e_parts.py).
[private]
_gate-tests:
    python3 -I scripts/test_pr_gate.py
    python3 -I scripts/test_e2e_parts.py

# Formatting gate (a step of the CI `openapi-drift` job). The rustfmt version is
# pinned by rust-toolchain.toml and the style edition by rustfmt.toml.
[private]
_fmt:
    cargo fmt --all -- --check || { echo "error: run 'cargo fmt --all' and commit the result" >&2; exit 1; }

# Contract gate (mirrors the CI `openapi-drift` job, ADR-0054): regenerate the
# OpenAPI spec and the generated TS client, then fail if either differs from
# what is committed. Full-route coverage is asserted by the test suite
# (tests/server/auth/step_up/routes.rs: route_table_equals_the_openapi_spec) — this gates DRIFT only.
[private]
_openapi-drift:
    #!/usr/bin/env bash
    set -euo pipefail
    echo "==> regenerating openapi.json"
    cargo run -p scarab-server -- --emit-openapi openapi.json
    git diff --exit-code openapi.json || {
      echo "error: openapi.json is stale — regenerate and commit it:" >&2
      echo "  cargo run -p scarab-server -- --emit-openapi openapi.json" >&2
      exit 1
    }
    echo "==> regenerating the UI client"
    npm --prefix ui/scarab-web-ui ci
    npm --prefix ui/scarab-web-ui run gen
    npm --prefix ui/scarab-web-ui run typecheck
    git diff --exit-code ui/scarab-web-ui/src/api/schema.ts || {
      echo "error: the generated TS client is stale — regenerate and commit it:" >&2
      echo "  npm --prefix ui/scarab-web-ui run gen" >&2
      exit 1
    }
    echo "==> no drift: openapi.json and schema.ts match the code"

# Chart guard (mirrors the CI `chart` job step): render the chart at two
# versions and fail if any immutable StatefulSet spec field differs — such a
# field makes every chart upgrade a rejected update. Needs helm + yq v4.
[private]
_chart-immutable:
    scripts/chart_statefulset_immutable.sh deploy/helm/scarab

# Chart render check: under login-on values, scarab.uiUrl reaches the ConfigMap
# as SCARAB_UI_URL, and each scarab.oauth.providers client secret reaches both
# the server Deployment and the Depot StatefulSet (whose config gate refuses
# the boot without them). Needs helm + yq v4.
[private]
_chart-render:
    scripts/chart_render_check.sh deploy/helm/scarab

# The CEL policy checker (ADR-0075) against the cel-spec conformance cases inside
# its subset. cel-rust's conformance/tests/gen embeds cel-spec's cases, so this
# needs a cel-rust checkout and no network:
#   git clone https://github.com/cel-rust/cel-rust && just check conformance cel-rust
# A relative <cel_rust> is read from the repository root.
[doc('The CEL policy checker against cel-spec conformance cases (needs a cel-rust checkout)')]
conformance cel_rust:
    #!/usr/bin/env bash
    set -euo pipefail
    out="${CARGO_TARGET_DIR:-target}/cel-conformance-cases.jsonl"
    # cargo runs the test from the crate directory: pass an absolute path.
    case "$out" in /*) ;; *) out="$PWD/$out" ;; esac
    mkdir -p "$(dirname "$out")"
    python3 -I crates/scarab-policy/tests/conformance/extract.py "{{cel_rust}}/conformance/tests/gen" > "$out"
    SCARAB_CEL_CONFORMANCE_CASES="$out" cargo test -p scarab-policy --test conformance -- --ignored --nocapture

# Architectural lints (github.com/deterministic-machines/deslop-please:
# module-cycle, tangle, field-leak, shallow-module, wide-directory, long-file).
# Two passes, because a run from the repository root reads only the Cargo
# workspace and finds no TypeScript: the Rust workspace, then the web UI from
# its own directory. Both passes run and the recipe fails if either reports.
# Findings kept on purpose are listed, with their reason, in
# .deslop-please.allow at the root and in ui/scarab-web-ui; a new finding
# still fails.
# Not part of `all` or CI: the tree has existing findings and CI does not
# install the binary. Install with `cargo install deslop-please`.
[doc('Architectural lints (deslop-please) on the Rust workspace and the web UI')]
slop:
    #!/usr/bin/env bash
    set -uo pipefail
    command -v deslop-please >/dev/null || { echo "error: deslop-please not found; run 'cargo install deslop-please'" >&2; exit 2; }
    status=0
    echo "==> Rust workspace"
    deslop-please --lang rust --allow .deslop-please.allow || status=1
    echo "==> ui/scarab-web-ui"
    (cd ui/scarab-web-ui && deslop-please --lang ts --allow .deslop-please.allow) || status=1
    exit $status

# Security scanners: Opengrep (our rules, .opengrep/rules), Betterleaks (secrets
# in git history), cargo-deny (RustSec, licenses, sources), Trivy (lockfile
# CVEs, Dockerfiles, the chart) and zizmor (workflows), at the versions and
# sha256s pinned in scripts/sec/tools.sh. Writes target/sec/report.html, one
# page with every finding. Fails on a secret, a license or crate source outside
# deny.toml, or a broken rule; other findings are reported. CI runs the same
# script plus CodeQL (.github/workflows/security.yml). See
# docs/security-scanning.md.
[doc('Security scanners; every finding in target/sec/report.html')]
sec:
    scripts/sec/scan.sh

# Critical CVEs with a fix in the published images of a tag (a version, `edge`
# or `sha-<sha>`), on both platforms, with the Trivy version
# scripts/sec/tools.sh pins. image.yml runs the same script on a release before
# its tag names an image, and image-scan.yml every week on the newest release.
[doc('Critical CVEs with a fix in the published images of a tag')]
images tag:
    scripts/sec/image_scan.sh \
      ghcr.io/thulasi-ram/scarab-server:{{tag}} \
      ghcr.io/thulasi-ram/scarab-results-sidecar:{{tag}} \
      ghcr.io/thulasi-ram/scarab-wsfetch:{{tag}} \
      ghcr.io/thulasi-ram/scarab-credential-server:{{tag}}
