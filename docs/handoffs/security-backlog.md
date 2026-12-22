# Handoff: security pipeline follow-up backlog

Written 2026-12-20. The security pipeline is merged; this session should
work through the findings its first run turned up.

## Where things stand

- PR #336 is merged as `cded4fc2c`. It added `.github/workflows/security.yml`,
  `just check sec` (`scripts/sec/scan.sh`), `scripts/sec/tools.sh` (pinned
  scanners), `scripts/sec/report.py` (HTML report), `.opengrep/rules/`,
  `.betterleaks.toml` and `deny.toml`.
- Read `docs/security-scanning.md` first: what runs, what fails the build,
  where results land, and how to handle a finding.
- origin/main has moved since then (v0.24.0 release, PR #338). Branch each
  new PR fresh from `origin/main`. Don't reuse `ci/security-pipeline`.
- The old worktree `.workspaces/sec-ci` (branch `ci/security-pipeline`,
  already merged) can be removed or reset to a new branch.
- Memory note `scarab-security-pipeline` records the owner's decisions.

## Owner decisions (don't reopen them)

- No SonarQube and no dashboard. Results go to the HTML report (the
  `security-report` artifact, or `target/sec/report.html` locally) and the
  GitHub Security tab.
- Betterleaks, not Gitleaks.
- No Anthropic API key in CI.
- **AI SAST is settled: no AI scanner tool.** The AI part is Claude
  reviewing changes as part of the normal process. Don't propose Codex for
  OSS, GitHub Models, claude-code-security-review or a `claude -p` recipe.
- DAST is a long-term goal.

## Backlog, in suggested order

Run `just check sec` to see the current findings (about 10 s locally; the
report is at `target/sec/report.html`). Ask the owner which item to start
with. The last reply suggested item 1.

1. **Workflow hardening (zizmor, 74 findings).** 47 are `unpinned-uses`.
   Pin every action to a commit SHA with a `# vX.Y.Z` comment, the way
   `security.yml` does. The rest:

   | Rule | Count |
   |---|---|
   | `artipacked` (set `persist-credentials: false`) | 15 |
   | `excessive-permissions` | 7 |
   | `github-env` | 2 |
   | `cache-poisoning` | 1 |
   | others | a few |

   This touches only `.github/workflows/*`. Verify with the zizmor that
   `scripts/sec/tools.sh` installs.
2. **Rust advisories (cargo-deny: 19 high, 4 medium).**
   - rustls 0.23.41: RUSTSEC-2026-0285/0346/0348/0349.
   - rustls-webpki / webpki-roots: 2026-0381/0382/0383.
   - quick-xml: 2026-0194/0195.
   - h2: 2026-0258.
   - tokio: 2026-0386 (unsound).
   - url: 2026-0592.
   - kube-client: 2026-0600.
   - rsa: RUSTSEC-2023-0071 (Marvin; no fix upstream, so it may need an
     `ignore` entry in `deny.toml` with a reason).
   - Unmaintained: unsafe-libyaml, chrono. Yanked: spin, pin-project-lite,
     chacha20.
   - jsonwebtoken CVE-2026-25537 is reported only by Trivy; RustSec doesn't
     list it.

   Changing external deps in `Cargo.lock` needs the owner's OK (see the
   memory note `cargo-lock-workspace-edges-ok`). Run the full gate once for
   the whole change.
3. **npm critical CVEs (Trivy).**
   - astro GHSA-26w7-cxv4-gfx2 and vite CVE-2026-140097 in
     `ui/scarab-docs-ui`.
   - seroval CVE-2026-104846 in `ui/scarab-web-ui`.
   - Trivy also reports 37 high in the npm lockfiles.
   - For the docs site, check `just docs build`. For the web UI, check
     `just test ui`.
4. **Review `sh -c` in `crates/scarab-executor-k8s/src/executor/exec.rs:30`
   and `:125`.** These are Opengrep `shell-c-with-non-literal-command`
   hits. Work out whether `cmd` / `framed` can carry user-controlled text.
   If it can't, add a `// nosemgrep`-style justification; if it can, fix it.
5. **Dismiss the CodeQL false positives in the Security tab.** There are 19
   `rust/hard-coded-cryptographic-value` alerts, mostly zeroed buffers later
   filled by OsRng (for example `scarab-secrets-postgres/src/lib.rs:1054`
   and `scarab-server/src/step_up/mod.rs:447`). Dismissing them is an
   outward action, so confirm with the owner first; or use
   `gh api .../code-scanning/alerts/<n> -X PATCH` once approved. Also
   triage:
   - `js/incomplete-sanitization`: `ui/scarab-docs-ui/scripts/sync-content.mjs:26`
     and `ui/scarab-web-ui/e2e/settings.spec.ts:55`.
   - `js/file-system-race`: `docs-version.mjs:77`.
   - 26 medium alerts from the CodeQL actions query (these overlap with
     item 1).
6. **Stale comment at `.github/required-checks.txt:4`.** It says branch
   protection and rulesets return 403 because the repo is private on a free
   plan. The repo is public now, so that no longer holds. Reword the
   comment, and ask the owner whether to turn on real branch protection
   from that file.
7. **DAST, long term.** Run Schemathesis against `openapi.json`, aimed at
   the kind e2e stack: a new `just` recipe, CI under `ci:full` or weekly.
   ZAP and Strix come later. This is design work, so discuss it with the
   owner before building.

## Gotchas learned building the pipeline

- In PR mode (`SEC_BASE_SHA` set), Betterleaks reads `.betterleaks.toml`
  and `.betterleaksignore` from the BASE branch and ignores allow comments.
  A PR can't exempt a secret it adds, including a credential-shaped example
  in a comment.
- Opengrep's `metavariable-regex` is anchored at the start, so it needs a
  leading `.*`. Rule tests run via `opengrep scan --test .opengrep/rules`
  (part of `just check sec`).
- Scanner and action pins pick releases at least 2 weeks old. This follows
  the March 2026 trivy-action tag compromise.
- The CodeQL Rust job takes about 8 minutes. Test code is excluded with
  `paths-ignore` in `security.yml`.

## Suggested skills

- `security-review`: review each backlog PR before merge.
- `code-review`: correctness review of the dependency-bump and exec.rs
  changes.
- `afk`: if the owner hands over several backlog items to run unattended.
- `grill-me`: for the DAST design (item 7) before building.
- `ship` / `steward`: user-typed only; mention them if the owner wants a PR
  watched.

The memory note `merge-when-green-authorized` lets you merge your own PRs
once the required checks are green (check with `just pr <n>`).
