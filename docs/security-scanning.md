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

To bump a scanner, pick a release at least two weeks old, change the version
and both hashes in `tools.sh`, and run `just check sec`.
