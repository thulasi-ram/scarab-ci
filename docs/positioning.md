# Positioning & messaging

How we describe Scarab in public copy (README, docs, taglines, posts). The
architecture is decided in [ADR-0001](adr/0001-ci-as-durable-execution.md).
This doc is about the wording, and about not claiming more than the code proves.

It is based on a code audit (we ran the durability tests) and a
review of nine competitors. The conclusion comes first.

## Conclusion: "durable execution" is how it's built, not the headline

Our first idea, "durable CI", makes a weak headline, and not only because
"durable" is a generic adjective. A headline claim has to pass three tests, and
durable execution passes none of them:

- **Not differentiated.** Among k8s-native engines, Scarab's own category,
  durable execution is table stakes. Argo and Tekton reconcile run state from
  etcd and survive a controller crash without re-running completed work; Temporal
  is the standard durable-execution engine (replay + Reset); Kestra is DB-backed
  with Pause/Replay. Leading with "durable" in that market sounds like we are
  rebuilding Temporal, late.
- **Not visible to most users.** Most users are on hosted SaaS (GitHub.com,
  GitLab.com, CircleCI) and never see a control plane crash. "Our control plane
  resumes after a restart" answers a question they have never asked.
- **Only partly proven so far.** The part our code proves (Postgres crash/resume and
  exactly-once, in [`crash_resume.rs`](../crates/scarab-db-postgres/tests/db/durability/crash_resume.rs),
  which runs against real Postgres) is the part the durable workflow engines already have. The
  part that would set us apart is proven for one case only: the control-plane crash test with a
  real Pod in flight (`crates/scarab-e2e/tests/crash_resume.rs`) passes in `just test e2e`, on a
  local kind cluster and in `e2e.yml`. It SIGKILLs the server from the kind node; the kubelet
  restarts the container in the same Pod, and the new process re-adopts the Attempt without
  running it again. A server Pod moved to another node, or a lost node, is not tested. And
  execution replay is not a feature.

So we keep durability but stop leading with it. It guides the engineering and is
a real supporting claim, but it is not the headline.

## The gap in the market

CI tools fall into two groups, and neither does the whole job:

| Group | Examples | Durable engine | Forge-native CI product |
|---|---|---|---|
| **Workflow engines** | Argo, Tekton, Temporal, Kestra | ✅ yes | ❌ you build it (webhooks, in-repo config, PR checks, identity, secrets, DSL, UI) |
| **Forge-native CIs** | GitHub Actions, GitLab, Woodpecker, Drone | ❌ job runner | ✅ batteries included |
| *Edge cases* | Concourse (partly durable, weak forge integration); Tekton + Pipelines-as-Code (the closest overlap with Scarab) | ~ | ~ |

**Scarab aims to be both:** a forge-native CI with the batteries included, on a
control plane whose core is a durable, crash-safe state machine. The
combination (*cohesion*), rather than durability alone, is the position we can
defend, because it is an architecture claim that can be checked rather than a
benchmark claim.

The caveat that keeps this defensible: the durable engine is proven, and the
forge-native domain model is proven **against a fake forge**. The GitHub and
Forgejo adapters and Pod execution on Kubernetes are implemented and tested (a
kind cluster in CI, real forges by hand), but not yet hardened, and crash/resume
with a live Pod is tested only for a server container restarted in the same Pod
(see Claims we don't make).

## One-liners (ranked)

1. **"CI that treats your run as state, not a process."** Recommended lead. It
   describes the durable core without saying "durable", it is concrete, and it
   is the one idea the job-runner CIs don't share.
2. **"A CI engine for Kubernetes — forge-native, on a durable core."**
   Recommended descriptor and H1. It says what Scarab is (a CI engine for
   Kubernetes) with no adjective, and ties it to the two real properties (forge-native and durable). Both are
   architecture claims, not benchmarks, so it does not overclaim.
3. **"Forge-native CI, on an engine that doesn't forget."** Witty, and links the
   two halves. Good for a post headline.
4. **"Your control plane can crash. Your build won't notice."** The punchiest
   and easiest to demo, but **for self-hosted/on-prem audiences only**. It falls
   flat for hosted-SaaS readers, who never see a control plane fail.

## How to use "durable": do and don't

**Do** (all backed by code):
- "Runs survive a control-plane restart and **resume from the last completed
  step** — no re-running work that already succeeded." (proven: `crash_resume.rs`)
- "**Exactly-once step execution**, enforced by optimistic-concurrency guards and
  fencing tokens on a transactional outbox."
- "Built on a **durable execution engine** (the DBOS/Temporal pattern, applied to
  CI)." Use it as a supporting line, never the H1.
- Self-hosted comparison, about the **agent** and never the server: "When a Woodpecker agent is
  lost, its workflow starts over (woodpecker-ci#220); Scarab keeps the steps that finished."
  Check woodpecker-ci#6077 first: it would change this.

**Don't:**
- ❌ "Durable execution" as a bare H1 or a one-word pitch.
- ❌ "Durable execution **on Kubernetes**" or live-Pod re-attach. The Postgres
  crash test's executor is a fake, and the stack-level crash test with a real Pod
  (`scarab-e2e` `crash_resume`) covers only a server container SIGKILLed and
  restarted in the same Pod, on a local kind cluster.
- ❌ "**Unlike** Argo/Tekton/Temporal, we're durable." They are durable too, so
  it makes us look uninformed. Never compare ourselves with that group on
  durability.
- ❌ "Woodpecker and Drone orphan builds on a **server** restart." We said this until 2027-01-01,
  citing woodpecker-ci#3427 and drone#2189. The first is a MySQL duplicate-key bug; in the second the
  maintainer says restarting the server is safe. Jenkins documents that it survives restarts too.
- ❌ One sentence about what GitHub Actions, GitLab, Woodpecker and Drone all do when a runner is lost. They
  differ. Name one tool and link its source.
- ❌ "Time-travel" or "replay" as a shipped feature. It follows from the event
  log, but the only endpoint streams the log as it is (`GET /v1/runs/{id}/events`);
  nothing reconstructs past state or replays a run. At most: "an append-only event log
  that makes execution history inspectable."
- ❌ "Indefinite approval gates" as a differentiator. GitLab, Buildkite, CircleCI
  and GitHub already suspend cheaply.

**Scope rule:** tie every durability sentence to the control plane or the run,
never to the Kubernetes execution, and never compare it with the other durable
engines.

## The AI angle: only where it's true

We mention AI lightly, and only where the architecture backs it up. Two claims
hold: (a) long-running or autonomous pipelines that **wait cheaply**, because
durable gates hold a suspended run at ~zero compute cost (real in code); (b) the
**append-only event log** as an auditable record of what an automated pipeline
did. Acceptable wording:

> "As pipelines get longer and more autonomous (agents, multi-day workflows,
> long review gates), 'the job died, click re-run' is no longer good enough.
> Scarab holds a suspended run at near-zero cost and resumes where it paused."

The other true AI point is about how Scarab is built, not what it does: a small
team writing ambitious systems software (a Rust durable-execution engine) at a
pace that used to take a much larger team. This is the Woodpecker "speed of
development" point. Keep it about development pace and never imply an AI
product feature.

The home page answers "is this AI slop?" by naming what checks the code. Keep each item to what
exists:

- ✅ The counts, while they hold: 9 faults (the ten `just test chaos` scenarios without
  `two-replicas`, which has none), 14 invariants (P1 to P13 of the gate model and L1 of the lane
  model), nine pipelines (S1 to S9 of the gate model), and 5,000+ tests (the Rust
  suite in `ci.yml`, 5,388 on 2026-12-25). Change the page when they change.
- ✅ "Jepsen-style fault tests" (`crates/scarab-chaos`, `just test chaos`), run by hand on a kind
  cluster. Not "Jepsen-tested": Jepsen did not test Scarab.
- ✅ "A model checker" (`experiments/gate-model`, Stateright), run by hand, on a model of the gate
  and rerun rules and one of how a Check lane's verdict reaches the forge.
- ✅ "Formal invariants, model-checked": P1 to P13 and L1 are all `always` properties, checked
  in every state the model can reach. Say beside it that this proves the model, not the Rust code.
- ❌ "Formally verified", "Lean proofs", or any proof about the Rust code. There are none.

The home page's "Why now" names one AI integration, the MCP plugin, and two directions: more human
approval points and more integrations for agents. What we may say there:

- ✅ With the MCP plugin, an agent can read Runs and logs, start a pipeline, and rerun, retry or
  cancel, as the person who connected it and within the operations they ticked.
- ✅ "It can't approve a gate." No plugin can be granted `gate.approve`.
- ✅ "We want … more HITL and more ~~AI-native~~ AI-first integrations", as a direction.
  "AI-native" appears only struck out. Name a feature only once it ships.

**Never** write "AI-native CI", "built for the age of AI", "LLM-powered", or any AI capability in
the engine; there is none. If a sentence can't be tied to cheap waiting, the auditable log or the
MCP plugin, drop the AI angle instead of forcing it in.

## The Woodpecker lineage (mention it respectfully)

Scarab's design owes a lot to [Woodpecker](https://woodpecker-ci.org/), a lean,
forge-native CI without enterprise overhead. Woodpecker's limits shaped it just
as much: the many backends it has to support, and the pace a volunteer project
can keep up. Supporting only Kubernetes drops the extra backends on purpose
([ADR-0005](adr/0005-tenancy-and-k8s-only.md)), and the durable core addresses
the whole-workflow restart that Woodpecker users get when an agent is lost.
Show respect and say where we differ; never take a swipe.

The home page says Scarab was born out of frustration with Jenkins, Drone and Woodpecker: we found
no free, open-source CI we wanted to run, and Woodpecker came closest. What we may say about
Woodpecker there (checked against v3.21.0, 2026-12-25):

- ✅ "Lowest common denominator", with the reason beside it: six forges and three backends
  (Docker, Kubernetes, local), so it keeps to what they share.
- ✅ "No approval inside a pipeline." A maintainer confirms it in
  [discussion 3638](https://github.com/woodpecker-ci/woodpecker/discussions/3638).
- ❌ "Woodpecker has no approvals." Its `Require approval for` setting holds a whole pipeline
  before it starts.
- ❌ "There is no free, open-source CI", or "none has approvals". There are several, and Jenkins
  has an `input` step. Say what *we* could not find.

## Claims we don't make (the code or the market won't back them)

1. ❌ "Works with GitHub" with no qualifier, or "production-ready on GitHub". The
   adapter is implemented: every outbound `ForgePort` method GitHub needs makes real GitHub API calls (webhook
   registration is a no-op, because the App's subscription is the hook)
   (`crates/scarab-forge-github/`), and the live demo takes its webhooks
   from a GitHub App. But its live contract test (`tests/contract_live.rs`) runs only
   by hand, and no CI job talks to real GitHub. Say "GitHub and Forgejo adapters
   implemented; not yet hardened against live forges."
2. ❌ Any end-to-end durability-on-Kubernetes or live-Pod re-attach claim. The
   executor's live-cluster tests, re-attach after relaunch included, pass on kind
   (`just test e2e`, run by `e2e.yml`). The stack-level crash/resume test with a real Pod in flight
   passes in `just test e2e` (locally and in `e2e.yml`) and covers only a server container
   SIGKILLed and restarted in the same Pod (not a Pod moved to another node, not a lost node).
3. ❌ Durable execution as a selling point against Argo/Tekton/Temporal/Kestra.
4. ❌ Time-travel / replay as a feature.
5. ❌ Indefinite gates as a differentiator.
6. ❌ Live fork-PR trust / OAuth enforcement against a real forge. `get_permissions`
   is implemented for GitHub, but no test exercises it against real GitHub; the
   domain lockout logic is real and tested, so claim that.
7. ❌ "Named-result capture is hardened on Kubernetes." The egress sidecar image
   (`docker/sidecar/`) exists and a kind test captures a named result end to end
   (`results_sidecar_captures_a_named_result_end_to_end`), so claim it scoped to
   that: tested on a kind cluster.
8. ❌ "Every change runs the full test suite." `ci.yml` runs the Rust suite against
   real Postgres on every push to main and on PRs that touch Rust (in CI a skipped
   Postgres test fails the job), but `e2e.yml` runs the live-cluster and full-stack
   tiers (`just test e2e`) only on PRs labelled `ci:full` and weekly.

**Say "beta" until 1.0.0, and don't apologise for it.** Every release before 1.0.0 is a beta, past
alpha. The home page says so and links the README's Status section, which keeps the detail. Durable engine:
proven. Forge-native domain model: proven against a fake forge. Forge adapters
and Kubernetes execution: implemented and tested, not yet hardened. Being upfront
there is what makes every other claim believable.

## Voice

Write like a developer tool: concise, technically precise, witty only when it
fits. No corporate language ("enterprise-grade", "seamless", "supercharge",
"next-generation"), no exclamation marks, no "revolutionary". Prefer
understatement to superlatives. If a sentence would embarrass you in a code
review, cut it.

| Prefer | Avoid |
|---|---|
| CI engine for Kubernetes; forge-native, durable core | durable CI (bare adjective) |
| treats your run as state, not a process | resilient / robust / bulletproof |
| resumes from the last completed step | "never fails" |
| GitHub and Forgejo adapters implemented, not yet hardened | works with GitHub (no qualifier) |
| built AI-first (development pace) | AI-native / AI-powered CI |
| inspired by Woodpecker's limits | "unlike Woodpecker" (swipe) |
