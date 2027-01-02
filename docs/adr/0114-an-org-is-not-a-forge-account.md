# 0114. An Org is not a forge account

- **Status:** Proposed
- **Date:** 2027-01-02
- **Deciders:** thulasi.ram (architect)
- **Builds on:** 0046 (forge connections), 0049 (roles), 0060 (Org settings), 0089 (one GitHub App per connection),
  0111 (how access ends), 0112 (the starter does not approve), 0113 (early deletion)
- **Changes:** the rule that an Org's name is the forge owner of its repositories (CONTEXT.md, *Org*; git-bug 19b0a45)
- **Confirmed by the owner:**
  - a Run belongs to one Org. Several Orgs can enable one repository, each with its own Project, from the first release on;
  - Scarab is beta: the upgrade stops the old server first, and the notes say so. Nothing is built for an older server beside a new one;
  - the first use of an account needs an install-wide owner, even when the account owns the Org's GitHub App, and an owner can take the
    approval back, which stops work at once (section 2);
  - a move carries no secrets and no roles. Runs made before it stay in the old Org, and the Project starts afresh in the new one (section 7)
- **Assumed, not yet confirmed by the owner:**
  - `from_run` does not reach across Orgs (section 6);
  - a repository that comes back to an Org gets its old Project and id, and the admin picks which old settings come back (section 9)
- **Built:** nothing. The code facts below were read at 3c28fd2a1.

## Context

Acme has one GitHub organization, `acme`, and one Scarab install. Its tech team and its business team both want to write pipelines.
They want different people, secrets and admins, so they want two Orgs, `acme-tech` and `acme-biz`.

Scarab cannot do that. An Org's name must be the GitHub owner of its repositories, so every repository of `acme` is in the Org `acme`. A
role on one repository separates who reads what, but an Org admin administers all of it. The other way out is a second GitHub
organization, which changes how the company uses GitHub to suit Scarab.

The rule gives one thing we must keep: proof that an Org may use a repository. Without it, an admin of `acme-biz` could enable
`acme/payments` and read its code and logs. It also holds up code that was written on top of it:

- Binding refuses a repository whose owner is not the connection's Org (`repos.rs`, `forge/connections.rs`), and so does the router.
- Launch uses `repo.owner` as the Org. It picks the secrets, Environments, Policies, library permissions, concurrency group, Cache and Run
  number by it. About 130 lines of the server's `launch`, `exec`, `api` and `base` modules mention `repo.owner`; each is either the Org or
  the forge's owner, and the type does not say which.

### Example

| GitHub repository | `acme-tech` | `acme-biz` |
|---|---|---|
| `acme/repo1`, `repo2`, `repo3` | enabled | |
| `acme/repo4` | enabled | wants it too |
| `acme/repo5`, `repo6` | | enabled |

Each Org has its own GitHub App, installed on `acme` with the repositories it needs.

## Decision

### 1. Three names for three things

| Thing | Example | Who decides it |
|---|---|---|
| **Org** | `acme-biz` | Scarab: a name chosen when the Org is made |
| **Forge account** | `acme`, by its immutable id | the forge |
| **Project** | `acme-biz/repo5`, bound to the repository `acme/repo5` | an Org admin enables it |

- An Org uses one forge account. An account may serve several Orgs.
- One GitHub installation serves one Org. GitHub installs an App once on an account, so a second Org on `acme` needs a second App (ADR 0089).
  The server's own App can serve one of them.
- A Project's name is still the repository's name. One account for each Org keeps that unique.
- **A Run belongs to one Org.** Nothing a Run reads or writes is chosen by the repository's owner.

An Org named like its account goes on as it is. Installing the server's App on a new account still makes the Org of that name.

### 2. An install-wide owner approves the first use of an account

An Org may use an account without asking when they have the same name and today's checks pass. Any other pair needs an install-wide
owner, in a browser, with a passkey. The approval is stored as (Org, forge host, account id), never as a login, and is a security event in
the Org and in every Org that already uses the account. Later connections of that Org to that account need no new approval.

Today a registered App is accepted when the account that owns the App is the one it is installed on. That stays as a check and is no longer
enough by itself for an Org of another name.

What an approval opens is what the installation covers. An App installed on *All repositories* lets the Org's admins enable any repository
of `acme` that is free, and read its code and logs. The approval page shows which it is, and asks for *Only select repositories*.

In a Helm-managed connection (`scarab.connections`), a new field names the account. The operator writes it, which is the approval, and taking
it out takes the approval back.

**An owner can take an approval back**, also while repositories are enabled, because it is what they reach for in an emergency. New Runs,
new Steps and new forge tokens stop at once, so the approval is read at each launch and each token and not only when a repository is enabled. The
owner is offered to cancel the Runs that are going. Nothing is deleted, and a new approval brings it all back. An approval does not expire. The
access review shows its age.

Two later changes are events in every Org on the account: an installation that grows from selected repositories to all of them, and a new
Org that the server's App makes by name on an account others already use.

### 3. Launch is given the Project once, as a type

A delivery, a schedule, a dispatch or a follow-up finds its Project once, at the start. After that, launch carries a `ProjectRef { org,
project }` beside the event's `RepoRef`. `RepoRef` is for the forge: reading files, cloning, posting a status. No code in `launch`
can make an Org from a `RepoRef`.

| Starts from | Finds its Project by |
|---|---|
| A GitHub delivery | the App (or the server's installation) it came from, and the repository |
| A Forgejo delivery | the connection in the URL, and the repository |
| A schedule or a dispatch | the Project it is stored under, or is asked for |
| A follow-up (`on: upstream:`), a Rerun, a Retry | `runs.tenant_org` and `tenant_project` of the Run it follows |

The forge adapter is found by Project too, so a Step's token is always minted by its own Org's App. Inside GitHub, that token reaches only
what that installation covers.

A search for `.owner` is no proof that none is left. The test fixtures will bind every repository to an Org with another name than its
owner, so the existing suite fails wherever the two are mixed up.

### 4. Several Orgs can enable one repository

Each Org has its own Project of the repository, with its own Runs, secrets, roles, schedules and numbers. In the example, a push to `repo4`
reaches Scarab twice, once from each App, and each delivery starts the Runs of its own Org. The store keys a Project by (Org, project), and
the rule of one row for each repository goes.

Somebody who only needs to read or start the Runs of `acme-tech/repo4` needs no second Project. A role on that one is enough.

### 5. What a shared repository runs

**Each Project has a pipeline directory.** The default is `.scarab/`. Any other is one directory under it, such as `.scarab/biz/`, so the
rules that protect `.scarab/` cover it. `lib` is refused, because `.scarab/lib/` holds reusable files. Discovery does not descend, so a
Project on `.scarab/` does not read `.scarab/biz/`.

When a second Org enables the repository, the form asks for the directory and suggests `.scarab/<org>/`. Choosing one that another
Org reads is allowed, with a warning, because one push then does everything twice:

| Pipeline in a shared directory | In `acme-tech` | In `acme-biz` |
|---|---|---|
| `ci` | runs | runs again |
| `publish`, with no Environment | publishes | publishes again |
| `deploy` to `prod` | deploys | refused when `acme-biz` has no `prod`, and the commit gets a failed status |

**Status names.** GitHub keeps one status for each name on a commit, whichever App posted it. One Project of a repository has the short name,
`scarab/<pipeline>`: the first one enabled, or one enabled while no other is active. Any other posts `scarab@<org>/<pipeline>`. Every
name today is `scarab` or starts with `scarab/`, so no pipeline name can produce the second form. When the
Project with the short name is disabled, one that is already active keeps its long name, because branch protection may wait for either.
An install-wide owner can move the short name.

**Who cannot share.** A GitHub connection that uses a token, and a Forgejo repository still on the old shared webhook. Their deliveries do not
say which connection they are for.

### 6. What stays apart, and what does not

| | Between two Orgs of one repository |
|---|---|
| Secrets, Environments, Policies, roles, groups, libraries | apart |
| Concurrency groups, superseded Runs, Cache, Run numbers, in-flight limits | apart: keyed by Project. A deploy in one Org does not wait for one in the other, and a shared repository gets the in-flight limit twice |
| Follow-ups, `from_run`, Uploads | inside one Org. A file must not leave the Org whose roles guard it |
| The starter and the approver (ADR 0112) | judged for each Run. One push makes two Runs with one Actor, and each Org's Environment has its own rule |
| Fork Run approval | asked in each Org |
| Cloud identity tokens | `sub` is the identity, and `scarab.org` is the Org. `scarab.repository_id` is the same in both, so a trust rule that checks only that accepts both. Every trust example checks `scarab.org`, and the identity's page warns when its repository is in two Orgs |
| Sign-in, sessions, passkeys, install-wide owners, roles on all Orgs, ending a person's access | shared, as between any two Orgs |
| **Masking of secrets in logs** | **apart, which is a gap**: a Run's log is masked with what that Run was given. A secret of the other Org that it prints is not masked, and the leaked-value match looks in one Org |
| **Who can push** | **shared** |

The last row is a limit no Scarab setting removes. Whoever can push to `repo4` can change both directories, and their code then runs with
what each Org gives that repository. The Org with the weaker rules decides what a pusher can reach there. Environments with approvers and
branch rules protect secrets. GitHub's CODEOWNERS on `.scarab/biz/` helps when branch protection requires it.

The forge shows some of it to both teams: a commit's statuses carry pipeline names and descriptions of both Orgs. The links behind them
answer 403 to people without a role.

### 7. Splitting an Org that exists

**Keep `acme` and add `acme-biz`.** This needs no move for most installs. `acme` stays the tech team's Org with its Runs, secrets and
trust rules. Only the repositories that change teams move. This is what the docs will say to do.

`acme` then means a team and no longer the company, so the guide says what to do that day: review who is admin of `acme`, because everyone
who was goes on reading the business team's old Runs.

**A move is Disable in one Org and Enable in the other.** An admin of `acme` disables `repo5`, which archives the Project (section 9). An
admin of `acme-biz` enables it, which makes a new one. Each step is in its own Org's log, and no command with access to the database is needed.
Disabling first gives the new Project `.scarab/` and the short status name. Enabling first leaves no gap, and then a push runs in both
Orgs, or the new Project needs a directory of its own.

| | What happens |
|---|---|
| Runs, logs, artifacts, security log | stay in `acme`, readable. They cannot be rerun |
| Roles on the Project that an admin of `acme` gave | stay, and now only give reading |
| Roles the forge gave | end when the Project is archived, one event each: Scarab may have no way to check them later. The dialog says how many people that is |
| API tokens and service account roles for the Project | revoked |
| Secrets, overlays, grants, cloud identities | stay in the archived Project, off. The new Project starts with none: a secret carried over would be usable by every pusher under the new Org's rules, which its admins never looked at |
| Cache | not carried. The first Runs are slower |
| Run number | the new Project starts at #1 |

The Enable form lists the names of what the old Project had, to a person who administers both Orgs, so they know what to set. Carrying
secrets or roles over is left for later.

**Runs that are not finished.** Disable asks whether to cancel them or let them end. They go on with the old Org's App. A Run that has
ended can still owe the forge something: a token to revoke, or a status to post. So an archived Project remembers its connection, and uses it
for the Runs it has and for nothing new. When the connection is gone too, the tokens run out by themselves and the status stays as it was.

**Cloud trust rules** change in three steps: accept both Orgs, move, then drop the old one. Changing the rule first would fail the last Runs.

**An Org that loses its last connection.** Nothing checks its forge-given roles again: the member listing goes through connections. They end
when the connection is removed, one event each.

### 8. An owner sees who uses an account

An Org that has its account's name needed no approval, and is shown as *by name*. Evidence is kept for each Org, so "who can run code from `acme/repo4`" has an answer in each. Install-wide owners get a page: forge account, the
Orgs approved for it, and the repositories each has enabled. The access review without `org` names the account beside each repository.

### 9. A Project has an id, and can be archived

A Project has no record of its own today. It is the name (Org, repository name), and disabling it deletes the binding, with the forge's id of
the repository. Enabling a repository of that name later brings back the old secrets, roles, Runs and Run numbers, even when it is a
different repository on the forge.

We add a `projects` table: an id Scarab makes, the Org, the name, the forge host and the forge's id of the repository, and a state,
`active` or `archived`. Disable archives the Project and deletes nothing. The other tables keep their key
(Org, name), so this is one new table and not a migration of all of them.

An archived Project can be read by people who hold a role on it. It takes no delivery, schedule, dispatch or Rerun. Retention goes on as for any
other. Hiding archived Projects from lists, and deleting one, are left for later.

| What comes to the Org | Result |
|---|---|
| `acme/repo5` moves from `acme` to `acme-biz` | a new Project with a new id, and Run #1. The old one is archived in `acme` |
| **The same repository comes back to `acme`** (the forge's id is the same) | the old Project, with **the same id**. Its Runs are there and numbers go on: #412, then #413 |
| It had another name on the forge when it came back | the same Project and id. Giving it the new name touches every table keyed by name, so it is refused at first, and the answer says why |
| **Another repository with the same name** (another forge id) | not the same Project. Refused while the archived one holds the name, unless an admin takes the old Project over, as the Repair for a recreated repository does today |
| The old Project has no recorded forge id | nothing proves it is the same. The admin confirms |

**There and back.** `repo5` is live in `acme-biz`, and the tech team wants it again:

| Step | `acme/repo5` | `acme-biz/repo5` |
|---|---|---|
| Before the first move | active, Runs #1 to #412 | |
| Moved to `acme-biz` | archived | active, a new id, Runs #1 to #30 |
| `acme` enables it again | active, the same id as before, next Run #413 | goes on, Run #31 and later |
| `acme-biz` disables it | goes on | archived, its Runs stay |
| `acme-biz` enables it again later | goes on | active, its own old id, and its numbers go on |

- `acme` needs no permission from `acme-biz`, and does not take the repository from it: both have it until one disables it. The form says that
  another Org has it, and asks for a directory when that Org reads the one `acme` had.
- The Enable form lists the secrets, roles, overlays, grants and cloud identities the old Project had, with the date each was last changed and
  nothing ticked. What the admin ticks is on again when the Project becomes active, so no Run starts in between without it. The rest stays off.
- Schedules are read from the repository as it is now. A slot that passed while the Project was archived is not made up for.
- The Project's page says that it was archived from one date to another.
- A page or form names the other Org only to somebody who may read it. Anybody else reads "another Org".
- Each Org keeps one Project for a repository, however often it moves.

## Boundary cases

"Today" is what the code does if only the bind check were removed.

### Access and identity

| Case | Today | Decision |
|---|---|---|
| **A member check asks about the Org's name.** With no recorded login, Scarab asks the forge about the Org's name. A token connection has no account id to compare. If another GitHub organization is called `acme-tech`, its "not a member" counts, and `LeftOrg` takes forge-given roles, tokens, approver and group places | access is lost and nothing gives it back | Ask only about a recorded account id. Without one, an Org of another name has no member check and takes nothing away. This test is written first. An App connection with an account id is safe now: it asks under the installation's login |
| A Forgejo connection is assigned to an Org | the account is read again by the Org's name | the account is part of the approval and is never looked up by the Org's name |
| One person leaves `acme` | | found once for each Org, each with its own event. That is right |
| Two connections on one account | count twice against the limit of 5 that turns off the check at sign-in | count accounts |
| Every member of `acme` is listed on both Members pages, with no role | | Accepted. Being listed gives nothing. The page says that the account is shared |
| **Re-sync collaborators** in both Orgs | | gives the same people the same role in both. It is a button, and its dialog says so |
| An account is renamed on GitHub | | no Org changes its name. The new login is stored with the account id. The owner in the bindings is repaired as today |
| A repository is transferred to another account | | its account id no longer matches, so it becomes unreachable. It does not follow to an Org that uses the new account |
| A stranger registers a GitHub account called `acme-biz` and installs the server's App | left unassigned: the Org exists with another account | the same |

### Bindings and deliveries

| Case | Today | Decision |
|---|---|---|
| **Re-sync in `acme` reaches `acme/repo5`, enabled in `acme-biz`** | it is moved to `acme`: a connection whose Org is not the owner counts as a mistake to repair | "serves the repository" means the account matches. A repository leaves an Org only by Disable |
| `acme-biz` enables `repo1`, a tech repository | | it can, if its installation covers it, and the tech team's Project is not touched. Every Org that has the repository gets an event. An install-wide owner sees it on the page of section 8 and can disable it |
| One App is uninstalled, the other stays | | only that Org's Project is unreachable. The other goes on |
| One of two deliveries is late or lost | the head check is keyed by owner and name | keyed by Project, so one Org's delivery never makes the other's look old |
| A redelivery | recorded for each registered App | the same |
| `/deploy` as a comment | | each Org answers with the pipelines of its own directory |
| The server's App is installed on `acme`, and an Org wants to give its installation to another | | allowed only when no Project is bound through it |
| The Org's App is suspended between a launch and a clone | | the Step fails as it does today. The other Org's App is never tried |

### Runs and files

| Case | Decision |
|---|---|
| A Rerun of an old Run after its Project moved | refused, and the answer names the new Org only to somebody who may read it |
| The pipeline directory changes | schedules are read again. A Run that exists keeps the path it was created with |
| Two Projects with the same file and different Policies | each is judged by its own Org. One may be refused while the other runs |
| A cron schedule in a shared directory | fires in each Org |
| Deleting one Run's files (ADR 0113) when a Run of the other Org uses them | the files stay. The preview counts that Run and does not name it |
| Two Orgs store the same bytes | no change: the Depot already marks files by `runs.tenant_org` |
| `${{ event.repo.owner }}` in a pipeline | stays the forge's owner, `acme`. An image name such as `ghcr.io/acme/app` keeps working |
| A private library in `acme/shared` | each Org installs it through its own connection, and only when its installation covers it |
| A branch protection rule that accepts a status from one GitHub App | must be changed when a repository moves to an Org with another App. The Enable form says so |
| A secret is rotated in `acme-biz` and the old value is still in the archived Project | the old one is off, and an admin of `acme` can delete it. The list of an Org's secrets shows archived Projects |
| A Run of a Project with no binding | reading it, its logs, its retention and the early deletion of its files must work. Nothing in the read routes asks for the binding today; section 7 rests on it, so it gets a test |
| A push lands between Disable and Enable | starts nothing in either Org |
| The Project with the short status name is disabled, and branch protection requires that name | merges wait until an owner moves the name or the rule changes. The Disable dialog says so |

### Upgrade and rollback

The upgrade stops every old server, then starts the new one. The notes give the steps in order, so a person or an agent can follow them.

| Case | Decision |
|---|---|
| **An old server is left running** | it takes the owner as the Org, and with two rows for one repository it could start a Run in the wrong Org. The migration gives the table of bindings a new name, so each of its lookups fails and it starts nothing |
| Rollback | the revert script refuses while an Org uses an account of another name, or a repository is enabled in two Orgs. Disable those first |
| An install where every Org has its account's name | the migration runs at the first start, and nothing else changes |

## Order of work

1. The member check of the first boundary case, with its test. It is a small change and stands alone.
2. `ProjectRef` through launch, and the fixtures with two names. No behaviour changes.
3. Accounts, approvals, the `projects` table, the new bind rule, pipeline directories, status names and the owner's page.

Steps 2 and 3 ship in one release.

Code starts after PRs 451 and 452 are in `main`: they change `webhooks.rs` and `launch/given/files.rs`.

## Consequences

- Teams of one company get their own admins without a second GitHub organization.
- An Org keeps its name when the account is renamed.
- A second Org on an account needs a GitHub App of its own, which somebody has to register and look after.
- Nothing tells an Org admin that another Org has approved access to the same account except the event in the log. Install-wide owners see it.
- A mistake in step 2 gives a Run another Org's secrets. That is why it is a type, and why it is reviewed on its own before step 3.
- CONTEXT.md (*Org*, *Project*), the install guide and the page on GitHub Apps change when this is built.
- The upgrade has downtime: deliveries that arrive while no server runs have to be redelivered from the forge.

## Alternatives considered

- **A command that moves a Project with its secrets and roles.** Less to set up again. It gives the new Org's pushers secrets, and people roles,
  that no admin of that Org chose. It also needs access to the database and the encryption key.
- **One Org, with a role on each repository.** Works today. An Org admin still administers everything, so the business team has no admin of its
  own. It stays the right answer for people who only need to read or start Runs.
- **A second GitHub organization.** Works today, with no code. The company changes its GitHub for Scarab.
- **Teams inside an Org**, which hold roles on sets of repositories. Smaller, and it would save clicks. Secrets, Environments, Policies and
  plugins would still belong to one set of admins. ADR 0098 also decided that groups give no roles.
- **An Org with a random id, and a name that can change.** It makes renaming safe. Roles, secrets, URLs, cloud tokens and Depot marks all hold the
  name today, so it is a migration of everything for a rename nobody has asked for. This ADR does not stand in its way.
- **A repository is enabled in one Org at a time, for good or for the first release.** Simpler, and an old server could run beside a new one.
  Two teams on one repository would share secrets and approvals until the next release, to protect installs that a beta does not have to protect.
- **Every Org runs every pipeline of a shared repository.** No setting. Every push publishes and deploys twice.
- **`org:` in the pipeline file.** The file says where it belongs. It puts Scarab's Org names in the repository, and whoever can push picks the Org.
- **One Project shown in two Orgs.** One set of Runs. Two sets of admins would then own one set of secrets, and there is no answer to whose
  Policy counts.
- **Moving old Runs in a split.** One place to look. It rewrites evidence, breaks links in old statuses, and needs every table that names an Org.
