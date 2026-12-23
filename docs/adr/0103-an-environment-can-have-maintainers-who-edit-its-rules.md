# 0103. An Environment can have maintainers who edit its rules

- **Status:** Accepted
- **Date:** 2026-12-24
- **Deciders:** thulasi.ram (architect)
- **Builds on:** [0071](0071-org-level-environments.md) (org-level Environments),
  [0073](0073-step-up-confirmation.md) (passkey confirmation),
  [0098](0098-scarab-groups-and-forge-groups-as-approvers.md) (approvers),
  [0101](0101-org-settings-can-be-owned-by-the-helm-chart.md) (what the Helm chart owns)
- **Changes in 0071:** §7, for the baseline: someone who is not an Org admin can be given it for one Environment
- **Changes in 0073:** §3, for a maintainer's edit: every change is confirmed, also one that tightens, and each
  on its own
- **Ticket:** git-bug 0a5b1b6

## Context

The team that runs `prod` knows who should approve its deploys. Until now only an admin of the Org could change
that list, and an Org admin can do everything else too: connections, secrets, members, Plugins, Policies.

### Example

1. Amy, an admin of `acme`, opens `prod` and adds Bob as a maintainer. She confirms with her passkey. Bob is a
   Viewer of `acme`.
2. Bob opens **Settings**, sees one section with one Environment, and replaces Carol by Dan in the approver
   list. His passkey prompt says "removes approver `github:carol`" and "adds approver `github:dan`".
3. Bob adds himself. The prompt says "adds you, `github:bob`, as an approver".
4. Amy takes Bob's role on `acme` away. The grant ends with it. Giving the role back does not bring it back.

## Decision

### 1. What a maintainer may do

One thing: replace the baseline protection rules of the Environment they maintain, approvers included. That is
`PUT /v1/orgs/{org}/environments/{env}/protection`. They may name themselves an approver.

The rest stays with Org admins: the Environment's name, description and eligibility, overlays, privilege
grants, secrets, cloud identities, Duplicate, Delete, groups, the choice of forge teams, the search over
people, and who maintains it. A maintainer names a person by their full handle, or a group or team that is
already known to the Org.

**Making someone a maintainer of `prod` trusts them with `prod`.** With Write on a Project that may use it, a
maintainer can name themselves the only approver, deploy alone, and write a Step that reads its secrets. The
page and the docs say so. What still limits them:

- An approval counts only from someone with Write on the Run's Project. A Reader who names themselves cannot
  approve.
- Eligibility, overlays, and Org and Project Policies still apply.
- Approvals given under the old rules stop counting when the approver list changes.

### 2. The grant

A grant is a row with the Environment's id, the person, who gave it and when. It is no role and no scope: `Role`
and `Scope` stay as they are, and nothing that reads them changes. The person must have a role on the Org
itself; Viewer is enough. A role on a Project alone is not.

The grant counts only while that role exists and the person has not left the Org since. A write that ends the
role deletes the grant in the same transaction, with an event. So does each of these:

- the forge says the person left the Org;
- the Helm chart takes the Environment over, or gives it back;
- two accounts are linked: a grant that counted moves to the account that stays, if it still counts there, and
  every other one ends, each with an event;
- the Environment is deleted. One made again under the same name has a new id and no maintainers.

A role given before is no reason for a grant to come back, so a server that still finds one when it gives a role
deletes it first. A server of 0.28 can leave such a row behind.

### 3. How an edit is made

- **From the person's own browser session.** An API token, a connected app, a Plugin and a CLI session never
  carry the grant, and raise no confirmation request for it.
- **Each change has its own passkey confirmation.** It is bound to that request and used once. A confirmation
  that is open for other work does not cover it, and it opens none. It lists each change in words, and is bound
  to that list. Saving what is stored asks for nothing.
- **The request names the rules the maintainer read**, with `If-Match` and the Environment's `ETag`. Without it the
  answer is 428. If Amy saves other approvers while Bob holds his passkey, his change is refused and he confirms
  again, with what it would do now.
- **The write asks again** whether the person maintains the Environment, in the transaction that changes the
  rules, and holds the grant until the end. A grant that was taken away a moment earlier writes nothing.
- **One event in the Org's security log** per change, written with it: the rules before and after, the changes
  as they were confirmed, and the approvers' ids.
- An Environment the Helm chart owns is read-only for maintainers too, and nobody can be made one of it.

### 4. Who gives it

An Org admin, by hand, with a passkey confirmation that names the person. A forge import and the Helm chart
give none. Taking it away needs no confirmation and works at the next request.

## Considered and not chosen

- **A role `Maintainer` between Member and Admin.** Every check that compares roles would have to say what it
  means, and an API token's ceiling could carry it.
- **A scope for one Environment in the role bindings.** An older server reads a binding it does not know as one
  on the Org.
- **A maintainer of a whole Org or Project.** Nobody asked for it, and it is close to an admin.
- **A CLI session.** The confirmation would go through a link that a script can send. It can be added later
  without a change to the table.
- **A tightening without a passkey, as for an admin.** Adding oneself to an empty list tightens the rules, and it
  is the change that matters most.

## Consequences

- Migration 0164 adds a table that no older server reads. While 0.28 and this version run together, a role
  taken away on the old server leaves the row; it does not count, and the next role change deletes it. An old
  server that gives an Environment back from the chart after an old server took it over leaves grants that count
  again.
- `GET /v1/me` does not read the log, so after a leave that an old server handled it can list an Environment whose
  rules the person can no longer change. The write refuses them.
- A rollback runs `rollback/0164_revert.sql`, which drops the grants. The rules maintainers wrote stay.
- `scarab config export` leaves the maintainers out and says so.
