# Handoff: what is left before 0.26.0

Written 2026-12-20, at main `c245b0a32` (v0.25.0 plus #346 and #347).

## Where things stand

- v0.25.0 is released: tag on `4938eb375`, release pull request #345. Images, the chart and the
  docs all published.
- Merged since then, and not released yet:
  - **#346 (`27436562f`)**: every YAML file goes through serde-saphyr in the new `scarab-yaml`
    crate. serde_yaml and unsafe-libyaml are gone from the tree, and the RUSTSEC-2024-0449
    exception is out of `deny.toml`. **This changes what some YAML files mean**; the CHANGELOG
    lists each change under Breaking changes.
  - **#347 (`c245b0a32`)**: closed 9 tickets: 12831fc, 10502a1, 1a98a32, 2edc898, 408e931,
    1b4f16f, b2ce2d6, 16d3986 and a5f2d1b. It also fixed the npm CVEs (security backlog item 3)
    and moved the actions to their current major versions; Dependabot #343 was closed in its
    favour.
- Main's push run for `c245b0a32` passed (ci, image, security), including the new
  build-push-action and setup-helm majors.
- No new migrations since 0.24.0, so the release needs no rollback line.
- `[Unreleased]` in CHANGELOG.md has these sections: Breaking changes, Security, Bug Fixes,
  Dependency and Misc. It has no Features section, so the docs-link check has nothing to check.

## To cut 0.26.0

Follow docs/RELEASING.md. In order:

1. **Flow audit** (required for a minor release). Run a Fable review with the standing flows
   plus the changes since 0.25.0 as its scope. The changes to cover:
   - YAML: the serde-saphyr reader, its options, the shared text check (control characters, lone
     CR, no document), path-aware errors and the Policy event scan on granit-parser.
   - Depot: the 411 for a length-less blob PUT, and every client sending a length (wsfetch, the
     Run file store, the drain).
   - Downloads: the 5-minute idle window, the slow-reader cut, download slots (16 per person, 128
     per replica) answering 429 or 503 with `Retry-After`, and browse and download answering 503
     on a storage error.
   - OIDC: the lenient `id_token` header read, plus the stricter checks #347 added. `iss` and
     `aud` are now required, and `nbf` and `azp` are checked. Ask the audit whether any supported
     provider (GitHub, Forgejo, Okta, Google, Entra) sends an `id_token` without `aud`.
   - A consumer whose need's snapshot is gone, and the Rerun that re-runs its producer.
   - The drain leak fix (10502a1).
   - The new `GET /v1/connections/{id}/installation` and the connection page.
   - aws-lc-rs as the rustls provider.
   - CI: label runs in their own concurrency group, `image/changes` in `required-checks.txt`, and
     main ignoring a validated-tree artifact that comes from a fork.

   Fix what it finds in the release pull request, or file a ticket for anything that needs a
   decision. Add its row to the table in RELEASING.md.
2. **Release pull request** on `release/v0.26.0`:
   - Rename `[Unreleased]` and bump the version in `Cargo.toml`, `Chart.yaml` (both fields), the
     chart README and `openapi.json`.
   - Run `just release 0.26.0`.
   - Open it **with the `ci:full` label**. The owner's flow: feature PRs merge on `changes`,
     `scan` and `test-and-coverage`, and only the release PR runs e2e. The e2e run is the first
     to exercise #346 and #347 on the kind stack.
3. Merge once `just pr <n>` is green, then tag the merge commit (RELEASING.md §3) after checking
   that its tree matches the release branch.

### Things the release notes must get right

- The YAML changes are the upgrade risk. The CHANGELOG tells authors to run `scarab validate`
  before they upgrade. Keep that line, and keep the examples.
- The Depot 411 breaks a wsfetch image older than 0.25.0. The chart's wsfetch tag now follows the
  server tag, but an operator who pins wsfetch separately must upgrade it. Check that the
  Breaking changes note says this.
- The OIDC `iss`/`aud` requirement: if the audit finds a provider without `aud`, decide before
  the release whether to relax it or document it.

## Not in 0.26.0 unless the owner says so

- **Small:**
  - 79c7855: two concurrent drain success POSTs for one fence can overwrite `commit.pack`. Older
    than 0.25.0; found in #347's review.
  - Moving `scarab-webauthn` from `ring` to aws-lc-rs so `ring` leaves the tree. Not filed yet.
    Check aws-lc-rs's RSA key limits first.
  - The web UI's dev-only criticals: vite 5 and vitest 2 need major bumps. Owner pick: their own
    batch.
  - dc03e80: block the node metadata endpoint (IMDS) for step Pods. It is planned after
    plugin-aws, because installs that use node roles may need it opt-in.
- **Owner decisions:**
  - 33fc3ab: the demo canary.
  - 5eeceea: the IRSA ServiceAccounts on placement profiles.
  - 7637936: approver groups.
  - 0a5b1b6: a Maintainer role.
  - 0543d7c: Depot read enforcement.
  - 184f790: the MCP e2e token store.
- **Live checks:** the code is merged and needs a real environment: 2199c2e, a501c6e, 19c3d42,
  1d983fd, 0221524, 9130efd, 20a9cec, 9f76ee1 and 14a694f. 14a694f checks that a Forgejo AGit-flow
  PR is not treated as the repository's own code. It is the one with trust impact, and the kind
  stack's Forgejo can run it.
- **Large builds:** 1656775, 625c337, 9c59274, a970d55, b4f62b0, b776d21 and cab52ae.
  b4f62b0 (plugin-aws) unblocks dc03e80 and the cloud identity work.
- **DAST** (security backlog item 7): Schemathesis against `openapi.json` on the kind e2e stack.
  This is design work; discuss it with the owner before building (`grill-me`).

## Gotchas from this session

- `just test` fails `scarab-storage-s3`'s `static_keys_win_else_the_ambient_chain_is_used` when
  the shell has aws-vault credentials (`AWS_*`). Run it with those variables unset.
- The `left_org` server tests can time out on the database (`PoolTimedOut`) when the machine is
  busy. They pass when run alone.
- `SCARAB_NO_FAIL_FAST=1 just test` runs the whole suite instead of stopping at the first
  failure.
- `git-bug bug close` is not a command and closes nothing. Use `git-bug bug status close <id>`.
- The `Main` ruleset requires `changes` and `scan`. Since #347, a label change no longer leaves a
  cancelled duplicate run. If a PR still shows BLOCKED with green checks, look for a cancelled
  `changes` job on its head commit and re-run that job (`gh run rerun --job <id>`).
- Only one worktree compiles at a time. `.workspaces/batch` holds the build output from this
  session; reuse it.
