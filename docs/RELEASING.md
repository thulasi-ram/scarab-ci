# Releasing

How to cut Scarab release `X.Y.Z`. A release is a `vX.Y.Z` tag on main; the
workflows do the rest.

## 1. Keep the changelog current

Every pull request with a change users can see adds a line to
[CHANGELOG.md](../CHANGELOG.md) under `[Unreleased]`, under the heading that
fits it. The headings come in this order, and a release leaves out the empty
ones:

| Heading | For |
|---|---|
| `### Breaking changes` | what an operator must do before or after the upgrade |
| `### Security` | a fix that stops a credential or secret reaching someone it shouldn't |
| `### Features` | something new a user can do |
| `### Enhancement` | an existing feature that works better or in more places |
| `### Bug Fixes` | other fixes |
| `### Tests` | new test tiers and scenarios |
| `### Documentation` | docs changes worth a line |
| `### Dependency` | a dependency or image replaced or upgraded |
| `### Misc` | other changes for people working on Scarab |

A Features entry links the docs page that explains it, as a docs-site URL
(`https://thulasi-ram.github.io/scarab-ci/usage/libraries/`, anchors allowed;
an ADR page counts) or `README.md#<anchor>`. Write the entries the way
[WRITING.md](WRITING.md) asks, and claim only what
[positioning.md](positioning.md) allows.

A release that adds migrations says under Breaking changes how to roll back
to the release before it: every revert script in
`crates/scarab-db-postgres/rollback/` it needs, newest first, on one line. A
version the line leaves out stays recorded, and the older server refuses to
start on a database with a migration it does not know. For 0.24.0 back to
0.23.3 the line is 0152, 0151, 0150, 0148, 0147, 0146, 0145, 0144; there is
no migration 0149.

## 2. Prepare the release pull request

On a branch from main:

1. Rename `## [Unreleased]` to `## [X.Y.Z] - YYYY-MM-DD`, add an empty
   `## [Unreleased]` above it, and update the compare links at the end of the
   file.
2. Bump the version in `Cargo.toml` (`workspace.package.version`), in
   `deploy/helm/scarab/Chart.yaml` (`version` and `appVersion`), in the install
   line of `deploy/helm/scarab/README.md`, and in `openapi.json`
   (`cargo run -p scarab-server -- --emit-openapi openapi.json`). Run
   `cargo check` so `Cargo.lock` follows.
3. If the UI changed, run `just docs screenshots` and look at the images
   before you commit them.
4. Run `just release X.Y.Z`. It checks:
   - `Cargo.toml` and both `Chart.yaml` fields say `X.Y.Z`;
   - `CHANGELOG.md` has a `[X.Y.Z]` section, and prints the Release text
     release.yml will write from it;
   - every Features entry under `[Unreleased]` and `[X.Y.Z]` links a docs page
     that exists;
   - a fresh capture of the mock UI matches every committed screenshot
     (diffs go to `target/release-screenshots/`; `just docs screenshots`
     recaptures them).

   It runs every check, then lists each as PASS or FAIL.

Merge the pull request once `just release X.Y.Z` and the required checks
(`just pr <n>`) pass.

### Flow audit (minor releases)

Reviews read a diff, so a flow that no diff touches is never read again. In
0.13.2 we found that the web UI's Run dialog had sent a commit instead of a
branch since July: manual runs got no secrets and Environments refused them.
Before each minor release (`X.Y.0`), one audit follows each flow below from
the click to the result: the request the UI sends, what the server checks
(step-up, admission, Environment rules, fork detection, policy), and what the
step gets.

- manual run, rerun, and "New run with these inputs";
- gate approve and reject;
- repository enable and its webhook;
- plugin install, upgrade and links;
- secrets and Environment edits.

Run it as a Fable review with these flows as its scope instead of a diff. Fix
what it finds before the release, or file a ticket for what needs a decision.
Name the audit, its date and its findings in the release pull request.

| Date | Release | Findings |
|---|---|---|
| 2026-12-05 | 0.13.2 (first run, after the release) | 2 high, 17 medium, 22 low; git-bug a1bc9e9, bc5bfbb, 3558d96, 062187a, 976a8e9, 75ecb50, 0364456, 8d1b97b |
| 2026-12-06 | 0.14.0 | 0 high, 10 medium, 52 low, and 14 findings of 2026-12-05 not or only partly fixed; fixed in the release pull request #284, two left for an owner decision |
| 2026-12-11 | 0.18.0 | 0 high, 3 medium, 17 low; fixed in the release pull request #294 except L17d, an owner decision built with plugin-aws (git-bug b4f62b0); a review of the fixes found 1 medium and 7 low, fixed there too |
| 2026-12-12 | 0.19.0 | 0 high, 0 medium, 5 low; L2–L5 fixed in the release pull request; L1 (a condition approves a gate on a Run started by a token) documented by the owner's decision. The `depot-down` run before it found the CAS GC forgetting every snapshot root during a Depot outage, fixed there too; git-bug 12831fc and 10502a1 filed |
| 2026-12-13 | 0.20.0 | 1 high, 2 medium, 8 low, scoped to the flows and to `replace-waiting` (ADR 0092); all fixed in pull request #302 (the high and one medium were in `cancel-in-progress`, which could cancel a deploy holding its group); a review of the fixes found 2 medium and 7 low, fixed there too, two documented in ADR 0092 |
| 2026-12-16 | 0.21.0 | 0 high, 0 medium, 3 low, scoped to the flows and to the changes since 0.20.0 (plugin OAuth loopback redirects, the org visitors list): L1 org-visit throttle growth from unknown org names, L2 external gate verdicts not tied to a wait (optional `attempt`), L3 no way for a Policy to refuse self-approval (`run.started_by`, `run.restarted_by`); all fixed in the release pull request. A review of the fixes found 2 medium and 5 low, fixed there too |
| 2026-12-16 | 0.22.0 | 0 high, 1 medium, 6 low, scoped to the flows and to the changes since 0.21.1 (per-org loopback switch, org-scoped person search, link-time org memberships, guarded-off Steps per ADR 0093, required external gate `attempt`); the medium (no released deprecation window for `attempt`) shipped as decided by the owner, with the CHANGELOG naming the extra API token a tool needs; the lows (rerun preview, org-name exactness and authorizing the canonical org on people endpoints, rolling-upgrade note, an unrecorded loopback switch-off, stale comments) fixed in the release batch |
| 2026-12-17 | 0.23.0 | 0 high, 0 medium, 4 low, scoped to the flows and to the changes since 0.22.0 (`skip_when` per ADR 0094, `approve_when` rules per ADR 0095): L1 an Ask anyway lost when the scheduler brought back a gate it had skipped as no longer needed, L2 a Retry after a person rejected the gate decided `skip_when` again and turned the Run green (built as "a person's rejection holds for the rest of the Run"), L3 no rolling-upgrade note for `skip_when`, L4 Ask anyway had no confirm step; all fixed in the release pull request. A review of the fixes found 1 high, 2 medium and 2 low, fixed there too |
| 2026-12-20 | 0.24.0 | 0 high, 4 medium, 14 low, scoped to the flows and to the changes since 0.23.0 (matrix lists per ADR 0095 §1, file parameters per ADR 0096, plugin connections per ADR 0097): M1 0146 revert order, M2 an empty matrix filter approving or skipping, M3 upload error text, M4 parallel uploads; three lows decided by the owner (L1 suspended connection refuses a pass, L2 name is the identity, follow-up git-bug 5a5a191, L3 run.files.read); all fixed in pull request #337 |
| 2026-12-20 | 0.25.0 | 1 high, 2 medium, 8 low, scoped to the flows and to the changes since 0.24.0 (streamed downloads, Depot body limits and upload budget, the https rule for login providers, plugin gate connections, dependency updates, file splits): H1 a blob upload cut off mid part upload left the open pack writer to file the retry at wrong offsets, M1 an empty connections document refused boot, M2 a full Depot upload budget restarted whole drain legs; L1 (rolling-upgrade and HTML report notes), L2 (a pass with an unbound chosen connection), L4 (connection errors repeating values) and L6 (`SCARAB_OAUTH_ALLOW_HTTP` spellings) fixed in the release pull request; L3, L7, L8 filed as tickets, L5 left to the `ci:full` run. A review of the fixes found 1 medium, 8 low and 3 notes, fixed there too except one low kept as designed (a wait that chose `default` in an empty slot cannot pass once the slot holds a connection, the rule the gate is reached under) |
| 2026-12-22 and 2026-12-23 | 0.26.0 | 0 high, 0 medium, 3 low, scoped to the flows and to the changes since 0.25.0 (the YAML reader, the Depot's Org scope, plugin exchanges): L1 installed libraries not covered by the changelog's upgrade check, L2 a host template offered as a link URL, L3 the step-up rule for a plugin upgrade not naming the step credential registration; all fixed in the release pull request. What was added after it (roles, sandbox credentials, node metadata, groups as approvers per ADR 0098, library permissions per ADR 0099) had its own red teams: 0 high, 1 medium, 10 low, fixed there too, except that a library's repository is known by its name and not its id (git-bug 221ee73) and that an identity cannot yet be limited to one library (git-bug 488444c). A last pass over the fixes and over the flows the new parts share found nothing |
| 2026-12-23 | 0.27.0 | 0 high, 1 medium, 6 low, over the flows and the changes since 0.26.0 (library repository ids, identities limited to one library, optional and required library secrets, the Depot's own Secret, the config export). The medium: a fetch that got no repository id skipped the rule that a newer repository asks again. All fixed in the release pull request. A correctness review beside it found that servers starting together deadlock on an index build, reproduced and fixed there. The audit read the server side; the UI's requests were not replayed |
| 2026-12-23 | 0.28.0 | 0 high, 0 medium, 13 low over three passes, scoped to the changes since 0.27.0 (readable plugin addresses per ADR 0102, org settings from the chart per ADR 0101, the check before an upgrade, the config export, the trust rule docs), all fixed in the release pull request or accepted: a name clash still refuses the start (owner's decision), and a grant refreshed at a 0.27 replica ends. A correctness review beside it: 13 findings over two passes, fixed there too. Both read the code, and the review also rendered the chart |
| 2026-12-25 | 0.30.0 | 0 high, 0 medium, 5 low, over the flows and the changes since 0.29.1 (the settings screens, directories stored once per Run, repository ids and identity conflicts, privileged-only placement): L1 an Environment's unsaved bar that could not be saved, L2 a duration such as `+2` days sent as 2 seconds, L3 and L4 the upgrade and rollback notes for `privileged_only`; all fixed in the release pull request. L5 (a Run that spells its repository in another case gets no repository id) cannot happen: such a Run is refused. The audit read the code and replayed no request; it compared the calls of the rebuilt screens and read the Environment and cloud identity ones in full |
| 2026-12-26 | 0.31.0 | 0 high, 0 medium, 6 low, over the flows and the changes since 0.30.0 (idempotency keys, whose Run's status a commit shows, placement profiles for forks, the Project and repository id in certificates, moves and check lanes): L1 a key held for 10 minutes after one failed read, L4 a bulk move not waited for at shutdown, L6 messages a rollback left pending, L2, L3 and L5 the upgrade notes; all fixed in the release pull request. The audit read the code, replayed no request and did not render the chart; gates, repository enable, plugins and secrets were read only where they changed |
| 2026-12-27 | 0.32.0 | 0 high, 0 medium, 5 low, over the flows and the changes since 0.31.1 (idempotency keys for API tokens, statuses of refused Runs): L1 a token's first use dropped after a second failed write, L2 and L3 wrong or missing changelog notes, L4 a malformed key refused on routes that take none, L5 a promise in the web UI that an old server does not keep; all fixed in the release pull request. The audit read the code and replayed no request; gates, repository enable, plugins, secrets and Environments did not change and were not read again |
| 2026-12-29 | 0.33.0 | 0 high, 0 medium, 4 low, over the flows and the changes since 0.32.1 (audit records, cloud identity targets, sign-in records, sending events, the Run indexes): L1 the new limit on idle transactions could free an Environment's name in the middle of a Duplicate or a cascading delete, L2 a later save of a cloud identity wrote over an earlier one, L3 the rollback note left out Runs that name a target, L4 a webhook made but not recorded had no audit record; all fixed in the release pull request. The audit read the code and replayed no request; unchanged handlers and the relay's delivery loop were not read again. Reviews beside it: the owners list check in open sessions, 5 low, fixed; identities usable before approval, which came after the audit, in design and in code, no high left, all fixed or accepted there |
| 2026-12-30 | 0.34.0 | 0 high, 0 medium, 2 low, over the changes since 0.33.0 (ending sessions, the deletion of ended tokens and sent messages, the report on old Runs, retention profile periods, artifact keys) and the flows they touch: L1 the rollback note left out what 0.33 answers to the key of a deleted token, L2 a Gate decision made with a token lost the token's name once the token was deleted; both fixed in the release pull request. The audit read the code and replayed no request; manual runs, gates, repository enable, plugins, secrets and Environments did not change and were not read again |
| 2026-12-31 | 0.35.0 | 0 high, 0 medium, 6 low, over the changes since 0.34.0 (secret and JSON launch parameters, redaction inside JSON secrets, the secret boxes) and the flows they touch: L1 and L6 the upgrade and rollback notes left out Pipeline files with `format:` and Policies that read `secret_inputs`, L3 the values of a Run that failed while it was being created stayed for the whole period, L4 the changelog did not say that a string that is no secret is replaced too, L5 autocorrect was on in a secret box; all fixed in the release pull request. L2 (an optional JSON input that cannot be left empty) cannot happen: an optional input needs a default. The audit read the code and replayed no request; repository enable and plugin install did not change and were not read again |
| 2027-01-01 | 0.36.0 | 0 high, 1 medium, 8 low, over the changes since 0.35.0 (`secret: true` on text, number and file inputs, secret inputs in libraries and plugin gates, a secret input that is no Environment authority) and the flows they touch. M1: the changelog did not say that a `gate: manual` with only such Steps after it loses the Environment's approver rules. L1, L2, L3 and L6: the upgrade and rollback notes left out `replace-waiting` groups, plugins and libraries with a secret input, and clients of 0.35; L4 a note on a plugin gate that stayed after the secret could be read again; L5 `scarab run --describe` did not say that an input is secret; L7 a Policy could not see the secret inputs of a plugin gate; all fixed in the release pull request. L8 (a plugin upgraded while its gate waits gets the secret) is accepted: an org admin approves the upgrade, and the name of an uninstalled plugin cannot be used again. The audit read the code and replayed no request; repository enable, plugin links and the secrets and Environment editors did not change and were read only where the change touches them |
| 2027-01-01 | 0.37.0 | 0 high, 1 medium, 8 low, over the changes since 0.36.0 (service accounts, tokens made for an agent, the Run pipeline page, `display_category`) and the flows they touch. M1: **Read the form again**, after the branch moved, kept a typed secret for a commit that may send it to other Steps. L1 the branch picker took no name that was not in its list; L2, L6 and L8: the upgrade and rollback notes left out open browser tabs, what a service account is after a rollback and a later upgrade, and an older CLI; L4 a Run said that an agent's token was the person's own; L5 that token shared its owner's Idempotency keys. All fixed in the release PR. L7, that the guard would write a service account's events with no org, has no effect in this release: a service account only reads, and is refused before the guard writes one. It is ticketed for the stage that lets it write. L3, suspected, is no finding: a file given to a Run through a file input is never in a Step's stored Workspace, so a service account cannot read it there. Read in code: no request was replayed. |

## 3. Tag

```sh
git checkout main && git pull
git tag -a vX.Y.Z -m "vX.Y.Z"
git push origin vX.Y.Z
```

The tag starts two workflows:

- `image.yml`, in this order:
  1. checks the versions and the changelog section, and builds the four images;
  2. writes an SBOM for each image and platform, and scans the images. A critical
     finding that has a fix stops here (see below);
  3. attests and signs each image's digest, and then gives it the tags `X.Y.Z`,
     `X.Y` and `latest`;
  4. publishes the chart to `oci://ghcr.io/thulasi-ram/charts/scarab` and signs
     its digest;
  5. calls `release.yml`, which creates the GitHub Release. Its text is the
     `[X.Y.Z]` section of CHANGELOG.md, the install lines, the digest of each
     image and of the chart, and GitHub's list of merged pull requests. The
     SBOMs are its assets.

  The Release comes last because it names the digests: when it exists, all it
  names is public and signed. The clone and build libraries are
  released from github.com/scarab-ci/source and github.com/scarab-ci/image.
- `docs.yml` publishes the docs for the `X.Y` line. Between releases it publishes the docs of main as **latest (beta)**
  (`/scarab-ci/beta/`) when a merge changes them; the site opens on the highest release.

### When the scan stops a release

The `scan` job of the `image` run is red, and its job summary lists the findings.
Nothing with the version in its name was published. Fix the finding on main
([security-scanning.md](security-scanning.md#the-published-images)), and release
the next patch version. To avoid it, look at the last `image` run on main before you
tag: the same scan ran there and left a warning.

### After a release

Check one image the way a user would, with the commands in
[Verify a release](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#verify-a-release).

To change the Release text afterwards, edit CHANGELOG.md on main and edit the
Release by hand; a re-run leaves an existing Release's text as it is. If a failed
job has to be run again, use **Re-run failed jobs**. A re-run of all jobs builds
new images with new digests and moves the version tags to them; the `release`
job then fails until you put the new Digests table, which it prints, into the
Release text.
