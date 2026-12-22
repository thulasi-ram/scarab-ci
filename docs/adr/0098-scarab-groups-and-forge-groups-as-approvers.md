# 0098. An Environment's approvers may name a Scarab group or a forge group; groups never carry a role

- **Status:** Accepted
- **Date:** 2026-12-23
- **Deciders:** thulasi.ram (architect)
- **Builds on:** [0037](0037-environment-governance.md) (approval is a gate),
  [0049](0049-identity-and-access.md) (roles are Scarab's, the forge is not asked on a
  request), [0069](0069-identity-links.md) (accounts pinned by the forge's id),
  [0071](0071-org-level-environments.md) (org Environments, tighten-only overlays),
  [0073](0073-step-up-confirmation.md) (step-up), [0078](0078-the-environment-adds-its-approval-gate.md)
  (the Environment approval gate), [0080](0080-principals-have-an-internal-id.md) (ids)
- **Ticket:** git-bug 7637936

## Context

`prod`'s approvers are a list of people. When the platform team changes, an admin edits the list
in each Environment that names it, and in each Project's overlay. Orgs already keep that team
somewhere: in their heads, or as a team on GitHub or Forgejo.

We went through every setting, file and API that names a person. An Environment's approvers (its
baseline, and each Project's overlay) are the only list of people an admin edits. The rest name
one recorded person ("who changed this"), one accountable person (an API token's owner), or a
role.

Throughout, the example is org `acme` with Environment `prod`, the GitHub team `acme/platform`
and the people alice, bob and carol.

## Decision

### 1. Two kinds of group, and neither feeds the other

- A **Scarab group** (`release-managers`) belongs to one Org. Org admins manage its members in
  Scarab. It also works where people sign in with OIDC and no forge.
- A **forge group** (`acme/platform`) is a GitHub or Forgejo team. Scarab reads its members and
  never changes them. On GitHub they include the members of its child teams. Only teams of the
  forge account the Org's connection serves can be named.

An approver entry names a person, a Scarab group or a forge group. Baselines and overlays take
all three.

### 2. A group never grants a role

A group says whose approval counts. It gives nobody Read, Write or Admin on an Org or a Project.
An approver still needs Write on the Project the Run belongs to, as before.

So someone added to `acme/platform` today, who has no role on `web-api` in Scarab, cannot approve
its deploys yet.

### 3. Counting

- **No number set:** every entry must be met. One member meets a group's entry. Someone who is
  listed and is also in a listed group meets both entries.
- **A number n:** n different people, taken from the baseline's people and its groups' members
  together. Someone in two groups counts once.
- **An overlay's entries** are each required, whatever n is.
- A member who left the Org after they were added to a Scarab group does not count, even if they
  are still in the group's list. The Org's security log says when someone left.

An empty group, a deleted group and a group whose members are not known meet no entry. When too
few people are left to meet the rules, the gate holds. A group is never read as "no approvers",
which would let anyone with Write release the gate.

The approval is recorded as the person's. The group is not recorded as the approver.

### 4. A forge group is read again when someone approves

Scarab keeps a copy of a forge group's members, as forge account ids.

- **Every 15 minutes** Scarab reads the teams that some Environment names.
- **When someone presses Approve** on a gate whose rules name a forge group, Scarab reads the team
  first, unless the last good read is under 60 s old. The approval is judged on that answer.
- **Pages, the approvals inbox, the wait timer's release and launches** use the copy and never
  call the forge.

One read of a team runs at a time across all replicas. After a failed read the next one waits
10 s, or as long as the forge asked for; that wait covers every team of the connection. Someone who
approves while another replica reads the team is told to try again. One person can cause at most 10
reads a minute on each replica.

When the forge gives no answer (it is down, the rate limit is reached, the App lost Members: read,
the team is gone), the forge group's entry is not met, and the copy is not used instead. An
approver who counts only through that team is refused with the reason, before a passkey is asked,
and nothing is recorded. Listed people and Scarab groups go on working. An admin can add one with
a passkey, and the waiting gate uses the new rules without a Rerun.

The inbox is polled every 10 s by each open dashboard, and 40 Steps can launch at once, so a
forge call there would be frequent, and an outage would stop deploys people had approved. An
approval is rare, a person is there to try again, and a wrong answer lets someone who left the
team deploy to `prod`.

### 5. After the approval

A launch behind the gate, and the wait timer's release, check two things: the approver entries are
the ones the approvals met (as before), and, when an entry is a group, the people who approved
still meet the rules with the members known now. When they don't, the refusal says to rerun the
gate.

For a forge group this uses the copy, and only a copy at most 1 hour old. When the approvals meet
the rules without that team, the copy's age does not matter. Otherwise, with an older copy, the
Step, or the timer's release of the gate, is refused. The message says when the team was last read
and asks for a fresh approval: rerun the gate, and Scarab reads the team when someone approves.
When the team is gone, or Scarab may no longer read it, the message also says to list other
approvers.

A copy gets that old only when each read has failed for an hour, or when no server ran for that
long. After such a stop, a deploy approved before it may need a second approval.

This leaves a gap we accept. bob approves at 14:00 and is taken out of the team at 14:05. Scarab
reads the team at 14:15. A Step launched at 14:10 runs; one launched at 14:20 is refused. When
reads fail, a launch or a timer release can use a copy up to 1 hour old, so 1 hour is the longest
the gap can be. Removing someone from a Scarab group takes effect at once.

A Step that is already running keeps its cloud identity when its approver leaves the group. The
check is made at the launch. Each token refresh repeats the other launch checks, not this one,
because it would stop a deploy halfway.

### 6. Who may change what

- Org admins create, rename and delete Scarab groups and edit their members.
- Adding a member to a Scarab group always needs a passkey. Removing one does not.
- Naming a group on an Environment follows the rules for naming a person: it needs a passkey when
  a number is set, or when it replaces an approver.
- Changing the number on a list that names a group needs a passkey when fewer different people
  could then release the gate, and when a number is set where there was none. `[alice,
  release-managers]` with n = 2 needs two people. Without the number, alice alone can meet both
  entries if she is in the group. `[release-managers, acme/platform]` without a number needs
  someone from each; with n = 2, two release managers are enough.
- A Scarab group an Environment or an overlay names cannot be deleted.
- Someone who leaves the Org is taken out of its Scarab groups, the last member too: an empty
  group holds the gate.
- Someone who can read a Project and not the Org sees a group's name and size, not its members.

Whoever can add people to `acme/platform`, or to a child team, decides who may approve. The page
says this when an admin picks a team.

### 7. Storage

An entry stays one string in the `approvers` column: a person's id, or a group's own random id.
Renaming a group or a team changes no entry. The id starts with `~`, which no login handle can, so
nobody can sign in under a name that reads as a group.

A server from before this ADR reads a group's id as a person nobody is. Its gates hold, or are
released by the people listed beside the group. A separate column would have read as "no
approvers" on that server.

## Consequences

- An admin edits one group instead of each Environment and overlay.
- An approval on a gate that names a forge group waits for the forge, at most 5 s.
- During a forge outage, nobody can approve through a forge group. Deploys that were
  already approved still start until the copy is 1 hour old. After that they are refused, and need
  a fresh approval once the forge answers, or one from a listed person or a Scarab group.
- Replacing `[alice, bob]` with a group and no number lowers what is needed from two approvals to
  one. It asks for a passkey and says so.
- While servers of an older version run, during a rollout or after a rollback, a gate that needs a
  group holds on them. They do not check that an approver is still in the group when they launch
  or release, and they do not take a leaver out of a group. Their log entry for the leaver is what
  stops that person counting, and there is none when the server had nothing else to take away.
- A Policy cannot read group membership yet. `step.admit`'s `approvers` shows the entry (the
  group), not the people who approved.
- A Forgejo connection's token must be able to read teams: scope `read:organization`, held by a
  site admin, an owner of the organization, or a member of that team.

## Alternatives rejected

- **A Scarab group linked to a forge team**, its members synchronised. One group would have two
  owners: an admin edits it in Scarab and the next sync undoes the edit. It also needs a rule for
  how long a synchronised group stays valid when the sync fails, and any number of hours is either
  too long for someone who was removed or too short for an outage.
- **Roles on groups** ("`platform` has Write on `web-api`"). Repository access is decided on the
  forge. A second place that grants it would let the two disagree, and a mistake in a group would
  open repositories and their secrets instead of one approval.
- **Asking the forge at every launch.** It would close the gap in §5. It would also add
  a forge call to every governed launch, and an outage would stop deploys that people had already
  approved, with nobody there to try again.
- **Asking the forge at every read**, with no copy. The inbox would call it every 10 s for each
  open dashboard.
- **The copy alone at the approval, with a limit on its age.** An approval could count for someone
  removed up to that limit ago. Reading the team at the approval costs one call.
- **A launch that uses a copy of any age.** If the App loses its permission, someone removed from
  the team months ago would still count at every rerun.
- **A launch or a timer release that waits for the team to be read.** The scheduler has no such
  wait for either, and a team unread for an hour is rare. A fresh approval reads the team anyway.
- **Asking whether one login is in the team.** A login can be renamed and then taken by someone
  else. The member list carries account ids.
- **Approvers in Pipeline YAML**, `approve_when` included. Whoever can push could change who
  approves their own change.
