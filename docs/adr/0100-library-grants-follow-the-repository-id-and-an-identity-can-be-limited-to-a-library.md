# 0100. Library grants follow the repository's id, and a cloud identity can be limited to one library

- **Status:** Proposed
- **Date:** 2026-12-23
- **Deciders:** thulasi.ram (architect)
- **Builds on:** [0076](0076-libraries-and-plugins-through-invoke.md) (libraries, trust kept per source),
  [0090](0090-cloud-identities.md) (cloud identities),
  [0099](0099-a-library-lists-the-permissions-it-asks-for-and-the-org-gives-them.md) (the permissions list)
- **Changes in 0099:** grants and choices are kept by source name; `optional` on a secret is refused; a
  missing secret fails the Step at its launch; a choice cannot be kept to one library
- **Tickets:** git-bug 221ee73, 488444c, b321f04

## Context

0099 left three things open.

- Grants and identity choices are kept by the repository's name. A new repository under a name that was
  given up has them.
- Choosing `ecr-push` for the image library does not stop another Pipeline in the Project from listing
  `ecr-push` on a Step of its own.
- A secret that a library lists and nobody set is found missing when the Step launches, after the Steps
  before it have run.

## Decision

### 1. The forge's repository id is part of the source

A fetch asks the forge for the repository's id and stores it on the version. A grant or a choice stores
the id of the version it was given to. A version gets what has its source name and its id. Another id is
another source: no grants, no choices, and an upgrade must accept every entry.

The id is read after the file. If the name moves between the two reads, the earlier repository's content
gets the new id, which gives it less. In the other order, new content would get the trusted id.

**Records from before have no id and keep working.** A version with no id matches a grant with none. The
next fetch saves the id on every record of that repository in the org, for all its files, so no admin
approves again. Two cases are left out:

- a record older than the repository, by the forge's creation date (with 10 minutes of slack), or any
  record when the forge gives no date. It may not be about this repository;
- every record, when one of them already names another id.

An installed version left out this way keeps no id while it is installed, so a fetch of the same content
does not take its grants away. After it is removed, a fetch of the same file gives its record the id, and
the install accepts every entry, as a first one does.

A grant or a choice made by hand finds its id in its own transaction, under the lock that a fetch holds
while it saves one.

**A fetch with no id is refused when the org relies on the repository**: it has an installed version, a
grant or a choice from it, or an id. Otherwise anyone who can use up GitHub's limit for requests without
credentials could skip the rule above. With none of these, the version is stored without an id: the
review of a first install is the check.

### 2. A cloud identity may name one library

`only_library` on the identity holds a source and a repository id. The Step's own library, the last one in
its `origin`, must be installed from that source and id. A Step written in the Pipeline, one from a `file:`
library, and one from a library that the named one invokes do not match.

A Run created before 0.27.0 has no record of which version wrote a Step, so it does not get an identity
that is limited. Whether its choice still stands is checked for the version in its stored Pipeline.

It is a property of the identity and not a Policy, so it holds wherever the identity is resolved: at Run
creation, at launch and at each refresh, before a plugin is asked for a credential. The identity is
resolved first and checked after that. A refused one does not fall through to one of the same name in a
wider scope.

An update that leaves the field out is refused while the identity has a limit. An update replaces the
whole identity, so an older script would otherwise remove the limit without saying so.

### 3. Listed secrets are looked for when the Run is created

Scarab looks for the names, never the values, in the scopes the launch would read. A required secret that
is not set refuses the Run. An optional one is removed from the Step for the whole Run. A Step without it
may need no approval, so a value set later must not reach it.

It does not look when the answer would tell someone which names are set:

- a `file:` library: its author could list names and read the notices, before any approval;
- a fork's Run, which gets no secrets anyway;
- the policy test, which needs only Read.

## Consequences

- **What the id cannot detect:** a name taken over before the first fetch by a repository older than the
  grant; the same repository under other people; a push by someone with write access; a forge that gives a
  wrong id, or a Forgejo set up again under its host name. The review of the diff is the check for these.
- **A limited identity is as safe as the library's Steps.** A Step that runs workspace files or builds the
  repository's Dockerfile runs its author's code with the identity.
- The limit is by file and repository, not by version. An older version counts on a Rerun until it is
  yanked.
- A Project admin can define an identity of the same name with no limit. It has its own id, which is what
  the cloud trusts.
- A Run is refused for a missing required secret also when `skip_when` would have skipped the Step.
- The policy test can allow a Run that creation refuses for a missing secret.
- `run.create` Policies that name a library's source still match by name.
- A fetch makes one more request to the forge. A Run with an installed library that lists secrets makes at
  most four queries for names.
- A 0.26 server ignores ids and limits. Finish the rollout before you install, trust or limit. The 0159
  revert stops while an identity has a limit.

## Alternatives considered

- **Ask every admin to approve again.** It would record the id on purpose. Every org would do it for every
  library, to detect a case that has the diff review in front of it.
- **Check that the installed commit still exists in the repository.** A copy of the history passes, and a
  force-push by the owner fails.
- **Keep the owner's id too.** It adds only the case of a repository moved out and back under an account
  that was registered again.
- **Limit an identity with a Policy.** This works today, by name. It has to be written for each identity,
  and it is not read when a credential is renewed.
- **Several libraries on one identity.** One is enough for the cases we have. Two libraries can have two
  identities, and the cloud's log then tells them apart.
