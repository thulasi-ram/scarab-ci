# 0112. The person who started a Run does not approve it

- **Status:** Proposed
- **Date:** 2027-01-01
- **Deciders:** thulasi.ram (architect)
- **Builds on:** 0075 (Policies), 0078 (the Environment approval gate), 0098 (member groups), 0101 (settings from Helm), 0103 (maintainers),
  0110 (service accounts)
- **Changes in 0078:** an approval by the person who asked for the Run can be left out of the count
- **Confirmed by the owner, 2027-01-02:** a Run whose starter is unknown needs two approvers (section 2). That is the default, and a second
  setting changes it: `unknown_starter`.
- **Built:** both settings (migrations 0191 and 0194), who asked for a Run, the count on the approve route, in the lists of waiting gates, after the wait
  timer and at a launch, the gate panel and the Environment page. Not built: a service account as the starter, which waits for stage 2 of ADR 0110 §7.

## Context

An auditor asks that the person who ships a change is not the only one who approved it. Scarab can do this today with a Policy on
`gate.resolve`; `usage/policies.mdx` has the rule. Three things are wrong with that as the only way:

- It is code to write, for the most common request of an audit, and a reviewer has to read CEL to see that it is on.
- A Policy denies the approval and does not know the approver list. With "every approver must approve", a Run started by one of them can never
  be released.
- The documented rule passes a Run with an unknown starter: a push by a GitHub account that is not linked in Scarab. A person can start a Run that
  way and approve it.

Policies were kept separate from typed settings on purpose (ADR 0075 §7): a setting that most orgs need is a field, and a Policy is for a rule
of one org.

### Example

`production` of `acme/payments` has the approvers alice, bob and carol and needs two. "The person who started a Run may approve it" is off.

1. Alice merges a pull request. The push starts a Run, and its gate waits for two approvals.
2. Alice opens the gate. Approve is disabled: "You started this Run. Two of bob and carol must approve."
3. Bob and carol approve, and the deploy starts.
4. Two weeks later bob reruns the deploy Step alone, which puts production back to this commit. Bob has asked for this deploy, so his approval no
   longer counts. Carol's does, and she is the only one left on the list, so the deploy starts.

With four approvers, two would be left and carol's approval is one of the two needed. The launch is then refused: "Rerun the gate, so that
somebody else approves." So it is when one approval is needed and bob gave it.

## Decision

### 1. A setting of the Environment

An org Environment gets `self_approval`: `allow` (default, as today) or `refuse`. The page calls it "The person who started a Run may approve it".
It is set for the Environment and holds for every repository; a repository cannot change it. It can be set by Helm, API and page, like
`replace_waiting_runs` (migration 0140), and it is in `scarab config export`. Changing `refuse` to `allow` is a loosening and asks for a passkey. A
maintainer confirms the change with a passkey in both directions, as their other changes (ADR 0103).

Beside it is `unknown_starter`, for a Run that somebody started and Scarab does not know who: `two_approvals` (default) or `usual_approvals`. It is
set in the same places. Changing it to `usual_approvals` is a loosening. It is read only where `self_approval` is `refuse`.

### 2. Who asked for a Run

- the person who started it: by hand, by API, by a push or pull request of a linked account, or through a connected app or their own token;
- the person whose Rerun or Retry made the gate wait again, and at a launch the person whose Rerun produced this attempt;
- for a Run that another Run started, the person who started the first one, and the one who reran it.

The trigger record names the people who asked, and says whether somebody unknown did; a schedule's Run names nobody. A follow-up Run carries the answer of the Run before it, so
an unlinked push stays unknown down the chain. In a Run from before this field, the person it records as its starter is the one who asked; with none
recorded, a schedule's Run included, the starter is unknown.

Ids are compared after following linked accounts. A person with two accounts that were never linked is two people to Scarab. The author of a commit is not the starter when somebody else merged it.

A Retry of the deploy Step adds nobody: it repeats the same attempt under the same approval. A Retry of a Step that failed on the way to the
gate adds nobody either. A Retry does count when it makes a gate wait again that had already waited, as after it was rejected or expired, or
runs a deploy again that had started, as a Retry of an earlier Step whose failure was allowed does. A Retry of a Run that had already ended
the same way counts for the Runs that then follow it once more.

| Case | With `refuse` |
|---|---|
| A schedule started it | no person asked; anyone on the list approves |
| The account that started it is not linked, or the trigger record names nobody | the approvals of two different people are needed, or more if the count says so. With one approver on the list the gate waits until a second is added. With `unknown_starter: usual_approvals`, the approvals the Environment asks for anyway, and at least one |
| A service account started it | it cannot today, as it is a Reader at most. When stage 2 of ADR 0110 §7 is built, its mark gives the unknown case here. ADR 0110 §7 has its own rule for who may turn the two approvals off for such a Run, and `unknown_starter` does not decide it |
| One approver, and they started it | the gate waits, and says who started it and that no other approver exists |
| A group | its members count, except those who asked |
| The Environment has no approvers, and a gate all the same | any Writer but the ones who asked |

For an unknown starter, two approvals mean that at least one person is not the starter. It also closes the way around: pushing from an account that
is not linked. `usual_approvals` opens it again: an approver who pushes from such an account can approve that Run alone.

### 3. How it is counted

The people who asked are taken out of what the rules need:

- "every approver": each of the others;
- a number: that many of the others. When the list names only people, at most as many as are left, as the count is capped today;
- a list for the repository: each of the others on it;
- a list that becomes empty holds the gate. It never means that no approval is needed.

The count is in `ApproverRules` (`scarab-project`), which the built-in release rule (`gate_release` in `scarab-policy`) asks, so it is decided and recorded
with the other rules and its reason is in the Run's Policy decision. On the approve route a person who asked is refused before any passkey, and
their approval is not recorded. While the Environment's rules cannot be resolved the gate is held and nobody is refused: the approval is then
recorded, and not counted. It applies at each place that counts approvals: the approve route, the lists of gates waiting for a person, the
release after the wait timer, and the check when a deploy Step launches. An approval given before the setting was turned on, or before its giver reran the Run, is kept in the history and not counted.

Turning it on affects gates that wait and Steps that have not launched. A Step that runs goes on. At a launch, when the approvals without the ones
of the people who asked no longer meet the rules, the launch is refused and the message says to rerun the gate.

When an Admin saves `refuse` with one person and no group on the list, the page warns: "Runs that alice starts can not be approved by anyone."

### 4. Policies stay

An org-wide rule, or one with an exception, is still a Policy. Both can be on. The docs put the setting first.

## Consequences

- `refuse` gives an auditor one field to look at, also in Git when the Environment is in Helm.
- An org where many people have not linked their GitHub account gets two approvals on most push Runs. The gate says why, and the docs say to
  link accounts before turning it on, or to set `unknown_starter: usual_approvals`.
- An Admin can turn it off, with a passkey and an event. Keep the Environment in Helm where that is not acceptable.
- **Cost:** two columns. With `refuse`, the approve route and the list of waiting gates each add one read of the journals, of the events that say who
  asked, and one of the accounts linked to those people, however many gates are listed. A launch adds the trigger record, and the accounts once
  for each gate in front of the Step. With `allow`, nothing.
- **A schedule is a way around** for an approver who can land a commit alone: they add or change a schedule that deploys, and approve its Run. A required
  review on the default branch closes it. The docs say so.
- **Migration:** `ALTER TABLE org_environments ADD COLUMN self_approval TEXT NOT NULL DEFAULT 'allow'` with a CHECK, and `unknown_starter` the same
  way with `two_approvals`. No rewrite. The table is small. A server that does not know `unknown_starter` asks for two people.
- **Old and new servers together:** an old server ignores the field and would count the approval. New servers check again at launch, but an old one
  may launch. A follow-up Run that an old server creates does not say who asked, so it counts as unknown and needs two people. An old server that saves
  the Environment leaves the column as it is. Turn it on after every server is upgraded. After a rollback self-approval works again: the
  column stays and older servers do not read it, so the setting is back after the next upgrade. A server of 0.37 refuses to start on Helm values
  that have the key, so it has to leave them first, and come back with the upgrade. A Policy is the way to keep the rule meanwhile.

## Alternatives considered

- **Only better docs for the Policy.** No code. The deadlock with "every approver" stays, since a Policy cannot change what the list needs.
- **A setting that writes a CEL Policy.** One engine. The generated rule has the same deadlock, would appear in the org's Policy list where it could
  be edited, and changes with the Policy input format.
- **Put it beside the engine, in the approve route.** Smaller. The decision record would not show it, and the timer and launch checks would each need
  a copy.
- **On for every Environment.** What an auditor wants. A team of one could no longer deploy after an upgrade.
- **Refuse an unknown starter.** Simple. A push from an unlinked account could then never be deployed.
- **Let an unknown starter pass, and say so.** No extra approvals. Anyone can avoid the rule by unlinking an account. This is
  `unknown_starter: usual_approvals`, for an org that decides to accept it, and not the default.
