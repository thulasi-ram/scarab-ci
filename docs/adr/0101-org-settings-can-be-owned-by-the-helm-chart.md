# 0101. Org settings can be owned by the Helm chart

- **Status:** Accepted
- **Date:** 2026-12-23
- **Deciders:** thulasi.ram (architect)
- **Builds on:** [0060](0060-org-settings-connections-and-secret-management.md) §D (a connection has one owner),
  [0071](0071-org-level-environments.md) (Environments),
  [0098](0098-scarab-groups-and-forge-groups-as-approvers.md) (approver entries)
- **Changes, for chart items only:** [0073](0073-step-up-confirmation.md) §3 and
  [0075](0075-policy-engine.md) §10 (a change that loosens needs a passkey); 0075 §11 ("syncing policies
  from files in a governance repository is not planned")
- **Tickets:** git-bug 6eab080, 07e405d

## Context

Environments and Policies are edited in the UI. Teams that keep the rest of their install in Git want
these there too, reviewed like code. `scarab config export` (0.27.0) prints them, and nothing reads the
file back.

`scarab.connections` already lets the chart own forge connections: the server writes them at start, the
UI shows them read-only, and a connection that exists in the UI under the same id refuses the start.
This ADR does the same for org settings, Environments and Policies first.

### Example

Org `acme` has an Environment `production` that Amy, an org admin, made in the UI. The platform team moves
it to the chart:

```yaml
scarab:
  orgSettings:
    - org: acme
      environments:
        - name: production
          take_over: true
          eligibility: { projects: [web-api] }
          approvers:
            - { kind: person, name: "github:amy" }
            - { kind: group, name: release-managers }
          protection:
            allowed_refs: [refs/heads/main]
            approval_gate: { required_approvals: 1 }
      policies:
        - name: no-latest-images
          checkpoint: step.admit
          # … the Policy, as in the UI's YAML editor
```

1. `helm upgrade` runs a check while the old servers still serve. Without `take_over: true` it stops here:
   ``acme: Environment `production` exists in the UI. Add take_over: true to hand it to the chart, or take
   it out of the values.``
2. The new server writes the settings, and records each item as the chart's.
3. Amy opens `production`. The page says "Managed by configuration", its fields cannot be edited, and it
   shows when the chart last changed it. She can still set the Environment's secrets.
4. There is no group `release-managers` in `acme` yet. The page lists it as "not found, nobody can approve
   through it". Amy creates the group and adds two people with her passkey. They can approve from then on,
   without a restart.
5. Later the team deletes the entry. `production` keeps its rules, and Amy can edit it again.

## Decision

### 1. One item, one owner

An item is one Environment, or one Policy of an Org or of a Project. The chart owns the items in its values
and the UI owns all others, in every Org of the install. An Org's admins cannot opt out.

A chart item is read-only for everyone, Owners included, in the UI, the API and MCP. The store refuses the
write, in the write's own transaction, so a change that waited for a passkey while the chart took the item
is refused too.

| Part of an Environment | Owner, when the chart has the Environment |
|---|---|
| name, display name, description, eligibility, approvers, protection, approval gate | chart |
| each Project's privilege grant (`privileges:`) | chart: a grant loosens |
| each Project's overlay | UI: the Project's admin writes it, and it can only tighten |
| secrets and cloud identities | UI |
| a copy made with Duplicate | UI, as a new Environment |

A Policy is owned whole. An admin can add another Policy in the UI beside a chart one. It can deny more and
cannot allow what the chart's denies (0075 §7).

**A part the entry leaves out has the default of a new Environment**, and the page shows it. "Left as it
is" would give the item two owners. Two defaults are the loosest value: no approvers, and any ref. So
`approvers` and `allowed_refs` must be written, `[]` included. A deleted line then refuses the start and
does not open `production`.

### 2. Applied at start, all or nothing

The values become a file mounted in the server's Pod, and a changed file restarts the Pods. The keys are the
API's (snake_case), as in `scarab.connections`. An unknown key refuses the start.

A starting server takes a database lock, checks every item, and then writes them all in one transaction. One
clash leaves everything as it was. It writes only items that differ, so a second replica or a crash restart
changes nothing.

Which items are the chart's, and what the chart last wrote, is kept in a table of its own.

**A clash refuses the start**, as it does for a connection: the name exists in that Org (for a Policy, in
that Org or Project) and the UI owns it. `take_over: true` on the entry hands the item to the chart. The
item keeps its id, so cloud trust rules that name the Environment's id still match. When the UI item has a
part set that the entry does not mention, such as a wait timer, the take-over is refused and names the part.
Once the chart owns the item the flag has no effect, except after a rollback (§7).

Nothing an Org's admin does in the UI can refuse a restart with values that were applied before. An admin can
cause a clash only while new values are rolled out, and then the check stops the upgrade or, with
`RollingUpdate`, the old Pods go on.

**An item taken out is released** to the UI with its settings, and a line in the log says so. An Environment
is never deleted this way.

**Only a list that is there and empty releases everything.** The default of `scarab.orgSettings` is null, "not
set": the chart then mounts no file, and a server that is given none changes nothing. What the chart owned
stays read-only, and the log says how to release it. An upgrade in which the values file with the entries was
forgotten looks like this, and it must not hand `production` to the UI. `orgSettings: []` mounts a file with
an empty list. A file with no document, or without the key `org_settings`, refuses the start, because a
template that rendered nothing looks the same.

**A rename is a removal and a new entry.** The old item stays in force, now in the UI, and the new one starts
without the old one's secrets, overlays and id. An Environment's name cannot be changed in the UI either,
because Pipelines use it.

### 3. An Org or a Project that does not exist yet

It does not refuse the start: on a new install no Org exists until the server runs.

Settings are stored by the Org's name, and need no Org to exist. So the server writes them at once, and they
do nothing until a repository of that Org is enabled. **They are in force before the Org's first Run**, on
every replica, with no step that a Run could overtake. The server does not add the Org to the list of Orgs,
so the waiting items neither create it nor decide who may claim it.

At each start the log names the Orgs and Projects that do not exist yet, and says when one differs only in
case from an Org that does (`Acme` and `acme` are two Orgs). A misspelt name shows up only there and in the
check's output.

### 4. Approvers who are not known yet

Groups are made in the UI and people appear when they sign in, so on a new install no name can be found. An
entry that is not found is stored as an approver nobody is. It starts with `~`, as a group's id does, so
every gate that needs it holds, on 0.27 servers too. It never counts as "no approvers". The Environment's
page and the start log list it.

- **A group** is found when an admin creates it under that name, or picks the forge team of that name.
  Picking a team, or renaming an existing group, to a name that waits gives its members the approval, so it
  needs a passkey. Neither does today.
- **A person** is found at once only when they are a member of that Org at that moment (a role in the Org
  itself, or listed by the forge) and never left it, or when they are an approver of the Environment already.
  A role in a Project does not count: its admin can give it to anyone, with no Org admin involved. Anyone else is confirmed on the page by an org admin, with a passkey: "`github:amy` has signed in.
  Is this the person?" It is not done by name alone. A login is one name for the whole install, and whoever
  signs in with it first has it; it can also be given up and taken by someone else (0080).

After that the entry keeps the id. Renaming the group or the login changes nothing, until the entry's own
text changes.

**The server still removes someone who left the Org** from the approvers of a chart Environment, as it does
today. This is the one change to a chart item that the chart did not make. The page says so, the next start
does not put them back, and when they return an admin confirms them again.

### 5. The check before the upgrade

A `pre-upgrade` hook Job runs the new image as `scarab-server config check`. It reads the new values and
the database, writes nothing, does not migrate, and prints what will be created, taken over, changed and
released. It fails on whatever these items would refuse the start for, on a clash in `scarab.connections`, and
on a database that a newer Scarab has used. By default the chart stops the old servers before it starts new
ones, so without the check a clash would be an outage.

- **Its inputs are hook resources**: the new values, and a copy of the database URL when the chart makes the
  Secret. With `secrets.existingSecret` it reads that Secret. The Job uses no service account token.
- **Argo CD** runs it as a `PreSync` hook, before every sync and also before the first one, because it does
  not tell an install from an upgrade. So with no database URL, or a database it cannot reach, the check reads
  the values only, says that it did not compare, and passes. Failing would block a first sync that also
  creates the database.
- **`helm upgrade`** says that it is one (`.Release.IsUpgrade`), and it deletes the log of a check that passed.
  So there a check that could compare nothing fails, after half a minute of tries, and says what to do: correct
  the login, admit the check's Pod in the NetworkPolicy, or set `configCheck.enabled: false`.
- **It does not catch** an item made in the UI between the check and the start; an upgrade with
  `--no-hooks`, or an Argo CD selective sync, which skips hooks; with Argo CD, a database that was down during
  the check; a credential of `scarab.connections` that is missing, or another setting that is wrong.
  The start still refuses in each case.
- `helm install` over an old database has no check. No server is running that it could stop.

### 6. No passkey, and what is recorded

A chart change that loosens a rule asks nobody for a passkey. Whoever can change the values (a merge, or
`helm upgrade`) can remove `production`'s approvers. Protect that repository as you protect the
Environment. 0071 §4 accepts the same for GitOps.

Every item that is created, changed, taken over or released gets an event in the Org's security log, in the
same transaction as the change: `chart_item.applied`, `chart_item.taken_over` or `chart_item.released`. The
actor is `server:chart`, shown as "Helm chart". The event holds the old and new settings, the chart's version
and the hash of the values. A Policy also gets a version with that author. Scarab does not know who changed
the values; the Git or Helm history does.

### 7. While servers change, and after a rollback

- **A Run waiting at a gate** uses the new rules, as after an edit in the UI. A launch whose approvals were
  given under other approver entries is refused and asks for a new approval (0098 §5).
- **With `RollingUpdate`** the settings are in the database, so old and new replicas use the new ones from the
  moment the first new server has applied them. A clash stops the new Pod and the old ones go on. A container
  that restarts in an old Pod could still read the old file, so a Pod that has applied its file once does
  not apply it again after another Pod has.
- **A rollback to a version before this ADR** keeps the settings in force, and lets people edit them in the
  UI. On the next upgrade the check fails and names each item that differs from what the chart last wrote, and
  `take_over: true` accepts the loss of that edit. A start that ran without the check applies the chart's
  values and records both.

### 8. From `config export` to values

The export is not a values file: it has one Org at the top level, ids, overlays, markers for withheld text,
and Policies nested under `policy:`. `scarab config export acme --chart` prints the `orgSettings` entry in the
form above: Environments and Policies with `take_over: true`, descriptions included, ids and overlays left out.
The names are found again on the same install. Before that ships, 07e405d must be fixed, because Policies of a
Project whose repository is not enabled are missing from the export.

## Consequences

- During an incident nobody can loosen or tighten a chart item in the UI. It takes a deploy, and a restart.
  An overlay or another Policy can still tighten.
- A new install with approvers in the chart cannot deploy to that Environment until an admin has made the
  group or confirmed the person.
- One wrong entry for one Org stops the start for every Org of the install.
- The operator of the cluster can change any Org's rules. They can today, through the database; the chart
  makes it an ordinary change with a record.
- Libraries, Plugins, roles and secrets stay in the UI.

## Alternatives rejected

- **The chart overwrites what the UI changed**, as Authentik's blueprints do. These settings decide who may
  deploy. A change that is undone without a word is worse than one that is slow to make.
- **Reload while running.** A change is part of a deploy, where the check has run and someone is watching.
- **Warn about a clash and skip the item.** The values would say `production` needs two approvers while the
  UI's version with none is in force, and only the log would know.
- **A shared Environment**, where the chart sets some fields and the UI the others. Nobody could tell from
  either place what applies.
- **Hold the items until the Org appears.** Every path that creates an Org would have to apply them first, on
  servers of an older version too. §3 has the same result with nothing to run.
- **Refuse the start for an unknown approver.** Only a running server can make the group.
- **TOML.** The other files, Pipelines and Policies are YAML, and TOML writes nested lists badly.

A "create once" mode, where the chart gives a starting value and the UI owns it afterwards, is not decided.
