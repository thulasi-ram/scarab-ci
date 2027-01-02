# 0111. Who may read and manage, and how access ends

- **Status:** Proposed
- **Date:** 2027-01-01
- **Deciders:** thulasi.ram (architect)
- **Builds on:** 0049 (sign-in and roles), 0069 and 0080 (Principals and linked accounts), 0073 (passkeys), 0086 (connected apps),
  0098 (member groups), 0101 (settings from Helm), 0103 (maintainers), 0110 (service accounts)
- **Changes in 0049:** signing in gives no role, unless the install says so
- **Confirmed by the owner:** reading needs a role on every install after the upgrade, existing ones included (section 1), and Admin and
  Reader on all orgs (section 2)
- **Assumed, not yet confirmed by the owner** (each is easy to reverse, and the reversal is named):
  - a removed person is refused at sign-in until an Owner restores them (section 3; reverse by deleting one check);
  - a person who administers an org only through the role on all orgs cannot name themselves there (section 2; reverse by deleting one
    check in four places);
  - a refused visit still puts the person on the org's "Signed in, no role" list (section 1; reverse by deleting one call)
- **Built:** sections 1 to 7.

## Context

Everyone who signs in can read every org. The first version of sign-in gave each person the global role Reader, because per-org roles did
not exist yet (ADR 0049, commit 396e11583). Per-org roles came later and the global Reader stayed. An auditor asks who can read
`acme/payments`, and the answer is "anyone our GitHub organization or identity provider lets sign in".

Other questions an access review asks have no good answer today:

- A platform engineer who manages six orgs needs six grants, and a seventh when an org is added. The only wider role is Owner, which can also
  change Owners and reset passkeys.
- To remove a person, an Owner ends their sessions, then each org's admin removes roles, tokens and list entries one org at a time.
- Scarab asks GitHub who left an org every 6 hours only on a host with more than 5 connections. On a smaller install it learns of it when the
  person signs in again, and a person who left does not (879aed457 kept the sign-in check for small hosts, git-bug 14e1dd0).
- The list of who has access has to be put together by hand from several pages.
- An API token may live 365 days (ab36f99bc) and a session 24 hours (396e11583). An operator cannot shorten either.

One install is one company with many orgs. Orgs are not hostile to each other, so this ADR does not isolate them further.

### Example

Erin joins Acme as a designer and signs in to Scarab to look around. Today she can read the logs of `acme/payments` and of the other five
orgs. After this ADR she sees a page that says she has no role yet, with her handle to send to an admin. Dana of the
platform team holds Admin on all orgs and gives her Reader on `acme/website`. A year later Erin leaves. An Owner presses "Remove access"
once: her session and her tokens stop at that moment, and the quarterly export no longer has a row with her name.

## Decision

### 1. Signing in gives Reader only where the install says so

An install has one setting, **sign-in reads**:

| Value | A person who signs in and holds no role |
|---|---|
| `roles` (the default) | reads nothing until somebody gives them a role |
| `everyone` | reads every org, as before this ADR |

Owners are not affected. API tokens never carried the global Reader, so they are not affected either.

The setting is `scarab.oauth.signInReads` in the chart and `SCARAB_SIGN_IN_READS` in the server. Any other word fails the render, the
pre-upgrade check and the start. Without the setting the value is `roles`, so a line lost from a values file never opens an install. Nothing
is stored, and the server logs the value at start.

**The default is the same for an existing install.** After the upgrade a person without a role reads nothing there either, until somebody
gives them one or the operator sets `everyone`. Scarab is beta, and one rule for every install is easier to explain and to audit than a
rule that depends on when an install began. The release notes say who loses access, how to find them and the line that keeps the old
behaviour. Owners on the owners list are let in as before, so there is always somebody who can give the first roles.

**Where it applies.** One function gives a browser or CLI session its global roles: `session_principal` (`auth/roles.rs`). A session stored
as an Owner's keeps Owner while the person is on the owners list, as today. The stored Reader counts in `everyone` and is dropped in
`roles`. A session never gains a role: no new query is made for a reader, and a person added to the owners list signs in again. A new
sign-in stores no role in `roles`, so an older server reading that session does not widen it. Going back to `everyone` therefore reaches
a person who signed in meanwhile at their next sign-in, within the 24 hours a session lasts. Every read already falls back to the person's roles per org.
Nothing else needs a rule of its own.

**What a person with no role sees.** The dashboard says "You have no role yet", whom to ask for one, and the person's handle with a copy
button. A link to a Run, repository or org answers 403 and
shows the same text. A Run that does not exist answers the same 403 to them, so the answer does not say which Run ids exist. They can still
open their account page, link an account, register a passkey and sign out. A Run that belongs to no repository is visible to Owners only.

**Admins still learn who asked.** An org's "Signed in, no role" list comes from visits (252c7cf13). A refused visit by a signed-in browser
session to an org Scarab knows is recorded the same way, and the answer does not change. Without that, the list would be empty for the people who need a role. At most one write for each person and org in 15 minutes on each replica, as today.

**Who loses access at the upgrade.** Each org's "Signed in, no role" list names the people who opened the org in the last 90 days and hold no
role in it. People who use only the CLI make no visits; they are in the sign-in records. The access review says who reads now: under
`everyone` it has a row `reads_without_role` for each person who has signed in, however long ago, and holds no role on all orgs or in the
org asked about. Under `roles` nobody reads that way, so it has no such row. "Re-sync collaborators" on a repository gives roles from the
forge in bulk.

### 2. Admin and Reader on all orgs

An Owner can give a person the role Admin or Reader **on all orgs**. It is the same role with a wider scope, and it covers orgs created
later.

**Storage.** A new table, `all_orgs_roles`: the Principal (primary key), `viewer` or `admin`, who gave it and when. It is not a `*` row in
`rbac_bindings`: an older server would list `*` as an org. An older server ignores the new table, which gives less access. Its revert script
keeps the table, so grants come back with the next upgrade.

**Reading it.** The role a person holds in an org becomes the highest of the org's row, the repository's row and the all-orgs row, read in
the one query that reads the first two today. The highest role a person holds anywhere, which decides whether the guard asks for a passkey,
includes it too. It counts only for an org in the `orgs` table. A mistyped org and the names Scarab keeps for itself
(`_forge` and the like) therefore get nothing from it. The code keeps two questions apart: "what may this person do in this org" includes
the all-orgs role, and "what was this person given in this org" does not. Maintainers (ADR 0103) use the second.

**`may_globally` does not change.** It stays true for Owners, and for Reader under `everyone`. An all-orgs role is not a global role. That
is what keeps install-wide actions with Owners without a new check at each of them:

| Call site | Action | Today | After, in `roles` |
|---|---|---|---|
| auth/mod.rs:290 | every read or change in an org | global role, else the role in the org | same; the role in the org includes all-orgs |
| api/forge/repos.rs:92 | dashboard list of repositories | every signed-in person sees all | repositories the person may read, one query |
| api/forge/repos.rs:487, :491 | an org's repositories; the admin part | every signed-in person; Owner or org Admin | role in the org; all-orgs Admin gets the admin part |
| api/runs/read/mod.rs:956 | Runs list | every signed-in person | role in the org; a Run with no repository: Owner |
| api/auth/me.rs:89 | `global_admin` in `/v1/me` | Owner | Owner |
| api/auth/me.rs:189 | orgs the person administers | one query for each org | one query; all-orgs Admin gets every org |
| api/policies/dry_run.rs:833 | try a Policy | Owner or org Admin | adds all-orgs Admin |
| api/secrets/secret_match.rs:458, :665 | leak check and its limits | Owner or role in the org | adds all-orgs Admin |
| api/runs/fork_run_approval.rs:105 | Fork Run approval setting | Owner or org Admin | adds all-orgs Admin |
| api/step_up/events.rs:341 | an org's security log | Owner or org Admin | adds all-orgs Admin |
| api/step_up/events.rs:528 | an org's security summary | Owner sees the owners entries | same; all-orgs Admin does not see them, and is counted among the org's admins |
| api/step_up/events.rs:466 | install-wide security log | Owner | Owner |
| api/auth/end_sessions.rs:57 | end a person's sessions | Owner | Owner |
| api/auth/sign_ins.rs:102 | sign-in records | Owner | Owner |
| api/auth/tokens.rs:362 | wording of a refusal | Owner | Owner |
| api/forge/connections.rs:312 | connections | org Admin for the org's own; Owner for one with no org, and for the first connection of a new org | all-orgs Admin as org Admin; the Owner cases stay |
| api/forge/connections.rs:1395 | give a connection to another org | Owner | Owner |
| api/forge/github_apps.rs:705 | register a GitHub App for an org Scarab does not know | Owner | Owner |

Two checks outside that list read global roles and follow the same rule: `event_org` and `reaches_min_role` in api/step_up/guard.rs:497 and
:655. Passkey reset (api/step_up/admin.rs:65) asks for Owner and stays with Owners. The passkeys of a person who holds an all-orgs role can be
reset only by an install Owner, because an Owner of one org could otherwise take over an account that reaches all of them.

**Who may hold it.** A person who has signed in. Somebody nobody has signed in as is refused, because whoever first signs in with that
handle would get the role. A service account keeps roles in its own org (ADR 0110). There is no token for all orgs: a person with an
all-orgs role mints a token for one org or one repository, and the token stops working there when the role is taken away.

**Giving and taking it.** Only an install Owner, from a browser session. Giving asks for a passkey every time. Taking away does not, so it
is quick. Both are install-wide security events. Each org's Members page shows holders in a read-only row, "on all orgs". A revoked role in
one org does not cancel an all-orgs role. An install without login has no people to give it to. It is not a Helm setting: the chart owns
settings of an org, and a grant in Git would need no passkey.

When an account is linked into another, the grant follows the roles: the person keeps the higher one. Leaving an org on the forge does not
take it away, as it does not take away a role given by hand.

**What stops a person from raising themselves.** The role in an org is never above Admin, and `change_role` already refuses an Admin who
gives Owner or changes an Owner (`GrantsHigherRole`, `HoldsHigherRole`). A person who administers an org *only* through the all-orgs role
also cannot add themselves to the following, and the server answers 403 with the reason:

- a role of their own in an org or repository, which would outlive the all-orgs grant;
- an Environment's approvers, in the org's list or a repository's, and an approver of the chart that waits to be confirmed;
- a member group, by name.

Maintainers need no rule: a maintainer must hold a role given in the org itself. Mapping a forge team that the person belongs to is not
refused, since finding that out takes a call to the forge, and the same person may empty the approver list anyway.

Somebody else can add them. They then count as an approver, since an approver needs Writer or higher and Admin is higher.

**What it does not stop.** An all-orgs Admin can do in each org what its Admins can, each with the same passkey and the same event in the
org's log:

- empty an approver list, add a colleague to it, or change a Policy;
- give a colleague Admin in an org, which stays when the all-orgs grant ends;
- add, rotate and delete **each org's own connections**, as an org Admin does. On most installs that is every connection there is. Connections
  with no org, the first connection of a new org, and moving a connection to another org stay with Owners;
- approve a deploy to an Environment that names no approver, and any gate that is not an Environment approval gate: any Writer may. Where the
  Environment names approvers, the role makes nobody one of them;
- get a role of their own in an org by a way that names them nowhere. Three are open: **Re-sync collaborators** on a repository where the forge
  lists them, which gives the role they have there; a second account of theirs that is made Admin and later linked into the first, whose roles
  the first then holds; and an API token they make for a service account. Each leaves an event in the org's log, and the access review shows
  the role or the token.

An org that needs more keeps its Environments and Policies in Helm, where nobody can change them in Scarab (ADR 0101). Policies refuse and
never grant (ADR 0075), so no Policy can raise a role.

### 3. Remove a person everywhere

An Owner opens a person and presses **Remove access**. It asks for a passkey every time and works only in a browser.

First Scarab shows what will go: roles by org, tokens, connected apps, lists they are on, orgs that will have no Owner, and lists that would
become empty. Then, in one transaction:

1. mark the Principal as removed (`principals.removed_at`, `removed_by`);
2. end their sessions, with the usual sign-out records;
3. revoke their API tokens, tokens made for agents, and connected apps with the access tokens of those apps;
4. delete their all-orgs role, their roles in every org and repository, and their passkeys. A role that an admin had revoked stays
   recorded as revoked, so an import after a restore does not give it back. It does give the roles the forge still has for the person;
5. write one install-wide security event with the counts.

After that, for each org, the steps that run today when a person leaves an org on the forge (`LeftOrg`, a24559e54) take them off approver
lists, member groups and maintainer lists. They keep their rules: the last approver of an Environment stays on the list, because an empty
list would mean that no approval is needed, and the security log says so. Each org's log has the same `left_org.*` events, with "removed by an
Owner" as the reason. If a step fails, the answer says that it is not finished and names the org, and pressing again does the rest. The list of removed people shows where a
person is still named, read when the page opens. The person has no access from the first transaction on, whatever happens later.

**Races.** The lookups of a session and of a token read `removed_at` in the query they already make and refuse. A sign-in that commits at
the same moment gives a session that does not work.

**Signing in again.** Linked accounts stay, so Scarab knows the person: the sign-in is refused with "Your access to this Scarab was removed.
Ask an Owner.", and recorded as a refused sign-in. Without that, on an `everyone` install they would read again at once, and on either kind a
forge import would return their roles. An import skips them. Giving them a role, naming them as approver, group member or maintainer, and
linking one of their accounts to another person are refused with 409. Only a name that is added is refused: a save of an Environment that
already lists the person goes through, and so does a start whose Helm values still name them. Such an entry never counts, and the server
logs a warning. A different account they never linked is a new person to Scarab, so
the identity provider has to block it. The page says so.

**Restoring.** An Owner can restore a person, with a passkey. They come back with no role and no token. Roles that an older server wrote
meanwhile are deleted in the same transaction.

**People on the owners list.** `scarab.oauth.owners` is configuration, so Scarab cannot remove them from it. The action answers 409 and
names the setting. The list also wins later: when an operator puts a removed person on it, their next sign-in clears the mark, with an
install-wide security event. Otherwise an install could be left with no Owner who can sign in. Nobody can remove themselves. The only Owner of an org can be removed: install Owners still administer that org.

**Approvals already given.** An approval on a gate that still waits stops counting, and the gate says why. This needs its own check before
the one for Owners listed by email, which passes anyone when such an entry exists. A gate that released stays released and its history
stays. Runs that the person started go on.

**What stays.** Service accounts stay, as decided; one whose contact was removed shows the existing warning. A log that is open in the
person's browser and an open debug shell end within about 30 seconds: while one is open, the server that holds it asks every 30 seconds
whether the session or token it was opened with still allows it. That covers every replica, and a sign-out or a lost role as well. It costs
one or two lookups by key for each open log or shell.

### 4. Every GitHub App host is asked who left

Scarab asks GitHub for the members of each org every 6 hours. Today it does so only on a host with more than 5 connections. It will do so on
every GitHub host that has a connection through a GitHub App, with no threshold and no setting. The check at sign-in on hosts with few
connections stays, so a new member is known at once. The existing guards stay: an empty answer changes nothing, and a rate limit ends the pass.

GitHub pages its list by position, so a person can fall between two pages when others leave while it is read. Before anything is taken
from a person the list leaves out, GitHub is asked for the login of their account id, which a rename changes, and whether that login is a
member. They lose it only when the answer is that they are no member; an error
keeps them until the next pass. A pass asks at most 200 times, and the next one goes on.

The first pass after the upgrade takes roles, tokens and approver entries from people who left long ago, and nothing restores them. That is
what the listing is for. The release notes say so.

Forgejo, and GitHub connections with a token, are still checked at sign-in only. The App needs the permission Members: read. Without it the
connection's page and the log say that Scarab cannot tell who left.

### 5. One export for an access review

`GET /v1/access-review` returns who has access, as JSON or CSV. With `?org=acme`, an Admin of that org may call it, also with an API token of
role Admin. Without `org`, only an install Owner in a session. `scarab access export [--org acme] [--format csv]` calls it. It is recorded as
a security event, since it names everyone.

One row for each grant. `kind` is one of `install_owner`, `all_orgs_role`, `org_role`, `repository_role`, `approver`, `group_member`,
`maintainer`, `api_token`, `connected_app`, `service_account_role`, `service_account_token`, `reads_without_role`. Columns: person id, handle,
linked accounts, last sign-in, removed or not, org, repository, environment, role, where it came from, created, last used, expires. An
empty cell means that Scarab does not store it. The time a role was given is not stored in `rbac_bindings`; the security log has it. An
owners entry that nobody has signed in with is a row with the entry as written. A forge team in an approver group is listed with its last
known members and the time they were read.

The review is read from the database 1,000 rows at a time, and the CSV is sent as it is read, so its size is not limited by the server's
memory. Its last row has the kind `end_of_review` and the number of rows before it, so a file that was cut off shows it. The whole review
may take 10 minutes. JSON is made whole and has at most 50,000 rows; above that the answer is 413 and says to ask for CSV or for one org. A server makes
two reviews at a time, since each holds a database connection.

The server writes both formats; the CLI prints what it gets. A row of a removed person is marked as removed. The CSV quotes every cell. A cell that starts with `=`, `+`, `-`, `@`, a tab or a carriage return gets a leading `'`, because a person chooses
their own display name and a spreadsheet would run it as a formula. JSON has the values as they are. Both are sent as attachments with
`nosniff` and `no-store`. The export has no secret, no token value and no email address other than one in the owners list.

### 6. Shorter tokens and sessions

- `scarab.tokens.maxDays`: 1 to 365, default 365. The longest lifetime of a new API token, agent token or service account token. A request for
  more is refused with the limit in the message, and the form offers no more. A new connected app lasts at most this long, and never more
  than the 90 days of today. Tokens that exist keep their expiry; the export shows which are longer.
- `scarab.sessions.maxHours`: 1 to 24, default 24. The length of a new session. Sessions that exist end within the 24 hours they were given.

There is no idle limit, and no session longer than 24 hours.

### 7. An org with nobody to check its members

Section 4 and the sign-in check ask the forge through a connection of the org. An org can end up with none that works, and what the forge gave there then
outlived the people who left.

| How | What happens to the roles the forge gave |
|-----|------------------------------------------|
| The last connection is deleted, or assigned to another org | They end in the same transaction, one `forge_role.ended` event each |
| A connection leaves the Helm values | Nothing: the connection stays, and goes on checking |
| The App is suspended or uninstalled, its key cannot be read, its installation is not recorded, a token expired | Nothing. The Members page says that nobody checks, and since when |
| The login provider that gave them is on a forge no connection of the org is on | Nothing. The Members page says so |
| The last connection went on an older version | Nothing. The Members page says so, with no date |

Deleting a connection is a decision a person makes, with the number in front of them. A connection that stopped working is not: it can be back within the
hour, and taking roles by itself would lock a whole org out because of a wrong key.

**Less than for somebody who left.** These people are still in the forge's org as far as anybody knows. Only the roles go. An API token can do no more than
its person's role, an approval counts only from somebody with Writer or more, and a maintainer needs a role in the org, so none of them works without one. Keeping them
means that a new connection and a re-sync put everything back. Revoking a token cannot be undone.

**An org never loses its last Admin by this.** If no Admin or Owner of the org was made by hand, the org-wide Admin and Owner roles the forge gave stay, each with a
`forge_role.kept` event, and the dialog counts them. Somebody made an Admin by hand as whom nobody can sign in does not count, as for the last Owner.

**Since when** is one time for each org, `orgs.members_unchecked_since`: the first failed check in a row. Only the connection or the forge sets it: no working
credential, an error of the forge, no answer. A person's own token or login that the forge refuses says nothing about the org, and neither does a rate limit. A
full listing clears it, and so does a sign-in at which the forge answered and could have said that the person left.

**A re-sync under way.** It reads the forge, and writes later. It takes the same lock on the org as the removal, and writes nothing once no connection serves the
org.

**Not covered.** The API does not ask for a confirmation: the number is in `GET /v1/orgs/{org}/forge-roles`. The server's own GitHub App does not come back to an
org that no connection serves, because nothing shows that the account of that name is still the same one. The way back there is an App the org registers.

## Consequences

- People who sign in see nothing until an Owner or Admin gives a role, on an existing install from the upgrade on. The install guide and the
  release notes say to do this next.
- The public demo needs `signInReads: everyone` in its values, because visitors are meant to look around. The kind stack gets `roles`.
- Docs that say "everyone who signs in can read every org" change: `deploy-helm.mdx`, the chart's README, `values.yaml` and `NOTES.txt`.
- A member of the GitHub org does not read Scarab by being one. An org that wants that gives roles through "Re-sync collaborators".

### Cost on a small Postgres

| Change | For each request | Else |
|---|---|---|
| Sign-in reads | nothing for the setting; one indexed read of `rbac_bindings` for a read by a person who is not an Owner, as a write makes today. The dashboard goes from none (or one for each repository) to one | |
| All-orgs role | no extra query; one primary key lookup inside the query that reads roles. For lists, that query also returns the orgs, for a person who holds the role | |
| Removal | no extra query; one column of a row found by primary key | one transaction of some tens of rows for each removal |
| Listing | none | about one GitHub call for 100 members of each org every 6 hours, one replica; for 5 orgs, 5 to 20 short queries |
| Export | none | about 10 queries, and one more for each 1,000 rows, when asked |

Migrations: one new table and two nullable columns on `principals`. Adding them takes the exclusive lock on `principals` for a moment, with no
rewrite and `lock_timeout = '5s'`. No index is built on an existing table.

### Upgrade and rollback

- **Old and new servers together.** An old server gives every session Reader until it stops, as it did before the upgrade. It ignores
  all-orgs roles (less access) and `removed_at`. Sessions, tokens and roles are deleted rather than only marked, so a removed person has
  nothing left on an old server either, but could sign in again there.
- **Rollback.** A server of the version before does not start on the new database until the revert scripts ran. While it runs, everyone who
  signs in reads every org, all-orgs roles do nothing and removed people can sign in. The scripts and the release notes say so. An operator who
  cannot accept that puts the sign-in provider's own access rule in front before rolling back. The revert scripts keep the table and the columns, so
  the next upgrade finds the grants and the removed people as they were.

## Alternatives considered

**Who the new default is for**
- *Keep `everyone` on installs that people have signed in to, and `roles` on new ones.* Nobody loses access at the upgrade. It needs a guess from
  the database, a stored value so that a lost line does not open the install, and two sets of docs. An install from before would stay open
  until somebody reads about the setting, which is the finding this ADR answers.
- *Keep `everyone` as the default, and have the install guide set `roles`.* Nobody is locked out. An install that misses the line is open.
- *No setting: reading always needs a role.* Simpler still. An install that anyone may look around in, such as the public demo, could not be
  run.
- *A switch in the UI.* No Helm change. One click would open or close the install, and the chart could not say what it is. Could be added later.

**All-orgs roles**
- *A `CrossOrgAdmin` role.* Its name explains it. Every comparison of roles, token ceiling and stored name would need a new case.
- *Put the role in `Principal.roles`, as Owner is.* No change in the role queries. `may_globally` would then be true for it at each install-wide
  site of the table, and each would need a rule against it.
- *Write one row for each org, and add rows when an org is created.* Old servers understand it. A missed row is a silent gap, and removal has
  to find all of them.

**Removing a person**
- *Delete the Principal.* Nothing left to mark. Run history and the security log name it, and the person would be new at the next sign-in.
- *Remove grants, and let them sign in with no role.* Smaller. On an `everyone` install they read all orgs again, and the next import gives
  roles back.
- *SCIM or a call from the identity provider.* The leaver is handled without a person in Scarab. It needs a server side for a protocol most small
  installs do not run. The same function can serve it later.

**Listing**
- *A threshold an operator can set, with today's 5 as the default.* No roles go at the upgrade. People who left keep access on a small install
  until somebody reads about the setting.
- *Listen to GitHub's `organization` webhook.* Faster than 6 hours. A missed delivery is never noticed, so the listing would still be needed.

**Export**
- *Let the auditor read the existing routes.* No new code. Seven routes for each org, and tokens of other people are not in them.
- *A scheduled report.* Needs storage and a place to send it. The CLI in a cron job does this.

**Limits**
- *Shorten tokens that exist when the limit is set.* The limit would hold at once. Pipelines stop without warning.
- *An idle limit for sessions.* Some auditors ask for it. It needs a write for each active session, and the identity provider and a shorter
  session give most of it.
