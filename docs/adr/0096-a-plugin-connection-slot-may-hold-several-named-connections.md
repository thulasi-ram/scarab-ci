# 0096. A plugin connection slot may hold several named connections; the installation stays the isolation boundary

- **Status:** Proposed
- **Date:** 2026-12-19
- **Deciders:** thulasi.ram (architect)
- **Builds on:** [0072](0072-plugins-a-governed-extension-point.md) §5 (PluginConnection, the
  CredentialBroker), [0074](0074-deployments-leave-core.md) (no deployment record in core),
  [0076](0076-libraries-and-plugins-through-invoke.md) §7 (plugin gates through `invoke`, "plugins
  whose gates may run here")

## Context

An org with 5 Argo CD instances needs 5 installations of the Argo CD plugin today: 5 approvals,
5 connection bindings, 5 upgrades per release and 5 Pods. A manifest slot binds one
PluginConnection per installation (`plugin_connections` has the primary key
`(installation_id, slot)`).

Talking to several instances of one service (Argo CDs, Vaults, clusters, Datadog orgs) is an
ordinary plugin need. The cost of 5 installations is administrative work. Isolation is not the
problem: the operator wants prod kept apart from staging, and separate installations already do
that.

ADR-0072 §5 sketched a PluginConnection scoped to an Environment, matched against the invoked
DeploymentTarget's Environment. ADR-0074 removed DeploymentTarget, and the scope was never
built.

## Decision

### 1. The installation is the isolation boundary

A manifest slot may hold several named PluginConnections. Connections in one installation are
**not** isolated from each other: the plugin's Pod may reach any of them, for any work. Core does
not check which Run, caller or wait a broker call serves.

What keeps staging from prod is the installation, as today:

- each installation has its own Pod, ServiceAccount and connections;
- "plugins whose gates may run here" (ADR-0076 §7) lists installations per Environment, so
  Run creation refuses a staging Run that invokes `plugin:argocd-prod/…`;
- the vendor's own RBAC limits each connection's token.

An org groups connections by how much it trusts them to share a Pod. For the 5 Argo CDs:

| Installation | Connections | Listed on |
|---|---|---|
| `argocd-prod` | `prod-us`, `prod-eu` | Environment `prod` |
| `argocd-nonprod` | `staging`, `qa`, `dev` | the other Environments |

Adding a 6th Argo CD to a group is a connection an org admin binds: no plugin release, no new
approval, no new Pod.

An installed plugin is trusted code: an org admin approved its image digest and manifest. Core's
checks on which connection is used (§3, §4) are guardrails against mistakes in pipelines and
plugins. They do not contain a plugin that misbehaves. Containment is the installation, its own
Pod and the vendor's RBAC.

### 2. Pipeline syntax: `invoke:` may be a map keyed by kind

```yaml
- id: live-qa
  needs: [bump]
  invoke:
    plugin: argocd-nonprod/wait-live
    connections: { argocd: qa }
  with:
    app: payments-api
    image: ${{ outputs.bump.image }}
  gate: { expires_after: 1800 }
```

- The string stays as the short form: `invoke: plugin:argocd-nonprod/wait-live` is
  `invoke: { plugin: argocd-nonprod/wait-live }`. Existing pipelines don't change.
- The map names exactly one of `plugin:`, `lib:` or `file:`, so no bare field such as
  `target:` or `ref:` is needed for "the thing invoked".
- `connections:` is allowed only beside `plugin:` and maps a slot to a connection name. The name
  is decided at Run creation (§9), so Run creation can refuse a name the installation does not
  have.
- `with:` stays a step key. It holds the invoked thing's inputs, which the Library or the plugin
  reads. The `invoke:` map holds what core resolves for the invoke.

Rejected: `connections:` as a step key (it means nothing without `invoke:`), and an
`invoke_options:` step key (a catch-all name for the same reason).

### 3. A step that names no connection uses the one named `default`

- Each existing binding becomes the connection named `default`, so every pipeline written before
  this ADR keeps working.
- When the slot has no connection named `default` (`argocd-nonprod` holds `staging`, `qa` and
  `dev`), Run creation refuses the Run and lists the names the slot has.
- Each pending wait the plugin lists carries the chosen connection of each slot,
  `"connections": { "argocd": "qa" }`, filled with `default` when the step named none.

Rejected: a default the admin marks on one connection (moving the mark sends every unnamed
pipeline to another destination with no change in any pipeline file), and refusing whenever a
slot has more than one connection (binding a second connection would break every existing
pipeline of the installation at its next Run).

### 4. `run.create` policy sees the chosen connection: a choice rule, not a grant

- The `run.create` input carries each plugin gate's chosen connections, always resolved
  (`default` included), as an optional list of `{slot, connection}` on the gate. It is optional so
  decisions recorded before it still decode. It is a list because the policy schema has no map
  type. It is not on `origin`, which `gate.resolve` and `step.admit` share.
- An org writes **deny** rules on it, with everything `run.create` sees (Project, ref, trigger,
  Environment). For example, a staging Run may not point its wait at the `qa` Argo CD.
- Run creation refuses an unknown connection name before Policies are consulted, as it refuses a
  yanked library. The policy test does the same.
- The grant stays per installation: `PluginsAllowed` lists installations, never connections. A new
  connection therefore needs no Policy edit, and §1's "a 6th Argo CD is a binding" holds.
- It is a **choice rule**. It governs what the pipeline asks for, not what the plugin calls (§1).
  The decision log, UI and docs say "chosen connection", never "allowed connection". Only the
  broker journal shows which connection a plugin called.
- Like `PluginsAllowed` today, it is checked once, at Run creation. A tightened rule does not
  reach waits already open, and a rerun keeps the Run's choice.
- When a Library picks the connection, the rule still sees it through the gate's origin chain,
  though the pipeline author does not.
- The plugin contract gains one rule: a plugin keys every cache of a connection's data on the
  connection, so one wait is never answered with another connection's read.

Rejected: listing connections in `PluginsAllowed` (every new connection would need a step-up
Policy edit on top of the step-up the connection already needs), and a CEL condition stored on
the connection binding (it would lose Policy versions, audit mode, the policy test and one place
to read every rule).

### 5. A connection's name is fixed once bound

- A name is a DNS-1123 label, like a plugin's name, so it is safe in a broker path and a journal
  row.
- There is no rename. A different name is a new connection: bind `stg`, move the pipelines,
  remove `staging`. A pipeline that still names `staging` is refused at Run creation with the
  names the slot has, never sent elsewhere.
- Removing a connection is refused (409) while an open wait chose it; the refusal names the
  Runs and steps. Each gate stores its chosen connection, so core knows.
- Re-binding a name to another URL or credential stays what it is today: the step-up operation
  `plugin_connection.put`, journaled, and the broker cuts open streams on the old binding.
- A deny rule that names a connection to refuse fails open when a new name appears, whatever
  the rename rule. The docs show choice rules that name what may be chosen, so a new name is
  denied until it is listed.

Rejected: a rename refused while a Policy names the connection (core cannot tell reliably
whether a CEL rule names one: `startsWith('stag')` names none literally), and a rename that
pipelines follow through an alias history (hidden aliasing for a rare admin action).

### 6. A broker call names its connection in its own path segments

```
/_scarab/plugin/v1/slots/argocd/connections/qa/api/version
/_scarab/plugin/v1/connections/argocd/api/version      (today's route: the connection `default`)
```

- The literal `slots/…/connections/…` route can't be ambiguous, so the broker never reads a
  path differently depending on the manifest.
- Each connection has its own base URL (`…/slots/argocd/connections/qa`), so a plugin builds one
  SDK client per connection.
- Today's route keeps its meaning as the short form for `default`, so installed plugins keep
  working.
- An unknown connection is a 404 that names the slot, journaled as refused. The journal records
  the connection of every call, and each response carries `x-scarab-connection`, which the
  cache-key rule of §4 uses.

Rejected: `/connections/{slot}/{connection}/…` (today's `/connections/argocd/api/version` would
then name a connection `api`), `{slot}@{connection}` and other one-segment separators (`.`,
`~`, `:`), and an `x-scarab-connection` request header (invisible in the URL, and a forgotten
header silently reaches `default`).

### 7. Read rules per slot, request budget per connection, kill switch per installation plus suspend per connection

- **Read rules** stay per manifest slot and apply to every connection of the slot. The manifest
  says what the plugin does with the service, not with one instance of it. An admin narrows one
  connection through its token's vendor RBAC.
- **In-flight limit and request budget** are per connection: 16 in flight and 600 a minute each,
  per server process, with the 256 in flight of all installations together unchanged. Merging
  installations then changes neither what each destination is protected by nor the total, and a
  busy connection cannot starve the others. Calls that use no connection (`whoami`, PluginApi)
  keep a per-installation budget.
- **The kill switch** stays per installation. A connection can also be **suspended**: the broker
  refuses its calls (journaled `suspended`) and cuts its streams, and keeps the binding and the
  open waits, which carry on after a resume. Suspending tightens and needs no step-up; resuming
  follows the kill switch's rule. Without it, merging would make the only emergency stop coarser,
  and removing the connection is refused while a wait uses it (§5).

Rejected: read rules narrowed per connection by the admin (a second rule editor for what the
token's RBAC already does), a budget per installation (several destinations would share what one
had), and no stop per connection.

### 8. A slot opts in with `multiple: true`

- `multiple: true` on a manifest connection slot lets it hold several connections. It is absent
  when false, so serde writes nothing new for a manifest approved before this ADR and its SHA-256
  (`manifest_sha256` hashes serde's output) does not change. A slot without it holds only
  `default`, so a plugin that does not handle several connections never sees one.
- Core allows at most 32 connections per slot, a constant like the 16 slots per manifest.
- An upgrade that adds `multiple` is wider and needs a step-up. One that removes it is refused
  while the slot holds a connection other than `default`.
- `multiple` is refused on a passthrough slot: a cloud identity's account and role are settings,
  not destinations, and no use needs several passthrough destinations. `delivered` mode is not
  built and will decide for itself.
- `whoami` lists each slot's connection names and whether each is suspended, so a plugin builds
  one client per connection at start-up and re-reads the list on its standby check. URLs and
  credentials stay with the broker.
- `ConnectionSlot` and `PluginGateSpec` refuse unknown fields, so during a rolling server upgrade
  an old replica cannot read a manifest with `multiple`, or a Run that names a connection. A
  step that names none writes nothing new. This is the same as earlier manifest fields.

Rejected: `max_connections: <n>` declared by the plugin (the connection after the n-th would need
a plugin release, against §1).

### 9. A connection name is decided at Run creation, so a Library or a launch parameter can supply it

A connection name in `connections:` is a literal, or exactly `${{ inputs.<name> }}` of a `string`
input: in a Library, the caller's `with:`; in a Pipeline file, a launch parameter. Scarab decides
it when the Run is created, as it decides `registry_auth: ${{ inputs.push }}`, and the Run keeps
it.

```yaml
# lib:deploy-argo
interface:
  inputs:
    - { name: argo, type: string }
steps:
  - id: live
    invoke:
      plugin: argocd-nonprod/wait-live
      connections: { argocd: ${{ inputs.argo }} }
```

- The caller writes `with: { argo: qa }`. With a launch parameter, the person who starts a manual
  dispatch picks the connection.
- A value not known at Run creation (the caller's template reads `event` or `outputs`) is
  refused. Unlike `registry_auth`, which then counts as `true`, there is no safe default.
- Any other expression (`"${{ inputs.argo }}-eu"`) is refused when the Pipeline is compiled.
- Run creation refuses an unknown name, and choice rules (§4) see the resolved name, through the
  gate's origin chain when a Library supplied it.

Rejected: the caller's `invoke: { lib: …, connections: … }` passing the name down to every
plugin invoke in the Library (it bypasses the Library's interface and is ambiguous when the
Library invokes two installations), and plugin invokes in a Library always using `default` (a
Library could not be used with an installation that has none).

### 10. Moving to fewer installations: side by side, then uninstall

Core adds no merge operation. An org moves from 5 installations to 2 like this:

1. Upgrade one installation in place to a release whose slot declares `multiple: true` (it keeps
   its id, config and storage, and its binding becomes `default`), or install a new one.
2. Bind the connections, and list the installation in "plugins whose gates may run here" on its
   Environments.
3. Move pipelines repository by repository to `invoke: { plugin: argocd-nonprod/wait-live,
   connections: { argocd: staging } }`. A repository not moved yet keeps using the old
   installation.
4. Wait until the old installations have no open waits, then uninstall them. A Pipeline that
   still names one is refused at Run creation, never redirected.

Uninstalling an installation with open waits shows a warning that lists them, and does not refuse:
those waits only expire or are rejected (ADR-0076 §7), and the kill switch covers emergencies.

Rejected: old installation names kept as aliases of a connection of the new installation (the
hidden aliasing §5 rejects for renames), and a "move connection" operation that keeps the stored
credential (a new step-up operation used once per org; minting new read-only tokens takes a
minute and rotates them).

### 11. A link slot may be bound once per connection

- A manifest link slot may declare `per_connection_of: <slot>`, naming a slot with
  `multiple: true`. The field is absent otherwise, so manifest hashes do not change.
- An org admin then binds one base URL per connection of that slot. A link stays separate from
  the connection's base URL: a viewer's browser opens it, and the broker's destination is often an
  address only the cluster can reach.
- When a step panel asks to open the slot, core uses the binding of the gate's chosen connection,
  which it knows from the frame's Run and step. A Run panel names the connection. A connection
  with no link binding offers no link, as an unbound slot does today.

Rejected: opening the connection's own base URL (often an in-cluster address), and one link slot
per instance in the manifest (the org's instance names would be in the plugin, so a new instance
would need a plugin release, against §1).

## Consequences

- An org with several instances of one service runs one installation per group of instances it
  trusts to share a Pod, instead of one per instance. For the 5 Argo CDs, that's 2 installations
  instead of 5, so 2 approvals, upgrades and Pods.
- Merging instances into one installation removes the hard boundary between them: its Pod can
  call every connection. An org that merges prod with staging accepts that, and the docs say so
  where they show how to group connections.
- Installed plugins and approved manifests keep working unchanged: today's binding is `default`,
  today's broker route reaches it, and new manifest fields are absent unless declared.
- The plugin contract grows: a plugin that declares `multiple` reads each pending wait's chosen
  connection, calls `/slots/{slot}/connections/{name}/…`, builds one client per connection from
  `whoami`, and keys every cache of a connection's data on the connection. The Argo CD plugin's
  `(app, image)` read cache changes accordingly.
- What core stores and shows: the connection table's key becomes `(installation, slot, name)`;
  the broker journal gains a `connection` column (NULL on rows from before, read as `default`)
  and a filter by connection; the admin page lists each slot's connections with their base URL,
  suspended state and last call, and offers bind, re-bind, suspend and remove, with link
  bindings beside them; the Run page and `scarab validate` show each plugin gate's chosen
  connection; the pending-gates answer and the frame context carry it.
- `run.create` choice rules (§4) and the connection's name (§5) are checked once, at Run
  creation. A rule tightened later does not reach open waits or reruns of the Run.
- Pipeline syntax grows the `invoke:` map (§2), and `connections:` accepts exactly
  `${{ inputs.<name> }}` (§9). `scarab validate` and the docs cover both.
- The PluginConnection row of CONTEXT.md no longer says a connection may be scoped to an
  Environment, which was never built (ADR-0072 §5 depended on DeploymentTarget).

## Alternatives considered

### Connections of one installation scoped to the Runs that may use them

One installation for all 5 Argo CDs, with each connection scoped to Environments and Projects.
Each broker call names the plugin-gate wait it serves; the broker forwards to the connection core
stored on that gate at Run creation, and refuses a closed wait or another installation's.
Connections could also allow calls with no Run behind them. Rejected on 2026-12-19:

- **Against a compromised plugin, the boundary is soft.** One Pod has authority over every
  connection. A plugin lists every open wait of its gates, prod's included, so it can read prod
  whenever a prod wait is open, for as long as the gate's `expires_after` (which has no cap)
  allows.
- **Core can't see where data goes after a call.** The Argo CD plugin caches reads by
  `(app, image)` (`plugin-argocd` `src/ui/mod.rs:88`), so a staging panel can be served a read
  made for a prod wait. Core checks which wait opened a connection, not what the plugin did with
  the answer.
- **It only works for Runs.** A page, endpoint or background job has no wait. Checking a caller
  against an Environment needs a role bound to an Environment, and roles bind only to the org or
  a Project.
- **It costs a lot of core work for that guarantee:** wait references, a connection stored per
  gate, stream rechecks, an expiry cap, whether reaching a prod connection needs an approval,
  links per connection, cache-key headers.
- **The hard boundary exists already:** separate installations.

Also rejected within that design: a secret wait token (the plugin lists every wait, so secrecy adds
nothing), and a status-only probe for calls with no wait (200 and 404 answers on a `*` rule
still let a plugin list prod app names).
