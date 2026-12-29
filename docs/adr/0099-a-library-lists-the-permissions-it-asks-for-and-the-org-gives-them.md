# 0099. A library lists the permissions it asks for, and the org gives them

- **Status:** Proposed
- **Date:** 2026-12-23
- **Deciders:** thulasi.ram (architect)
- **Builds on:** [0018](0018-image-building.md) (the build library, its trust grants),
  [0037](0037-environment-governance.md) (secret scopes),
  [0073](0073-step-up-confirmation.md) (passkey confirmation),
  [0076](0076-libraries-and-plugins-through-invoke.md) (libraries, trust kept per source),
  [0090](0090-cloud-identities.md) (cloud identities)
- **Replaces in 0090:** "A Library declares a slot and the invoking Pipeline binds an identity to it"
- **Ticket:** git-bug a970d55

> **Note (2026-12-29):** the org still chooses the identity for a library's entry. When that
> identity has several targets, the Pipeline names one of them, with `targets:` on the invoke Step.
> See [0105](0105-a-cloud-identity-can-have-several-targets.md).

## Context

A library's Steps can be given five things: the build sandbox, a registry credential, a forge
credential, secrets, and, with this ADR, cloud identities. Today an org admin learns which ones by
reading the file. Three of them need a trust grant for the library's source, each given on its own
button. Secrets need nothing: a library Step that lists `secrets: [npm_token]` gets it. A library
Step cannot ask for a cloud identity.

So an update that adds `secrets: [prod_db_password]` shows as one line in a diff, and the image
library cannot push to Amazon ECR with a role that may only push.

Two other ways to give a library an identity were rejected by the owner: a map on the `invoke`
(`identities: { registry: ecr-push }`), and an identity name passed through `with:`. Both make every
Pipeline author repeat a decision that belongs to the org.

The example throughout is org `acme`, the library `lib:scarab-ci::image::build`, and the Projects
`web` and `api`, which push to ECR.

## Decision

### 1. The library asks

```yaml
kind: library
requires: { scarab: ">=0.26.0" }
permissions:
  cloud_identities:
    - { name: registry, reason: Pushes the image, optional: true }
  secrets:
    - { name: npm_token, reason: Private packages in the Dockerfile }
  build_sandbox: { reason: Runs BuildKit }
  registry_credential: { reason: Pushes the image, optional: true }
steps:
  - id: push
    registry_auth: ${{ inputs.push }}
    identities: [{ name: registry, if: "${{ inputs.push }}" }]
```

- `cloud_identities` is a section of its own, in the file and on the page. In a library, a Step's
  `identities:` names an entry of it. In a Pipeline file it names an identity, as before.
- `secrets` lists the secrets by their own names, as `secrets:` on a Step does.
- `build_sandbox`, `registry_credential` and `forge_credentials` are the three grants of ADR 0076 and
  0018, under the same names.
- `reason` is required, at most 200 characters, plain text.
- An entry is required unless it says `optional: true`. Three kinds may say it: a cloud identity, the
  registry credential and the forge credentials. A Step written for the sandbox does not work without
  it, and `optional` on a secret is refused for now (section 6).
- `if` on a Step's entry takes one of the library's `boolean` inputs, written exactly as above. It is
  decided when the Run is created, as `registry_auth: ${{ inputs.push }}` is, and by the same rules: a
  value not known then counts as `true`. When it is `false` the Step does not ask for the identity:
  no approval gate comes from it, nothing is refused and there is no notice.

### 2. Scarab checks the list against the Steps

A file with `permissions:` fails its check when a Step uses something it does not list, and when it
lists something no Step uses. An unused entry would be allowed now and used by a later version
without showing as new. The check runs when the library is fetched, installed and compiled.

Each library is checked against the Steps in its own file. A library that invokes another does not
repeat the other's list. The other is installed in the org itself, with its own list and its own
review, and trust is decided by the library that wrote the Step (ADR 0018). If the outer list had to
cover it, a new version of the inner library would break every library around it. The review page
shows the inner libraries' lists below the outer one's, each under its own name.

A library without `permissions:` gets a list built from its Steps, for the page. What its Steps
receive does not change, and an install writes it no grants: they are given with the buttons they have
today. It cannot ask for a cloud identity.

### 3. Installing gives, once

The review page shows the list. Installing is what allows it, with the passkey an install already
asks for. An install names, by entry:

- the version it installs and the one it replaces, as today;
- the grants the source holds now (`carry_grants`, as today) and the ones it adds (`allow`);
- the identity **name** for every entry of `cloud_identities`, such as `ecr-push`, or none. A required
  entry can be left without one too: Runs that need it are refused until someone chooses;
- the identity each entry had when the page was read (`shown_cloud_identities`);
- the entries that are new or changed since the installed version (`accept`).

All of it is checked again under the lock an install holds on the source, and a refusal names the entry
that is missing or has moved. The grants and choices are written in the same transaction.

On an upgrade the page marks what is **new**, what **changed** and what is gone. An entry changed when:

- another Step uses it, or it became required;
- a Step that uses it now builds a Dockerfile;
- the image of a Step that uses it is another one;
- a Step that uses it reads a value from outside in a `SCARAB_*` variable it did not have, or another
  value in one it had;
- a Step that asked for it only when an input is `true` always asks, or reads another input;
- a Step that read the secret as a file has it in an environment variable too.

`accept` does not depend on `permissions:`. An upgrade to a version that asks for more than the
installed one is refused without it, also when the new version drops its list. A first install of a
file with no list needs no `accept`, as today.

The page also names what else the install affects: every other installation of the same source, which
receives the same grants and choices.

### 4. The identity choice is kept per source and entry name

`library_cloud_identities` holds one row per org, library source (without its commit) and entry name.

The three grants are kept per source because a library's name says nothing about where it comes from:
an admin may install any file under any name. The same holds here. If the choice belonged to the
installation, an upgrade of `lib:build` to a file from another repository would hand that file the
`ecr-push` identity. It also means that a removed and reinstalled library keeps its choice, as it
keeps its grants, so a first install shows what the source already holds. Keeping grants per commit
was considered before and not chosen (git-bug 8c62098).

An update can never move an identity without showing it:

- A renamed entry has no choice. It shows as new, and gets nothing until someone chooses.
- An entry with no choice gets nothing, also when the org has an identity of the entry's own name.
- A file from another source starts with no choices.

Choosing or changing an identity asks for a passkey. Clearing one does not.

### 5. The name is resolved per Project and Environment

`ecr-push` is looked up as a secret is: Environment and Project, Environment, Project, org. `web` and
`api` each define `ecr-push` with a role that may push to one repository. No Pipeline mentions it.

The compiler writes the chosen name into the Step. From there it is an ordinary identity: the Run
page, the `run.create` Policies, the approval gate rule, the launch checks and the refresh all see
`ecr-push`. Two entries of one Step with the same choice are one identity.

A library does not know the name, and the identity's files are under it. So Scarab sets
`SCARAB_LIBRARY_IDENTITY_REGISTRY=ecr-push` on the Step. When it is not set, the Step has no identity
for that entry: none was chosen, it is not defined for this Project, or the Run is a fork's. Names that
start with `SCARAB_LIBRARY_IDENTITY_` are Scarab's, and a file that sets one from an input is refused.

### 6. When something is missing

Decided when the Run is created, for the Steps that will run:

| | Required | Optional |
|---|---|---|
| no identity chosen, or `ecr-push` is not defined for this Project | the Run is refused | the Step runs without it, with a notice |
| the source does not hold the registry credential | the Run is refused | the Step runs without it, with a notice |
| the source does not hold the forge credentials | the Run is refused | the Step runs without it, with a notice |
| the source does not hold the build sandbox | the Run is refused | (cannot be optional) |

Refusing a Run for a required registry credential is new. Today such a Step runs without one and the
registry refuses the push. That stays so for a library with no list, and for an optional entry: the Step
still counts as one with `registry_auth`, so it may still name a placement profile that carries the
push role (`registry_auth_only`).

The refusal says who can fix it: *"step `image/push`: library `lib:scarab-ci::image::build` needs a
cloud identity for `registry` (Pushes the image), and org `acme` has not chosen one. An org admin
chooses it on the library's page (Settings > Libraries)."*

A forge credential is missing only where a grant is needed today: on a connection that hands out one
long-lived token.

**Secrets are listed and allowed, and not looked up when the Run is created.** One that is not set
fails the launch, as today. A Pipeline that names no Environment and invokes a library that reads a
secret does not compile, as today; an optional secret would have to change that first.

An optional identity that is not given leaves the Step as if it had never asked. So an install that
pushes with a placement profile keeps doing so after it upgrades the library, and moves one Project
at a time by defining `ecr-push` there.

"Required" is about what the org set up. A fork pull request still runs, still gets no secret and no
identity, and the Run page still says so. Nothing on the list changes a fork rule.

### 7. After the Run is created

A launch and a refresh check that the choice still names the identity the Run was created with. If it
was cleared or changed, a required entry refuses the launch, and an optional one runs without it, with
the reason. A Retry and a Rerun never pick up a new choice, because the Policies decided on the old
one: start a new Run. The three grants are checked at each launch, as before.

A Rerun of an old Run uses the library version that Run was created with, also when the org has
upgraded since, and that version gets what the source holds now. Tying a launch to the installed
version would break every ordinary Rerun after an upgrade. A yank already refuses a version, so the
upgrade page offers to yank the replaced one, and says why: "Reruns of older Runs still use it, with
the permissions this source holds."

### 8. The Step that holds an identity

A library Step with an identity follows the rule for the other credentials: its image and command are
written out in full, a value from outside reaches it only through `SCARAB_*` variables, and it has no
`cache:`. It may not have `services:` either, as a Step with `registry_auth` may not. A `string` input
that reaches it needs a `validate:` rule. All of this holds whether or not the org chose an identity.

A Step with `security.sandbox` may use an entry of `cloud_identities` under the rules a secret has
there (ADR 0018, amendment of 2026-12-23): never beside `registry_auth`, and not in a build made
without BuildKit's process sandbox. The review page says of such an entry: "Used by a step that builds
a Dockerfile."

### 9. No cloud in core

Core knows an entry name and an identity name. The image library turns the identity into a registry
login itself.

## Consequences

- An org admin sees in one list what a library gets, and approves it with one passkey.
- **A choice and a grant hold for every installation of the same file**, an older version under
  another name included.
- **A choice does not keep an identity to one library.** Anyone who can edit a Pipeline in `web` can write
  `identities: [ecr-push]` on a Step of their own. The picker says so. Three things limit it: define the
  identity in the Projects that push and not in the org, define it for an Environment, and add the
  `run.create` Policy the docs give, which admits `ecr-push` only on a Step of an installed library
  from the image library's source. A setting on the identity itself is a follow-up.
- **A repository keeps its grants and choices when it changes hands.** They are kept by its address, so
  a transferred repository, or a new one under a name that was given up, has them. The three grants have
  this today. The fetch does not learn the forge's repository id, so closing it needs one more request
  per fetch: a ticket of its own. A change of the file still needs an upgrade, which an admin reviews.
- A Project's secret or identity of the same name wins over the org's, as it does everywhere else.
- A script that upgrades a library to a version that asks for more is refused until it sends `accept`.
- **During a rolling upgrade, install a library with a list only once every server runs 0.26.0.** A
  server before that refuses to compile a Pipeline that invokes one: by version, with `requires:`, which
  the check demands. A Run compiled with one carries IR version 10. If an older server launches a Step
  of it, that Step **fails at once**, with a message about the version, and is not retried by itself.
  An older server does not check the version when it renews the identity of a running Step, so take a
  choice back only once every server runs 0.26.0, or cancel the Runs that hold it. From 0.26.0 a server
  renews nothing for a Run whose IR version it does not know.
- Rolling back: put the libraries with a list back to an earlier version first, then run the
  migration's revert script. It drops the identity choices. Grants written by an install stay.
- Postgres: no query is added for a Run that invokes no library with a list. The plan has the counts.

## Alternatives considered

- **Bind on the invoke, or through `with:`.** Rejected by the owner: every Pipeline repeats it.
- **Keep the choice on the installation.** An upgrade to another repository's file would keep it.
- **Take the identity's name from the library's entry name.** No choice to store. A library author
  would then pick which of the org's identities to receive.
- **An outer library's list covers the inner ones.** See section 2.
- **Give the grants per version.** Considered before (8c62098). An upgrade shows what it carries.
- **`when: ${{ inputs.push }}` on the push Step**, in place of `if` on its entry. The image library has
  none on purpose: a caller's `needs: [image]` reaches the push Step, so a skipped push would skip every
  Step behind the build with `push: false`.
- **A digest of the review page, sent back by the install.** The list depends on the file and the
  comparison on the replaced version, and an install names both already. Only grants and choices can
  move, and naming them gives a refusal that says which.
