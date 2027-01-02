# CLAUDE.md — working in this repo

Scarab is a durable-execution, k8s-native CI engine in Rust. The dir is
`scrarab-ci` but the product, crates, and CLI are all **`scarab`**. See
`CONTEXT.md` for the domain language and invariants, and `docs/adr/` for
decisions.

## Running & testing locally — use the `just` recipes

**The `just` recipes are the canonical entrypoints for running and testing
Scarab. Prefer them for any test run / dogfood / local verification — do not
hand-roll `docker` / `kind` / `kubectl` / `helm` invocations.** The recipes
encode the correct env, isolated kubeconfig, image source, pull policy, and
kube safety checks; a bare command skips those and drifts from what CI does.
CI runs the same recipes: `ci.yml` runs the workspace suite on every PR, and
`e2e.yml` runs `just test e2e` on PRs labelled `ci:full`, as three jobs that add
up to it (`just test e2e part=<a|b|c>`), and weekly in one cluster.

`just` lists every recipe. The Justfile holds the small ones; the modules
`just/stack.just`, `just/test.just` and `just/check.just` hold the rest, each
recipe with its notes beside it. The modules need just 1.43.0 or later (see the
Justfile header).

| Task | Recipe | What it is |
|------|--------|-----------|
| Compile / test the workspace | `just check`, `just test`, `just test rust <filter>`, `just test model` | `cargo check`; the workspace suite (nextest against the compose Postgres + MinIO in `deploy/test-services/`, so PG and S3 tests run for real) then the UI no-DOM vitest suite; one test or a group by nextest filter; the Stateright models in `experiments/gate-model`, by hand after a change to admission, gates, Reruns or the forge status drain |
| CI gates | `just check all`, `just check clippy`, `just pr <n>`, `just check hooks`, `just check sec`, `just check images <tag>` | `cargo check` + the clippy, `openapi-drift` and chart-immutable gates, and the tests of the merge gate; clippy alone, a warning being an error; whether PR `<n>`'s required checks are green (`.github/required-checks.txt`); install the pre-commit hook that runs `cargo check --tests` on the crates a commit touches; the security scanners (Opengrep, Betterleaks, cargo-deny, Trivy, zizmor) with every finding in `target/sec/report.html` (`docs/security-scanning.md`); critical CVEs in the published images of a tag |
| UI | `just ui [mock]`, `just test ui` | Vite against the kind stack (host address from `deploy/kind/.env`) or against a built-in fixture; vitest + the Playwright specs |
| **Full local stack** (kind) | `just stack up` → `just stack demo [chain]` → `just stack down [keep]` | one kind cluster `scarab-dev`: Postgres + MinIO + Forgejo + the real chart in it; server and Depot run a host-built binary (cargo-zigbuild on macOS) mounted into a thin runtime image; `just stack reload` rolls a rebuild, `just stack logs` follows the server. See `deploy/kind/README.md` |
| **Data Depot** (ADR-0061, ADR-0063) | `just stack logs depot`, `just stack status` | StatefulSet `scarab-workspace` in the release, with its own log and its own `/readyz` |
| **Dogfood** | `just stack up dogfood` | the stack in GitHub App mode with its own database + bucket, behind a named Cloudflare tunnel; reads `~/.config/scarab/dogfood.env` |
| **Public demo** | `just stack up demo-oracle [ref]` | published images onto the Oracle box (`deploy/demo-oracle/`); refuses to run anywhere else |
| **Fault tier** (ADR-0077 ranks 1 to 4) | `just test chaos [<scenario>\|rank1\|rank2\|rank3\|rank4\|all] [seed]`, `just test chaos replay <scenario.json>` | switches the release to its **chaos mode** (database `scarab_chaos`, bucket `scarab-chaos`, both through toxiproxy; 2 servers + 2 Depot replicas), runs three chained Runs under one fault — a Depot Pod deleted with grace 0 mid-drain / mid-feed (rank 1), no fault at two server replicas or a server SIGKILLed mid-drain (rank 2), the log-tail lease owner SIGKILLed mid-append (`kill-tailer`, rank 2: the log's lines stored whole and in order or the log marked incomplete, the secret never stored), Postgres cut off for 45 s mid-drain from the servers or from the Depot (`pg-servers` and `pg-depot`, rank 3, ~3 min each: no server or Depot restarts), the scheduler leader SIGSTOPped past its lease (rank 4); `pause-node` (~8-10 min, last in `all`) `docker pause`s the kind node mid-drain for longer than the lease TTL and shorter than the Pod's grace period, and every Run must still succeed; `depot-down` (~12 min, GH 298) scales the Depot to zero for 240 s while a Step fetches its inputs, and every Run must still succeed, none dead-lettered — and runs the invariant checker in `crates/scarab-chaos` (exit 0 PASS, 1 FAIL, 2 harness, 3 INCONCLUSIVE). Refused while step Pods of the current mode run; then cancels leftover chaos Runs and switches back to dev or dogfood |
| **API test** | `just test api [seed]` | the API against `openapi.json` on the release in its **api mode** (database `scarab_api`, bucket `scarab-api`, emptied first): every operation without a good credential and as a Reader without the role, then Schemathesis as nobody, a Reader and an Admin, then without login. The server and the test are cut off from addresses outside the cluster, and the recipe proves it before the first request. The report is in `target/api-test`; exit 0 no new failure, 1 a finding, 2 not tested. A new route needs a line in `deploy/kind/api-test/operations.txt`. Leaves the server in api mode, cut off: `just stack up` goes back to dev. It and `just stack up` refuse to run at the same time |
| **Full-stack E2E** | `just test e2e` | every live suite against the release in its e2e mode (own database + bucket, plugins on): the `crates/scarab-e2e` cases, a REAL Forgejo in the cluster (adapter + add-connection → bind → hook → push → Run), the forge_token cases over https, with a certificate of the stack's own, the `scarab-executor-k8s` + `scarab-plugin-k8s` cluster suites (namespace `scarab-kube-tests`), the Argo CD plugin against a fake Argo CD, Playwright flows against the web UI the release serves (`web-ui`), a dump and a copy of the bucket restored as a second release (`restore`), `crash_resume` (SIGKILLs the server from the kind node), and last the cases that need a person, with login turned on for the release through the in-cluster Forgejo (`signed-in`: a passkey step-up in the browser, and the published MCP plugin). `just test e2e <filter>` narrows every nextest pass; `just test e2e part=b` runs one of the three parts CI runs side by side. A new pass is a row in `deploy/kind/e2e-passes.sh` |
| Release | `just release <version>` | before a tag: Cargo.toml and Chart.yaml name the version, CHANGELOG.md has the version's section (release.yml makes it the GitHub Release text), every Features entry links a docs page, and a fresh capture of the mock UI matches the committed screenshots (`just docs screenshots` recaptures them). See `docs/RELEASING.md` |
| Housekeeping | `just clean [days]`, `just docs [build \| screenshots [check]]`, `just test coverage` | prune old build artifacts here and in every worktree; the docs site, and the committed UI screenshots recaptured from the mock UI (`check` only compares); the suite under cargo-llvm-cov, which rewrites the coverage baseline |

`just stack up` runs the **Data Depot** (ADR-0061's workspace service) as the
release's StatefulSet, and Step Pods reach it and the server through Services. Forgejo
runs in the cluster in every mode, like Postgres and MinIO. The release has
five **modes**, each its own database + bucket on the same Postgres and MinIO:
**dev** (`just stack up`), **dogfood** (`just stack up dogfood`), **e2e**
(`just test e2e`), **chaos** (`just test chaos`) and **api** (`just test api`). A mode switch is refused
while step Pods of the current mode run. `just test e2e` switches the release
to its e2e mode (database `scarab_e2e`, bucket `scarab-e2e`, TLS in front
of Forgejo, with a certificate of the stack's own) and leaves it there;
`just stack up` switches back to dev, and `just stack reload` after `just test
e2e`, `just test chaos` or `just test api` goes to dev. The tests run on the host: they reach the API on
`SCARAB_ADDR`, Postgres, Forgejo and the Depot through `kubectl port-forward`, and when a test is itself a server a Pod must call (a
fake forge, a results listener), the host address a Pod uses is **probed from
an actual Pod** (`deploy/kind/test-env.sh`), because the kind docker network
gateway is wrong on darwin.

The deployments live under `deploy/`: `kind/` (the stack in its dev, dogfood,
e2e, chaos and api modes, Forgejo included) and `demo-oracle/` (the public demo), plus
`test-services/`, the compose Postgres + MinIO `just test` uses.
Image build contexts live under `docker/` (`server/`, `runtime/`, `sidecar/`,
`wsfetch/`). The clone and build libraries live in github.com/scarab-ci/source
and github.com/scarab-ci/image; core's tests and the kind stack use pinned
copies in `crates/scarab-testkit/fixtures/libraries/`
(`scripts/pin_libraries.sh`). `deploy/helm/` is the distribution chart.

If a recipe is missing for something you need to test, **add/extend a recipe**
rather than running the raw commands ad hoc — that keeps the next run
reproducible.

## Code structure — deslop-please

-  Run [`deslop-please`](https://github.com/deterministic-machines/deslop-please) to check for sloppy code structure: `just check slop` (it checks the Rust workspace and `ui/scarab-web-ui`; a bare run from the root skips the web UI).
-  Errors flagged by `deslop-please` must be fixed from first principles, don't do mechanical moves to hide them.
    - `module-cycle` & `tangle`: what is the intended layer of abstraction? Which module should be at which layer?
    - `field-leak` & `shallow-module`: Why we have these fields/functions at all? What are the patterns of use? Can they be hidden behind a narrow interface? Don't fix each leak one at a time, fix them holistically.
    - Draw a diagram to help user understand the before and proposed after structure.
-  The tree already has findings. Fix the ones your change adds or touches; propose fixes for the others to the user rather than refactoring unrelated code.

## Writing docs

Any prose (docs site, READMEs, ADRs, CONTEXT.md, UI copy) follows
`docs/WRITING.md`: plain and concrete, no intensifiers, few adjectives, none of
the banned jargon. What we may *claim* is governed by `docs/positioning.md`.

## Testing philosophy

Classical (not mockist): mock only true externals; keep the suite minimal in v1
and grow tests from real bugs. See `CONTEXT.md` §8 and ADR-0017.

