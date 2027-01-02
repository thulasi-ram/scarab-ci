<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="ui/brand/logo/scarab-dark.svg">
  <img alt="The Scarab mark: a rhinoceros beetle seen from the side" src="ui/brand/logo/scarab.svg" width="190" height="130">
</picture>

# Scarab

**A CI engine for Kubernetes — forge-native, on a durable core.**

A CI system for Kubernetes with the forge pieces built in: webhooks, pipelines
in your repo, PR checks, secrets, approvals and a UI. Each run is stored as
durable **state** in Postgres, so when the control plane restarts, the run
resumes instead of starting over. Written in Rust.

<br>

[![License: AGPL-3.0](https://img.shields.io/badge/license-AGPL--3.0-137a52?style=flat-square)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-137a52?style=flat-square&logo=rust&logoColor=white)](#building)
[![Kubernetes](https://img.shields.io/badge/Kubernetes-137a52?style=flat-square&logo=kubernetes&logoColor=white)](docs/adr/0005-tenancy-and-k8s-only.md)
[![Live demo](https://img.shields.io/badge/live%20demo-demo--scarab.ahiravan.dev-137a52?style=flat-square)](https://demo-scarab.ahiravan.dev/)
[![Status: beta](https://img.shields.io/badge/status-beta-b8860b?style=flat-square)](#status)

[Docs](https://thulasi-ram.github.io/scarab-ci/) · [Live demo](https://demo-scarab.ahiravan.dev/) · [Context](CONTEXT.md) · [ADRs](docs/adr/) · [Positioning](docs/positioning.md) · [Run it locally](#local-dev)

</div>

---

<div align="center">

<img alt="The Scarab dashboard: the Runs waiting for your approval, your pinned and recently visited repositories with their latest results, and the list of repositories" src="docs/assets/screenshots/dashboard.jpg" width="820">

<sub>The dashboard: the Runs **waiting for your approval**, your **pinned and recently visited** repositories with their latest results, and the list of repositories.</sub>

</div>

CI tools fall into two groups, and neither does the whole job. **Workflow engines** (Argo,
Tekton, Temporal) have a durable, crash-safe core, but they aren't CI: you build the forge
integration, in-repo config, PR checks, identity, secrets, DSL and UI yourself.
**Forge-native CIs** (GitHub Actions, GitLab, Woodpecker, Drone) give you all of that, but
underneath they are job runners.

Scarab is built to be **both**: a forge-native CI with the batteries included, on a control
plane that stores each run as durable **state** instead of a fire-and-forget process. The
engine is a crash-safe state machine on Postgres (the DBOS/Temporal pattern).
When the control plane restarts, the run resumes from its last completed step. Each step keeps its
own output, so you can rerun one step without the ones before it.

**Free as in beer.** There is no paid edition, no per-user price and no build limit. It is free as in
speech too, under the [AGPL-3.0](LICENSE). You pay for the cluster, the Postgres and the storage it runs on.

**Choosing a CI?** We wrote up how Scarab compares with
[Jenkins](https://thulasi-ram.github.io/scarab-ci/compare/jenkins/),
[Tekton](https://thulasi-ram.github.io/scarab-ci/compare/tekton/),
[Argo Workflows](https://thulasi-ram.github.io/scarab-ci/compare/argo-workflows/),
[Drone](https://thulasi-ram.github.io/scarab-ci/compare/drone/),
[Woodpecker](https://thulasi-ram.github.io/scarab-ci/compare/woodpecker/) and
[Hatchet](https://thulasi-ram.github.io/scarab-ci/compare/hatchet/), and
[when Scarab is the wrong choice](https://thulasi-ram.github.io/scarab-ci/compare/#when-scarab-is-the-wrong-choice).

Durability is how the engine is built, not the main reason to pick it. Several useful
features come from it: resuming a run, restarting a single step, approval gates that survive a
restart, and an event log you can inspect. It matters most as pipelines get longer and more
autonomous (agents, multi-day workflows, long review gates),
where "the job died, click re-run" is no longer good enough. Scarab holds a suspended
run at near-zero cost and resumes where it paused.

**Lineage.** Scarab's design owes a lot to [Woodpecker](https://woodpecker-ci.org/), a lean,
forge-native CI without enterprise overhead. Woodpecker's limits shaped it just as much: the
many backends it has to support, and the pace a volunteer project can keep up. Supporting
only Kubernetes drops the extra backends on purpose, and a small team building AI-first
can now move faster than a volunteer project can.

## Install

You need Kubernetes, Postgres and an S3-compatible object store. Every release publishes the chart:

```sh
helm upgrade --install scarab oci://ghcr.io/thulasi-ram/charts/scarab \
  --namespace scarab --create-namespace -f values.yaml
```

[Installation](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/) says what goes into `values.yaml`, and how to
[check the signatures](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#verify-a-release) first. To try Scarab on
your own machine, see [Full dev stack](#full-dev-stack-k8s).

## Status

Scarab is in beta: every release before 1.0.0 is a beta release, so things can still change. The
[release notes](https://github.com/thulasi-ram/scarab-ci/releases) list the breaking changes first.
The durable engine is tested against real Postgres in CI. The forge and Kubernetes integrations are
implemented and tested, some in CI and some by hand, but none of them has carried production load.

- **Tested against real Postgres, in CI.** The durable engine: crash mid-run and resume,
  exactly-once step execution, restarting a step, durable gates, content-addressed workspace,
  `invoke` inlining, the scheduler (concurrency, fairness, newest-wins), secrets and the fork-PR
  lockout, and cloud identity tokens. `.github/workflows/ci.yml` runs the workspace suite, more
  than 5,000 tests, against real Postgres and MinIO on every push to main and on every PR that
  touches Rust code. In CI a Postgres-backed test that would skip fails instead.
- **Tested against a *fake* forge.** The forge-native flow end to end: signed webhook →
  in-repo `.scarab` config → run → commit statuses posted back → OAuth-gated reads.
- **Implemented, and run against real forges by hand.** Two forge adapters, GitHub and Forgejo,
  each with HMAC webhook ingest and commit-status posting over real HTTP. One server can use both.
  `just test e2e` drives a real Forgejo, running in the kind cluster, through add-connection →
  bind → hook → signed push → Run. It doesn't check status posting. The [live demo](#live-demo)
  and this repo's own dogfood setup (`just stack up dogfood`, `deploy/kind/`) take their webhooks
  from a GitHub App. Each adapter also has a live contract test (`tests/contract_live.rs`)
  that you run by hand.
- **Implemented, and tested on a kind cluster.** Pod-per-step execution on Kubernetes
  (`scarab-executor-k8s`): re-attach after an executor relaunch, step deadlines, cancel, the
  clone and build libraries' steps, the workspace feed and drain, artifact harvest, and the
  sidecar that captures a step's results. The plugin runtime (`scarab-plugin-k8s`), the Argo CD
  plugin against a fake Argo CD, and a passkey confirmation in a browser. `just test e2e` runs all
  of these on the `scarab-dev` kind cluster, and `.github/workflows/e2e.yml` runs the same recipe
  on PRs labelled `ci:full` (in three parts, each on a cluster of its own) and weekly, not on every PR.
- **Tested for one case.** Control-plane crash and resume with a real Pod in flight. The
  `crash_resume` test in `crates/scarab-e2e` SIGKILLs the server from the kind node while a
  step Pod runs; the kubelet restarts the container in the same Pod, and the new process
  re-adopts the Attempt without running it again. It passes in `just test e2e`. A server Pod moved
  to another node, or a lost node, is not tested.
- **Fault tests, run by hand.** `just test chaos` runs three chained Runs on the kind cluster
  under one of nine faults, such as a storage Pod deleted mid-transfer, a server killed while it
  saves a step's output, or Postgres cut off for 45 s. A checker
  ([`crates/scarab-chaos`](crates/scarab-chaos)) then looks for broken rules in the event log, the
  Pods, the database and the bucket.
- **Models, checked by hand.** [Two models](experiments/gate-model), one of approvals and reruns
  and one of how a check's result reaches the forge, hold 14 invariants in every order of events
  that [Stateright](https://github.com/stateright/stateright) can reach. This proves the models,
  not the Rust code.
- **Not proven yet.** Nothing has run at production scale.

See [docs/positioning.md](docs/positioning.md) for what we do and don't claim, and why.

## Live demo

**[demo-scarab.ahiravan.dev](https://demo-scarab.ahiravan.dev/)** runs the real thing: the
control plane, the workspace service, and every step Pod on a single Oracle Always Free ARM
box under k3s, reached through a Cloudflare Tunnel, with Cloudflare R2 as the object store,
for $0/month. The deployment mode is [`deploy/demo-oracle/`](deploy/demo-oracle/), and its README
is the operator guide.

Sign in with GitHub and you land as **Reader**. A Reader has no Write, so you can look around
but you can't start a run. The server has no anonymous read path. It's a demo box on
free-tier capacity that can be reclaimed, so there is no SLA.

## Documentation

The docs site is **[thulasi-ram.github.io/scarab-ci](https://thulasi-ram.github.io/scarab-ci/)**. Each release line, such as
0.32, has its own version of it. Good places to start:

- [Run locally](https://thulasi-ram.github.io/scarab-ci/get-started/run-locally/) and [Installation](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/)
- [Pipeline syntax](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/): everything a `.scarab/*.yaml` file can say
- [Runs](https://thulasi-ram.github.io/scarab-ci/usage/runs/), [Environments](https://thulasi-ram.github.io/scarab-ci/usage/environments/) and [Secrets](https://thulasi-ram.github.io/scarab-ci/usage/secrets/)
- [Security and audits](https://thulasi-ram.github.io/scarab-ci/usage/security-and-audits/): for a company audited for SOC 2 or ISO 27001

In this repo:

- **[CONTEXT.md](CONTEXT.md)**: the core idea, the durability contract, non-goals, and the
  words every crate, API and UI uses.
- **[docs/adr/](docs/adr/)**: 100+ Architecture Decision Records, with the alternatives we
  turned down.
- **[CHANGELOG.md](CHANGELOG.md)**: what changed in each release.
- **[SECURITY.md](SECURITY.md)**: how to report a vulnerability, and which version gets the fix.
- **Issues** are tracked in [git-bug](https://github.com/git-bug/git-bug), inside this
  repo: `git-bug bug` lists them, `git-bug termui` opens a terminal UI.

## The run view

<div align="center">

<img alt="Scarab run detail — the step DAG, live logs, and an event timeline showing a retried step and the run suspended on a manual deploy gate" src="docs/assets/screenshots/run-detail.jpg" width="820">

<sub>A run is durable **state**: the step DAG, live logs and an append-only event timeline.
Here a flaky step was retried automatically, then the run paused on a manual
<code>deploy-prod</code> gate, where it waits at near-zero cost until someone approves.</sub>

</div>

## What makes it different

|  |  |
|---|---|
| **Forge CI and engine together** | A forge-native CI (DSL, secrets, approvals, identity, UI) on a durable engine. You don't have to build a CI on top of a workflow engine. |
| **Runs are state, not processes** | A DBOS-pattern durable state machine on Postgres. When the control plane restarts, the run resumes from its last completed step, and each step runs exactly once, unless you set `retry:`. |
| **People decide what deploys** | An [Environment](https://thulasi-ram.github.io/scarab-ci/usage/environments/) such as `prod` names its approvers, and the step that deploys there waits for them. [Policies](https://thulasi-ram.github.io/scarab-ci/usage/policies/) are org rules in CEL, such as "no deploys from a fork". |
| **No long-lived cloud keys** | A step asks for a [cloud identity](https://thulasi-ram.github.io/scarab-ci/usage/cloud-identities/) by name and gets a short-lived token, which your cloud exchanges for its own credentials. You give the cloud Scarab's public keys once, so the server needs no public URL. |
| **A real DSL** | You write YAML with CEL expressions. Scarab compiles it to a typed IR, and the IR (not the YAML) defines what a valid pipeline is. Every pipeline is a flat recursive DAG: `invoke` handles reuse and matrix is a modifier. |
| **Libraries and plugins** | An org installs [libraries](https://thulasi-ram.github.io/scarab-ci/usage/libraries/) of steps from a git commit, and plugins such as [Argo CD](https://thulasi-ram.github.io/scarab-ci/usage/deploying-with-argo-cd/) and [MCP](https://thulasi-ram.github.io/scarab-ci/usage/mcp-plugin/). With the MCP plugin, Claude can read your Runs and logs, start a pipeline or retry a step as you. It can't approve a gate. |

Every other design decision gets checked against the durable core. The reason to use
Scarab, though, is that the CI and the engine come as one piece. See
[docs/positioning.md](docs/positioning.md) for how we describe Scarab and what we don't
claim yet.

## Design at a glance

| Aspect | Choice |
|---|---|
| Core | DBOS-pattern durable state machine on **Postgres** (Rust); object store for blobs |
| Execution | **Pod-per-step**, content-addressed workspace (per-file merkle CAS); k8s-only |
| Pipeline model | **Flat recursive DAG** (`Pipeline → Step`); `invoke` = reuse; matrix = modifier |
| DSL | Typed **IR** (the real DSL) + YAML frontend + **CEL** expressions |
| API | **REST/OpenAPI + SSE** (dogfooded by UI & CLI); roles coordinate through the Postgres outbox, and the Data Depot speaks HTTP |
| Code | **Hexagonal**, compiler-pure domain crates + per-vendor adapter crates; one converged binary |
| Security | Login through the forge or an OIDC provider; secrets encrypted at rest; passkey confirmation for sensitive actions; **cloud identities** a step asks for by name |
| UI | SolidJS + generated OpenAPI client |

## Workspace layout

```
CONTEXT.md              the words we use + system overview
docs/adr/               architecture decision records
crates/
  scarab-engine         durable core (pure): DAG state machine, scheduler, ports
  scarab-pipeline       IR, YAML→IR, CEL, validation (pure)
  scarab-policy         the policy engine: org rules in CEL (pure)
  scarab-forge          ForgePort + canonical Event/Status (pure)
  scarab-identity       Authenticator, RBAC (pure)
  scarab-cloud-identity cloud identities a step asks for by name
  scarab-webauthn       passkey verifier for step-up confirmation
  scarab-secrets        SecretProvider (pure)
  scarab-storage        ObjectStore + Cas (pure)
  scarab-project        Org/Project/Environment (pure)
  scarab-plugin         plugins: manifest and what an org grants (pure)
  scarab-org-settings   org settings that the Helm chart owns
  scarab-yaml           the one YAML reader every crate uses
  scarab-db-postgres · scarab-secrets-postgres · scarab-storage-s3   state/blob adapters
  scarab-executor-{k8s,local} · scarab-forge-{github,forgejo}        exec/forge adapters
  scarab-plugin-k8s · scarab-k8s-expansion                           plugin runtime, shared Pod code
  scarab-workspace-client · scarab-credential-server                 helpers inside a step Pod
  scarab-server         composition root: axum + OpenAPI + SSE; every role, the Data Depot included
  scarab-cli            CLI over the same REST API as the UI
  scarab-testkit · scarab-e2e · scarab-chaos                         fakes, live suites, fault tests
ui/scarab-web-ui        the web UI, served by scarab-server
ui/scarab-docs-ui       the docs site
deploy/                 the Helm chart, the kind stack, the public demo
experiments/gate-model  the Stateright models
```

## Building

```sh
cargo check --workspace
cargo run -p scarab-server -- --help
```

## Local dev

The local stack's host address lives in `deploy/kind/.env` (gitignored, seeded
from the committed `deploy/kind/.env.example` the first time you run a
recipe): `SCARAB_ADDR` is where the API and UI answer, `SCARAB_API_URL` is
where `just ui` proxies. Real secrets for the dogfood stack live in
`~/.config/scarab/dogfood.env` (see `deploy/kind/README.md`).

```sh
just ui            # Vite dev server on http://localhost:5173, proxies /v1 → the stack
just ui mock       # the same UI on built-in fixtures, with no server
just stack reload  # rebuild scarab-server and roll the stack's Pods onto it
```

Auth is disabled in the dev stack (`scarab.devInsecure`), so every request is
an Owner.

## Full dev stack (k8s)

One command builds `scarab-server` on your machine, creates a
[kind](https://kind.sigs.k8s.io/) cluster with Postgres and MinIO in it, and
installs the Helm chart with the server and the Depot running that binary:

```sh
just stack up      # kind + Postgres + MinIO + the chart; the server binary is built on the host
just stack demo    # POST a one-step pipeline, poll until it succeeds, print logs
just stack reload  # rebuild and roll the server onto the new binary (no image build)
just stack down    # delete the cluster (`just stack down keep` keeps its data)
```

Requires [`just`](https://github.com/casey/just) 1.43 or later, `docker`, `kind`, `kubectl`,
Helm 4, `cargo` and `python3`, plus
`zig` and `cargo-zigbuild` on macOS (the binary is cross-built for Linux). The
API and UI answer on `SCARAB_ADDR` from `deploy/kind/.env`. The cluster's
kubeconfig is `deploy/kind/.kubeconfig`, checked against the cluster before
every call, so the recipes never touch an ambient (e.g. production) context.
`just stack up dogfood` is the same stack in GitHub App mode behind a Cloudflare
tunnel. See `deploy/kind/README.md`.

`just test e2e` runs every live suite against the same release, switched to its
e2e mode: its own database and bucket, so dev data is not touched, and TLS in
front of the in-cluster Forgejo. `just stack up` switches it back. `just test` runs the workspace suite against a separate
compose Postgres and MinIO (`deploy/test-services/`), then the UI no-DOM
suite. `just` with no arguments lists every recipe.

Without a cluster the server still runs, API-only: it needs a Postgres
(`SCARAB_DATABASE_URL`), a directory in place of the object store
(`--object-dir`) and `SCARAB_DEV_INSECURE=1`, which turns login off. Never set
that in production.

> **Running or testing Scarab locally: use the `just` recipes as the canonical
> entrypoints** (`just stack up`/`demo`/`down`, `just stack up dogfood`,
> `just test`, `just test e2e`) rather than hand-rolled `docker`/`kubectl`/`helm` commands — they carry the right
> env, isolated kubeconfig, image source, and kube safety checks. Missing something?
> Add a recipe. (Agents: this is also in `CLAUDE.md`.)

## API contract workflow

`openapi.json` (committed at the repo root) and the generated TS client
(`ui/scarab-web-ui/src/api/schema.ts`) are **checked for drift in CI**:
the build fails if either is out of date. After changing any route or DTO:

```sh
cargo run -p scarab-server -- --emit-openapi openapi.json
cd ui/scarab-web-ui && npm run gen && npm run typecheck
```

Full-route coverage is enforced by the test
`route_table_equals_the_openapi_spec` (`crates/scarab-server/tests/server/auth/step_up/routes.rs`):
a registered route missing from the spec (no `#[utoipa::path]` annotation),
or a spec operation with no route, fails the suite.

## CI labels on pull requests

Two PR labels control what CI runs on a PR.
Pushes to `main` and `v*` tags ignore both.

| Label | Effect |
|---|---|
| none | `ci` runs the workspace suite and the other jobs its path filters select; `image` builds the images whose inputs changed. No cluster job runs. |
| `ci:skip` | Every job in `ci`, `e2e` and `image` skips without starting a runner. A `ci` or `image` run already in progress finishes. Removing it starts a run. |
| `ci:full` | `ci` and `image` ignore the path filters and run every job, and `e2e` runs `just test e2e` (every live suite) as three jobs, each on a kind cluster of its own. Its last job, also named `e2e`, passes only when the three passed and together ran every pass. The weekly run on `main` is the one job `e2e-whole`, every pass in one cluster. Adding the label starts a run. |

`ci:skip` wins when both are set. A PR with `ci:skip` never passes
`just pr <n>`: remove the label, wait for the run, then run the gate.

For a stack of PRs, where only the tip's run matters:

1. Label every PR except the tip `ci:skip`.
2. Label the tip `ci:full`. Its path filters compare it with the PR below it,
   not with `main`, so without the label they would skip jobs that the lower
   PRs' changes need.
3. To merge, take the PRs bottom-up: remove `ci:skip` from the bottom PR, wait
   for its run, check it with `just pr`, merge, and repeat. To spend one
   run instead of one per PR, merge the stack down into the bottom PR's branch
   once the tip is green, then remove `ci:skip` from the bottom PR and merge it.

A change to any other label also starts a run, because GitHub cannot filter
triggers by label name. In `ci` that run does what a push does: the path
filters decide, or `ci:full` if the PR has it; the same holds in `image`. The
`Main` ruleset requires the `changes` job, which both workflows have, reads
only the latest run of each on the head commit, and counts a skipped job as
passing, so a run that skipped would hide a failed run before it. In `e2e`
every job skips; it is not in the ruleset, and `just pr` ignores a skipped run
when the commit has a real one. `ci:skip` is the one deliberate override:
labelling needs triage access, and `just pr` refuses a PR that has it.

A run that a label change starts in `ci` or `image` never cancels another run
and is never cancelled: it is on the same commit as the run in progress, and
the `Main` ruleset blocks a merge when the latest run on the head commit was
cancelled. A push to the PR still cancels the run for the commit it replaced.

## License

Free as in beer and as in speech: [GNU Affero General Public License v3.0](LICENSE) (`AGPL-3.0-only`). Running a
modified Scarab as a network service obliges you to offer users its source.

## References

- [ADR-0001 — CI as durable execution](docs/adr/0001-ci-as-durable-execution.md)
- [ADR-0005 — Tenancy & deployment; Kubernetes as the only backend](docs/adr/0005-tenancy-and-k8s-only.md)
- [ADR-0040 — Documentation site: Astro Starlight, in-repo, DESIGN.md-branded](docs/adr/0040-documentation-site.md)
- [ADR-0046 — Forge auth is adapter-internal; GitHub + Forgejo adapters in v1](docs/adr/0046-forge-auth-and-multi-adapter.md)
- [ADR-0072 — Plugins: a second, governed extension point beside Steps](docs/adr/0072-plugins-a-governed-extension-point.md)
- [ADR-0074 — Deployments leave core](docs/adr/0074-deployments-leave-core.md)
- [ADR-0054 — Product surface: embedded UI, run cancellation, API/CLI truthfulness](docs/adr/0054-product-surface-serving.md)
