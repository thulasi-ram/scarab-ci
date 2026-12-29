# 0107. A cloud identity can be usable before approval

- **Status:** Accepted
- **Date:** 2026-12-29
- **Deciders:** thulasi.ram (architect)
- **Builds on:** [0078](0078-the-environment-adds-its-approval-gate.md) (the Environment approval gate),
  [0090](0090-cloud-identities.md) (cloud identities), [0092](0092-a-newer-run-replaces-runs-waiting-before-their-commit-point.md) (`replace-waiting`),
  [0105](0105-a-cloud-identity-can-have-several-targets.md) (targets)
- **Changes in 0090:** a cloud identity is Environment authority, now with one exception for the approval; the certificate's OU and the
  token's `scarab.environment` have a third form
- **Changes in 0092:** a Step that uses only such identities is not a commit point

## Context

In an Environment with approvers, a Step that asks for a cloud identity waits for the approval. There are two reasons. The credential
says that the Environment admitted the Step, and clouds trust that. And the approver is the first person who looks at the commit's code.

### Example

Acme's `infra` runs `plan`, `approve`, `apply` in `production`. `plan` reads the state with an AWS role that can change nothing. It waits
for an approval all the same, so people approve a plan they have not seen, or approve twice. Acme can make a second
Environment for `plan`. That splits the allowed refs, the secrets and the history of one place.

## Decision

### 1. An org admin marks the identity

`usable_before_approval` is set when an identity is created, and only at a scope that names an Environment. Such a scope is the org
admin's already, and creating one takes a passkey whose text says that nobody has to approve. A repository cannot mark one itself.

Marked at Environment and Project scope, the identity holds for one repository. It wins over the Environment's own of the same
name, as every narrower identity does, whether that loosens or tightens.

### 2. The mark never changes

Our docs let a trust rule at this scope pin the identity's id alone. With a mark that can be edited, one checkbox
would give the role behind such a rule to code nobody approved. A marked identity is a new id, which no cloud trusts until somebody
writes a rule for it.

### 3. Using authority and needing approval are two questions

A Step *uses* the Environment's authority as before, and Policies read that. It *needs approval* unless its only authority is marked
identities. A secret, a governed grant, an overlay, `forge_token: write`, `deploy: true` on the Step or the Pipeline, or one unmarked
identity beside the marked one, needs it. Gates, missing-gate mode and commit points go by the second question.

Allowed refs hold for both.

### 4. Run creation decides, and each launch and refresh asks again

Run creation writes on the Step which of its identities may skip the approval. A Pipeline that carries that list itself is refused or
has it replaced. A launch and a refresh use a name before approval only when the list has it, the identity it resolves to now is
marked, and the Run may skip the approval. So a Run that waited for approval goes on waiting when a marked identity
appears, and one that did not is refused when the name now means an unmarked identity.

### 5. Only the repository's own code, on a named ref

The approver used to stand in for the rules of a Run with no Environment (0090). Those rules come back: fork code, a Run a comment
started, and a dispatch at a bare commit wait for approval. A comment is left out because Scarab does not check who wrote it.

### 6. The credential says so

OU and `scarab.environment` are `before-approval-<Environment id>`, and the Environment's name is left out. The form follows from the identity
and not from the gate, so a rule in the cloud stays true, and a Step with one marked and one unmarked identity gets two forms. A rule that
pins the Environment's id refuses the marked form.

## Consequences

- Anyone who can push to a ref the Environment allows can use the role with nobody looking. The form warns when every ref is allowed, and
  does not refuse.
- Scarab cannot check that a role only reads. A plan's role usually reads the state, which holds secrets, and the step can print them.
- The mark covers every target. A target added later reaches unapproved code, so the passkey prompt and the audit record of that change
  name the mark.
- A marked identity created for a repository under a name its Pipelines use takes the gate away from their new Runs.
- `deploy: true` on the whole Pipeline still puts the gate in front of `plan`.
- A replaced `plan` is cancelled like any step before the commit point, and a tool can leave its lock behind.
- A Policy that denies on `uses_environment_authority` denies these steps too. `identities_before_approval` is a new
  field for rules about them.
- A Run with such a step has IR version 12, which an older server refuses. An older server ignores the mark and asks for the approval, and
  one that signs for an exchange a new server started names no Environment. So every server is upgraded before the first marked identity.
- One migration, additive. Its rollback refuses while a marked identity exists.

## Alternatives considered

- **A mark that can be edited.** See 2. A separate `sub` for the marked form would need a new cloud rule all the same.
- **The mark in the Pipeline.** Whoever pushes would skip the approval.
- **A second Environment for the plan.** It works today. See the example.
- **A Policy that allows it.** Policies only deny.
- **`none` in place of the Environment's id.** It is not true, and it passes rules written for Runs with no Environment.
- **The Environment's id with a suffix.** It passes a rule with a wildcard at the end, which is the usual kind.
- **Refusing the mark while every ref is allowed.** It would also stop planning on pull requests where every ref is allowed on purpose.
- **Letting comment-started Runs in.** It needs a check of who commented and of whose code the Run then builds. It can come later.
