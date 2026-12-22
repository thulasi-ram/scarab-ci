# Handoff: complete the plugin contract (multi-instance connections, request scoping, scoped bindings)

Next session's goal: **grill this into an ADR** with the owner. Design only. Do not build until the owner explicitly says go.

Repo: `/Users/thulasiram/workspace/personal/scrarab-ci` (product name `scarab`; read `CLAUDE.md`, `CONTEXT.md`, `docs/WRITING.md`).

## Where this came from

- The owner runs **5 Argo CD instances**. Today the Argo CD plugin (`github.com/scarab-ci/plugin-argocd`) needs **5 installations**: 5 approvals, 5 connection bindings, 5 upgrades per release, 5 Pods.
- I offered options:
  - (c) keep 5 installations, but add "install another" and "upgrade all" to core;
  - (b) one installation, Argo CD picked by a gate input;
  - (b′) one installation, Argo CD picked by the Run's Environment;
  - a plugin-only variant using the existing multi-slot manifest.
- I said (b)/(b′) "need core work".

## What the owner meant (the key point)

> "If we say core work is needed, then our interface with plugin is not concrete enough."

- **Needing a core change for an ordinary plugin need is a gap in the plugin contract, not an Argo feature request.** "Talk to N instances of the same service" is ordinary: several Argo CDs, Vaults, clusters, Datadog orgs.
- **The fix is to complete the contract once**, so multi-instance (and the next plugin like it) is plugin-only work.
- **Do not frame this as "Argo support in core"**, and do not special-case Argo (see memory `scarab-no-first-party`: first-party is third-party).

## Principles to carry into the ADR

1. **Generic contract, no vendor special cases.** Whatever is added works the same for every plugin.
2. **The plugin chooses; core authorizes.** The plugin picks which instance to call. Core checks that choice against the binding's scope at the broker. Credentials never reach the plugin, as today.
3. **The Environment boundary is enforced by core, not by plugin goodwill.** A staging Run must not be able to reach prod's instance, even with a buggy or hostile plugin.
4. **Ordinary needs need no core change.** Adding a 6th instance is a binding the operator makes, not a plugin release and re-approval.
5. **Backward compatible.** A one-connection slot is a set with one default instance, so existing plugins and installations keep working unchanged.
6. Owner conventions (memory):
   - precise compound domain names, no vague bare terms (`precise-compound-domain-names`);
   - talk in end-state / MMP / MLP horizons, never v1/v2 (`brainstorm-horizons-not-versions`);
   - in nuanced design talk, ask in prose and don't use option menus (`no-options-box-in-design-discussion`);
   - explain the stakes, the options and a pick for each open question (`explain-open-questions-dont-assume`);
   - an ambiguous reply is not approval (`ambiguous-reply-is-not-approval`);
   - ADRs guide but don't veto (`adrs-are-guidance-not-law`).

## The three missing primitives (my proposal, to grill, not settled)

1. **Multi-instance connection slots.** A manifest slot can be declared as a set (e.g. `multiple: true`). The operator binds named instances (`prod`, `staging`, …). The plugin addresses `/_scarab/plugin/v1/connections/{slot}/{instance}/…`.
2. **Request scoping.** Each broker request carries what it serves: a wait or Run token the plugin received with the pending gate. The broker then knows the Run's org, project and Environment for every call.
3. **Scoped bindings.** An instance binding states who may use it (Environments, projects). The broker refuses a request whose Run is outside that scope. Policy (ADR-0075 `run.create`) may also see the instance.

Also likely: the pending-gates answer gives the plugin the Run's Environment, so it can choose without an author-written input. Today it does not (see below).

## Open questions for the grill

- **Requests with no wait behind them.** The standby health check and step-panel reads need a rule: any instance with read-only rules? The panel's Run?
- **Scope of shared controls.** Are read rules, the kill switch and the rate budget per slot or per instance? Today the limits are per installation: 16 in flight, 600/min.
- **Who names the instance.** A gate input (literal only, so `run.create` policy can check it), the Run's Environment, or both (default from Environment, override by literal)?
- **Wait token design.** Lifetime, binding to the installation, and replay after the wait closes.
- **Migration.** An existing installation's single binding becomes the `default` instance. How do 5 Argo installations merge into one? Pipelines name `plugin:argocd-prod/wait-live` today, so: an alias, or a rewrite?
- **Manifest hash stability.** New manifest fields must be optional so already-approved manifests keep their hash (see how `image` is handled near `crates/scarab-plugin/src/lib.rs:346-350`).
- **Journal and UI.** The broker journal records the instance. The admin UI shows per-instance bindings and scope.
- **Relation to ADR-0072 §5.** It sketched Environment-scoped PluginConnections that were never built (they depended on DeploymentTarget, removed by ADR-0074). Revive it, or supersede it?

## Code facts (read before the grill; verified 2026-12-18 at main `f4ba06d4d`)

**Slots and manifests**
- `ConnectionSlot` has only `name`, `auth_schemes` and `read_rules`, and denies unknown fields: `crates/scarab-plugin/src/lib.rs:309-319`.
- Up to 16 named slots per manifest: `MAX_CONNECTION_SLOTS`, `lib.rs:111` and `:537`.

**Connection storage and binding**
- One row per `(installation_id, slot)`, with that as the primary key: `crates/scarab-db-postgres/migrations/0056_plugin_connections.sql:15-28`.
- Bind route: `PUT /v1/orgs/{org}/plugins/{name}/connections/{slot}`, in `crates/scarab-server/src/api/plugin/admin/mod.rs:~1312-1392`.

**Broker**
- Route `{BROKER_PREFIX}/connections/{slot}/{*path}`.
- Slot lookup in the manifest at `crates/scarab-server/src/plugin/broker_proxy/mod.rs:~590-603`.
- `bound_credential(installation_id, slot)` at `~:713`; recheck while a response streams at `~:436`.
- The broker attaches the bearer token itself; the plugin never sees it.
- Limits: `broker_proxy/limits.rs`.

**What a plugin gets for a waiting gate**
- `PendingGateDto` (`crates/scarab-server/src/api/plugin/gates.rs:~96-130`) carries run, step, key, gate, attempt, waiting_since, expires_at and the rendered inputs. **It has no Environment and no project.**

**Policy**
- The plugin gate input to policy is only `{gate, plugin}`: `crates/scarab-policy/src/run_create.rs:~447-450`.
- Plugins are allow-listed per installation at org, Environment or Project level (ADR-0076).

**The Argo plugin today** (`scarab-ci/plugin-argocd` at 51a374a)
- One slot, `argocd`, fixed in code (`src/broker.rs:21`; manifest.json lines 9-65).
- Gate inputs `app` and `image`.
- Standby check every 60 s.
- During a `wait-live` gate: application + managed-resources reads every 15 s.

**Docs**
- The one-installation-per-Argo-CD pattern is in `ui/scarab-docs-ui/src/content/docs/usage/deploying-with-argo-cd.mdx:~154-162`.

## ADRs to read

- `docs/adr/0072-plugins-a-governed-extension-point.md` (§5 PluginConnection, Environment-scoped idea)
- `docs/adr/0074-deployments-leave-core.md`
- `docs/adr/0076-libraries-and-plugins-through-invoke.md` (plugin gates, allow-lists, approvals)
- `docs/adr/0086-agents-reach-scarab-through-a-plugin-endpoint.md`
- `CONTEXT.md` for the domain terms (Plugin, Installation, Connection, Environment, Gate).

## Unrelated state (FYI, nothing to do)

- v0.23.3 is released (PRs #321, #323, #324). There are no open GitHub issues.
- The kind stack runs from the worktree `.workspaces/live-test`, which is on the merged branch `fix/dispatch-history-commit`. Don't delete that worktree: the kind cluster mounts it.

## Suggested skills

- **`grill-with-docs`**: the main tool. It grills the design against `CONTEXT.md` and the ADRs, and updates them inline as decisions settle. This session should end with a new ADR, numbered after the highest in `docs/adr/`.
- **`grill-me`**: if the owner wants a pure interview before touching docs.
- **`adhd`**: only for naming the new primitives (instance, scope, wait token). Its output is ideas for the owner to choose from, not decisions.
- **`to-issues`**: after the ADR is accepted, to slice the build into tracer-bullet issues.
