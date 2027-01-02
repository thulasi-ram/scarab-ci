# Security scanning

`just check sec` runs five scanners over your checkout and writes every finding
to one page, `target/sec/report.html`. CI runs the same script plus CodeQL on
every pull request, on every push to main, and on Monday mornings, so a new
advisory against an unchanged tree still shows up.

```
$ just check sec
...
betterleaks  no findings
cargo-deny   19 high, 4 medium
opengrep     2 medium
trivy        3 critical, 37 high, 45 medium, 46 low
zizmor       50 high, 22 medium, 2 low
report: target/sec/report.html
```

It takes about ten seconds once the tools are downloaded.

## What runs

| Tool | Looks at | Config |
|---|---|---|
| [Opengrep](https://github.com/opengrep/opengrep) | `crates/` with our own rules: TLS checks turned off, `sh -c` with a script built at run time, `==` on a secret | `.opengrep/rules/` |
| [Betterleaks](https://github.com/betterleaks/betterleaks) | secrets in the git history: on a PR the commits it adds, otherwise all of main | `.betterleaks.toml` |
| [cargo-deny](https://github.com/EmbarkStudios/cargo-deny) | `Cargo.lock` against the RustSec advisories, dependency licenses, crate sources | `deny.toml` |
| [Trivy](https://github.com/aquasecurity/trivy) | known CVEs in `Cargo.lock` and the npm lockfiles; misconfigurations in `docker/`, the Helm chart and `deploy/demo-oracle` | flags in `scripts/sec/scan.sh` |
| [zizmor](https://github.com/zizmorcore/zizmor) | the GitHub Actions workflows: unpinned actions, template injection, token permissions | none |
| [CodeQL](https://codeql.github.com/) (CI only) | Rust, the web UI's TypeScript, and the workflows, with data-flow queries such as `rust/sql-injection` | `.github/workflows/security.yml` |

Trivy and cargo-deny both read `Cargo.lock` on purpose. They use different
advisory databases: on 2026-12-20 Trivy reported a `jsonwebtoken` advisory
(CVE-2026-25537) that RustSec does not list.

Opengrep has no rule for SQL built with `format!`. The workspace has about 130
such calls, and they splice constants such as column lists, not input. A
pattern rule cannot tell the two apart; CodeQL follows the data, so it covers
that case.

## What fails the build

The `security / scan` job fails on:

- any Betterleaks finding. A secret in the history has to be rotated, and
  deleting the line does not remove it from git;
- a dependency license outside `deny.toml`'s allow list, or a crate from
  somewhere other than crates.io;
- an Opengrep rule whose tests fail, or a scanner that crashes.

Everything else is reported and does not fail the job. The tree starts with a
backlog (see the first report), and failing every PR on it would teach people
to ignore the job. On a pull request, GitHub code scanning marks the alerts
that PR adds, so new problems still show up in review.

## The published images

The scanners above read the checkout. `scripts/sec/image_scan.sh` runs Trivy on
a built image, by digest and for both platforms: its Debian or Alpine packages,
and the Rust crates that
[cargo-auditable](https://github.com/rust-secure-code/cargo-auditable) lists in
each binary. It fails on a **critical finding that has a fix**, and on an image
it could not scan. Findings without a fix do not fail, because we could do
nothing about them.

| When | Where a failure shows | Is the image public by then? |
|---|---|---|
| a push to main (`image.yml`, job `scan`) | a warning on the run; `edge` is published | yes |
| a `v*` tag (same job) | the `image` run of the tag is red | Only by digest and as `candidate-<commit>`. No other tag, no chart and no GitHub Release names it, and it is not signed |
| Mondays, on the newest release (`image-scan.yml`) | the `image-scan` run is red, and GitHub mails the person who last edited its schedule | yes, since the release |

The table of findings is in the run's job summary. `just check images <tag>` runs
the same scan from your machine, and a manual run of `image-scan` takes a tag.

To fix one: bump the base image or the crate, and release. An exemption goes in
`.trivyignore.yaml`, with its reason.

## The running API

The scanners above read files. `just test api` calls a running server: every
operation of `openapi.json` without a good credential, and those a Reader has no
role for as a Reader, then requests that
[Schemathesis](https://schemathesis.io) makes from the document, as nobody, a
Reader and an Admin, and without login. It needs the local kind stack. CI runs it on
Tuesdays (`.github/workflows/api-test.yml`), and by hand, and it blocks no pull request.

A failure is fixed, or accepted in `deploy/kind/api-test/known-failures.json`
with a reason and an end date. What it checks, how to read the report and how to
accept a failure:
[`deploy/kind/README.md`](../deploy/kind/README.md#just-test-api).

## Base images

Each `FROM` in `docker/` names a tag and the digest of its multi-arch index, so a
build gets the base we looked at and not the one pushed an hour ago. Dependabot
opens a pull request for a newer digest or tag once a week, when it is at least
14 days old (`.github/dependabot.yml`). The pull request builds the images.

Two limits. A base that is rebuilt every week is often younger than 14 days when
Dependabot looks, so its pin moves less often. And a fix in a base does not
wait for Dependabot when the weekly scan reports it: take the digest from

```sh
docker buildx imagetools inspect debian:bookworm-slim --format '{{.Manifest.Digest}}'
```

and change every Dockerfile that names it. `docker/runtime` has to have the same
Debian base as `docker/server`.

## Where to read the results

- **The report.** Locally, `target/sec/report.html`. In CI, the
  `security-report` artifact on the workflow run. It is a single HTML file:
  filter by tool, severity or text, and each finding links to its line.
- **The Security tab.** Every tool's SARIF is uploaded to GitHub code scanning,
  where you can dismiss an alert with a reason.
- **The job summary.** A count per tool and severity at the top of each run.

## Handling a finding

- **A dependency advisory:** `cargo update -p <crate>`, or bump the parent
  crate. If no fix exists and the code path is not reachable, add the id to
  `ignore` in `deny.toml` with the reason and a date to look again. Trivy also
  reports a crate that is in `Cargo.lock` and never built; that one goes in
  `.trivyignore.yaml`, by package version.
- **A Trivy check that does not apply:** add it to `.trivyignore.yaml` with the
  files it is about and the reason.
- **A secret:** rotate it first. Then add the finding's fingerprint to
  `.betterleaksignore` so the old commit stops failing the scan. A fake value
  in a test can carry a `betterleaks:allow` comment. On a pull request both
  are read from the base branch, and allow comments are ignored, so an
  exemption takes effect only after it is merged.
- **An Opengrep false positive:** put a `nosemgrep: <rule>` comment with the
  reason on the line. The scan leaves that finding out of the report and of
  what it uploads, and prints how many it left out for each tool, as in
  `opengrep     no findings (2 suppressed, left out)`.
- **A CodeQL false positive:** dismiss it in the Security tab with the
  reason. If a rule is wrong more often than right, fix the rule and
  add the case to `.opengrep/rules/scarab.rs`.

## Pinned versions

`scripts/sec/tools.sh` downloads each scanner at a fixed version and checks its
sha256 before running it. The workflow pins every action to a commit. Both
follow from the March 2026 Trivy incident, when an attacker moved 76 of
`trivy-action`'s 77 tags to their own code (CVE-2026-33634): a tag can be
moved, a hash cannot.

The same script pins Syft and cosign, which `image.yml` uses for the SBOMs and
signatures of a release. It also names the Schemathesis image, by digest, that
`just test api` runs.

To bump a tool, pick a release at least two weeks old, change the version
and both hashes in `tools.sh`, and run `just check sec`.
