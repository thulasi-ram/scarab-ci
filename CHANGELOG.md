# Changelog

What changed in each Scarab release. The layout follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/); versions follow
[Semantic Versioning](https://semver.org/).

Each release sorts its entries under these headings, in this order, and leaves
out the empty ones (the headings follow
[Woodpecker CI's changelog](https://github.com/woodpecker-ci/woodpecker/blob/main/CHANGELOG.md)):
**Breaking changes** (what to do before or after you upgrade), **Security**,
**Features**, **Enhancement**, **Bug Fixes**, **Tests**, **Documentation**,
**Dependency** and **Misc** (other changes for people working on Scarab itself).
A pull request with a change users can see adds a line under `[Unreleased]`.
Every entry under Features links the docs page that explains it;
`just release <version>` fails on one that doesn't. When a `v*` tag is pushed,
release.yml uses that version's section as the GitHub Release text. See
[docs/RELEASING.md](docs/RELEASING.md).

## [Unreleased]

### Breaking changes

- **Reading needs a role, on existing installs too.** Until now whoever signed in could read every org. After the upgrade a person who
  holds no role reads nothing: the dashboard tells them so, with the handle to send to an admin.
  - Someone with a role in one org or repository goes on reading there, and no longer reads the others.
  - Not affected: the people in `scarab.oauth.owners`, who always get in, and API tokens.
  - To see who loses access, open **Organization settings › Members › Signed in, no role** in each org, before or after the upgrade. It has the last 90
    days. Someone who used only the command line is in the owners' **Sign-in records**.
  - To give roles, use **Re-sync collaborators** on a repository's **Settings › Access** page, which takes them from the forge, or give a
    role to each person on that list. An owner can also make a person [Reader on all orgs](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#a-role-on-all-orgs).
  - To keep it as it was, set `scarab.oauth.signInReads: everyone` before you upgrade.

  [What signing in lets a person read](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#what-signing-in-lets-a-person-read).
- **People who left a GitHub org long ago lose what the forge gave them within about six hours of the upgrade.** Scarab now asks GitHub
  every 6 hours who is in each org, and about each person who is missing by name, also on a host with 5 or fewer org connections, where it asked only when a person signed in. Somebody
  who is no longer in the org loses the roles a re-sync gave them there, their API tokens for the org and their places on approver lists
  and in groups. Roles an admin gave stay. Nothing gives these back by itself. The org's security events list each one.
  [Who is a member](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#who-is-a-member).
- **Replacing the org's secret for an Environment needs an admin of the org.** Where the org has its own value of a key for an
  Environment, an admin of a repository can no longer set, change or delete the repository's value in its place. They get a 403, and so does
  an API token limited to the repository. Cloud identities already had this rule.
  - Values that are there keep working. The repository default, and keys the org has no value of for that Environment, are still the repository
    admin's.
  - If a repository's own value leaks, its admin revokes it at its source, then asks an org admin to change or clear it.
  - To see which repositories have one, open **Organization settings › Repository differences** and pick **Secret**.
  - What to do: have an org admin make these changes, or give the person Admin on the org. If a script rotates such a secret, give it a token of an org
    admin.

  [Who sets a value in place of the org's](https://thulasi-ram.github.io/scarab-ci/usage/secrets/#who-sets-a-value-in-place-of-the-orgs).
- **`/metrics` leaves the port of the API, with the Helm chart.** It asks for no credential, and whoever could open the web UI could read it. It is now
  on port 9090 of the server's Pods and on the Service `<release fullname>-metrics`, and the API's port answers 404.
  - What to do: if a scraper, a dashboard or a script of yours reads `/metrics` of the server on port 8080 or through the main Service, point it at
    the new port. If a NetworkPolicy of yours covers the server, let Prometheus in there.
  - The chart's ServiceMonitor follows by itself. The Data Depot's `/metrics` stays where it is.
  - If you pin `image.tag` to 0.37 or older with this chart, set `metrics.port: ""`: that server does not know the setting, and the targets would be down.
  - If port 9090 is already your `plugins.brokerPort`, the render fails and says so. Pick another one.
  - `helm upgrade --reuse-values` keeps it on the API's port, open as before. Set `metrics.port: 9090` there, and check that
    `curl -i https://<your-scarab>/metrics` answers 404.
  - To keep it as it was, set `metrics.port: ""`. A server without the chart keeps it on the API's port until you set `SCARAB_METRICS_ADDR`.

  [Who can read them](https://thulasi-ram.github.io/scarab-ci/usage/metrics/#who-can-read-them).
- **Postgres refuses to change or delete a Run's events.** SQL of your own that cleans up the table `events` fails with
  `events is append-only: DELETE refused for Run …`, and its transaction is rolled back. Scarab itself never deletes from it.
  - To delete the events of one Run, name it first in the same transaction: `SET LOCAL scarab.removing_run = '<run id>'`, one transaction for each Run.
    Changing an event is always refused. `TRUNCATE` is not stopped.
  - A backup and its restore are not affected.
  - The first start after the upgrade waits up to 5 seconds for running writes to `events`, and the servers that still run wait with theirs. If it
    fails with a lock timeout, the restart tries again. If it keeps failing, a transaction is open or a long vacuum of `events` is running, which
    can take hours on a large table. `pg_stat_activity` shows it. Let it end first.

  [Can the records be altered](https://thulasi-ram.github.io/scarab-ci/usage/security-and-audits/#can-the-records-be-altered).
- **A JSON body with a missing or mistyped field gets 400, and no longer 422,** from every call for Environments, Policies, libraries, GitHub Apps,
  plugin frames, loopback redirects and linking an identity. Other calls already did this. The text still names the field. A script that looks for 422 from
  these has to look for 400.
  - Linking an identity now refuses a field it does not know. The other calls did that before.
  - Login, OAuth and passkey requests still answer 422, and still take fields they do not know.
- **Removing an org's last forge connection ends the roles the forge gave there.** They stayed for good, also for people who left the forge org later,
  because nothing could notice. Assigning the last connection to another org does the same. The Remove dialog says how many people it is.
  - Roles an admin gave stay, and so does an org's only Admin. API tokens, approver lists and groups are not changed.
  - A script that deletes connections gets no question: read `GET /v1/orgs/{org}/forge-roles` first.
  - A connection that only stopped working takes nothing away. The Members page then says that nobody checks these roles, and since when.
  - An org that lost its last connection before the upgrade keeps its roles, and its Members page says so: revoke those of people who left.

  [When nobody checks who left](https://thulasi-ram.github.io/scarab-ci/usage/access-reviews/#when-nobody-checks-who-left).
- **To roll back to 0.37**, scale the servers to zero, back up the database and run each script from `0199_revert.sql` down to `0189_revert.sql`, the highest number first, in
  `crates/scarab-db-postgres/rollback/`. `0198_revert.sql` and `0197_revert.sql` stop while files of a Run are still being deleted early, and say what to do. People whose access was removed can sign in again on 0.37, so block them at the login provider
  first. They hold no role or token there, and are removed again after the next upgrade.
  Take `self_approval` and `unknown_starter` out of the Helm values first: 0.37 does not know the keys and does not start with them. An
  Environment's `refuse` does nothing there and holds again after the next upgrade. Where the chart owns the Environment, put the keys back in
  the values of that upgrade.
  [Roll back to 0.37](https://thulasi-ram.github.io/scarab-ci/usage/org-settings-from-helm/#to-037).
  Everyone who signs in reads every org again on 0.37. Roles on all orgs do nothing there, and are back after the next upgrade.

### Features

- **Remove a person everywhere.** When somebody leaves, an owner of the server ends their access in one step, with a passkey: sessions, API
  tokens, connected apps, passkeys and roles in every org, and then their places on approver lists and in groups. They cannot sign in
  until an owner restores them. An open debug shell or followed log closes within about 30 seconds, as it now does after a sign-out or a
  lost role too. Service accounts go on.
  [Remove a person](https://thulasi-ram.github.io/scarab-ci/usage/access-reviews/#remove-a-person).
- **End every session and token after a restore.** `scarab-server admin end-access --reason "…"`, run in the server's Pod, ends sessions, API tokens,
  service accounts' tokens and connected apps. `--dry-run` counts them first. It is recorded as `access.operator_ended`. It does not undo what else the
  restore brought back, such as roles, passkeys, secrets and removed people.
  [End access that came back](https://thulasi-ram.github.io/scarab-ci/get-started/backup-and-restore/#end-access-that-came-back) has the steps in order.
  [Ending everybody's sessions and tokens](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#ending-everybodys-sessions-and-tokens).
- **An Environment can keep people from approving their own Runs.** Clear **Whoever started a run may approve it** on its page, or set
  `approval_gate.self_approval: refuse`, also in Helm. The approval of whoever started or reran the Run, or retried a rejected gate, then does not count, and a Run whose starter Scarab does not
  know needs two different approvers, or the usual ones with `approval_gate.unknown_starter: usual_approvals`. It is off until you set it. Turn it on after every server is upgraded: an older server beside a new one
  still counts such an approval.
  [Keep people from approving their own Runs](https://thulasi-ram.github.io/scarab-ci/usage/environments/#keep-people-from-approving-their-own-runs).
- **See what repositories set differently from the org.** **Organization settings › Repository differences** lists every Environment rule,
  privilege grant, Policy exception, Policy, cloud identity and secret of a repository that is not the org's, the weakest first, with who changed it
  last. An org admin who saves a secret that repositories have their own of is told which. Names of secrets and cloud identities are for org admins. An admin can download it all as CSV, or run `scarab config differences <org>`.
  [Repository differences](https://thulasi-ram.github.io/scarab-ci/usage/repository-differences/).
- **List who has access.** **Download access review** on the Members page, or `scarab access export`, gives one row for each role,
  approver, group member, token, connected app and service account of an org, or of the whole server, as CSV or JSON.
  [List who has access](https://thulasi-ram.github.io/scarab-ci/usage/access-reviews/#list-who-has-access).
- **Shorter tokens and sessions.** `scarab.tokens.maxDays` is the longest a new token may last, and `scarab.sessions.maxHours` how long a
  new session does. The defaults are the limits of today, 365 days and 24 hours.
  [Limit how long tokens and sessions last](https://thulasi-ram.github.io/scarab-ci/usage/access-reviews/#limit-how-long-tokens-and-sessions-last).
- **A role on all orgs.** An install-wide owner can make a person Reader or Admin in every org at once, with a passkey, on the person's
  page under Members. It covers orgs added later. Where an Environment names approvers, the role makes nobody one of them; where it names none, anyone who may
  write approves, this Admin included.
  [A role on all orgs](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#a-role-on-all-orgs).
- **Every metric has a page, and the chart can install alerts.** The docs list each metric of the server and the Data Depot with its type and labels.
  `prometheusRule.enabled: true` installs five alerts for the Prometheus Operator, and three more when events are sent to a
  webhook. Among them: no server schedules, and a record was lost. It is off by default. Three new counters say how many security events, sign-in records and plugin calls were
  not recorded although the change was made, and `scarab_scheduler_last_pass_age_seconds` says whether the scheduler moves.
  [Metrics and alerts](https://thulasi-ram.github.io/scarab-ci/usage/metrics/).
- **`/metrics` has a port of its own,** 9090, on a Service that is only reachable in the cluster (see Breaking changes). The docs also say how to
  block the path at ingress-nginx, Traefik, an AWS load balancer and a Gateway, for an install that keeps it on the API's port.
  If you have `serviceMonitor.enabled`, the upgrade adds the Data Depot to what Prometheus reads. If a NetworkPolicy of yours limits who
  reaches the Depot, let Prometheus in on its port 8080, or those targets are down.
  [Who can read them](https://thulasi-ram.github.io/scarab-ci/usage/metrics/#who-can-read-them).
- **The server writes down who read a log or a file.** It writes one line to its
  own log for each read of a log, a workspace, an artifact, a file input, the security events and a few more: who, through which token or
  plugin, what, and whether it was refused. No query string or content is in it, and an email address only as
  a hash. It is on after the upgrade: about 400 bytes for each such read, so the server's log grows where a script downloads many artifacts.
  `scarab.accessLog: off` (`SCARAB_ACCESS_LOG`) turns it off. An older server image ignores the setting and writes nothing.
  [The access log](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#the-access-log).
- **Scarab can keep the client address of each sign-in.** It is off by default. With `scarab.audit.clientAddress: true` the sign-in records, those of refused sign-ins
  and the lines of the access log have it, and nothing else does. In many countries it is personal data, so ask whoever handles privacy for you
  first. `scarab.privacyNoticeUrl` puts a link to your company's own privacy notice on the sign-in page.
  [Client addresses](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#client-addresses).
- **You can verify a release.** The images and the Helm chart are signed with cosign, and each image has a build provenance and an
  SBOM for each platform. The release notes list every digest, and the SBOMs are files on the GitHub Release. They help you verify
  that an image came from our release workflow. Earlier releases have none of this.
  [Verify a release](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#verify-a-release).

- **Delete one Run's files early.** When a Step printed or stored something that must not stay, an admin of the org deletes the files of that
  ended Run on its page: **⋯ › Delete files…**, with a reason and a passkey. They pick the logs, the artifacts, or the stored outputs with the files
  uploaded for the Run, the secrets typed for it and the Caches with what it saved.
  - From then on nobody can read these files through Scarab, and the page says who deleted them and why. The Run, its results, parameters and
    events stay, and so do backups and old versions in the bucket.
  - The bytes of logs and artifacts go within about 15 minutes, those of stored outputs 2 to 3 days after the Run ended. Until all is deleted
    the Run cannot be rerun.
  - An output that another Run needs at the request is kept until that Run's own outputs are old enough. The dialog names up to 5 such Runs first. A
    later Run stores the same files itself.
  - Upgrade every server and the Data Depot before you use it: an older one still shows the files until the bytes are deleted. `retention.runFileDeletion: off`
    refuses it. Stored outputs are refused where `retention.depotExpiry` is not `on`.

  [Delete one Run's files early](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#delete-one-runs-files-early).

### Enhancement

- **`openapi.json` says how each operation refuses a call.** Every operation that needs a credential lists 401 and 403, and one that
  reads a path, a query or a body lists 400, 413 and 415 where they apply. Each error names its body: plain text, or JSON with a `code`
  and a `message`. Apart from the 422 above, the server answers as before. A client generated from the document gets types for its errors, so it can need
  a change where it treated them as unknown.
  - The 403 of an operation that can ask for a passkey is now one of two types: `StepUpRefusal` or `CodedError`. Code that reads `mode` or `challenge` from it checks
    `code` first.
  - `GET` and `OPTIONS` of `/v1/plugin-frames/` ask for no API token or session, as before, and the document now says so.
  - Bodies the document left out are in it: login, role bindings and their import, the OAuth consent and token requests, a plugin's endpoint, and webhooks.
- **A `sha-<commit>` image tag names only a signed image.** The tag was set before the image was scanned and signed, so for some minutes, or for
  good when the scan stopped a release, it named an image without a signature. Until then the image is now tagged `candidate-<commit>`, which
  nothing deploys.
  [Verify a release](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#verify-a-release).

### Bug Fixes

- **A NUL character in a request answers 400, and no longer 500.** Postgres cannot store it, so a name, a note or a search with one failed on
  the database. The path, the query and the body of every API call are checked now, a plugin's calls for a person included, and before a passkey
  is asked for. The path and the query are checked before the sign-in, so such a call without a credential gets a 400 and no 401. The value of a secret
  with one is refused too: encode it, for example as base64. The bodies of file uploads, webhooks, step results, leak checks and calls to a plugin's endpoint
  are taken as before.
- **A NUL in a file Scarab reads is refused with its line.** YAML writes it as `"\0"` in double quotes. A pipeline file with one failed its dispatch or its
  webhook delivery with a 500. Now that file is refused like any other that does not compile, and the other pipelines run. It is so for libraries, plugin manifests,
  Policies and the server's own YAML too. An installed library with one anywhere no longer compiles, even in a Step nobody used. `'\0'` in single quotes, as in `tr '\0' ' '`, is no NUL. In what a forge sends, such as an author's name, the character is dropped.
- **On a server without login, adding somebody who does not exist to a group** answers 400 and names them. It was a 500.
- **`openapi.json` was wrong about these**, and a client generated from it can need a change:
  - A step's result, a plugin gate's output, an input bound to a library's step and the answer of a confirmed request can be any JSON value.
    They were documented as objects.
  - `services` of a step in `POST /v1/runs` is a list.
  - Nine operations did not declare the names in their path, among them an org's role bindings and a repository's secret matrix.
  - The OAuth callback, sign-out and linking an account answer 404 when login is not configured. Any operation can answer 400 to a NUL in the URL,
    and 414 to a URL over about 64 KiB. `/metrics` answers 404 when it has a port of its own.
- **A forge that does not answer no longer holds up Runs.** The scheduler posted commit statuses itself, one after the other. When
  a firewall dropped the packets to the forge, each post waited 10 seconds for a connection, and no Step started meanwhile, also in
  repositories on another forge. Statuses are now posted beside the scheduler. A forge connection that does not answer one post gets
  no other in that round, so the statuses for another connection wait at most 20 seconds for each one that does not answer. The new metric
  `scarab_forge_status_oldest_seconds` says how long the oldest status has waited.
  [Metrics](https://thulasi-ram.github.io/scarab-ci/usage/metrics/#the-server).
- **A Rerun of a Run whose logs were deleted keeps its own log.** After the retention period deleted a Run's logs, a Rerun or Retry of that Run
  stored none: its log stayed empty. Now only the logs of the earlier attempts stay deleted. While servers of both versions run, a Run whose logs
  the older one deletes stores no new log until a new server has taken it over, which is about half an hour.

### Tests

- **`just test api` tests the API from `openapi.json`.** It calls every operation without a good credential, and as a Reader
  who lacks the role, then sends requests that Schemathesis makes from the document, as nobody, a Reader and an Admin, and without login. CI runs it weekly. Each operation has a line in
  `deploy/kind/api-test/operations.txt`, and a new one without a line fails `just test`.
- **`just test e2e` restores a backup.** A new pass, `restore`, dumps the database, copies the bucket and starts both as a second
  release. It checks that the Runs, secrets and settings are there and that the Runs go on, and that the checks of the guide fail with
  another master key and with a missing file.
- **`just test e2e part=<a|b|c>`** runs one of three parts of the suite. CI runs them side by side on a pull request labelled `ci:full`,
  and its `e2e` check passes only when together they ran every pass. `just test e2e` still runs everything in one cluster.

### Documentation

- **How Scarab compares** with Jenkins, Tekton, Argo Workflows, Drone, Woodpecker and Hatchet, and when it is the wrong choice.
  [Compare](https://thulasi-ram.github.io/scarab-ci/compare/).
- **The chronicle**: how Scarab got to be the way it is, in order. Nine articles, on files between Pods, the cache rule, the
  deployment tracker we deleted, a paused scheduler leader, half-delivered webhooks, four bugs a model checker found, how to model
  check a race, CI server restarts and CI for Forgejo on Kubernetes. [Chronicle](https://thulasi-ram.github.io/scarab-ci/articles/).
- **The docs search is grouped**: guides first, then articles and comparisons, the references and the design records, each under its
  own heading, and it works from the keyboard. The [API reference](https://thulasi-ram.github.io/scarab-ci/reference/api/) lists its
  operations by group with a filter, and each operation's page shows the request and the answer beside the text.
  The [design records](https://thulasi-ram.github.io/scarab-ci/tech/adr/readme/) have one page too, in place of a list in the sidebar.
- **Corrected:** the README said that Woodpecker and Drone strand builds when their server restarts. The issues it cited do not show that.
- **Search engines are sent to the latest stable docs.** The pages of older releases name the same page of the latest release as the
  original, and no longer compete with it. A page the latest release does not have still names itself.
- **Security and audits**, a page for your SOC 2 or ISO 27001 auditor: what Scarab answers and with which evidence, what to set first, what is
  stored where and for how long, and what Scarab does not do.
  [Security and audits](https://thulasi-ram.github.io/scarab-ci/usage/security-and-audits/).
- **Backup and restore**: what to do when the cluster, the database or the bucket is lost, how to check the result, how to end the access and
  stop the deploys that a restore brings back, how to try a restore beside a Scarab that runs, and what to back up.
  [Backup and restore](https://thulasi-ram.github.io/scarab-ci/get-started/backup-and-restore/).
- **[SECURITY.md](SECURITY.md)** says how to report a vulnerability in private, and which version gets the fix.

### Dependency

- The results sidecar is built on Alpine 3.23. Alpine 3.21, its base until now, gets no more security fixes.
- The base images are pinned by digest, and the published images are scanned for known CVEs: before a release gets its version tag, and
  every week after it. A critical finding that has a fix stops the release. `just check images <tag>` runs the same scan.

## [0.37.0] - 2027-01-01

### Breaking changes

- **Minting an API token needs `used_by`.** A request to `POST /v1/me/tokens` or `POST /v1/orgs/{org}/tokens` says who uses the
  token: `"used_by": "me"`, or `"agent"` for an agent or a service that acts for you. Without it the answer is 400. Change scripts
  that mint tokens when every server runs this release: 0.36 refuses the field. Reload open browser tabs then too: until both the
  tab and the server are of this release, **New token** fails. Tokens that exist keep working as they are.
- **To roll back to 0.36**, scale the servers to zero, back up the database and run the revert scripts in
  `crates/scarab-db-postgres/rollback/` newest first: 0188, 0187, 0186. Take `display_category` out of your Pipeline files: 0.36
  starts no Run of a file that has it. 0186 deletes the service accounts, and revokes their tokens and the API tokens made
  for an agent. Their names stay taken, and after the rollback and a later upgrade they are listed among the people, though
  nobody can sign in as one. During a rolling upgrade, a server of 0.36 refuses both kinds of token. Create the first
  service account when every server runs this release.
- **The first start builds two indexes on the table of Runs.** Runs can be written while that goes on, and a server is not ready
  before it is done, so it starts later on an install with many Runs.
- **A login provider with the id `service` stops the server at startup**, as does an entry of `SCARAB_OAUTH_OWNERS` that starts with
  `service:`. Service accounts use that name.

### Features

- **Service accounts.** An agent that a whole team asks, or a service such as a monitor, gets a name, a role and tokens of its own, and no
  longer uses a person's. An org admin creates it, and it goes on working when a person leaves. In this release it can only read.
  `GET /v1/orgs/{org}/tokens` lists its tokens too, with the kind `service`.
  [Service accounts](https://thulasi-ram.github.io/scarab-ci/usage/service-accounts/).
- **An API token can be made for an agent.** It is yours and does at most what you may, and it approves no gate, gives no secret
  input, uploads no file and sends you nothing to confirm.
  [A token for an agent](https://thulasi-ram.github.io/scarab-ci/usage/api-tokens/#a-token-for-an-agent).
- **A pipeline can name its category.** A top-level `display_category: Deploys` sets the heading it is listed under on the Run
  pipeline page, and changes nothing else. Scarab 0.36 refuses a file that has the key, so upgrade every server, and the
  `scarab` CLI that runs `scarab validate`, before you add it.
  [Pipeline syntax](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#the-model-in-brief).
- **A new Run pipeline page.** It lists the pipelines you ran last and the others by category, with their recent Runs, and shows the
  Steps that will run and the inputs side by side with the list. The branch picker searches branches and tags, starts with the
  default branch and yours, and takes a pasted commit.
  [Starting a Run by hand](https://thulasi-ram.github.io/scarab-ci/usage/runs/#starting-a-run-by-hand).

## [0.36.0] - 2027-01-01

### Breaking changes

- **`type: secret` is now `secret: true`.** A Pipeline file with `type: secret` no longer compiles; the message has the line to
  write. Change `{ name: pw, type: secret }` to `{ name: pw, secret: true }`. Scarab 0.35 cannot read the new form, so upgrade
  every server first and then merge the change. Until you merge it, such a pipeline starts no Run. Runs that 0.35 started go on,
  and can be rerun.
- **A Step that names a secret input no longer waits for the Environment's approval because of it.** It also no longer needs a
  ref that the Environment allows. The value comes from the person who starts the Run, so the order of the Steps decides.
  **Check your `gate: manual` Steps:** when every Step after such a gate names secret inputs and uses nothing else of the
  Environment, it is no longer an Environment approval gate. Anyone with write on the project can release it, the person
  who started the Run too. In a `replace-waiting` group, a newer Run can now also cancel a Run while such a Step is running.
  To keep both as they were, mark the Step `deploy: true`. A Policy that reads `uses_environment_authority` now gets `false`
  for a Step that uses nothing else of the Environment.
- **The API describes where a secret goes with objects.** In the answer that describes a pipeline's inputs, `secret_steps` was a list of Step
  names and is now a list of `{"step", "library", "plugin"}`, and an input has `"secret": true` instead of `"type": "secret"`.
  Use the `scarab` CLI of this release with it, and reload open browser tabs. The CLI of 0.35 does not recognize a secret
  input here: it uploads a secret file like any other file before the server refuses the Run.
- **Install or upgrade a plugin whose gate has a secret input only after every server runs this release.** A server of 0.35
  gives the plugin the name of the input in place of its value.
- **To roll back to 0.35**, end the Runs that have a secret input first, and change `secret: true` back to `type: secret` in your
  Pipeline files. 0.35 cannot run such a Run, and knows no secret file or number. Also uninstall every plugin and library
  that declares a secret input, or put back a version that declares none: 0.35 cannot read such a plugin at all, not only
  its gate. An uninstalled plugin's name cannot be used again in that org, so putting back a version is better.
  Remove a Policy that reads `secret_inputs` of a gate.

### Features

- **A secret input can be a file or a number.** Put `secret: true` on an input of `type: file` or `type: number`. A certificate
  is given as a file with any bytes, only to the Steps that name it, and nobody can download it.
  [A secret typed when a Run starts](https://thulasi-ram.github.io/scarab-ci/usage/secrets/#a-secret-typed-when-a-run-starts).
- **Libraries and plugin gates take secret inputs.** They declare one with `secret: true`, and the Pipeline passes its own in `with:`.
  The Run form says which library or plugin gets the value.
  [In a library or a plugin gate](https://thulasi-ram.github.io/scarab-ci/usage/secrets/#in-a-library-or-a-plugin-gate).
- **A Policy can see which secret inputs a plugin gate passes on.** At `run.create`, each gate has `secret_inputs`, as each Step does.
  [Rules over secret inputs](https://thulasi-ram.github.io/scarab-ci/usage/policies/#rules-over-secret-inputs).

## [0.35.0] - 2026-12-31

### Breaking changes

- **To roll back to 0.34**, scale the servers to zero, back up the database and run `rollback/0185_revert.sql`. It deletes the
  values of all secret inputs, so a Step that names one can no longer be rerun or retried. End the Runs that have a secret
  input or `format: json` first, and remove both from your Pipeline files: 0.34 cannot run such a Run or read such a file.
  Also remove a Policy that reads `secret_inputs`.
- **Merge no Pipeline file with `type: secret` or `format:` until every server runs the new version.** A server of 0.34
  refuses the file, so a push starts no Run of it, and fails the Steps of a Run that a new server started. It also lets an app
  rerun a Step that uses a secret input. Write a Policy that reads `secret_inputs` after the upgrade too.

### Security

- **The strings inside a JSON secret are replaced in logs.** A step that printed one key of such a secret
  (`jq -r .password`) had that value stored in its log, because only the whole JSON text was replaced. Each string of
  16 bytes or more in it is now replaced with `***`, also one that is no secret, such as a registry host or an account's
  e-mail address in a credentials file. A shorter one is not: keep a short password in a secret of its own.
  Logs stored before the upgrade are not changed.

### Features

- **A launch parameter can be a secret.** With `type: secret`, the person who starts a Run types a value that only the
  Steps naming it get, as a file. Pages, the API and events show at most its length and last 4 characters. `scarab run --secret`
  asks for it without showing it. See
  [A secret typed when a Run starts](https://thulasi-ram.github.io/scarab-ci/usage/secrets/#a-secret-typed-when-a-run-starts).
- **A text or secret launch parameter can be marked `format: json`.** A value that is not valid JSON is refused before the Run
  starts. See [Pipeline Syntax](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#interface-interfaceinputs-and-outputs).

### Enhancement

- The forms that take a secret or a credential have an eye button that shows the value for 20 seconds.

### Bug Fixes

- A private key pasted into the New secret form keeps its line breaks. The form replaced them, so the key was saved
  broken. If you pasted a key of several lines in the web UI, set it again.

## [0.34.0] - 2026-12-30

### Breaking changes

- **`log_ttl_days` and `artifact_ttl_days` of a retention profile now delete logs and artifacts, those of old Runs too.** The
  two fields had no effect before. If a profile sets one of them lower than your `SCARAB_RETENTION_LOG_DAYS` (default 30) or
  `SCARAB_RETENTION_ARTIFACT_DAYS` (default 90), the new server deletes what is past the lower period. The first
  pass can come within seconds of its start and deletes the logs of up to 100 Runs and the artifacts of up to 100. Each later
  pass, 5 minutes or longer after the one before, deletes as many again. **This cannot be undone.** A profile with
  `default: true` applies also to every Run that names no profile, or one that is not in the file. Before you upgrade, look
  at both fields of each profile in the file that `SCARAB_RETENTION_CONFIG_FILE` names, and remove those you do not want. A
  `0` in one of them now stops the server at its start. If you do not set that variable, nothing changes.
  A Rerun of a Run whose logs were deleted stores no logs, as before.
- **The first start builds an index on the `events` table.** The build reads the whole table twice and waits for
  transactions that were open before it, such as a running `pg_dump`. With `strategy.type: Recreate`, the chart's default, no
  server runs while it builds. The startup probe allows 30 minutes, then the Pod starts again and the build with it. If
  your table is large, build the index while 0.33 still runs, and the upgrade finds it:
  `CREATE INDEX CONCURRENTLY events_gate_approved_idx ON events (run_id) WHERE payload ? 'GateApproved';`
- **To roll back to 0.33**, scale the servers to zero, back up the database and run `rollback/0184_revert.sql` and
  `rollback/0183_revert.sql`, in that order. 0183 deletes who ended a session from the sign-in records, and keeps every
  `Idempotency-Key`. When a client sends one again whose token 0.34 has deleted, 0.33 answers `idempotency_key_in_progress` each
  time: use a new key. While servers of both versions run during an upgrade, one of the old version that sends events leaves `scarab.sign_in.ended` out.
  0.33 ignores `log_ttl_days` and `artifact_ttl_days` of a retention profile. If a profile keeps logs or artifacts longer than the
  server's own periods, 0.33 deletes them for good within seconds of its start. So first set `SCARAB_RETENTION_LOG_DAYS` and
  `SCARAB_RETENTION_ARTIFACT_DAYS` to the longest period that any profile has, under `scarab.extraEnv` in the chart.

### Features

- **Sessions can be ended.** Account settings › Security signs you out everywhere except in the browser you use. A global
  administrator signs somebody else out everywhere from their page under Organization settings › Members, with a passkey.
  Each session that ends leaves a sign-in record with who ended it. API tokens keep working until they are revoked. See
  [Ending sessions](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#ending-sessions).
- **A daily report on old Runs.** Runs are kept for good. Once a day the server now logs how many ended more than
  400 days ago, how many of them could go, why the others would stay, and how large the tables are. It deletes nothing.
  `retention.runDays` sets the period and `retention.runExpiry: off` stops the report. See
  [How long Runs are kept](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#how-long-runs-are-kept).

### Enhancement

- **Expired sessions and old API tokens are deleted.** A session goes once it has expired, and an API token 30 days after it
  expired or was revoked. Their rows stayed in the database for good. An `Idempotency-Key` mints no
  second token for 400 days, also when its token was deleted. It was good for ever before. A Run or a Gate decision made
  with a token now keeps the token's name. One from before the upgrade shows only the id once its token is deleted.
- **Sent messages of old Runs are deleted.** The server keeps a row for each Step it launches and each status it posts. A
  row now goes 90 days after its Run ended, if the message was sent. The failed status of a refused Run stays, because
  the server reads it again. The first pass after the upgrade deletes all that are due.

### Bug Fixes

- **The log and artifact periods of a retention profile work.** `log_ttl_days` and `artifact_ttl_days` were read and then
  ignored, so every Run kept its logs and artifacts for the server's own periods. A longer period now keeps them for longer, and a
  shorter one deletes them sooner. At start the server warns of each profile that deletes sooner than its own periods. See
  [Retention profiles](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#retention-profiles).
- **A Rerun that comes before the retention sweep reaches its Run keeps the Run's logs and artifacts.** The sweep listed up to
  100 old Runs and then deleted their files one Run after the other. A Run that was reopened in between lost them, those of
  the new Attempt too. This holds once no 0.33 server runs any more.
- **An artifact no longer replaces one of the same name** from an earlier Attempt or from another Step of the Run. The Run page
  listed both, and both downloads gave the newer file. Artifacts stored before the upgrade stay as they are.
- **The next Step no longer sometimes starts 30 seconds late.** After a Step's files were saved, the server could ask the
  Pod's workspace sidecar to stop a second time, just after it had stopped. The refusal counted as a failed poll, and the
  Step's end was then noticed only 30 seconds later.
- **A session that is ended while an account is being linked no longer links it.** The session was checked before the login
  provider answered and not after.
- **A short log is read again after its container has ended.** Kubernetes sometimes ends a log read early. When the
  container finished within a few seconds of that, the log was stored cut off, or empty, and shown as complete. A log
  under 8 KB is now read a second time if its Pod is still there. A larger log is still read once.

## [0.33.0] - 2026-12-29

### Breaking changes

- **The first start builds two indexes on the `runs` table**, one after the other. Each build reads the whole table twice
  and waits for transactions that were open before it, such as a running `pg_dump`. With `strategy.type: Recreate`, the
  chart's default, no server runs while they build. With `RollingUpdate` the old servers go on meanwhile. The startup
  probe allows 30 minutes, then the Pod starts again and the build with it. If your table is large, build the indexes
  while 0.32 still runs, and the upgrade finds them:
  `CREATE INDEX CONCURRENTLY runs_active_idx ON runs (created_at) WHERE status NOT IN ('succeeded', 'failed', 'cancelled', 'dead_lettered');`
  `CREATE INDEX CONCURRENTLY runs_finished_idx ON runs (updated_at) INCLUDE (status) WHERE status IN ('succeeded', 'failed', 'cancelled', 'dead_lettered');`
- **To roll back to 0.32**, scale the servers to zero, back up the database and run `rollback/0182_revert.sql`,
  `rollback/0181_revert.sql`, `rollback/0180_revert.sql`, `rollback/0179_revert.sql`, `rollback/0178_revert.sql` and `rollback/0177_revert.sql`, in
  that order. 0182 stops with an error while a cloud identity is usable before approval: before you scale down, delete each one, as
  the mark cannot be taken off. 0179 deletes how far your receiver has been sent the events, and the list of events it refused. 0178 deletes
  every sign-in record. 0177 stops with an error while a cloud identity has targets: before you scale down, take the targets
  off each one or delete it. A 0.32 server refuses the steps of a Run whose Pipeline names a target, or that was created with an identity usable
  before approval: let those Runs end, or cancel them, before you scale down. A Rerun of one is refused too.

### Security

- **Someone taken off `scarab.oauth.owners` loses the administrator role as soon as the servers run with the new list**, also
  in a session they have open. The session kept the role until it ended, up to 24 hours after the sign-in. Their API tokens
  never did. While servers of both versions run, a 0.32 one still goes by the session.

### Features

- **A cloud identity can have several targets**, such as one per AWS account, each with its own plugin settings or audience. A step
  names the one it gets (`identities: [{ name: aws-app-secrets-read, target: data }]`), as text or from its matrix, and a
  Pipeline names it for a library with `targets:` on the invoke step. A Run that names none, or one the identity does not
  have, is refused with the valid names. All targets share the identity's id and approval. The certificate's UID and the token's
  `scarab.target` name the target. An identity with no targets is stored and signed as before.
  Upgrade every server first, then give an identity its first target. When an identity in use gets its first targets, a
  Pipeline that names none is refused, and its steps under way lose the credential.
  See [One identity for several accounts](https://thulasi-ram.github.io/scarab-ci/usage/cloud-identities/#one-identity-for-several-accounts).
- **A `plan` step can have a cloud identity before anyone approves the Run.** An org admin marks an identity **Usable before approval**
  when creating it, for an Environment or for one repository in it. A step that uses nothing else of the Environment's authority then
  runs without the approval gate, on a ref the Environment allows, while `apply` still waits. A repository's own identity wins over the
  Environment's of the same name, marked or not. The credential says `before-approval-<Environment id>`, so a cloud rule that pins the
  Environment's id refuses it. Runs of fork code, Runs a comment started and dispatches at a bare commit wait as before. The mark cannot
  be changed later. As with targets, upgrade every server first, then create the first one. A Policy that denies on
  `uses_environment_authority` still matches such a step, and rules can read the new `identities_before_approval`.
  See [Plan before approval, apply after it](https://thulasi-ram.github.io/scarab-ci/usage/cloud-identities/#plan-before-approval-apply-after-it).
- **The Run page shows which credentials each step was given**, by name: secrets, cloud identities with their id and target, the forge
  token and the registry credential. The Run's event log keeps the record for each attempt.
  See [What a step was given](https://thulasi-ram.github.io/scarab-ci/usage/runs/#what-a-step-was-given).
- **Scarab keeps a record of each sign-in, sign-out and refused sign-in**: who, when, through which login provider, and
  why it was refused. A global administrator reads them at `GET /v1/sign-ins`. They are deleted after 400 days
  (`retention.signInDays`), and hold no client address. A record that cannot be written stops nobody from signing in or out.
  See [Sign-in records](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#sign-in-records).
- **Scarab can send what happens in it to an address of yours**, signed: Runs, approvals, which credentials a step was given,
  the security event log and sign-ins. Set `events.webhook.url` and `secrets.eventsWebhookSecret`; it is off by default. Events wait in
  Postgres while the receiver is down. One can come twice, with the same id. An event the receiver refuses for a name in it is replaced by
  one without the names. No event holds a secret, a token or an email address.
  See [Sending events](https://thulasi-ram.github.io/scarab-ci/usage/sending-events/).

### Enhancement

- **Scarab no longer reads its whole table of Runs several times a second.** The scheduler, each readiness probe, each
  scrape of `/metrics` and the CAS GC did, and Runs are kept for good, so the reads grew with the age of an install. They
  now use two new indexes, listed under Breaking changes. A scrape of `/metrics` still reads one small index entry for
  each Run that ended, so its cost still grows with the number of Runs, but more slowly.
- **Postgres ends a server's transaction that was left open for 5 minutes**, for example by a server that was cut off, so its
  locks no longer stay until TCP gives up. The server sets `idle_in_transaction_session_timeout` on the connections of its main pool.
  See [Transactions left open](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#transactions-left-open).
- **Every change to an org's settings is in its security event log**, also one that asks for no passkey: revoking
  an API token, killing, uninstalling or suspending a plugin, removing or yanking a library, stopping trust in a
  library source, and making protection rules stricter. Before, only changes confirmed with a passkey were. A
  change that changes nothing, such as saving an Environment as it is, leaves no event and no longer counts as an
  update. A development server with login on and no passkeys (`SCARAB_DEV_INSECURE=1`) keeps the log too.
  See [The security event log](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#the-security-event-log).
- **A confirmed change that then failed reads Failed in the event log**, with its HTTP status, not Completed.
- **Turning loopback redirects off no longer answers 500 when its event cannot be recorded.** Turning them on is
  refused then, and nothing changes.
- **Saving a cloud identity no longer writes over a change someone else made since you opened it.** The web UI's Save is
  refused then, and says to reload. An API client gets the same check when it sends the identity's new `etag` field as
  `If-Match` on the PUT: 412 when the identity changed. Without the header the PUT works as before.
- **Registering a webhook that Forgejo made but Scarab could not record is in the security event log**, with the HTTP status
  of the answer, 400. The webhook starts Runs from then on, and the log had nothing about who made it.

## [0.32.1] - 2026-12-27

### Enhancement

- **You can check the Data Depot while expiry is on.** Set `depotVerify.withExpiryOn` to true together with
  `depotVerify.enabled`. Without it the chart still refuses the check with `retention.depotExpiry: on`. The last lines
  of `depot verify` then no longer tell you to set `on`, and after damage they tell you to set `report`.
  See [Before you set `on`](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#before-you-set-on).
- **The server logs `cas gc pass complete` at the end of every CAS GC pass**, with how long it took. It did so only
  when the pass deleted something, so a finished pass looked like one that still ran.

### Bug Fixes

- **The CAS GC no longer reports data loss for a snapshot that expired while it ran.** With
  `retention.depotExpiry: on`, a snapshot deleted during a long pass was logged as `reachable blob MISSING` or
  `inner tree missing under a live parent`, and counted in `scarab_cas_gc_cold_residue`. A missing object that a
  living snapshot holds too is then reported by the next pass.
- **The CAS GC waits for a Data Depot that does not answer**, up to 5 minutes, before it gives up. An upgrade that
  restarted both ended the first pass with `workspace service unreachable`.
- **The CAS GC no longer clears a stored output that came back while it ran.** It read a root as missing and dropped
  the reference at the end of the walk, also when a newer Run had stored the same content since then.

## [0.32.0] - 2026-12-27

### Breaking changes

- **The first start builds an index on the `outbox` table**, without blocking writes. It holds refused Runs only, so it
  is small, but Postgres reads the whole table once to build it. To build it before the upgrade:
  `CREATE INDEX CONCURRENTLY outbox_refusal_sha_idx ON outbox ((payload->>'sha')) WHERE kind = 'refusal_status';`
- **The first start adds a table for the idempotency keys of API tokens.** It locks `api_tokens` for a moment and waits
  at most 5 s for that; on a busy database the start fails and the Pod's restart tries again. While an upgrade is under
  way, a server of the old version ignores the key of a token request, also when it runs one that waited for a passkey
  confirmation. A mint sent again can then leave a second token: look at your list.
- **To roll back to 0.31**, scale the servers to zero, back up the database and run `rollback/0176_revert.sql`, then
  `rollback/0175_revert.sql`.

### Enhancement

- **Minting an API token twice by accident leaves one token.** Send an `Idempotency-Key` with the request. When the
  answer is lost, the same request with the same key gives the token a new value, and the lost one stops working. A
  token that was used, revoked or has expired since is left as it is, and the answer says so. The web UI sends a key.
  See [When the answer to a mint is lost](https://thulasi-ram.github.io/scarab-ci/usage/api-tokens/#when-the-answer-to-a-mint-is-lost).
- **Claude can start a Run again after a lost answer without starting it twice**, with a current commit of the MCP
  plugin. See [MCP plugin](https://thulasi-ram.github.io/scarab-ci/usage/mcp-plugin/).

### Bug Fixes

- **A refused Run stays visible on its commit.** When a pipeline had a Run on a commit and another event on the same
  commit was refused, for example by a Policy, the Run's later `success` replaced the refusal's `failure`. The refusal
  now stays until a Run of the pipeline is started, rerun or retried on that commit. A refused Run of a fork's code no
  longer replaces the status of a Run of the repository's own code: it posts as `scarab/<pipeline> (fork)`. While an
  upgrade is under way, a server of the old version can still post in the old order.
  See [Commit statuses](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#commit-statuses).

## [0.31.1] - 2026-12-27

### Enhancement

- **The web UI opens in the Mono palette.** A browser where someone picked Emerald keeps it; Settings › Appearance
  changes it.

### Bug Fixes

- **Saving a Step's workspace no longer holds up the scheduler.** A server saved the workspaces and artifacts of
  finished Steps one after another inside its scheduler loop. On slow storage it started no new Step meanwhile, and a
  second server did not take over from a leader that had stopped until its own saves were done, which took more than a
  minute instead of the 30 s lease. Several saves that together took longer than `scarab.driverStallCutoffSecs`
  (60 s) were also stopped and started again. A server now does this beside the loop, for up to sixteen Steps at a
  time, eight of them being saved, and each Step has the limit to itself. Two artifact archives over 1 MiB are still
  not collected at once, because each is held in the server's memory; the second Step gives its place to others and is
  tried again.
- **Cancelling a Run no longer waits for its Steps to be saved.** The server saved the workspace of a Step that had
  just ended before it deleted the Pod.
- **A Step that finished in time is not failed for its `timeout:`** while the server still saves its workspace,
  or while it waits for its turn to be saved.
- **A Step's forge token ends when its process exits**, not when its workspace is saved.
- **A long Environment description no longer pushes the other columns out of the table** on Organization settings ›
  Environments. It is cut after two lines, and every row has the same height.

### Misc

- **CI fails on a clippy warning.** `just check clippy` runs the same check, and `just check all` includes it. The
  149 warnings the workspace had are fixed.

## [0.31.0] - 2026-12-26

### Breaking changes

- **A Run of a fork's code may name only placement profiles that choose nodes.** Until now the author of a fork's pull
  request could name any profile that is not `registry_auth_only` or `privileged_only`. A profile now stays open to
  forks only when each of its fields is on a list: node selection, tolerations, affinity, priority, resources, DNS,
  shutdown times, pull secrets, `emptyDir` and ConfigMap volumes, plain environment variables. Any other field closes
  it: a ServiceAccount, a Secret, a `securityContext`, a `runtimeClassName`, a label, most annotations, an init
  container, an NFS, CSI, `hostPath` or PersistentVolumeClaim volume, a misspelled key.
  **Before you upgrade**, look at each profile that pipelines of fork pull requests name. If one has a field outside
  the list and forks need it, set `allow_fork_code: true` on it in the same `helm upgrade`: 0.30 does not know the key,
  so you cannot set it earlier. After the upgrade the server logs at start which profiles without a mark are closed,
  and the field that closes each. `allow_fork_code: false` closes any other profile to forks, except the default one.
  In a profile that stays open, a fork can read a literal `env` value, and can pull and copy any image an
  `imagePullSecrets` reaches.
  The rule is checked when a Run is created. A fork's Run created before the upgrade, or by a 0.30 Pod during a
  `RollingUpdate`, keeps the profiles it was admitted with, also when it is approved or rerun later: cancel it if it
  must not run on one.
  See [Profiles in a Run of a fork's code](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#profiles-in-a-run-of-a-forks-code).
- **On a cluster that refuses a seccomp profile, or where OpenShift picks the user ids, change your values before you
  upgrade.** The chart's `podSecurityContext` now sets `seccompProfile: RuntimeDefault` and `runAsGroup: 65532`, and helm
  merges both into the `podSecurityContext` in your values. If the cluster refuses the profile, set
  `seccompProfile: null`; `Unconfined` is refused by the `baseline` Pod Security level. If you set `runAsUser` and
  `fsGroup` to null for OpenShift, set `runAsGroup` and `seccompProfile` to null too. If you set `runAsUser` and no
  `runAsGroup`, the Pods now run with group 65532: set `runAsGroup` if they need another.
- **The server refuses a few unusual RSA private keys that 0.30 took.** They are keys with a prime longer than half the
  modulus, with a private exponent as large as the modulus or larger, or with two equal primes. The server then stops at
  start with `block N is not an RSA private key`, where N is the key's place in the file. Keys made with
  `scarab-server identity keygen` are not affected. If your key was made by another tool, start the new version with it
  on a test install first; to replace it, make a new key and update what trusts the old one.
- **An API token that lists its operations needs two more for the bulk move.** One that lists `diagnosis.move.check`
  needs `diagnosis.moves.check` to check many Projects at once, and one that lists `diagnosis.repair` needs
  `diagnosis.moves.repair` to move them. The operations for a single Project are as before.
- **The first start builds an index on the `outbox` table.** The build reads the whole table twice and waits for
  transactions that were open before it. With `strategy.type: Recreate`, the chart's default, no server runs while it
  builds. With `RollingUpdate` the old servers go on meanwhile. The startup probe allows 30 minutes, then the Pod
  starts again and the build with it. If your table is large, build the index while 0.30 still runs, and the upgrade
  finds it:
  `CREATE INDEX CONCURRENTLY outbox_pending_kind_idx ON outbox (kind, id) WHERE dispatched_at IS NULL AND dead_lettered_at IS NULL;`
- **It also builds an index on the `runs` table**, in the same way. To build it while 0.30 still runs:
  `CREATE INDEX CONCURRENTLY runs_origin_sha_idx ON runs (origin_sha) WHERE origin_sha IS NOT NULL;`
- **And a unique index on `runs`, for the idempotency keys.** You cannot build this one ahead, since its column is new:
  `CREATE UNIQUE INDEX CONCURRENTLY runs_start_key_idx ON runs (start_key) WHERE start_key IS NOT NULL;`
  No Run has a key yet, so the index starts empty, but the build still reads the whole table and waits as the others do.
  If the index is ever missing or invalid, a start with a key is refused with 503 (`idempotency_unavailable`), which
  includes every start from `scarab run` and the web UI. The next server start builds it again.
- **With `strategy.type: RollingUpdate`, a commit can get the wrong Run's status until every server Pod is new.** The
  0.30 Pods still post whichever Run ended last. A wrong status they posted stays until a Run of that pipeline on the
  commit starts or is rerun, which follows the new rule, listed under Bug Fixes.
- **To roll back to 0.30**, scale the servers to zero, back up the database and run `rollback/0174_revert.sql`,
  `rollback/0173_revert.sql`, `rollback/0172_revert.sql`, `rollback/0171_revert.sql`, `rollback/0170_revert.sql`,
  `rollback/0169_revert.sql` and `rollback/0168_revert.sql`, in that order. 0173 drops every idempotency key: a request
  sent again with its key then starts a second Run. 0169 builds the old index on `outbox` again. 0168 drops the column
  that records the check lane of each step, so the lanes of existing steps are lost: after another upgrade, a failure in
  one of them fails its Run. It also deletes the statuses of lanes that wait to be posted, which 0.30 never posts. Take `allow_fork_code` and `only_for` out of the placement config too: a 0.30 server does
  not start with them. Every profile that is not `registry_auth_only` or `privileged_only` is then open to forks and to
  every Project again.

### Features

- **A start whose answer was lost can be sent again without starting a second Run.** Send an `Idempotency-Key`, such as
  `release-1.4`, with `POST /v1/repos/{org}/{repo}/dispatch` or `POST /v1/runs`. The same request with the same key is
  answered 200 with the Run the first one started, for as long as that Run exists, and 409
  (`idempotency_key_in_progress`, with `Retry-After`) while that Run is still being created. A Run that failed keeps its
  key: rerun it, or use another key. `scarab run` sends a key with every start, `--idempotency-key` or a random one, and
  tries up to three times when the answer is lost. It exits with 3, a new code, when the server may have started the Run
  and the command cannot tell. The Run form in the web UI sends a key too. With `strategy.type: RollingUpdate` this
  holds once every server Pod is new.
  See [Starting a Run once](https://thulasi-ram.github.io/scarab-ci/usage/runs/#starting-a-run-once).

- **An org admin moves every Project of a connection to another one with one passkey.** Before, each Project needed its
  own. Settings › Repairs › **Move Projects** checks each Project on the forge and lists which can move; the passkey
  covers the Projects it lists, with their repository ids, and no other. Each moves or is refused on its own. A
  server replica runs one check of an org at a time and answers a second one with 409.
  See [Moving every Project of a connection](https://thulasi-ram.github.io/scarab-ci/usage/repairs/#moving-every-project-of-a-connection).

- **A pipeline can post more than one commit status.** A step with `check_lane: security` counts toward
  `scarab/<pipeline>/security` instead of the Run's status, so your branch protection rule decides whether a merge needs
  it. Its failure, whatever the cause, fails that lane and not the Run. The Run page shows each lane beside the Run's
  status, and a follow-up pipeline reads them as `event.check_lanes`. A `deploy: true` step cannot need a step of a lane:
  it would deploy after that step failed. A follow-up pipeline that deploys when `event.status` is `succeeded` also runs
  after a lane failed: let it read `event.check_lanes` too. Finish the server upgrade before a pipeline uses the key: a
  0.30 server refuses the pipeline, or fails a Run already started when a lane's step fails.
  See [Check lanes](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#check-lanes-check_lane).

- **A placement profile can be limited to some Orgs and Projects.** With
  `only_for: { orgs: [acme], projects: [globex/render] }` on a profile, a Run of another Project whose step names it is
  refused, and each launch checks it again. A step of a fork's code may not name such a profile either, unless it also has
  `allow_fork_code: true`. Finish the upgrade before you add the key: a 0.30 server does not start with it.
  With `strategy.type: RollingUpdate` the limit holds once every server Pod has restarted with the new config.
  See [Profiles for some Orgs or Projects](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#profiles-for-some-orgs-or-projects).

- **A Rerun or a Retry whose answer was lost can be sent again without running twice.** `GET /v1/runs/{id}` answers
  `rerun_etag`. A Rerun, a Retry or an ask anyway that sends it as `If-Match` is accepted only while the Run was not
  changed since (a Rerun, a Retry, a cancel or another intervention), and otherwise gets 412. The web UI sends it.
  `scarab rerun` and `scarab retry` send it too, and try up to three times when the answer is lost. They exit with 3, a
  new code, when the server may have accepted the request and the command cannot tell. With `strategy.type: RollingUpdate` this holds once every
  server Pod is new. See [From the CLI](https://thulasi-ram.github.io/scarab-ci/usage/runs/#from-the-cli).

- **A cloud identity certificate names the repository.** Its subject has the Project's name as L and the forge's id of
  the repository as ST, so one AWS role can give each repository its own resources. The role's trust policy must still
  pin the identity id (CN), as two Orgs can each have a Project `web`, and the Environment id (OU). Projects' names
  then show in the cloud's records. With `strategy.type: RollingUpdate`, add a rule on the two fields once every
  server Pod is new.
  See [One role for many repositories](https://thulasi-ram.github.io/scarab-ci/usage/cloud-identities/#one-role-for-many-repositories).

### Enhancement

- **The server and Depot Pods run with a seccomp profile and their own group.** See Breaking changes for the clusters
  that need other values.

- **Messages the server gave up on no longer slow down its queue.** Scarab keeps them in the `outbox` table, and each
  look for work read all of them again. A new index holds the waiting messages only, by kind.

- **A Postgres `statement_timeout` no longer stops an upgrade.** The migrations and the index builds at start run
  without one. An index whose build was cut off is built again at the next start, also when it is missing.

### Bug Fixes

- **A step with one upstream step prefers the node that one ran on.** The placement setting `prefer_upstream_node` had
  no effect: the scheduler launched every step without the steps it needs. Its Pod now has the soft node affinity the
  setting describes. `prefer_upstream_node: false` turns it off.

- **A Rerun or Retry while the Run goes on no longer leaves a later step skipped or started too early.** When it landed
  while the scheduler was deciding on a step that waited for the rerun one, that decision still went through. The step
  stayed skipped in a green Run, was skipped as unchanged on the old output, or started before the rerun step finished.
  In a Run of a fork's code it could start before the new Fork Run approval. The scheduler now decides again.

- **A commit status no longer stays on an old state when the forge answers slowly.** With two server replicas, a
  finished or cancelled Run could keep a `pending` status on its commit, and a required check then blocked the merge
  for good. The same held for the status of a check lane. The server now reads the status again after it posts it, and
  posts again when it has changed.

- **A commit shows the status of the Run started last.** When a pipeline had several Runs on one commit, such as one for
  the push and one for the pull request, the commit showed whichever ended last. An older Run that failed late could
  block a merge the newer one had cleared, and an older one that passed late could hide a failure. The status is now that
  of the Run started, rerun or retried last. After a Rerun or a Retry it is `pending` at once, also while the Run still
  goes on. A Run of a fork's code never replaces the status of a Run of the repository's own code: beside one, it posts as
  `scarab/<pipeline> (fork)`. When a push fails `ci` and a fork's pull request on the same commit passes it, `scarab/ci`
  stays red and `scarab/ci (fork)` is green. A commit with only a fork's Runs shows them under `scarab/ci`, as before.
  A refused Run is outside this rule: when a fork's Run is refused, its failure posts as `scarab/ci`, also over the
  green of the repository's own Run on that commit.
  See [Commit statuses](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#commit-statuses).

- **A Run refused for what a step asks for gets a failed check.** When a push or a pull request started a pipeline with
  a step that may not have its privilege, its `k8s_overlay` or its placement profile, the webhook was answered with 502:
  the forge reported a failed delivery and the commit showed nothing. The Run is now listed as refused, with the step
  and the reason, and its commit status fails. A fork's pull request that names a profile closed to forks is refused
  the same way.

- **The next run of a concurrency group waits until the Pods of the run before it are gone.** A run that was
  cancelled, or that ended because its `budget:` or a step's `timeout:` ran out or a step's Pod was lost, gave up its
  place in the group at once, while a step's Pod could still be shutting down, so two deploys could overlap for that
  time. A run with `policy: queue` or `replace-waiting` now keeps its place until its step Pods are gone, and the next
  run usually starts seconds after that. Scarab stops checking after about five minutes. `cancel-in-progress` still
  starts the next run at once.
  See [Deploys](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#deploys-deploy-true).

### Tests

- `just test model` runs the Stateright models in `experiments/gate-model`. They now cover a Rerun that lands while the
  scheduler is admitting steps, a guarded-off step in a Run with no Fork Run approval gate, and two servers that post
  a check lane's status at once.
- **The fault tier cuts Postgres off.** `just test chaos rank3` drops every byte between Postgres and the servers, or
  Postgres and the Data Depot, for 45 s while a workspace drains. Every Run must still succeed, with no server or Depot
  restarted, and no server may fail its liveness check meanwhile.
- **Tests lose the answer to the writes of a Run.** They cut the connection as Postgres answers the first write, then
  the second, and so on, for a Run, a cancel and a workspace drain. Each must end as it does with nothing lost. They
  try each transaction's commit and each single insert, update or delete, and not the writes inside a query that starts
  with `WITH`.

## [0.30.0] - 2026-12-25

### Breaking changes

- **A step that uses `privileged`, or adds a capability beyond Docker's default set, runs only on a placement profile
  marked `privileged_only: true`.** Such a container may be able to read the Secrets of every Pod on its node. An
  install without such a profile refuses these steps from the first Run after the upgrade. A Rerun of an older Run fails
  at the step, and so does a Run in progress whose privileged step has not started yet. Before you upgrade, look for
  privilege grants in your Environments. If there are any, label and taint nodes for these steps and add the profile in
  the same `helm upgrade`: an older server does not start with it. With one such profile Scarab places the steps itself;
  with several, each step names one. A step placed by Scarab no longer gets the `default: true` profile, so put pull
  secrets and CA mounts that every step needs in the baseline. Add a new profile; do not mark one that other steps
  already use. Let Runs with a privileged step finish before the upgrade: a step that is already running when the server
  is replaced keeps its Pod where it is. An install that cannot set nodes apart can set
  `scarab.placement.allow_privileged_on_shared_nodes: true`, which leaves these steps where they ran before.
  See [Nodes for privileged steps](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#nodes-for-privileged-steps).
- **To roll back to 0.29**, scale the servers to zero, back up the database and run `rollback/0167_revert.sql`,
  then `rollback/0166_revert.sql`. They drop a column that records the forge's id of each Run's repository, and an
  index. No stored output changes. Take each profile marked `privileged_only` out of the placement config too: a 0.29
  server does not start with the mark. Its privileged steps then run beside other Pods again.
- **A Run is refused when a step would get one variable from two cloud identities**, or from an identity and its own
  `env:` or a secret it reads as a variable. Until now only the launch refused it, so a Run that worked because the step
  was skipped (by its `skip_when`, by a rejected gate or because a step before it failed) is refused now. Split the
  step, or give one identity both permissions. A step that its `when:` leaves out is not checked, a Run of code from a
  fork is not refused for this, and a Rerun of an older Run is checked at its launch, as before.

### Features

- **A cloud identity token names the forge's id of the repository its Run was created from**, as the claim
  `scarab.repository_id`. A trust rule that pins it refuses a repository that was deleted and created again under the
  same name, and the new one's rule refuses a Rerun of the old one's Runs. Runs created before the upgrade carry no id:
  start a new Run. Pin the id together with the org and the Project, never alone.
  See [The repository id](https://thulasi-ram.github.io/scarab-ci/usage/cloud-identities/#the-repository-id).

### Enhancement

- **Two cloud identities that cannot be used in one step refuse the Run when it is created**, not at the step's launch,
  which can be 20 minutes later. The message names the step, both identities and the variable they both set. For a
  library's step it names the library's entries. The launch still refuses what changed after the Run was created, and
  now does so before it asks a plugin for a credential.
  See [Ask for it in a step](https://thulasi-ram.github.io/scarab-ci/usage/cloud-identities/#4-ask-for-it-in-a-step).
- **A repository's Settings has a menu**: General, Access, Secrets, Cloud identities and Policies, each at its own
  address. Secrets is no longer a tab of its own. Old links open the right section.
- **An Environment's page opens with what a deploy needs, in one sentence**, and lists its rules as rows: Approvers,
  Branches and tags, Wait and reason, Approval gate and Projects. Each is edited in place, and one Save sends them all.
  Durations are a number and a unit, not seconds. What you may not change is grey and says who may. The name,
  Duplicate and Delete are in the More menu.
  See [Manage an Environment](https://thulasi-ram.github.io/scarab-ci/usage/environments/#manage-an-environment).
- **The organization's settings are in four groups**: Code, People, Deploys and Guardrails. The menu counts the open
  repairs. Lists show one line per item, the button that adds one is beside the page title, and grey text is darker.
- **A plugin's page has tabs**: Overview, Connections and Journal. **Trusted library sources are one list**, on the
  org's Libraries page, and a repository's Policies show it read-only. A policy's Save sits in a bar that shows once
  there is something to save. API tokens sort from the column headers.
- **An Environment's page lists its cloud identities**, for org admins. The form for a new one always shows the
  Environment, and says so when there is none or the list cannot be read. Someone who may not read a repository's
  secrets or cloud identities now reads who can, in place of an error and a New button.
- **The web UI and the docs call the `viewer` role Reader and the `member` role Writer.** The API, the CLI, API tokens
  and `config export` keep `viewer` and `member`.
- **The Data Depot stores a directory once per Run.** Each Step stored every directory of its output again, also those
  an earlier Step of the Run had stored, and such copies can be most of the Depot's largest table. A Step now stores
  the directories that changed and keeps the packs of the earlier Steps that it uses, as it did for files. Outputs
  stored before the upgrade stay as they are and leave when they expire. A pack that is damaged in the bucket now takes
  down each Step of its Run that uses it; `depot verify` names them all. As with files, a Rerun of a Step does not store
  a damaged directory again.
- **A step's page names the privileged-only placement profile** a privileged step is placed by, or says that it runs on
  shared nodes. The API has both on the step, as `privileged_placement` and `privileged_on_shared_nodes`.
- **The server warns at start when its placement config lets other Pods onto the nodes of a privileged-only profile**,
  and when a baseline or a profile that is not privileged-only opens a way to other Pods' Secrets by itself: a
  container with `privileged` or a capability beyond Docker's default set, `hostPID`, or a `hostPath` volume that
  contains or lies in `/var/lib/kubelet`. Any step that gets it, a fork pull request's included, needs no privilege
  grant for that.
- **The chart refuses a placement profile with a key the server does not know**, such as `privilegedOnly`, or with a
  `default`, `registry_auth_only` or `privileged_only` that is neither `true` nor `false`. The server does not start
  with either.

### Bug Fixes

- A repository's secrets and cloud identities say so when they could not be loaded. The message was there and never
  showed.

### Tests

- `just test e2e` deletes finished step Pods before each pass, when a mode's database says their Run has ended. On
  kind, a finished Pod's network policies could be applied to a new Pod with the same address.

### Dependency

- The end-to-end tests run Argo CD plugin 0.3.1, whose gate says on the Run why Argo CD could not be read.

## [0.29.1] - 2026-12-24

### Enhancement

- **`depot verify` says how long the rest takes.** Its progress lines give the records a minute and the time left at
  that speed, and so do those of `depot repair-records --mode exact`. The first line counted only the bytes to read,
  and now calls that time a minimum.

### Bug Fixes

- **`depot verify` and `depot repair-records --mode exact` took hours on an install whose outputs name many
  files.** With more than 200,000 of them the check forgot what it had read of directories, and looked up every stored
  copy of each one again, for every output. It now keeps 192 MB of that, drops the part it did not use lately, and
  reads a directory again from the pack it already found good. What it finds is the same.

## [0.29.0] - 2026-12-24

### Breaking changes

- **To roll back to 0.28**, scale the servers to zero, back up the database and run `rollback/0165_revert.sql`,
  then `rollback/0164_revert.sql`. The second deletes the list of Environment maintainers. The rules they wrote
  stay. If you ran `depot repair-records`, 0.28 expires the same outputs as this version.
- **Servers of 0.28 do not know maintainers.** If someone lost their role or left the org while old and new servers
  ran together, or if an old server took an Environment over for the Helm chart or gave it back, check
  **Maintainers** on the Environment's page: grants that should have ended there can still count.
- **To hand the last forge connection back to the UI, write `scarab.connections: []`.** Removing the key no
  longer does it. Values without the key, as in a `helm upgrade` that forgot a `-f` file, now change nothing:
  the connections stay managed by configuration, and the server's log names them and says how to release them.
  Before, such an upgrade released every connection the chart owned. Without the chart, the same holds for
  `SCARAB_CONNECTIONS` and a file that is empty or has no `connections:`.

### Features

- **Let someone change one Environment's rules without making them an org admin.** An org admin adds them under
  **Maintainers** on the Environment's page. They can change who approves and the other protection rules there,
  and nothing else. Each change asks for their passkey and is in the org's security log. A maintainer can name
  themselves an approver, so add only people you trust with the Environment.
  See [Maintainers](https://thulasi-ram.github.io/scarab-ci/usage/environments/#maintainers).
- **Check the stored Step outputs before the Data Depot deletes any.** `scarab-server depot verify` reads them
  back, compares their hashes, and names each file that would have no good copy left once
  `retention.depotExpiry` is `on`, with its Run, Step and pack. It writes nothing, says first how much it will
  read, and can be limited, slowed down and continued. The chart runs it as a Job with its own memory limit:
  `depotVerify.enabled`, off by default. You can set it in the upgrade itself: the check waits for the new
  server to migrate the database.
  See [Before you set `on`](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#before-you-set-on).
- **Get back the disk space that versions before 0.28.1 filled.** They stored for nearly every step output that it
  needs each earlier one, in the database table `depot_fence_borrows`. `scarab-server depot repair-records` is a
  repair to run once, after the upgrade, with one command that leaves nothing in your values. `--mode trim`
  removes the rows that only repeat others and gives the space back to the disk; what expires stays the same. It
  checks its result before it uses it, locks the table for a moment, and refuses when an older Scarab may be
  connected or the disk is too full. `--mode trim-report` changes nothing and prints the sizes now and after. For
  an install that changes only through git there is `depotRepairRecords.mode`, off by default. Both are temporary:
  a later release removes them. A database first made by 0.29.0 or later does not need them. It handles up to
  20,000 outputs.
  See [Space from before 0.28.1](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#space-from-before-0281).
- **Let the outputs that versions before 0.28.1 stored expire.** They held each other in a row, so a step that ran
  yesterday could hold the outputs of last month. `depot repair-records --mode exact` reads what each step
  published and records only which other outputs it really needs. `--mode exact-report` changes nothing and says
  how much could expire then, how much stays, and for what reason. `exact` writes in one transaction, without
  locking the table, and only for files whose content it has compared. `exact` needs `retention.depotExpiry` at
  `report` or `off`, so that nothing goes before you have looked.
  See [Letting outputs from before 0.28.1 expire](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#letting-outputs-from-before-0281-expire).
- **Delete old outputs in small steps, and with a way back.** `retention.depotExpiryBatch`
  (`SCARAB_DEPOT_EXPIRY_BATCH`) says how many stored outputs the server deletes every 5 minutes at most, 1 to 1000,
  100 by default. The docs say what to save before the first deletion and how to bring a Run back; that needs a
  bucket that keeps old versions.
  See [A way back for the first deletion](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#a-way-back-for-the-first-deletion).

### Enhancement

- **The chart refuses `retention.depotExpiry: on` together with `depotVerify.enabled` or a `depotRepairRecords.mode`.**
  Look at what they say, then set `on` and turn them off in another upgrade.
- **Scarab's Postgres sessions say which version opened them.** `application_name` is `scarab-server/<version>`,
  followed by your own `PGAPPNAME` if you set one.
- **A step that cannot start says why, on the step.** When the cloud refuses a step's cloud identity, or a secret it
  declares is not set, the step's Logs tab shows the reason while Scarab tries again and after it gives up, in place
  of "waiting for output" and "No log output". The step then ends failed, not cancelled. `GET /v1/runs/{id}` has
  the reason in the attempt's new `held_by` and in `failure_detail`. When a launch fails for any other cause, the step
  says that Scarab could not start it and tries again.
- **Errors of the cluster, the database, storage and the forge stay in the server's log.** They can name addresses,
  namespaces and buckets. People who can view a Run or a repository, and org admins, now read what failed and what
  to do, not the raw error. An operator finds it in the log of the server Pod. `/readyz` names the check that
  failed, without its error. A request that fails on the database now answers 500; some answered 400.
- **Scarab gives up on a refused step sooner, and only on that step.** When the cloud answers 401, 403 or 404, or a
  secret is not set, the step fails once 5 tries failed in a row (about two minutes) instead of 10. The Run's other
  steps, except those that need it, now run on instead of being cancelled, and the Run ends failed, not
  dead-lettered. See
  [When an exchange gives no credential](https://thulasi-ram.github.io/scarab-ci/usage/cloud-identities/#when-an-exchange-gives-no-credential).
- **A refused cloud identity says which setting is wrong.** On AWS a role that does not trust the identity, a
  missing profile and a missing trust anchor are all the same 403. A plugin can now tell Scarab which of the three
  it is, and the step says so and what to check. The cloud's own message is not on the page. The AWS plugin does this
  from 0.1.2 on; with an older one the step shows the 403 as before. See
  [When an exchange gives no credential](https://thulasi-ram.github.io/scarab-ci/usage/cloud-identities/#when-an-exchange-gives-no-credential).
- **The server's log has no more `failed with status 500` lines from `kube_client`.** They were errors that did not
  say which request failed. Scarab's own lines do. To see them again, name `kube_client` in `RUST_LOG`.

### Bug Fixes

- **The debug terminal takes your typing as soon as it opens.** Before, you had to click it first. Closing it puts
  the focus back on the button that opened it.

### Tests

- **`just test e2e` needs no Cloudflare tunnel.** The stack's Forgejo has an https address inside the cluster, with a
  certificate the recipe makes, so the run no longer waits for a public DNS name and Forgejo is no longer public.
- **`just test chaos` and `just test e2e` clean up in 30 seconds.** A step Pod that was cancelled just after it
  started could stay for 10 minutes.

## [0.28.1] - 2026-12-24

### Breaking changes

- **The Data Depot can delete old step outputs that it could not delete before.** On many installs nothing
  ever expired, because nearly every record held all the earlier ones. There the first deletion comes about
  one retention after this upgrade (`SCARAB_RETENTION_PACK_DAYS`, 14 days by default). To look first, set
  `retention.depotExpiry: report` in the same upgrade, read the hourly line in the server's log, and set `on`
  when you agree with it.
  See [Upgrading to 0.28.1](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#upgrading-to-0281).
- **A rollback to 0.28.0 turns deletion on again.** It ignores `retention.depotExpiry`, so `report` and `off`
  no longer hold. If you rely on them, raise `SCARAB_RETENTION_PACK_DAYS` before you roll back. There is no
  migration to revert.

### Features

- **See what the Data Depot would delete before it does.** `retention.depotExpiry` (`SCARAB_DEPOT_EXPIRY`)
  is `on`, `report` or `off`. `on` is the default and what earlier versions did. `report` deletes nothing and
  logs once an hour how many stored Step outputs are past their retention and how many of them could go
  now, with their packs and bytes. The chart and the server refuse another word.
  See [What the Data Depot keeps](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#what-the-data-depot-keeps).

### Bug Fixes

- **The table `depot_fence_borrows` no longer grows with the square of the number of Steps.** Each Step's
  record borrowed from every earlier Step that had stored any of the same content, and nearly all of them
  store the empty directory. A record now borrows only what its own packs lack, from one Step for each file.
  Rows that are already there stay until their records expire, which can take weeks: the old records hold each
  other, so often one goes every 5 minutes. Postgres keeps the freed space for new rows, so the database's
  files do not get smaller (git-bug d34026b).
- **The Data Depot reads another copy when one is missing, cut short or corrupt.** Before, the read failed although
  another pack held the same content. The log names the bad pack once an hour, and
  `scarab_workspace_pack_copy_bad_total` counts it.
- **A Rerun of an old Run runs the Steps whose output has expired again.** While the Data Depot still had the
  output's top directory cached, the Rerun took the output for whole, and the Step failed at its inputs at
  every try. A Step whose inputs did not change now runs again when its output has expired and a Step behind it
  takes its workspace. Before, it was skipped, and the Step behind it failed. A Step marked `deploy: true` does
  not run again for this reason: a Step that needs its expired workspace fails before it starts and names the
  Step whose workspace is missing. A Rerun or Retry started on that failed Step does run the deploy again,
  behind its gates, and the confirmation lists it.
  A deploy whose inputs changed runs, as before. A Step that deploys without the mark, and hands its workspace
  to a later Step, does run again: mark it `deploy: true`.
  See [Rerunning an old Run](https://thulasi-ram.github.io/scarab-ci/usage/runs/#rerunning-an-old-run).
  Outputs that expired under an earlier version are not marked: rerun the Step that made them.
- **One stored output that cannot be deleted no longer holds up the others.** The expiry pass goes on and
  reports the error, and ends after 5 such outputs. `scarab_depot_expiry_lock_busy_total` counts the passes that
  found another session at work.
- **A Step whose output has both an empty directory and a file that says `[]` can store it** after the Data
  Depot restarted during its upload. The Depot refused it at every retry.

## [0.28.0] - 2026-12-24

### Breaking changes

- **To roll back to 0.27**, scale the servers to zero, back up the database and run
  `rollback/0163_revert.sql`, then `rollback/0162_revert.sql`. Readable addresses of plugin endpoints are
  deleted, and apps connected through one have to be connected again at the long address. Environments and
  Policies that came from the Helm values keep their settings, and admins can then edit them in the UI. On
  the next upgrade each needs `take_over: true` in the values. An approver from the values who was not found
  yet stays in the Environment's list as an entry nobody can meet: replace it by hand.
- **Upgrade first and add `scarab.orgSettings` after**, if you upgrade with `RollingUpdate` or want the entries
  from `scarab config export --chart`. A 0.27 replica that still runs lets an admin edit an Environment or a
  Policy that the chart owns, and a 0.27 server cannot give the export.
- **`scarab.connections` and `scarab.orgSettings` must be a list, or left unset.** Any other value, such as
  `{}`, `""` or `false`, now fails the chart's render.

### Features

- **Set Environments and Policies in the Helm values**, under `scarab.orgSettings`. The server applies them
  at its start, all or none, and they are read-only in the UI and the API. An item that already exists in
  the UI stops the start until its entry says `take_over: true`. An approver who is not known yet, or is not
  a member of the org, holds the gate until an admin creates the group or confirms the person; once the item
  leaves the values, that no longer works and the entry has to be replaced by hand. `orgSettings: []` gives
  every item back to the UI, and values without the key change nothing. Each change is in the org's security
  log.
  See [Org settings from the Helm chart](https://thulasi-ram.github.io/scarab-ci/usage/org-settings-from-helm/).
- **`helm upgrade` stops before the old servers do** when the new server would refuse `scarab.orgSettings` or
  `scarab.connections`. A hook Job of the new image compares them with the database and names each item that
  is in the way. It runs when `scarab.orgSettings` has an entry; `configCheck.enabled: false` turns it off.
  It also fails when it cannot reach the database, so a NetworkPolicy in front of Postgres has to admit its
  Pod, which has the label `app.kubernetes.io/name: scarab-config-check`.
  `scarab-server config check` runs the same comparison. See
  [The check before an upgrade](https://thulasi-ram.github.io/scarab-ci/usage/org-settings-from-helm/#the-check-before-an-upgrade).
- **`scarab config export <org> --chart` prints Environments and Policies as Helm values**, each with
  `take_over: true`, to move them from the UI to the chart without a change. See
  [For the Helm chart](https://thulasi-ram.github.io/scarab-ci/usage/config-export/#for-the-helm-chart).
- **Give a plugin's endpoint a readable address** that stays when you replace the plugin, such as
  `https://scarab.example.com/v1/plugins/acme/mcp`. An org admin sets it on the plugin's page, and can later
  point it at another installation. Everybody connected through it then authorizes again: the new plugin gets
  nothing that was granted to the old one. After the upgrade, wait until every server replica runs the new
  version before you set the first address. See
  [A readable address](https://thulasi-ram.github.io/scarab-ci/usage/connected-apps/#a-readable-address).

### Enhancement

- **The page where you connect an app starts with a warning**: only continue if you started this yourself.
- **Pin repositories on the dashboard.** Pinned ones have a row of their own, and the recently visited ones
  keep their place while you are on the page.
- **The Run header shows its facts in one row**: the trigger, commit, author and start time. **Copy run ID**
  is in the ⋯ menu.
- **The Run page speaks of Policies only when one blocked something.** Every decision is under **Policy
  decisions** in the ⋯ menu.
- **`scarab config export` marks what the Helm chart owns** with `managed_by_chart: true`.
- **The pipeline and the headline on the Run page are a step larger.**
- **A panel heading with a button has the same space on every side.**

### Bug Fixes

- **A grant of a connected app belongs to one plugin installation.** Uninstalling a plugin now ends its
  connections in the same transaction, also while the OAuth server is off.
- **A quote or a line break in the path of a plugin endpoint no longer changes the 401 challenge.** The URL in
  it is percent-encoded.
- **The Run page shows the author of every Run**, not only of one that a person or the API started.
- **A debug terminal asks for your passkey before it opens.** Before, the terminal covered the question and
  seemed to wait forever.
- **"New run with these inputs" starts at the branch or tag again**, not at a bare commit that got no secrets
  or was refused by an Environment. This holds for a pull request that is not from a fork, a tag push and a
  release.
- **`scarab config export` includes the Policies of a repository that is no longer connected.** It named them
  as left out, though they apply again when the repository is connected again. The server lists the Policies
  of every Project at `GET /v1/orgs/{org}/project-policies`; from an older server the export is incomplete
  and says so (git-bug 07e405d).
- **`scarab.connections` is written whole or not at all.** A connection that clashed with one from the UI
  stopped the start after the entries before it were written. The log now names every clash
  (git-bug 1231d53).
- **The Data Depot's Pod no longer names `AWS_REGION`** from the Secret, which kept EKS from setting it. The
  Depot takes its region from `SCARAB_S3_REGION` (git-bug ef5a57e).
- **Depot expiry no longer takes seconds to find nothing** while many old records are still borrowed.
- **The cloud identity dialog fits a laptop screen**, and its note no longer touches the edges.
- **A Copy button says "copied" only when it copied.** A browser gives no clipboard to a page on plain HTTP. The
  JWKS and the CA bundle are then shown, to select.

### Documentation

- **A cloud's trust rule needs only the identity id for an identity at an Environment's scope.** At Org or
  Project scope it must pin the Environment id too. See
  [What the trust rule pins](https://thulasi-ram.github.io/scarab-ci/usage/cloud-identities/#what-the-trust-rule-pins).

## [0.27.0] - 2026-12-23

### Breaking changes

- **Upgrade every server before you install or trust a library, or limit a cloud identity.** A 0.26
  server does not check a library's repository id and ignores an identity's limit.
- **To roll back to 0.26**, first take the limit off every cloud identity that has one, or delete it: the
  0159 script stops while one is left, because an older server would give it to any step. Then scale the
  servers to zero, back up the database and run these scripts in `rollback/`, in this order: 0161, 0160,
  0159, 0158 (`<n>_revert.sql`). The 0158 script deletes the grants and identity choices that belong to
  another repository than the installed version of the same source; an org admin gives those again. The
  others stay. Put back a library that requires Scarab 0.27.0 before you roll back.
- **A Run is refused when a secret that an installed library requires is not set.** Before, the Run
  started and the step failed at its launch. This is for libraries with a `permissions:` list. It
  counts a step that a `skip_when` might skip later. Libraries without a list, `file:` libraries
  and a Pipeline's own steps do not change.
- **A fetch of a library can be refused because the forge gave no repository id**, when the org has an
  installed library, a grant or a cloud identity choice from that repository. Each fetch asks the forge
  one more question. Without credentials github.com answers 60 an hour for each address: try again when
  the limit resets, or, for one of the org's own repositories, pick a connection of the org. For a
  repository that was renamed, use its new name.
- **`PUT /v1/orgs/{org}/cloud-identities/{id}` needs `only_library` when the identity has a limit**: the
  library, or `null` to remove the limit. For an identity with none, nothing changes.
- **The Data Depot no longer gets every key of `secrets.existingSecret`, nor every `scarab.extraEnv`
  entry.** If its AWS client needs a key that is not in the chart's list, name it in
  `workspace.extraSecretKeys` before you upgrade, or the Depot can fail to start. A Depot setting kept in
  that Secret (`SCARAB_CAS_CONCURRENCY`, `SCARAB_DEPOT_BLOB_AUTHZ`, `RUST_LOG`) falls back to the chart's
  value or the default; for blob reads that is `enforce`, the strictest. The list, and which
  `scarab.extraEnv` entries still reach the Depot, are in
  [Upgrading from 0.26](https://github.com/thulasi-ram/scarab-ci/blob/main/deploy/helm/scarab/README.md#upgrading-from-026-what-the-data-depots-pod-gets)
  in the chart's README.

### Security

- **The Data Depot's Pod holds only its own secrets.** It got the server's whole Secret: the master keys,
  the webhook, results and gate secrets, login client secrets and the GitHub App key. It now gets the
  database URL, the workspace token secret and the object store keys, and it ignores any other `SCARAB_*`
  setting. A half-set login provider no longer stops it, and a change to a server setting no longer
  restarts it. Its database URL is still the server's, with rights on every table (git-bug 9615349).
- **What an org gives a library belongs to the repository, by the forge's id.** Grants and cloud identity
  choices were kept by the repository's name. A new repository that took over a name that was given up
  had them too, once an admin installed its version. It now starts with none, and the upgrade must accept
  every entry of its permissions list. Grants given before keep working: the next fetch saves the id on
  them, and nobody approves again unless the repository was created after the grant was given, or the
  forge does not say when. The id
  cannot tell that a name was taken over before that first fetch by a repository older than the grant,
  nor that a repository changed owners
  ([what the id does not detect](https://thulasi-ram.github.io/scarab-ci/usage/libraries/#what-the-id-does-not-detect);
  git-bug 221ee73).

### Features

- **A cloud identity can be limited to one library.** Only steps that the installed library wrote get it.
  Scarab checks this when it creates the Run, when the step starts and at each renewal. A library step
  that runs the repository's scripts or builds its Dockerfile still runs the author's code with the
  identity. See
  [Limit an identity to one library](https://thulasi-ram.github.io/scarab-ci/usage/cloud-identities/#limit-an-identity-to-one-library)
  (git-bug 488444c).
- **A library can list a secret as optional** (`optional: true`, with `requires: { scarab: ">=0.27.0" }`).
  When it is not set, the step runs without it and the Run page says so. See
  [When something is missing](https://thulasi-ram.github.io/scarab-ci/usage/libraries/#when-something-is-missing)
  (git-bug b321f04).
- **`scarab config export <org>` prints an org's settings as YAML**, to keep in git and compare:
  Environments, policies, groups, libraries, cloud identities, plugins and the names of secrets. It reads
  what the caller may read, and lists what it could not. There is no import. See
  [Exporting an org's settings](https://thulasi-ram.github.io/scarab-ci/usage/config-export/)
  (git-bug 6eab080).

### Bug Fixes

- **Looking for expired Depot packs no longer reads every drain record.** Every five minutes the server
  read the JSON of each record, even with nothing to expire: 1.4 to 4 s with 60,000 records, and under
  1 ms now. The Depot's sweep of error records, every two minutes, did the same and went from 1.7 s to
  0.04 s. Two small indexes are built at the first start while drains go on (git-bug 06f4c08).
- **Servers that start together no longer fail with `deadlock detected`** when an upgrade builds an index.
  The ones that waited for the migrations blocked the build. A 0.26 server that starts during the build
  still does
  ([Upgrading from 0.26](https://github.com/thulasi-ram/scarab-ci/blob/main/deploy/helm/scarab/README.md#upgrading-from-026-what-the-data-depots-pod-gets)).

## [0.26.1] - 2026-12-23

### Bug Fixes

- **Steps no longer lose DNS at random on an IPv4 EKS cluster** (new in 0.26.0). The NetworkPolicy
  that closes the node metadata service had an IPv6 `except`. AWS's network policy agent (v1.2.7,
  for one; v1.6.0 has a fix) skips an IPv6 rule on an IPv4 cluster but not its `except`, stops
  partway, and leaves out some of the addresses the policy allows. A step then fails with
  `Could not resolve host`, for example. The policy now has no IPv6 `except` on any cluster: it
  lists the IPv6 ranges around the closed addresses, 136 of them by default. It closes what it
  closed before and nothing more.
  - To stay on 0.26.0 for now, list the IPv4 addresses alone, which leaves the IPv6 ones open:
    `scarab.nodeMetadata.addresses: [169.254.169.254/32, 169.254.170.2/32, 169.254.170.23/32]`.
    With EKS Pod Identity, leave out `169.254.170.23/32` too.
  - When you upgrade, take that list out. **With EKS Pod Identity, keep a list** without the agent's
    two addresses: `[169.254.169.254/32, fd00:ec2::254/128, 169.254.170.2/32]`. The default list
    closes the agent, and placement profiles that get their role from it lose it.
  - Three kinds of IPv6 entry in `scarab.nodeMetadata.addresses` now stop the render: one that is
    not a CIDR; an IPv4 address written as IPv6 (`::ffff:169.254.169.254/128`), which you list as
    IPv4; and one longer than `/112` whose address has no group of zeros, for which you list the
    `/112` that holds it.
- The server's startup check of BuildKit's process sandbox works with the chart's admission policy
  on, which is the default. The policy refused the Pod the check asks about, so the check logged
  that it could not tell. Builds were not affected.

### Dependency

- **The clone library is pinned at version 0.1.1**, in the tests and the kind stack. An org gets
  that version by upgrading its own installation; it needs nothing new from the server. When a
  checkout fails, it now says why: exit code 86 (`SourceUnavailable`) only when the forge answered
  that it does not have the commit, and 89 when the forge could not be reached or refused the login.
  It used to report a DNS failure as a missing commit. It tries an unreachable forge four times.
- **The build library is pinned at version 0.4.0**, in the tests and the kind stack. An org gets
  that version by upgrading its own installation, once every server runs 0.26.0. It lists the
  permissions it asks for: the build sandbox and, each optional, the registry credential, the forge
  credentials and a cloud identity `registry`. With an identity chosen for `registry`, a push to a
  private Amazon ECR registry logs in with it and needs no stored login and no placement profile;
  this needs the AWS plugin and has not been run against AWS. The push step runs
  `ghcr.io/scarab-ci/image-push` in place of crane's image from `gcr.io`. See
  [Install Scarab's build library](https://thulasi-ram.github.io/scarab-ci/usage/libraries/#install-scarabs-build-library).

## [0.26.0] - 2026-12-23

### Breaking changes

Scarab now reads YAML with serde-saphyr instead of serde_yaml (see Dependency). This applies to
Pipeline and library files, Policies, plugin manifests, and the server's YAML config
(`SCARAB_CONNECTIONS`, `SCARAB_OAUTH_PROVIDERS`, the placement and retention files). A few
files mean something different or are refused. Check yours with `scarab validate` before you
upgrade:

- `scarab validate` does not read the libraries installed in an Org (`lib:` targets), and a server
  before 0.26.0 reads them with the old reader. One that the new reader refuses fails every
  Pipeline that invokes it, before a Run starts. After the upgrade, run
  `scarab validate <file> --server <url> --org <org> --project <project>` on a Pipeline that invokes
  each library. Correct the ones it names and install them again.
- An empty value, `~` or `null` where text is expected is refused. It used to be read as the
  text `""`, `"~"` or `"null"`. Quote the value you mean:
  `with: { tag: }` becomes `with: { tag: "" }`, and `command: [sh, ~]` becomes
  `command: [sh, "~"]`.
- `~` or `null` where a list, a map or a block of settings is expected now reads as empty
  instead of being refused: `env: ~` is the same as leaving `env` out.
- A quoted number or `true`/`false` is accepted where a number or a boolean is expected:
  `timeout: "300"` is 300 and `privileged: "true"` is true. Both were refused.
- A key written twice in one mapping is refused, at any depth. The last one used to win without
  a word for maps such as `with:`, `on:`, a matrix or a `nodeSelector`:
  ```yaml
  with:
    tag: v1
    tag: v2   # refused now: "duplicate mapping key: tag"
  ```
  Delete the one you do not mean.
- Where a value has no fixed type (an interface input's `default:`, the placement `baseline`,
  any value in a Policy), `012` is the number 12.0 (a float), `1_000` is 1000, `0X1F` is 31, and
  `.inf` and `.nan` are the text `".inf"` and `".nan"`. Write `"012"` to keep the text. A Policy
  still refuses `.inf` and `.nan`. `true`, `false` and `null` are read in any letter case
  (`tRUE`, `nULL`); they used to be text unless written all lower case, capitalised or all upper
  case.
- Mappings and sequences may nest 64 levels, down from 128. A file that uses 100 or more
  aliases (`*name`) at more than 10 per anchor (`&name`) is refused, and so is one whose aliases
  repeat more text than four times the file's size (at least 1 MiB). Use fewer aliases or write
  the values out.
- A tag other than `!!str` on a value written into a text field is refused:
  `name: !!int "5"` becomes `name: "5"`.
- More than 32 comment lines in a row between a key and the first entry of the block under it
  are refused (`too many consecutive comments before resolving collection entry`):
  ```yaml
  steps:
    # ... 33 or more comment lines ...
    - id: build
  ```
  Move the comments above the key, or between two entries. The same comments between two
  sibling keys, at the top of the file or after a plain value are fine.
- A tab right after a colon (`image:<tab>alpine`) is refused. Use a space.
- A `|` or `>` block that ends the file without a final newline now ends with one: `run: |`
  followed by `echo hi` at the end of the file reads as `"echo hi\n"`, not `"echo hi"`. A
  Policy saved from the web UI stores its last block text with the newline.
- A flow list or map that goes on to a line at or left of its key's indentation is refused:
  ```yaml
  needs: [build,
  test]       # refused; indent the second line past `needs`
  ```
- A carriage return that is not followed by a line feed (old Mac line endings) is refused in
  every YAML file. Policies already refused it. Save the file with `\n` or `\r\n` line endings.
- A raw U+0085 (NEL) or U+2028 (line separator) is text, not a line break. A byte-order mark
  right after `---` is refused. A plain value at the top of a file that a comment line splits
  (`a`, `# c`, `b`) keeps only `a`.
- Error messages change wording. They still name the field and the line, as in
  `steps[0].env: unexpected event: expected sequence start at line 8, column 10`.
- The Data Depot answers 411 Length Required to a blob PUT that has no `Content-Length`.
  `scarab-wsfetch` has sent the length on every blob PUT since 0.25.0, and the chart runs the
  wsfetch image with the server's own tag unless `workspace.fetcherImage` is set. A Step that
  still runs an older wsfetch fails its drain, so upgrade from 0.25.x, or let the Runs in flight
  finish before you upgrade from an older release. If you pin `workspace.fetcherImage`, pin
  0.25.0 or later (git-bug 2edc898).
- **Upgrade the servers first, then the Data Depot** (git-bug 0543d7c). Migrations 0153 and 0154
  record which Org stored each pack, and only a server runs them. Until one has, a new Depot
  answers 500 to a Step's save (its drain) and restores no Cache; Steps still fetch their inputs.
  The chart gives both the same image, so one `helm upgrade` starts both. A refused drain is
  repeated, and fails its Attempt only after 5 minutes of failures.
  - While 0153 runs, everything that asks the Depot's pack table waits: drains, Cache restores
    and expiry. It adds one column, so the wait is short. While 0154 fills the column in, a drain
    that reuses content stored earlier can wait, and so can expiry. 0154 writes one row per pack:
    about 2 seconds for 90,000 packs on a laptop. Each gives up after 5 seconds without its lock;
    the server then stops, and the migration runs again when Kubernetes restarts it.
  - During the roll, a Depot replica that still runs 0.25 stores content without its Org. Other
    Runs upload that content once more, and a Cache saved through that replica is a miss.
  - To roll back to 0.25.0, scale the servers and the Data Depot to zero, back up the database,
    and run these scripts in `rollback/`, in this order: 0157, 0156, 0155, 0154, 0153
    (`<n>_revert.sql`). Then install 0.25.0, which shares stored content across Orgs again.
- **A Cache saved before the upgrade is a miss** until a Run saves it again, unless the Org also
  published all of it as Step outputs. A Run that only restores it, such as a pull request that
  reads `main`'s Cache, does not repair it (git-bug 0543d7c).
- **The Data Depot's volume must keep extended attributes (`user.*`).** The Depot records in them
  which Org stored a file. Block and local volumes formatted ext4 or xfs usually keep them; NFS
  and EFS usually do not. Without them, a Cache restore is a miss unless the Org also published
  all of that Cache, and every drain uploads its cache directories again. The Depot checks when it
  starts and logs `the warm volume does not keep extended attributes`. See
  [The Data Depot's volume](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#the-data-depots-volume)
  (git-bug 0543d7c).
- **The Data Depot refuses a Step's read of a stored file outside the Step's own inputs and
  Caches** (git-bug 0543d7c). `workspace.blobAuthz` (`SCARAB_DEPOT_BLOB_AUTHZ`) now defaults to
  `enforce`; it was `log`, which counted such a read and served it. A value you set is kept. To go
  back, set `workspace.blobAuthz: log`, or `off` for no check, and upgrade the release.
  - A refused read is a 403 that names the blob, the Run, the Step and the Attempt, and it is
    counted in `scarab_depot_blob_authz_would_deny_total{mode="enforce"}`. The Depot logs
    `blob read outside the token's roots closure` with the Run and the Step, for the first such
    read after it starts and then for one in 100. If the Step's own input fetch is refused, the
    Attempt fails before the Step's commands start. A refused Cache restore is a miss.
  - Runs in flight during the upgrade go on: their credentials stay valid, and a Step fetches only
    what its credential names. A Depot replica that still runs 0.25 serves such reads until it is
    replaced. A Cache restore that starts on an old replica and goes on at a new one can be a miss.
- **With `scarab.build.processSandbox: "off"`, a build step that is given a forge token fails.** A
  step with both `security.sandbox` and `forge_token` used to get the token. Now it fails before its
  Pod is created and is not retried, because a Dockerfile `RUN` there shares a process namespace
  with buildkitd, which can read the step's files. A build step's secrets (new in this release) and
  cloud identity credentials follow the same rule. A registry credential (`registry_auth`) does not:
  the step still gets it. Scarab's own build library holds none of these in its build step. If you
  run a library that does, set the value to `"on"`, or drop `forge_token` from its build step
  (git-bug 3cd6b6d).
  - With `"on"`, the default, a new build starts as before. With either value, a build whose Pod was
    made without the sandbox, which holds such a credential, can be stopped and fail when a server
    of this version picks up its launch again: during the upgrade, or after you change the value to
    `"on"`. Let such builds finish first, or run them again.
- **A step that asks for cloud identities no longer gets the ServiceAccount every step shares**
  (git-bug 5eeceea). This applies to installs where steps list `identities:` and
  `scarab.placement` sets a `serviceAccountName` in the baseline or the default profile. The cluster
  could give the step that ServiceAccount's cloud role, and the cloud's SDK could use it in place of
  the identity. The step now runs with its identities alone.
  - It loses that ServiceAccount's cloud role, its Kubernetes API rights and its `imagePullSecrets`.
    On EKS it also loses the `AWS_REGION` that came with the role.
  - A step that lists `identities:` and names a profile with a `serviceAccountName` is refused when
    the Run is created.
  - A step that lists `identities:` is refused at launch while the `default` ServiceAccount of the
    step namespace has a cloud role.
  - Before you upgrade, look for `serviceAccountName` in `scarab.placement` and for `identities:` in
    your Pipelines. To find the steps from Scarab itself, save a Policy in audit mode at
    `run.create` with the condition `has(step.identities) && size(step.identities) > 0`, and read its
    decisions after a day of Runs. For each such step, give the identity's role everything the step
    does in the cloud, set `AWS_REGION` in its `env:`, and move a call to the Kubernetes API to a step
    of its own. Move pull secrets to the baseline's `spec.imagePullSecrets`. Take any cloud role off
    the `default` ServiceAccount.
  - The Run page names such a step before it starts, the identity pages say it where an identity is
    edited, and the server says it at start. A step that is running during the upgrade keeps the Pod
    it has. See
    [Cloud identities](https://thulasi-ram.github.io/scarab-ci/usage/cloud-identities/#the-serviceaccount-a-step-does-not-get).
- **Steps can no longer use the cloud role of the node they run on** (git-bug dc03e80). The chart
  now writes a NetworkPolicy, `<release>-node-metadata`, in the namespace step Pods run in. It closes
  the cloud's metadata addresses (`169.254.169.254` and four others) to the Pods of Runs and leaves
  every other address open. It works only if the cluster's network enforces NetworkPolicy, which
  Scarab does not check. Image pulls by the kubelet are not affected.
  - What breaks: a step, a shared service or a debug shell that has no credential of its own and used
    the node's role. Its cloud call times out, or the SDK says it has no credentials. So does a
    placement profile that gets its role from EKS Pod Identity (`169.254.170.23`). Steps that run
    during the upgrade are cut off too.
  - Before you upgrade, find who uses the role. On AWS, CloudTrail lists the calls made as the node's
    role: the session name is the instance id. Leave out the calls the node makes itself (image pulls
    from ECR, the network plugin, the kubelet). Give each step that is left a cloud identity, or a
    placement profile with a ServiceAccount of its own.
  - To keep the old behaviour, set `scarab.nodeMetadata.block: false` for the whole install, or name
    orgs in `scarab.nodeMetadata.allowedOrgs`. With EKS Pod Identity, take `169.254.170.23/32` and
    `fd00:ec2::23/128` off `scarab.nodeMetadata.addresses`.
  - **If you already have a NetworkPolicy that limits the egress of step Pods, set
    `scarab.nodeMetadata.block: false`** and leave the metadata addresses out of what yours allows.
    Kubernetes adds policies up, so the chart's would open every other address your policy closes,
    and a policy of yours that allows the metadata addresses opens them again. `helm upgrade` stops
    when it finds one; Argo CD and `helm template` cannot. In a namespace that had no egress policy,
    steps reach what they reached before, except these addresses.
  - On EKS also set the nodes' metadata hop limit to 1: a new Pod can start before the network
    applies its policies. See
    [The node metadata service](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#the-node-metadata-service).
- **An upgrade of a library that asks for more must say so** (git-bug a970d55). When the new version
  uses a secret, the build sandbox, a registry credential or a forge credential the installed one did
  not, or uses one in another way (another step or image, for example), `POST
  /v1/orgs/{org}/library-installations` answers 400 until the request names each such entry in the new
  field `accept`. The fetch answer lists them under `permissions.entries`, and the refusal names them.
  This holds for libraries with no `permissions:` list too. A first install of such a library, and an
  upgrade that asks for nothing new, are as before. In the UI, tick the boxes on the review page.
  Change scripts that upgrade libraries. For a library that lists cloud identities, a script also sends
  the choices the fetch showed (`shown_cloud_identities`), and gets a 409 when one changed since. See
  [Upgrading to a version that asks for more](https://thulasi-ram.github.io/scarab-ci/usage/libraries/#upgrading-to-a-version-that-asks-for-more).

### Security

- An org admin could make themselves an owner of the org, or change or revoke an owner's role, with
  `PUT` or `DELETE /v1/orgs/{org}/bindings`. An API token with an admin ceiling could too, when its
  owner is an org owner. Now nobody grants, changes or revokes a role above the one they hold there,
  and a token goes up to its ceiling. An org's only owner can no longer be revoked, lowered, or
  dropped by linking two accounts. The refusal is 403, or 409 for the only owner, and says why. The
  UI offers only the roles you may grant. An owner nobody can sign in as (a name kept from an old
  role, with no account) does not count as another owner. The rule holds once every server replica
  runs this version: an older replica still accepts such a request. At start the server also warns
  about each `scarab.oauth.owners` entry nobody has signed in as, since the first person to sign in
  with that login becomes an owner of every org. Look at your org's owners under
  Settings › Members after the upgrade: roles granted before it stay. See
  [Settings](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#settings)
  (git-bug 7637936).
- `unsafe-libyaml` is no longer in the tree (RUSTSEC-2024-0449: archived, no maintained
  release). It parsed every Pipeline, library and Policy file, which repositories and org
  admins write. Its `deny.toml` exception is removed. The Policy reader's check for anchors,
  tags, directives and nesting now walks serde-saphyr's parser events, in safe Rust.
- Scarab uses aws-lc-rs for TLS and for cloud identity certificates, in place of ring: rustls
  0.23.49 deprecates its ring provider, which has no post-quantum key exchange. The database
  connection, the Kubernetes client and every HTTPS call install the aws-lc-rs provider. ring
  stays only in the passkey verifier (git-bug a5f2d1b).
- The docs site moves to astro 7.4.14 and sharp 0.35.6, which fix GHSA-26w7-cxv4-gfx2 (astro),
  CVE-2026-140097 (vite) and the high-severity advisories Trivy reported in its lockfile.
- The web UI moves to solid-js 1.9.20, which takes seroval 1.6.12 and fixes CVE-2026-104846.
- A pattern in a plugin's step credential registration must be a valid regular expression by
  itself. One with an unbalanced parenthesis, such as `a)|(?:b`, escaped the anchors Scarab adds
  and matched a part of a value, so an identity setting such as a role could hold more than the
  pattern shown at approval. Such a manifest is refused at install. If one is already installed,
  its identities give no credential and the Run page says why, and the plugin's page shows the
  error; other plugins are not affected. Upgrade the plugin to a manifest with a valid pattern.
- The Data Depot shares stored content within an Org only (git-bug 0543d7c). A Step's Depot
  credential could learn from a content hash that another Org had stored that content, and could
  publish it by hash without ever having held it. Now a drain skips an upload only for content its
  own Org stored, a Cache restores only what its own Org stored, and the Depot answers "do you
  have this?" about the Org's own content only. Content that several Orgs use is uploaded once per
  Org, and a Run with no Org shares with no other Run.
  - A Step credential could also read any stored file whose content hash it knew, whichever Org
    stored it. `workspace.blobAuthz` now defaults to `enforce`, which refuses a read outside the
    Step's own inputs and Caches (see Breaking changes). With `log` or `off` such a read is still
    served.
  - The limit holds once every Depot replica runs this version. Until then a 0.25 replica still
    accepts another Org's content by hash, and what a Step publishes that way stays readable to
    the Steps that take its output, with `enforce` too. Keep the roll short.

### Features

- **One installation of a certificate plugin can serve every region of a cloud.** A plugin
  manifest's step credential exchange can declare the `host` its requests go to, such as
  `sessions.{region}.example.com`. The placeholder names an identity setting: Scarab fills it in
  with the identity's own value, which must match the plugin's pattern and be one DNS label, and
  the plugin does not choose it. An org admin approves the host with the manifest and binds the
  connection to it with a passkey; the form is filled in, and a fixed `https://host[:port]` still
  works. The plugin gets the host in `destination`, to sign for it. `GET …/connections` adds
  `base_url_template`, and an identity's plugin has a new state, `connection_host_changed`, after
  an upgrade that changes the host until the connection is bound again. The broker journal's
  `upstream_path` starts with the host on exchange requests, and exchange requests go out over
  HTTP/1.1. Install a plugin whose manifest declares `host` only after every server replica runs
  this version, and uninstall it before you roll back to 0.25.0 or older: those cannot read its
  manifest, so they list none of that org's plugins and their plugin runtime reads no org's. See
  [One installation for every region](https://thulasi-ram.github.io/scarab-ci/usage/cloud-identities/#one-installation-for-every-region).
- **A certificate plugin can read the header a cloud names its error in.** An exchange rule may
  list up to 8 `response_headers` for the broker to pass back. The install review shows each one,
  and names that could carry a credential are refused. The broker now also sets
  `x-scarab-connection` on every exchange answer it forwards, so a plugin can tell the cloud's
  answer from the broker's own refusal. A manifest with `response_headers` or `error_type_header`
  needs every server replica on this version, as one with `host` does. See
  [For plugin authors](https://thulasi-ram.github.io/scarab-ci/usage/cloud-identities/#for-plugin-authors-serving-certificate-identities).
- **A plugin manifest can name the oldest Scarab it runs on**: `"minimum_scarab_version": "0.26.0"`.
  A server older than that refuses the fetch, the install and the upgrade with
  ``plugin `aws` needs Scarab 0.27.0 or later; this server is 0.26.0``, before it reads the fields
  it does not know. The review shows the version. Approved manifests keep their SHA-256. 0.25.0 and
  older do not know the field and refuse a manifest that has it as an unknown field. Install such a
  plugin only after every server replica runs this version, and uninstall it before you roll back to
  0.25.0 or older, as for one with `host`. See
  [Say which Scarab a plugin needs](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#say-which-scarab-a-plugin-needs).
- **A build library can pass secrets to a Dockerfile.** A library step with `security.sandbox` may
  list `secrets:`, which the compiler refused, and hand the files to BuildKit for
  `RUN --mount=type=secret`. They are files only: `env: true`, and `registry_auth` beside
  `secrets:`, are still refused. A build step that is given a secret fails before its Pod is
  created when `scarab.build.processSandbox` is `"off"`. A fork pull request's build gets none. No
  new grant is needed: a source the org already trusts for the build sandbox can add `secrets:` in
  an upgrade, and the review page shows each as new. Scarab's own build library reads no secret. Set
  `requires: { scarab: ">=0.26.0" }` in a library that does, and install it only after every server
  replica runs this version. See
  [Secrets in a build step](https://thulasi-ram.github.io/scarab-ci/usage/libraries/#secrets-in-a-build-step)
  (git-bug 3cd6b6d).
- **An Environment's approvers can name a group of people.** Org admins keep groups under
  **Settings › Groups**; one member's approval counts for the group, and **Required approvals**
  counts different people. A group gives nobody a role: a member still needs Write on the Project.
  An empty group holds the gate; it never opens it to everyone. Taking someone out of a group, or
  out of the org, also stops the approvals they gave from counting for Steps that have not started.
  The Environment's page now shows everyone who can approve, and how they count, before you save. See
  [Groups](https://thulasi-ram.github.io/scarab-ci/usage/groups/) (git-bug 7637936).
  - Create groups after every server replica runs this version. Until then, and after a rollback,
    an older replica does not check at a launch or a wait timer's release that the approver is
    still in the group, does not take a person who leaves the org out of a group, and refuses to
    save an Environment that names one. Look through the groups once the rollout is done.
  - After a rollback, gates that need a group hold until an admin lists people.
- **A GitHub or Forgejo team can be an approver too.** Find it on the Environment's page and add it.
  The forge decides who is in the team: each approval asks it, unless Scarab read the team less than a
  minute ago. While the forge does not answer, nobody can approve through the team, and the refusal
  says why; people and Scarab groups on the list still can. A deploy that was approved starts as long
  as Scarab read the team in the last hour. Teams need sign-in through that forge. On GitHub the App
  needs the Organization permission **Members: read**. On Forgejo the connection's token needs the
  scope `read:organization`, and its owner must be a site admin, an owner of the organization or a
  member of the team. See
  [Forge teams](https://thulasi-ram.github.io/scarab-ci/usage/groups/#forge-teams) (git-bug 7637936).
- **A library can list the permissions it asks for, cloud identities among them.** `permissions:` in a
  library file names its secrets, the build sandbox, the registry credential, the forge credentials
  and its cloud identities, each with a reason. The review page shows the list, marks what is new or
  changed on an upgrade, and gives all of it with one passkey. An org admin chooses the cloud identity
  for each entry there or on the library's page; no Pipeline mentions it. So a build library can push
  to ECR with a role of its own, looked up per Project and Environment. A Run that lacks a required
  entry is refused when it is created, with the reason and who can fix it. See
  [Permissions](https://thulasi-ram.github.io/scarab-ci/usage/libraries/#permissions)
  (git-bug a970d55).
  - **Install a library with a `permissions:` list only once every server runs this version.** An
    older server refuses each Pipeline that invokes one, and a step of it that an older server
    launches fails at once.
  - Take an identity choice back only when every server runs this version, or cancel the Runs that
    hold it: an older server goes on renewing the identity of a step that runs.
  - Before a rollback, put each library with a list back to an earlier version, then run
    `0157_revert.sql`, which drops the identity choices. Grants given by an install stay.
  - Scarab's own clone and build libraries have no list yet and work as before.

### Enhancement

- When a `certificate` identity gets no credential, the Run page says what the cloud answered:
  ``cloud identity `prod-aws`: the cloud answered 403 (AccessDeniedException)``. It is in the
  activity log, in the dead-letter reason, and in the entry for a credential that could not be
  renewed. The error's name is there when the plugin's manifest names the header that holds it
  (`error_type_header`, new). When the cloud gave no answer, the page says how far the exchange
  came. It used to say only that the plugin answered with 502, or show an address inside the
  cluster. Migration 0155 adds two columns to a table whose rows live a minute. See
  [When an exchange gives no credential](https://thulasi-ram.github.io/scarab-ci/usage/cloud-identities/#when-an-exchange-gives-no-credential).
- When a certificate plugin gives no credential and says why (`{"error": "…"}` with any status but
  200), the server's log has its reason, cut to 300 characters. The reason is left out when the
  cloud had already answered the plugin with success, or when the text holds something that looks
  like a key.
- A plugin installation this server cannot read, because a newer Scarab stored it, no longer empties
  its org's plugin list or stops the plugin runtime for every org. It is listed as `unreadable` with
  the version it needs or the parse error, and an org admin can kill or uninstall it. Nothing acts
  for it: its Steps get no credential and their launch is tried again, and its gates keep waiting.
  The plugin runtime leaves its Deployment, token and storage as they are. In
  `GET /v1/orgs/{org}/plugins` such an installation has `manifest: null` and the reason in
  `unreadable`. This holds for a rollback to 0.26.0 or later; 0.25.0 and older still stop. See
  [A plugin the server cannot read](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#a-plugin-the-server-cannot-read).
- A Step whose inputs hold more than 200,000 distinct files no longer makes the Data Depot walk
  them again for each file it fetches. The limit is now 2,097,152.
- The credential refresher reads the spec of a running Step without cloud identities once per
  server replica. It read it every 15 seconds.

### Bug Fixes

- The page of a person who holds no role in the org (Settings › Members, **Manage**) said only that
  they hold none. It now has **Grant role**.
- An org typed in another case (`ACME` for `acme`) in `/v1/orgs/{org}/bindings`,
  `/v1/orgs/{org}/members/{id}` or `/v1/repos/{org}/{repo}/bindings/import` now means the org Scarab
  knows. A server admin who typed it so wrote the role to a second org that nobody could see.
- A Step whose need's workspace snapshot was deleted mid-Run (by retention) no longer starts
  with an empty `/workspace`. It fails before launch as missing inputs. A Rerun or Retry of that
  Step now also runs the Step that made the deleted workspace again, and the rerun preview lists
  it as regenerated (git-bug 12831fc).
- Artifact downloads, the workspace listing and workspace file reads answer 503 when Scarab
  cannot read its storage (S3 or the Data Depot). They answered 404, so an outage looked like a
  missing file (git-bug 16d3986).
- An artifact or workspace file download now waits 5 minutes for a client that stops reading,
  up from 60 seconds, so a paused browser download can pick up again. Downloads still do not
  support `Range`. See
  [Runs](https://thulasi-ram.github.io/scarab-ci/usage/runs/#downloading-artifacts-and-workspace-files)
  (git-bug b2ce2d6).
- Artifact and workspace file downloads take a download slot, as a Run's file input downloads
  do: up to 16 at once per person and 128 per server replica. Past that, a download gets 429 or
  503 with `Retry-After`. A download that reads less than 64 KiB in a 5-minute stretch is
  ended. See
  [Runs](https://thulasi-ram.github.io/scarab-ci/usage/runs/#downloading-artifacts-and-workspace-files)
  (git-bug b2ce2d6).
- An OIDC sign-in whose `id_token` header carries a custom field that is not a string (an
  object, a number) works again. jsonwebtoken 10 refused such a header. Scarab now reads only
  `alg`, `kid` and `crit` from the header and still checks the RS256 signature, `exp`, `nbf`
  and the nonce; `alg: none`, any other algorithm and a `crit` header are refused
  (git-bug 1b4f16f).
- An OIDC `id_token` with no `iss` or no `aud`, or an `aud` that is not text, is refused; a
  missing claim used to go unchecked. A token for several audiences must name this client in
  `azp`, and keys the issuer marks for encryption or for another algorithm are not used to
  verify it (git-bug 1b4f16f).
- A GitHub connection's page now asks GitHub whether the App the connection mints with reaches
  its installation, under Credential. Before, the page said the credential resolves while every
  token request failed because the installation belonged to another GitHub App. A failed call to
  GitHub says the check could not run; only GitHub's 404 says the installation is not the App's.
  The Connections list shows the last answer as a State tag (`installation unreachable`,
  `installation check failed`) without calling GitHub. The page reuses an answer younger than a
  minute. New endpoint: `GET /v1/connections/{id}/installation` (git-bug 1a98a32).
- A GitHub delivery that names an App the server neither runs nor has registered now logs that
  App's id, instead of the log line for a bad signature. The answer is still a bare 401
  (git-bug 1a98a32).
- When two answers for one drain arrived at the Data Depot at once, the one that lost could
  overwrite the stored receipt of the one that won. Each now writes its own object
  (git-bug 79c7855).
- A workspace drain that ran again after its first run had posted its record no longer leaves
  an uncommitted pack in the Data Depot's index. The Depot deletes such a pack right away
  (git-bug 10502a1).

### Dependency

- serde-saphyr 0.0.29 replaces serde_yaml 0.9 (deprecated) and unsafe-libyaml. It is the
  version kube already uses, so the tree holds one copy and gains no crate. All YAML goes
  through one reader (the `scarab-yaml` crate) with fixed options: only `true` and `false` are
  booleans (`yes`, `no`, `on` and `off` stay text), merge keys (`<<:`) are refused, `!!binary`
  on a text field keeps the text, and errors never quote source lines (a config file can hold
  secrets). `serde_path_to_error`, already in the tree through axum, puts the field path in
  error messages. ADR-0031 lists the pure crates' dependencies as having no clock and no random
  numbers; serde-saphyr seeds an `ahash` random state for its key sets. No result depends on it.

### Misc

- CI actions are on their current major versions (checkout 7, setup-node 7, paths-filter 4,
  upload-pages-artifact 5, deploy-pages 5, build-push-action 7, setup-helm 5).
- A label change on a pull request no longer cancels a `ci` or `image` run, so the `Main`
  ruleset no longer blocks a merge on a cancelled `changes` check. Adding `ci:skip` lets a run
  in progress finish. A change to a label other than `ci:skip` or `ci:full` runs the `ci` and
  `image` jobs the path filters select, as a push does, instead of skipping them, so the latest
  run on a commit never reports green over a failed one. `just pr` requires `image/changes`,
  which the ruleset already matched (git-bug 408e931).
- main's push run skips its jobs only on a validated-tree record from a pull request run of
  this repository; a fork's run can no longer provide one (git-bug 408e931).

## [0.25.0] - 2026-12-20

### Breaking changes

- A login provider whose `authorize_url`, `token_url`, `userinfo_url`, `issuer` or `forge_url`
  (or `SCARAB_OAUTH_AUTHORIZE_URL`, `_TOKEN_URL`, `_USERINFO_URL`, `_ISSUER`, `_FORGE_URL`) is
  plain `http://` on a host other than `localhost`, `127.0.0.0/8` or `::1` now refuses boot, and
  so does an authorize, token, userinfo or issuer value that is not an absolute `http(s)` URL.
  The error names the provider and the field. Before you upgrade, move those URLs to
  `https://`. For a test install on a network you trust, set `SCARAB_OAUTH_ALLOW_HTTP=1` instead
  (`true`, `yes` and `on` work too; in the Helm chart, under `scarab.extraEnv`); each such
  provider is then listed in a boot warning.
- Upgrade the servers and the Data Depot together. During the rollout, a Step that started
  before the upgrade drains with the 0.24.0 helper, whose copy of a blob into durable storage
  does not declare its length: each such copy takes the Depot's whole 1 GiB upload room while it
  runs, and other uploads wait, get 503 and retry. A 0.24.0 server does not retry that 503 when it stores a Run's file input, so
  starting a Run with a file input can fail once during the rollout; start it again.
- An HTML report whose scripts must run (a Playwright, Allure or coverage report) no longer
  works when you open its artifact URL in a browser tab: the page shows, but its scripts do not
  run (see Security). Download the artifact and open it from your disk. The web UI already
  downloads artifacts.

### Security

- Login provider URLs must be `https://` off loopback (see Breaking changes). Sign-in no longer
  follows a redirect from an `https://` URL to a plain `http://` one off loopback, which for a
  token endpoint answering `307` or `308` would have sent the client secret again in the clear,
  and an OIDC key set (`jwks_uri`) is not fetched over plain `http://` off loopback unless the
  issuer is too. Sign-in errors and the startup report no longer print provider URLs with their
  user name, password or query.

- A Data Depot tree upload (`PUT /v1/cas/trees/{hash}`) is refused over 64 MiB, and a
  `POST /v1/cas/have` over 2 MiB. Both shared the 2 GiB blob limit, so anyone holding a Depot
  token could make a replica hold several GiB in memory with one request.
- When `SCARAB_OAUTH_PROVIDERS` does not parse, the boot error names the provider, the field and
  the line, and no longer repeats the value. A list quoted by mistake used to come back whole in
  the Pod log, with any inline `client_secret` in it. A `SCARAB_CONNECTIONS` error names the
  entry and the field and no longer repeats an `id`, `kind`, `repos` entry or unknown field
  name. Boot errors also stop repeating a `SCARAB_CONNECTIONS` block quoted by mistake, a
  `client_secret_env` or credential `env` that does not read like a variable name (where a
  pasted secret would land), and a refused `SCARAB_PLUGIN_FRAME_ORIGIN`.
- The Data Depot checks the workspace token before it reads a request body. Before, any client
  that could reach the Depot Service, which includes every Step Pod, could make it hold up to
  2 GiB per blob upload without a token.
- The Data Depot holds at most 1 GiB of blob upload bodies at once; a single larger blob, or one
  that does not declare its length, is accepted on its own. An upload waits up to 5 seconds for
  room, then gets 503 with `Retry-After`, and the Depot reads the rest of that upload and throws
  it away so the client gets the 503 and not a reset connection. A Step's drain waits as
  `Retry-After` says and sends that upload again until the upload's own time limit has passed
  since its first try, and the Run file store retries it too. An
  upload that stops sending for 30 seconds is dropped (408) and frees its room. A durable blob
  upload is no longer copied whole in memory.
- An artifact is sent with `Content-Security-Policy: sandbox allow-same-origin` and
  `X-Content-Type-Options: nosniff`. A Step could publish an HTML or SVG file whose scripts ran
  on the server's origin, as the person who opened it. The file still shows in the browser, with
  its CSS and images, and its scripts no longer run. A PDF gets `nosniff` only, so browsers
  still show it. A file from a Step's workspace is sent with `nosniff` too.
- Dependencies updated for RustSec advisories: `rustls` 0.23.49 and `rustls-webpki` 0.103.17
  (handshake and certificate checks), `webpki-roots` 1.0.12 (distrusted emSign intermediates
  removed), `h2` 0.4.21, `tokio` 1.54.2, `url` 2.5.9, `serde_json` 1.0.157, `quick-xml` 0.41
  through `object_store` 0.14.2, and `kube` 4.2.1. The `kube` advisory covers its OpenSSL
  connector, which Scarab does not use.
- `jsonwebtoken` 10.4 replaces 9.3 for CVE-2026-25537: a token whose `exp` or `nbf` claim had the
  wrong JSON type skipped that check unless the claim was also required. Scarab's sign-in token
  check requires `exp` and does not check `nbf`, so it was not affected. JWT signing now runs in
  aws-lc-rs instead of ring.

### Enhancement

- Downloading a Run's artifact, a file input's file or a file from a Step's workspace sends the
  file from storage in chunks instead of reading it whole into memory first. If storage fails
  partway, the download ends early and the client sees an incomplete file, never one that looks
  complete. An artifact or workspace file download ends when the client takes no data for 60
  seconds. A workspace file is shown as text when its first 64 KiB are UTF-8.

### Bug Fixes

- A plugin gate fails when it is reached if a connection it chose is no longer bound, and the
  Run page shows which connection and slot. Before, a Rerun or a Retry opened the wait again
  under the removed name: the plugin's calls through the broker got a 404 and the gate waited
  until it expired. The check is made each time the gate is reached, the first time included.
  A plugin's pass of a wait whose chosen connection was removed after the wait opened answers
  409 `connection_unbound`, and the wait stays open.
- A Data Depot blob upload cut off while the Depot was writing it to object storage (the client
  timed out, or its connection closed) left the drain's pack with a missing part, and the
  client's retry was written into the same pack. On S3 and other object stores the pack then
  failed to complete and the drain ran again. On a local directory store the pack completed
  with wrong offsets, and once the warm copy was gone, reads of that Step's outputs failed their
  hash check. The Depot now starts a new pack after a cut-off upload, and refuses to complete a
  pack whose size does not match its members.

### Dependency

- `cargo deny check advisories` passes. Three advisories with no fixed release are listed in
  `deny.toml` with the reason and a review date: `rsa` (RUSTSEC-2023-0071, used only to generate
  and parse keys), `unsafe-libyaml` (RUSTSEC-2024-0449, through `serde_yaml`) and `chrono`
  (RUSTSEC-2026-0543, unmaintained). Yanked `spin`, `pin-project-lite` and `chacha20` versions
  are replaced.

## [0.24.0] - 2026-12-20

### Breaking changes

- Upgrade every server replica before a Pipeline compiles at IR version 7. A Pipeline compiles at
  IR version 7 when a step reads `outputs.<id>` of a matrix need (by its id, whole, or with a
  computed key, in any template, condition or `with:`), or `run.steps.<id>` of a matrix step (a
  library step included); reading one leg by its id does not. A server before this one refuses
  to advance such a Run: its container steps do not launch, and its gates wait for a person.
- In a Pipeline file, a field read on a matrix need, `outputs.plan.changes` in `env`, `command`
  or `approve_when`, no longer compiles. It compiled before and never had a value: a container
  step failed when it launched, and a gate waited for a person. The error shows the form to
  write, `outputs.plan.map(i, i.results.changes)`. In a `gate.approve_when`, an index read of a
  matrix step's statuses, `run.steps.plan[0].status`, does not compile either; write
  `run.steps.plan.all(i, i.status == 'succeeded')`.
- In a Pipeline file, a `gate.approve_when` over a matrix need,
  `outputs.plan.all(i, i.status == 'succeeded' && i.results.changes == 0)`, waited for a person on
  every Run, because the list had no value there. It is now decided, and can approve the gate.
  Read your Pipelines' `approve_when` conditions before you upgrade.
- A condition over a matrix list whose `filter` keeps no leg at Run time, such as
  `outputs.plan.filter(i, i.matrix.env == inputs.env).all(i, i.results.changes == 0)` with an
  `inputs.env` no leg has, is not met: a `gate.approve_when` waits for a person, and a
  `skip_when` runs the step. A `skip_when` over a matrix need with no legs now runs the step too;
  before, the step failed.
- A condition's recorded values can hold a whole list: in the Run's events, on the Run page and
  in the `gate.resolve` Policy input (`condition`). A Policy that reads those values should
  expect a list.
- These no longer compile:
  - a field read on a matrix need in a `with:`, such as `with: { x: "${{ outputs.plan.changes }}" }`;
  - a `gate.approve_when` that reads `outputs` whole, or with a computed name, beside a matrix
    need;
  - in a Pipeline file, a read of another step's `outputs` that names a step it does not need,
    in a step that reads a matrix need or an invoke's outputs. Such a step is now checked as other
    steps are;
  - a read of `outputs.<id>` with no field, such as `size(outputs.plan)`, of a step this step does
    not need, or of a matrix step it needs only one leg of;
  - `run.steps.<id>` of a matrix step whose every leg is not upstream of the step, such as a step
    that needs one leg, `needs: ["plan[phase=base]"]`;
  - in a Pipeline file, a coordinate compared with a value no leg has, such as
    `i.matrix.phase == 'hed'`, a `filter` whose conditions on coordinates keep no leg, and any
    test on coordinates alone that is false for every leg, such as
    `i.matrix.phase.startsWith('hed')`; in any file, a coordinate compared with a number or a
    bool, such as `i.matrix.node == 18`;
  - a coordinate compared with a value that is not a literal, such as `inputs.env` or another
    step's result, in `all`, `exists`, `exists_one` or `map` over a matrix list; compare it inside
    `filter(...)`;
  - in a `gate.approve_when`, what `map` or `filter` over a matrix list returns, read other than
    with `size`, `all`, `exists`, `exists_one`, `filter`, `map` or `in`: an index
    (`outputs.plan.map(i, i.status)[0]`), `join`, `+` or `==`; and, inside a condition over a
    matrix list, a macro over another value or a list or map built from an entry.
- In a step's `outputs:` and `cache.dirs`, `./dist`, `dist/` and `dist` now name one folder, so
  listing a folder in both, written two ways, no longer compiles. It compiled before, and the
  folder was both published and cached. `outputs: ["."]` beside any cache dir no longer compiles
  either: `.` is the whole workspace, which holds every cache dir. Drop the folder from one of
  the two lists.
- Upgrade every server replica before a Pipeline declares a `type: file` input. Such a Pipeline
  compiles at IR version 8, and a server before this one does not read it.
- Before you send files to the uploads endpoint, add a lifecycle rule to the bucket that expires
  objects under `uploads/` after 2 days, and let request bodies larger than
  `scarab.fileParams.maxBytes` (10 MiB by default) through the ingress or proxy in front of
  Scarab. ingress-nginx refuses a body over 1 MiB unless told otherwise. See
  [Uploads](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#uploads).
- Migration 0146 moves plugin connection bindings to a new table, and each binding becomes the
  connection named `default`. An older server still running against the migrated database fails:
  broker proxied reads and step-credential exchanges (503); Run creation, launch and refresh of
  steps with a certificate cloud identity, the admin connection list, bind and unbind, and plugin
  uninstall and upgrade (500); and the orphan sweep. An older server also cannot read a manifest
  that declares `multiple`. The chart's default `Recreate` strategy stops every old server before
  the new one migrates; with `RollingUpdate`, finish the rollout before you rely on plugins. To
  roll back, scale the servers to zero and run `rollback/0148_revert.sql`, `0147_revert.sql`,
  then `0146_revert.sql`. `0146_revert.sql` refuses while any installation, or a version an
  upgrade replaced, declares `multiple`, and deletes every connection not named `default`.
- Upgrade every server replica before a Pipeline compiles at IR version 9. A Pipeline compiles at
  IR version 9 when an `invoke: { plugin: …, connections: … }` names a connection. A server before
  this one refuses to advance such a Run: its gates wait.
- Migration 0147 adds `connection` to the broker journal, and 0152 keys link bindings and last
  base URLs by connection; every row that existed gets `default`.
- This release adds migrations 0150 (a plugin connection can be suspended), 0151 (each plugin
  gate's chosen connections, `step_runs.gate_connections`) and 0152 (link bindings keyed by
  connection). 0152 moves the link bindings' key, so an older server still running fails every
  link bind, link clear and plugin upgrade until it is replaced; the chart's default `Recreate`
  has no such window. To roll back, scale the servers to zero and run `rollback/0152_revert.sql`,
  `0151_revert.sql` and `0150_revert.sql`, then the 0148 chain above. `0152_revert.sql` refuses
  while a manifest names `per_connection_of`, and deletes link base URLs of connections other
  than `default`. `0151_revert.sql` refuses while a plugin gate of a Run that has not ended chose
  a connection other than `default`; after it, do not rerun an ended Run whose plugin gate chose
  one, since its plugin would then call `default`; it prints those Runs' ids. `0150_revert.sql`
  refuses while a connection is suspended.
- Plugins need these versions for the features above. Named connections in Argo CD need
  plugin-argocd 0.3.0 or later. The MCP plugin's `trigger_run` reuse of a Run's file needs the
  plugin manifest that adds `repo.read` and `run.read`; an org admin upgrades the installation
  (**Upgrade**, with a passkey) before agents use it. A plugin that read the old `whoami` keeps
  working: `connections` is a new field beside the old ones.
- A plugin's pass of a gate is refused (409 `connection_suspended`) while a connection the gate
  chose is suspended; resume the connection, then pass again.
- Downloading a Run's file input needs the `run.files.read` permission. A token that should
  download file inputs needs it; add it to the token's role.
- `0146_revert.sql` refuses while later migrations are recorded; run the later reverts first, in
  the order above.
- The plugin broker's `whoami` reads the database now. Each call spends one request of the
  installation's per-minute broker budget (429 once it is spent), and it answers 503 when the
  database does not answer.
- A file input's `path:` refuses shell characters. Each part of the path may hold only letters,
  digits, `.`, `_`, `+` and `-`, and no part may start with `-`, so `notes/release notes.md`,
  `a;b` and `-x/y` no longer compile. A Pipeline may declare at most 8 file inputs.
- A Run with a file input restores Caches but saves none: Runs fall back to the default branch's
  Cache scope, fork pull request Runs included, and a saved Cache could hold the file.
- The local executor refuses a Step that receives a file input; file inputs need the Kubernetes
  executor.
- Run the `scarab-wsfetch` image from this release (`workspace.fetcherImage` empty follows the
  server's tag). A Step that receives a file passes its drain `--inherited-path`, and an older
  image exits on that flag, so the Step fails instead of publishing the file.
- `scarab run` with `--param` or `--file` reads the Pipeline's interface first and, when `--sha`
  is not given, pins the dispatch to the commit it read. If the ref moves between the two, the
  dispatch answers 409 and starts no Run; run the command again. A token without `repo.read` can
  still run `--param` alone: the CLI then skips the check and sends the dispatch as before;
  `--file` needs `repo.read`.
- This release adds migrations 0144 (`uploads`) and 0145 (`run_file_inputs`, and two indexes on
  `uploads`). To roll back to 0.23.3, scale the servers to zero and run the scripts in `rollback/`
  in this order: 0152, 0151, 0150, 0148, 0147, 0146, 0145, 0144 (`<n>_revert.sql`; there is no
  migration 0149). `0146_revert.sql` refuses while a later migration is still recorded.
  `0145_revert.sql` forgets where each Run's file is stored, and the files stay in the Data Depot
  until they expire with the Run's other data. `0144_revert.sql` deletes the Upload rows, and
  their files stay in the bucket until its lifecycle rule removes them.

### Features

- **A plugin connection slot can hold several named connections.** A manifest slot that declares
  `multiple` holds up to 32 connections, each named by a DNS-1123 label; a slot without it holds
  `default` only, and `multiple` is refused on a passthrough slot. An upgrade that adds `multiple`
  asks for a passkey. `PUT` and `DELETE /v1/orgs/{org}/plugins/{name}/slots/{slot}/connections/{connection}`
  bind and remove a named connection, with the same passkey step as binding `default`. The
  connection list adds `multiple`, `connections[]` and each connection's `last_call_at` (forwarded
  calls only). The upgrade review adds `diff.multiple` and `deleted_connections`, every connection
  the upgrade deletes (those of dropped slots, and those whose auth scheme the slot no longer
  allows), and answers 409 when the upgrade drops `multiple` while other names are bound. A secret
  match on a plugin connection returns its `connection_name`. Connections of one installation are
  not isolated from each other, so keep prod and staging in separate installations. See
  [Several connections in one slot](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#several-connections-in-one-slot)
  and [Several Argo CD instances](https://thulasi-ram.github.io/scarab-ci/usage/deploying-with-argo-cd/#several-argo-cd-instances).
- **A plugin reaches a named connection through the broker.** The route
  `/_scarab/plugin/v1/slots/{slot}/connections/{name}/…` reaches that connection and no other (an
  unknown name is a 404 that names the slot); `/_scarab/plugin/v1/connections/{slot}/…` still
  reaches `default`. Each forwarded response carries `x-scarab-connection`. `whoami` returns
  `connections`: each slot's bound connections, as `{name, suspended}`. Each broker journal row
  has `connection`, and the journal filters by `slot` and `connection` given together. See
  [What a plugin sees of its connections](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#what-a-plugin-sees-of-its-connections).
- **`invoke:` can be a map, and a plugin invoke can name its connections.** `invoke: { plugin: …,
  connections: { argocd: qa } }` names one connection per slot: a name, or exactly
  `${{ inputs.<name> }}` of a `string` input or a `choice` of names, passed down through
  libraries unchanged. Built text and reads of `event`, `matrix` or `outputs` do not compile. See
  [Choosing a connection](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#choosing-a-connection).
- **A Run decides each plugin gate's connection when it is created.** A slot the step names a
  connection for gets that name, an input's value included (a library's `with:`, or a launch
  parameter), and a slot it names none for gets `default`. Run creation refuses, before any
  Policy, a name the slot does not hold, a step that names none when the slot holds connections
  but no `default`, and an input that holds no connection name, and the message lists the names
  the slot holds (`plugin_connection`). A rerun keeps the Run's choice. Each wait the plugin's
  pending-gates list returns, and the frame context of its UI, carry `connections`, slot to name.
  See [Choosing a connection](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#choosing-a-connection) and
  [What a plugin sees of its connections](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#what-a-plugin-sees-of-its-connections).
- **The Run page and `scarab validate` show each plugin gate's chosen connection.** The gate bar
  and the gate's Gate tab show it beside the installation, and `GET /v1/runs/{id}` returns it in
  `plugin_gate.connections` (`default` on Runs from before). Offline, `scarab validate` prints
  each gate's connection per slot as the Pipeline names it; with `--server`, as the server
  decided it, and a name the slot does not hold is a deny (exit 1). See
  [Choosing a connection](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#choosing-a-connection).
- **`run.create` Policies see each plugin gate's chosen connection.** Each plugin gate in `gates`
  has `connections`, a list of `{slot, connection}` with `default` for a slot the step named none
  for; it is absent from decisions recorded before it. A rule over it is a choice rule: it limits
  what a Pipeline chooses, and the plugin lists still name installations only. See
  [Rules over chosen connections](https://thulasi-ram.github.io/scarab-ci/usage/policies/#rules-over-chosen-connections).
- **Removing a connection an open wait chose is refused, and an installation's open waits can be
  listed.** Removing a connection answers 409 while an open wait of the installation's gates chose
  it, naming the Runs and steps. `GET /v1/orgs/{org}/plugins/{name}/open-waits` lists the open
  waits, for the confirmation before an uninstall, which still does not refuse them. The upgrade
  review lists, in `open_waits_on_deleted_connections`, the open waits whose chosen connection the
  upgrade deletes. See
  [Moving to fewer installations](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#moving-to-fewer-installations).
- **An org admin can suspend one plugin connection.** `POST …/plugins/{name}/slots/{slot}/connections/{connection}/suspend`
  (no passkey) and `…/resume` (passkey). The broker refuses a suspended connection's requests and
  step credential exchanges with 403 `suspended`, journaled, and cuts its open streams within
  about 5 seconds; the binding and its open waits stay, and carry on after a resume. While a
  connection is suspended, a plugin's pass of a wait that chose it answers 409
  `connection_suspended` and the wait stays open; a fail goes through. Each
  connection has its own broker budget of 16 requests in flight and 600 a minute per server
  replica; `whoami`, requests that name no bound connection, and a connection's first request
  after a minute unused use the installation's (600 a minute, 16 in flight). See
  [Suspend a connection](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#suspend-a-connection).
- **A plugin's link slot can be set once per connection.** A link slot that declares
  `per_connection_of: <slot>` (a slot with `multiple`) takes one base URL per connection, set with
  `PUT` and `DELETE /v1/orgs/{org}/plugins/{name}/links/{slot}/connections/{connection}`. A step
  panel opens the link of its gate's chosen connection; a run panel names the connection in
  `scarab:open-link`. Base URLs set before are the slot's `default`. See
  [A link per connection](https://thulasi-ram.github.io/scarab-ci/usage/plugin-ui/#a-link-per-connection).
- **A Run takes a file.** An input of `type: file` names the `path` the file lands at in the
  Workspace and a `max_size` (1 byte to 10 MiB, `5MiB` or a number of bytes). Give the file in the
  Run form, with `scarab run --file`, or through the API: upload it, then dispatch with
  `{"upload": "<id>"}` for the input. Scarab copies the file into the Data Depot for the Run before
  the Run starts, and every Step written in the Pipeline file finds it at `path`. A library Step
  gets it only through `with:`, and neither a Step's snapshot nor a Cache ever holds it.
  `${{ inputs.<name> }}`, `SCARAB_PARAM_<NAME>`, `when:`, `skip_when`, a plugin gate's `with:` and
  the `concurrency.group` read the declared path, never the uploaded file's name, and a `command`
  may hold it. The path must be relative, under neither `.git` nor `.scarab`, and must not
  overlap another file input, or a cache dir or an output of a Step that receives the file. A
  Pipeline with a file input may start only on `manual` or `api`. The file is not secret: anyone
  who can read the Run can download it. The download is its own operation, `run.files.read`, so a
  token or a plugin given `run.read` to follow Runs cannot download files unless it also names
  `run.files.read`. An inline `POST /v1/runs` cannot declare a file input.
  See [File parameters](https://thulasi-ram.github.io/scarab-ci/usage/file-parameters/).
- **`scarab run --file` gives a file input.** `--file notes=./release.md` uploads the file, checks
  the size and SHA-256 the server stored, and starts the Run with it; `--file notes=run:<run id>`
  reuses that Run's file for the same input. A value that does not start with `run:` is a path,
  so a local file named `run:x` is `--file notes=./run:x`. `--param` refuses a file input and
  says to use `--file`. Before it uploads or dispatches, `scarab run` reads the Pipeline's
  interface and refuses an undeclared input, a text input given with `--file`, an unreadable file
  and one over `max_size` (exit code 2). With `--param` or `--file` and no `--sha`, it now sends
  the commit that interface was read at, so a ref that moves in between gets a 409 instead of a
  Run on another commit. See [With the CLI](https://thulasi-ram.github.io/scarab-ci/usage/file-parameters/#with-the-cli).
- **The Run form uploads a file, and New run with these inputs reuses it.** A file input has
  **Choose file**, a card that says who will be able to download the file, an upload with
  progress and **Cancel**, and **Replace**. **New run with these inputs** reuses the viewed Run's
  file; when that file has expired, the form asks for it again. The Run page lists the Run's
  files under **Files**, with who uploaded each and a **Download** link. See
  [In the web UI](https://thulasi-ram.github.io/scarab-ci/usage/file-parameters/#in-the-web-ui).
- **A dispatch reuses a Run's file.** `{"from_run": "<run id>", "param": "<input>"}` for a file
  input copies that Run's file, from any Pipeline of the same Project, into the new Run. Scarab
  checks it against the SHA-256 and size the source Run recorded and against the new input's
  `max_size`; the new Run records `from_run` and keeps the original uploader. It answers 400,
  with one message for a Run that is not in this Project, does not exist or has no such file, and
  others for an expired, too large or changed file; 403 for a token without `run.read`; 503 when
  the source Run's file cannot be read now. `GET /v1/runs/{id}` lists the Run's files in
  `file_params` (`name`, `filename`, `size`, `sha256`, `path`, `uploader`, `uploaded_at`, and
  `from_run` as `{id, number}`). See [With the API](https://thulasi-ram.github.io/scarab-ci/usage/file-parameters/#with-the-api).
- **A library takes a file input.** A library declares `type: file` with its own `path:`, and a
  caller binds it only as `${{ inputs.<name> }}` of one of its own file inputs, through nested
  invokes. The library's Steps find the Run's file at the library's path, and
  `${{ inputs.<name> }}` there is that path. The caller's input must not allow a larger file than
  the library's `max_size`, and a Run stores its files at 16 places at most. An installed (`lib:`)
  library with a file input installs. See [Library Steps](https://thulasi-ram.github.io/scarab-ci/usage/file-parameters/#library-steps).
- **A Rerun or Retry of a Run whose file has expired is refused.** The Rerun, Retry, ask-anyway
  and preview routes answer 409 `{"code": "file_expired", "message": "the file has expired;
  start a new Run"}`, and the web UI offers a new Run. Before the file expires, a Rerun or Retry
  uses the Run's file and stores nothing new. See [Rerun and Retry](https://thulasi-ram.github.io/scarab-ci/usage/file-parameters/#rerun-and-retry).
- **An agent can start a Run with a Run's file.** The MCP plugin's `trigger_run` takes
  `run:<run id>` for a file input and refuses anything else; it cannot upload. An app (a Plugin
  acting for someone) may reuse a file only from a Run of the same Pipeline file, for the same
  input (403 otherwise). `trigger_run` now also needs `repo.read` and `run.read`: org admins
  upgrade the MCP plugin installation to the plugin commit that adds them (**Upgrade**, with a
  passkey; connected apps stay connected). `trigger_run` with any parameters reads the interface,
  so it needs `repo.read` ticked as well as `repo.dispatch`. See [Agents](https://thulasi-ram.github.io/scarab-ci/usage/file-parameters/#agents).
- **What a dispatch with a file answers when it does not start the Run.** 400 when the upload is
  not one of your unexpired uploads in this Project (one message for each of these cases), is
  larger than the input takes, or no longer matches its record; 403 for an app (an OAuth token or
  a Plugin) that names an upload; 409 when another Run already uses the upload, naming that Run; 409
  `upload_not_claimed` when the created Run could not take the upload (another Run took it, it
  expired, or the creation ended), naming the Run, which is Failed; 503 with no object storage or
  no Data Depot, or `file_not_stored` when the Data Depot did not store the file, naming the
  Failed Run; 429 when you have as many files in progress on the server as it allows. See
  [File parameters](https://thulasi-ram.github.io/scarab-ci/usage/file-parameters/#starting-a-run-with-a-file).
- **`GET /v1/runs/{id}/params/{name}/file` downloads a Run's file.** It needs Read on the Run
  (`run.read`) and is always an attachment (`application/octet-stream`, `nosniff`,
  `Content-Security-Policy: sandbox`, the uploaded file's name). Scarab reads it from the Run's own
  copy and checks its SHA-256. Each replica lets one person download 2 files at a time and sends 4
  at a time in all; after the Run's copy expires, 14 days after the Run ends, it answers 410. See
  [File parameters](https://thulasi-ram.github.io/scarab-ci/usage/file-parameters/#downloading-a-runs-file).
- **A `run.create` Policy reads a Run's files.** `file_inputs` lists each file input's `name`,
  `path`, `filename`, `size`, `sha256` and `uploader`, and `from_run` for a reused file. It is
  always a list, empty for a Run with no file input and for an input recorded before the field
  existed, so a rule needs no `has()` except for `from_run`; `size` is unsigned, so write
  `f.size > 1048576u`. The Policy dry run sends an empty list. See
  [Policies over files](https://thulasi-ram.github.io/scarab-ci/usage/file-parameters/#policies-over-files).
- **`POST /v1/repos/{org}/{repo}/uploads` stores a file for a later Run.** The body is the
  file's bytes, `?filename=` names it, and the answer is `{id, filename, size, sha256,
  expires_at}`. A person who can write in the Project may upload, from the web UI or with an API
  token; an app (an OAuth token or a Plugin) may not. One upload holds at most
  `scarab.fileParams.maxBytes` (`SCARAB_FILE_PARAM_MAX_BYTES`), which can only lower the 10 MiB
  ceiling. Each replica handles 1 upload or file dispatch at a time per person and 4 in all; a
  body must arrive within 2 minutes, with no gap over 30 seconds. A person holds at most 16 unused uploads, 64 MiB
  in all, and the server deletes an unused one after 24 hours. A dispatch takes an upload for a
  `type: file` input (above). See
  [Uploads](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#uploads).
- **A matrix need reads as a list in a Pipeline file.** `outputs.<id>` of a matrix step a step
  needs is the list of its instances in expansion order, each `{matrix, results, status}`, in
  every template and condition (`env`, `command`, `approve_when`, `skip_when`), as in a library.
  `run.steps.<id>` of a matrix step is the list of `{matrix, status}`. One instance stays
  readable by its id, `outputs['plan[phase=base]']` and `run.steps['plan[phase=base]'].status`.
  A whole list in a template renders as JSON text, for a tool such as `jq` to read. The Run page
  shows a long value a gate's condition read on several lines, in a box that scrolls. A Run
  stored before keeps the reading it was compiled with. See
  [Reading every instance](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#reading-every-instance).
- **The plugin page manages named connections.** Its Connections section shows a table per
  slot and a row per connection, with its destination, credential, last call, open waits,
  suspended state and its per-connection links, and adds, rebinds, suspends, resumes and removes
  connections in dialogs. A removal refused by open waits lists them. The last call links to the
  broker journal filtered to that connection, and the journal gains a Connection column and
  filter. The uninstall confirmation lists the open waits and the connection each chose, and the
  upgrade review lists the connections it deletes. See
  [Several connections in one slot](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#several-connections-in-one-slot).

### Bug Fixes

- A Run with a gate waiting for a person and a gate that was rejected no longer stays Suspended
  when a step needs both. Before, that step was never Skipped and the Run stayed Suspended on
  the waiting gate. Now the step is Skipped, the waiting gate is
  settled as no longer needed and the Run ends Failed.
- The `scarab` CLI follows no redirect. Before, a 307 or 308 from the API host made it send the
  request body again to the address the answer named; now it prints the status and exits.

### Documentation

- [Deploying with Argo CD](https://thulasi-ram.github.io/scarab-ci/usage/deploying-with-argo-cd/#several-argo-cd-instances)
  groups Argo CDs into installations by trust, says that the connections of one installation are
  not isolated from each other, shows how a Pipeline chooses its Argo CD, and lists the steps from
  one installation per Argo CD to a few. Named connections need plugin-argocd 0.3.0 or later. The
  plugin author's part of
  [What a plugin sees of its connections](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#what-a-plugin-sees-of-its-connections)
  adds `multiple` in the manifest, what to do with a suspended or removed connection, and link
  slots set per connection.

## [0.23.3] - 2026-12-18

### Bug Fixes

- The server's memory no longer grows every 5 minutes until its memory limit kills it. Each
  CAS GC pass (the leader's, every 5 minutes) holds a set of every object reachable from every
  workspace kept within retention, and frees it at the end. glibc kept each pass's freed memory
  in a separate malloc arena, so the heap grew by about one such set per pass, with or without
  Runs: a deployment whose steps drain a checkout of a few thousand files was killed at the
  chart's 512 MiB limit within an hour. The server now lets glibc create at most two arenas (set
  `MALLOC_ARENA_MAX` through `scarab.extraEnv` to choose another number) and hands freed memory
  back after each pass, and the pass holds less: 40-byte object keys instead of strings, and the
  Depot durable-index probe sent 5,000 addresses at a time instead of all at once.
- A push step routed to a placement profile marked `registry_auth_only` (the route to Amazon
  ECR) no longer says it has no registry credential. The Run page warned that the push "fails at
  the registry" and told people to set a `REGISTRY_AUTH` secret, whose presence stops the
  profile's login from being used. The warning stays for a push step that has neither.
- A manual or API Run of a commit in the default branch's history is the repository's own code.
  Before, a commit named by its SHA was fork code even when a branch pointed at it, so dispatching
  an older commit of `main` to roll a deploy back ran with no secrets: it passed the Fork Run
  approval gate and the Environment approval gate, built, then pushed nothing while its push step
  reported success, and the next step failed with `No such key: push`. Scarab now asks the forge
  whether the commit is in the default branch (one compare request). A commit only on another
  branch is still fork code, and an Environment whose `allowed_refs` lists branches or tags still
  refuses a commit SHA.
- A pipeline that names an Environment and is marked `deploy: true` is refused when it is
  dispatched on fork code, with a message that says to dispatch a branch or tag. Before, the Run
  was created and could neither push nor deploy, whoever approved it: fork code gets none of the
  Environment's secrets or cloud identities.

## [0.23.2] - 2026-12-18

### Breaking changes

- A `${{ … }}` in a `when:`, `approve_when` or `skip_when` no longer compiles. A condition is CEL
  and is never rendered, so `"'${{ inputs.x }}' != ''"` compared its own text and was always true.
  Before you upgrade, write each such condition without `${{ }}` (`inputs.x != ''`); a Pipeline
  that still has one is refused when it is pushed or dispatched, with an error that names the
  expression to write.

### Bug Fixes

- A step's `when:` in the Pipeline file can read the Run's `inputs`. The compiler accepted
  `when: "inputs.x != ''"`, and every Run of that Pipeline was then refused with
  "Undeclared reference to 'inputs'": dispatched, pushed or scheduled. Only a library step's
  `when:` had the inputs bound. A Run with no launch parameters reads each input's default.

## [0.23.1] - 2026-12-18

### Bug Fixes

- The Data Depot's warm tier now counts the space its files take on disk and keeps inodes free.
  Its sweep summed file lengths, and the warm tier is mostly small tree objects: about 600 bytes
  each, a 4 KiB block each on ext4. One install used every inode of its 20Gi warm volume while
  `scarab_workspace_warm_used_bytes` read 12 GB of an 18 GB budget, so the sweep evicted nothing,
  every warm write failed with "no space left on device", `/readyz` returned 503, and every Run
  dead-lettered at its first Step. The budget and the size gauge now count allocated blocks (the
  length when a filesystem reports none), and the sweep also evicts when fewer than
  `workspace.warmMinFreeInodesPercent` of the volume's inodes are free
  (`SCARAB_WORKSPACE_WARM_MIN_FREE_INODES_PERCENT`, default 10). The floor is for a volume
  dedicated to the warm tier: on a shared disk set `0`; when it asks for more than the warm tier
  holds, the sweep ignores it and logs a warning. A filesystem with no fixed inode table has no
  floor. When free inodes are under the floor, or a warm write was refused for space, content
  durable in a committed pack is evicted whatever its age (reads fall back to the pack); a burst
  of cache-only content within the hour can still fill a volume that is too small. A write
  refused for space when neither bound asks for anything (a quota smaller than the volume, a
  budget above the real capacity) makes the next pass evict a fifth of the warm tier's files. The
  sweep does not evict the objects of a drain in progress on the replica (a pack session that
  appended within the hour). See the chart README's Data Depot section.
- A full warm tier no longer makes the Data Depot unready. `/readyz` wrote a probe file and
  failed when it could not, which took the Depot out of its Service for reads too, and held the
  StatefulSet's rolling update, so the upgrade that could fix it waited. A probe refused for space
  now leaves the Depot ready, with a warning in its log and on `scarab_workspace_warm_full_total`;
  any other warm write failure still makes it unready. Since readiness stays green on a full
  replica, alert on `rate(scarab_workspace_warm_full_total[5m]) > 0` and on
  `scarab_workspace_warm_inodes_free / scarab_workspace_warm_inodes_total` below the floor.
- The Data Depot reports its warm tier's inodes on `/metrics`:
  `scarab_workspace_warm_inodes_free`, `scarab_workspace_warm_inodes_total` and
  `scarab_workspace_warm_inodes_floor`, for an alert before the volume runs out.
- A Depot whose warm tier is over its bounds starts freeing space after one pack-index question.
  Its sweep classified every file against the pack index before it unlinked one: on the install
  above, 132 queries of 13 to 25 seconds each, 30 to 40 minutes at 100% inodes, with `/readyz`
  failing and every Run dead-lettering. The sweep now asks about 10,000 files at a time, oldest
  first, unlinks after each answer, and stops once both bounds are met. A question that takes over
  30 seconds ends the questions and the pass evicts oldest first. The question itself now looks
  each address up by its index and stops at the first committed pack, where it read every row of
  every address (a sequential scan of the pack index); `/have` uses the same query. Before its
  first unlink a pass still walks the warm volume twice, which takes longer the more files it
  holds.
- A Step whose drain the Data Depot refused for lack of space now fails with "workspace snapshot
  lost: the Data Depot's warm tier is out of space (no space left on device); see the Depot's log
  and `scarab_workspace_warm_*` metrics". It said the step's egress sidecar died, and the
  "no space left on device" showed only in the Depot's log. The Depot answers such a write with
  `507` and logs an error naming its warm directory. It is still an infrastructure failure. The
  message follows the Depot's latest answer to the Pod's drain; a sidecar stopped while the Depot
  is still full keeps it. The full message needs the server, the
  Depot and the wsfetch image from this release; an older wsfetch image gives the old message.
  The Depot reads "out of space" only from the operating system's own words for `ENOSPC` and
  `EDQUOT`, not from any message that contains "quota".
- The chart's `scarab.sidecarImage`, `workspace.fetcherImage` and `scarab.credentialServerImage`
  follow the server image's tag (`image.tag`, else the chart's appVersion), without a digest
  `image.tag` carries (that digest is the server's). The first two pulled
  the floating `:edge` tag, and the credential server took the appVersion even when `image.tag`
  named another build. An install that set any of the three sees no change.
- If your Depot's warm tier is full on 0.23.0 or earlier: upgrade to this release, or lower
  `workspace.warmBudgetBytes` (or delete old files under the warm volume's `blobs/` and `trees/`)
  on the release you run. On those releases a full warm tier fails `/readyz` and holds the
  StatefulSet's rolling update, so delete the Depot's Pods once the new spec is applied:
  `kubectl delete pod -n <namespace> -l
  app.kubernetes.io/name=scarab-workspace,app.kubernetes.io/instance=<release>`.

## [0.23.0] - 2026-12-17

### Breaking changes

- Upgrade every server replica before a Pipeline uses `skip_when`, or changes a
  `gate.approve_when` that reads `outputs`, itself or through an input a library's caller binds
  in `with:`. Such Pipelines are stored with IR version 5 or 6, which a server before this one
  refuses to advance: its container steps do not launch, and its gates wait for a person. A
  scheduler before this one also ignores `skip_when` on a gate it reaches: it opens the gate's
  wait, so a `timer` gate passes when its timer runs out, and the Steps behind it can launch on an
  upgraded replica. It also decides a gate's `approve_when` after the gate was rejected, so
  finish the upgrade before you rely on a rejection holding for the rest of the Run.
- A `gate.approve_when` reads only results its steps list in `results:`. A Pipeline whose
  `approve_when` reads the results of a step that lists none, such as `!has(outputs.scan.vulns)`
  or `size(outputs.scan) == 0`, no longer compiles: such a step can succeed and publish nothing
  (on a server with results egress off, on every Run), and the condition would approve. Add
  `results: [vulns]` to the step and have it always write the file, `0` when there is nothing to
  report, or read only `run.steps.scan.status`. A gate among the needs publishes no results:
  read its status. An invoke's exposed output is read only when the library step that writes it
  lists it in `results:`. The pinned build library's `push` step does not list `push`, so an
  `approve_when` cannot read `outputs.<invoke>.push` until the image library declares it.
  A library gate's `approve_when` that reads an input the caller binds in `with:` to a result
  its step does not declare is refused the same way. `skip_when` and other templates still read
  any result a step publishes.
- In a `gate.approve_when`, the list of a matrix step's instances is read only as
  `size(outputs.plan)` or as the list of `all`, `exists`, `exists_one`, `filter` or `map`, each
  entry only as `i.status`, `i.matrix.<dimension>` or `i.results.<result>`. Indexing the list,
  passing it or an entry whole, and `'x' in i.results` no longer compile, so no form can ask
  whether a result is missing. A condition that reads only statuses and coordinates needs no
  `results:`.
- A step that needs a matrix step whose `exclude` removes every combination, or an invoke that
  inlines no step at all, no longer compiles; the error names the need as you wrote it. Before,
  the need fanned in over nothing and the step started with the Run. To run nothing for some
  callers of a library, put a `when:` on their invoke. See
  [Fan-out: `matrix`](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#fan-out-matrix).
- A read of a result through a loop variable, `outputs.plan.all(i, i.results.chnges == 0)`, also
  through a `filter`, must name a result `plan` lists in `results:`, as `outputs.plan.chnges`
  must. Before, the typo compiled and had no value when the Run reached it.

### Features

- **`skip_when`: a Step skipped by condition when it is reached.** A CEL condition on a gate or a
  container Step, decided once when the Step is reached from the results and statuses before it.
  True skips the Step and the Steps after it, and a Run with no other failure succeeds, so a
  deploy Run whose plan found no change no longer waits at its approval gate. Only `true` skips: a
  gate whose condition errors waits for a person, and a container Step whose condition errors
  fails. It is allowed on an Environment approval gate, because a skip grants nothing. **Ask
  anyway** (`POST /v1/runs/{id}/gates/{step}/ask-anyway`, a button on the Run page that asks you
  to confirm) puts a skipped `manual` gate back in front of a person. Once a `manual` gate was
  rejected, by a person or an API token, neither `skip_when` nor `approve_when` is decided again
  in that Run: whatever arms the gate again, it waits for a person, and the run detail shows
  `asked_again` in its `skip_condition`, naming who rejected it. A new Run, triggered again or
  replacing a waiting one, decides afresh. The run detail has `skip_when`, `skip_condition` and
  `skipped_by_condition_need` on each step, the commit status of a Run that succeeded counts the
  Steps skipped by condition and the Steps skipped behind them, and the `on: upstream` event
  lists them in `skipped_by_condition`, with `skipped_by_condition_truncated` when the list is
  cut. The `run.create` Policy input has `skip_when` on each Step and gate, and on each gate
  `environment_approval_gate` and `upstream_skip_when`. A Run whose Pipeline uses `skip_when` is
  stored with IR version 5, which a server before this one refuses to advance. See
  [Skipping by condition](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#skipping-by-condition-skip_when).

### Bug Fixes

- A `gate.approve_when` no longer approves a gate rejected earlier in the same Run.
  Before, a Rerun of a step before the gate whose new results made the condition true approved
  it, overturning the rejection. Every later reach of the gate in that Run now waits for a person;
  a new Run decides afresh. See
  [Approving by condition](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#approving-by-condition-approve_when).
- A `gate.approve_when` approves only when every step whose `outputs` it reads succeeded,
  including a read through an input a library's caller binds in `with:`. Before, in a library, a
  condition over a matrix step's instances such as
  `outputs.plan.all(i, !has(i.results.changes) || i.results.changes == 0)` approved when an
  instance was an allowed failure, which publishes no results. The gate now waits for a person
  and names the step (`` `plan[phase=app]` was an allowed failure ``). A read of
  `run.steps.<id>.status` is not covered. In a Run stored with IR version 6, a result no step
  published reads as `{}` in `approve_when`, as in `skip_when`; a Run stored before keeps the
  reading it had, where such a read leaves the condition with no value. See
  [Approving by condition](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#approving-by-condition-approve_when).
- A condition over a matrix step whose `exclude` removed every combination approved the gate,
  because `[].all(...)` is true. A Run compiled before the compile check above decides no value
  for a condition that reads an empty list: a gate waits for a person, and a container step with
  that `skip_when` fails.

## [0.22.0] - 2026-12-16

### Breaking changes

- A Rerun or a Retry no longer brings back a step its own `when:` left out of the Run (a
  guarded-off step), in every Run; before, only a Run with a Fork Run approval gate kept it
  skipped. A Rerun of such a step, or of a step skipped behind one, is refused (409), and the Run
  page disables **Rerun from here** on both. To run it, start a new Run whose event or inputs make
  its `when:` true. Forcing a step that a changed-paths filter skipped by rerunning it is no longer
  possible either. The run detail marks such a step `guarded_off` and a step behind one with
  `guarded_off_need`, and each step of the `run.create` Policy input has `guarded_off`. The rule
  holds once every replica runs 0.22.0: during a rolling upgrade a 0.21.1 replica can still re-arm
  such a step, which then runs without the forge token, sandbox, registry credential, cloud
  identity and grants that Run creation no longer stores for it. See [Guarded-off steps](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#guarded-off-steps).
- An external gate's release and fail must name `attempt` (the wait), or get 400; a release with
  no body is refused too. Tools that post verdicts with the gate token must read it from the Run
  (the `id` of the last entry of the gate step's `attempt_list` in `GET /v1/runs/{id}`, read once
  with an API token when the tool starts to decide) and send the same id on every retry, as
  `{"passed": true, "attempt": "<id>"}`. Such a tool now needs an API token that can read the Run,
  as well as the gate token: the gate token does not grant that read. See
  [Releasing an external gate](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#releasing-an-external-gate).

### Security

- The Grant role dialog's user search (`GET /v1/orgs/{org}/principals`) lists only the people the
  org knows: those with a role in it, its forge members, and those who opened it in the last 90
  days. Before, an org admin could find, by part of a name or handle, anyone who had used another
  org on the same server. An exact handle still finds anyone, returned by id and handle only, so a
  role can still be granted to someone who has signed in but not opened the org.

### Features

- **Linking a forge account records org memberships.** Linking an account on a login provider with
  a `forge_url` asks the forge which of the server's orgs the person belongs to, as a sign-in with
  it does, so someone who signs in through another provider is listed on Members. A refused link
  records nothing. See
  [Settings](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#settings).
- **Members shows each person's forge account.** Each row of an org's Members list names the
  person's linked account on the org's forge (`forge_accounts` on `GET /v1/orgs/{org}/members`,
  absent when no login provider is the org's forge), or says it is not linked, and **No forge
  account**, with a count, shows only the people with none. See
  [Settings](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#settings).
- **A per-org switch for apps on a person's computer.** An org admin can refuse OAuth clients
  whose redirect is an http URL or goes to `localhost`, a name under it, or a loopback or
  unspecified IP address, such as Claude Code, with
  `PUT /v1/orgs/{org}/oauth/loopback-redirects` and `{"allowed": false}` (`GET` reads it). It is
  on by default, as before; turning it on asks for a passkey. While it is off, such a client is
  refused at the consent page before its description is fetched, and its code and refresh secret
  at the token endpoint. Turning it off revokes the org's connections from apps on people's
  computers, and once, every connection made before this release, since their redirect was not
  recorded. Each change is recorded as `oauth.loopback_redirects.changed`. Turn it off only once
  every replica runs this release. API only; no settings page yet. See
  [Connected apps](https://thulasi-ram.github.io/scarab-ci/usage/connected-apps/#apps-on-a-persons-computer).

### Enhancement

- The policy test (`scarab validate --server`) leaves out the same guarded-off steps Run creation
  does, computed from its test event for push, pull request, tag, release, manual, API and cron
  triggers (for comment and follow-up triggers every step counts), and reports the refusal for an
  event field the trigger does not have. A `when:` there sees only the trigger fields you gave; one
  that reads another field counts its step as running. A Pipeline that reads `event.repo.clone_url` is no longer
  refused by the test. See
  [Rules over guarded-off Steps](https://thulasi-ram.github.io/scarab-ci/usage/policies/#rules-over-guarded-off-steps).

### Bug Fixes

- Two unlinks at once could drop the imported roles of the one the server refused; the roles now
  go only with an unlink that commits.
- Run creation no longer refuses a Pipeline for an event field that only a guarded-off step reads,
  such as a step with `when: "event.kind != 'pull_request'"` that reads `${{ event.branch }}`
  on a pull request. Nor is such a step checked for its forge token, build sandbox, privileged
  image grants or registry credentials. The concurrency group, and a step that needs a
  guarded-off step without a `when:` of its own, are still checked. See
  [Guarded-off steps](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#guarded-off-steps).

## [0.21.1] - 2026-12-16

### Features

- **Link-only login providers.** `login: false` on a `scarab.oauth.providers` entry, or
  `scarab.oauth.login: false` (`SCARAB_OAUTH_LOGIN`) for the single provider, makes a provider
  link-only: it is left off the sign-in page and a sign-in through it is refused before the code
  is sent to the provider, but signed-in people can link their account on it under Account
  settings › Profile, which merges a person an admin imported from the forge, as before. With
  `forgeUrl` set, a push from that account names the linked person in `run.started_by`, so an
  install that signs people in through one IdP can enforce a self-approval Policy. A link-only
  account does not count as a way to sign in when unlinking. The server refuses to start when no
  provider has `login: true`, or when an owners email is qualified by a link-only provider, and
  logs how many people hold accounts on link-only providers only; such a person's passkey
  enrollment gets no login link, only a message naming the provider to sign in with and the one to
  link (`fresh_login_message` on `GET /v1/me/security`). `GET /v1/auth/providers` gives each
  provider `login`. See
  [Policies](https://thulasi-ram.github.io/scarab-ci/usage/policies/#linking-a-forge-account-without-signing-in-with-it).

## [0.21.0] - 2026-12-16

### Security

- An external gate's verdict can name the wait it answers: send `attempt`, the id of the gate's
  open attempt, with `passed`. Read the id once, with an API credential, when your tool starts to
  decide, and send it on every retry. A verdict naming a wait that is not open is refused with
  409, except a repeat of the release that released the gate, so a tool's retried or replayed
  request cannot decide a later wait. `attempt` is optional for now and will be required in a later breaking release. See
  [Pipeline syntax](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#releasing-an-external-gate).

### Features

- **Members shows who opened the org without a role.** A switch on an org's Members page,
  **Signed in, no role**, lists who signed in to Scarab and opened the org in the last 90 days
  without a role in it or a forge membership, newest first, with their linked accounts, when they
  last opened it (up to 15 minutes early) and **Grant role**. The Grant role dialog's user search
  lists them before you type. A visit is deleted 90 days after the person last opened the org. See
  [Settings](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#settings).

### Enhancement

- A `gate.resolve` Policy can refuse an approval from the person who started or reran the Run.
  Its input has `run.started_by` and `run.started_by_id` (who dispatched the Run, or the person
  the forge account that triggered it is linked to; a follow-up Run keeps the starter of its
  chain) and `run.restarted_by` and `run.restarted_by_id` (whose Rerun began the current Take).
  The Policies page gives the rule, a closed form for deploy gates, and the cases with no starter.
  See
  [Policies](https://thulasi-ram.github.io/scarab-ci/usage/policies/#where-a-policy-is-checked).

## [0.20.2] - 2026-12-16

### Bug Fixes

- The dash in a refused row's run number column is centered.
- Org Environment, passkey and linked-account cards start their lines under the title, not under
  the icon.
- In Settings > Security > Fork Run approval, an option's long description wraps beside its radio
  button instead of dropping below it. The forge picker in Connections had the same fault.
- The Members page says who it lists: people with a role in the org, and members of its GitHub or
  Forgejo org who have signed in. The empty state no longer says only people with a role appear.

## [0.20.1] - 2026-12-16

### Features

- **Claude Code and other native MCP clients can connect to a plugin endpoint.** Scarab accepts
  an http redirect on `localhost`, `127.0.0.1` or `[::1]` that the client's description lists,
  on any port, and the consent page says the app returns to a program on this computer. Other
  redirects must still be https URLs listed exactly, and an https redirect with userinfo
  (`https://user@host/...`) is now refused. A host already on an org's list of client metadata
  hosts now also admits that host's native clients: an org that listed `claude.ai` admits Claude
  Code after upgrading, with no admin action, and the code goes to a program on the person's
  computer. See
  [Connect from Claude Code](https://thulasi-ram.github.io/scarab-ci/usage/mcp-plugin/#connect-from-claude-code).

### Enhancement

- The repo page's Runs list keeps run numbers in order: Runs a newer Run replaced sit closed in
  one line under it (`3 replaced Runs #148 #146 #144` and when they started), and a click opens
  them as rows.

## [0.20.0] - 2026-12-13

### Security

- **A run of another pipeline naming a deploy's concurrency group could cancel the deploy.** A
  `cancel-in-progress` run cancelled whatever run held the group, even a deploy or a run an
  Environment governs halfway through its steps, and a fork pull request could do it by naming
  the group in its own pipeline file. A `cancel-in-progress` run now cancels only a run that
  holds `cancel-in-progress` too; a run of fork code, or one a comment started, holds it as
  `queue`; and a run of fork code waits only behind other fork runs of its group, never on the
  repository's own slot. See
  [Deploys](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#replacing-runs-that-have-not-started-deploying).

### Features

- **A newer deploy Run can replace older ones that have not started deploying.** With
  `concurrency: { group: ..., policy: replace-waiting }`, a newer Run of the group cancels every
  older Run of it that also set the policy, names the same Environment, and has not reached its
  commit point: its approval gate released, or a Step that uses the Environment's authority (or
  a `deploy: true` Step) started. A Run of fork code never replaces another. Runs queued or waiting for approval are replaced; a Run past its commit point is
  never cancelled, and the newer Run waits for it. This holds for Runs an Environment governs and
  for deploy Runs, which `cancel-in-progress` never cancels. An Environment can refuse it
  (`approval_gate.replace_waiting_runs: refuse`; allowing it again needs a step-up). The Runs list
  says where a replaced Run was stopped: `replaced by #130 while waiting for approval`. See
  [Replacing runs that have not started deploying](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#replacing-runs-that-have-not-started-deploying).

### Bug Fixes

- **A rerun of a run that never started now waits for its concurrency group.** A run cancelled
  while it was queued started at once when rerun, beside the run holding the group. It now
  queues for the group like any other run.

## [0.19.0] - 2026-12-12

### Breaking changes

- **A gate's settings are written under `gate:`.** The step keys `gate_after` and
  `gate_expires_after` are gone: a pipeline or library that uses them no longer compiles, and the
  error shows the line to write. `gate: manual` alone still works. Move the settings into a
  `gate:` map, with the gate's kind as `kind`:

  ```yaml
  # before
  - { id: cool-off, gate: timer, gate_after: 600 }
  - { id: sign-off, gate: manual, gate_expires_after: 86400 }
  - id: live
    invoke: plugin:argocd-prod/wait-live
    gate_expires_after: 1800

  # after
  - { id: cool-off, gate: { kind: timer, after: 600 } }
  - { id: sign-off, gate: { kind: manual, expires_after: 86400 } }
  - id: live
    invoke: plugin:argocd-prod/wait-live
    gate: { expires_after: 1800 }   # a plugin gate: no `kind`, the plugin sets it
  ```

  Runs created before the upgrade keep their gates' waits and expiry. A Run stores its gates as
  0.18 stored them, so during a rolling upgrade or after a rollback a 0.18 server reads every Run
  whose gates have no `approve_when`. See
  [Environments & gates](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#environments--gates).
- **Finish the upgrade before a pipeline uses `gate.approve_when`.** A server from before this
  release cannot read the stored pipeline of a Run whose gate has `approve_when`: during a rolling
  upgrade, or after a rollback, an old replica refuses that Run's steps. It reads every other Run,
  and the events an approval by condition writes. The chart's default `strategy: Recreate` stops
  every old replica first; with `RollingUpdate`, scale to one replica before you upgrade.

### Security

- **One expression could hold the server for minutes.** CEL always ends, but a loop in a loop over
  a large list (`l.map(x, l.map(y, l))` over a Result's 30,000 items) ran about 10^9 operations,
  and the server waited on it; a `gate.approve_when` was evaluated again by each new scheduler
  leader. Anyone who could push a pipeline could stall the control plane. An evaluation now stops
  at 100,000 loop iterations or 250 ms, and a result over 100,000 values or 1 MiB of text is an
  error, each with the limit in the message. A chain of one operator (`a + b + …`, `a.b.c…`) now
  has at most 96 links; `&&` and `||` chains are not limited. See
  [Expression limits](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#expression-limits).

### Features

- **A `manual` gate can approve itself when a step's result allows it.** `gate.approve_when` is a
  CEL condition decided once when the gate is reached, from the results and statuses of the steps
  before it (`outputs.coverage.percent >= 80`, `run.steps.trivy.status == 'succeeded'`). When it
  is true, the gate passes with no one deciding, and the steps after it run; anything else (false,
  a result the step did not publish, an error) leaves the gate waiting for a person, with the
  reason on the Run page. An approval by condition goes through `gate.resolve` Policies, whose
  input then has no `actor` and a `condition` with the values read, so an org can refuse it. A
  Run whose Environment approval gate has `approve_when` is refused. See
  [Approving by condition](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#approving-by-condition-approve_when).
### Bug Fixes

- **A Data Depot outage erased the record of every Step's workspace snapshot.** The storage
  clean-up (CAS GC) read the Depot through a handle that, when the Depot did not answer, looked
  only at loose objects in the object store, where packed snapshots are not. Each snapshot then
  read as missing, and the clean-up cleared it from every Step that recorded it. A Step started
  after that ran with an empty `/workspace`, and a Rerun could not reuse earlier Steps. The
  clean-up now reads through the handle that reports a Depot error as an error, so a pass during
  an outage stops and clears nothing. Found by the `depot-down` chaos scenario.

- **A step's log could be left out of a Run's log after a server restart.** When a server stopped
  while reading a step's log (killed, or its node lost), the next server reads it only once the
  first one's tail lease has expired, up to 45 seconds later. A log stream opened in between saw
  no live lease, said the log was stored, and ended without that step's output; reloading showed
  it. A stream now waits until the step's log is complete or closed, whoever holds the lease, for
  at most the 10 minutes it already waits for a log still being stored.
- **A Data Depot outage of a few minutes dead-lettered Runs** (GH 298). A Step with `needs:`
  whose inputs could not be fetched because the Depot was unreachable failed 3 attempts about a
  minute apart, then the Run dead-lettered. Moving a single-replica Depot to another node (a
  drain, a node replaced by an autoscaler) takes longer than that while its volume detaches and
  attaches. Such a Step now goes back to waiting and is launched again after 15 seconds, then
  after a delay that doubles up to 5 minutes, without using an attempt. After 30 minutes from its
  first such failure (`SCARAB_DEPOT_OUTAGE_WAIT_SECS`, chart value `scarab.depotOutageWaitSecs`;
  `0` turns the wait off) the next one fails it. An attempt that gets past the fetch, or fails for
  another reason, ends the wait: a later outage starts a new one. Only a fetch whose requests to
  the Depot got no answer, or a 5xx, 429 or 408, for its whole retry window waits this way: the
  fetcher exits with a new code, 6, for it. Any other fetch failure, such as a full or read-only
  disk, still exits 1 and uses an attempt. The failure now reads `workspace service (Data Depot)
  unreachable or failing for <window>s; the step's inputs were not fetched (transient)` instead
  of saying the inputs were never provisioned. The chart sets `fsGroupChangePolicy:
  OnRootMismatch` on the Depot Pods, so a restart no longer walks every file of the warm tier,
  and adds `workspace.podAnnotations` and an optional `workspace.podDisruptionBudget` (off by
  default: at one replica it blocks node drains). During a rolling upgrade, a server from before
  this change counts these attempts as before, and so does a server with a `scarab-wsfetch`
  image from before it, which exits 1 for a Depot outage too.

### Dependency

- `cel` 0.15 → 0.16.1, for its loop-iteration limit and evaluation deadline.


## [0.18.0] - 2026-12-11

### Breaking changes

- **The per-step OIDC token and its public issuer are gone.** No Step gets a token at
  `SCARAB_OIDC_TOKEN_FILE` any more, the server no longer serves `/.well-known/jwks.json` or
  `/.well-known/openid-configuration`, and the `SCARAB_OIDC_*` settings and the chart's
  `scarab.oidcIssuer`, `scarab.oidcPublicKeys` and `scarab.oidcTokenMaxTtlSecs` are not read: a
  server with one set logs a boot warning naming it, and the install notes name a chart value
  still set. A Step gets a cloud role only through a cloud identity it asks for (ADR-0090). To
  move a Step that used the token:
  1. Write the signing keys: `scarab-server identity keygen <dir> --name <install>`.
  2. Put the three files in a Secret and set `scarab.cloudIdentity.issuer` (an `https://` URL
     naming the install) and `scarab.cloudIdentity.keysSecret` in the chart.
  3. Print the JWKS with `scarab identity export --jwks` and upload it to the cloud's identity
     provider. Nothing is fetched from Scarab.
  4. Create a `token` cloud identity with the audience the cloud expects.
  5. Change the cloud's trust rule: its subject is now the identity's id, not
     `scarab:org/<org>/repo/<repo>/env/<env>/ref/<ref>`, and it pins the Environment by its id.
  6. Add `identities: [<name>]` to the Steps that need it, and point their cloud SDK at
     `/scarab/identity/<name>/token` (`SCARAB_IDENTITY_<NAME>_TOKEN_FILE`).

  During a rolling upgrade, a 0.17 replica may not store the logs of a Step that uses a cloud
  identity: it does not know the ledger's new value kind. After a lease moves from one replica to
  another, a token refresh may be written twice; both tokens are valid until they expire.

### Features

- **Cloud identities.** A Step asks for a cloud identity by name (`identities: [deploy-gcp]`) and
  gets a short-lived token, signed with keys only this install holds, at
  `/scarab/identity/<name>/token`, replaced every 5 minutes while it runs. In an Environment's Run
  it follows the Environment's rules; with no Environment, only a Run of the repository's own
  code gets one. The cloud is given the install's JWKS once, so the server needs no public URL.
  See [Cloud identities](https://thulasi-ram.github.io/scarab-ci/usage/cloud-identities/).
- **The credential server.** A Step that reads a `certificate` identity's credential document
  through it gets a sidecar in its Pod serving the document at
  `http://127.0.0.1:29090/<name>` to a process presenting the token in
  `/scarab/identity/.server-token`, which is what a cloud SDK's container credential provider
  reads. It is a new image, `ghcr.io/thulasi-ram/scarab-credential-server`, set with the chart's
  `scarab.credentialServerImage` (`SCARAB_CREDENTIAL_SERVER_IMAGE`); pin it like the server's.
  A restart of the server fails the Attempt as an infrastructure failure.
  See [Cloud identities](https://thulasi-ram.github.io/scarab-ci/usage/cloud-identities/#the-credential-server).

### Bug Fixes

- **A build with BuildKit's process sandbox failed with `moby/buildkit:v0.35.2-rootless`.** The
  `/etc/subuid` and `/etc/subgid` Scarab writes for the build user had no newline after the last
  line. shadow 4.20, in that image, refuses such a file, so rootlesskit could not map the ids and
  buildkitd never started. The file now ends in a newline. Build Pods created before the upgrade
  keep the old file (#292).
- **Enabling a repository did not read its `on: cron` schedules.** They were read only at the next
  push to the default branch, so a nightly Pipeline of a newly enabled repository, or of one
  disabled and enabled again, never ran until then. Enabling now reads them from the default
  branch, and a server start reads those of the repositories a config-declared connection lists.
  If the forge cannot be read, the repository is still enabled, the enable answer's new
  `schedules_error` field and the page say why, and the next push reads them.
- **The enable answer claimed a GitHub webhook nobody had checked.** `webhook_registered` was true
  for every GitHub repository. It is now true only once the GitHub App's webhook is known to
  deliver, and a new `webhook` field says what is known: `registered`, `not_recorded`, `failed`,
  `not_requested`, `github_app`, `github_app_unconfirmed` or `github_token`.
- **A Forgejo repository whose hook was made but not recorded said its pushes start no runs.** It
  now reads "no webhook recorded".
- **A connection's "Last delivery" was the latest delivery to any connection of the same forge.**
  It is now the connection's own, or its GitHub App's.
- **An uninstall or suspend delivery of the server's GitHub App created a connection** for an
  installation that had none. It is now ignored, as it is for an organization's own App.
- **`DELETE /v1/orgs/{org}/environments/{env}?cascade=true` on a name with no Environment deleted
  that name's leftover secrets** before it answered 404. It now answers 404 and deletes nothing.

## [0.17.0] - 2026-12-09

### Breaking changes

- **Upgrade every replica before you move a Project to another connection.** This release adds
  migration 0135. A 0.16 server still running beside it cannot read a move's Diagnosis, or one
  closed as `expired`: with one in the database its Repairs page fails to list, and its hourly
  check stops closing Diagnoses. A 0.16 server restarted after the migration refuses to start, as
  it does for any newer schema. Finish the rolling upgrade, then move Projects. To go back to
  0.16, scale the servers to zero and run `rollback/0135_revert.sql`; it deletes the moves'
  Diagnoses and leaves moved Projects where they are.

### Features

- **Move a Project to another connection.** An org admin moves a Project to another connection
  of the org on the same forge and account, from the repository's Settings tab: for example
  from the server's GitHub App to the org's own. Scarab reads the repository through the new
  connection first (for a GitHub App, GitHub must give the installation a token for the
  repository's id), records the move as a Diagnosis, and moves the Project when the admin applies
  it with a passkey. Secrets, grants, role bindings and history stay. Operators can apply a move
  from the command line. See
  [Moving a Project to another connection](https://thulasi-ram.github.io/scarab-ci/usage/repairs/#moving-a-project-to-another-connection).

### Enhancement

- A repository listed in a configuration-declared connection's `repos:` but bound through
  another connection of its org no longer stops the server's start: the start warns and leaves
  the binding where it is.

### Tests

- The web UI's Playwright specs load the dev server once before the first spec, so a cold Vite
  start no longer makes `boot.spec.ts` time out on a loaded runner (ececbff49).
- `just test` runs the Rust suite and the browser specs under `caffeinate -i` on macOS, so an
  idle sleep does not freeze a run (aed27964d).

## [0.16.0] - 2026-12-09

### Breaking changes

- **A Forgejo connection declared in configuration now records its account, and sign-ins
  offboard through it.** After the upgrade the server records the Forgejo account that a
  config-declared connection's `org` names, at its start and then hourly, once the connection
  reaches a bound repository that account owns (or has no bound repository yet). A connection
  whose repositories are bound but none has a recorded id waits. From then on, a person who signs
  in and is no longer a member of that Forgejo org loses their roles in the Scarab org, as with a
  connection added in the UI. Check the org's Forgejo
  membership before you upgrade. The server logs the account id and login it records.
- **BuildKit's process sandbox is on by default.** The chart value
  `scarab.build.processSandbox` (`SCARAB_BUILDKIT_PROCESS_SANDBOX`) now defaults to `"on"`: each
  build step of the build library runs in a Pod with its own user namespace (`hostUsers: false`)
  and an unmasked `/proc`, so a Dockerfile `RUN` cannot see buildkitd, rootlesskit or buildctl
  (dfa1b5f). It needs user namespaces for Pods on the nodes that run build steps: Kubernetes 1.33
  or later (1.30 to 1.32 with the `UserNamespacesSupport` and `ProcMountType` feature gates on),
  containerd 2.0 or later with runc 1.2 or later, and Linux 6.3 or later. On an older cluster every
  build step fails with a message naming the setting, at once when the server can read the node's
  events, otherwise after the step's start deadline. Scarab's build library from
  scarab-ci/image@cf12cc9 fails rather than build without the sandbox in a Pod made for it, and
  says that BuildKit ran with it in a `process_sandbox` result; a build step whose library did not
  say so (an older Scarab build library, or another publisher's) is named on the Run, "this build
  library did not confirm BuildKit's process sandbox". No notice is not a check by Scarab: a
  library trusted for the build sandbox can write the result without it, so trust a library for
  the build sandbox only when you trust its publisher. A `k8s_overlay` may no longer add env to a
  build step's Pod made for the sandbox. A build step's Pod made before the upgrade without
  the sandbox, and not yet started, is deleted and made again with it; a started one keeps
  running and a warning is logged. Before you upgrade such a cluster, set
  `scarab.build.processSandbox: "off"` (quoted; YAML reads a bare `off` as `false`, which means the
  same). The server checks at start with a dry-run create and, when the API server would not keep
  the Pod's fields, logs a warning and shows org admins a notice; the check changes nothing.
  `true` and `false` keep working as `"on"` and `"off"`. With the sandbox on, a layer with files
  owned by uid or gid 65535 fails to unpack, and a placement that sets `hostNetwork`, `hostPID`,
  `hostIPC` or `volumeDevices` fails build steps. An org's build library from before
  scarab-ci/image@de22864 keeps BuildKit's no-sandbox flag in the new Pod: move each org's
  installed build library to cf12cc9 or later. A server image rolled
  back to 0.15 refuses to start with `on`; set `true`, `false` or `"off"` before a rollback. See
  [Build steps and user namespaces](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#build-steps-and-user-namespaces).

### Features

- **Repairs.** When the forge answers another id for a Project's repository than the one
  recorded (it was deleted and created again, or another repository was renamed onto the name),
  the server stores a Diagnosis, and the refusal names it. An org admin reviews it under
  Organization settings › Repairs and repairs it with a passkey: the new repository takes over the
  Project, with its secrets, grants, role bindings and history. An operator can run
  `scarab-server admin repair list` and `apply <id>` against the database; `apply` refuses when
  it cannot compare the repository's owner with the connection's account, unless you pass
  `--owner-unchecked`, which the event records. Before, the only fix was to disable and enable
  the repository, which a connection declared in configuration refuses. See [Repairs](https://thulasi-ram.github.io/scarab-ci/usage/repairs/).

- **An organization's own GitHub App.** An org admin registers the organization's GitHub App
  under Organization settings › Connections › GitHub Apps; its connections mint tokens with that
  App's key, and its webhook deliveries are verified with that App's own secret and reach only its
  connections. On a server with its own App, a delivery that names another App the server does
  not know is refused before its body is parsed, with the answer a bad signature gets.
  Registration asks before it moves an App's webhook from another URL. Rotating the webhook
  secret keeps the old one valid for ten minutes after GitHub confirms the new one, or for a day
  when GitHub does not answer. An installation delivery is believed only for an installation on
  the account that owns the App or that the organization's connections serve. Every change needs
  a passkey. Rolling back needs `rollback/0134_revert.sql`, which refuses while an App is
  registered. Find installations registers an installation known only by its login after you
  confirm that installation, not before. See
  [An organization's own GitHub App](https://thulasi-ram.github.io/scarab-ci/usage/github-apps/).

### Bug Fixes

- A config-declared Forgejo connection never recorded its account id, so nobody who left the
  Forgejo org was offboarded through it (git-bug b8000e9).
- A webhook registration or re-sync of a repository created again on the forge refused it
  and said to disable and enable the repository, which a connection declared in configuration
  refuses; the message now names the Diagnosis to repair.

## [0.15.0] - 2026-12-08

### Breaking changes

- **Only a published release starts `on: release` pipelines.** GitHub sends `created`, `published`
  and `released` (or `prereleased`) for one release, and each started the pipeline, so one release
  ran it up to three times; editing or deleting a release ran it again. Now only `published`
  starts Runs, on GitHub and Forgejo. Other release actions are answered 200
  `{"ignored": "<reason>"}`. Promoting a prerelease to a full release sends no `published`, so it
  starts nothing.
- **A tag whose commit the forge cannot name starts nothing.** Scarab asks the forge which commit
  a pushed tag or a published release's tag names. When the forge cannot be read, the webhook now
  answers 502 and records nothing; no forge redelivers by itself, so an operator can redeliver from
  the forge's webhook page. 0.14.0 read the pipeline files at the tag instead, which may have
  moved. A tag the forge keeps answering 404 for, after the same retries, is answered 200
  `{"ignored": "tag not found"}` with a warning in the server log. Nothing starts and the delivery
  stays open, so redelivering it once the tag exists starts the Run. A push that deletes a tag
  starts nothing.
- **Tag and release Runs post their commit status as `scarab/<pipeline> (tag)` and
  `scarab/<pipeline> (release)`.** Their follow-ups post under the same name. Anyone who can push a
  tag can point it at a pull request's head, and the Run of a tag must not set or overwrite the
  `scarab/<pipeline>` status a branch protection rule requires. To require a tag pipeline's status,
  name the new context in the rule.
- **Tag and release Runs start their `on: upstream` follow-ups and have a `trigger.sha`.** They
  started none before. A deploy pipeline chained after a build with `on: upstream` and also
  triggered by `on: tag` now runs a second time for each tag: once from the tag, once as the
  build's follow-up. `run.create` policies see `trigger.sha` for these Runs, so a policy that
  treated a missing `trigger.sha` as "not a push" now sees a value.
- **Upgrade notes for a rolling update.** Finish the rollout before you use the new resource
  limit fields: a replica still on 0.14.0 cannot decode a stored step that carries them. If you
  roll back during or after a tag Run, a replica on the older version posts that Run's status
  under the push context `scarab/<pipeline>`, not the `(tag)` one.

### Features

- **A step with one upstream prefers the upstream's node.** After you upgrade, the Pod of a step
  that has exactly one upstream step carries a soft node affinity (weight 50) for the node that
  upstream's latest successful Pod ran on. Steps with no upstream or several get none, and an
  affinity from your placement baseline or profile is kept. To turn it off, set
  `prefer_upstream_node: false` in the placement config
  ([Placement & resources](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#node-stickiness)).

- **A Run a person stopped at a gate reads Rejected.** When every step that failed is a gate
  someone rejected (a person, an agent acting for one, or an external gate's token), the Runs list
  shows Rejected with a copper mark, and its card names who rejected it and why:
  `rejected by a.kim: the change window is closed`. The Run page's badge reads rejected. A gate
  nobody answered in time keeps the Run Failed, with `approval expired after 30m` in its card, and
  a rejected gate beside another failed step reads `failed at build · rejected by a.kim`. The runs
  list API has `failed_gate` and the Run has `rejection`; the Failed filter still lists these Runs.
  The Run's `failure` commit status says `Rejected by a.kim: the change window is closed`
  ([Runs](https://thulasi-ram.github.io/scarab-ci/usage/runs/#statuses-and-the-hover-card)).
- **A step can request less CPU or memory than its limit.** `resources` takes `cpu_limit_millis`
  and `memory_limit_mib` beside `cpu_millis` and `memory_mib`; an unset limit is the request, as
  before (GH #286). A limit without its request, below it, or zero is refused in the pipeline, the
  inline run API and the operator's `default_resources`. Each axis a step does not mention comes
  from `default_resources`, request and limit together. The operator's placement config takes
  `omit_step_cpu_limit: true` to set no CPU limit on any step container; pipelines cannot change
  it. If you roll back to an older server, a Run whose stored steps carry a limit fails to launch:
  the older server refuses the unknown keys
  ([Placement & resources](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#placement--resources)).

### Enhancement

- **On Kubernetes, the next step starts seconds after a step ends, not about a minute later.** The
  server noticed a step's end only when its 30 s claim on the step lapsed, and the poll after the
  workspace drain kept the claim for another 30 s while the drain's sidecars stopped (GH #287). The
  server now watches step Pods and polls a step as soon as its step container exits, then polls
  again within a second while the sidecars stop. When the watch is down, steps are polled every
  30 s as before. The chart's Role already allows `watch` on Pods; with a Role that does not, the
  server logs a warning and keeps the 30 s pace.

### Bug Fixes

- **A Run whose forge deliveries fail now and then no longer dead-letters.** The limit on failed
  outbox deliveries (a commit status, a plugin call) counted every failure a message ever had, so
  ten scattered failures over a long Run dead-lettered it. It now counts failures in a row and
  starts over after any delivery that succeeds. For a running step this applies to its polls: a
  poll that succeeds starts the count over. New launches and re-claimed ones now share each
  claim batch, so a backlog of re-claims no longer holds back new launches.
- **A tag or release Run records the commit it builds, posts its status and starts its
  follow-ups (GH #285).** The Run's commit was known to `${{ event.sha }}` and `when:` only. The
  Runs list showed no commit for it, it posted no commit status, its `on: upstream` follow-ups never
  started, and a `run.create` policy saw no `trigger.sha`. The commit is the one the forge said the
  tag named when the delivery arrived, an annotated tag read through to its commit, never the tag
  object the push names. A release Run now has `event.ref` (`refs/tags/<tag>`) like a tag Run, and
  a cron Run's `run.create` policy input has its `trigger.sha`.
- **A push that deletes a branch reads no pipeline files.** It is still recorded, so a later
  redelivery of an older push to that branch starts nothing, and is answered 200
  `{"ignored": "the push deleted the branch"}`.
- **A Forgejo connection records its account when its first repositories are gone from the
  forge.** The check that the org name still means the connection's account read only the first
  five repositories enabled through the connection; five deleted or recreated ones meant the
  account id was never recorded and nobody leaving the org was offboarded through it. It now reads
  up to 50 and counts a repository Forgejo answers 404 for without marking it unreachable, and
  its warning names the connection, how many it read and why none matched, including when the forge
  is slow. A connection whose account could not be proved is not tried again at sign-ins for a
  minute; an admin's re-sync is not held back by that.
- **The Runs list's status card stays open on a click, and its text can be copied.** The card
  under a word such as Refused closed as soon as the pointer left the word, so a refusal's reason
  could not be selected. A click, a tap or Enter on the word now keeps the card open until Escape,
  a click elsewhere or a scroll. Hover and keyboard focus still show it as before.
- **A released manual gate names who approved it.** The gate's line in the graph and in the step
  pane read "passed: released"; it now reads "approved by a.kim, b.lee". The Activity tab showed an
  approval as `GateApproved`; it now reads "approved by a.kim", or "approved by an agent for a.kim
  through a plugin (inst_…)" when a token or a plugin approved for the person.

## [0.14.0] - 2026-12-07

### Breaking changes

- **A step with `secrets:` needs its pipeline to name an `environment:`.** Such a step got none of
  its secrets and said nothing. Validation and Run creation now refuse it and name the step; an
  inline `POST /v1/runs` step with `secrets` gets 400. Add an `environment:` to the pipeline.
  Runs created before this release are not affected: their steps launch as before, without the
  secrets, and the Run page says so.
- **A step that declares a result and does not deliver it fails.** A declared result the step did
  not write fails the step as a config failure that names the file. Results the sidecar could not
  deliver fail it as an infrastructure failure, and the Run dead-letters. A Kubernetes server
  without `SCARAB_RESULTS_TOKEN_SECRET` fails every step that declares results, says so at start,
  and names that setting in the step's failure. This applies to every step the upgraded server
  finishes, including steps of earlier Runs that were running during the upgrade, and retries and
  reruns of earlier Runs; a step a rerun carries over without running keeps its results.
- **A pipeline file that does not compile refuses only its own pipeline.** Before, one broken
  file, such as an old one with a `secrets:` step and no `environment:`, stopped every pipeline of
  the push or pull request. Now the broken file is a refused run with its errors and a failed
  check, and the other pipelines run. The webhook answers 200, or 202 beside the runs it started,
  with the file under `refused`, instead of 400. A broken file whose `on:` does not name the event
  is no match and leaves no refused run.
- **A `registry_auth` step written in the pipeline file is refused when the Run is created.** The
  registry credential goes only to a step from a library the org trusts with it. Before, such a
  step ran without the credential and said nothing. A `registry_auth` step from a library the org
  does not trust with the registry credential, or no longer trusts, still runs without it, and now
  the server logs a WARN and the Run page says why. With the build library release that requires
  0.14.0, a build with `push: false` needs only the build-sandbox trust and shows no notice (see
  Features).
- **A secret stored for a repository name in another case now reaches that repository's Runs.**
  Secrets match a repository's name ignoring case, so a value stored for `web-api` is delivered to
  Runs of `Web-API`. Before you upgrade, review secrets stored under a name that differs from the
  repository's only in case. Where two spellings hold the same key, migration 0127 keeps the bound
  spelling, else the one written last, and moves the others to the table
  `secret_project_case_duplicates`; to roll back, run `rollback/0127_revert.sql`. `POST /v1/secrets`
  answers 409 for a `repo` that is not a repository of the org.
- **Request bodies with a key the server does not read are refused.** `POST /v1/runs`, `POST
  /v1/repos/{org}/{repo}/dispatch`, `POST /v1/secrets`, and the `GET` and `DELETE /v1/secrets` query
  answer 400 and name the key; remove the key from the request. An external gate's release body must
  name `passed`, and only `passed` and `reason`, so a body of `{}`, which released before, is now
  400; a release with no body still releases. The forge bindings, token, repository bind and
  connection routes and `POST /v1/orgs/{org}/library-trust` refuse an unknown key the same way.
  `POST /v1/secrets` also refuses a secret name a pipeline cannot reference (letters, digits, `.`,
  `_` and `-`). Rerun, Retry and Cancel refuse any body other than none or JSON that reads as `{}`
  or `null`, after the caller's credential is checked. These queries refuse a key they do not read:
  the pipeline catalog, interface and refs, the run lists, `GET /v1/gates/waiting`, `GET
  /v1/gates/failed`, `GET /v1/orgs/{org}/gates`, `GET /v1/connections`, `GET /v1/orgs/{org}/repos`,
  and the Policy delete, decisions and decision counts. An external gate's release with content type
  `application/json` and an empty body is refused. `POST
  /v1/orgs/{org}/environments/{env}/duplicate` answers 400 instead of 422 for a body with an unknown
  or mistyped key.
- **A dispatch's `pipeline` names a file directly under `.scarab/`:** a bare name (`deploy`), a
  file name (`deploy.yaml`) or a path (`.scarab/deploy.yaml`). 0.13.2 read a path anywhere in the
  repository, or in a subdirectory of `.scarab/`, as typed; it is now refused with 400, as is a
  name with `?`, `#`, `%`, `\`, a control character, `.` or `..`. A file name now reads
  `.scarab/<file>`: 0.13.2 read `{"pipeline": "deploy.yaml"}` as `deploy.yaml` at the repository
  root, a form it did not document. Move a pipeline you dispatch from elsewhere into `.scarab/`.
  `GET /v1/repos/{org}/{repo}/pipelines/{name}/interface` takes the same names.
- **A connection declared in `scarab.connections` whose `base_url` carries credentials, a query or
  a fragment, or names no host, refuses the server's start**, as such a URL is already refused
  through the API. Move a token into `credential`.
- **Approve and Reject name the wait they decide.** `POST /v1/runs/{id}/gates/{step}/approve`
  takes `{"attempt": "<id>"}`, and `/reject` takes `{"attempt": "<id>", "reason": "..."}`. Both
  refuse other keys with 400, and answer 409 when the attempt is no longer the gate's open wait,
  so an approval sent before a Rerun no longer applies to the gate's next wait. A script that
  approves must send the gate's open wait: its latest attempt.
- **Forgejo hooks move to each connection's own endpoint.** At start the server moves every existing
  Forgejo hook to `/webhooks/forgejo/<connection id>`. If a Forgejo cannot be reached, its hooks
  stay on `/webhooks/forgejo`, and the move is tried again at the next start. **`/webhooks/forgejo`
  closes seven days after the upgrade**, counted from when migration 0125 ran: after that it answers
  410 and records the delivery. The startup warning and the org page give the date. If a
  repository's hook has not moved by then, fix the connection's token and press **Register webhook**
  on the repository's Settings tab, or, for a connection declared in the config, restart the server
  once the forge is reachable. An enabled Forgejo repository with no hook shows "no webhook" on the
  org page; a connection declared in the config is not offered **Register webhook**. During a
  rolling upgrade older servers answer the new path with 404: replay from Forgejo any push they
  received, and press **Register webhook** on a repository an older server enabled during the
  rollout. An event sent to both hooks during the move (a push, a tag, a pull request, a release or
  a comment) starts one Run when its second copy arrives within an hour of the first, in either
  order; a copy an older server takes during a rolling upgrade is not matched and starts its own
  Run. Within that hour a delivery with the same payload counts as a copy and starts nothing,
  including a replay from Forgejo and a tag pushed again at the same commit; for an hour after a
  repository's hook moves, every delivery to it is checked this way. After the hour, a replay of
  such a delivery starts its Runs again, except a replay of one answered 502: until its record is
  pruned (`SCARAB_RETENTION_WEBHOOK_DELIVERY_DAYS`, 30 days by default), that replay starts only the
  Pipelines the first try left undecided. A repository whose move keeps failing may keep both hooks,
  and there an event with the same payload as one more than an hour old can start two Runs. A
  delivery id that starts with `hook-move:` is refused with 400. Each start, on every replica, warns
  of Forgejo repositories whose hook has not moved, and the org page marks them; unset the old
  secret once none is listed. The org repositories API adds `webhook` (`own`, `shared` or
  `missing`), `managed_by_config`, `shared_webhook_open` and `shared_webhook_closes_at`. A
  connection declared in the config needs a token that may manage the repository's hooks.
  `SCARAB_FORGEJO_WEBHOOK_SECRET` is needed only until every hook has moved. At the first start
  every enabled Forgejo repository gets a hook on its connection's endpoint, also one enabled
  without a webhook. A connection declared in the config gets its hook registered again at a start
  when the forge no longer has it. Migrations 0125 and 0128 record which hooks moved and when; to
  roll back, run `rollback/0132_revert.sql` and the scripts it names in turn down to
  `rollback/0124_revert.sql` (0.14.0 adds migrations 0124 to 0132), then register each Forgejo
  repository's webhook again by hand, because the older server answers the moved hooks with 404. For
  a connection declared in the config, also recreate the shared hook by hand, as
  `rollback/0125_revert.sql` says.
- **Project names are matched ignoring case, so stored grants, overlays, Policies and role bindings
  typed in another case start to apply.** A privilege grant for `web-api` now applies to Runs of
  `Web-API`, so a grant that never worked can let a Project run a privileged image after the
  upgrade. Before you upgrade, list each Environment's privilege grants and overlays and each
  Project Policy whose Project name differs in case from the repository's, and delete the ones you
  do not want. Where two spellings of one Project collided in one Environment, migration 0126 keeps
  the row spelled as the bound Project, else the one updated last, and moves the others to the table
  `environment_project_case_duplicates`; to roll back, run `rollback/0126_revert.sql`. An overlay or
  grant for a name that is not a Project of the org is now refused with 409, so enable the
  repository before you write them. A role binding on `web-api` now reaches `Web-API`, so a role an
  admin granted on a misspelt name gives that role after the upgrade: before you upgrade, review
  role bindings whose Project differs in case from the repository's. Migration 0129 keeps one
  binding per person and spelling group and moves the others to `rbac_binding_case_duplicates`; to
  roll back, run `rollback/0129_revert.sql`. `PUT /v1/orgs/{org}/bindings` for a project that is no
  enabled repository answers 409. A second spelling of an enabled repository is refused when it is
  bound, declared in the config or found by a re-sync, within one org. Two spellings bound before
  the upgrade do not stop the start; the start lists them on every connection, and you remove the
  spelling the forge no longer names: on a connection added in Settings, disable it; on one declared
  in `scarab.connections`, take it out of `repos:` and delete its `forge_repos` row (see "Two
  spellings of one repository" on the Deploy with Helm page). During a rolling upgrade, an older
  server's write of a second spelling of a Project that already has a row (overlays and grants,
  secrets, role bindings, library trust) fails on the new unique index: a binding `PUT` or `DELETE`
  answers 400 and a forge import of that scope fails whole. Finish the rollout before you edit
  these.
- **A library trust names its source ignoring case in the host, owner and repository**, as a
  Policy's source pattern does; the file path keeps its case. A trust stored in another case of
  its owner or repository starts to apply at the upgrade. Where two spellings of a source held the
  same grant, migration 0130 keeps the newest and moves the others to the table
  `library_trust_case_duplicates`, and the server logs their count at start; to roll back, run
  `rollback/0130_revert.sql`. A server before 0130 that trusts a second spelling of a source
  already trusted with that grant gets an error.
- **When the forge says someone has left an org, Scarab takes away what a forge import gave them
  there.** See Security.

### Security

- **A Forgejo connection has its own webhook secret.** One server-wide secret was sent to every
  connected Forgejo, so the admin of one Forgejo could sign a push for another org's repository
  and start a Run there. Each connection now signs with its own secret, and a delivery reaches only
  repositories enabled through that connection. A delivery signed by one forge no longer starts a
  Run in a repository bound through another kind of forge. The old shared secret signs deliveries
  for at most seven days after the upgrade; until then the start and the org page name each
  repository it still reaches as a security exposure. A connection declared in the config whose
  base URL changes gets a new webhook secret, deleted before the new URL is stored, and its hooks
  are registered again. A delivery on a
  connection's endpoint is recorded under that connection, so one connection's delivery ids cannot
  mark another's deliveries as copies.
- **When the forge says someone has left an org, Scarab deletes the role bindings a forge import
  gave them there, removes them from the org's Environment approver lists, and revokes their API
  tokens scoped to the org.** Roles an admin granted stay. An approver stays on a list when removing
  them would leave it empty, which releases the gate with no approval, or leave fewer approvers than
  the Environment requires; the event says why. Each removal is made in one transaction with its
  event, so a removal the security log cannot record is not made and is tried again. Renaming an org
  on GitHub or Forgejo takes nothing away: a Forgejo connection records its org's immutable id, read
  with the connection's own credential, a GitHub org is asked about under the name its App
  installation has now, and a 404 counts as "not a member" only when the org still answers under
  that name. A Forgejo org list cut short counts as no answer. Each removal is a `left_org.*` event
  in the org's security log, with caller `server:forge_membership`. The forge says so through the
  background listing on a host with more than 5 GitHub org connections, or through the membership
  check at the person's next sign-in, so on other hosts and on Forgejo the person's tokens work
  until then. Someone who left before the upgrade is not offboarded. An existing Forgejo connection
  records its org's id at the first sign-in that needs it, a re-sync or an assign; until then a name
  missing from the person's list takes nothing away, and each sign-in warns naming the org. Check
  the account id on the connection's row after the upgrade.
- **A crown jewel's request body is checked before the passkey is asked for.** A body the handler
  would refuse, such as an unknown key, a secret name a pipeline cannot reference or an empty
  value, is 400 at once instead of 403 `step_up_required`. So is a strict query of a crown jewel,
  such as a `DELETE` of a secret, an Environment, a role binding or a connection.
- **In an Environment with approvers, a step the Run's stored pipeline does not describe is
  refused before approval**, as the approve route already refused it.
- **An Environment approval gate held by its wait timer checks again when the timer runs out.** If
  the Run's ref is no longer allowed or the Environment's approvers changed while it waited, the
  gate fails with the reason. A timer an admin lengthened while it waited fails the gate at the old
  time instead of releasing it early; a rerun of the gate asks the approvers again. `gate.resolve`
  Policies decide each approval again at the release, so a Policy added while the gate waited
  applies.
- **An approval on an Environment approval gate counts only while its approver holds write on the
  Project**: a role binding on the Project, under any spelling of its name, or on its org, or an
  owners entry that names them by id or handle. It also stops counting when the org's security log
  records that the approver left the org after approving and was kept on the approver list. This is
  checked at every approval and when the wait timer releases the gate; when the approvals that still
  count no longer meet the rules, the gate does not release, and the reason names each approver and
  why. An owners entry matched by a verified email cannot be checked after sign-in: while the server
  has one, approvals are not checked for write at all (the left-the-org rule still applies). Name
  owners by id or handle to have every approval checked. An approver kept on the list after leaving
  who approves again is judged by the write rule, at the approval and at the timer release alike.
- **A dispatch could read its pipeline from a branch other than the one its Run records.** The
  `pipeline` went into the forge URL as typed, so `.scarab/deploy.yaml?ref=x&y=` read branch `x`'s
  file while the Run was recorded at the requested ref and admitted by its Environment's
  `allowed_refs`, and a `..` path asked the forge for a file outside the repository through the
  interface endpoint, which needs only the Read role. Both forge adapters now encode each path
  segment and the ref, and refuse an empty, `.` or `..` segment without asking the forge.
- **A push from a repository deleted and created again under the same name starts nothing.**
  Scarab records each enabled repository's id on the forge, read with the connection's credential
  when it is enabled, its webhook is registered, at a re-sync and, for a connection declared in the
  config, at the start. A delivery whose repository id differs is ignored and logged. Disable and
  enable the repository to make the new one the Project. Renames are not followed; the server logs
  them. A repository enabled before 0.14.0 takes deliveries as before until its id is read.
  Migration 0131 adds the id and a trigger that clears it, and the recorded hook, when any server
  version moves the binding to another connection; to roll back, run `rollback/0131_revert.sql`.
- **A repository deleted on the forge and created again under an enabled name fires no cron slot and
  takes no manual run.** Each due slot is recorded as a refused run that names both forge ids, and a
  dispatch answers 409. Neither reads the new repository's pipelines, though the pipeline catalog
  still lists them.
- **A Forgejo connection's account id is read by the org's name only when an admin names the
  account** (create, or assign to an Org), **or when the account owns a repository enabled through
  the connection whose recorded forge id the forge confirms.** Before, the first re-sync or sign-in
  kept whatever account held the name, so an org renamed with its old name taken by another org had
  its members offboarded at their next sign-in. An id counts as proof only when it was read while an
  admin enabled the repository, registered its webhook or re-synced the connection; ids read at the
  server's start do not, so a connection declared in `scarab.connections` records no account id, and
  leavers are not offboarded through it.
- **Webhook delivery ids that contain `:` are refused**, so a holder of the shared Forgejo secret
  cannot write ids in a connection's key space.
- **A misspelt key no longer releases an external gate.** `{"pass": false}` released it.
- **An overlay or Policy for a Project typed in another case was shown but not enforced.**
  `web-api` did not match `Web-API`, so an overlay that added approvers was not in force. See the
  Breaking changes entry on Project names.
- **Setting a plugin link slot for the first time asks for a passkey.**
- **An upgrade to the installed plugin version that records another source asks for a passkey.**
- **Forgejo errors no longer quote the forge's response body**, the address or the parser's text;
  the server log has them, and a forge answer over 16 MiB names only its status class. A Forgejo
  base URL must be an http or https URL with a host, and no credentials, query or fragment. Scarab
  does not restrict which host a connection names, so an org admin can learn whether an address
  answers, and whether with 401, 403 or 404.
- **Two creates of one Forgejo connection at once leave one.** A role binding in the reserved org
  `_forge` is refused.
- **A Project's Policies are authorized and saved under the Project as the repository spells
  it**, and a Policy for a name that is no Project is refused with 409. A role on any spelling of a
  Project's name reaches its Policies and its secrets (see the Breaking changes entry on Project
  names).
- **Refusing someone who is not an approver no longer lists the Environment's approvers.**
- **An empty `SCARAB_GITHUB_WEBHOOK_SECRET`, `SCARAB_FORGEJO_WEBHOOK_SECRET` or
  `SCARAB_GATE_TOKEN_SECRET` counts as unset**; an empty gate token secret turns external gate
  tokens off.
- **An org whose GitHub App connection has no installation recorded no longer keeps members
  nobody can check.** A sign-in counts the person as not a member, and the background pass removes
  the org's membership rows on every forge host and logs a warning naming the org. The member
  listing lists only the installation's own org.
- **Moving a plugin's storage asks for a passkey each time, also after the storage was removed.**
  Removing an installation's storage and then setting another claim or mount path needed no passkey,
  so two calls moved a plugin to any claim. The installation now keeps its last storage when the
  storage is removed, until it is uninstalled, and the plugin's page names it. Setting a claim or
  mount path other than the one it has, or had last, asks for a passkey, and a passkey given for
  another action does not count. Adding storage to an installation that never had any, setting the
  last storage again, and removing storage need none. A change that loses a race with another
  admin's is answered 409 and saves nothing. Migration 0124 adds the table of last storages and
  fills it from the current storage; to roll back, run `rollback/0124_revert.sql` before
  `0123_revert.sql`. During a rolling upgrade an older replica still sets storage on an installation
  without storage with no passkey: finish the rollout before you rely on it, and check the storage
  changed during it.

### Features

- **A library step may take `registry_auth` from one of its boolean inputs:**
  `registry_auth: ${{ inputs.push }}`. Scarab decides it when the Run is created, and a value not
  known then counts as `true`. The compiler refuses any other expression, an input that is not
  boolean, and this form in a step written in the pipeline file. The build library release that
  requires 0.14.0 uses it in its push step, so a build with `push: false` asks for no registry
  credential, shows no "no registry credential" notice, and a `registry_auth_only` placement
  profile routed to its push step is left out instead of refusing the Run
  ([Libraries](https://thulasi-ram.github.io/scarab-ci/usage/libraries/#trusting-a-library-with-the-registry-credential)).
- **A library can name the Scarab versions it works with:** `requires: { scarab: ">=0.14.0" }`.
  A server outside the range refuses the library at fetch, install and Run creation with a
  message that names both versions ("library `scarab-ci::image::build` needs Scarab >=0.15.0;
  this Scarab is 0.14.0"), even when the rest of the library uses syntax that server cannot parse.
  A library with no `requires:` works on any version
  ([Libraries](https://thulasi-ram.github.io/scarab-ci/usage/libraries/#requiring-a-scarab-version)).
- **`scarab run --reason` and `--sha`, and `scarab retry`.**
  ([Runs](https://thulasi-ram.github.io/scarab-ci/usage/runs/#from-the-cli))

### Enhancement

- **The Run page says what a step got less of than its pipeline declared, and the server logs
  it.** A WARN names the run, the step and the reason, and the Run page shows it on the step and
  in one notice for the run: secrets and the OIDC token withheld from code from a fork or before
  approval, forge write access cut to read, no registry credential, results files not read,
  artifact globs that matched nothing, `resources:` a placement profile replaced, and a deploy
  Run's queued `cancel-in-progress`. The notices about results need the new sidecar image.
- **A forge host with more than 5 GitHub org connections lists their members in the background.**
  Every 6 hours one server lists each org's members with its installation token and replaces the
  org's Members rows from the list, so someone who left drops off without signing in again.
  Sign-in on that host asks GitHub nothing, except for someone not yet recorded in any of its
  orgs. An org whose list fails keeps its rows until the next listing.
- **The org secrets page lists secrets left under removed Environments**, each with a Delete
  button.
- **A run started by a push, pull request, tag or comment takes its inputs' defaults**, as a
  dispatch or cron run does. Its steps get `SCARAB_PARAM_*` for them, and a library's `when:` and
  `registry_auth: ${{ inputs.x }}` are decided with them.

### Bug Fixes

- **A library step's `when:` reads the trigger's `event`.** Run creation decided such a `when:`
  with no event, so `event.branch == 'main'` failed the Run and `has(event.branch) && ...` skipped
  the step on every branch. It now reads the same event a pipeline's own `when:` reads. For
  `event.changed_paths` Scarab asks the forge for the list, and while the list is unknown a
  `when:` that needs it counts as true. A library `when:` also no longer fails the Run because an
  input it does not read has no value until the step launches, such as one bound to
  `${{ event.repo.clone_url }}`.
- **A boolean input whose default is written `"false"` starts unchecked in the Run dialog.** The
  dialog read the string as true and dispatched `true`. The compiler now stores the default as a
  boolean, and the dialog reads one as the server does. Numbers and empty strings go as typed.
- **Rerun, Retry, Cancel, Approve and Reject show the server's reason when it refuses**, including
  "approval recorded, but the gate does not release". A dispatch that gets no answer says the run
  may have started.
- **"New run with these inputs" on a pull request's run warns before it runs.** A run started at a
  commit is code from a fork, and its steps get no secrets.
- **Approve and Reject work on a gate that waits behind a step whose failure is allowed.**
- **On an Environment approval gate, someone who is not one of its approvers is refused** before
  any passkey is asked, and the approval count shows only approvals that count.
- **A gate's note on the Run page belongs to its current wait**, so after a Rerun it no longer
  shows the previous wait's "rejected" or approval count.
- **The dashboard calls a Fork Run approval gate "code from a fork, started by" a person**, not a
  pull request by an author.
- **A rerun into an Environment with no approvers checks its allowed refs again**, and is refused
  with the text the approvers case gives.
- **A plugin upgrade that needs no passkey can no longer put back an older image** that another
  upgrade replaced meanwhile; it answers 409. An upgrade to the version installed replaces,
  approves and restarts nothing; it records the commit the manifest was read from.
- **The plugin upgrade review and passkey prompt say what a changed endpoint operation may now
  use**, and the dialog names each config value, connection credential and link URL the upgrade
  deletes instead of saying they are kept. Binding a connection slot that an upgrade dropped at the
  same moment stores nothing.
- **Saving Environment protection, eligibility or an overlay from a form opened before another
  admin's change is refused** with 412; reload and save again.
- **Secret errors show the server's text.** Allowed refs that can never match, such as `main` for
  `refs/heads/main`, show a warning.
- **An org connected to one forge cannot add a connection to another.**
- **Disable repository and Remove connection say what they do:** the repository stops running, and
  its overlays, grants, secrets and role bindings stay.
- **The secrets-withheld warning in the server log no longer repeats at every retry.**
- **The Run page lists nothing withheld for a skipped step.**
- **A tag or release delivery's Run has `event.sha`**, in templates and in a trigger's or step's
  `when:`: the commit the tag pointed at when the delivery arrived.
- **A repository's runs, refused triggers and schedules, the runs list across orgs and the gate
  lists include a Project's Runs under any spelling of its name**, as a role on the Project covers
  every spelling. A secret coverage marker under another spelling silences its cell, and the
  project run cap counts Runs under every spelling. The org is compared as written. Migration 0132
  builds an index on `runs` with `CREATE INDEX CONCURRENTLY` while the server starts, so Runs go on
  during the build, which takes longer on a large `runs` table; a build that fails is made again at
  the next start, and `rollback/0132_revert.sql` drops it.
- **The 0126, 0127, 0129 and 0130 rollback scripts restore a set-aside row only while its kept row
  is still there**, so a trust, overlay, grant, secret or binding removed on 0.14 does not come
  back.
- **Enabling a repository moved off another Forgejo connection replaces its old hook.** The 410
  answer and the start's warnings no longer advise a re-sync, which does not register webhooks.
- **A Forgejo connection assigned to another org drops the old org's account id and login.** A
  connection declared in `scarab.connections` whose `base_url` moves to another Forgejo forgets
  each repository's forge id and hook, and its account id and login, so the start registers new
  hooks and reads the new ids.
- **"New run with these inputs" opens the run's pipeline file**, also when its `name:` differs
  from the file name.
- **`deploy.yaml` and `deploy.yml` side by side are two pipelines.** A bare name that matches both
  is refused, naming both files. A forge error reading a pipeline is shown as the forge's error,
  not as "pipeline not found" or an empty catalog.
- **An inline `POST /v1/runs` step with `gate: manual` is refused** instead of running as an image
  step.
- **The Run dialog keeps the server's text**, and sends a ref that is both a branch and a tag
  qualified.
- **The Run page says "waiting for a decision" on an Environment approval gate whose Environment
  has no approvers.** The Run API marks such a gate with `approvers_needed`.
- **A Run's Policy decisions and Approve's answer name approvers by handle**, not by id, and
  Approve checks the gate and its wait before it asks for a passkey. An external gate's release
  checks its token before saying whether the step is an external gate.
- **When the Run page fails to refresh after an approval, it keeps the note saying the approval
  was recorded.** The tooltip on a gate's wait timer says what it counts.
- **A step that declares no `results:` no longer fails when what it wrote under `/scarab/results`
  is not delivered**; its page says so. Results over 2 MiB fail the step as a config failure, like
  results over 64 KiB, instead of dead-lettering the Run. The results sidecar names
  sub-directories and dotfiles it did not read, and the local executor names result files it did
  not read and says once that it does not collect artifacts.
- **Both Forgejo endpoints answer a delivery with no signature or a malformed one 401**, and one
  with no delivery id 400, before the signature is checked. Deliveries for a repository that is
  not enabled, unsupported or unreachable are logged, and bad signatures at most once a minute
  with a count. A Forgejo delivery is checked for copies for as long as its repository's hook is
  shared, and an unfinished delivery at any age.
- **Two registrations of one Forgejo repository's webhook at once leave one hook.** The startup
  move, **Register webhook**, a re-sync and enabling a repository could each make a hook at the
  same time, and the repository kept both, so every event was delivered twice and started two
  Runs. Registration now lists the hooks after it makes its own, reads every page of the list, and
  keeps only the newest at the connection's endpoint. Registrations that each make the connection's
  webhook secret at once sign with the first one stored, so the hook kept no longer answers every
  delivery with 401.
- **The list of secrets left under a deleted Environment, and the refusals that name a repository's
  secrets, use the repository's spelling.** Where a repository's values were stored under names
  that differ only in case, the list, an Environment delete refused while secrets remain, and a new
  Environment refused over secrets an earlier one left showed the spelling first in byte order,
  such as `WEB-API` for `Web-API`. A repository that is no longer in the org keeps that stored
  spelling. The list is sorted by the names it shows.
- **Discard changes on an Environment reads it again**, so the next Save is no longer refused
  with 412.
- **A run start or secret write refused with no text shows the status**; a 5xx says the run may
  have started. An approve refused before a re-armed gate opens its wait is shown.
- **"New run with these inputs" keeps large integers and `1.0`**, and a short SHA in the launcher
  gets the code-from-a-fork notice.
- **The overlay dialog saves during a rolling upgrade.**
- **Build library: a build that fails on lchown in the process sandbox names the id limit.**
- **The runs list across orgs is no longer cut short by Runs the caller cannot read.**
  `GET /v1/runs` read the newest Runs on the server and then dropped the ones the caller may not
  read, so on a server with several orgs, newer Runs elsewhere could push the caller's own off the
  page and leave it short or empty. The query now reads only the orgs and repositories the caller
  may read, with an API token's scope and role applied, so the page holds the caller's newest Runs.

### Tests

- **`every_eager_feed_is_counted` counts only its own Pods.** It read a counter every test in its
  binary bumps, so under `cargo test`'s threads and a loaded machine it failed (8cff1e8).
- **The Argo CD pass of `just test e2e` waits for its fake Argo CD.** The fake's Pod is Ready only
  once its server answers, the port-forward to it is started again if it exits, the health check
  gets a minute instead of 15 s, and a failure prints the port-forward's output (68dc9de).

## [0.13.2] - 2026-12-05

### Enhancement

- **A button that starts a request shows that it is running.** From the click until the request
  ends, the button shows a spinner and its label in the "-ing" form ("Enabling…", "Saving…"), keeps
  its width, and is disabled, so a second click sends nothing. On the org page, Enable runs per
  repository and its result shows in the repository's row.
- **The Run page says when a run's steps get none of the secrets they declare.** A run treated as
  code from a fork (a fork's pull request, or a run started at a commit rather than a branch or
  tag) starts the steps that declare `secrets:` without them. The Run page now says so, and so
  does each such step; the server logs a warning with the run and the step at the step's first
  try. `GET /v1/runs/{id}` has `secrets_withheld` on the run and on each such step.
- **A dispatch of a commit that an Environment refuses says what to do.** The refusal adds that a
  commit matches no branch or tag pattern and that a run started at a commit is treated as code
  from a fork, so dispatch the branch or tag instead.
- **The run form reads the commit a dispatch runs.** The pipeline list and a pipeline's inputs
  resolve a ref as a dispatch does, so `HEAD` reads the default branch's commit and
  `refs/heads/<name>` reads the branch.

### Bug Fixes

- **Manual runs from the web UI were refused by an Environment's allowed refs, and got no
  secrets.** The Run dialog sent the commit the form was read at as the ref, so an Environment
  that allows only `main` refused the run, and a run it let through was treated as code from a
  fork: its steps got none of their secrets and an OIDC subject of `env/none`. The dialog now
  sends the branch or tag, plus the commit as `sha`. The dispatch API takes the optional `sha`
  and answers 409 with the code `dispatch_ref_moved` when the ref no longer points at it, and the
  dialog then offers to read the form again. A commit `ref`, full or short, with another `sha` is
  a 400. "New run with these inputs" on a run started from the web UI before this fix still sends
  that run's commit; start it from the launcher and pick the branch instead.

## [0.13.1] - 2026-12-04

### Security

- **Changing a plugin link that is or was set asks for a passkey, each time.** An org admin who
  sets a link slot to a base URL other than the one it has, or had last, confirms that change with
  a passkey; a confirmation for another action does not count. A slot never set, or set again to
  its last base URL, needs none, and nor does clearing one. A cleared slot, and one an upgrade
  dropped, keep their last base URL until the plugin is uninstalled. An upgrade whose manifest adds
  a link slot asks for a passkey, as an install does. Migration 0123 adds the table of last base
  URLs and fills it from the current links; to roll back, run `rollback/0123_revert.sql` before
  `0122_revert.sql`. During a rolling upgrade an older replica still sets and clears slots with no
  passkey: finish the rollout before you rely on it, and check the link slots changed during it.

## [0.13.0] - 2026-12-04

### Breaking changes

- **Finish the upgrade before you install a plugin with a page.** An older server cannot read an
  installation whose manifest has a `ui` list: during a rolling upgrade, an old replica's reads of
  that org's plugins fail with a store error, and so do its checks of the gates that plugin
  releases. The chart's default `strategy: Recreate` stops
  every old replica first; with `RollingUpdate`, finish the rollout before you install or upgrade
  to a plugin with `ui`. Migration 0121 runs on start and adds the frame sessions table. Its
  revert (`rollback/0121_revert.sql`) refuses while any installation, or any entry of an
  installation's version history, has a `ui` list: uninstall those plugins first, which deletes
  their history. An older server cannot read a manifest with `links` either: finish the rolling
  upgrade before you install or upgrade to a plugin whose manifest has `links`. Migration 0122
  adds the table of link slot base URLs. To roll the binary back, run its revert
  (`rollback/0122_revert.sql`) first; it refuses the same way while any manifest, current or in
  the history, has `links`. Run it before 0121's.

### Features

- **A plugin can show its own page on the Run page.** A plugin whose manifest lists `ui` pages
  shows them in a sandboxed frame below the step it releases a gate for (`step_panel`) or below
  the step graph (`run_panel`), and only on Runs that use it. The frame gets a short-lived token
  for the plugin's data calls and cannot act as the viewer or read Scarab. Installing one asks an
  org admin, as any plugin does. The page opens links only through the link slots its manifest
  declares (`links`), and only right after the viewer clicks in it: it names a slot and a path,
  and an org admin sets each slot's base URL on the plugin's settings page. See
  [Plugin UI (framed)](https://thulasi-ram.github.io/scarab-ci/usage/plugin-ui/).
- **Count plugin frame requests per viewer behind a proxy.** Set `scarab.clientIpHeader`
  (`SCARAB_CLIENT_IP_HEADER`) to the header your proxy writes the client's address into, such as
  `X-Real-IP` from ingress-nginx or `X-Forwarded-For`, and `scarab.trustedProxies`
  (`SCARAB_TRUSTED_PROXIES`) to the CIDR ranges your ingress controller connects from. On a
  connection from those ranges the frame routes' per-address limits count the last entry of that
  header, with a port and IPv6 brackets removed, and the connection's address when it is missing
  or is not an IP address; any other connection counts as its own address. List the ingress
  controller's range only: a range that also holds step Pods lets a step write the header and
  choose its own address. Unset, the default, the limits count the connection's address, so every
  viewer behind a proxy shares one count. A data call with a live frame session counts against
  its session and installation only, never its address. Only name a header your proxy overwrites
  or appends to; `Forwarded:` is not read. A value that is not a header name, or a header without
  trusted proxies, stops the server from starting. See
  [Limits and refusals](https://thulasi-ram.github.io/scarab-ci/usage/plugin-ui/#limits-and-refusals).

### Enhancement

- **The dashboard's "Waiting on you" rows read as lines from one left edge**: the repository and
  the Run's number, then the pipeline and the title, then the gates. The "approve" pill left the
  rows; rejected and expired gates use the same lines.
- **The Run page's header reads repository, number, pipeline, then title**, each on its own line,
  with the status and actions on the first line. Trigger, commit, author, Environment, start,
  duration and the Run's ID sit in one row of labelled facts. Waiting gates and the Policies line
  share one card, and a Run with neither has no empty space for them. On a phone the pipeline
  now shows and long names wrap.

## [0.12.0] - 2026-12-04

### Breaking changes

- **Finish the upgrade before a pipeline uses `allow_failure`.** An older server cannot read the
  stored pipeline of a Run that uses `allow_failure` or `run.steps`. During a rolling upgrade an
  old replica refuses such a Run's steps or ignores `allow_failure`, so a failure it settles fails
  the Run, with one exception: a retried step that was an allowed failure, and that the old
  replica fails without starting (a shared service it `uses:` was not ready), keeps the earlier
  mark and reads as allowed. The chart's default `strategy: Recreate` stops every old replica
  first; with `RollingUpdate`, scale to one replica before you upgrade. Migrations 0119 and 0120
  run on start. 0120 adds nullable columns for a Policy's YAML; during a rolling upgrade an old
  replica's save of a Policy leaves its YAML behind, and that YAML is then not shown.

### Security

- **Adding an enforced plugin list asks for a passkey.** An enforced `plugins_allowed` Policy lets
  the gates it names run, so adding one, at the org or a project, now needs a step-up, as
  changing an enforced Policy already did. So does changing an audit-mode Policy into one. Before,
  an org or project admin could add one without a passkey. The passkey prompt for a change to an
  enforced plugin list now names the plugins the list lets run, as the prompt for adding one does.

### Features

- **A step can fail without failing the Run.** Set `allow_failure: { exit_codes: [1] }`, or
  `exit_codes: any` for 1 to 125, on a step. When it fails with a listed code after its `retry:`
  budget is spent, it shows Failed with a mark, and a Run whose only failures are allowed
  succeeds. A timeout, a process killed by a signal and an infrastructure failure still fail the
  Run. See
  [Allowing a step to fail](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#allowing-a-step-to-fail-allow_failure)
  (ADR-0088).
- **Edit Policies as YAML, and import and export them.** The policy editor has a YAML view next to
  the form; a Policy saved from YAML, or imported, keeps its text and its comments, and saving
  from the form drops them. **Import YAML** on the Policies list previews a file of Policies (new,
  changed, unchanged or an error per document) and saves the new ones and the changes to
  audit-mode Policies. What it does with a change to an enforced Policy is read from the live
  Policy: an enforced library or plugin list changed into the same kind of list is saved after
  the row lists the entries it adds and removes, and needs a passkey unless a step-up window is
  open; any other change to an enforced Policy opens in its editor. **Export YAML** downloads every org Policy as one file,
  which imports back as unchanged (except, once, a Policy saved from the form whose YAML holds a
  `#`); an import reads at most 256 KiB, so a larger export is imported in parts. Save stays off
  while nothing has changed, and the server refuses such a save with a `409`. The YAML may not
  use anchors, aliases, tags or directives, nest more than 64 levels, or hold NUL, U+2028,
  U+2029, U+0085 or a carriage return not followed by a line feed; a byte order mark at the start
  of a document is dropped. See
  [Edit as YAML](https://thulasi-ram.github.io/scarab-ci/usage/policies/#edit-as-yaml) and
  [Import and export](https://thulasi-ram.github.io/scarab-ci/usage/policies/#import-and-export).

### Bug Fixes

- **A refused trigger's reason is on hover.** In the runs list, the reason a trigger was refused,
  its fix and any other errors open in the card on the Refused word instead of a line under the
  row, and the row highlights on hover like the others.

- **A NUL character in a Policy or in a Policy change's `reason` is a `400`.** On Postgres it
  failed the save with a `500`; the in-memory store accepted it.

## [0.11.3] - 2026-12-03

### Bug Fixes

- **With BuildKit's process sandbox on, a build can give files to 65532 or 65534.**
  The build container's `/etc/subuid` and `/etc/subgid` held one range, `user:1001:64535`, so
  ids 64536 to 65535 had no mapping inside BuildKit, and a layer or `COPY --chown` with such an
  owner failed with `lchown: invalid argument` (measured on EKS 1.35, dfa1b5f). They now hold two
  ranges, `1000:1:999` and `1000:1001:64535`, so ids 0 to 65534 have a mapping, `nonroot` (65532)
  and `nobody` (65534) included; on EKS a `COPY --chown=65534:65534` and a `RUN chown` to 65532
  and 65534 then worked. A file owned by 65535 is expected to fail to unpack. The lines name
  the build user by uid, so an image that gives uid 1000 another name still matches. The
  sandbox is still off by default; see
  [Build steps and user namespaces](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#build-steps-and-user-namespaces).

## [0.11.2] - 2026-12-03

### Features

- **A Dockerfile `RUN` in the build library can run without seeing BuildKit's processes.** Off by
  default; set the chart value `scarab.build.processSandbox: true`
  (`SCARAB_BUILDKIT_PROCESS_SANDBOX=true` on the server) to turn it on, after you move each org's
  installed build library to a commit that reads the variable; see
  [Build steps and user namespaces](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#build-steps-and-user-namespaces).
  By default a `RUN` shares buildkitd's PID namespace and can list buildkitd, rootlesskit and
  buildctl (dfa1b5f). With the setting on, each build step's Pod runs in its own user namespace
  (`hostUsers: false`) with an unmasked `/proc` on the build container, so BuildKit gives each
  `RUN` its own PID namespace and `/proc`.

  It needs user namespaces for Pods on the nodes that run build steps (Kubernetes 1.33, containerd
  2.0 with runc 1.2, Linux 6.3, or later). On a cluster without them, or with a placement that
  sets a host namespace, a build step fails; in the cases the docs page lists it fails at once,
  without a retry, and names the chart value that turns the sandbox off. With it on, ids inside BuildKit run 0 to 64535, so a base image with files
  owned by 65532 or 65534 is expected to fail to unpack; we have not measured this yet.

## [0.11.1] - 2026-12-03

### Breaking changes

- **A step that names no placement profile gets the profile marked `default: true`.** The
  `default` flag was read by nothing, so such a step got the baseline only, though the docs and
  ADR-0055 say it lands on the default profile. It now gets the baseline and then that profile,
  and so does a shared service's Pod. Like the baseline, it reaches every step that names no
  profile, fork pull request and library steps included, with whatever ServiceAccount it sets
  (a shared service's Pod does not get the ServiceAccount). If your placement config marks a
  profile `default: true`, check before you upgrade that every such step, and every shared
  service, should run with it. When more than one profile is marked, only the first applies, and the
  server warns about it when it loads the config. The server also warns when the default profile
  sets `serviceAccountName`, `serviceAccount` or `automountServiceAccountToken: true`. See
  [Placement & resources](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#placement--resources).
- **The placement baseline and the default profile reach shared service Pods.** The baseline
  reached step Pods only, and the default profile reached no Pod (see the Bug Fixes entry for
  a61acc9). A baseline or default profile that sets
  `hostNetwork: true` now fails every shared service: the service's launch is refused, and each
  step that uses it fails. A Pod-level `securityContext.runAsUser` in the baseline or default
  profile now applies to a shared service that sets neither `run_as_user` nor `run_as_root`, in
  place of the user its image names, so an image that must start as its own user may fail to
  start. Check both before you upgrade.

### Bug Fixes

- **A shared service's Pod gets the operator's placement and default resources.** The service
  Pod was created without them, so on a cluster whose nodes are all tainted it stayed Pending
  until the service failed (a61acc9). It now gets the baseline's and the default profile's
  tolerations, node selector, affinity, labels, annotations and the rest of the Pod-level
  fields, as a step Pod does. The operator's `default_resources` become the `service`
  container's requests, with no limits, so a database that needs more memory than a step's
  default is not OOM-killed; a cluster policy that requires limits still refuses service Pods,
  as it did in 0.11.0. The service Pod does not get the layers' ServiceAccount: the service
  image runs under the namespace's `default` ServiceAccount, so it does not get a cloud role
  through it, and an image pull secret attached to the baseline's ServiceAccount is not used
  for the service image; put it in the baseline's `imagePullSecrets`. It keeps its
  `restartPolicy: Always`, and does not get the layers' `activeDeadlineSeconds`,
  `readinessGates`, or a `scarab.io/` label it was not built with. A baseline or default profile
  that changes the service Pod's name or its own labels, or sets `hostNetwork: true`, refuses
  the launch: the service fails at once, and each step that uses it fails with the reason. See
  [Placement & resources](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#placement--resources).
- **A step whose shared service failed says why.** The step failed with "shared service(s)
  `db` never became ready" whatever the cause. It now names the cause, as the Run page's
  Activity shows it: not ready within the deadline (with what the cluster reports, such as
  `Unschedulable` and the scheduler's message), a launch that was refused (with the reason) or
  kept failing (the error itself is in the server log only), or a service that stopped being
  ready.
- **A shared service that fails, and the teardown of a Run's services, are logged.** A service
  whose Pod stayed Pending failed at its readiness deadline and its Pod, Service and NetworkPolicy
  were deleted with no line in the server log (0f1ebb2). The server now logs at WARN, with the
  Run, the Take and the service, when a service fails and why. When a Run ends it logs one INFO
  line for its services' teardown, with the Run's status, naming the services whose Service is
  kept while a Step that uses it may still run. When a Rerun starts a new Take it logs one INFO
  line per service of the earlier Take. It logs WARN when a teardown fails or is abandoned. A
  launch refused by Scarab's own checks (the `scarab-step-pods` admission policy, or placement
  layers a service Pod may not take) now fails the service at once instead of at the readiness
  deadline. A denial by any other admission policy is retried until the readiness deadline, as
  before.
- **The server log names why a pushed pipeline file does not compile.** The line read only
  `no pipeline run: a pipeline file does not compile` (2233e9c). It now carries the file's
  compile errors, one line per file, each cut to 2 KB, for at most 10 files and one more line
  counting the rest. Each line names the commit (`sha`: a push's pushed head, a pull request's
  head), the one the `failure` check is posted on. The author sees every error, as before, in the refused Run on the
  repository's Runs page and in the `failure` check on the commit, which links to that page.
- **Two log lines say what happened instead of warning.** The line each step Pod with inputs
  logged at WARN about the workspace fetcher is now at DEBUG: it is normal operation. A log read
  on a node whose kubelet has no serving certificate yet (a node created seconds before, where
  the API server answers 500 with `remote error: tls: internal error`) now logs "the node's
  kubelet is not serving yet; retrying" with the kubelet's address, in place of "read failed".
  The kube client's own ERROR line for that 500 is still logged.
- **A plugin upgrade and the kill switch are logged at INFO.** They were logged at WARN, though
  each is an org admin's action and not a fault, and the installation keeps who did it. Binding
  and unbinding a plugin connection stay at WARN: the log line is the only record of an earlier
  binding and of an unbinding.

## [0.11.0] - 2026-12-02

### Breaking changes

- **Do not run old and new server replicas side by side for this upgrade.** A Rerun, a Retry and
  a cancel are now one database write, and a Run's shared service has a Service of its own (both
  below); an old replica does neither. The chart's default `strategy: Recreate` stops every old
  replica first; with `RollingUpdate`, scale to one replica before you upgrade. Let running Runs
  that use shared services finish first. Migrations 0115 to 0118 run on start.
- **A GitHub App needs the Organization permission Members: read** for an org's Members page to
  list members who hold no role. Until an installer approves the permission update, the forge
  connection's preflight reports it as a recommended gap, those members are not listed, and
  sign-in works as before. No OAuth scope is added. See
  [The chart](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#the-chart).
- **Inside a Step, cluster DNS no longer has a shared service's name.** Steps reach it at
  `<name>:<port>` through their Pod's hosts file; see the Security entry below for what no longer
  resolves it.

### Security

- **Each library install asks for its own passkey confirmation.** Installing a library, upgrading
  it or moving it to another commit no longer accepts the 5-minute step-up window opened for
  another change: each asks for a confirmation of that install, used once. See
  [Install a library](https://thulasi-ram.github.io/scarab-ci/usage/libraries/#install-a-library).
- **Concurrent Runs with the same service name no longer share one Service.** The k8s executor
  runs every Run's Pods in one step namespace and named a shared service's k8s Service for the
  declared name, so two Runs that both declared `db` at the same time got one Service `db`, which
  selected the first Run's service Pod. The second Run's Steps resolved `db` to it: where the
  cluster enforces NetworkPolicy their connections were refused, and where it does not they
  reached the first Run's service, which can belong to another repository or org. The first
  Run's teardown also deleted the Service the second Run used (4f065ab). Each Take of a Run now
  has its own Service, named like its service Pod (`scarab-svc-<name>-<hash>-t<take>`), and each
  Step that `uses:` a service gets a `/etc/hosts` entry that maps `<name>` (and
  `<name>.<namespace>`, `.svc` and `.svc.cluster.local`) to its own Run's and Take's Service. Steps still reach the service at
  `<name>:<port>` from the containers in the Step's Pod. Cluster DNS no longer has the name, so
  these no longer resolve it: containers a Step starts itself (docker-in-docker, testcontainers,
  a BuildKit `RUN`), which do not inherit the Pod's hosts file; glibc images without
  `/etc/nsswitch.conf`, whose resolver asks DNS first and stops there; clients that only query
  DNS, such as SRV lookups, c-ares (Node's `dns.resolve`) and an nginx or HAProxy `resolver`;
  and `nslookup` and `dig`. Shared-service Pods get no hosts entries, so one shared service can
  no longer reach another by its name. A Step whose service name, as `<name>` or
  `<name>.<namespace>[.svc[.cluster.local]]`, is the host of the server, the Data Depot or a
  Cache home replica that Scarab's own containers in the Pod reach (a service named `scarab`
  with steps in the release namespace) is refused, so the entry cannot send those containers'
  tokens to the service. A Run started before the upgrade keeps the Service it
  has. A Run whose service launch had found another Run's `db` has no Service of its own: its
  later Steps fail to launch and the Run dead-letters, so let running Runs finish before you
  upgrade. A Step launched by an old replica gets no hosts entry and resolves `<name>` through
  cluster DNS, where no Service has that name; as for the Rerun fix below, do not run old and new
  replicas side by side.
- **A shared service's Pod is no longer shared with another Run whose name hash matched.** The
  k8s executor named a shared service's Pod and NetworkPolicy with a 32-bit hash of the Run and
  Take, and a launch that found an object at that name used it. Two Runs whose hashes matched
  (about 1 in 65,000 with a few hundred service Pods in the namespace, and a follow-up Run's id
  can be predicted) shared one Pod: the second Run's Steps reached the first Run's service, and
  the second Run's teardown deleted it (ac663bd). The name now hashes the Run, the service name
  and the Take with SHA-256 (`scarab-svc-<name>-<hash>-t<take>`), and a launch that finds an
  object at the name uses it only when its `scarab.io/run`, service (`scarab.io/shared-service`
  on a service Pod, `scarab.io/service` on a NetworkPolicy or Service) and `scarab.io/take`
  labels are its own; otherwise the launch fails. Pods and NetworkPolicies
  named by an earlier release are torn down by the handle their Run recorded, as before.
- **A Run's shared-service Service is kept while a Step that uses it may still run.** When a Run
  ended, its teardown deleted the k8s Service at once, while a cancelled Step could stay in its
  termination grace for up to 600 seconds with the Service's ClusterIP in its hosts file.
  Kubernetes can give that address to a new Service, so a Step that reconnected to `db:5432` in
  that window could reach another Run's service where the cluster does not enforce
  NetworkPolicy (4f40f09). The teardown now stops the service Pod at once but keeps the Service
  (and its NetworkPolicy) while a step Pod of the Run that `uses:` the service is Pending or
  Running, and retries until none is, for up to 15 minutes after the Run ended (the longest step
  grace, 600 seconds, plus 5 minutes); this wait does not count against the teardown's 10
  failed tries. Past that, the Run's event log records a `TeardownAbandoned` event and the step
  Pod sweep removes the Service once the Run is past its grace and no such Pod is left. A Pod
  stuck in deletion two minutes past its grace, or on a lost node (phase `Unknown`) for ten
  minutes, no longer counts, so it cannot keep a Service forever. The sweep also
  deletes a Service only at the version it listed. Each Take of a Run now has its own Service,
  which selects only that Take's service Pod and whose NetworkPolicy admits only that Take's
  Steps: before, every Take shared one Service and a Rerun's launch took it over in place, so a
  Step of the earlier Take still in its grace reached the Rerun's fresh instance. A Run started
  before the upgrade keeps resolving the Service it has, and its teardown removes it. A service
  Pod now names its service with the label `scarab.io/shared-service` instead of
  `scarab.io/service`, so a Service or NetworkPolicy an earlier release made, which selects by
  `scarab.io/service` with no Take, never selects a later Take's Pod.
- **A Step that `uses:` a shared service no longer starts on the host network.** An operator's
  placement baseline or profile can set `hostNetwork: true`, and the kubelet ignores the hosts
  entries of such a Pod, so the Step resolved the service's name through the node's DNS, where
  no Service has it (4f065ab). Such a Step now fails with a configuration error that names the
  services and `hostNetwork`. Remove `hostNetwork` from the placement, or `uses:` from the Step.
- **A Step created just as its Run's service was torn down no longer keeps a stale hosts entry.**
  A Step's launch read its Services before creating its Pod, so a teardown in between, which
  found no Step of the Run, could delete a Service whose address the new Pod then named (4f065ab).
  The launch now reads the Services again once the Pod exists, and deletes the Pod and fails the
  launch when an entry no longer holds or the service's Pod is gone or being deleted; the
  teardown deletes the service Pod before it looks for the Run's Steps. A Step that uses a shared service
  whose Pod is gone (evicted, its node lost) now fails with "shared service `<name>` is not
  running" instead of a launch error retried until the Run dead-lettered.

### Features

- **The Members page lists people who signed in and hold no role.** When someone signs in, Scarab
  asks the forge which of the server's orgs they belong to: GitHub through each org connection's
  App installation token, Forgejo through the person's own token. Members then lists them with
  "no org role", when their membership was last checked, and a **Grant role** button on their row.
  `GET /v1/orgs/{org}/members` returns the same list to org admins. See
  [Settings](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#settings).
- **The dashboard shows the gates waiting on you, and the gates rejected or expired this week.**
  "Waiting on you" lists one row per Run with each gate you may approve under it: manual gates,
  Environment approval gates you are an approver of, and Fork Run approval gates. A line at the
  foot of the card counts the gates rejected or expired in the last 7 days, names the newest
  one an API token or a plugin rejected for a person, and opens the rows in place.
  `GET /v1/gates/waiting` and `GET /v1/gates/failed` return the same lists. See
  [Through the API](https://thulasi-ram.github.io/scarab-ci/usage/runs/#through-the-api).

### Bug Fixes

- **A dead-lettered Run's services are torn down after a Retry.** A Run dead-lettered while its
  shared services could not be read wrote a teardown that worked out later which Takes to tear
  down, from how many Reruns, Retries and cancels the Run had had since. A Retry, or a Rerun that
  starts no new Take, changed that count too, and the teardown then left the ended Take's
  service Pods running while their records said torn down (9e01721). The database commit that
  ends the Run now records the newest Take it stopped, and the teardown tears down that Take and
  the earlier ones.
- **A shared service launched just as its Run ended no longer keeps running.** The scheduler
  launched a service's Pod and then recorded its handle. When the Run ended between the two, the
  ending's teardown found no handle and moved on, the handle was then written to the torn-down
  record, and nothing deleted the Pod (7f46a1a). When the service or its Run has ended by the
  time the handle is written, the same database write now queues that Pod's own teardown, which
  is retried until the Pod is gone, and the scheduler makes a first try at once. If the server
  stops between the launch and that write, the Run's teardown finds the Pod by the name it
  derives from the Run, service and Take, and keeps trying for 90 seconds after the Run ended,
  for a launch that was still creating the Pod.
- **A shared service's Service is removed when its Pod is already gone.** When a service Pod had
  been evicted, lost with its node or deleted by hand, its teardown could not read the Run and
  service off it and left the k8s Service in place. The teardown now reads them off the
  service's NetworkPolicy, which has the Pod's name and labels, and removes the Service under
  the same rules: never one a newer Take owns, never another Run's.
- **A Rerun is no longer lost to a scheduler pass, and a crashed one no longer leaves the old
  services running.** A Rerun of a settled Run reopened the Run in one write and re-armed its
  Steps in another, so a pass between them settled the Run again and the Rerun was lost
  (05a9dc5). In a Run with a Fork Run approval gate, a crash between the gate going back to
  waiting and the next Take's services being created left the previous Take's services, started
  under the earlier approval, running until the Run ended (9e01721). A Rerun, a Retry and a
  cancel are now each one database transaction, and every write that ends a Run (the settle, a
  budget failure, a dead-letter, a cancel) commits only if no Rerun, Retry or cancel landed since
  it read the Run. When the Run keeps changing under a Rerun, Retry or cancel, the request is
  refused with a 409 ("the Run changed while rerunning; try again"). A Run's shared services are
  torn down only for the Takes it had when it ended, never a Take a later Rerun started, and
  each Take has its own k8s Service, so a late teardown of an earlier Take never removes a
  later one's. A dead-letter that cannot read the Run's
  services still tears them down once they can be read, and its reason says they were not read.
  Migration 0118 adds `runs.rearm_seq`; `rollback/0118_revert.sql` removes it.

  Do not run old and new server replicas side by side for this upgrade. The chart's default
  `strategy: Recreate` stops every old replica first; with `RollingUpdate`, scale to one replica
  before you upgrade. In a mixed window an old replica settles without the check and its Reruns
  do not count, and when it drains a new replica's service teardown it skips the services the
  new commit already marked torn down and retires the teardown. Every operator cancel in that
  window then leaves its service Pods running, because a cancel tears nothing down until the
  drain. A settle, a budget failure, a scheduler cancel or a dead-letter that could read the
  services, made by a new replica, tears them down itself, so those are not affected. An old replica's launch also does
  not record its Take on the k8s Service, and an old replica reads `scarab.io/service` off a
  service Pod, which a new replica's Pods no longer carry, so it cannot adopt or tear down a
  service a new replica launched. To remove what a Run that ended in a mixed window left
  behind, once nothing reruns it:
  `kubectl -n <step namespace> delete pod,service,networkpolicy -l 'app.kubernetes.io/managed-by=scarab,scarab.io/run=<run id>'`
  (this also deletes the Run's step Pods, which the sweep would delete later).

- **Four scheduler bugs found by a model of the gate and rerun state machine.** A Retry of a Step
  that uses a shared service, after the Run ended, waited forever on the torn-down service; it is
  now refused with a 409 that says to rerun instead (ee1ac2c). A Rerun that put a Fork Run
  approval gate back to waiting and was then rejected left a Step on another branch Pending
  forever (9f602b4). A Rerun that re-armed no gate started the next Take's services on the
  earlier approval (04ff087). A Step excluded by `when:` ran after a Rerun or Retry when its
  needs had not succeeded (21006b9). A Run whose Steps wait behind a re-armed gate now
  suspends, so its wait no longer counts against `budget:` (438c98c).
- **A Run's number is allocated once.** The number and the repository's counter were two writes;
  a crash between them left a Run without a number. They are one transaction now, and asking
  again returns the same number (7225678).
- **Libraries and Runs pages.** A library source that holds grants is no longer marked
  "untrusted source"; an install names its installer by handle, not the raw id; the Runs tabs
  read `50+` when the list came back full instead of counting only the loaded page; a guessed
  repository address such as `/<org>/<repo>/settings` opens that tab, and any other unknown
  address shows a Not found page instead of a blank one (bb78b79).

### Tests

- `experiments/gate-model/`: a Stateright model of gates, Reruns, Retries and shared services,
  outside the workspace and CI. It finds each of the bugs above when it is seeded back in
  (6460a7d).
- `just test buildkit-sandbox`: probes whether rootless BuildKit runs with its process sandbox
  in a user-namespaced Pod (dfa1b5f). A kind node cannot run such a Pod; the probe is for other
  clusters.

### Misc

- Callers that use one or two of the Db port's traits take only those (7565d94), and the
  in-memory store keeps each group's logic beside its state (f1baa85).

## [0.10.0] - 2026-12-01

### Breaking changes

- **The clone and build libraries move to their own repositories.** Scarab's repository no
  longer holds `libs/` or the clone image, and a release no longer attaches library files.
  The clone library is `github.com/scarab-ci/source//clone.yaml`, invoked as
  `lib:scarab-ci::source::clone`, and that repository publishes its image as
  `ghcr.io/scarab-ci/clone` (`ghcr.io/thulasi-ram/scarab-clone` gets no new builds). The build
  library is `github.com/scarab-ci/image//build.yaml`, invoked as `lib:scarab-ci::image::build`.
  Installations from `github.com/thulasi-ram/scarab-ci//libs/clone.yaml` and `//libs/build.yaml`
  keep working at the commit they name and get no new versions. Trust is kept per source, so an
  org admin installs from the new sources, gives them the trust the old ones have, changes each
  Pipeline's `invoke:` (or installs the new files under the old names), and removes the old
  installations. A Policy that names the old sources needs the new ones. See
  [Moving the clone and build libraries](https://thulasi-ram.github.io/scarab-ci/usage/libraries/#moving-the-clone-and-build-libraries-to-their-new-repositories).
- **One build library replaces the four image libraries.** The build library
  (`lib:scarab-ci::image::build`) now builds for the node's own platform or for each
  platform you list, and pushes when asked; `libs/build-multiarch.yaml`,
  `libs/build-layout.yaml` and `libs/image-index.yaml` are no longer published.
  The changes take effect when an org admin installs the build library from
  `github.com/scarab-ci/image`. Then remove the `build-multiarch`, `build-layout` and
  `image-index` installations; trust given to their sources does not reach the build library's.
  - New inputs: `platforms` (default `native`: one build step for the node's own platform, with
    no architecture check; or `linux/<arch>[/<variant>]` values separated by commas or spaces,
    one build step each, each refusing a node of another architecture; `native` cannot be mixed
    with a listed platform), `extra_tags` and `arch_tags` (default `true`, no effect with one
    platform). The other inputs are unchanged; `push` still defaults to `false`. One
    exception: with `push: true`, an `image` that names a digest (`…@sha256:…`) was handed to
    crane as written; the push step now refuses it (exit 2) after the builds ran. An `image`
    with no tag is still pushed to `latest`, and now so is an index of two or more platforms,
    where `build-multiarch` refused an `image` with no tag.
  - Step ids change from `<id>/image` to `<id>/build[arch=native]` (or
    `<id>/build[arch=linux/arm64]` and so on); `<id>/push` is unchanged and `needs: [<id>]`
    still reaches it. A Policy or a step that names `<id>/image` needs the new id.
  - The `image` output (BuildKit's metadata) is gone: a matrix step's results cannot be
    exported, so `outputs.<id>.image` is a compile error. `outputs.<id>.push` stays, set only
    when pushed: the image's digest with one platform, the index's with two or more.
  - In a placement map, the key `image:` fails to compile (``names step `image`, which library
    `lib:scarab-ci::image::build` does not have``). Write `build:`, or a coordinate key such
    as `"build[arch=native]"`. `push:` is unchanged.
  - With `push: false` the build steps keep the image in BuildKit and the push step does
    nothing. With `push: true` and one platform the push step pushes the image by digest and
    tags it with `image`'s tag and `extra_tags`; with two or more it pushes every image, an index
    under the tag, the arch tags and the extra tags on the index.
  - With `push: false` each build step still publishes its own `image` result (BuildKit's
    metadata, with no `layout`), and the push step writes no result. With `push: false`, or on
    a fork pull request's Run, the push step no longer removes `.scarab-build` from its
    workspace, as the old push step did; the build steps write nothing there in either case.
  - With one platform the push step now checks the whole layout before it pushes: every blob
    the manifest names (the config and each layer) must be in the layout and hash to its name,
    and a manifest that names a `subject` or is itself an index is refused. It does not read the
    image's platform, so a config with a label such as `architecture=x86_64` pushes as before.
  - Every Pipeline that invokes the library compiles to IR version 4, one platform included.
    Upgrade every server replica before an org installs the library; a server older than
    0.8.0 cannot read IR version 4 and refuses each Run that invokes it. To roll the server
    back, first put the library back.
  - A `build-multiarch` invoke becomes `invoke: lib:scarab-ci::image::build` with
    `platforms: linux/amd64,linux/arm64` and `push: true` (its default platforms, and it always
    pushed); step ids, coordinate keys and `outputs.<id>.push` stay the same. A
    `build-multiarch` invoke that listed one platform pushed an index; the build library pushes
    a plain image, so `push.digest` is now the image's digest.
  - `build-layout` builds joined by `image-index` with `layouts` become one build invoke with the
    platforms listed and `push: true`. `image-index` with `images` (joining images already
    pushed) has no replacement yet.
  - An `ecr-push` Policy copied from the docs lists the removed libraries' sources; it needs only
    `github.com/scarab-ci/image//build.yaml`.

  See
  [Building an image](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#building-an-image),
  [Building a multi-architecture image](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#building-a-multi-architecture-image)
  and the chart README, "Upgrading from 0.9.0".

### Misc

- **The code is laid out in layers, with no module cycles.** The server crate's modules depend
  in one direction (base, logs, auth, step-up, governance, plugins, execution, launch, state,
  API, serve), and its HTTP handlers live under `api/`. The engine's `Db` storage port is split
  into twelve sub-traits, one file per sub-trait in both the Postgres store and the in-memory
  fake. `just check slop` (deslop-please) reports no findings. No behaviour changes.

## [0.9.0] - 2026-11-28

### Breaking changes

- **The OIDC issuer's key id changes.** The `kid` of the signing key, in the JWKS and in every
  step token's header, was the fixed string `scarab-key-1`. It is now the RFC 7638 thumbprint of
  the public key (SHA-256, base64url), so the same key keeps the same `kid` on every replica. A
  verifier that looks the key up in the JWKS by `kid` picks up the new value when it fetches the
  JWKS again. One that has `scarab-key-1` written into its own configuration must be changed to
  the new value, which `/.well-known/jwks.json` shows after the upgrade.
- **Step OIDC tokens of Runs in an Environment change, though their `sub` does not.** Check any
  trust policy that matches on more than `sub` and `aud`:
  - A token lives for the step's `timeout:`, at most `SCARAB_OIDC_TOKEN_MAX_TTL_SECS` (default
    one hour, at most 12 hours); it lived 15 minutes. A copy that leaks from a step stays usable
    for that long. Set the maximum lower if your steps exchange the token only at the start.
  - `event` is the Run's trigger kind (`push`, `pull_request`, `manual`, ...); it was always
    `deploy`. A policy that matched `event` = `deploy` no longer matches.
  - `sha` is the commit the Run builds; it was always empty. A token with no known commit (a tag
    or release Run) has no `sha` claim at all.
  - A Step whose ref has a path component named `env` or `ref` (a branch `env/prod` is
    `refs/heads/env/prod`), or whose org, repository or Environment name holds a `/`, gets no
    token. So does a Step of an Environment named `none`.
- **No new Environment can be named `none`.** It is the `env` segment of the subject of a Step
  that no Environment admits (fork code, or before its approval). Creating or duplicating to that
  name answers 400. An Environment named `none` from before this release can still be edited and
  deleted, but its Steps get no OIDC token: create an Environment with another name and move its
  pipelines there.
- **The OIDC issuer refuses keys under 2048 bits.** A signing key or a
  `SCARAB_OIDC_PUBLIC_KEYS` entry with a shorter RSA modulus stops the server at boot.
- **Migration 0111 adds `kind`, `operations`, `audience` and `oauth_client` to `api_tokens`.**
  No row is rewritten; every existing token keeps working as before. A 0.8.4 server does not
  start on a database that ran it: to roll back, run
  `crates/scarab-db-postgres/rollback/0111_revert.sql` with the server scaled to zero. It revokes
  the tokens that carry an operation list. See the chart README, "Upgrading from 0.8.4".
- **Migration 0112 adds `delegated_caller_handles` and `delegated_call_journal`.** Two new
  tables; nothing existing changes. To roll back, uninstall every plugin that registers an
  endpoint, then run `crates/scarab-db-postgres/rollback/0112_revert.sql` before
  `0111_revert.sql`; it refuses while one is installed.
- **Migration 0113 adds `oauth_client_metadata_hosts`, `oauth_authorization_codes` and
  `oauth_grants`.** Three new tables; nothing existing changes. To roll back, run
  `crates/scarab-db-postgres/rollback/0113_revert.sql` before `0112_revert.sql`; it revokes every
  connected app's token.
- **Migration 0114 adds the table `org_fork_run_approval`** (each org's Fork Run approval
  setting; an org with no row has `agent_started`). No row is rewritten. A server that does not
  know 0114 does not start on a database that ran it: to roll back, set it to `off` in every org,
  then run
  `crates/scarab-db-postgres/rollback/0114_revert.sql` with the server scaled to zero. Roll back
  to 0.8.4, not further: 0.8.4 is the first release that can load a Run with the Fork Run approval
  gate. See the chart README, "Upgrading from 0.8.4".
- **An API token no longer approves a gate by itself.** Its approval of any `manual` gate, a
  plain one included, answers `403 step_up_required` with a confirmation request its owner
  confirms with a passkey. A script that approved plain gates with a token must confirm each
  approval or approve from a browser. Rejecting is unchanged. Under `SCARAB_DEV_INSECURE`, where
  step-up is off, a token's approval is still recorded at once.
- **Reads are named by the data they return.** The shared `read` operation is split into
  `run.read`, `step.logs.read`, `step.workspace.read`, `run.artifacts.read`, `repo.read`,
  `account.read`, `access.read`, `security.read`, `secret.names.read`, `settings.read` and
  `server.read`. Security events for reads carry the new names. No operation implies another:
  a token with a list needs `account.read` for `GET /v1/me` and `server.read` for
  `GET /v1/about`.
- **A plugin that registers an endpoint gets a Service and an ingress policy.** Its Pods accept
  connections on port 8080 from the Scarab server's Pods and nothing else. The chart grants the
  plugin runtime `services` in the plugin namespace.

### Security

- **A plugin that registers an endpoint runs only from a publisher the operator trusts.** A
  manifest may now register an endpoint and the API operations each of its requests may use. Such
  a plugin is `trusted_service`: an org admin can install or upgrade it only from a digest of an
  image repository listed in `plugins.trustedPublishers`, which is empty by default, and is
  refused again (install, upgrade, enable, and every PluginApi call) once the operator delists
  it. Its `may` can name only `repo.read`, `run.read`, `step.logs.read`, `step.workspace.read`,
  `run.artifacts.read`, `repo.dispatch`, `step.rerun`, `step.retry`, `run.cancel` and
  `gate.reject`. Such a plugin may not also resolve gates.
- **A plugin acts for a caller only with a handle.** On the broker listener a plugin calls the
  public API for one caller with its installation token and a delegated caller handle bound to
  that installation and its org, the caller's `oauth` token (granted for that installation's
  endpoint) and an operation list. The installation token alone acts as nobody. A delegated call
  obeys the handle's, the token's and the manifest's operation lists, spends the installation's
  broker permits and the handle's counters, is journaled before it runs (refusals included),
  never raises or satisfies a step-up, and never approves a gate. Killing, uninstalling or
  upgrading the plugin to a new digest deletes its handles. The handles and journal use the
  broker's own database pool; the API handlers a delegated call runs use the main pool.
- **No step OIDC token when its subject could read another way.** A Step gets no token when the
  org, repository or Environment name holds a `/`, the ref has a path component named `env` or
  `ref` (a branch `ref/x` is `refs/heads/ref/x`), or its Environment is named `none`. Its launch
  goes on without a token, and the server logs a warning naming the Run and the reason. See
  [Step OIDC tokens](/scarab-ci/usage/oidc-tokens/#which-steps-get-no-token).
- **Trust policies: a `*` belongs only after `/ref/`.** A `*` in a cloud trust policy matches `/`
  too, so `…/repo/app/*` or `…/repo/app/env/*` also matches the `env/none` subject of a fork pull
  request's Step, and `…/repo/app*` matches another repository. The docs now say so and give
  exact patterns. See
  [Matching the subject](/scarab-ci/usage/oidc-tokens/#matching-the-subject-in-a-trust-policy).

### Features

- **Step OIDC tokens outside an Environment.** A Run bound to no Environment that builds the
  repository's own code now gets a token with the subject
  `scarab:org/<org>/repo/<repo>/ref/<ref>`, with no `env/` segment, so a trust policy can name a
  repository and a ref without an Environment. Fork code, comment-triggered Runs, Runs with no
  repository and Runs whose ref is unknown or `HEAD` get none; so do manual and API Runs created
  before this release, which did not record whether they were fork code. The `sub` of a Run bound
  to an Environment does not change; Breaking changes lists what else in its token does. See
  [Step OIDC tokens](/scarab-ci/usage/oidc-tokens/).
- **The OIDC issuer's signing key can be changed without breaking cloud trust.** The chart's
  `scarab.oidcPublicKeys` (server: `SCARAB_OIDC_PUBLIC_KEYS`) lists further RSA public keys that
  `/.well-known/jwks.json` publishes beside the signing key: the next key before servers sign with
  it, and the previous key until its last token has expired. The server still signs with the one
  private key in `SCARAB_OIDC_SIGNING_KEY_FILE`. The chart README, "Changing the signing key",
  gives the three upgrades in order. See
  [Environment variables](/scarab-ci/usage/environment-variables/).
- **Step OIDC tokens live as long as the step may run.** A token lived 15 minutes; it now lives
  for the step's `timeout:`, at most `SCARAB_OIDC_TOKEN_MAX_TTL_SECS` (chart:
  `scarab.oidcTokenMaxTtlSecs`, default one hour, at most 12 hours), so a cloud SDK that exchanges
  the token again later in the step still can. A new docs page shows how to publish the issuer as static files
  and how a step assumes an AWS role with two `env:` lines. See
  [Assuming an AWS role from a step](/scarab-ci/usage/aws-roles/).
- **The MCP plugin.** `scarab-plugin-mcp` is an MCP server that runs as a plugin behind a plugin
  endpoint, so claude.ai can read your repositories, Runs, Step logs, results and artifact names,
  start a pipeline, rerun or retry a Step, or cancel a Run as you, within the operations you tick.
  It has no approve tool and no tool for secrets, settings or Policies, and it returns text from
  logs and results inside a block marked as untrusted. The image is published as
  `ghcr.io/thulasi-ram/scarab-plugin-mcp`. See
  [Using Scarab from Claude](/scarab-ci/usage/mcp-plugin/).
- **Connected apps.** An app such as claude.ai can act for you at one plugin endpoint with an OAuth
  token you approve with your passkey; you list and disconnect your apps under Account settings.
  Off by default (`oauthServer.enabled`). See
  [Connected apps](/scarab-ci/usage/connected-apps/).
- **Limit an API token to a list of operations.** A token minted with `operations` may use only
  those; every other request is refused with `403 operation_not_granted`. Each token records its
  kind (`issued`), and every rerun, retry, cancel, pin, approval and rejection made with a token
  records the token beside the person in the Run's events, and so does a dispatch on the Run
  itself. The token's id (never its secret) is visible to anyone who can read the Run. A token
  with a list is stored under a different hash, so a server older than this release cannot find
  it during a rolling upgrade. See
  [API tokens](/scarab-ci/usage/api-tokens/#operations).
- **Fork Run approval.** An org setting that holds Runs of fork code at a `manual` gate,
  `fork-run-approval`, before any of their steps or shared services start: `off`,
  `agent_started` (the default: Runs an app started through an `oauth` token, such as a
  connected app) or `all`. Choose
  `all` to hold every Run of fork code. Anyone with write on the repository approves
  the gate from the Run page; an API token's owner confirms each approval, and an app cannot
  approve. The gate fails the Run after 72 hours. It never counts as an Environment approval gate,
  and approving it unlocks no Environment secrets, registry credentials or OIDC roles: the Run is
  still fork code. A Rerun waits at the gate again, and asks the other gates between it and the
  rerun step again (an Environment's approvers, a plugin gate); a Retry does not. After a
  rollback to 0.8.4 a Rerun no longer puts the gate back, so set the setting to `off` and let gated
  Runs finish first. An org admin changes the
  setting from a browser in Org settings › Security
  (`/v1/orgs/{org}/security/fork-run-approval`); a change that holds fewer Runs asks for a passkey
  confirmation. See [Fork Run approval](/scarab-ci/usage/fork-run-approval/).

### Enhancement

- **Step OIDC tokens carry `iat` and `nbf`.** Both are set 60 seconds before the token is minted,
  so a cloud whose clock runs up to a minute behind the server still accepts the token.
- **A step launch reads only its Run's trigger record.** Deciding a Step's OIDC token, its fork
  status and its follow-ups read the one event Run creation records, not the Run's whole event
  log, at each launch.
- **The raw step log needs no `attempt`.** `GET /v1/runs/{id}/steps/{step}/logs/raw` returns the
  Step's latest attempt when `?attempt=` is left out; it answered 400 "missing field `attempt`".
  `attempt` is an attempt id such as `a1`, not a number. An unknown value answers 404 and lists
  the Step's attempt ids (#224).

### Bug Fixes

- **The MCP `get_step_results` tool works for a Step whose id holds a `/`.** An inlined library
  Step such as `image/push` put the `/` in the request path, and behind a proxy that decodes `%2F`
  the call got a 307, then a 404. The tool now reads the Run and sends the Step's key, as
  `get_step_logs` does (#224).

### Tests

- **The stub identity provider's keys exist before it serves.** The login-flow tests no longer
  fail at random when a request reaches the stub before its keys are generated.

## [0.8.4] - 2026-11-28

### Security

- **A dispatch records the kind of ref it ran.** A manual or API dispatch at a bare name such as
  `release/x` was recorded as the branch `refs/heads/release/x` even when the name was a tag.
  Anyone who could push a tag could create `release/x` on their own commit and pass an
  Environment's `allowed_refs` for `refs/heads/release/*`. Scarab now looks the name up: a branch
  is recorded as `refs/heads/<name>`, a tag as `refs/tags/<name>`, and the Run runs that ref's
  commit. A name that is both a branch and a tag is refused with a 400 that asks for
  `refs/heads/<name>` or `refs/tags/<name>`. A name that is neither, such as a short commit SHA,
  is recorded as the full commit SHA, which no branch or tag pattern matches. `HEAD` is recorded
  as the default branch, `refs/heads/<default>`, instead of `refs/heads/HEAD`. A
  `refs/heads/<name>` or `refs/tags/<name>` the repository does not have is refused with a 400.
  The typed ref is trimmed of spaces. A forge error during these ref lookups refuses the
  dispatch ([Runs](/scarab-ci/usage/runs/)).
- **A Forgejo pull request whose head is on no branch is fork code.** Scarab treated a pull
  request as the repository's own code whenever its head was in the same repository. A Forgejo
  AGit-flow pull request (pushed to `refs/for/<branch>`, which read access allows) has its head
  there with no branch, so its Run could get the Environment's secrets. A pull request is now the
  repository's own code only when its head is a branch of the repository; any other is fork
  code, with the fork limits. A dispatch at `refs/pull/<n>/head` applies the same rule. On
  GitHub and Forgejo alike, Scarab now asks the forge for the pull request's head branch before
  it trusts a pull request from the repository, one call per pull request event: the branch must
  exist and point at the pull request's head commit. A missing branch, a branch at another
  commit, or a forge error makes the Run fork code; it is still created. So during a forge
  outage, a pull request Run from the repository gets the fork limits. A known effect: when the
  branch moves between the push and Scarab's check (another push right after), that Run gets the
  fork limits too. A re-run of that Run keeps them; once the forge answers again, start the
  pipeline again with a new push to the pull request or a dispatch at `refs/pull/<n>/head`.

- **A dispatch of fork code starts no follow-up.** A manual or API dispatch whose commit no
  branch or tag of the repository names is fork code, but its Run recorded no `fork` flag, so its
  `on: upstream:` follow-ups started and ran the pipelines at the fork's commit with secrets and
  write tokens. A dispatch now records `fork`, its Run starts no follow-up, and a follow-up whose
  chain started from fork code counts as fork code at launch. Changes you may see: a manual or
  API Run recorded before this release has no `fork` flag and is treated as fork code, so it
  starts no follow-up when it finishes again after a re-run; a `when:` or template on a manual or
  API trigger can read `event.fork`.

### Enhancement

- **A manual or API dispatch asks the forge for one ref.** Deciding whether the dispatched commit
  is fork code listed every branch and tag of the repository, page by page, on each dispatch. The
  GitHub and Forgejo adapters now read the one branch or tag the dispatch names.
- **0.8.4 reads a Fork Run approval gate.** A later release adds Fork Run approval, an org
  setting that puts a `manual` gate in front of a Run of fork code. A server before 0.8.4 cannot
  read a Run that has that gate, so roll back from that release to 0.8.4. On 0.8.4 the Run waits
  at the gate as at any `manual` gate, starts none of its shared services until the gate is
  released, and never counts the gate as an Environment approval gate. Nothing in 0.8.4 adds the
  gate.

### Bug Fixes

- **`REGISTRY_AUTH` resolves through the Run's Environment.** A push step's registry credential
  read only the repository's and the org's `REGISTRY_AUTH`, so a value set for an Environment,
  by the repository or by the org, was never used. A push step the Environment admits (approved,
  or an Environment with no approvers) now resolves the Run's Environment chain: the
  repository's value for it, the org's value for it, the repository default, then the org
  default. So an org value set for that Environment now outranks the repository's own
  `REGISTRY_AUTH`. A push step before approval keeps the repository's and the org's values, as
  before. A secret store error now fails the step's launch, where it used to fall through to the
  next scope or to the forge-derived credential, and a value that is not UTF-8 text is refused
  ([Pushing to ECR](/scarab-ci/usage/pushing-to-ecr/)).

### Misc

- **Rollback target for plugin manifest `extensions`.** A later release adds an `extensions`
  field to plugin manifests. 0.8.4 reads and keeps it, so an org's plugin list still loads after
  a rollback from that release, and keeps it when it writes the installation back. It does not
  act on it: such a plugin gets no endpoint and no trust tier. Installing, or upgrading to, a
  manifest that declares `extensions` is refused on 0.8.4. Manifests without the field hash as
  before.

## [0.8.3] - 2026-11-27

### Breaking changes

- **Migration 0110 adds two nullable columns to `attempts`** (a plugin gate's note). No row is
  rewritten. A 0.8.2 server does not start on a database that ran it: to roll back, run
  `crates/scarab-db-postgres/rollback/0110_revert.sql` with the server scaled to zero. See the
  chart README, "Upgrading from 0.8.2".
- **Plugin Deployments are renamed** to `scarab-plugin-<name>-<id>`. On upgrade each plugin is down
  for about 15 to 30 seconds while the old Deployment goes and the new one starts. A 0.8.2 server
  knows only the old names: to roll back, delete the new Deployments first (chart README,
  "Upgrading from 0.8.2").

### Security

- **A Run started by hand at a fork's commit gets the fork limits.** A manual or API dispatch at
  `refs/pull/<n>/head` of a pull request from another repository, or at a commit no branch or tag
  of the repository points at, read and ran the fork's own pipeline with none of the limits a
  fork's pull request gets. Scarab now decides on the commit the forge resolved: it is the
  repository's code only when a branch or tag of the repository, or the head of a pull request
  from one of its branches, points at it. Anything else runs as fork code (no secrets, the
  `env=none` OIDC subject, a read-only clone token, no build push), whoever started it. When the
  forge cannot say, the dispatch is refused. `HEAD` means the default branch (git-bug 14be9e3,
  ADR-0086 §9).

### Features

- **The Run page says why a plugin gate waits.** A plugin can post a note on its gate's open wait
  (`POST /v1/runs/{id}/gates/{step}/note` on the broker listener, `{"attempt", "note"}`, at most
  1024 bytes), and the Run page shows the latest one after "waiting for its plugin". It never moves
  the gate. The Argo CD plugin posts why `wait-live` still waits (`awaiting auto-sync`, the images
  the manifests render, Argo's `ComparisonError`) each time the reason changes. See
  [Deploying with Argo CD](/scarab-ci/usage/deploying-with-argo-cd/#waiting-with-the-argo-cd-plugin).
- **Plugin Pods on tainted nodes.** The chart's `plugins.tolerations` and `plugins.nodeSelector`
  (server: `SCARAB_PLUGIN_PLACEMENT`) go on every plugin Pod and on the isolation probe's Pods.
  Before, on a cluster whose every node is tainted, the probe's Pods stayed Pending and no plugin
  could start. See [Plugins](/scarab-ci/get-started/deploy-helm/#plugins) (git-bug 1b8202c).

### Enhancement

- **Plugin Deployments have readable names.** An installation's Deployment is now
  `scarab-plugin-<name without vowels>-<id>` (`argocd-staging` runs as
  `scarab-plugin-rgcd-stgng-<id>`) in place of `plugin-<id>`, so `kubectl get` shows which
  plugin each workload is. On upgrade the runtime deletes the old `plugin-<id>` Deployment and
  creates the new one once the old Pod is gone, so the two never run at once. The ServiceAccount
  stays `plugin-<id>`.

### Bug Fixes

- **Plugin isolation probe on EKS (Amazon VPC CNI).** The probe's three Pods are now named
  `scarab-probe-<role>-<id>` in place of `isolation-probe-<id>-<role>`. The VPC CNI's network policy
  agent treats Pods whose names match up to the last hyphen as one, so the plugin-side probe Pod
  could take on the control Pod's rules and the probe failed now and then with "NetworkPolicy is
  NOT enforced" on a cluster that enforces it.
- **Argo CD plugin: fixes from a run against a real Argo CD 3.4.** An Application whose auto-sync is
  turned off with `automated: {enabled: false}` is no longer reported as "awaiting auto-sync". A
  `wait-live` gate whose Application Argo cannot compare now gives Argo's `ComparisonError`
  message as its reason in place of "sync status unknown". A Docker Hub short name in the manifest
  (`busybox:1.36.1`) matches its full form (`docker.io/library/busybox:1.36.1`), and a wait for an
  image the manifests do not render gives the images they do (git-bug 9f76ee1).
- **Argo CD plugin: why a `wait-live` gate waits is now logged.** The plugin worked out the reason
  every pass but dropped it, so neither the Run page nor the plugin's log said why a gate was still
  open. It now logs an `argocd: gate waiting` line with the gate and the reason each time the
  reason changes.

## [0.8.2] - 2026-11-26

### Enhancement

- **Text is 0.5px larger across the web UI**: Body and Label go from 13px to 13.5px, Mono from
  12px to 12.5px, and titles from 20px to 20.5px.
- **The step pane's Outputs tab is part of Results.** They showed the same values: Results for
  the selected try, Outputs for the try later steps read. Results now shows the selected try's
  values with the `${{ outputs.<step>.<name> }}` expression under each name, what the try was
  built on, and, when later steps read a different try, a link to it. Links to the Outputs tab
  open Results.
- **The Run page's header is three lines**: the breadcrumb with the Run's number and its ID
  (click the ID to copy it), then the pipeline, title and status with a kept-snapshots mark and
  Live at the right, then where the Run came from.
  Copy run ID left the ⋯ menu, which now shows an icon beside each item. The "N inputs" link left
  the header; the Inputs tab has them, and is now second, after Pipeline.

### Bug Fixes

- **New run with these inputs works when the Run's branch was deleted** (for example when its
  pull request merged and the forge deleted the head branch). The form reads the pipeline at the
  repository's default branch and says so, instead of showing the forge's `422 No commit found`.
  When a pipeline cannot be read at all, the form links to Run pipeline to pick another ref.
- **In the run graph, a step with a sidecar no longer touches the services lane's line above
  it.**
- **A large step result no longer stretches the Results tab.** Results are one row each (name,
  type, value). An object or list, such as the build library's `image` result, is one line that
  opens to its formatted JSON, at most 320px tall, with a Copy button.

## [0.8.1] - 2026-11-26

### Features

- **New run with these inputs** (#225). A Run page's ⋯ menu opens the run form filled in with
  that Run's inputs, at the latest commit on the Run's branch; an input whose earlier value no
  longer passes starts from its default. A new **Inputs** tab lists the inputs a Run was started
  with. See [Runs](https://thulasi-ram.github.io/scarab-ci/usage/runs/#new-run-with-these-inputs).

### Enhancement

- **Run pipeline opens the run form in a dialog** (#225): required inputs, then optional ones, two
  to a row, then the reason. A choice with a few short options is one row of buttons.
- **The run graph opens at 100% and remembers your zoom** (#225). It no longer shrinks to fit; a
  wider graph scrolls sideways. Nodes are more compact and the Run page uses the window's width,
  so up to five columns fit at 100% on a 1440px window. The graph opens at the zoom you last chose
  with ＋/－ (kept in this browser); the reset button goes back to 100%.

### Bug Fixes

- **A long step output no longer runs past its box** in the Outputs tab (#225); each expression
  also lost a stray inner border.

## [0.8.0] - 2026-11-25

### Breaking changes

- **Order: servers first, then libraries and `join`.** Upgrade every server replica before an org
  admin upgrades `build-multiarch`, and before any file calls `join`. A 0.7.7 server cannot parse
  the new `build-multiarch` (a matrix dimension written as text), so a Run that invokes it is
  refused at creation there; and it fails a trigger `when:` that calls `join`, so that delivery
  makes no Run. Redeliver the webhook, or rerun, once every replica is upgraded. To roll back to
  0.7.7, first put the library back to its earlier version. See the chart README, "Upgrading from
  0.7.7".
- **The build library's push step refuses when the server collects no step results** (#219).
  After an org upgrades `lib:thulasi-ram::scarab-ci::build`, a build with `push: true` on a
  server with no results token secret fails (exit 2) with `scarab: push refused: results are not
  collected, …; set the server's results token secret (SCARAB_RESULTS_TOKEN_SECRET, the chart
  value secrets.resultsTokenSecret)`. Earlier versions pushed without checking the layout
  against the build step's digest, and logged a warning. Set `secrets.resultsTokenSecret` (or a
  `SCARAB_RESULTS_TOKEN_SECRET` key in `secrets.existingSecret`) before you upgrade the library.
  `build-multiarch` and `image-index` with `layouts`, which needed results already, now fail with
  `scarab: index refused: results are not collected, …`, which names the same secret. See the
  chart README, "Upgrading from 0.7.7", and
  [Building an image](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#building-an-image).
- **`build-multiarch` refuses its old `amd64:` and `arm64:` placement keys.** Its two fixed build
  steps are now one matrix step, `build`, with an instance per platform. After an org upgrades
  the library, an invoke whose `placement_profiles` map names `amd64:` or `arm64:` fails to
  compile, and the error names the key to write: `"build[arch=linux/amd64]"` and
  `"build[arch=linux/arm64]"`. Step ids change from `app/amd64` to
  `app/build[arch=linux/amd64]`. See
  [Building a multi-architecture image](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#building-a-multi-architecture-image).
- **Pipelines that use the new matrix features, or call `join` in a template, `when:` or
  `validate:`, compile to IR version 4**, which a 0.7.7 server refuses to launch. The chart's
  default `Recreate` strategy stops every old server first; with a rolling update, rerun a step
  that failed with "this Run was compiled for IR version 4" once every replica is upgraded. See
  the chart README, "Upgrading from 0.7.7".
- **A step id may not start with `<invoke id>/` of an invoke beside it.** A step `app/build`
  written beside `invoke` `app` read as one of the library's steps, and the library took its
  results as its own; it is now a compile error. See
  [Reuse: `invoke`](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#reuse-invoke).
- **A `[` or `]` in a step id must pair.** Scarab reads `[…]` as a matrix coordinate when it
  splits an inlined step's name, so an unpaired bracket is now a compile error.

### Features

- **`build-multiarch` builds the platforms you name.** A new `platforms` input, default
  `linux/amd64,linux/arm64`, takes platforms separated by commas or spaces: `linux/amd64` (and
  `/v2` to `/v4`), `linux/arm/v5` to `v8`, `linux/arm64`, `linux/loong64`, `linux/ppc64`,
  `linux/ppc64le`, `linux/riscv64` and `linux/s390x`. 32-bit arm is written with its variant;
  `linux/386` and mips are not offered, because the node check cannot tell them apart. Each
  platform gets its own build step, `app/build[arch=linux/arm64]`, routed with a coordinate key in
  `placement_profiles`, and the one push step joins them all. A build step on a node of another
  architecture fails before BuildKit starts, with a message that names the placement. See
  [Building a multi-architecture image](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#building-a-multi-architecture-image).
- **An invoke places each instance of a library's matrix step.** The map form of
  `placement_profiles` takes coordinate keys, `"build[arch=linux/arm64]": [arm64-builders]`,
  checked when the invoke is inlined. An instance no coordinate key names takes the plain key for
  its step, then the list an outer invoke gives. Each compiled step still holds a plain list, so
  Policies and admission see no change. See
  [Reuse: `invoke`](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#reuse-invoke).
- **A library's matrix can take its values from an input.** A library step's dimension may be
  exactly `${{ inputs.<name> }}`, a `string` input with a default, whose comma- or
  space-separated value the caller writes in `with:` (a template there is a compile error, since
  the matrix expands when the Pipeline compiles). Another step of the library reads every
  instance as a list of `{matrix, results}`, and the new CEL function `join` joins a list of
  strings in any Pipeline or library expression (`${{ }}`, `when:`, `validate:`, `exclude`);
  Policies do not have it. See
  [Libraries: a matrix from an input](https://thulasi-ram.github.io/scarab-ci/usage/libraries/#a-matrix-from-an-input).

### Bug Fixes

- **A library's review page no longer reads its comments as Steps.** The install and upgrade
  review listed an `invoke:`, an `image:` or a `forge_token` that only a YAML comment named, so a
  library whose header comment showed an example invoke was reported as invoking that library.
  The page now cuts each line's comment before it matches.

## [0.7.7] - 2026-11-25

### Security

- **Upgrading the image index library lets it upload workspace content under its existing
  trust.** Earlier versions read only images already in a registry, and their header said the
  step reads nothing from the workspace. Trust is kept per source, so an org that trusted
  `libs/image-index.yaml` with the registry credential keeps that grant on upgrade, and the new
  `layouts` input then makes the step read image layouts from the workspace and upload them. It
  still runs no repository code, and it checks each layout before its first registry write (no
  symlink, only directories and regular files, the manifest and every blob it names hashed, the
  manifest is the digest its `layouts` line gives). The step pushes whatever layout its `layouts`
  lines name: any step of the Pipeline, a plain `run:` step included, can write a layout under
  `/workspace/.scarab-build/` and name its digest, so the digest check shows the layout was not
  changed after it was named, not that a build step made it. The upgrade's review page lists the
  grant it carries. Pipelines
  that pass only `image` and `images` make the same registry calls as before and read nothing
  from the workspace. See
  [Libraries](https://thulasi-ram.github.io/scarab-ci/usage/libraries/#install-scarabs-image-index-library).

### Features

- **One invoke builds and pushes an image for amd64 and arm64.** The new library
  `lib:thulasi-ram::scarab-ci::build-multiarch` (`libs/build-multiarch.yaml`) builds on an amd64
  node and an arm64 node with no credential, and its one `push` step pushes both images by
  digest, pushes the index under `image`'s tag, tags each image `<tag>-amd64` and `<tag>-arm64`,
  and tags the index with each of `extra_tags` (such as `latest`). Before, the same image took two build invokes and an
  image index invoke per tag, with four steps holding the push credential; now one step holds it.
  Deploy by `outputs.<id>.push.digest`. The architectures are fixed to amd64 and arm64, so the
  cluster needs nodes of both. Arch tags are on by default (`arch_tags`), so a registry rule that
  expires untagged images does not remove an image the index names. A retried push step pushes
  both architectures again, and its Pod needs disk for the checkout and both image layouts. Each
  build keeps its own S3 layer cache, `<cache_name>-amd64` and `<cache_name>-arm64`. On a
  fork pull request the builds write no layout and the push step pushes nothing and exits 0.
  Install it and trust its source for the build sandbox and with the registry credential; an
  ECR `ecr-push` Policy must list its source. See
  [Building a multi-architecture image](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#building-a-multi-architecture-image)
  and [Pushing images to Amazon ECR](https://thulasi-ram.github.io/scarab-ci/usage/pushing-to-ecr/#one-image-for-amd64-and-arm64).
- **The image index library pushes images that builds left in the workspace.** New inputs:
  `layouts` (one `<path> sha256:<digest>` per line, from the new
  `lib:thulasi-ram::scarab-ci::build-layout` library, which builds with no credential and pushes
  nothing), `extra_tags` (more tags for the index, so a second tag no longer needs a second index
  step) and `arch_tags` (default `true`, for images from `layouts` only). `images` is now
  optional; at least one of `images` and `layouts` must name an image. Every check the step
  makes itself runs before the first registry write; a failure crane or the registry reports
  after that can leave images pushed by digest with no tag, and a retry pushes them again. The
  writes go in this order: images by digest, the index, arch tags, extra tags. arm64 is tagged
  `<tag>-arm64` whether or not its config names `v8`; a 32-bit arm image is tagged with its
  variant, `<tag>-arm-v7`. Two images that differ only by `arm64` and `arm64/v8` are one platform
  and are refused, `images` sources included. See
  [Joining images into one multi-architecture image](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#joining-images-into-one-multi-architecture-image).

### Enhancement

- **The build library writes its image layout at `/workspace/.scarab-build/<key>/oci`**, the key
  the first 32 hex characters of the SHA-256 of the build step's id, so two builds whose
  workspaces a later step receives no longer overwrite each other's `index.json`. Its `image`
  result gains `digest` (a copy of `containerimage.digest` under a key with no `.`) and `layout`.
  `with:` is unchanged. A step that read `.scarab-build/oci` itself must read
  `outputs.<id>.image.layout` instead. See
  [Building an image](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#building-an-image).

### Documentation

- **Pushing images to Amazon ECR leads with the multi-architecture build library**, and its
  `ecr-push` Policy lists `libs/build-multiarch.yaml` among the sources whose steps may name the
  profile. A Policy copied from the earlier page refuses a Run whose `build-multiarch` push step
  names `ecr-push` until you add that line.

### Misc

- **A pull request that changes only a library file runs the Rust suite.** Four test crates read
  `libs/*.yaml`, so `.github/path-filters.yml` adds `libs/**` (and the two docs pages tests read)
  to `test_and_coverage`.

## [0.7.6] - 2026-11-25

### Breaking changes

- **Migration 0109 adds the table `org_leak_check_limits`** (each org's limits on leak checks).
  It is a new table, so it takes no lock on another and nothing is backfilled. A 0.7.5 server does
  not start on a database that ran it: to roll back, run
  `crates/scarab-db-postgres/rollback/0109_revert.sql` with the server scaled to zero. See the
  chart README, "Upgrading from 0.7.5".

### Features

- **The org can set a secret for one Environment, for every repository.** In Org settings ›
  Secrets, **New secret** asks for a scope: the Org default or one Environment. A Run of `web` in
  `production` now looks a key up in `web · production`, then the org's value for `production`,
  then `web`'s default, then the org default, so a production credential set once by the org is
  not replaced by a repository default. A repository can still set its own value for the
  Environment. The org's Secrets page is now the same list as a repository's Secrets tab: each
  key expands to the Org default and one line per Environment, and each line says which
  repositories set their own value in front of it. Deleting or duplicating an Environment
  includes the org's values for it. During a rolling upgrade, replicas still on the old version
  give Runs the repository default instead of the org's value for the Environment, so set org
  Environment values once every replica runs this version. See
  [Secrets](https://thulasi-ram.github.io/scarab-ci/usage/secrets/).
- **An org Admin can check whether text found outside Scarab holds one of the org's secrets.**
  In Org settings › Secrets, **Check a leaked value** takes pasted text (a token, an `.env` file,
  a log excerpt) and compares it with every current value in the org, its repositories and its
  forge and plugin connections. The answer names each match and its scope, never a value, and
  says when no Run gets a matching value today. A stored value of 20 bytes or more matches
  anywhere in the text; a shorter one only when it is the whole text. Values are compared byte
  for byte, line endings included, so a key wrapped at another width or a file with other line
  endings does not match. The server's own GitHub App key, shared by every installation, is not
  compared. The check runs from the browser only (not with an API token or the CLI), asks for a
  passkey confirmation on every check, takes up to 4096 bytes, and stores and logs nothing of
  the text; each check writes one event with the names that matched. Each person gets a limit
  of checks per org per hour and per day, 20 and 40 by default. Org Owners set the limits in Org
  settings › Security › Leak checks, 0 to 100 per hour and 0 to 1000 per day; 0 turns the check
  off for the org. A value replaced earlier is not kept, so it cannot match. See
  [Secrets](https://thulasi-ram.github.io/scarab-ci/usage/secrets/).

## [0.7.5] - 2026-11-25

### Enhancement

- **The run graph draws fewer edges, and they no longer cross nodes.** A need that another need
  already depends on is not drawn: when `bump` needs `meta` and `manifest/index`, and
  `manifest/index` needs `meta`, only `manifest/index → bump` is drawn. Every edge turns in the gap
  just before its target, so edges into one column share one line. Hovering a step lights it,
  every step it needs (drawn or not) and the edges between them. The selected step is scrolled
  into view when the page opens.
- **A step carried over from an earlier version has a dashed outline at full contrast.** It was
  drawn at half opacity, so a version where most steps were carried over looked disabled.
- **A run's versions are one thin line under the notices, replacing the version dropdown.** Each
  version is a dot coloured by how it ended (one tick each past 8, so 100 versions still fit on
  one line); hovering names it, ← and → step through them. When the line does not fit, it
  scrolls: the edge with more fades out and ‹ › buttons page through. While an older version is in view, the
  line is the top edge of a frame around the rest of the page: a muted green on the latest version, grey
  on an older one, where it says the version is read-only and offers the latest. The graph is no
  longer dimmed, and the bar above it says what that version did differently from the latest (on
  the latest, that it is the latest). Approvals stay above the line. The status badge says how
  the version in view ended. A run with one version shows no line.
- **The run header reads like the runs list.** Line 1 is the pipeline, a slash and the headline;
  line 2 is what started the run and what it was about, then the commit, the author and a deploy
  run's Environment as one group. The start time and duration sit at the right edge, under the
  actions. A run whose workspace snapshots are kept shows a "kept by …" mark there (an expired
  one, "snapshots expired"), and its full note on hover, in place of a sentence of its own.
- **The approval row always keeps its space**, with or without an approval waiting and on any
  version, so the page never moves when an approval comes or goes.
- **The summary line is gone.** Only what needs attention shows, at the right of the run tabs:
  how many steps failed and how many are held back and why ("◷ 2 waiting for a node"). A run that
  is fine shows nothing there.
- **The graph panel opens with one dark bar**: what the version in view did differently and how
  many steps it carried over on the left; fit and zoom (or the List view's All / Failed), then a
  Graph | List switch on the right. The second row of tabs and the "select a step" hint are gone.
  The List view is drawn in the same dark panel, and a carried-over step has a dashed "from v2"
  tag, the list's form of the dashed outline.
- **The step's name and actions sit above its card, and the card opens with its tries**: a band
  drawn like the versions line, one numbered dot per try (one included), coloured by outcome;
  each try's card says what it did, how long it took, why it ran and when. After the tries, the
  band says how a try that did not fail is doing. The Logs, Results and Workspace tabs no longer
  repeat the try, and the step's artifacts link sits at the right of the tab row.
- **A failed try opens on an Error tab**: how it failed, the reason in full, how long it waited
  for a node before it ran, when it started and why, and the last lines of its log, with a link
  to the whole log. The red box above the tabs is gone. See
  [Run logs](https://thulasi-ram.github.io/scarab-ci/usage/run-logs/).
- **More room between the parts of the run page.**

## [0.7.4] - 2026-11-24

### Security

- **`scarab --help` no longer prints the value of `SCARAB_TOKEN`.** clap showed every
  env-backed flag as `[env: NAME=value]`, so the help for `run`, `validate`, `logs`, `rerun` and
  the `security` subcommands printed the API token to anyone reading the terminal. Help now names
  the variable only.

### Bug Fixes

- **Run pipeline starts on the repository's default branch.** The page started on `main`; on a
  repository without that branch the pipeline list failed to load, and after that the page no
  longer updated, so choosing `master` fetched the list but never showed it. A failed load now
  leaves the page working, and `GET /v1/repos/{org}/{repo}/refs` returns `default_branch`, which
  the picker starts on. When the forge does not name one, the list loads at `HEAD`.

## [0.7.3] - 2026-11-24

### Breaking changes

- **Migrations 0106, 0107 and 0108 add nullable columns to `runs`.** 0106 adds `pipeline_path`,
  `pipeline_source` and `pipeline_source_sha` (the pipeline file a Run was created from), 0107
  adds `superseded_by` (the newer Run whose start cancelled this one) and 0108 adds
  `origin_pr_head` (a pull request's head branch). No row is rewritten and none is backfilled:
  Runs created before the upgrade have no saved file, no recorded replacement and no head branch.
  Each `ALTER` waits at most 5 seconds for its lock on `runs`; on a busy database the server stops
  with `canceling statement due to lock timeout` and runs it again when Kubernetes restarts it.
  While one waits, reads and writes of `runs` wait too, up to 5 seconds per migration. A 0.7.2
  server does not start on a database that ran them: to roll back, run
  `crates/scarab-db-postgres/rollback/0106_revert.sql` with the server scaled to zero. See the
  chart README, "Upgrading from 0.7.2".

### Features

- **The Run page's Manifest tab shows the pipeline file the Run was created from**, as Scarab
  saved it when it created the Run, with each step's result beside its `- id:` line, a failed
  step's lines tinted, what each `invoke:` line became (library, content hash, Steps, and a note
  if the version was yanked since), Go to failure, Wrap, Copy, Download and a link to the file
  on the forge at that commit. `GET /v1/runs/{id}/manifest` returns the file and the libraries the
  Run invoked. Runs created before this release, and Runs started through `POST /v1/runs`, have no
  saved file. A long file shows its first 5,000 lines and a line over 2,000 characters shows cut
  and without colours; Copy and Download give the whole file. See
  [The Manifest tab](https://thulasi-ram.github.io/scarab-ci/usage/runs/#the-manifest-tab).
- **The runs list on a repository's page is redesigned.** A status control with counts (All, Running,
  Waiting, Failed, Refused); one Filter panel (pipeline, Environment, author, branch, pull
  request, deploys only, scheduled only) with removable chips, kept in the URL; Runs grouped by
  day; each row names the trigger and what it was about (`pr · #131 feat/x`, `push · main`,
  `tag · v0.7.2`, `schedule · 0 2 * * *`), the commit, the author and a deploy Run's Environment;
  a status word whose card says where a Run failed or what it waits for; refused triggers with
  their reason. The list checks for new Runs every 10 seconds while it is visible, and Runs that
  start while you read wait behind an `N new Runs` pill. Runs list rows gain `failed_step`,
  `failed_steps_count` and `waiting_for`. See
  [The runs list](https://thulasi-ram.github.io/scarab-ci/usage/runs/#the-runs-list).
- **A pull request Run records the branch it comes from**, as `origin_pr_head` on the runs list
  and on `GET /v1/runs/{id}`. The runs list shows it after the number and the Branch filter
  matches it. For a pull request from a fork it is the fork's branch name; Scarab shows it and
  never uses it to decide what runs. See
  [What a row shows](https://thulasi-ram.github.io/scarab-ci/usage/runs/#what-a-row-shows).

### Enhancement

- **A Run that a newer Run replaced is recorded as replaced, not only as cancelled.** When a newer
  Run of the same pipeline on the same ref or pull request, or a newer Run in a
  `cancel-in-progress` concurrency group, cancels an older one, Scarab records the newer Run on
  it (`superseded_by`, sent as `replaced_by` on the runs list). The list shows the older Run as
  Replaced, under the Run that replaced it; before, it read Cancelled, like a Run a person
  cancelled. See [Replaced Runs](https://thulasi-ram.github.io/scarab-ci/usage/runs/#replaced-runs).

### Bug Fixes

- **A Run is stamped with at most 200 characters of its pipeline's `name:`.** The name is text
  from the pipeline file, a fork pull request's included, and every runs list row sends it on
  each poll, so a long one was sent whole every 10 seconds to everyone reading the list. Longer
  names are cut on a character boundary. An `on: upstream:` name is compared in the same cut
  form, so a follow-up of a pipeline with a long name still starts. The compiler still accepts a
  name of any length.
- **The step pane's Source tab names the pipeline file the Run was created from.** It guessed
  `.scarab/<pipeline>.yaml`, which is wrong when a file's `name:` differs from its file name. It
  now reads the saved path, and for a Run with no saved file it reads `the ci pipeline`.

## [0.7.2] - 2026-11-23

### Breaking changes

- **A webhook delivery that left a Pipeline undecided answers 502, and one another try is
  processing answers 409.** A delivery that created some Runs while a Pipeline file could not be
  read answered 202 with `"incomplete": true`; it now answers 502, and the body lists `run_ids`,
  `refused`, `earlier` and `undecided`. A redelivery while an earlier try of the same delivery
  runs answered 503 on the same server replica and `duplicate delivery` on another; it now
  answers 409 on any replica. The overload answer stays 503. Without forge connections
  configured (no delivery ids kept), a delivery that created some Runs while a file could not be
  read also answers 502 now. A tool that watches the forge's delivery log sees these codes. See
  [Webhook deliveries](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#webhook-deliveries).
- **Migrations 0104 and 0105.** 0104 alters `runs` and then `webhook_deliveries` with a 5-second
  lock timeout; on a busy database the server can stop with `canceling statement due to lock
  timeout` and start on its next restart. While it waits, reads and writes of `runs` wait too,
  up to 5 seconds per start attempt. 0105 builds an index concurrently. To roll back, run
  `crates/scarab-db-postgres/rollback/0104_revert.sql` with the server scaled to zero. See the
  chart README, "Upgrading from 0.7.1".

### Bug Fixes

- **A redelivery creates only the Runs a delivery is missing** (git-bug 61174ee). A delivery kept
  its id as "done" once recorded, so a redelivery could not repair one that stopped part way: a
  Pipeline file the forge could not read, a server that stopped mid-delivery, or a second server
  replica that saw the id while the first was still working. Scarab now records what each
  delivery decided for each Pipeline file, in the same transaction as the Run's first row or the
  refusal, and a GitHub Redeliver decides only the files no earlier try decided. A push, a pull
  request or a comment on a pull request creates nothing on a redelivery when a newer delivery of
  that ref or pull request arrived at another commit, and fails its check with "no longer the
  head of". A comment, tag or release delivery reads `.scarab/` at the commit its first try
  resolved; when that commit cannot be resolved it reads at the ref, as before, and a comment on
  a pull request whose head cannot be read runs without the head rule. A Run whose creation stopped
  part way is replaced by the redelivery. A Forgejo Replay has a new id and starts the Runs
  again, as before. See
  [Webhook deliveries](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#webhook-deliveries).

### Enhancement

- **Rerun, retry and gate actions on a Run a redelivery replaced answer 409**, naming the Run that
  replaced it. See
  [Webhook deliveries](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#webhook-deliveries).
- **Webhook deliveries are pruned after 30 days.** `retention.webhookDeliveryDays`
  (`SCARAB_RETENTION_WEBHOOK_DELIVERY_DAYS`) sets the period; the server refuses to start under
  7 days. The table was never pruned before. See
  [Environment variables](https://thulasi-ram.github.io/scarab-ci/usage/environment-variables/).

## [0.7.1] - 2026-11-22

### Breaking changes

- **A GitHub push of 300 or more changed files has an unknown `event.changed_paths`, so its
  path-filtered Pipelines run.** A push's list now comes from the forge's compare API (see
  Enhancement), and GitHub's lists at most 300 files. Before, a push of up to 2,999 files had a
  list, read from the webhook payload. The activity log says `300 or more files changed`.
- **A push's file list on Forgejo needs Forgejo 16.0.1 or later.** An older Forgejo, or a Gitea
  whose compare answer has no per-commit files, gives an unknown list on every push, so its
  path-filtered Pipelines always run. Pull requests are not affected.
- **A `changed_paths` filter is not a deploy guard.** An unknown list counts as true and the
  Pipeline runs, and a list is unknown during a forge outage, when the forge is slow or
  rate-limits Scarab, and on every GitHub push of 300 or more files. A Pipeline that runs a deploy
  when `infra/` changed also runs then; guard a deploy with an Environment's protection and
  approvals. The reasons a list is unknown changed: "the push payload lists no commits" and "the
  push payload lists only some of its commits" are gone; new ones say the forge answered 404, the
  branch's earlier head is not on the new head's first-parent line (Forgejo), more than 1,000
  commits were pushed (Forgejo), the answer was over 16 MiB, the answer did not list every pushed
  commit or file, or the payload's commit ids are not commit ids. A tool that matches the reason
  text in the activity log needs the new ones. See
  [Changed files](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#changed-files-eventchanged_paths).
- **Migration 0101 validates three of 0099's checks on `log_chunks` when the server starts.**
  `log_chunks_kind`, `log_chunks_reason` and `log_chunks_body` are checked against every stored
  row, under a lock that blocks no read or write, so on a large table the start takes longer.
  The migration waits at most 5 seconds for that lock: while a manual `VACUUM` or `ANALYZE`, an
  anti-wraparound autovacuum or a `CREATE INDEX CONCURRENTLY` runs on `log_chunks`, the server
  stops with `canceling statement due to lock timeout` and Kubernetes restarts it until the other
  session ends. Migration 0102, right after it, adds the `values_too_large` reason to
  `log_chunks_reason` (see Security): it drops the check and adds it again `NOT VALID`, scanning no
  row, under a lock that every other lock on `log_chunks` blocks: an open transaction that read the
  table (a `pg_dump`, a long `SELECT`) makes it stop with the lock timeout, and while it waits, up
  to 5 seconds, log reads and writes on `log_chunks` wait behind it. Migration 0103 then validates it again in its own transaction, under the same lock and
  5-second wait as 0101, so the start scans `log_chunks` once more. A 0.7.0 server does not start
  on a database that ran 0101, 0102 or 0103: to go back, scale the server to zero, run
  `DELETE FROM _sqlx_migrations WHERE version IN (101, 102, 103);` and install 0.7.0. To go back
  to 0.6, `rollback/0099_revert.sql` now reverts 0101 to 0103 too, and a second run of it changes
  nothing (it failed with `column "kind" does not exist`). See
  [Migration 0101](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#migration-0101)
  and [Migrations 0102 and 0103](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#migrations-0102-and-0103).
- **A webhook delivery without a delivery id is refused with 400** when forge connections are
  configured, since it could not be deduplicated. GitHub and Forgejo send the header on every
  delivery; a hand-made request or script that posts to `/webhooks/github` or `/webhooks/forgejo`
  must send `X-GitHub-Delivery` or `X-Forgejo-Delivery`.

### Security

- **The refusal for an unknown placement profile no longer lists the operator's profiles.** It
  named every profile in the registry, so a repository author could list them by naming one that
  does not exist. It now names the step and the profile only. See
  [Placement & resources](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#placement--resources).
- **Overlapping secret values are redacted as one `***`, and no byte of either is stored.** The
  redactor replaced the longest value at a position and went on after it, so a value that started
  inside it and ended after it kept its end in clear: with the values `user:hunter2pw` and
  `hunter2pw-and-more-secret`, `dsn=user:hunter2pw-and-more-secret` was stored as
  `dsn=***-and-more-secret` (git-bug 32c3c10, present before 0.7.0). The redactor now finds every
  match first and stores each run of bytes they cover as one `***`; values that only touch stay
  two. A value that repeats a word, printed twice in a row, is now one `***` (`abab` twice, was
  `******`). See [Edges of a value](https://thulasi-ram.github.io/scarab-ci/usage/run-logs/#edges-of-a-value).
- **A log part that starts inside a value no longer stores the value's end, however the log was
  read in chunks.** In 0.7.0, a part after a `source_restarted` note that began with 8 bytes ending
  one value and starting another stored the second value's last bytes when the read was cut after
  those 8 bytes (git-bug 2599a7b). That case now stores `***`.
- **The start of every log is checked against the ends of values.** 0.7.0 starred a value's last
  8 or more bytes only at the start of a part after a `source_restarted` note; now the first part
  of every log gets the same rule. Output that begins with 8 or more bytes that end a secret value
  shows `***` there, and the first bytes of a log can appear a moment later.
- **A log part that lies wholly inside a value is `***`.** A part that starts after a value's first
  byte and whose container ended before the value's last byte (the kubelet rotated the file between
  two lines of a PEM key, and the process ended) stored those lines. It now stores `***` when the
  part is 8 bytes or longer.
- **A step whose secret values add up to more than 256 KiB has its log not stored.** It gets one
  `not_stored` note with the reason `values_too_large`, the server reads none of its log, and a
  failure cause about it is replaced by "the cause was not stored". The redactor keeps up to 52
  bytes of lookup tables per value byte, so the cap holds them at 13 MiB per step being read. A
  server keeps at most 128 MiB of these tables by default (`SCARAB_LOG_AUTOMATA_BUDGET_MIB`, chart value
  `scarab.logAutomataBudgetMib`), frees a step's tables when its last log read ends, and builds
  them for 2 steps at a time; a read that does not fit waits for another to end. A value is never
  redacted in part.
- **A failure cause that ends in the first bytes of a secret value has them replaced by `***`.**
  The executor keeps 1,024 bytes of an API server message (an admission denial) and could cut it
  inside a value; the part before the cut was no occurrence and was stored. A cut message now ends
  with `…`, and the bytes before it count as the end of the cause.
- **Rows already stored are not rewritten.** A value's end that 0.7.0 stored stays stored. A
  re-read of a part stored by 0.7.0 that held an overlap stores one `source_restarted` note and a
  second, redacted copy.
- **Overlapping values are redacted in full only once every replica runs this version.** During a
  rolling upgrade, a 0.7.0 replica that takes over a log's tail can store its own copy with the
  0.7.0 redactor after a `source_restarted` note.
- **Every GitHub and Forgejo answer, and every answer from the login provider, is read up to
  16 MiB.** Only the compare answer had a cap; a forge that sent a longer answer to any other call,
  an error answer included, had it read whole into the server's memory, and so did the OAuth or
  OIDC provider's token, userinfo, discovery and key set answers at login. A longer forge answer
  now fails the call with `the forge's answer was over 16777216 bytes and was not read`, a longer
  provider answer fails the login, and none of either is parsed (git-bug bfa8dfd).

### Features

- **A `when:` can read `event.changed_paths_known`** to tell an unknown changed files list from a
  known one. It is `true` when Scarab has the complete list, an empty one included, and `false`
  when the list is unknown and on every trigger with no list (`tag`, `release`, `comment`,
  `cron`, `manual`, `api`, `upstream`). An unknown list still counts as true, so `when:
  event.changed_paths_known && event.changed_paths.exists(p, p.startsWith("infra/"))` is how a
  trigger skips on an unknown list. A template cannot read it. See
  [Changed files](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#changed-files-eventchanged_paths).

### Enhancement

- **A push's changed files come from the forge's compare API**, from the branch's head before the
  push to its head after it, asked once per delivery and only when a Pipeline whose `push` trigger
  matches reads `event.changed_paths`. The list now includes a file changed only in a merge's
  conflict resolution, on GitHub and Forgejo, and a forced push to Forgejo gives an unknown list
  (`forced push`) instead of only the files of the commits it added, so its path-filtered
  Pipelines run. A forge answer is read up to 16 MiB. See
  [Changed files](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#changed-files-eventchanged_paths).

### Bug Fixes

- **A Pod Security or LimitRange denial caused by a step's `k8s_overlay` fails the step.** It was
  a launch error that the scheduler retried until the Run dead-lettered. When Kubernetes refuses a
  step Pod with a 400, 403 or 422, Scarab now dry-runs the same Pod and, when that is refused
  again, the Pod without the overlay: up to two more requests to the API server. The step fails
  as a configuration error only when the same Pod is refused twice and the Pod without the overlay
  passes. A refusal gone by the dry run, an RBAC denial and a ResourceQuota denial (matched by
  Kubernetes' own `is forbidden: exceeded quota: ` text, so a policy message that only contains
  the words still fails the step) stay launch errors. A webhook that refuses for a reason of the
  moment on both requests fails the step; rerun it. The API server's message in the failure is
  cut to 1,024 bytes, also for a refusal by the chart's admission policy. See
  [Placement & resources](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#placement--resources).
- **A webhook delivery whose forge stopped waiting still creates its Runs.** The work runs in a
  task of its own, and the delivery id is recorded inside it, so a delivery dropped before the
  task started records nothing and its redelivery is processed. At most 64 deliveries run at once;
  one that gets no turn within 10 seconds is answered 503 with nothing recorded. On shutdown the
  server waits up to 20 seconds for running deliveries. See
  [Webhook deliveries](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#webhook-deliveries).
- **A delivery whose Pipeline files could not be read from the forge can be redelivered.** A
  failed read is tried three times. When it still fails and no Run was created, the delivery id
  is forgotten and the answer is 502, so a redelivery creates the Runs; before, the answer was
  200 `no matching pipeline` and a redelivery was a duplicate. When some Runs were created, the
  answer is 202 with `"incomplete": true`.

### Tests

- **`just test chaos kill-tailer`** (rank 2) SIGKILLs the server replica that owns a step's log
  tail lease while the step prints, and checks that each log's lines are stored whole and in
  order or the log ends in a note, and that the step's secret is in no stored object and not in
  the log API.
- **`just test e2e` checks that a rerun step that writes the same bytes skips the step after
  it.**
- **`just test record-compare`** records the Forgejo compare answers the adapter's tests read,
  from the kind stack's Forgejo.

### Documentation

- **Set `kernel.yama.ptrace_scope` to 1 or more on the nodes that run step Pods.** A new section
  says what it stops and what it does not, its cost, how to read a node's value, and how to set
  it on Amazon Linux 2023 nodes with Karpenter. Scarab does not check it. See
  [Hardening the nodes that run step Pods](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#hardening-the-nodes-that-run-step-pods).
- **The 0.7 docs site builds again.** The 0.7.0 publish stopped at a `<file>` in the Pipeline
  syntax page.

### Misc

- **CI builds the docs site on pull requests that change it**, so an MDX error fails the pull
  request instead of the release.
- **The kind stack runs step Pods in the chart's default namespace, `scarab-steps`**, not the
  release namespace. The e2e and chaos harnesses read the step namespace from the server's
  ConfigMap.

## [0.7.0] - 2026-11-22

### Breaking changes

- **Let running Runs finish before you upgrade.** Scarab now stores a step's log only when it
  launched the step with a value ledger (see Security). A step or shared service that runs across
  the upgrade stores nothing after it: its log ends with the note "the rest of this log was not
  stored: this step was started by an earlier Scarab version, so its secret values are not known",
  after the part stored before the upgrade, and a failure cause about it reads "the cause was not
  stored: it may quote secret values that could not be checked". `kubectl -n <step namespace> get
  pods -l scarab.io/run` lists no Pod when no step runs. See
  [Upgrading to Scarab 0.7](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#upgrading-to-scarab-07).
- **Keep the server Deployment's `strategy.type: Recreate` for this upgrade.** With
  `RollingUpdate`, a step that a 0.6 server launches while the new servers start gets the same
  note and no log: its Pod has no `scarab.io/value-ledger` label, and once migration 0099 has run
  the database refuses log chunks from a 0.6 server. `Recreate`, the chart's default, stops every
  old server before a new one starts.
- **A 0.6 server does not start on a database that ran migration 0099, so a rollback needs the
  revert file.** The 0.6 migrator finds version 99, which it does not know, and stops. To go back:
  let Runs finish and stop new ones, scale the server to zero (`kubectl -n scarab scale
  deploy/scarab --replicas=0`), back up the database, run
  `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f crates/scarab-db-postgres/rollback/0099_revert.sql`
  (it reverts 0100 too), then install the 0.6.1 chart. The revert deletes the notes of logs stored
  by 0.7 and every value ledger; output rows stay, and 0.6 reads them as before. Upgrading again
  runs 0099 and 0100 again. Never drop the `log_chunks_fenced` check on `log_chunks`: during a
  rolling update it is what stops a 0.6 server that is still running from storing output it cannot
  redact. See
  [Rolling back to Scarab 0.6](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#rolling-back-to-scarab-06).
- **Migration 0100 builds an index with `CREATE INDEX CONCURRENTLY`.** It adds
  `attempts_started_at_idx` outside a transaction, so writes to `attempts` go on while it builds. A
  build that fails or is stopped leaves an invalid index behind, and the next server to start drops
  it and builds it again (see Bug Fixes). Migration 0099's checks on `log_chunks` are `NOT VALID`,
  so it scans no stored chunk.
- **Upgrade the chart with the server image: step Pods mount their credentials from Secrets with
  new names.** A step Pod made by 0.7 carries the label `scarab.io/value-ledger: "1"` and mounts
  `<pod>-v-secrets`, `<pod>-v-registry`, `<pod>-v-token` and `<pod>-v-oidc`. The 0.7 chart's
  admission policy allows these and the names 0.6 wrote. Under the 0.6 chart's policy, every step
  Pod that mounts one of the new Secrets is refused and its step fails. A policy or tool of your own
  that matched the old names (`<pod>-secrets`, `<pod>-token`, …) needs the new ones. A re-drive
  that finds a Pod without the label writes no Secret to it; one whose containers never started is
  deleted and created again. See
  [The step Pod admission policy](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#the-step-pod-admission-policy).
- **Forge tokens minted by 0.6 are not revoked after the upgrade.** 0.7 revokes only tokens it finds
  in a value ledger, and a step 0.6 launched has none. A GitHub App token minted for a step that ran
  across the upgrade expires an hour after it was minted.
- **Every replica must use the same master keys, and an old key stays until the rotation metric
  reads 0.** Each step's value ledger is encrypted with the master keys; a replica that cannot
  decrypt it stores none of that step's log. `scarab_secrets_rows_under_nonactive_key` now also
  counts ledger generations under a key that is not the active one; it is set at boot, so restart
  the replicas to read it again. Ledger generations cannot be rewrapped: remove an old key only
  when the metric reads 0 on every replica, at most 24.5 hours after the key stopped being active
  (the longest a ledger lives). Removing it earlier stops the logs of running steps from being stored, and a
  re-drive of such a step fails. See
  [Master keys and value ledgers](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#master-keys-and-value-ledgers).
- **A Pipeline file that does not compile now fails the checks of the Pipelines the event would
  have started.** A broken file still stops every Pipeline in the delivery, and now before any of
  them starts a Run: every file is compiled first. Each file that does not compile is listed as a
  refused Run and posts `failure` under its usual check name with its first compile error, when its
  `on:` names the event or cannot be read. Each other Pipeline whose trigger matches the event,
  `when:` included, posts `failure` with "not run: <file> failed to compile"; one whose `when:`
  cannot be decided posts it too, since it may have run; one whose trigger does not match posts
  nothing, so a Pipeline kept to `main` gets no red check on a feature branch. Before, the broken
  file posted no status, so a required check waited for good, and Pipelines sorted before it had
  already started Runs. See
  [When a Pipeline file does not compile](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#when-a-pipeline-file-does-not-compile).
- **A refused Pipeline now fails its check on the commit.** A Pipeline that a push or pull request
  does not start because a Policy denied it, a sandbox or library rule refused it, an `event` field
  or `forge_token` rule refused it, an approval gate is missing, its `when:` could not be decided,
  or a loop of follow-up Runs or a chain 8 Pipelines long stopped it, posts `failure` under its usual check
  name, on GitHub and Forgejo, with the reason as the description and a link to the repository
  page, where the refused Run is listed. An Environment refusal already did. A branch-scoped
  Environment skipping another branch still posts nothing. Each refused event posts again, also on
  a commit where a later Run of the Pipeline has posted its own status since; the same delivery
  sent twice posts once. See
  [Commit statuses](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#commit-statuses).
- **Closing, merging or labelling a pull request no longer starts its `pull_request` Pipelines.**
  Scarab started Runs for every pull request webhook, so closing or merging a pull request, or
  labelling it, ran the Pipeline again, and a build Pipeline with `push: true` pushed its images
  again. A pull request now starts Runs only when it is opened or reopened, gets new commits, or is
  edited to target another base branch. Other deliveries (closed, merged, labelled, assigned, a
  review request, ready for review, a title or description edit) start no Run and post no status,
  and the webhook answers 200 with `{"ignored": "<reason>"}`. GitHub and Forgejo. See
  [Triggers](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#triggers-on).
- **A step id may not contain `::service-`.** Scarab names a step's sidecar logs
  `<step>::service-<i>`, so a matrix value such as `1]::service-0` gave a step whose log was read
  as another step's sidecar and redacted with that step's values. The compiler refuses a step id,
  written or built from matrix values, that contains it, with one error naming the matrix value.
  See [Fan-out](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#fan-out-matrix).
- **A raw log download writes the server's notes as `[scarab] <text>` lines.** Add
  `?markers=none` to get the stored output bytes only. The `X-Scarab-Log-Markers` header counts the
  notes either way. See [Run logs](https://thulasi-ram.github.io/scarab-ci/usage/run-logs/#through-the-api).

### Security

- **A step's log is redacted with every secret value any launch of it was given, on every
  replica.** Each launch stores the values it hands the step (secrets, registry credential, forge
  token, OIDC token) as a new generation of the step's value ledger, encrypted with the master key,
  in Postgres, before it creates the Pod or any Secret; the replica that reads the log loads every
  generation or none. A re-drive that minted a new forge token on another replica no longer leaves
  the old one unredacted, and a failed re-launch no longer drops the values of the running step.
  The ledger is deleted once every log of the try is stored and its tokens are revoked, or an hour
  after the try or its Run ends once its tokens are revoked. See
  [Secret values](https://thulasi-ram.github.io/scarab-ci/usage/run-logs/#secret-values).
- **Scarab no longer reads secret values back from Kubernetes Secrets.** Neither the log tail nor
  forge token revocation reads them; the Secrets are deleted by name when a try ends.
- **Every forge token minted for a step is revoked once, whichever replica minted it.** Each
  ledger generation records when its token was revoked. A re-drive revokes the tokens of older
  generations only, so a launch that returns late no longer revokes a newer launch's token, and
  the end of the try revokes the rest. A launch whose minted token is in no ledger generation
  revokes it and fails, so a token is never left live with nothing to revoke it. One replica, the
  holder of the lease `ledger-sweep`, retries failed revocations and deletes ledgers every 30
  seconds, in a task of its own beside the scheduler: each step's revocations are cut off at 20
  seconds, a failed one is tried again after 1 minute, doubling to 1 hour, and a ledger past its
  cap (24.5 hours after its first generation, once the try is not running) is deleted anyway; its
  tokens then expire on their own. Tokens minted by 0.6 are not revoked (see Breaking changes).
  See [Forge tokens and when a ledger is deleted](https://thulasi-ram.github.io/scarab-ci/usage/run-logs/#forge-tokens-and-when-a-ledger-is-deleted).
- **A failure cause or infra message is redacted with the values of the step it is about**, read
  from the step's ledger each time a cause is stored, so a value another replica recorded after
  this replica last loaded the ledger is redacted too. A cause about a step with no ledger is
  replaced by "the cause was not stored: it may quote secret values that could not be checked".

### Features

- **The server's notes in a log are their own rows.** A restarted log source, a part not stored
  and an end that could not be read are stored as index rows, not text in the log, so a step that
  prints the same text changes nothing. The Run page shows each as a row set apart from the
  output, the log stream sends `event: marker`, and `scarab logs` prints them on stderr. See
  [Notes in a log](https://thulasi-ram.github.io/scarab-ci/usage/run-logs/#notes-in-a-log).

### Bug Fixes

- **A `when:` that cannot be decided refuses its own Pipeline only.** A trigger or Step `when:`
  that failed to evaluate (for example, one reading an event field that is not there) stopped the
  whole delivery, so the Pipeline files after it in `.scarab/` were not evaluated. That Pipeline is
  now listed as a refused Run with the error and fails its check, and the other files still start
  their Runs.
- **Two replicas no longer write one log at once.** Every log chunk is stored under the lease of
  the log it belongs to, and the database refuses a chunk from a replica whose lease was taken over
  or that holds another log's lease, so chunks are no longer dropped, reordered or pointed at
  another replica's body. Chunk bodies are stored under their content hash, so a second read never
  overwrites a stored body.
- **A log is complete only when its container ended.** A read that ended while the container still
  ran (a kubelet restart, a dropped connection) was taken as the end of the log, so output after it
  was lost. The server now asks Kubernetes and reads again. A crashed sidecar or shared service
  keeps the output of its next run; while its container waits to restart, it is read again after
  3 seconds, doubling to 60.
- **A live log no longer stops on a dead connection.** A followed log read had no read timeout,
  and the Kubernetes client has no TCP keepalive setting, so a connection a node or load balancer
  dropped without a reset froze the log until the step ended. A follow that gets no byte for 5
  minutes now fails, is opened again and is compared with the stored part.
- **The rest of a log is no longer lost or withheld after a broken read.** The "from now on" and
  "withheld" fallbacks are gone: the server compares a new read with the stored part by digests,
  stores the source again after a note when it differs, and no longer fetches every stored chunk
  on each retry.
- **A value cut at the end of a log, or at the start of a part after a restart, is stored as
  `***`.**
- **A step that ended while no server ran, or whose read hung, still gets its log stored or
  closed**, within 30 minutes of the step ending. A step cancelled before it started gets no note.
- **A library can move to a new commit when its file did not change.** A tag or branch that
  moved to a commit with the same library file produced no diff, and the review page showed
  "This version is installed already" with Upgrade turned off, so the installation stayed at the
  old ref and commit. The review page now says the file is the same at the new commit, and
  **Move to this commit** moves the installation there, with the same passkey confirmation and
  trust boxes as an upgrade; the security log names both commits. The fetch answer has
  `content_unchanged`, an installation's `source` names the commit it is at, and an install at
  the ref and commit already installed is refused with 409. Runs inline the same content, and
  Runs created before the move do not change. See
  [Upgrade](https://thulasi-ram.github.io/scarab-ci/usage/libraries/#upgrade).
- **A request no longer fails with "tried to clone a span that already closed".** The server's
  request-id middleware held its tracing span entered across an await, so a request that finished
  on another worker thread left its closed span on the first thread, and a later request there
  could panic. It now enters the span for each poll of the request. Seen as a failed status poll
  in the Argo CD plugin's end-to-end test.
- **A forge token recorded after the end of a try was seen is revoked.** A launch on a replica
  that no longer drives the Run can record a new token in the step's value ledger after another
  replica saw the try end and revoked the tokens then in it. The ledger is no longer taken as
  revoked: the next end of the try or the ledger sweep revokes the new token, once.
- **A value ledger is deleted only at the generation its deletion was decided on.** A generation
  that a late launch writes between the decision and the delete is kept, and the ledger sweep
  revokes its token and deletes the ledger on its next pass.
- **A forge token minted for a launch that is refused before its value ledger is written is
  revoked at once**, for example for a step whose secret is not in its scope. The token was in no
  ledger, so nothing revoked it and it lived until it expired.
- **A server that shuts down cleanly releases the `ledger-sweep` lease.** Before, the next
  replica waited up to the lease's 6 minutes before it swept.
- **The server builds `attempts_started_at_idx` again when an earlier build left it invalid.**
  Migration 0100 builds the index with `CREATE INDEX CONCURRENTLY`. A build that failed or was
  stopped left an invalid index, which the migration's `IF NOT EXISTS` passed over, so the query
  for logs still to be read scanned `attempts`. At start, after the migrations, the server now
  drops an invalid index of that name and builds it again, under a lock, so two replicas that
  start at once do not build it together.

### Tests

- **The kind tier checks logs and the admission policy on a real cluster.** `just test e2e` (run on
  pull requests labelled `ci:full`) now has a step that prints numbered lines and an Environment
  secret across a server SIGKILL, a kubelet restart and a containerd restart: every line is stored
  in order within each part, a gap or repeat sits only after a `source_restarted` note, and the
  secret appears in neither the raw download nor the stream. The admission policy case admits a
  Pod with the four `-v-` names and refuses another Pod's, and 40 short step Pods confirm a clean
  end on a real kubelet. A host test evaluates the chart's admission policy expression against the
  Secret names the executor writes.

### Misc

- **Migration 0099 changed before the release.** A local kind stack whose database ran an
  unreleased build of it needs `just stack down` and `just stack up`.

## [0.6.1] - 2026-11-20

### Bug Fixes

- **The log pane shows "Loading the log…" while a try's log is fetched.** It said "No log output
  was captured for this try." before the first byte arrived. It says so now only after the server
  ended the stream with nothing stored, or the stream stayed open and quiet. When the server
  reports a read failure, the stream cannot be opened, or it does not open within 20 seconds, the
  pane says "Could not load the log: <reason>." with a Retry button. Step, sidecar and service
  logs.

## [0.6.0] - 2026-11-20

### Breaking changes

- **The chart's new step Pod admission policy is cluster-scoped.** On Kubernetes 1.30+ the chart
  now creates a ValidatingAdmissionPolicy and a ValidatingAdmissionPolicyBinding
  (`admissionregistration.k8s.io`), so the account that runs `helm upgrade` needs rights to create
  them. With `scarab.createNamespace: false`, the setting for an installer with rights in the
  release namespace only, the chart leaves the policy out and the install notes say how to turn it
  on (`scarab.admissionPolicy.enabled: true`). Any other install without those rights sets
  `scarab.admissionPolicy.enabled: false`. See [The step Pod admission policy](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#the-step-pod-admission-policy).
- **The render fails when the placement config asks for a host field while the policy is on.** A
  `scarab.placement` baseline or profile with a `hostPath` volume, `hostNetwork`, `hostPID` or
  `hostIPC` would have every step Pod it places refused, so `helm upgrade` now fails naming the
  baseline or profile. Remove the field, or set `scarab.admissionPolicy.enabled: false`. The render
  also fails when step Pods share the release namespace and the server's ServiceAccount is
  `default` (`serviceAccount.create: false` with no name) or another name the policy allows: give
  the server its own ServiceAccount, run step Pods in another namespace, or turn the policy off.
- **Migration 0098 rewrites the `step_runs` table; plan the upgrade window.** It gives every
  existing Step a key, which rewrites the table under a lock that blocks every read and write of
  Steps until it ends: at least 7 µs a Step on Postgres 16 (measured on narrow rows; Steps with
  large stored specs take longer), so 7 s or more for a million Steps. The server runs it before it
  listens, and the chart's new `startupProbe` gives it 30 minutes before liveness counts; raise
  `startupProbe.failureThreshold` for a larger database. With more than one replica and a rolling
  update, the replicas still on the old version wait on the lock, and until the rollout ends an old
  replica takes a key in a step URL for an unknown Step id: a results POST gets a 401, which the
  results sidecar retries, and a read gets a 404 or an empty answer. Once 0098 has run, a 0.5.x
  server refuses to start on the database, so a rollback needs a database backup from before the
  upgrade.
- **`GET /v1/runs/{id}/steps/{step}/results` for a Step the Run does not have answers 404.** It
  answered `200 []`. A script that polls results for a Step name that is not in the Run gets a 404.

### Security

- **The chart installs an admission policy that holds step Pods to their own Secrets and
  ServiceAccount.** A ValidatingAdmissionPolicy refuses a Pod the server's ServiceAccount creates
  in the step namespace when it names a Secret other than its own per-Pod Secrets and the ones
  `scarab.placement` or `scarab.admissionPolicy.allowSecrets` names, runs as a ServiceAccount
  other than `default` and the ones the placement profiles or
  `scarab.admissionPolicy.allowServiceAccounts` name, or asks for `hostPath`, `hostNetwork`,
  `hostPID` or `hostIPC`. It holds both namespace modes, `<release namespace>-steps` and
  `scarab.namespace` set to the release namespace. A step, shared service or debug shell whose Pod
  it refuses fails with the policy's reason. It needs Kubernetes 1.30+; on an older cluster the
  chart skips it and the install notes say so. Set
  `scarab.admissionPolicy.validationActions: [Audit]` to try it first. See
  [The step Pod admission policy](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#the-step-pod-admission-policy).

### Features

- **A library keeps the ref it was fetched at and the commit that ref resolved to.** The library
  list, each library's page, the review page and the upgrade diff show them as
  `v1.2.0 → 1a2b3c4` (the commit alone for a source pinned with `@<commit>`), with the full commit
  in the commit's title and a click to copy it. An upgrade reads from the installed ref and commit
  to the fetched ones, and Upgrade starts from the installed ref. The fetch answer and every
  installation carry `requested_ref` and `resolved_commit`, and the install's passkey
  confirmation and security log name them. An installation records the ones of the fetch it
  installed: fetching the same content again under another ref does not change it. An install
  that names the fetch it reviewed is refused with a 409 when the same content was fetched again
  in between at another ref or commit. Migration
  `0097` adds nullable columns and fills in the commit of every library installed before it; their
  ref stays empty. See
  [The ref and the commit](https://thulasi-ram.github.io/scarab-ci/usage/libraries/#the-ref-and-the-commit).

- **Step keys.** Each Step of a Run has a key: 12 random characters of `a`-`z` and `2`-`7`,
  unique within the Run and kept across retries, reruns and Takes. `GET /v1/runs/{id}` lists it
  as `steps[].key`, and every `/v1/runs/{id}/steps/{step}/…` and `/v1/runs/{id}/gates/{step}/…`
  route takes it as `{step}`. A Step id, percent-encoded, still works. Migration 0098 gives every
  existing Step a key. See
  [Step keys](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#step-keys).

### Bug Fixes

- **Results of a Step whose id holds `/`, `[`, `]`, `,` or `=` are stored.** Every Step of an
  invoked library has such an id (`amd64/image`), and so does a matrix Step (`test[os=linux]`). On
  Kubernetes the results sidecar put the raw id in its URL, the request matched no API route, and
  the server answered it with the web UI and a 200. The sidecar logged "results posted", nothing
  was stored, the Run page said the try published no results, and a later Step that read them got
  an empty value: the build library's push Step refused with an empty `SCARAB_BUILD_DIGEST`. The
  results sidecar now names the Step by its key, and `scarab.resultsApiUrl` should point at the
  in-cluster Service (see
  [A proxy in front of Scarab](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#a-proxy-in-front-of-scarab)).
- **Step requests no longer need a proxy that keeps `%2F`.** The web UI, `scarab rerun` and the
  results sidecar name a Step by its key, so the Run page shows the logs and results of an invoked
  or matrix Step, and reruns it, behind a gateway that decodes `%2F` or redirects to the decoded
  path (Envoy Gateway's default). Only an API caller that sends a Step id holding `/` still needs
  the proxy to keep `%2F`.
- **The results sidecar counts only the server's 202 as delivered.** Any other answer, a 200 or a
  redirect included, is logged with its status and retried. After 6 tries the sidecar's log says
  the results were not delivered and it exits 1 instead of 0, and the Step fails: a Step whose
  results were lost in 0.5.0 without a word now fails. A `scarab.resultsApiUrl` that points at a
  gateway that redirects or rewrites the path is the likely cause.
- **An unknown `/v1/…` path answers a JSON 404.** The web UI answered every request no route
  matched, under `/v1` and for every method, with its page and a 200. Requests under `/v1`,
  `/webhooks` and `/.well-known`, and requests with a method other than GET or HEAD, now get
  `404 {"code":"not_found",…}`. An org named `v1` or `webhooks` loses its deep links: opening or
  reloading `/v1/<repo>` or `/webhooks/<repo>/…` gets the JSON 404 instead of the page. An uptime
  check aimed at a path Scarab never served now gets a 404 too; the chart's probes use `/livez`
  and `/readyz`.
- **The Details link of a commit status opens the Run.** It pointed at `/runs/<id>`, which the web
  UI showed as an empty repository; it is now `/<org>/<repo>/runs/<id>`. Statuses posted by an
  earlier version keep the old link.
- **A long log downloads and loads at the speed of the object store.** The raw download and the
  Run page fetched a log's stored chunks one at a time, and the log tail stored one chunk per
  read of the container log (at most 8 KiB, often one line), so a 19.8 MB log was thousands of
  chunks and downloaded at about 22 KB/s. The tail now stores chunks of up to 256 KiB (or what it
  read in 250 ms), and readers fetch up to 16 chunks ahead, in order. Logs stored by an earlier
  version keep their small chunks.
- **A step's log is stored while the step prints, not minutes after it ended.** The tail wrote
  each small read to the object store and the database in turn, so a step that printed fast
  ended long before its log was stored. With 256 KiB chunks it keeps up.
- **The Run page follows a log that is still being stored.** For a try that had ended while its
  log was still being stored, the page said "No log output was captured for this try", and the
  log stream of a finished Run ended with the part stored so far. The stream now follows the log
  of an ended try until the replica storing it is done (at most 10 minutes past the Run's end),
  sends a `storing` event, and the page says "The log is still being stored." until then, or
  "reload to check again" once the server stops waiting.
- **The log notice gives the log's size and the part shown.** The pane loads at least the last
  2 MiB (from the stored chunk that holds the cut, where it used to start after it), and the
  notice takes the log's size from the server, so it no longer says "Showing the last 1.0 MB of
  17.9 MB" for a 19.8 MB log whose end is still loading. The size grows as more is stored, says
  "so far" while the try runs, and is named in KiB, MiB and GiB, the powers of 1024 it is
  counted in.

## [0.5.0] - 2026-11-20

### Breaking changes

- **Step Pods run in a namespace of their own by default.** With the k8s executor, `rbac.create`
  and `scarab.createNamespace` on (the defaults), an empty `scarab.namespace` now means
  `<release namespace>-steps`, which the chart creates, instead of the release namespace, so
  pipeline code no longer runs beside the server's Secret and ServiceAccount. The executor's Role
  and RoleBinding move with it. Step Pods running during the upgrade stay in the release
  namespace, and the new server does not see or delete them: it marks a step that was still
  running lost, and the step's retry policy decides whether it runs again. Let running Runs finish
  before you upgrade, or set `scarab.namespace` to the release namespace to keep step Pods where
  they are. Creating a Namespace needs cluster-wide rights: an installer with rights only in the
  release namespace sets `scarab.createNamespace: false` (step Pods then run in the release
  namespace) or names an existing namespace in `scarab.namespace`. With `rbac.create: false` an
  empty `scarab.namespace` still means the release namespace, where your own RoleBinding is.
  Recreate in the new namespace what you set up for step Pods (a LimitRange, `imagePullSecrets`,
  the ServiceAccounts placement profiles name). Installs that set `scarab.namespace` already see
  no change. See
  [Where step Pods run](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#where-step-pods-run).
- **A step's `k8s_overlay` may set only an allowed list of Pod fields, and its labels,
  annotations and tolerations only with keys the operator lists** (git-bug 24a3126, 743545c,
  5b6b5cf). The Security entry below says why. An overlay that worked before is refused when it:
  - sets any label, annotation or toleration whose key the operator has not listed. Nothing is
    listed by default, so this covers team or cost labels, `karpenter.sh/do-not-disrupt`,
    `cluster-autoscaler.kubernetes.io/safe-to-evict`, Prometheus or Datadog scrape annotations,
    and tolerations of a GPU or spot pool taint. To allow a key, list it in the placement config
    (the chart value `scarab.placement.author_overlay`), for example
    `author_overlay: { label_keys: [team], annotation_keys: ["karpenter.sh/do-not-disrupt"], toleration_keys: [nvidia.com/gpu] }`.
    Each entry is an exact key, `prefix/*` (a prefix with no `/` of its own), or `*` for every
    key with no prefix. Keys under
    `scarab.io/`, `scarab.dev/` and `app.kubernetes.io/`, the AppArmor and seccomp annotations,
    `node-role.kubernetes.io/` taints and a toleration with an empty or missing key stay refused
    even when listed;
  - sets `spec.affinity` other than `nodeAffinity` (Pod affinity and anti-affinity), or any field
    outside the list, such as `priorityClassName`, `schedulerName`, `serviceAccountName`, a host
    field or a Secret reference;
  - declares a volume with a name the Pod already has, or lists one twice;
  - changes or removes what the placement baseline or a profile set, such as a baseline
    toleration or a profile's variable.

  Move such a setting into a placement profile (under the profile's `k8s`), where these limits do
  not apply, and name the profile in the step's `placement_profiles`. A misspelled key inside
  `author_overlay` stops the server at boot, and a malformed entry fails validation. See
  [Placement & resources](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#placement--resources).
- **An API script that installs or upgrades a library whose source holds a trust grant must
  send `carry_grants`** (git-bug 8c62098). Copy the list from the `carried_grants` field of the
  `POST /v1/orgs/{org}/libraries/fetch` answer into the `POST /v1/orgs/{org}/library-installations`
  body. It names every grant the source holds: forge credentials, the registry credential and the
  build sandbox. Without it the install fails with a 400 that names the grants. A source with no
  grant needs nothing. See
  [Upgrade](https://thulasi-ram.github.io/scarab-ci/usage/libraries/#upgrade).
- **A step with `registry_auth: true` may not set `services:`** (git-bug d2a8efc). Such a Pipeline
  no longer compiles. The Security entry below says why. The build library's push step sets no
  services, so it is unaffected.
- **A service with `run_as_root: true` beside a non-zero `run_as_user` no longer compiles**
  (git-bug 1a20384). The two fields contradict each other. `run_as_root: true` beside
  `run_as_user: 0` is the same request and compiles, and runs as root. A step's `security` block
  follows the same rule. See
  [Steps: the step shape](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#steps-the-step-shape).
- **Install the build library again from the release commit, and change the ECR login init
  container** (git-bug 1a20384, 23a29ab, 410eed3). The build library's fixes below reach an org
  only through a new install. Its push step now runs as uid 1000. The ECR guide's `ecr-login` init container runs as uid 1000 too, with `HOME=/tmp`, so the
  push step can read the `0600` login file it writes: an operator who set up that profile from the
  guide changes its `securityContext` and env to match. See
  [The placement profile](https://thulasi-ram.github.io/scarab-ci/usage/pushing-to-ecr/#2-the-placement-profile).
- **A `run.create` Policy counts and sees services** (git-bug 328010f). While an enforced
  `run.create` Policy applies, Run creation refuses a Run with more than 8 sidecar services on one
  step, more than 32 shared services, or more than 4 grants on one service. A sidecar that runs as
  root (`run_as_root: true` or `run_as_user: 0`) now puts `run-as-root` in its step's `grants`, so
  a Policy that denies root now refuses Runs it passed before. To keep such a Run, allow the
  service in the Policy by reading the step's `services`, or run the service as a non-root uid. The
  Security entry below says why. See
  [Policies: rules over services](https://thulasi-ram.github.io/scarab-ci/usage/policies/#rules-over-services).

### Security

- **A step's `k8s_overlay` may set only an allowed list of Pod fields** (git-bug 24a3126, 743545c,
  5b6b5cf). An Environment that permits raw overlays let a pipeline author set any Pod field: mount
  the server's Secret or another Run's per-Pod Secret by its name, run as the server's
  ServiceAccount, use the host's network, PID namespace or filesystem, run privileged, or point
  the sidecars at another address with `hostAliases` or `dnsConfig`. The overlay may now set
  `nodeSelector`, `affinity.nodeAffinity` and `topologySpreadConstraints`, emptyDir volumes with
  new names, and the step container's `resources`, literal `env` and mounts of those volumes.
  Labels, annotations and tolerations are allowed only for keys the operator lists: a label can
  put the Pod in a NetworkPolicy's or a Service's selector, an annotation can ask an admission
  webhook for an IAM role or a Vault or mesh sidecar, and a toleration lets the Pod onto a node
  pool kept for something else. Pod anti-affinity is refused because a required one keeps other
  Pods off the step Pod's nodes. A volume the overlay re-declared by name merged into the
  operator's volume of that name, so the step container could mount it; that is refused now. The
  overlay may add to the Pod but not change what the placement baseline or a profile set. Run
  creation, `scarab validate --server` and the policy test refuse with the field's path, and the
  executor checks again before it creates the Pod. Breaking changes above says what to do. See
  [Placement & resources](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#placement--resources).
- **The workspace drain checks its fence against the Pod's name** (git-bug 13f0c09). The drain read
  the `{run, step, attempt}` fence from the step container's env, which the Pod spec sets. It now
  refuses a fence whose step Pod name is not the Pod's own name.
- **Installing or upgrading a library names the grants its source's trust gives the new
  commit** (git-bug 8c62098). Trust stays keyed by source, so a new commit from a source trusted
  with forge credentials, the registry credential or the build sandbox gets them too, and until
  now nothing said so. The fetch answer lists every grant the source holds in `carried_grants`;
  the install must name the same grants in `carry_grants`, or it fails with a 400 that names them.
  The review page shows one box per grant, and **Upgrade** stays off until each is ticked. The
  step-up summary and the `op.completed` security event name the grants carried. The install
  checks `carry_grants` before it asks for step-up, so a missing or wrong list is a 400 and uses
  no confirmation, and it compares the grants again inside the install's own transaction, so a
  grant another admin gives the source in between is refused with a 400 that names the grants
  (git-bug 9c54b46). See
  [Upgrade](https://thulasi-ram.github.io/scarab-ci/usage/libraries/#upgrade).
- **The build library's push step pushes only the image the build step built** (git-bug 23a29ab).
  It receives BuildKit's `containerimage.digest` from the build step's `image` result and refuses
  (exit 2) a layout whose `index.json` does not name exactly that one manifest, or whose manifest
  file does not hash to its digest: a stale, half-written or swapped layout. It also refuses an
  `index.json` that holds a backslash, a byte that is not printable ASCII, or the word `digest` in
  any case other than once, since crane's JSON decoder reads keys in any case and decodes escapes.
  crane then pushes from an `index.json` the step writes, naming only the checked manifest. If
  crane reports another digest, the step fails and writes no `push` result. The check does not
  cover a build that rewrites its own `image` result as well as the layout. When the server
  collects no step results, the step checks only the layout, pushes, and logs a line starting
  `scarab: warning:`. See
  [Building an image](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#building-an-image).
- **The build library refuses a `build_args` name that starts with `BUILDKIT_`** (git-bug 410eed3).
  BuildKit reads those arguments as settings, and `BUILDKIT_SYNTAX` names a frontend image that it
  pulls and runs, so a `build_args` value built from text someone else writes could pick the
  image. The input's `validate:` rule and the build step's script both refuse such a name in any
  case, and the script also refuses a control character in a value. The docs now say not to build
  `build_args` from free text.
- **A step with `registry_auth: true` may not set `services:`** (git-bug d2a8efc). A sidecar
  service runs in the step's Pod, under the ServiceAccount a `registry_auth_only` placement profile
  gives that Pod, and the IRSA skip list in the ECR guide does not name `service-N` containers.
- **The build library's push step no longer runs as root** (git-bug 1a20384). It sets
  `security: { run_as_user: 1000 }` in place of `run_as_root: true`, so its Policy input no longer
  lists the `run-as-root` grant and an org Policy that denies root no longer refuses every build.
- **A `run.create` Policy sees services** (git-bug 328010f). The Policy input listed no service,
  so a Policy that denies root saw a step's `run_as_root` but not a service's, and a Run with a
  root service passed it. Each step now lists its sidecar services under `services`, and the Run's
  shared services are in a top-level `services`, each with `image`, `digest`, `run_as_root`,
  `run_as_user` and `grants`. `run_as_root` is true for `run_as_root: true` and for
  `run_as_user: 0`. A root sidecar also puts `run-as-root` in its step's `grants`, so a Policy
  written against step grants now refuses it; a root shared service belongs to no step, and a rule
  reads the top-level `services` to see it. Decisions recorded before have neither field.
  Breaking changes above gives the limits on services and what an existing Policy now refuses. See
  [Policies: rules over services](https://thulasi-ram.github.io/scarab-ci/usage/policies/#rules-over-services).
- **A server replica that reads a step's log redacts that step's secrets, even when another
  replica launched the step.** The values to redact were held only in the memory of the replica
  that launched the step. When another replica took over the log tail, as on any server roll while
  a step ran, it stored the step's output as printed, secrets included. A replica now reads the
  step's secret values, its registry credential, its forge token and its OIDC token from the step
  Pod's Secrets before it claims the log tail and before it reads any of the log, and keeps them
  until the log is complete. A read that fails is never taken as "no secrets": while the step runs,
  the replica reads no log and tries again later. When the step has ended and the values were
  never read (its Secrets are deleted when its try ends, or the read keeps failing), the replica
  stores this line in place of the rest of the log, and logs a warning:
  `scarab: the rest of this log was not stored: its secret values could not be read`. Before, a
  replica that a dead replica's tail lease kept away until the step ended read no values and
  stored the end of the log as printed. When a re-read differs from the stored part where that
  part holds `***`, the replica no longer stops storing the log with no line saying so: for a
  running step it stores
  `scarab: earlier output could not be checked; showing output from now on` and then the output
  printed from then on (what was printed in between is not stored), and for a step that has
  ended it stores
  `scarab: the rest of this log was withheld: it could not be checked against the part already stored`.
  See
  [Run logs](https://thulasi-ram.github.io/scarab-ci/usage/run-logs/#how-the-server-stores-a-log).
- **A step's secret values redact only that step's log.** The values were one list per server,
  for every step of every Run, kept for the life of the process. Every log byte was checked
  against the whole list, under one lock, so with a forge token or an OIDC token added at each
  launch, storing logs slowed down the longer the server ran (about 3 s per MiB of log at 1,000
  values). A step's output equal to another step's secret, in any org, was stored as `***`, which
  showed which values existed, and made a later re-read of that log differ where nothing had been
  redacted for it. Each value is now kept for the log of the step try (or sidecar) it was mounted
  into, and dropped once that log is complete and the step try has ended. A failure message or
  infra condition, which the server reads by Pod and not by log, is redacted with the values of
  every step try that has not ended yet, its own included.
- **Forge and identity tokens mounted into a step are redacted from its log.** Only the step's
  own secrets and its registry credential were redacted. The forge token a step gets with
  `forge_token:` and the OIDC token Scarab issues to a deploy step were stored as printed. Both
  are now registered for the step's log when the step launches, again with the new token on each
  relaunch, and a replica that did not launch the step reads both back from the step Pod's
  Secrets.

### Features

- **Step logs stream in parts and can resume** (git-bug 9ac20c0). The server read a try's whole
  log into memory and sent it as one event. It now reads the log chunk by chunk and sends events of
  about 256 KiB (at most 256 KiB plus two stored chunks), each with an id
  (`<attempt_id>:<next_seq>`). `?from=<id>` or the `Last-Event-ID` header continues after that
  event. An id the server cannot read, or one that names a try outside the stream, is a 400; an
  id with a position past the end of a try's log is not refused, and the stream sends nothing for
  that try until its log passes that position. `?tail=<bytes>` (at most 64 MiB) sends only the end
  of the log, from a chunk boundary, after an `event: truncated` that gives the skipped and total
  bytes. A character a stored chunk cuts in two is sent whole; on a running try the server waits
  at most two polls for the rest, then sends U+FFFD, and on an ended try it sends U+FFFD at once.
  A stream ends one poll after the Run finishes, or when the Run no longer exists.
  `GET /v1/runs/{id}/steps/{step}/logs/raw?attempt=<id>` downloads one try's whole log as plain
  text, with `X-Content-Type-Options: nosniff`. See
  [Run logs](https://thulasi-ram.github.io/scarab-ci/usage/run-logs/).
- **The Run page loads the last 2 MB of a log** (git-bug 9ac20c0). A notice above a longer log
  says how much shows and where line numbers start ("Showing the last 2.0 MB of 14.3 MB. Line
  numbers start here."). **Load full log** reads up to 8 MB, and for a step **Download** saves the
  try's whole log; a shared service's pane has both. The pane keeps
  at most 8 MB, dropping lines from the top; a log with no line breaks is cut to its last 8 MB
  once it passes 16 MB. A dropped connection reconnects after 1 s, 2 s, 4 s and so on up to 30 s
  and continues after the last part received. After three reopens in a row that fail before the
  stream opens, the pane asks the server about its position; only when the server answers 400 does
  it load the end of the log again, as much as it showed. See
  [On the Run page](https://thulasi-ram.github.io/scarab-ci/usage/run-logs/#on-the-run-page).
- **A shared service's log can be downloaded** (git-bug 5ca1f3c).
  `GET /v1/runs/{id}/services/{service}/logs/raw?take=<n>` sends the service's whole log in Take
  `n` (default the current Take) as `text/plain`, named `scarab-<run>-<service>-take<n>.log`, with
  each character of the run id and service name outside `[A-Za-z0-9_-]` replaced by `_`. The
  service pane has **Download** in its header and in the notice above a longer log. See
  [Run logs](https://thulasi-ram.github.io/scarab-ci/usage/run-logs/).
- **A library joins per-architecture images into one multi-architecture image** (git-bug
  794b3ac). `lib:thulasi-ram::scarab-ci::image-index`, the file `libs/image-index.yaml`, runs
  `crane index append` over images named by digest (one `<repository>@sha256:<digest>` per line)
  and pushes the index under a tag. Write each line as
  `${{ has(outputs.amd64.push) ? outputs.amd64.push.ref : '' }}`: on a fork pull request the
  builds push nothing, the lines are empty, and the index step pushes nothing and exits 0; anywhere
  else an empty `images` fails the step. It refuses an image named by tag, an image that is itself
  an index, two images of one platform, and a manifest or config that hides a key from its checks
  with a `\u` escape or a second spelling in other case. It reports the index's digest as
  `outputs.<id>.index.digest`. Its one step holds the registry credential, so an org admin
  installs it and trusts its source with the registry credential. See
  [Joining images into one multi-architecture image](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#joining-images-into-one-multi-architecture-image).
- **A step can name the uid it runs as** (git-bug 1a20384). `security: { run_as_user: <uid> }`
  sets the step container's `runAsUser`, for an image whose `USER` is root or a name. A non-zero
  uid is self-service and still runs with `runAsNonRoot`. `run_as_user: 0` is the same request as
  `run_as_root: true`: it needs the same grant, and Policies see it as `run-as-root` in the step's
  `grants`. `run_as_root: true` beside `run_as_user: 0` compiles; beside a non-zero uid it does
  not. `run_as_user` cannot be combined with `sandbox`. The `run.create` Policy input has a new
  `step.run_as_user` field. A service's `run_as_user: 0` is likewise its `run_as_root` request: it
  ran under `runAsNonRoot` and the kubelet refused it. Running a service as root stays
  self-service; the Security entry on services in the Policy input says what a Policy sees. See
  [Steps: the step shape](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#steps-the-step-shape).

### Enhancement

- **A live log reads only the new part of its chunk index** (git-bug 209ef14). Each poll of a
  running step's log, every 500 ms, read the step's whole list of stored chunks; it now reads the
  rows from its position on. Storing a chunk reads only the newest row.
- **The server warns at startup when `default_resources` sets one axis only** (git-bug 9cfeac4).
  With `cpu_millis` and no `memory_mib`, a step container that sets no memory has no
  `requests.memory` or `limits.memory`; with `memory_mib` and no `cpu_millis`, it has no
  `requests.cpu`. The warning names the missing field and says that a cluster that requires
  resource limits (a Kyverno require-resource-limits policy, for example) will refuse those step
  Pods. See
  [Placement & resources](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#placement--resources).

### Bug Fixes

- **`scarab logs` no longer adds a line break between stored chunks** (git-bug 9ac20c0). It
  printed each `data:` line with a newline after it, so a line split across two stored chunks came
  out as two lines. It now joins an event's lines as Server-Sent Events defines and prints the
  text with nothing added. When the reader of its output goes away (`scarab logs <run> | head`),
  it stops and exits 0; it used to keep its connection open until the Run ended.
- **A `\r\n` in a step's output shows as one line break**, on the Run page and in `scarab logs`.
  It showed as two, with a blank line between. A lone `\r` still shows as a line break. The raw
  download keeps the bytes the step wrote.
- **A short step keeps its logs** (git-bug 1dee2f3). The log tail read a step only while it was
  running, and waited 3 seconds after a read that found the Pod not ready. A step that started and
  finished inside that wait had no logs stored. The server now reads the log of each step, retried
  attempt and service that stops running before its log was read in full, and stores what follows
  the part already stored, as the next entry describes. That first read does not wait out the 3
  second backoff, so a viewer whose stream ended sees the output on the next load.
- **Log output printed after a log tail broke part way is stored** (git-bug de2bd9b). Before, it
  was lost if the step ended before the tail retried, and a retry while the step ran stored the
  earlier lines twice. On a retry, and on the read after a step stops, the server now reads the
  container's log from the start, redacts it as one stream, and compares it with the part already
  stored. When the log begins with exactly that part, the server stores only what follows it.
  When it does not (the kubelet rotated the log file, the container restarted, or the step's
  secret values changed), the server
  stores the line `scarab: the log source restarted; earlier lines may repeat` and then the whole
  log it read, so no output is dropped and earlier lines may show twice. A secret value split
  between two reads of the log, or between two chunks of one read, is redacted; each chunk used to
  be redacted on its own. Each retry reads the stored part back from object storage to compare it.
  Output the kubelet rotated away before the server read it is gone: the marker line says the
  source restarted, and does not recover those lines. Two replicas that tail one step at the same
  time can still store one replica's chunk under the other's index entry. See
  [Run logs](https://thulasi-ram.github.io/scarab-ci/usage/run-logs/#how-the-server-stores-a-log).
- **A step whose Pod is refused at launch fails as a configuration error.** A refusal of the
  step's `k8s_overlay` when the Pod is built (a clash with the placement baseline or a profile, or
  a Run stored before a field left the list) was retried until the Run was dead-lettered. The step
  now fails with the reason.
- **A step whose `k8s_overlay` makes a Pod Kubernetes refuses fails as a configuration error.**
  An overlay that keeps to the allowed fields can still be invalid to Kubernetes: a
  `nodeSelector` value that is not a label value, a memory request above the limit, a volume name
  in capitals. The launch error was retried for 5 minutes and then the Run was dead-lettered. When
  Kubernetes refuses the Pod as invalid (400 or 422), Scarab now creates the Pod without the
  overlay as a dry run; if that passes, the step fails with Kubernetes' message. If it fails too,
  the operator's baseline or a profile is at fault and the launch error stays. A quota or
  permission refusal (403) stays a launch error. See
  [Placement & resources](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#placement--resources).
- **Run creation refuses a placement profile the operator's config does not allow.**
  With the k8s executor, a step that names a profile the registry does not hold, or a
  `registry_auth_only` profile without `registry_auth`, was created and then failed at every
  launch until the Run was dead-lettered. Run creation now refuses it, naming the step and the
  profile, and for an unknown name the profiles the registry holds. `scarab validate --server` and
  the policy test report the same refusal. A `registry_auth_only` profile on a step without
  `registry_auth` that still reaches launch fails the step as a configuration error. A profile
  removed after the Run was created stays a launch error, which a retry covers during a server
  roll. See
  [Placement & resources](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#placement--resources).
- **The Run page's Activity tab words every step status change** (git-bug d390aa3). A change with
  no try read `running → ready`; it now reads "queued", "waiting to retry", "reset to run again",
  "needed again", "skipped because build failed", "skipped by its when: condition" or "passed
  without a try: inputs unchanged".
- **The Run page reads the status names the server's events carry** (git-bug d390aa3). The server
  sends `Running`, `Succeeded`; the page matched only lowercase names. Activity rows for a status
  change all had the plain info mark, a finished try and its step's move to passed or failed took
  two rows, and an earlier version could show a re-armed step that had passed or failed as not
  run.
- **Plugin probe Pods have cpu and memory requests and a memory limit** (git-bug dac7953). A
  namespace that requires resources refused the probe Pods, so the plugin namespace check failed.
  They now carry the same resources as a Plugin Pod's self-check.
- **`scarab validate --server` reports what the server checked** (git-bug 1aa19e6). It printed
  "`lib:` ... its Steps were not checked (use --server to check them)" although the server had
  compiled those libraries, and counted the Run's Steps from the offline check, where each
  library is one Step. With `--server` it now prints the Run's step count as the server compiled
  it and the installed libraries it resolved. The policy test API returns these as `pipeline`. The
  approval gates and warnings from the local check now print before the request, so they show
  when the server cannot be reached or refuses the token.
- **The policy test refuses what Run creation refuses** (git-bug 1aa19e6). A Run of a Pipeline
  whose library Step asks for the build sandbox, a forge token or a yanked version without the
  trust Run creation requires, or whose Step's `k8s_overlay` or privilege request Run creation
  refuses, got `outcome: allow` from `scarab validate --server` and was refused when created. The
  policy test now runs the same checks as Run creation and answers a deny with Run creation's
  reason, also returned as `refusal`. A server with no forge configured leaves the forge token
  check out of the answer and logs that it did. For a manual, api or cron trigger the policy test
  renders a step's image with the Pipeline's input defaults, as Run creation does, so an image
  such as `reg/x@${{ inputs.digest }}` is checked against a privilege grant by its digest.

## [0.4.4] - 2026-11-19

### Enhancement

- **The Run page has run tabs, try tabs and a List view.** Under the summary line, run tabs
  switch between Pipeline, Artifacts and Activity. Artifacts lists the run's files grouped by the
  step that published them, the copy of record by default and earlier copies on request.
  Activity hides the Pod condition events that have cleared and says how many it hides; a
  condition holding a step back stays in view. A step with two or more tries gets a row of try
  tabs, newest first, each with its outcome, duration and why it ran. The graph is drawn at full
  size with nodes wide enough for their names, and a List view shows the steps in dependency
  order with each step's tries under it. The URL keeps the selected step, version, try and tabs.
- **Each attempt in the run detail API has `finished_at`.** `GET /v1/runs/{id}` gives every
  attempt in a step's `attempt_list` the time it finished, read from the run's event log, or null
  while it runs.

### Bug Fixes

- **A Pod waiting for a node is one infra condition while only the node counts change.** The
  scheduler's message changes as nodes come and go (`0/12 nodes` to `0/14 nodes`), and each change
  closed the condition and opened a new one: one run with 7 steps logged 38 condition events.
  Messages that differ only in their numbers are now the same condition.
- **A Pod that is starting no longer shows an old scheduling message.** Once a Pod has a node,
  `PodInitializing` no longer borrows the message of an earlier `FailedScheduling` event.
- **A dead-lettered run counts as finished on the Run page.** The page stopped polling it, and no
  longer shows it as live or offers Cancel run.
- **A manual Retry is no longer labelled an automatic retry.** The try says who retried it.
- **A try with no log output shows why it failed.** The Logs tab said "waiting for output…" for
  good, and the failure reason under it never appeared.
- **A step whose Pod waits for a new node keeps its logs.** While a Pod has no node (a cluster
  autoscaler such as Karpenter is adding one), Kubernetes answers a log request for it with an
  empty response instead of an error. The server took that as the step's complete log and never
  read the step again, so every line the step printed once the node joined was lost, with nothing
  logged. Since 0.4.1 lets such a Pod wait for a node instead of failing, this hit most steps on
  autoscaled clusters. The server now waits until the Pod has a node, and a log read that ends
  with no output is tried again. The server log has an INFO line when a step's output starts
  arriving and when its log read ends, with the byte count.
- **Scarab's own helper containers set resource requests and a memory limit** (git-bug e8b5967).
  The results sidecar and the workspace fetch and drain helpers had none, so a cluster that
  enforces a require-resource-limits policy (Kyverno, for one) refused or held the Pod. The
  results sidecar now requests 10m CPU and 16Mi memory with a 64Mi limit. With
  `workspace.helperCpuMillis` and `workspace.helperMemoryMib` unset, the workspace helpers request
  50m CPU and 64Mi memory with a 4096Mi memory limit and no CPU limit; a value you set still
  applies as both request and limit. A workspace step Pod's request grows by up to 60m CPU and
  80Mi memory, from the two sidecars; the fetch init container does not raise it.

  The other containers are not covered by this fix. The step container and the shell of a debug
  Pod pass such a policy only when the step's `resources` or the placement config's
  `default_resources` set both `cpu_millis` and `memory_mib` (each set axis becomes both the
  request and the limit). Service containers carry no resources, since a service has no
  `resources` setting yet, so such a policy still refuses a step with services.

  The 4096Mi default limit on the workspace helpers has two effects in a namespace that limits
  memory. A LimitRange with a maximum container memory below 4Gi, or a maximum limit-to-request
  ratio below 64, refuses the Pod. A ResourceQuota on `limits.memory` counts the 4096Mi against
  the quota. Set `workspace.helperMemoryMib` to a lower value to fit either.

## [0.4.3] - 2026-11-17

### Enhancement

- **`/livez` fails for any replica whose scheduler loop is stuck, not only the lease holder.** A
  replica waiting to take over the scheduler lease that is itself stuck could not take over, and
  nothing restarted it. A database that stops answering now restarts every replica, not only the
  lease holder. See
  [Health checks](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#health-checks).
- **The scheduler loop's limits are settings.** `SCARAB_DRIVER_STALL_CUTOFF_SECS` (chart
  `scarab.driverStallCutoffSecs`, default 60, from 30 to 3600) stops a pass with no progress, and
  `SCARAB_DRIVER_STALLED_AFTER_SECS` (chart `scarab.driverStalledAfterSecs`, default 90, at least
  the cutoff plus 30) fails `/livez`. Raise them when one call on your install takes longer than a
  minute.
- **The chart warns when the liveness probe checks `/healthz`.** A values file that sets the whole
  `livenessProbe.httpGet` with the path `/healthz` does not get the stuck-loop check; `helm install`
  and `helm upgrade` now say so.

### Bug Fixes

- **A Kubernetes or forge request that never answers now fails instead of hanging.** The
  Kubernetes client had no read timeout and the GitHub and Forgejo clients had no timeout, so one
  request whose response never arrived could hold the scheduler loop (git-bug afa9f07). Kubernetes
  requests now fail after 30 seconds without response bytes; log tails and `exec` sessions are not
  limited. Forge requests and sign-in requests to the login provider fail after 30 seconds in all.

## [0.4.2] - 2026-11-17

### Bug Fixes

- **A stuck scheduler loop no longer leaves Runs pending with nothing logged.** The loop that
  starts Runs renews the scheduler lease as it works, and nothing bounded a pass: one call that
  never returned stopped it, the lease stopped renewing, and on a single replica Runs stayed
  pending until the Pod was restarted. A pass that makes no progress for 60 seconds is now stopped
  with a warning that names the part it was in; a slow pass that keeps making progress is not. A
  new liveness endpoint, `/livez`, answers 503 when this replica holds the scheduler lease and has
  made no progress for 90 seconds, and the chart's liveness probe now uses it, so Kubernetes
  restarts the Pod. If the loop stops (a panic), the server shuts down as on SIGTERM and exits
  with status 1. A `values.yaml` that sets the whole `livenessProbe.httpGet` keeps its own path;
  point it at `/livez` to get the check
  ([Health checks](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#health-checks)).

## [0.4.1] - 2026-11-13

### Breaking changes

- **A library has one name, and Pipelines write `lib:<name>`.** The name is parts of letters,
  digits, `.`, `_` and `-`, joined by `::` or `/` (`acme::scarab-libs::deploy-helm`,
  `platform/helm`, `deploy`), at most 255 bytes and case-sensitive. A name with a space, a quote,
  a lone `:`, `$`, `{` or other punctuation is refused by the compiler and by the API. A fetch
  with no `name` installs under `<owner>::<repo>::<file stem>`, so Scarab's own libraries now
  default to `lib:thulasi-ram::scarab-ci::clone` and `lib:thulasi-ram::scarab-ci::build`.
  Migration `0096` joins every stored publisher and name into `<publisher>/<name>`: an
  installation made before it keeps its id, its version and its yanks, and Pipelines that invoke
  `lib:thulasi-ram/clone` keep compiling. Docs, the compiler's hints and this repository's own
  Pipelines now name `lib:thulasi-ram::scarab-ci::clone`: an org that installed the clone or build
  library before keeps it as `thulasi-ram/clone` or `thulasi-ram/build`, so either keep invoking
  that name or install it again under the new one. A server from before `0096` cannot run against the
  migrated database, so stop every old replica before the new one starts (the chart's default
  `Recreate` strategy does this). The API changes with it:
  - `POST /v1/orgs/{org}/libraries/fetch` no longer takes `publisher`; `name`, when given, is
    the whole name.
  - `PUT /v1/orgs/{org}/libraries/{publisher}/{name}` is replaced by
    `POST /v1/orgs/{org}/library-installations` with `{ "name", "content_hash", "replaces" }`.
  - `DELETE /v1/orgs/{org}/libraries/{publisher}/{name}` is replaced by
    `DELETE /v1/orgs/{org}/library-installations/{id}`, the id `GET` on that path takes.
  - Fetched versions, installations and yanks drop `publisher`; `name` is the whole name.

  See [Install a library](https://thulasi-ram.github.io/scarab-ci/usage/libraries/#install-a-library).

### Features

- **Install a library at a branch, tag or commit.** **Install library** asks for the file and a
  ref in two fields, and the fetch API takes `ref` beside a `source` with no `@<commit>`. Scarab
  reads the file at the commit the ref points to when you fetch, and the review page and the
  installation name that commit, so a branch that moves later changes nothing until you upgrade
  ([Install a library](https://thulasi-ram.github.io/scarab-ci/usage/libraries/#install-a-library)).

### Bug Fixes

- **A connection that cannot reach a library's repository no longer blocks its install.**
  Choosing an org connection that cannot read the repository (a GitHub App not installed on it
  answers 404) refused the install, even for a public file that installs with no connection.
  Scarab now reads the file, or looks up the ref, without credentials when the connection fails;
  when that fails too, the error gives both reasons and says to give the connection access.
  Plugin manifests are read the same way.

- **A step waiting for an autoscaled node no longer fails at once.** On a cluster whose node
  pools scale to zero (Karpenter, Cluster Autoscaler), the scheduler calls every Pod that needs a
  new node Unschedulable until the node joins; Scarab failed such a step within a second, and
  its retries were spent before the autoscaler launched a node. A step Pod now waits up to
  `SCARAB_UNSCHEDULABLE_GRACE_SECS` (chart value `scarab.unschedulableGraceSecs`, default 300)
  for a node, then fails with the scheduler's message as before; each automatic retry waits again.
  The most it accepts is 1800, the engine's own limit for an attempt that has not started. `0`
  keeps the old behaviour.

## [0.4.0] - 2026-11-12

### Breaking changes

- **The `build` step kind is removed; build images with `lib:thulasi-ram/build`.** A Pipeline with
  a `build:` step fails to compile with one error for that step, which holds the replacement
  written from the step's own fields, ready to paste:

  ```yaml
  # before (0.3.2)
  - id: image
    needs: [checkout]
    build: { image: "ghcr.io/acme/app:${{ event.sha }}", context: ., dockerfile: Dockerfile, push: true }

  # after
  - id: image
    needs: [checkout]
    invoke: lib:thulasi-ram/build
    with: { image: "ghcr.io/acme/app:${{ event.sha }}", context: ., dockerfile: Dockerfile, push: true }
  ```

  `needs`, `when`, `timeout`, `resources` and `placement_profiles` carry over as written;
  `env`, `retry` and `artifacts` on the old step are not accepted on an invoke step and are left
  out. `${{ outputs.image.image }}` reads the same result. A step of a Run created before the
  upgrade that was stored as a `build` step fails when it would launch (and again on each retry
  or rerun) with the same replacement, and the Run has to be started again. A Pipeline that fails
  its check, such as one with an old `build:` step, creates no Run and posts no commit status yet:
  look for the error in the repository's Runs list in Scarab. Nothing is installed in an org by
  default, so after upgrading the server, an org admin:
  1. installs `github.com/thulasi-ram/scarab-ci//libs/build.yaml` at a release commit as
     `thulasi-ram/build`;
  2. trusts that source for the build sandbox (the new `build_sandbox` grant of
     `POST /v1/orgs/{org}/library-trust`, or **Build sandbox › Trust source** on the library's
     page);
  3. if the builds push, trusts it with the registry credential too (`registry_credential`), so
     its push step receives the `REGISTRY_AUTH` secret; to push to the forge's own registry with
     no `REGISTRY_AUTH` secret, also with forge credentials;
  4. if a placement profile grants push access, has the operator mark it
     `registry_auth_only: true` (see Features) and routes it to the push step with
     `placement_profiles: { push: [<profile>] }`.

  The push step runs as root (crane's image has no other user), so an org Policy that denies
  run-as-root refuses every Run that builds an image.

  Between the upgrade and step 2, every Run that builds an image is refused. Upgrade every
  server replica first: a server from before this release ignores a request's `grant` and
  records trust with forge credentials, so never send `grant` to one.

  The library has two steps. `image/image` runs rootless BuildKit in the build sandbox and holds
  no registry credential: BuildKit runs without its process sandbox, so a Dockerfile `RUN` could
  read anything that step holds. An image to push is written as an OCI image layout into the
  workspace, and `image/push` pushes it with crane (pinned by digest) after refusing a layout
  that holds a symlink or leads outside the workspace. Pushing a large image therefore costs a
  transfer through the Data Depot. The push step removes the layout from its own workspace, but a
  step that reads `outputs.<id>.image` needs the build step too and receives the layout through
  its workspace; deploy by `outputs.<id>.push.digest`, or limit the step with `inputs:`. The
  build step cannot pull private base images. There is no
  registry layer cache (`cache: registry`, `cache_ref`), because writing one needs the push
  credential in the build step; the S3 cache stays, reached with the build Pod's own identity.
  `${{ outputs.image.push }}` gives the pushed reference and digest. `containerimage.digest` in
  `outputs.image.image` is the same digest unless the Dockerfile changed the layout after
  BuildKit wrote it, so deploy by `push.digest`. A fork pull request's build, or a Run locked out
  of its Environment's secrets, neither pushes nor exports its layer cache. The library adds build arguments, an S3 layer
  cache, images pinned by digest and templates in `image` (such as `${{ event.sha }}`)
  ([Building an image](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#building-an-image),
  [Install Scarab's build library](https://thulasi-ram.github.io/scarab-ci/usage/libraries/#install-scarabs-build-library),
  [ADR-0018](https://github.com/thulasi-ram/scarab-ci/blob/main/docs/adr/0018-image-building.md)).
- **`DELETE /v1/orgs/{org}/library-trust` with no `grant` removes every grant of the source.**
  Name `grant` to remove one. Trust with forge credentials stays where it was; migration 0095
  only adds a table (`library_source_grants`) for the new grants, so a server from before it
  keeps working against the migrated database.

### Security

- **A fork pull request's Run cannot use `k8s_overlay`.** The fork's author writes the Pipeline,
  because it is read at the pull request's head. A Run from a fork pull request, or a Run locked
  out of its Environment's secrets, is now refused at launch when a step sets `k8s_overlay`.
- **The build library keeps its paths inside the workspace.** `context` and `dockerfile` may not
  be absolute, hold `..`, a `,` or a control character, and `image` must be an image reference.
  Before running buildctl, the build step resolves the context and the Dockerfile and refuses
  (exit 2) one that leads outside `/workspace`, such as through a symlink committed to the
  repository.

### Features

- **Trigger on changed files.** A `when:` can read `event.changed_paths`, the files a push or
  pull request changed, so `when: event.changed_paths.exists(p, p.startsWith("docker/ci-tools/"))`
  starts a Run only when that directory changed. A push's list comes from its webhook payload, a
  pull request's from the forge's files API, asked only when a Pipeline reads the field. When the
  list is unknown (a new branch, a forced push, a cut commit list, 3,000 or more files, an API
  error or a request slower than 5 seconds), a `when:` that needs it counts as true and the Run's
  activity log says why. Forced-push detection is GitHub only: Forgejo's push payload does not
  say whether a push was forced. See
  [Changed files](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#changed-files-eventchanged_paths).

- **An invoke step can route placement profiles per library step.** `placement_profiles` on an
  invoke step may be a map from a step id of the library to that step's list, such as
  `{ image: [arm64-builders], push: [ecr-push] }`. The list form applies to every inlined step as
  before. A key that is not a step of the library, or names a step with `forge_token` or with its
  own profiles, is a compile error, and a `forge_token` step still gets no profile from its
  invoke. Compiled steps, and Policies, see one list per step
  ([Reuse: `invoke`](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#reuse-invoke)).
- **A placement profile that grants push access can be kept to the step that pushes.** An
  operator marks it `registry_auth_only: true` in the placement config. Scarab applies it only to
  a step with `registry_auth` that the launch found eligible for a registry credential (a step
  from a library the org trusts with the registry credential, in a Run that is not a fork pull
  request or locked out), whether or not a credential resolves. Named on any other step, the build library's build step included, it fails that step's
  launch; on a fork's push step it is left out. A marked profile cannot be `default`; the server
  refuses that config at boot
  ([Placement & resources](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#placement--resources)).

### Enhancement

- **A waiting GitHub connection names its account.** Under **Waiting for an organization** each
  installation shows its account login, account id and installation id, so two waiting
  connections with nothing enabled no longer look the same, and **Create a new organization from
  it** starts with the login filled in. The server stores the login from each `installation`
  delivery (migration `0094`, filled on the next delivery) and `ConnectionDto` gains
  `account_login`, `account_id` and `installation_id`.

### Bug Fixes

- **Placement layers merge like Kubernetes instead of replacing lists.** The baseline, placement
  profiles and `k8s_overlay` were merged by replacing each list, so a profile's `tolerations`
  dropped the baseline's, and a `k8s_overlay` that named the step container replaced every
  container in the Pod. Containers, initContainers and volumes now merge by name, `env` by name,
  `volumeMounts` by mount path, and tolerations are combined. A layer that names Scarab's own
  containers (other than `step`) or volumes, mounts over the step's paths, changes the step's
  built env or uses a `$` patch directive is refused at launch, with the layer it came from
  ([Placement & resources](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#placement--resources)).

- **The Dashboard lines up with every other page.** Its heading is now `/ › Dashboard`, on the same
  line as the other pages' breadcrumbs, and its first block ("Waiting on you" or the "All clear"
  card, which sat 8px under the heading) starts at the height of a repository's tabs. So does the
  organization page's Overview, which sat 14px lower.

### Documentation

- **Push to Amazon ECR from EKS.** A new page sets up an IAM role on its own ServiceAccount (IRSA),
  used only by the build library's push step through a `registry_auth_only` placement profile.
  The flow has not been run on EKS yet
  ([Pushing images to Amazon ECR](https://thulasi-ram.github.io/scarab-ci/usage/pushing-to-ecr/)).

- **Links in the design pages work.** CONTEXT and the ADRs link to each other by repo path, which
  the docs site served as-is, so every such link was a 404 (for example
  `/tech/context/docs/adr/0001-ci-as-durable-execution.md`). The docs build now points each one at
  the page it names, or at the file on GitHub when the site has no page for it, and fails on a
  link to a file that does not exist. Three ADR links that named wrong files are corrected.

## [0.3.2] - 2026-11-11

### Features

- **About Scarab.** The user menu's new entry opens `/about`: the server's version, the commit it
  was built from, when it started, its role and executor, whether sign-in, the GitHub App and
  plugins are on, and links to the release notes, docs, API description and source. It reads the
  new `GET /v1/about`; image.yml records the commit in the server image
  ([About Scarab](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#about-scarab)).

### Enhancement

- **Add forge connection replaces Add Forgejo connection.** The button on an org's Connections
  opens a dialog that asks which forge. For GitHub it lists the steps to install the App on the
  org's account and links to the App's install page, which the server reads from GitHub through
  the new `GET /v1/forges/github/app`; a server without a GitHub App says so. For Forgejo or
  Codeberg it shows the instance URL and token form as before. The New organization page asks
  the same question; after a GitHub install, **Check for the organization** opens the org the
  installation created.
- **Org secrets look like a repository's Secrets tab.** The org's Settings › Secrets shows its
  count in the header, New secret above the list, and one full-width list with a row per name and
  its **edit** and **delete** (they were **Replace** and **Delete**, on rows capped at 520px).
- **Pills are sized from their text, and every breadcrumb starts at home.** Status, state and
  role pills, the org page's repository states and the dashboard's inbox verbs all use the Mono
  text style on a 20px pill, so none is taller than the line beside it (they were up to 28px, some
  in the larger semibold Label style). The repository, run, Run pipeline, organization and
  settings page headings start with `/`, a link to the dashboard: `/ › acme/orders-api › #22`.
- **One pill for every tag.** Status, state, role and kind tags all come from one `Pill`
  component: the Mono text style on a 20px pill, in one of a few tones and looks. The tags that
  were still sized on their own, such as the artifact list's **of record** and provenance, the
  user menu's roles, Run pipeline's `API` and input types, result types and the invoke chain's
  kinds, now match the rest. An artifact's name, pills, size and type sit on one line.

## [0.3.1] - 2026-11-11

### Breaking changes

- **Every user signs in again, and the upgrade needs `Recreate`.** A person now has a random,
  fixed Scarab id (`p_` and 32 hex characters) beside the readable name they sign in under, which
  is now called their handle (`github:alice`, `okta:s.patel@acme.example`). Migration 0093
  gives every person an id, stores it in place of the handle in role bindings, API token owners,
  approver lists, passkeys and pending step-up requests, and deletes every session, step-up
  confirmation and WebAuthn challenge. History (the run event log, the security event log, policy
  decisions, every `updated_by`) is not rewritten; it is shown by handle. A server from before
  0093 cannot run against a database migrated past it: take a backup, upgrade with the
  `Recreate` strategy (the chart's default), and restoring the backup is the way back.
  A role binding written before migration 0052 that names nobody gets a placeholder that the
  first sign-in producing exactly that name through the legacy provider takes over. Handles
  that differ only in case are kept as separate people and logged at every boot; a new handle
  that differs from an existing one only in case gets a `~2` suffix.
  ([ADR-0080](https://github.com/thulasi-ram/scarab-ci/blob/main/docs/adr/0080-principals-have-an-internal-id.md))
- **Member URLs carry the id, not the handle.** The member page is
  `/orgs/<org>/settings/members/<id>/manage`, read through the new
  `GET /v1/orgs/{org}/members/{id}`; old member links stop working. Passkey reset is
  `POST /v1/orgs/{org}/members/{id}/passkeys/reset`.
- **People in API responses are `{id, handle, display_name}`.** `GET /v1/orgs/{org}/bindings`
  and the forge import return `id` and `handle` in place of `subject`; the principal search adds
  `handle`; API token records add `owner`; `GET /v1/me`, `GET /v1/me/security` and
  `POST /v1/auth/login` add `handle`, and their `subject` is now the id. Attribution fields
  (`updated_by`, `created_by`, `pinned_by`, approvals, the run event log's `by`) show the handle.
  Grants, revokes, approver lists, `scarab-server admin grant --subject` and
  `SCARAB_OAUTH_OWNERS` take a handle, as before, or an id.
- **The Actor of a manual or API Run is the dispatcher's handle**, so `when: event.actor == …`
  keeps comparing the name people type. Policy inputs keep their handle fields and gain
  `principal_id`, `trigger.principal_id`, `actor.principal_id`, `approval_ids` and
  `approver_ids` beside them.

- **`GET /v1/repos/{org}/{repo}/environments/{name}/deployments` is removed** and answers 404.
  It listed who approved which Run into an Environment, and the web UI no longer reads it.
  The server no longer keeps that record: each Run keeps its approvals in its own history.
  Migration 0088 drops the `deployments` table and the rows in it.
- **The environment migration report is removed.** `GET /v1/orgs/{org}/environment-migration-report`
  and `POST /v1/orgs/{org}/environment-migration-report/{env}/acknowledge` answer 404, and the
  org Environments page no longer shows "migrated environments to review". Migration 0088 drops
  the `environment_migration_report` table and `legacy_project_environments`, the per-repository
  environments migration 0057 turned into org Environments. The overlays, privilege grants and
  eligibility 0057 made from them stay. A server from before 0088 cannot run against a database
  migrated past it.
- **Server administration is removed from settings.** Account settings and Organization
  settings are separate pages. A global admin creates a new organization from "New
  organization…" in the org dropdown (`/orgs/_new`); `/settings/server/…` redirects there.
- **Installing the GitHub App no longer enables its repositories.** An `installation` or
  `installation_repositories` delivery registers the connection and binds nothing; an org
  admin enables each repository on the new org page. Repositories bound before the upgrade
  stay enabled. A push to a repository that is not enabled is answered `200` with
  `{"ignored": "repository not enabled"}` and starts nothing. `POST
  /v1/connections/{id}/resync` binds nothing either: its response lists the repositories that
  are not enabled in `available` and the projects it moved off a connection that does not
  serve their org in `moved`; the `bound` field is gone. A repository removed from the App's
  installation, or one of an uninstalled or suspended App, is no longer unbound: it keeps its
  project and is marked unreachable (`unreachable_since`), its events are ignored, a manual run
  answers 409, and the mark clears when GitHub covers it again or a re-sync lists it. Disable
  removes it. This needs migration 0089, which adds a column.
  ([Enabling repositories](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#enabling-repositories))
- **Organization settings › Connections no longer lists repositories.** Each connection shows how
  many it has enabled and links to the org page narrowed to it (Manage repositories); Add
  repository, the per-repository Disable and the per-repository Webhook button are gone from it.
  Repositories are enabled and disabled on the org page, and a Forgejo repository's webhook is
  registered again from its Settings tab (Register webhook). `GET /v1/connections` returns
  `enabled_repos`, a count, in place of the `projects` list. `GET /v1/repos` gives each project's
  `connection_id`, and `GET /v1/orgs/{org}/repos` takes `connection=<id>`.
  ([Enabling repositories](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#enabling-repositories))
- **Scarab's libraries and plugins are installed like anyone else's.** The server reads no
  release manifest, marks no library version first-party, and installs nothing into a new
  org: a new org has no libraries until an org admin installs them. To install the clone
  library, fetch `github.com/thulasi-ram/scarab-ci//libs/clone.yaml@<full commit of a release
  tag>` under Organization settings › Libraries, review it and install it as
  `lib:thulasi-ram/clone`. Until then a Pipeline that invokes it fails its check with
  "`lib:thulasi-ram/clone` is not installed in this org".
  ([Install Scarab's clone library](https://thulasi-ram.github.io/scarab-ci/usage/libraries/#install-scarabs-clone-library))
- **The clone library is no longer trusted with forge credentials by default.** On a Forgejo
  or GitHub token connection, a step receives the long-lived token only when an org admin
  trusted its library's source (`POST /v1/orgs/{org}/library-trust`, with a step-up). A Run
  that invokes the clone library from an untrusted source is refused with the reason. On a
  GitHub App connection nothing changes. Migration 0090 adds the trusted source for every org
  that had the clone library from 0.3.0's release manifest, so those orgs keep cloning.
  ([Trusting a library with forge credentials](https://thulasi-ram.github.io/scarab-ci/usage/libraries/#trusting-a-library-with-forge-credentials))
- **Plugins install from a manifest source and an image digest.** There is no compiled-in
  catalog: an org admin gives the manifest's source
  (`<host>/<owner>/<repo>//<path>@<commit>`, read like a library source), reviews what it
  asks for, and installs it with an image pinned `<repository>@sha256:<digest>` from any
  repository (`POST /v1/orgs/{org}/plugin-fetch`, then `POST /v1/orgs/{org}/plugins`). The
  install body takes `source` and `manifest_sha256` in place of `plugin`, and the server
  refuses it (409) when the source no longer reads as the reviewed manifest.
  `SCARAB_DEV_PLUGIN_ALLOW_TAG` admits a tag for every plugin alike.
  ([Install a plugin](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#install-a-plugin))
- **Removed:** the server variables `SCARAB_LIBS_MANIFEST` and `SCARAB_PLUGIN_ARGOCD_REPO`,
  the chart values `scarab.libsManifest` and `plugins.argocdRepo`, and the endpoints
  `POST /v1/orgs/{org}/library-defaults/retry` and `GET /v1/orgs/{org}/plugin-catalog`
  (404). Releases no longer carry a `libs-manifest.json` asset.
- **Migration 0091** adds `manifest_source` and `manifest_connection` to
  `plugin_installations` and a `plugin_installation_versions` table. Existing installations get
  no source and show "source not recorded". A server from before 0091 cannot run against a
  database migrated past it.
- **A plugin manifest may name its image repository** (`"image": "ghcr.io/acme/plugin"`), and an
  install or upgrade with an image of another repository is refused (400). Scarab's Argo CD
  manifest names `ghcr.io/thulasi-ram/scarab-plugin-argocd`, so installing it from a fork's
  repository needs a manifest that names the fork. A Scarab from before this release refuses a
  manifest with the field.
  ([Install a plugin](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#install-a-plugin))
- **Migration 0090** adds the trusted sources above (trusted by `scarab:migration-0090`),
  drops `library_versions.first_party` and the `library_org_defaults` table. Installed
  libraries, their versions and yanks stay. A server from before 0090 cannot run against a
  database migrated past it.

### Features

- **Upgrade a plugin in place.** An installation's page has Upgrade: give a new commit (the
  recorded source's file at it) or another source, and a new image digest. Scarab shows what the
  new manifest adds, removes and keeps, then applies it to the same installation, keeping its
  config, storage and connections. A new image digest is new code, so an upgrade to one asks for
  your passkey, as an install does; so does a manifest that asks for more. Only a narrower
  manifest on the installed image needs no passkey. The server decides which, and refuses an
  upgrade while plugins are off
  (`POST /v1/orgs/{org}/plugins/{name}/upgrade-fetch`, then `…/upgrade`). Each installation now
  records where its manifest was read.
  ([Upgrade a plugin](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#upgrade-a-plugin))
- **Any plugin can be installed.** An org admin fetches a plugin's manifest from a git source
  pinned to a commit, reviews its capabilities, connection slots, config keys and gates, and
  installs it by image digest with a passkey. Scarab's Argo CD plugin installs the same way;
  its image is now published as `ghcr.io/thulasi-ram/scarab-plugin-argocd` with the other
  images, for linux/amd64 and linux/arm64.
  ([Install a plugin](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#install-a-plugin))
- **An org page at `/orgs/<org>`.** It shows the org's enabled repositories, its runs and
  failed runs in the last 24 hours and its runs waiting on a gate, and lists every repository
  the org's connections reach, 25 to a page, each Enabled or Not enabled. Org admins enable a
  repository there, or disable it after typing its name; disabling removes its project, and
  nothing the forge sends enables it again. A repository's Settings tab has the same Disable
  for org admins, beside the unreachable line when the repository is marked so, and goes to the
  org page afterwards. The org name in a repository's header links to it.
  The list is `GET /v1/orgs/{org}/repos`.
  ([Enabling repositories](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#enabling-repositories))
- **A policy editor in the web UI.** Organization settings › Policies has New policy and Paste
  YAML. The editor checks the draft as you type and shows each finding at its field or at the
  rule's line and column, completes field names from the checkpoint's input schema, starts a
  new policy in audit mode, and "Try it" lists the recent decisions whose outcome the draft
  would change, each linking to its Run. Saving a change to an enforced policy asks for a
  passkey. Each policy has a History tab with a line diff between versions, and the list shows
  how many Runs or Steps each policy denied, or would have denied, in the last 7 days, with
  Enforce on audit-mode rows.
  ([Policies](https://thulasi-ram.github.io/scarab-ci/usage/policies/))
- **Policy decisions on the Run page.** A Run that a policy applied to shows each decision: the
  checkpoint, each policy's outcome and message, and the input the rules saw.
  ([Policies](https://thulasi-ram.github.io/scarab-ci/usage/policies/#on-the-run-page))
- **Library and plugin policy forms.** The libraries allowed and blocked lists are edited under
  Library policies on the Libraries section, the plugin list under Plugin policies on the Plugins
  section, and a project's own under the same two titles on its repository Settings tab.
  ([Policies](https://thulasi-ram.github.io/scarab-ci/usage/policies/#library-and-plugin-policies))
- **Policy API for editors.** `POST /v1/orgs/{org}/policies/check` checks a draft (JSON or YAML)
  without saving it; `GET /v1/policy-checkpoints` serves each checkpoint's input schema;
  `POST /v1/orgs/{org}/policy-test` evaluates `step.admit` and `gate.resolve` inputs too;
  `POST /v1/orgs/{org}/policy-test/replay` runs a draft over recent decisions; the decision
  log takes `checkpoint`, `policy_id` and `since`, and `…/policy-decisions/counts` counts each
  policy's denies since a time.
  ([Policies](https://thulasi-ram.github.io/scarab-ci/usage/policies/#api))

### Enhancement

- **Connections that serve no organization wait on New organization.** A global admin finds
  them under **Waiting for an organization** on `/orgs/_new`, with their forge, installation id,
  credential health and last delivery, and assigns each to an organization, creates a new
  organization from it, or removes it. An org's Connections lists only that org's connections.
  The org dropdown and the command palette count them: **New organization… (1 waiting)**.
- **Repository roles moved to the repository.** Organization settings › Members shows each
  person's org role only, grants and revokes org roles, and links the repositories a person also
  holds a role in. A repository's Settings tab has an **Access** panel: who holds a role on it,
  whether it was granted in Scarab or came from the forge's collaborators, the people its org
  roles reach, grant and revoke at the repository, and **Re-sync collaborators**, which shows
  who was added, changed and removed. The tab's placeholder rows are gone; it shows the
  repository's forge connection. `GET /v1/orgs/{org}/bindings`
  now says on each row whether the role was granted in Scarab (`origin: native`) or seeded by
  a forge import (`origin: import`).
- **A repository's Secrets tab is one key list.** Each key shows where it is set; expand it
  for one line per scope. An Environment filter shows each key's value for that Environment,
  and New secret takes a scope. It replaces the list and the grid.
- **Settings pages each have their own sidebar**, and Organization settings has an org
  dropdown at the top. The user menu links Account settings and Organization settings.
- **An org's security event log is in Organization settings › Security**, below the step-up
  settings, with its filters and paging. **Refusals, last 24h** filters it to recent refusals
  and replaces the recent-refusals table. The Event log section is gone;
  `/orgs/<org>/settings/events` redirects to Security and keeps its filters.
- **The web UI uses four text styles.** Title (Inter 600, 20px), Label (Inter 600, 13px), Body
  (Inter 400, 13px) and Mono (JetBrains Mono 400, 12px) replace the five sizes, four weights and
  display face the pages mixed. Headings and column heads are in sentence case instead of
  upper case, and body text is 13px instead of 15px. The wordmark keeps its own face.
- **Each library and plugin installation has its own page.** Organization settings › Libraries
  and › Plugins list one row per installation, with tags such as yanked, untrusted source,
  killed or probe failed, and **Install library** and **Install plugin** at the top right open
  the install dialog. Upgrading, trusting a source, yanking and removing a library, and killing,
  storage, connections, the broker journal and uninstalling a plugin are on the installation's
  page (`…/settings/libraries/<id>/manage`, `…/settings/plugins/<id>/manage`). Migration 0092
  gives each library installation an id, kept across upgrades; `GET
  /v1/orgs/{org}/library-installations/{id}` and `GET /v1/orgs/{org}/plugin-installations/{id}`
  read one installation by its id. A `…/libraries/<publisher>~<name>/manage` link goes on to the
  installation's id page.
  The library review page lays its facts and checks out on one grid, with Install in one row
  under the diff.
- **Headings read as headings, and Mono is heavier.** Panel headers, section headings and the
  settings sidebar's heading are in the primary ink instead of the muted one. The settings
  sidebar marks the page you are on with its background and colour only, without the green
  edge. Mono text is set at weight 500 instead of 400; the four text styles stay four.
- **A table inside a panel no longer draws a second header band.** Members, a repository's
  Access and Environments, Connections, API tokens, Libraries, Plugins, the security event
  tables and a plugin's broker journal show their column heads as a plain label row over one
  hairline, under the panel header, with their columns at the header's inset. Access's
  "Through their org role" row is a plain label row with a hairline above it.
- **Environments, Policies and Members follow the same list-and-page layout.** Each list has its
  add action at the right of its header (**New environment**, **Paste YAML** and **New policy**,
  **Grant role**) and a **Manage** link per row. Account settings › Security has **Add passkey**
  at the right of the passkeys panel's header; it opens a dialog that asks for the new
  passkey's name. An Environment's read-only page and edit screen
  are one page, `…/settings/environments/<name>/manage`, with the details as one form; the old
  addresses redirect there. A Policy's page gains a **Decisions** tab with the decisions it
  matched; the Policies section drops its org-wide recent decisions and its read-only typed
  settings, which are edited on their own pages. Each member has a page,
  `…/settings/members/<id>/manage`, to change or revoke their org role and see their
  repository roles.
- **One dropdown across the web UI.** Every form picker, the org dropdown in Organization
  settings and the section picker on a narrow screen open the same list as the run filters, in
  place of the browser's own. A list longer than eight entries has a search box; a shorter one
  is a plain list. It works from the keyboard (arrow keys, Home, End, type-ahead, Enter,
  Escape), shows an org you do not administer without letting you pick it, sets New
  organization… apart under a rule, and opens above a dialog. The docs version dropdown is a
  menu of links to each version.
- **Connections, Secrets, API tokens and Security in Organization settings are reorganised.**
  Connections lists one row per connection, with tags such as credential missing or no
  deliveries yet; each connection has its own page (`…/settings/connections/<id>`) with its
  credential, last delivery, app check, Manage repositories, Re-sync and Remove. Secrets has
  New secret at the top right and Replace and Delete (with the name typed) on each row. Both API
  token pages list tokens with the same row and tags (active, expires soon, revoked, never
  used), and New token moves to the header of Account settings › API tokens. On Security, an
  owner resets a member's passkeys from a Reset passkeys dialog instead of an inline list.
- **A repository's schedules have their own tab.** The Schedules tab lists each `on: cron:`
  schedule with its next and last run and how the last one came out, and links to its runs. The
  Runs tab drops the schedules panel and gains a **scheduled** filter, which also keeps a
  schedule's refused runs.
- **A library's page lists its yanked versions.** The table holds every yank of that library,
  earlier versions included, with Lift yank; the Libraries list keeps only yanks of libraries
  that are no longer installed. A yank in the API now carries the library's `publisher`, `name`
  and `source`.
- **Library policies show the sources trusted with the forge token.** The list is read-only and
  links each source to the libraries installed from it; trust is still given on a library's
  page.
- **An open environment shows the org's rules beside the rules in force.** A repository's
  Environments tab sets each rule's org value beside the value that applies, and marks the rules
  the repository changed. The row names the environment once; the name pipelines use is in the
  detail. The This repo cell is plain text, with a warning icon for not eligible and no rules.
- **One Link a forge account button** replaces a Link button per forge in Account settings; with
  more than one forge left to link, it asks which.
- **Tables and run rows are easier to read.** Column heads are lighter than the rows under them,
  and a row's first cell is in the primary ink. A run row shows its Headline as Label and its
  facts in the secondary ink. A secret's scope lines line up across every open key.

### Bug Fixes

- **Finished step Pods are deleted.** The k8s executor kept every step Pod after its step
  ended, and nothing removed them: the demo had 472, and 9 Pending Pods of a dead-lettered
  Run had failed scheduling for 72 days. The server now deletes the Pods of a Run that has
  been finished (succeeded, failed, cancelled or dead-lettered) for longer than
  `SCARAB_RETENTION_STEP_POD_MINUTES` (default 60), along with a shared service's Service
  and NetworkPolicy, up to 200 objects every five minutes. A Pod whose Run is not in the
  server's own database, a Pod of a Run that has not finished, and a running debug Pod are
  left alone. The chart's executor Role gains `list` on Services and NetworkPolicies
  (git-bug 986542a).
- **A step that fails before it starts no longer leaves a Pod that holds CPU.** When a step
  failed before its process ran (Unschedulable, a configuration error, missing inputs), its
  Pod was kept and its Secrets were deleted. A Pod that was Pending was later placed on a
  node, could not mount its Secrets, and held its CPU and memory request in Init. On the
  demo's two-core node, two such Pods made every later step Unschedulable, and every Run
  dead-lettered for nine hours. The engine now deletes the Pod when the step fails this way,
  as it already did when a step did not start within the provisioning deadline. A Pod whose
  step did run is kept, as before.
- After linking an account that merged another one in, the redirect no longer names the merged
  account in its URL; it says `merged=1`, and the page says another account was merged.
- The sign-in screen showed both logos in the light theme.
- A repository row on the dashboard no longer repeats its name when the forge repository is
  named like the project.
- A repository page no longer repeats the Environments tab's and the Secrets tab's actions
  in its header, and the Environments tab no longer lists approval history; each
  Environment links to its Runs.
- On a phone no page scrolls sideways. The top bar keeps Search, Docs, API and the user menu
  in the window (Search shows its icon only); a run's actions wrap onto more lines; the
  dashboard's waiting rows put what they are about on a line of their own; and the Libraries,
  Plugins, Connections and security event tables scroll inside their own box.

### Misc

- The per-Project environment rules that migration 0088 dropped are gone from the code:
  `Environment`, `ProtectionRules` and the conversion `migrate_legacy_environment`, and the
  tests that only checked that conversion. Tests set up Environment baselines, overlays and
  grants directly (#163, git-bug 7ecf4bc).
- A plugin gate test no longer fails when a random installation id has no letter in it (#163).

## [0.3.0] - 2026-11-09

Adds libraries and plugin gates through `invoke`, a policy engine for Run creation, and
checked forge credentials for Steps. Removes the `clone:` Step kind and the deployment
record. Read Breaking changes before you upgrade.

### Breaking changes

- **Upgrade with `Recreate`.** Old and new servers must not run at the same time. A 0.2.x
  server ignores the scope this release stores on library Steps, and would fill a library
  Step's `${{ inputs.* }}` from the Run's parameters. The chart's server Deployment now
  defaults to `strategy.type: Recreate` (#50). If you set `strategy` to `RollingUpdate`, set
  it back for this upgrade. The API is down while the server restarts.
- **The `clone:` Step kind is removed.** A Pipeline with a `clone:` Step fails its check, and
  the error names the replacement:

  ```yaml
  - id: checkout
    invoke: lib:thulasi-ram/clone
    with: { depth: "1" }      # or a number, or "full"; also submodules, lfs
  ```

  `lib:thulasi-ram/clone` is a first-party library. The server reads the list of first-party
  libraries from this release's `libs-manifest.json` asset and installs them in an org when a
  repository is first bound to it. **An org that existed before the upgrade gets nothing
  installed,** and every Pipeline in it that invokes the clone library fails its check with
  "`lib:thulasi-ram/clone` is not installed in this org" until an org admin installs it:
  **Settings › Libraries › Install library**, pick the clone library from the release
  manifest, review it, and confirm with a passkey. Do this in each existing org right after
  the upgrade. A push that fails this check shows as a refused row in the repository's Runs
  list. For a new org whose install could not read the manifest, Settings › Libraries offers
  **Retry**, a mirror, or pasted files; `SCARAB_LIBS_MANIFEST` (a file path, an https URL, or
  `off`) changes where the server reads the manifest.
- **A bare `invoke:` path is an error.** Write `invoke: file:<path>` for a library in the same
  repository. The file must be marked `kind: library`.
- **Values from outside the Pipeline go through `env:`.** Run parameters, `event` fields, Step
  outputs and library `with:` values that read them may appear in `command` only as a listed
  `choice`, `true`/`false`, a non-negative number or a hex commit SHA. This is checked when
  the Pipeline compiles, in the preview, and again at launch. Pass any other value through
  `env:` and read it as a variable in your script.
- **Private submodules no longer get the clone token.** The token is offered only for the
  repository being cloned, over https. A private submodule fails the clone with
  `SubmoduleUnavailable`. Make the submodule public or vendor it.
- **The deployment record is removed** (ADR-0074). Migration `0067_drop_deployment_record.sql`
  drops the deployment tables, and the `/deployments` board, DeploymentGate and
  `report_deployments` are gone. **Deployment records stored by 0.2.x are deleted.** Mark a
  Deploy Run with `deploy: true` on the Pipeline or a Step; the Runs list filters by it and by
  Environment. Waiting until a change is live is a Step in the Pipeline (see the Argo CD page
  in the docs).
- **`$` reaches the container as written.** Kubernetes expanded `$(VAR)` in `command`, `args`
  and `env` values, and turned `$$` into `$`. Scarab now escapes every `$`, so
  `sh -c 'echo $$'` prints the shell's PID on Kubernetes, as it does under the local
  executor. A script that relied on `$(VAR)` expansion by Kubernetes must read the variable
  itself (`$VAR`).
- **Step Pods no longer mount the namespace's ServiceAccount token.** Step, service and debug
  Pods set `automountServiceAccountToken: false`. A Step that calls the Kubernetes API gets a
  ServiceAccount through a placement profile.
- **New limits.** A CEL expression is at most 4096 bytes with brackets nested at most 64 deep.
  A Pipeline source file is at most 1 MiB, its compiled form at most 16 MiB, with at most
  1,024 Steps and gates. `event.sha` must be lower-case hex.
- **`SCARAB_WORKSPACE_CONTROL_URL` is no longer read.** The control plane reaches the Data
  Depot on `SCARAB_WORKSPACE_URL`, which it already did when the variable was unset.
- **At `workspace.replicaCount` above 1,** the chart renders one Service per Depot replica
  (`<fullname>-workspace-<ordinal>`), and Caches saved before the upgrade miss once: each
  Cache now has a home replica. Change the replica count with `workspace.replicaCount` and an
  upgrade, not `kubectl scale`: the server reads the count from `SCARAB_WORKSPACE_REPLICAS`,
  which the chart copies from that value.
- **Upgrade the Data Depot before the server, or accept a short window.** During a rolling
  upgrade an older Depot refuses a newer server's workspace token when the token carries cache
  roots, so a Step with a Cache restore can fail with a Transient error until both are
  upgraded.
- **Caches start cold.** Cache keys now include the Run's cache scope (see Security), so no
  Cache saved before the upgrade is restored after it. Each Cache fills again on its first
  build. Migration `0081_run_cache_scope.sql` adds the scope to `runs`.
- **A forge connection serves one org** (git-bug 19b0a45). Every repository bound through a
  connection must be owned by its org.
  - `POST /v1/connections` needs an `org` field. Only a global admin creates an org's first
    connection; after that, the org's admins can add more. The server checks the org name when
    a connection is created or assigned, and at boot for the `connections:` config: not empty,
    at most 100 characters, no `/`, spaces or control characters, not `.` or `..`, not starting
    with `_`, and not `settings`, `orgs`, `account` or `security`, which are the first part of
    web UI addresses (400, or a refused boot).
  - `GET /v1/connections` lists only the connections of orgs you administer (a global admin
    sees every one) and takes `?org=<org>` to list one org's.
  - Nothing assigns an org to a connection as a side effect. Opening Add repository, a re-sync
    or a bind leaves an unassigned connection unassigned, and a re-sync through it binds
    nothing: every repository the forge reports is listed in `skipped`. The UI does not offer
    Re-sync on it.
  - New: `PUT /v1/connections/{id}/org` with `{ "org": "<name>" }` assigns an unassigned
    connection, for global admins only (403 for anyone else, API tokens included). It answers
    409 with the reason when a repository bound through the connection is owned by another
    account, when the org is served by another forge or host, when the org exists with no
    connection, or when the connection is managed by configuration. It asks for step-up
    confirmation (`connection.assign_org`) and is recorded in the org's event log. In the UI it
    is **Assign to org** on the Unassigned connections panel.
  - A repository moves only off a connection that does not serve its owner: an unassigned one,
    or one of another org that holds it. Binding it through a second connection of the same org
    is refused: 409 on Add repository, listed in `skipped` on re-sync. Unbind it from the
    connection that holds it first. Add repository can now move a repository off such a
    connection, as re-sync already could.
  - Removing a connection that holds a repository of another org is refused (409, naming the
    repositories), with or without `unbind_repos=true`. That org takes them back by re-syncing
    or adding them on its own connection; then the removal goes through.
  - A connection declared in the `connections:` config needs `org:`, unless all its `repos:`
    have one owner. A repo of another owner, repos of several owners without `org:`, no repos
    and no `org:`, or a repo already bound through another connection that serves an org fail
    the boot. So does an `org:` that differs from the org the connection already serves, a
    change of case included: config does not move a connection to another org. To move one,
    remove it from the config, unbind its repositories, and add it again.
  - In GitHub App mode (`SCARAB_GITHUB_APP_ID` set), a `kind: github` connection in the
    `connections:` config needs `installation_id:`, unless its id is `github-install-<id>`;
    the boot is refused without it. The connection mints tokens from that installation and
    lists only its repositories.
  - A private library is read only through a connection of the installing org, and only for
    repositories that org owns.

  **Upgrade note.** Migration `0076_org_connections.sql` gives each existing Forgejo or token
  connection the org of its repositories when they all have one owner. A connection whose
  repositories have several owners, or none, stays unassigned: only a global admin sees it or
  acts on it, and its repositories keep working as before. **Every GitHub App installation
  connection (`github-install-<id>`) comes up unassigned**, whatever its repositories: the
  database does not hold the installation's account, and an earlier re-sync could bind another
  installation's repositories to it. It keeps looking up each repository's installation, so its
  repositories keep getting tokens and their Runs keep working. It gets an org in one of two
  ways: a global admin assigns it, or its next `installation` delivery does, when every
  repository bound through it is the account's and the org of that name is new or is already
  served by a GitHub connection with the same account id. After the upgrade no connection has
  an account id yet, so for an existing org the global admin assigns it. The migration also
  records every org that has members, API tokens, secrets, Environments, Policies, Plugins or
  libraries, not only those with a repository. After the upgrade, as a global admin, open
  Settings › Connections:
  1. Assign each unassigned connection to the org that owns its repositories with **Assign to
     org**.
  2. For a connection whose repositories belong to several accounts, re-sync each account's
     own connection (for GitHub, its installation connection; for Forgejo, add one for that
     org first). Its repositories move there with their Projects. Then
     assign the old connection or remove it. Do not remove a connection that still has bound
     repositories: that removes their Projects.

  During a rolling upgrade, `/v1/me` `admin_orgs` and the connection routes also count orgs
  that only a repository binding names, so admins of an org bound by an older server are not
  refused. A server built before this release does not start against a database where 0076 has
  run (sqlx refuses an unknown migration). To roll back, restore the database from before the
  upgrade, or delete row 76 from `_sqlx_migrations`; the added columns and table do not affect
  the older server.

- **Each pipeline posts its own commit status.** The status context was `scarab` for every
  Run, so two pipelines on one commit overwrote each other and the commit showed whichever
  finished last. It is now `scarab/<pipeline>` (the pipeline's `name:`, or its file name
  without `.scarab/` and the extension). If a branch protection rule requires the `scarab`
  check, require `scarab/<pipeline>` for each pipeline instead before you upgrade, or the rule
  waits for a status that is no longer posted.

- **Deploys into an Environment with approvers now pause for approval when the pipeline has no
  gate** (git-bug cd43bf3). Before, a Run that named such an Environment and had no `gate:
  manual` gave its Steps the Environment's secrets and grants without asking anyone. Now the
  Environment adds one `manual` gate, `environment-approval`, in front of the earliest Steps that
  use its authority (declared `secrets:`, a governed grant or `k8s_overlay`, `forge_token: write`,
  or `deploy: true`). Runs that deployed unasked start waiting for an approver on the day you
  upgrade. An org admin can set an Environment to refuse such a Run instead (missing-gate mode
  `refuse`), which names the gate to add. A `forge_token: write` Step is no longer refused at Run
  creation for having no `manual` gate upstream; it gets the added gate like any other. See
  [Environments](https://thulasi-ram.github.io/scarab-ci/usage/environments/#the-approval-gate).
- **`manual` gates that guard no authority Step stop needing the approvers.** Only a gate with a
  Step after it that uses the Environment's authority needs the Environment's approvers and a
  step-up; any other `manual` gate in the Run releases on the first approval by anyone with write.
- **The Environment's wait timer is enforced** (git-bug 2b94989): the approval gate releases when
  its approvals are in and the timer has run out, counted from when its `needs` finished. An
  approval given early counts. The API refuses a non-zero wait timer on an Environment with no
  approvers; one stored before does nothing. The deployment history records each approval gate
  once, when its approvals are in, so a gate the timer releases is listed too.
- **A stale approval is refused at launch** (git-bug 220917f). Every launch of a Step that uses
  the authority of an Environment with approvers, reruns and retries included, fails `Config`
  when no released approval gate is upstream of it, the Run's ref is no longer allowed, the
  approvers changed since the gate's approvals, or the gate released more than the Environment's
  maximum approval age ago (24 hours by default). One released approval gate upstream that passes
  these checks is enough. An external gate no longer hands over the
  Environment's authority by its token alone. A Run created before its Environment had approvers
  has no approval gate, so its authority Steps are refused once the Environment has approvers.
  In such an Environment, a Step gets the Environment's OIDC subject only when an approval gate
  upstream passes the same checks, whether or not it uses the authority otherwise; any other Step
  gets `env=none`.
- **Adding an approver needs a step-up when the approval gate needs a count** (`required_approvals`):
  the new approver counts toward it. Where every approver must approve, adding one still needs
  none.

- **Step secrets are files, not environment variables.** A secret listed in `secrets:` is now
  the file `/scarab/secrets/KEY` in the step's container (`$SCARAB_SECRETS` names the
  directory), and `$KEY` is empty. To keep reading `$KEY`, list the secret as
  `{ name: KEY, env: true }`; bare names and entries mix in one list. `scarab validate` warns
  about a command that reads `$KEY` for a secret without `env: true`. A secret name must now be
  a file name (letters, digits, `-`, `_`, `.`, not starting with `.`), and `forge-token` and
  `forge-username` are refused (git-bug bcf2c11). Upgrade every server replica before a pipeline
  uses `env: true`: a replica from an earlier version cannot read that entry in a stored Run.

- **With `plugins.enabled: true`, the chart limits the plugin namespace and the broker port**
  (#133, #135). Every plugin Pod restarts once on the upgrade, for its new 5 s termination
  grace. Migration `0087_plugin_installation_state_version.sql` adds a column to
  `plugin_installations`.
  - The chart puts a ResourceQuota and a LimitRange in the plugin namespace
    (`plugins.quota`): 50 Pods, requests 3 CPU / 4Gi, limits 25 CPU / 13Gi. That leaves room
    for 47 plugins next to the isolation probe's 3 Pods. Raise `pods` and the other four
    together, or Pods are refused before the count is reached.
  - A NetworkPolicy on the server Pods (`plugins.brokerIngressPolicy`, default `true`) admits
    the broker port only from plugin workloads in the plugin namespace. The API port stays open
    to every source. Set it to `false` only if another policy already governs those Pods.
  - The plugin namespace carries the label `scarab.io/plugin-runtime-owner=<release
    namespace>.<release name>`, and the runtime holds every plugin in a namespace labelled for
    another release or not labelled. If you create the namespace yourself
    (`plugins.createNamespace: false`), add the label, and create the namespace before
    `helm install`, since the chart now puts the quota in it. When `<namespace>.<name>` is
    longer than 63 characters, the chart refuses to render: set `plugins.owner`.
  - The isolation probe now also checks the internet over IPv6. On a dual-stack cluster whose
    CNI enforces NetworkPolicy for IPv4 only, the probe fails and plugins are held.
  - A probe that cannot tell (its Pods did not run) leaves running plugins running and starts
    none. Once a plugin's last passed probe is 12 hours old, it is held as a failed probe
    holds it; a passed probe releases it. The installation's `probe_failed` status says so.
- **Eligibility patterns match project names ignoring case** (#141). GitHub and Forgejo treat
  repository names that way, so a stored `Web*` now also admits `web-api`. Check the explicit
  eligibility lists of your Environments for a pattern that now admits more Projects than you
  want. Patterns are trimmed before they are checked and stored. A blank pattern, a pattern made
  only of `*` (choose *all projects* instead), and two patterns that differ only in case or
  surrounding spaces are refused (400). Patterns stored before the upgrade are not trimmed.

### Security

- Secret values were written into the step Pod's spec as literal environment values, where
  anyone who can read Pods (and the Kubernetes audit log) could see them (git-bug bcf2c11).
  They now live in a per-Pod Kubernetes Secret, deleted when the attempt ends, and reach the step
  as files on a read-only in-memory volume; an `env: true` secret is a `secretKeyRef` to that
  Secret.

- A pull request could save a Cache that a Step in an Environment-governed Run then restored,
  so a deploy could ship bytes a pull request wrote (git-bug efcec77). Every Run now has a
  cache scope, fixed when the Run is created and kept by its reruns. In a Run governed by an
  Environment, a Step that an approved Environment approval gate admits uses `env:<name>`: it
  reads and writes only that scope, so its first build is cold. A Step before the gate uses the
  Run's ref, so a push to any branch whose Pipeline names the Environment cannot write what the
  next approved deploy restores (git-bug 31a2533). The test is the one that gives a Step the
  `env=<name>` OIDC subject. Any other Run uses its ref (`refs/heads/feat`, `refs/pull/7/head`): it writes only that
  scope, and when that scope has no entry it reads the default branch's. A pull request never
  uses an Environment's scope, even when its Pipeline names the Environment and the Environment
  admits it: it uses its own ref like any other Run. A pull request reads `main`'s Cache and
  never writes it. Pull requests, which saved nothing before, now save to their own scope. A Run
  with no ref (a comment trigger) has its Cache off. The server asks the forge for the default
  branch when it creates a Run that declares a `cache:`; when the forge does not answer, that
  Run reads only its own scope.
- An admin of one org could list, delete, re-sync and bind repos through another org's forge
  connections, and an API token scoped to one org could do the same (git-bug 19b0a45). Each
  connection now belongs to an org, and its routes need `Administer` on that org; another
  org's connection answers 404. A GitHub App connection that serves an org mints tokens only
  from its own installation and lists only that installation's repositories, so a re-sync no
  longer binds repos of other installations; an unassigned one keeps looking up each
  repository's installation. A bind no longer moves a repo bound in another org.
  A connection with no org gets one from an `installation` delivery only when every repository
  already bound through it is owned by the installation's account, and the org of that name
  either does not exist or is already served by a GitHub connection to the same host with the
  same account id (`installation.account.id`, which the delivery now records). A GitHub login
  can be renamed and registered again by another account; the id cannot, so the new holder of a
  login does not join the org. An org exists once anything is kept for it (members, an API
  token, a secret, an Environment, a Policy, a Plugin, a library), so an org with no connection
  is not joined by name either. Otherwise only a global admin assigns one, and the assignment is
  checked and written under a lock on the org, so a concurrent assign or bind cannot slip in
  between. An App connection that serves an org but is not pinned to an installation lists only
  that org's repositories, not every installation's. `connection.assign_org` cannot be raised
  as a step-up request by an API token.
  No read, re-sync or bind assigns one. Through a connection that has an org, tokens are
  minted, libraries read and repositories unbound only for repositories that org owns
  (unbinding another owner's repository answers 404). A library source naming a connection
  that does not exist and one naming another org's connection get the same answer (403). A
  repository moves between connections only off a connection that does not serve its owner,
  and a connection's removal never takes another org's repository with it.
- The clone image's askpass gave the token to an LFS server named in `.lfsconfig`, to other
  repositories on the same host through submodules, and over `http://` (#53).
- A value from outside the Pipeline holding `$(SECRET_NAME)` was filled with that secret by
  Kubernetes (#52). Plugin Deployments and probe Pods are escaped the same way.
- **Opening a debug shell needs a step-up.** A shell into a step Pod (`…/attach`, and a
  debug Pod, `…/debug-pod`) reads the Pod's environment and acts with its credentials, but it
  asked only for `Administer`. It now needs a step-up confirmation, as a secret write does: a
  browser session's 5-minute window satisfies it. An API token or a session presented as
  `Bearer` can no longer open one, since a WebSocket cannot be held for a confirmation. A
  browser's WebSocket cannot send `x-csrf-token`, so the web UI sends the session's CSRF token
  as the `scarab.csrf.<token>` subprotocol, and the server answers with `scarab.v1`. Before it
  opens the socket, the UI makes a plain `GET` of the same URL, which asks for the window when
  the session has none (git-bug aeba20a).
- An Environment secret could be written under a name with no Environment, outlive its
  Environment, and be picked up by a later Environment of the same name; one written into a
  Duplicate's target while the Duplicate ran was overwritten or deleted by it (git-bug
  52964b4). `POST /v1/secrets` now answers 409 for an Environment that does not exist, and
  deleting an Environment answers 409 while any Project holds a secret in it. `GET
  /v1/orgs/{org}/secrets/orphaned` lists, by name, the secrets already left under Environment
  names that no longer exist, so an admin can delete them.
- A secret value that is not UTF-8 (a keystore, a binary key) reached the Step changed: it was
  read as text and invalid bytes were replaced. Values are now bytes from the store to the
  file; the per-Pod Kubernetes Secret uses `data`. An `env: true` secret must be UTF-8 text,
  and a Step whose `env: true` secret is not fails with a configuration error that names it
  (git-bug c1f61c9).
- **Passkey counter checks.** Two uses of one passkey verified at the same time could flag it
  as a suspected clone when the later count landed first. A use whose count was ahead of the
  stored one when it was checked, and differs from the count stored since, is now recorded;
  the same count twice still flags. A synced passkey (backup-eligible), whose devices do not
  share a counter, is no longer flagged when its counter does not move; the use is recorded
  as `passkey.counter_regressed`. Once every passkey of a user is flagged, a fresh login no
  longer enrolls a new first passkey (a thief holding the forge account can make a fresh
  login): an Owner must reset the user's passkeys first, and a step-up refusal says so.
- **Merging in an account that has passkeys needs one of its passkeys.** Linking a sign-in that
  is the only way into another Principal folds that Principal into yours: its roles, approver
  entries and tokens become yours. Someone who controlled only that forge login could take
  them over, confirming with their own passkey (git-bug bbb5204, ADR-0079). When the folded
  Principal holds any passkey, the link's callback now changes nothing and sends you to
  confirm the merge with one of that Principal's passkeys (`GET` and `POST
  /v1/me/identities/merges/{id}`, migration 0084); Settings → Profile asks for it. A Principal
  with no passkey merges as before. A merge deletes the folded Principal's passkeys instead
  of moving them, and records each as a `passkey.removed_on_merge` security event naming
  both Principals.
- **Unpinning a Run's snapshots needs a step-up.** `DELETE /v1/runs/{id}/snapshots-pin`
  shortens how long the Run's snapshots are kept, so it now needs a step-up confirmation
  (window). Pinning does not.
- **The CredentialBroker keeps a plugin's credential to its upstream** (#131, #136). A response
  body that holds the bound credential is cut before any part of it reaches the plugin, however
  the chunks split it. The broker connects only to an address that is not link-local, loopback
  or a cloud metadata address, checked once per connection, NAT64 and IPv4-compatible forms
  included; private ranges stay allowed. It no longer forwards the plugin's `Accept-Encoding`,
  and refuses a response encoded anyway (502 `encoded body`), because it cannot scan a
  compressed body. A cached credential is read from the secret store again once it is 60 s
  old, so a rotated secret is used within a minute and a deleted one is refused (409,
  journaled `credential missing`). An installation the plugin runtime holds is refused. Each
  installation may make 600 requests a minute (429 `rate`), and the broker takes 256 at once
  (503 `broker busy`). A `pc-*` secret that no binding names is deleted after 10 minutes.
- **A withdrawn privilege grant no longer applies to reruns** (#138). Run creation checked a
  Step's `privileged`, `add_capabilities` and raw `k8s_overlay` against the Project's privilege
  grant in the Environment, but a launch checked only that the Environment still admitted the
  Project, so a rerun of an old Run kept a grant an admin had narrowed since. Every launch now
  checks the Step against the grant as it stands then, and a refused Step fails `Config` with
  the reason. `run_as_root` is self-service and is not checked again. Adding an overlay for a
  Project also checks eligibility in the same transaction, so an eligibility change made at the
  same moment answers 409 instead of leaving an overlay for a Project that is no longer admitted.

### Features

- **Environment display name and Duplicate.** An Environment's name stays fixed: pipelines and
  the OIDC subject (`…/env/<name>/…`) use it. It now has an optional display name, which lists,
  headings and pickers show with the name beside it; changing it needs no step-up. **Duplicate**
  (`POST /v1/orgs/{org}/environments/{env}/duplicate`, under step-up) creates a new
  Environment with the old one's baseline, eligibility, every project's overlay and privilege
  grant, and its secrets with their values, and lists what it did not copy: the projects whose
  Runs used it, the policies that name it, and the OIDC subject cloud trust policies match. The
  old Environment is not changed. A second Duplicate to a name already being duplicated to is
  refused (409) before it writes anything, and so is creating that name with
  `PUT /v1/orgs/{org}/environments/{env}` while the Duplicate runs. A display name may not hold invisible bidi or
  zero-width characters. Migration 0080 adds the display name column (git-bug d002a0c).
  [Environments](https://thulasi-ram.github.io/scarab-ci/usage/environments/#duplicate-an-environment)
- **Approval gate settings on the Environment page.** The edit page has an **Approval gate**
  section: what to do when a pipeline has no approval gate (**Add an approval gate** or **Refuse
  the run**), the added gate's expiry, how many approvers must approve, and the maximum approval
  age. The wait timer is disabled while the Environment has no approvers, and an Environment
  with a timer and no approvers shows a warning (git-bug cd43bf3, 2b94989).
  [Environments](https://thulasi-ram.github.io/scarab-ci/usage/environments/#the-rules-it-holds)
- **The Run page marks Environment approval gates.** Their gate card, DAG node and step pane say
  **Environment approval gate** and name the Environment by its display name with its name in
  brackets; the gate the Environment added says **added by** it. After the approvals are in, a
  gate with a wait timer shows when it releases, and approving it says the approval was recorded
  and when the gate releases. `GET /v1/runs/{id}` gains `environment` (`name`, `display_name`)
  (git-bug cd43bf3, 2b94989).
  [Environments](https://thulasi-ram.github.io/scarab-ci/usage/environments/#the-approval-gate)
- **Environment page wording.** "Who may deploy" is now "Projects that may use <Environment>":
  the list admits every Run that names the Environment, not only deploys. The "Projects" panel
  is now "Project overlays and grants" (git-bug c2f97b4).
  [Environments](https://thulasi-ram.github.io/scarab-ci/usage/environments/#view-and-edit-an-environment)
- **Settings › Policies.** One read-only page per org lists its CEL Policies, with what each
  applies to and how often it matched, denied and (in audit mode) would have denied in the
  newest 200 decisions, the newest decisions, and the typed settings (each Environment's rules,
  the library and plugin lists, API token scopes) with links to where each is edited (git-bug
  c2f97b4). [Every rule in one place](https://thulasi-ram.github.io/scarab-ci/usage/environments/#every-rule-in-one-place)
- **Runs after another pipeline.** `on: upstream: { pipeline: ci }` starts a Run when a Run
  of `ci` in the same repository finishes (`status:` takes `succeeded`, the default, and
  `failed`). The follow-up builds the same commit and runs on the same ref, so an
  Environment's allowed refs apply to it. A newer follow-up on the same branch cancels an older
  one, as a push does. A fork pull request's Run starts none, and a pipeline already in the
  chain of follow-ups is a refused Run. This lets a build and its deploy be two pipelines, so
  newest-wins still cancels stale builds and a rejected deploy gate no longer fails the build.
  Other repositories cannot be followed. Before, `on: upstream` passed the Pipeline check and
  never fired (git-bug 149b4db).
  [Pipeline syntax](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#after-another-pipeline-on-upstream)
- **Scheduled Runs.** `on: cron: { schedule: "0 2 * * *" }` (one expression or a list, UTC,
  at most every 5 minutes) starts a Run from the head of the default branch. At each slot the
  server reads the default branch, its head and the Pipeline from the forge again, so a schedule
  removed or a default branch renamed takes effect even when its webhook was lost. A slot the
  forge could not be read for is listed with the refused runs. The repository page lists each
  schedule's next and last fire. Forge reads use conditional requests, and a rate-limited
  forge is left alone until it resets. Migration 0078 adds two tables.
  [Pipeline syntax](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#scheduled-runs-on-cron)
- **Libraries** (ADR-0076). `invoke: file:<path>` for a library in the repository,
  `invoke: lib:<publisher>/<name>` for one installed in the org. An org admin installs a
  library from a git source pinned to a commit: fetch, review the diff, then install by
  content hash (step-up required). Templates render once, at launch, from each invocation's
  own scope: `inputs` are its `with:` values. The Run DAG draws a box around each
  invocation's Steps, and the Step pane shows its origin.
  [Libraries](https://thulasi-ram.github.io/scarab-ci/usage/libraries/)
- **Yank.** An org admin can yank a library version. Run creation, every Step launch (Reruns
  and Retries included), gate approval and release, and the debug Pod refuse it, with the
  yank's reason. Lifting a yank needs step-up.
  [Yank a version](https://thulasi-ram.github.io/scarab-ci/usage/libraries/#yank-a-version)
- **`forge_token: read | write`** on a Step: a credential minted for each Attempt and mounted
  as files under `/scarab/secrets/`, never as an environment variable. On a connection with
  one long-lived token (a Forgejo or GitHub PAT), only Steps from the first-party clone
  library or a source the org trusts receive it; a repository's own Steps never do. Fork pull
  requests get `read`. `write` needs an Environment that restricts the refs it deploys from.
  [Forge credentials](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#forge-credentials-forge_token)
- **Plugin gates.** `invoke: plugin:<installation>/<gate>` compiles to a gate that the plugin
  releases with typed outputs, such as the Argo CD plugin's `wait-live`.
  `gate_expires_after` is required.
  [Plugin gates](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#plugin-gates)
- **Policy engine** (ADR-0075). Org and Project Policies checked when a Run is created, an
  audit mode, a decision log, a policy test API, and `scarab validate --server`.
  [ADR-0075](https://thulasi-ram.github.io/scarab-ci/tech/adr/0075-policy-engine/)
- **Refused Runs.** A trigger that does not become a Run (a compile error, a yanked library, a
  Policy, an Environment, an `event` value that fails its check, a refused `forge_token`) is
  recorded and listed on the Project's Runs page with the reason.
  [ADR-0075 §9](https://thulasi-ram.github.io/scarab-ci/tech/adr/0075-policy-engine/#9-decisions-are-recorded-and-use-the-current-policies)
- **Checked `event` values.** `${{ event.* }}` reads only allowlisted fields, each checked at
  Run creation; a Pipeline that reads a value that fails its check is not run. For example, a
  branch named with `;` refuses only the Pipelines that read `event.branch`.
  [Trigger values](https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#trigger-values-event)
- **More than one server replica.** `replicaCount` above 1 is supported, with converged or
  split roles. A replica renews its claim on a Step's launch every 10 s while it works on it,
  and a replica stops driving a launch within one renewal period after it loses its claim
  (git-bug 068cc0b); when a replica dies, a peer takes over its Steps within 30 s. The
  scheduler lease has a term that every takeover increments. A leader write that has no
  compare-and-set of its own checks the term inside its own transaction, bounded at 5 s, so a
  leader that lost its lease cannot commit one after a peer took over (git-bug aaf4e3e). Tested against Postgres, and on a local kind
  cluster the fault tier's `two-replicas`, `kill-server` and `stop-leader` scenarios passed
  (`just test chaos all 3`, 2026-11-01).
  [ADR-0077 amendment](https://thulasi-ram.github.io/scarab-ci/tech/adr/0077-end-to-end-fault-and-agent-driven-testing/#amendment-2026-11-01-grill)
- **Event log page** (git-bug fa23028). An org's security event log moves from Settings →
  Security to its own section, Settings → Event log, one page of 50 at a time. It filters by
  event kind, actor, target text (a Run id, a project or a secret name) and time range, and
  the filters are in the URL. The event log API takes `cursor`, `actor`, `target`, `from` and
  `to`; `before` still works.
  [ADR-0073 §7](https://thulasi-ram.github.io/scarab-ci/tech/adr/0073-step-up-confirmation/#7-orgsecurityeventlog)
- **Settings sidebar** (git-bug 734ffa1). Settings is one page with a sidebar in up to three
  groups, and each section has its own address: Your account under `/settings/<section>`
  (Profile, Security, Appearance), an org's settings under `/orgs/<org>/settings/<section>`, and
  Server administration under `/settings/server/<section>` for global admins, where Connect a
  forge creates a new org's first connection. You see only the groups you may use, and an admin
  of several orgs switches org in the sidebar. `/settings`, `/account`, `/account/security` and
  `/settings/libraries/review` redirect to the new addresses, keeping their query.
  [Settings](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#settings)
- **Mono palette.** Settings › Appearance picks the palette, Emerald or Mono (greys), in light
  and dark mode. The choice is kept per browser.
  [Appearance](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#appearance)
- **Environment pages** (git-bug c11abc5). An Environment opens read-only at
  `/orgs/<org>/settings/environments/<name>`, and its **Edit** button opens a separate edit
  screen for the description, baseline, eligibility, privilege grants and Delete. One Save sends
  only the parts that changed. Delete and withdrawing a grant ask you to type the name. An
  Environment cannot be renamed: its name is the key pipelines use.
  [View and edit an Environment](https://thulasi-ram.github.io/scarab-ci/usage/environments/#view-and-edit-an-environment)
- **Personal API tokens** (git-bug a4cb94f). You mint, list and revoke your own tokens under
  Settings › Your account › API tokens (`/v1/me/tokens`). Anyone with a role in an org or
  project, viewers included, may mint a token there up to that role; minting still needs a
  passkey confirmation, and a token still cannot mint tokens or revoke them through
  `/v1/me/tokens`. Organization settings › API tokens lists every token issued in the
  org with its owner, last use and call count, sorted by last use (the default), calls or
  creation, and an org admin can revoke any of them; it no longer mints.
  `POST /v1/orgs/{org}/tokens` still works and mints the same personal token. The call count is
  approximate: calls are written at most once a minute per token. An org policy for who may
  issue tokens, with which scopes and lifetimes, is not available yet.
  [API tokens](https://thulasi-ram.github.io/scarab-ci/usage/api-tokens/)
- **`scarab.uiUrl` (`SCARAB_UI_URL`)**, for when people open the web UI at another address
  than the one forges reach (`publicUrl`). The login callback, the passkey origin and the
  step-up confirmation link use it; webhook URLs and commit-status links stay on `publicUrl`.
  Empty means `publicUrl`. A sign-in started on `127.0.0.1` while the UI URL says `localhost`
  is sent to `localhost` first, so it keeps its cookie.
  [The UI URL](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#the-ui-url)
- **`scarab-server admin grant --org --subject --role [--if-absent] [--reason]`** gives a
  person a role in an org straight in the database, for an install's first members. It needs
  only the database URL, never migrates, and records `binding.operator_grant` in the org's
  event log with the host, OS user and reason, in the same transaction as the binding. It sets
  the role exactly: a higher role is lowered and a revoked one restored. With `--if-absent` it
  writes nothing when the person already has a binding in the org, a revoked one included. A
  person who has never signed in is refused (exit 3).
  [Grant the first roles](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#grant-the-first-roles)
- **Broker journal** (#139). The CredentialBroker records every request a plugin makes through
  it and keeps the rows 14 days. An org admin now reads them under Settings › Plugins, where
  each installation has a **broker journal** table (time, phase, method, path, rule, status,
  bytes, duration, reason) with a phase filter, a filter for refused or cut-short requests, and
  **Load older**. The API is `GET /v1/orgs/{org}/plugins/{name}/broker-journal` with `limit`,
  `before`, `phase` and `denied`. It returns the names of a request's query parameters, never
  their values.
  [Waiting with the Argo CD plugin](https://thulasi-ram.github.io/scarab-ci/usage/deploying-with-argo-cd/#waiting-with-the-argo-cd-plugin)
- **Delete an Environment with what it holds** (#141). While Projects hold overlays, privilege
  grants or secrets in an Environment, deleting it is refused, and the 409 now lists them as
  JSON, with a count and the names for each kind. `DELETE
  /v1/orgs/{org}/environments/{env}?cascade=true` deletes the Environment's secrets, then its
  overlays, grants, eligibility and the Environment in one transaction. If a step fails, the
  Environment stays and a retry finishes the delete. The delete dialog lists what blocks it
  and offers to delete it all behind the typed-name confirmation, and the step-up confirmation
  shows `cascade = true`.
  [View and edit an Environment](https://thulasi-ram.github.io/scarab-ci/usage/environments/#view-and-edit-an-environment)

### Enhancement

- `PUT /v1/orgs/{org}/environments/{env}/protection` takes the approval gate settings under
  `approval_gate` (`missing_gate_mode`, `added_gate_expiry_s`, `required_approvals`,
  `max_approval_age_s`), the shape its `GET` returns, so a client can send back what it read.
  The same fields at the top level are refused (git-bug 16c48e1).
- `POST /v1/runs/{id}/gates/{step}/approve` answers with a typed body (`released`,
  `approvals`, `releases_at`) described in the OpenAPI spec, which also lists its 403.
- The `run.create` and `step.admit` Policy inputs list a Step's `env: true` secrets as
  `step.env_secrets`. Decisions recorded earlier lack it, so read it as
  `has(step.env_secrets) && 'NAME' in step.env_secrets`.

- **The Environment's approval-gate rules run in the policy engine.** The gate the Environment
  adds (`run.create`), the release rules of an Environment approval gate (`gate.resolve`) and
  the check at each launch (`step.admit`) are built-in rules of the engine. Each consultation
  is recorded in the decision log, with the rule by name, even when no Policy is stored. Org and
  Project Policies can now be saved at `gate.resolve` and `step.admit`, with `deny` rules only:
  a denied approval answers 403 and is not recorded, and a denied launch fails the Step
  `Config` (git-bug c2f97b4). A `step.admit` Policy applies to every launch its `match`
  selects, in Runs that no Environment governs too. An approval that races another one is
  checked again over both approvals, and a deny then answers 403 with the approval kept.
  `step.admit` decides once per Attempt: a launch of the same Attempt delivered again (after a
  crash between the decision and the Pod) acts on the decision recorded first, including
  whether an approval admitted the Step (its OIDC subject and cache scope), so a Policy
  stored or an approval aged out in between applies from the next Attempt (git-bug 7c2514a).
  Decisions were recorded under attempt 1 for every Attempt, and the `step.attempt` a Policy
  reads was always 1; both now use the Attempt's own number.
  [Environments](https://thulasi-ram.github.io/scarab-ci/usage/environments/#the-approval-gate)
- **Caches at more than one Depot replica.** Each Cache key has one home Depot replica, chosen
  by rendezvous hashing over the StatefulSet's ordinals, and a Step saves and restores the
  Cache there. Before, a Cache's saves and restores scattered over the replicas, so a restore
  almost always missed (git-bug 12e2f6b). A home that cannot be reached is a miss, never a
  failed Step. Changing the replica count moves about 1/N of the keys, and each moved key
  misses once. `workspace.homeUrlTemplate` overrides the per-replica address.
  [ADR-0077 amendment](https://thulasi-ram.github.io/scarab-ci/tech/adr/0077-end-to-end-fault-and-agent-driven-testing/#amendment-2026-11-01-grill)
- **One install flow for plugins and libraries** (git-bug 3741861). Every catalog plugin
  installs through the same form, with its publisher shown as a field. Every library installs
  through the review page, first-party or not, and the libraries in Scarab's release manifest
  are offered there as sources. The one-click **Install first-party libraries** button is gone:
  an existing org installs each first-party library on its own, with a review and a passkey
  confirmation.
  [Install a library](https://thulasi-ram.github.io/scarab-ci/usage/libraries/#install-a-library)
- `GET /v1/me` adds `global_admin`: whether you hold a global `Administer` role, which the UI
  uses to show Server administration. It is always `false` for an API token.
- A connection's re-sync result adds `skipped`: the repositories the forge reports that it did
  not bind, because another account owns them, another connection that serves an org holds
  them, or the connection serves no org (then every repository is listed).
- The server and CLI now link to `/settings/profile` and `/settings/security?enroll=1`
  instead of `/account` and `/account/security?enroll=1`. The UI still redirects the old
  addresses.
- **Inherited secret keys on a repository's Secrets tab.** The list now shows, in grey after
  the repository's own keys, the org's keys the repository can use ("from org") and keys set
  only in some environments ("only in production"). A repository key that replaces an org key
  reads "overrides org". Names only; no value is shown. The secret matrix response adds
  `overrides`, which names the broader scope a set cell hides.
  [Secrets](https://thulasi-ram.github.io/scarab-ci/usage/secrets/#where-you-set-them-one-grid-by-scope)
- **A refused deploy shows on the commit** (#140). When a push starts a pipeline that names an
  Environment that does not exist, or one that does not admit the Project, the server now posts
  a `failure` commit status on the pushed commit under the pipeline's `scarab/<pipeline>`
  context. Its description says what to change, and it links to the org's Environments page or
  to the Environment. A push from a branch the Environment's `allowed_refs` leave out posts no
  status, so a deploy pipeline limited to `main` does not mark every pull request failed.
- **Open Environments with no baseline rule are flagged** (#143). The Environment list counts,
  in a warning, every Environment that admits at least one Project and whose baseline has no
  approver, no ref rule, no wait timer and no reason. Those rows say **permissive baseline**, and
  the Environment's page asks for a baseline. Before, only the migration's split report warned,
  so an Environment created after it was never flagged. The split report's banner now counts
  only the lines left to review.
- **The Argo CD plugin's `wait-live` gate** (#142) reads an Application outside Argo CD's own
  namespace when `app` is written `<namespace>/<name>`, as the `argocd` CLI takes it; a plain
  name works as before. For a multi-source Application, the `revision` output is each source's
  revision in the order of `spec.sources`, joined by commas; it was empty. The plugin reads four
  gate waits at a time, so one slow Argo CD read no longer holds up the others. The docs name
  the `OnDelete` blind spot: Argo CD can report an Application Healthy while its old Pods still
  run.
- **Plugin runtime** (#133). A runtime that shuts down releases its lease, so another server
  replica takes over at once. An installation that is stopped or held, and already scaled down,
  costs no Kubernetes API writes per pass. Each NetworkPolicy the runtime applies is read back,
  and plugins do not start when the stored policy differs. The orphan sweep removes only objects
  of its own release. A kubelet a plugin can reach is a note on the probe status, not a failure.

### Bug Fixes

- A Run was visible to the scheduler before its parameters, `when` exclusions and concurrency
  group were written; a Step could start without them (#51). A Run left half-created by a
  server that stopped is failed after 10 minutes.
- **Caches never saved or restored.** No Run created from a repository had the project the
  scheduler keys Caches by, so every Step's `cache:` was off. Runs now carry `<org>/<repo>`.
  The per-project cap (ADR-0011) keys by the same value. It never applied before, and it
  stays off unless you set it: `scarab.projectRunCap` (`SCARAB_PROJECT_RUN_CAP`) is the most
  Runs of one repository that may be Running at once. A Run waiting on a gate is not
  counted.
- A dispatch parameter holding `${{ … }}` was evaluated as an expression (#49).
- A deep or long CEL expression in a pushed Pipeline could overflow the stack and stop the
  server (#44).
- Environment re-admission runs before any checkout token or registry credential is minted; a
  timer gate fails when the Environment no longer admits the Run.
- A NUL byte in a dispatch reason, commit subject, PR title or Step result no longer causes a
  500.
- At more than one Depot replica, a Step whose token named a Cache another replica held got a
  500 on its required inputs. A cache root a replica cannot walk is now left out of the grant
  (git-bug 2a79b73), and a later refused read of that token is answered without walking its
  inputs again.
- **The Depot did not start with named login providers.** With `scarab.oauth.providers` set,
  the chart gave the providers' client secrets to the server Deployment only, and the Depot
  StatefulSet refused to boot for want of them. Both get them now.
- With two server replicas, a finished Run's commit status could end `pending`: one replica
  posted the verdict while another re-posted the Run's earlier `pending`. A `pending` post is
  now dropped whenever the Run has finished since, whatever state its verdict post is in.
- A Run waiting on a gate whose dependents had all finished without it (a sibling Step
  failed, so they were skipped) stayed Suspended until someone acted or the gate expired. The
  gate now ends Skipped ("no longer needed") and the Run settles at once. A gate with no
  dependents keeps waiting: its verdict is the Run's outcome. A rerun that makes a dependent
  wait again puts the gate back to waiting. The skip applies only once a Step of the Run has
  failed or been cancelled: a gate whose dependents `when:` excluded is a sign-off, so it waits
  for someone instead of being skipped before its own `needs` run (git-bug 0130969).
- Two approvals that met an Environment's rules at the same moment each wrote a record to the
  approval history (`GET /v1/repos/{org}/{repo}/environments/{name}/deployments`), so it showed
  one approval twice. A record now names the gate wait it belongs to, and the history holds at
  most one per wait; a rerun of the gate still gets its own (git-bug 1d06f2d, migration 0085).
- Two admins writing one org Environment at the same time could get a 500 when Postgres
  reported a deadlock (`40P01`) or a serialization failure (`40001`). Those are now a 409 that
  says to retry. `PUT /v1/orgs/{org}/environments/{env}` takes `If-None-Match: *` (create
  only) and `If-Match: <etag>` (replace only the Environment that was read), answers 412 when
  either does not hold, and returns the Environment's `ETag`, as does its GET. Without either
  header it creates or replaces as before.
- A Step whose image sets `USER` to a name failed with only `CreateContainerConfigError`.
  The failure now says to use a numeric user: Steps run as non-root, and the kubelet can
  check only a numeric one. Scarab does not override the image's user.
- **A Step's `timeout:` counts from when its process starts** (#123). It counted from when the
  Attempt was claimed, so waiting for a node, pulling the image and fetching the workspace used
  it up, and a Step that never ran failed as `Timeout`. Until the Step runs, a 30-minute limit
  applies instead: a Step that has not started by then fails as never-started infrastructure,
  with a message that says what it was waiting for, and is retried automatically. On Kubernetes
  the Pod's `activeDeadlineSeconds` is now the timeout plus those 30 minutes. Migration
  `0086_attempt_execution_started_at.sql` adds `attempts.execution_started_at`.
- A launch that created its Pod and then failed on every delivery (on Kubernetes, the Pod was
  accepted and the Secret write failed) dead-lettered its Run and left the Pod running. The
  Run's teardown now finds and deletes it (#121).
- An operator's cancel that was interrupted after its Steps were cancelled and before the Run
  was written (a crash or a database error) ended the Run Failed, with a failure commit status.
  It now ends Cancelled, unless a rerun or retry was asked for after the cancel (#125).
- **Forgejo pushes stopped starting Runs after the webhook secret changed.** Binding a
  repository again kept the existing hook, which still carried the old secret, so every
  delivery got a 401. Forgejo does not change a hook's secret when the hook is edited, so
  registering a hook now deletes the repository's hook for Scarab's callback and creates it
  again with the current secret. A push made between the two is not delivered (#137).

### Tests

- The fault tier (`just test chaos`, ADR-0077) runs ranks 1, 2 and 4: a Depot Pod deleted
  mid-drain and mid-feed, two server replicas sharing the work, a server replica killed while
  it drains, and the scheduler leader paused past its lease. All six scenarios passed on
  2026-11-01 (`just test chaos all 3`). `pause-node`, last in `all`, freezes the kind node
  mid-drain for longer than the lease TTL and shorter than the Pod's grace period; every Run
  must still succeed. C1 checks that a Cache restores from its home replica when no fault
  hit that replica.
- `just test e2e` gains `results_outputs`, where a Step writes two results and the next reads
  them through `${{ outputs.<id>.<name> }}` in its `env:`, and a check that a delivery under the
  current Forgejo webhook secret verifies after a hook made with an older one (#137). The plugin
  runtime's cluster suite tests the `cidr:` broker peer, with a negative case, and the Argo CD
  pass checks that a Pod outside the plugin namespace cannot reach the broker port (#133).
- The Environment migration equivalence tests cover Projects whose Runs name an Environment
  only other Projects define, and Projects that never ran a deploy. One fixture file checks
  both the server's effective-protection merge and the mock UI's (#144).

### Documentation

- The Installation page describes forge connections per org (Settings › Connections, Connect a
  forge, `org:` in `scarab.connections`, a connection with no org) and the settings page with
  its addresses. The Libraries, Secrets and Environments pages name the new settings addresses,
  the per-org connection rule for private library sources, inherited secret keys, and the
  Environment view and edit pages.

### Misc

- `rust-toolchain.toml` names an exact Rust release (1.97.0) and `rustfmt.toml` pins the style
  edition, so what `cargo fmt --check` accepts no longer changes with each Rust release. The
  workspace is formatted, and CI (`openapi-drift`), `just check all` and the dogfood `lint`
  step check it (git-bug 0b78f43).

- `just stack up dogfood` signs in with GitHub instead of running dev-insecure: identity store,
  role bindings, API tokens and passkey step-up, as a real install. It needs
  `SCARAB_OAUTH_CLIENT_ID` and `SCARAB_OAUTH_CLIENT_SECRET` in `dogfood.env` and
  `SCARAB_ADDR` on `127.0.0.1`, grants `DOGFOOD_OWNER` and `DOGFOOD_MEMBER` their roles when
  they have none in the org, and prints the fresh-database steps that now need a passkey, or
  the clone library step when the installed copy differs. `just stack seed dogfood` runs the
  grants again. `just stack demo` refuses dogfood mode. `SCARAB_DOGFOOD_DEV_INSECURE` is gone.
  See `deploy/kind/README.md`.
- The local stack is one kind cluster, `scarab-dev`, with one Helm release in four modes
  (dev, dogfood, e2e, chaos), each with its own database and bucket; Forgejo runs in it.
  `deploy/local-helm`, `deploy/local-proc` and the colima k3s setup are gone. The chart gains
  `command`, `args`, `extraVolumes` and `extraVolumeMounts` for the server and the workspace
  container, and `service.nodePort`, which the kind stack uses.
- The Justfile is split into modules, `just stack …`, `just test …` and `just check …`, and
  needs just 1.43.0 or later. Renamed recipes:
  - `just up`, `down`, `reload`, `logs`, `demo` and `demo-chain` are `just stack up`,
    `stack down`, `stack reload`, `stack logs`, `stack demo` and `stack demo chain`;
    `just demo-oracle` is `just stack up demo-oracle`.
  - `just workspace-logs` is `just stack logs depot`; `just workspace-status` is
    `just stack status`.
  - `just test-one <filter>` is `just test rust <filter>`; `just test` runs the Rust suite and
    then the UI no-DOM suite.
  - `just e2e` is `just test e2e`, and `just plugin-verify`, `just plugin-kube-tests`,
    `just forgejo-verify` and `just kube-tests` are folded into it.
  - `just chaos` is `just test chaos`; `just coverage` is `just test coverage`.
  - `just ui-mock` is `just ui mock`; `just ui-test` and `just ui-e2e` are `just test ui`.
  - `just docs-build` is `just docs build`.
  - `just pr-gate <n>` is `just pr <n>`; `just sweep` and `just disk` are `just clean`.
  - `just openapi-drift` and `just chart-immutable` run in `just check all`;
    `just policy-conformance` is `just check conformance`.
  - The overlay recipes (`just adr0062-substrate`, `just overlay-tests`,
    `just overlay-tests-colima`) are deleted.

  `just release <version>` checks a release before it is tagged.
- The ADR-0062 overlay change-set code, its tests and its recipes are deleted; ADR-0066 had
  already dropped the feature.
- **New mark** (#130, #132). A rhinoceros beetle seen from the side, in ink and gold (cream and
  gold on dark surfaces), replaces the halftone mark in the web UI, the docs site, the README
  and the favicons, which use a one-colour version. `ui/brand/mark/` holds the source artwork
  and the trace, and `just brand [check | png]` regenerates the SVGs and PNGs.

## [0.2.2] - 2026-10-28

### Breaking changes

- **From 0.2.1 or earlier, recreate the workspace StatefulSet once.** Delete it without
  deleting its Pod or PVC, then upgrade:

  ```sh
  kubectl -n <ns> delete sts --cascade=orphan \
    -l app.kubernetes.io/name=scarab-workspace,app.kubernetes.io/instance=<release>
  helm upgrade <release> oci://ghcr.io/thulasi-ram/charts/scarab --version 0.2.2 ...
  ```

  The new StatefulSet re-adopts the existing PVC by name (`cas-<sts>-0`); no data is lost.
  Expect one workspace Pod restart. For Argo CD: run the delete, then sync.

### Bug Fixes

- **Chart upgrades were rejected by the API server.** The workspace StatefulSet's
  `volumeClaimTemplates` carried `helm.sh/chart` and `app.kubernetes.io/version` labels. That
  field is immutable, so every chart upgrade since v0.1.0 failed with
  `StatefulSet.apps "...-workspace" is invalid: spec: Forbidden: updates to statefulset spec for fields other than ...`
  (and Argo CD syncs failed). The template now carries only version-free labels (#38).

### Misc

- A CI guard (`scripts/chart_statefulset_immutable.sh`) renders the chart at two versions
  under default and feature-on values and fails if any immutable StatefulSet field differs.

## [0.2.1] - 2026-10-27

### Features

- **Versioned docs** (#36). Each release line is published at
  `https://thulasi-ram.github.io/scarab-ci/vX.Y/`, the latest stays at the root, and a version
  dropdown sits in the header. This is the first versioned publish.

No server, chart or API behaviour changes.

## [0.2.0] - 2026-10-27

### Features

- **Deployments**: vendor-neutral Deployment requests with deployment gates and concurrency
  holds (#32).
- **Step-up confirmation** (ADR-0073): passkeys, the step-up guard, requests and a security
  log (#32).

### Enhancement

- **S3 ambient credentials** (#34). Leave `SCARAB_S3_ACCESS_KEY` and `SCARAB_S3_SECRET_KEY`
  unset to use AWS's credential chain (IRSA, Pod Identity). The chart adds
  `workspace.serviceAccount.annotations`.

### Bug Fixes

- The control plane dials the workspace service on its own URL (#29).
- 27 open bugs fixed in one sweep (#32).

## [0.1.1] - 2026-10-17

### Breaking changes

- **GitHub App installs:** this login doesn't use the GitHub App's callback URL. Clear that
  URL, and untick "Request user authorization (OAuth) during installation". Otherwise anyone
  who installs the App gets sent to `/v1/auth/callback` with a GitHub code and sees a 401.

### Features

- **Identity links** (ADR-0069, #10). One Principal can hold several provider identities, each
  tied to the provider's immutable account id. Accounts can be linked, merged after proving
  control of both, and unlinked.

### Bug Fixes

- **Login through Authentik and other strict OIDC providers** (#13). The OAuth token request
  now includes the same `redirect_uri` sent on the authorize redirect, as RFC 6749 §4.1.3
  requires. Without it, Authentik rejected the client (`invalid_client`) and every login ended
  in `401 authentication required` at `/v1/auth/callback`. GitHub doesn't enforce the rule,
  which is why GitHub login worked. `POST /v1/auth/login` also accepts an optional
  `redirect_uri` for CLIs that run their own authorize.
- **Login failures are logged** (#13). Scarab used to discard the reason for a failed
  callback. It now logs the provider's error (e.g. `invalid_client: …`) and which callback
  step failed: missing state cookie, state mismatch, code exchange, or session store.
- **Helm: `existingSecret` no longer drops the results sidecar** (#11). The results-sidecar
  image and URL now stay set when the chart is deployed with `existingSecret`.

### Dependency

- CI uses the digest-pinned `pgsty/minio` and `pgsty/mc` images, replacing the archived MinIO
  images (#12).

## [0.1.0] - 2026-10-16

The first release: the `scarab-server`, `scarab-clone`, `scarab-wsfetch` and
`scarab-results-sidecar` images and the Helm chart at
`oci://ghcr.io/thulasi-ram/charts/scarab`. It had no GitHub Release notes.

[Unreleased]: https://github.com/thulasi-ram/scarab-ci/compare/v0.37.0...HEAD
[0.37.0]: https://github.com/thulasi-ram/scarab-ci/compare/v0.36.0...v0.37.0
[0.36.0]: https://github.com/thulasi-ram/scarab-ci/compare/v0.35.0...v0.36.0
[0.35.0]: https://github.com/thulasi-ram/scarab-ci/compare/v0.34.0...v0.35.0
[0.34.0]: https://github.com/thulasi-ram/scarab-ci/compare/v0.33.0...v0.34.0
[0.33.0]: https://github.com/thulasi-ram/scarab-ci/compare/v0.32.1...v0.33.0
[0.32.1]: https://github.com/thulasi-ram/scarab-ci/compare/v0.32.0...v0.32.1
[0.32.0]: https://github.com/thulasi-ram/scarab-ci/compare/v0.31.1...v0.32.0
[0.31.1]: https://github.com/thulasi-ram/scarab-ci/compare/v0.31.0...v0.31.1
[0.31.0]: https://github.com/thulasi-ram/scarab-ci/compare/v0.30.0...v0.31.0
[0.30.0]: https://github.com/thulasi-ram/scarab-ci/compare/v0.29.1...v0.30.0
[0.29.1]: https://github.com/thulasi-ram/scarab-ci/compare/v0.29.0...v0.29.1
[0.29.0]: https://github.com/thulasi-ram/scarab-ci/compare/v0.28.1...v0.29.0
[0.28.1]: https://github.com/thulasi-ram/scarab-ci/compare/v0.28.0...v0.28.1
[0.28.0]: https://github.com/thulasi-ram/scarab-ci/compare/v0.27.0...v0.28.0
[0.27.0]: https://github.com/thulasi-ram/scarab-ci/compare/v0.26.1...v0.27.0
[0.26.1]: https://github.com/thulasi-ram/scarab-ci/compare/v0.26.0...v0.26.1
[0.26.0]: https://github.com/thulasi-ram/scarab-ci/compare/v0.25.0...v0.26.0
[0.25.0]: https://github.com/thulasi-ram/scarab-ci/compare/v0.24.0...v0.25.0
[0.24.0]: https://github.com/thulasi-ram/scarab-ci/compare/v0.23.3...v0.24.0
[0.23.3]: https://github.com/thulasi-ram/scarab-ci/compare/v0.23.2...v0.23.3
[0.23.2]: https://github.com/thulasi-ram/scarab-ci/compare/v0.23.1...v0.23.2
[0.23.1]: https://github.com/thulasi-ram/scarab-ci/compare/v0.23.0...v0.23.1
[0.23.0]: https://github.com/thulasi-ram/scarab-ci/compare/v0.22.0...v0.23.0
[0.22.0]: https://github.com/thulasi-ram/scarab-ci/compare/v0.21.1...v0.22.0
[0.21.1]: https://github.com/thulasi-ram/scarab-ci/compare/v0.21.0...v0.21.1
[0.21.0]: https://github.com/thulasi-ram/scarab-ci/compare/v0.20.2...v0.21.0
[0.20.2]: https://github.com/thulasi-ram/scarab-ci/compare/v0.20.1...v0.20.2
[0.20.1]: https://github.com/thulasi-ram/scarab-ci/compare/v0.20.0...v0.20.1
[0.20.0]: https://github.com/thulasi-ram/scarab-ci/compare/v0.19.0...v0.20.0
[0.19.0]: https://github.com/thulasi-ram/scarab-ci/compare/v0.18.0...v0.19.0
[0.18.0]: https://github.com/thulasi-ram/scarab-ci/compare/v0.17.0...v0.18.0
[0.17.0]: https://github.com/thulasi-ram/scarab-ci/compare/v0.16.0...v0.17.0
[0.16.0]: https://github.com/thulasi-ram/scarab-ci/compare/v0.15.0...v0.16.0
[0.15.0]: https://github.com/thulasi-ram/scarab-ci/compare/v0.14.0...v0.15.0
[0.14.0]: https://github.com/thulasi-ram/scarab-ci/compare/v0.13.2...v0.14.0
[0.13.2]: https://github.com/thulasi-ram/scarab-ci/compare/v0.13.1...v0.13.2
[0.13.1]: https://github.com/thulasi-ram/scarab-ci/compare/v0.13.0...v0.13.1
[0.13.0]: https://github.com/thulasi-ram/scarab-ci/compare/v0.12.0...v0.13.0
[0.12.0]: https://github.com/thulasi-ram/scarab-ci/compare/v0.11.3...v0.12.0
[0.11.3]: https://github.com/thulasi-ram/scarab-ci/compare/v0.11.2...v0.11.3
[0.11.2]: https://github.com/thulasi-ram/scarab-ci/compare/v0.11.1...v0.11.2
[0.11.1]: https://github.com/thulasi-ram/scarab-ci/compare/v0.11.0...v0.11.1
[0.11.0]: https://github.com/thulasi-ram/scarab-ci/compare/v0.10.0...v0.11.0
[0.10.0]: https://github.com/thulasi-ram/scarab-ci/compare/v0.9.0...v0.10.0
[0.9.0]: https://github.com/thulasi-ram/scarab-ci/compare/v0.8.4...v0.9.0
[0.8.4]: https://github.com/thulasi-ram/scarab-ci/compare/v0.8.3...v0.8.4
[0.8.3]: https://github.com/thulasi-ram/scarab-ci/compare/v0.8.2...v0.8.3
[0.8.2]: https://github.com/thulasi-ram/scarab-ci/compare/v0.8.1...v0.8.2
[0.8.1]: https://github.com/thulasi-ram/scarab-ci/compare/v0.8.0...v0.8.1
[0.8.0]: https://github.com/thulasi-ram/scarab-ci/compare/v0.7.7...v0.8.0
[0.7.7]: https://github.com/thulasi-ram/scarab-ci/compare/v0.7.6...v0.7.7
[0.7.6]: https://github.com/thulasi-ram/scarab-ci/compare/v0.7.5...v0.7.6
[0.7.5]: https://github.com/thulasi-ram/scarab-ci/compare/v0.7.4...v0.7.5
[0.7.4]: https://github.com/thulasi-ram/scarab-ci/compare/v0.7.3...v0.7.4
[0.7.3]: https://github.com/thulasi-ram/scarab-ci/compare/v0.7.2...v0.7.3
[0.7.2]: https://github.com/thulasi-ram/scarab-ci/compare/v0.7.1...v0.7.2
[0.7.1]: https://github.com/thulasi-ram/scarab-ci/compare/v0.7.0...v0.7.1
[0.7.0]: https://github.com/thulasi-ram/scarab-ci/compare/v0.6.1...v0.7.0
[0.6.1]: https://github.com/thulasi-ram/scarab-ci/compare/v0.6.0...v0.6.1
[0.6.0]: https://github.com/thulasi-ram/scarab-ci/compare/v0.5.0...v0.6.0
[0.5.0]: https://github.com/thulasi-ram/scarab-ci/compare/v0.4.4...v0.5.0
[0.4.4]: https://github.com/thulasi-ram/scarab-ci/compare/v0.4.3...v0.4.4
[0.4.3]: https://github.com/thulasi-ram/scarab-ci/compare/v0.4.2...v0.4.3
[0.4.2]: https://github.com/thulasi-ram/scarab-ci/compare/v0.4.1...v0.4.2
[0.4.1]: https://github.com/thulasi-ram/scarab-ci/compare/v0.4.0...v0.4.1
[0.4.0]: https://github.com/thulasi-ram/scarab-ci/compare/v0.3.2...v0.4.0
[0.3.2]: https://github.com/thulasi-ram/scarab-ci/compare/v0.3.1...v0.3.2
[0.3.1]: https://github.com/thulasi-ram/scarab-ci/compare/v0.3.0...v0.3.1
[0.3.0]: https://github.com/thulasi-ram/scarab-ci/compare/v0.2.2...v0.3.0
[0.2.2]: https://github.com/thulasi-ram/scarab-ci/compare/v0.2.1...v0.2.2
[0.2.1]: https://github.com/thulasi-ram/scarab-ci/compare/v0.2.0...v0.2.1
[0.2.0]: https://github.com/thulasi-ram/scarab-ci/compare/v0.1.1...v0.2.0
[0.1.1]: https://github.com/thulasi-ram/scarab-ci/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/thulasi-ram/scarab-ci/releases/tag/v0.1.0
