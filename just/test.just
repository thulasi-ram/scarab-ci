# `just test [<recipe>]`: the test tiers. Recipes run from the repository root.
set working-directory := '..'

# macOS: keep the machine awake while a suite runs (see `rust` below).
awake := if os() == "macos" { "caffeinate -i " } else { "" }

# `just test` with no recipe: the workspace suite (`just test rust`), then the
# UI no-DOM suite (vitest). Stops at the first red suite.
[default]
[doc('The Rust suite, then the UI no-DOM vitest suite')]
default: rust _vitest

# The workspace suite against the compose Postgres and MinIO (brought up on
# demand by deploy/test-services/env.sh), so the PG- and S3-backed tests run,
# mirroring the CI `test-and-coverage` job. Uses nextest when installed, plain
# `cargo test` otherwise.
#
# With a filter it is the tight loop for one test or a group:
# `just test rust cas_gc`. The filter is a nextest substring match on the test
# name (`-E 'test(~<filter>)'`), or cargo test's name filter without nextest.
# `SCARAB_NO_FAIL_FAST=1 just test rust` runs every test past a failure, to
# list all failures at once.
# Most PG-backed tests get a copy of one migrated database
# (crates/scarab-testkit/src/postgres.rs). `SCARAB_TEST_NO_TEMPLATE=1 just test
# rust <filter>` runs the migrations for each test instead, to ask whether a
# failure comes from the copy.
# On macOS the suites run under `caffeinate -i`: an idle sleep in the middle of
# a run froze every Playwright worker for 15 minutes (git-bug 6a94897).
[doc('The Rust workspace suite (compose Postgres + MinIO); optional nextest filter')]
rust filter="":
    #!/usr/bin/env bash
    set -euo pipefail
    . deploy/test-services/env.sh
    filter="{{filter}}"
    if command -v cargo-nextest >/dev/null 2>&1; then
      {{awake}}cargo nextest run --workspace ${SCARAB_NO_FAIL_FAST:+--no-fail-fast} ${filter:+-E "test(~$filter)"}
    else
      echo "warning: cargo-nextest not installed (https://nexte.st) — falling back to cargo test" >&2
      cargo test --workspace ${filter:+-- "$filter"}
    fi

# The Stateright models in experiments/gate-model (gates, Reruns, shared
# services; how a Check lane's verdict reaches the forge): every fixed model
# passes and every seeded bug is found. A Cargo workspace of its own, not part
# of `just test` or CI; run it after a change to admission, gates, Reruns or the
# forge status drain, and bring the model up to date with the change.
[doc('The Stateright models of the scheduler (experiments/gate-model)')]
model:
    cargo test --release --manifest-path experiments/gate-model/Cargo.toml

# UI no-DOM suite (test-strategy Phase 3, base of the UI pyramid): vitest over
# the run-detail derivations — event folding, Takes, attempts, logs, DAG layout.
# No jsdom, no browser, no server; runs in under a second.
[private]
_vitest:
    npm --prefix ui/scarab-web-ui ci
    npm --prefix ui/scarab-web-ui test

# Both UI tiers: the no-DOM vitest suite above, then the browser suite (top of
# the UI pyramid), the 2 Playwright specs against mock mode. Playwright boots
# its own Vite dev server on :4173, so nothing else is needed. The first run
# downloads Chromium.
[doc('UI vitest suite, then the Playwright browser specs against mock mode')]
ui: _vitest
    npx --prefix ui/scarab-web-ui playwright install chromium
    {{awake}}npm --prefix ui/scarab-web-ui run test:e2e

# Every live suite (test-strategy Phase 2) against the kind release in its e2e
# mode: own database `scarab_e2e` and bucket `scarab-e2e`, plugins on, and TLS
# in front of the in-cluster Forgejo, with a certificate of the stack's own.
# Passes: the scarab-e2e crate, the Forgejo adapter against the real Forgejo,
# Forgejo onboarding, the forge_token cases over https, the executor's
# and the plugin runtime's live cluster suites, the Argo CD plugin against a
# fake Argo CD (deploy/kind/plugin-verify.sh), the browser cases against the
# web UI the release serves (ui/scarab-web-ui/e2e-live), a backup restored as a
# second release (deploy/kind/restore.sh), crash_resume (it
# SIGKILLs the server from the kind node), and last the cases that need a person,
# with login turned on for the release (deploy/kind/signed-in.sh). See
# deploy/kind/e2e.sh.
# CI runs this recipe (.github/workflows/e2e.yml): on a pull request as three jobs,
# `just test e2e part=a`, `part=b` and `part=c`, each with a cluster of its own,
# and weekly as one. deploy/kind/e2e-passes.sh says which pass is in which part;
# the depot-authz gate is in each. Zero auto-retries: a red run
# is a real bug, not flake to mask. Every pass runs; the exit code is non-zero
# when any failed. The release stays in e2e mode afterwards; `just stack up`
# switches it back.
# The depot-authz gate runs around the passes: no Step may read a blob its
# workspace token does not cover (`workspace.blobAuthz`), and one read made on
# purpose must be counted. `just test e2e depot-authz` runs it alone.
# Usage: `just test e2e` | `just test e2e part=b` | `just test e2e crash_resume`
# (a nextest filter,
# applied to every nextest pass; the Argo CD, browser, restore and signed-in passes
# run only when the filter is part of their name, `plugin-argocd`, `web-ui`,
# `restore` and `signed-in`).
[doc('Every live suite against the kind release in e2e mode (CI runs this too)')]
e2e filter="":
    bash deploy/kind/e2e.sh "{{filter}}"

# ADR-0077 ranks 1 to 4 on the kind release: switch it to chaos mode
# (database `scarab_chaos` and bucket `scarab-chaos` through toxiproxy, 2
# servers, 2 Depot replicas), run three chained Runs under one fault per
# scenario, and check the invariants (crates/scarab-chaos). Rank 1 deletes a
# Depot Pod with grace 0 mid-drain and mid-feed; rank 2 runs two server
# replicas with no fault, then SIGKILLs the replica driving a drain, then
# (`kill-tailer`) the replica storing a printing step's log, and checks the
# log is whole or marked and its secret stored nowhere; rank 3 cuts Postgres
# off for 45 s mid-drain, from the servers (`pg-servers`) or from the Depot
# (`pg-depot`), and no server or Depot may restart; rank 4
# SIGSTOPs the scheduler leader past its lease; `pause-node` freezes the kind
# node mid-drain for longer than the lease but shorter than the Pod's grace;
# `depot-down` scales the Depot StatefulSet to zero for 240 s while a consumer
# fetches, then back, and every Run must still succeed (GH 298).
# Every scenario also checks that no Step read a blob its workspace token does
# not cover, on any Depot replica (B1, `workspace.blobAuthz`), and the recipe
# ends with one such read made on purpose, which each replica must count.
# `all` runs those ten (about 80 minutes); `rank1`, `rank2`, `rank3` and
# `rank4` run one rank. Switches back to the mode that was active before (dev or dogfood; else dev)
# and runs `just stack demo` there. Scenario files land in deploy/kind/.chaos
# (or $SCARAB_CHAOS_DIR). Exit 1 means a verdict failed, 3 that a scenario was
# inconclusive (its fault did not land in its window). See deploy/kind/chaos.sh.
# Usage: `just test chaos` | `just test chaos rank2` | `just test chaos mid-feed 7` |
# `just test chaos kill-tailer` | `just test chaos rank3` (about 6 minutes) |
# `just test chaos pause-node` (about 8-10 minutes) |
# `just test chaos depot-down` (about 12 minutes) |
# `just test chaos replay <scenario.json>`.
[doc('Fault tier (ADR-0077 ranks 1 to 4): one fault per scenario, then the invariant checker')]
chaos what="all" seed="1":
    bash deploy/kind/chaos.sh "{{what}}" "{{seed}}"

# The API against openapi.json on the kind release: switch it to its api mode
# (database `scarab_api` and bucket `scarab-api`, both emptied first), fill it,
# cut the server and the test off from every address outside the cluster and
# prove that, call every operation without a good credential and as a Reader who
# lacks the role, and run Schemathesis as nobody, a Reader, an Admin and without
# login. The report lands in target/api-test, and only when no credential is in
# it. Exit 0 no new failure, 1 a finding, 2 the API was not tested, or not all of
# it. The same seed sends the same requests, apart from the ids of the data. At
# the end the server stays in api mode, cut off: `just stack up` goes back to
# dev. See deploy/kind/api-test.sh and deploy/kind/README.md.
# Usage: `just test api` | `just test api 7` | `SCARAB_API_RECORD=1 just test api`.
[doc('The API against openapi.json, with Schemathesis; optional seed')]
api seed="1":
    bash deploy/kind/api-test.sh "{{seed}}"

# Re-record the Forgejo compare answers the changed-paths tests of
# crates/scarab-forge-forgejo read (ADR-0081): builds a fast-forward merge, a
# forced push and a `git pull` merge pushed back in the repo
# `<admin>/record-compare` of the in-cluster Forgejo, and writes each compare
# answer and the ids to crates/scarab-forge-forgejo/tests/fixtures. Needs the
# kind stack (`just stack up`); deletes the repo on exit and changes nothing
# else in the cluster. Review the diff and commit it. See
# deploy/kind/record-compare.sh.
[doc('Record the Forgejo compare fixtures from the kind stack (ADR-0081)')]
record-compare:
    bash deploy/kind/record-compare.sh

# Re-record what Forgejo says of a pull request opened by a push to
# refs/for/main by someone who may only read the repository (git-bug 14a694f):
# runs that one live test of crates/scarab-forge-forgejo against the in-cluster
# Forgejo, and writes the webhook delivery and the API's answer to
# crates/scarab-forge-forgejo/tests/fixtures, without the stack's URLs, emails
# and tokens. Needs the kind stack (`just stack up`), and a stack brought up
# after the seed gained verify-org/team-repo's Pipeline. Review the diff and
# commit it. See deploy/kind/record-agit.sh.
[doc('Record the Forgejo AGit pull request fixtures from the kind stack')]
record-agit:
    bash deploy/kind/record-agit.sh

# Re-record the denials Kubernetes' built-in admission gives a Pod create, which
# the k8s_overlay classifier tests of crates/scarab-executor-k8s read (git-bug
# 1d983fd): a ValidatingAdmissionPolicy (with and without `reason: Forbidden`),
# a ResourceQuota, a LimitRange and Pod Security `restricted`, each applied
# alone in the throwaway namespace `scarab-record-denials`, with the create and
# the dry-run create answers written to
# crates/scarab-executor-k8s/tests/fixtures/denials. Needs the kind stack
# (`just stack up`); deletes the namespace and the policy at the end and changes
# nothing else. Review the diff and commit it. See deploy/kind/record-denials.sh.
[doc('Record the built-in admission denial fixtures from the kind cluster')]
record-denials:
    bash deploy/kind/record-denials.sh

# Record the denials of admission policies that are not part of Kubernetes, for
# the same tests (git-bug 1d983fd): Kyverno, Gatekeeper, and a ResourceQuota
# with a scope. Kyverno and Gatekeeper install cluster-wide CRDs, roles and
# webhooks, so this runs in a kind cluster of its own, `scarab-denials`, and
# does not touch the kind stack. Pulls the two charts (pinned by sha256) and
# their images. Deletes nothing: the cluster stays, and the last lines printed
# are the command that deletes it. Review the diff and commit it. See
# deploy/kind/record-webhook-denials.sh.
[doc('Record the Kyverno, Gatekeeper and scoped quota denial fixtures from a kind cluster of their own')]
record-webhook-denials:
    bash deploy/kind/record-webhook-denials.sh

# Probe whether rootless BuildKit runs with its process sandbox on the kind
# node (git-bug dfa1b5f): the build library's BuildKit image, run the way the
# executor runs a `rootless-buildkit` sandbox, once as today
# (--oci-worker-no-process-sandbox) and in variants with `hostUsers: false` +
# `procMount: Unmasked` and no flag. Each Pod builds a Dockerfile whose RUN
# prints `ls /proc` and every visible pid's cmdline; each variant is first
# dry-run created at Pod Security restricted, baseline and privileged. Needs the
# kind cluster (`just stack up`); runs in the throwaway namespace
# `scarab-buildkit-probe`, deleted at the end, and pulls nothing. Output in
# deploy/kind/.state/buildkit-sandbox/. `just test buildkit-sandbox b` runs
# one variant. See deploy/kind/buildkit-sandbox.sh.
[doc('Probe rootless BuildKit with its process sandbox in a user-namespaced Pod on kind')]
buildkit-sandbox *variants:
    bash deploy/kind/buildkit-sandbox.sh {{variants}}

# Coverage run (mirrors the CI `test-and-coverage` job): the suite under
# cargo-llvm-cov against the compose Postgres AND MinIO, per-crate summary, and
# REGENERATES docs/audits/coverage-baseline.toml — review + commit the baseline
# deliberately. Requires cargo-nextest + cargo-llvm-cov.
#
# The SCARAB_TEST_REQUIRE_* flags are set here and NOT in `just test`, on
# purpose. This recipe writes the floor the CI ratchet then enforces: a run that
# quietly skipped the PG- or S3-backed tier would bake that narrower suite in as
# a permanently lowered baseline, and the loss would look like a real coverage
# level rather than an absent service. A red run is the only safe failure here.
[doc('The suite under cargo-llvm-cov; regenerates the coverage baseline')]
coverage:
    #!/usr/bin/env bash
    set -euo pipefail
    . deploy/test-services/env.sh
    export SCARAB_TEST_REQUIRE_PG=1
    export SCARAB_TEST_REQUIRE_S3=1
    cargo llvm-cov nextest --workspace \
      --ignore-filename-regex 'crates/scarab-testkit/|/tests/' \
      --lcov --output-path target/lcov.info
    python3 scripts/coverage_ratchet.py target/lcov.info docs/audits/coverage-baseline.toml --write
