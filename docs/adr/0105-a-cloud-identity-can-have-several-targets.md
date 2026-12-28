# 0105. A cloud identity can have several targets, and the Pipeline picks one

- **Status:** Proposed
- **Date:** 2026-12-29
- **Deciders:** thulasi.ram (architect)
- **Builds on:** [0090](0090-cloud-identities.md) (cloud identities),
  [0099](0099-a-library-lists-the-permissions-it-asks-for-and-the-org-gives-them.md) (the permissions list),
  [0100](0100-library-grants-follow-the-repository-id-and-an-identity-can-be-limited-to-a-library.md) (an identity
  limited to one library)
- **Changes in 0090:** an identity can hold several sets of settings or audiences; a certificate's subject can have
  UID and a token `scarab.target`
- **Changes in 0099:** the org still chooses the identity for a library's entry, and the Pipeline now names its target
- **Ticket:** GitHub issue 395

## Context

An identity holds one set of settings, so it reaches one role in one account. An Environment can cover several accounts.

### Example

Acme's `staging` has the cluster `web` in AWS account `111122223333` and `data` in `444455556666`. One Pipeline reads app
secrets for both. Today Acme defines two identities, or two Environments, for one right that the same people approve. The names of
the accounts end up in identity names, and a library can be given only one of them.

## Decision

### 1. An identity may have targets

A target is a name and a full set of the plugin's settings, or an audience for a token identity. An identity has targets or it
has settings of its own, never both. At most 32 targets, 16 KiB together, and no two with the same audience or settings: a rule
that refuses one would not keep a Step out of the other.

All targets share the identity's id, scope, library limit and approval. Adding, changing or removing one takes the rights and the
passkey of any edit to the identity, and the audit record names the targets. An edit is refused when the targets changed since it
read them.

### 2. Trust is the org's, the destination is the Pipeline's

The org decides who may use the identity. The Pipeline decides which target a Step gets:

- a Step in the Pipeline file: `identities: [{ name: aws-app-secrets-read, target: data }]`;
- a Step of an installed library: `targets: { registry: data }` on the invoke Step, by the library's entry name, for a
  library the Pipeline invokes itself. A library file never names a target.

The value is fixed text or exactly `${{ matrix.<dimension> }}`. Both are in the file at the Run's commit, so whoever starts a Run
does not choose the account.

### 3. No default and no fallback

| The Step | Run creation | Launch and refresh |
|---|---|---|
| names no target, and the identity has some | refused, the names listed | the credential is withheld |
| names a target the identity does not have | refused, the names listed | the credential is withheld |
| names a target, and the identity has none | refused | the credential is withheld |

It holds for an optional entry of a library too: a wrong target is a mistake in the Pipeline. A Run of a fork's code gets no
identity and learns nothing about targets. A Step gets one target of an identity.

### 4. The credential names the target

A certificate has the target's name in UID, and a token in `scarab.target`. Both are left out for an identity with no targets, so
its credentials do not change. CN and `sub` stay the identity's id.

The plugin gets the target's settings and not its name. Its contract does not change.

### 5. The Run records what a Step was given

Each launch that gives a Step a credential appends one `StepCredentials` entry to the Run's event log: names of secrets, cloud
identities with id and target, the forge token's repository and access, and where the registry credential is from. It holds no
value. It is written before the backend starts the Step, and a failed write fails the launch. A launch that another server tries
again can leave a second entry for the Attempt; readers take the last.

## Consequences

- Approving an identity, for a person or a library, covers every target it has and gets later. Accounts that need different
  approval belong in separate Environments or identities. A Policy can block a target: its input has `identity_targets`.
- With one identity per account the cloud could tell them apart by CN. With targets, Scarab does. We have not tried UID in an AWS
  trust policy, and the docs do not advise pinning it. For a token they show a rule that pins `scarab.target`.
- Pipelines that use an identity are refused from the moment it gets targets until they name one. In their Runs under way, a Step
  that has not started gets no credential, and a running one's is not renewed.
- A matrix on an invoke Step copies the whole library: pushing one image to two accounts builds it twice.
- Steps shared through a `file:` library, and a library that another library invokes, cannot use an identity with targets.
- A compiled Pipeline that names a target has IR version 11, which an older server refuses. An older server that signs for an
  exchange a new one started leaves UID out, and it does not refuse a Step that names no target. So every server is upgraded
  before an identity gets its first target.
- One migration, additive. Its rollback refuses while an identity has targets.

## Alternatives considered

- **An identity per account.** It works today. The account goes into the name, and one library entry reaches one account.
- **An Environment per account.** It splits approvals, secrets and history that belong together.
- **A template for the account id in the settings.** AWS profiles and trust anchors have ids of their own, so the account id
  is not enough.
- **The org picks the target with the library's identity.** Then one library could reach one account only.
- **Reading `inputs.*`.** Whoever starts a Run would choose the account. It can be added later.
- **A default target.** A forgotten `target` would reach an account without a word.
