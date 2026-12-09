# 0089. One GitHub App per connection

- **Status:** Accepted
- **Date:** 2026-12-09
- **Deciders:** thulasi.ram (architect)
- **Builds on:** [0046](0046-forge-auth-and-multi-adapter.md) (forge auth is adapter-internal;
  the server's GitHub App), [0010](0010-forge-integration.md) (forge integration, webhook ingest)
- **Tickets:** git-bug 0765b19

## Context

Until now a server ran one GitHub App, set by `SCARAB_GITHUB_APP_ID`, its key and
`SCARAB_GITHUB_WEBHOOK_SECRET`. Every Org's GitHub connections minted tokens with that App, and
every delivery was verified with that one secret. An Org that wants its own App (its own name on
check runs, its own permission set, its own rate limit, or a GitHub organization that only
installs Apps it owns) could not have one.

## Decision

**An Org admin registers the Org's own GitHub App, and each GitHub connection names the App it
mints with.**

- A registration is a row in `github_apps` (migration 0134): the App's id, the Org that
  registered it, what GitHub says the App is, and the state of its webhook. One registration
  serves exactly one Org, and an App id is registered once per server.
- A connection names its App through its credential reference, `github-app:<id>`. The generated
  column `forge_connections.github_app_id` has a foreign key to `github_apps`, so a connection
  cannot name an App nobody registered, and an App a connection names is not deleted. A
  connection with the plain `github-app` reference uses the server's App, as before.
- The App's private key and webhook secrets are in the `_forge` secret scope under handles made
  from the App id. A connection's key is read from the App's record, never copied, so replacing
  the key reaches every connection: the router's adapter cache key carries the App's key version.
- Writing a connection never changes the App it names. Only an admin's move
  (`PUT /v1/connections/{id}/github-app`) does, after GitHub lists the installation for the target
  App on the same account. An installation delivery or boot provisioning cannot move a connection
  back to the server's App.

**A delivery is verified with the secret of the App it names.**

GitHub sends `X-GitHub-Hook-Installation-Target-Type: integration` and
`X-GitHub-Hook-Installation-Target-ID` with every App delivery.

| The delivery names | Verified with |
|---|---|
| no App, or the server's App | the server's secret, as before |
| a registered App | that App's secret, or its previous one for ten minutes after a rotation GitHub confirmed |
| an App this server does not know, on a server with its own App | refused with 401 before the body is parsed or verified, with the answer a bad signature gets |
| an App this server does not know, on a token-mode server | the server's secret, as before |

A registered App's delivery reaches only that App's connections, and the server's deliveries do
not reach them. Its delivery ids are recorded as `github-app-<id>:<delivery>`, so two Apps cannot
collide. Registered Apps share 16 of the server's 64 delivery slots, and one App holds at most 4
of them, so one Org's App can keep neither the server's deliveries nor another Org's App out.

A replica caches each App's secrets for a minute, and an App id it found unregistered for 30
seconds. A delivery that does not verify against the cache reads the App again when the cached
read is more than 2 seconds old, one read per App at a time; the posts that wait for it are
answered from it. So a rotation on another replica is seen within 2 seconds, and a flood of bad
signatures reads each App at most once in that time.

**An installation delivery of a registered App is believed only after GitHub confirms it.** The
server asks `GET /app/installations/{id}` with that App's JWT, and takes the account from GitHub's
answer, not from the payload. The new connection is inserted unassigned (only when no
connection has its id) and then assigned to the App's Org under the Org lock; a refusal deletes
it. When a connection serving the Org records a GitHub account id, the installation must be on
that account. When none does, a delivery is believed only for an installation on the account that
owns the App (its id, recorded at registration): a login can be renamed and taken by another
account. An org admin can add an installation on the account named like the Org with Find
installations, where the account is shown. An uninstall or suspension of an installation with no connection changes nothing, and
a connection of another App is never touched.

**Registration and rotation store first and tell GitHub second.**

1. Registration checks the key with `GET /app` (the id must match), and reads the App's webhook
   URL. When it points elsewhere, the server answers 409 with the current URL; the admin confirms
   and the request is sent again with `replace_webhook_url`.
2. It stores the row, the key and a new webhook secret, then sets the App's webhook URL and
   secret on GitHub. A refusal removes everything. When GitHub's answer is not known (no answer,
   a 5xx), the registration is kept with the webhook marked unconfirmed, and the admin rotates.
3. Rotations of one App run one at a time across replicas (a claim on the App's row; a second is
   answered 409). After a rotation whose outcome is not known, the next one first sends GitHub
   the stored secret again and changes nothing until GitHub confirms it.
4. A rotation records that both secrets verify for a day, then stores the new secret with the old
   one as the previous one, then tells GitHub. Confirmed: the old one verifies ten minutes more.
   Refused: GitHub applied nothing, and the old secrets are put back. No answer: both verify for
   a day, or until a rotation GitHub confirms.
5. Replacing the key stores the new key and then raises the key version; when the version cannot
   be raised, the old key is put back and the admin is told it failed.

Every write is a crown jewel: passkey each time, and the private key is redacted from step-up
summaries and security events. Registering and replacing a key are refused to API tokens.

## Consequences

- Rolling back to 0.15.0 needs `rollback/0134_revert.sql`, which refuses while an App is
  registered: remove the registered Apps first (their connections move back to the server's App
  or are removed).
- An App registered here whose id is also `SCARAB_GITHUB_APP_ID` is shadowed: its deliveries are
  verified with the server's secret. The server logs this at start and the UI marks the App.
- A registration cannot be moved to another Org, and a registered App's connection cannot be
  assigned to another Org.
- Moving a Project between installations, or between an App's installation and the server's, is
  not part of this decision (git-bug ea2fa30). The Repair facility (git-bug 38f1443) is where it
  would go.
- GitHub Enterprise Server and the App manifest flow are not supported by registration yet:
  `github_api_base` is the server's.
