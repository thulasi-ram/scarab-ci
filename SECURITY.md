# Security policy

## Reporting a vulnerability

Report it in private, through GitHub:
[open a security advisory](https://github.com/thulasi-ram/scarab-ci/security/advisories/new).
Only the maintainers and the people you add can read it. Please do not open a
public issue or pull request for it.

Say what an attacker can do, how you did it, and the version and commit of your
server (**About Scarab** in the web UI, or `GET /v1/about`). Leave real secrets
out of the report.

## Which version gets a fix

The newest [release](https://github.com/thulasi-ram/scarab-ci/releases). A fix
ships in a new release, and we do not patch older ones, so you get it by
upgrading.

Its entry in [CHANGELOG.md](CHANGELOG.md) is under a `### Security` heading. The
GitHub Release has the same text, so watching this repository for releases
tells you about each one.

## What is out of scope

- The public demo. A problem you find there that is in Scarab itself is in
  scope: show it on an install of your own.
- Plugins and libraries from other repositories. Report those where they are
  published.

## Checking what you install

The images and the chart of a release are signed, and each image has a build
provenance and an SBOM.
[Verify a release](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#verify-a-release)
has the commands. [docs/security-scanning.md](docs/security-scanning.md) says
what we scan, and what stops a release.

## If you are audited

[Security and audits](https://thulasi-ram.github.io/scarab-ci/usage/security-and-audits/)
is a page for your SOC 2 or ISO 27001 auditor: what Scarab records, what you set,
what to export, and what Scarab does not do.
