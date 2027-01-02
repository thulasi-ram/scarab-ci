# The kind dev stack

`just stack up` runs Scarab on one local kind cluster, `scarab-dev`, from the real
Helm chart. Postgres, MinIO and Forgejo run in the cluster too. The server and the
Depot run a `scarab-server` binary built on your machine, so a code change
needs a compile and a Pod restart, not an image build. This is the setup
described in the ADR-0077 Amendment (2026-11-01).

```sh
just stack up          # build, create the cluster if needed, install the release
just stack demo        # one-step pipeline, polled to success
just stack demo chain  # produce -> consume, checks the workspace crossed a Step boundary
just stack reload      # rebuild and roll the server and Depot onto the new binary (after e2e, chaos or api: dev)
just stack up dogfood  # the same stack in GitHub App mode, behind a named Cloudflare tunnel
just test e2e          # every live suite, against the release in its e2e mode
just test chaos        # ADR-0077 ranks 1 to 4 under faults, then the invariant checker
just test api          # the API against openapi.json, in the release's api mode
just stack logs        # follow the server's log
just stack logs depot  # follow the Depot's log
just stack status      # the Depot's readiness and gauges
just stack down        # delete the cluster and its data
just stack down keep   # uninstall the release and dogfood's tunnel; keep the cluster, Postgres, MinIO and their data
```

The API and the web UI answer on the host at `SCARAB_ADDR` from
`deploy/kind/.env` (`127.0.0.1:8080` in `.env.example`). `just ui` (Vite)
proxies to the same address, so it works against this stack unchanged.

Requires docker, kind, kubectl, Helm 4, cargo, python3 and curl, plus zig and
`cargo-zigbuild` on macOS. npm is optional: without it the server runs API-only.

## How the binary gets into the Pod

1. `cargo zigbuild -p scarab-server --target aarch64-unknown-linux-gnu.2.36`
   (on macOS; `x86_64-...` on an amd64 docker) builds a Linux binary against
   bookworm's glibc, the glibc of the runtime image. It also builds
   `scarab-wsfetch` and `scarab-credential-server`. On Linux, cargo-zigbuild is used when installed and a
   plain `cargo build` otherwise.
2. The binaries are copied into `deploy/kind/.mount/bin/` (copy, then rename,
   so the directory never holds a half-written file), and the web UI's `dist`
   into `deploy/kind/.mount/ui/`. The UI is rebuilt when its sources are newer
   than its `dist`.
3. The kind node mounts `deploy/kind/.mount` at `/scarab` (`extraMounts`).
   colima shares `$HOME` with its VM, so a path under the worktree reaches the
   node.
4. The chart mounts `/scarab` from the node into the server and Depot Pods at
   `/opt/scarab` (`extraVolumes`, `hostPath`) and runs
   `/opt/scarab/bin/scarab-server` (`command`). The image,
   `scarab-runtime:dev` (`docker/runtime/Dockerfile`), is `debian:bookworm-slim`
   with CA roots and the `scarab` user, and holds no Scarab binary.

A directory is mounted, not the file. Cargo writes a new file on each build,
and a file mount keeps showing the old one.

The release's Pod template carries a SHA-256 of the binary and the staged UI's
`index.html` as an annotation, so a `just stack up` or `just stack reload` after a change
rolls both Pods, and one with no change rolls nothing.

Measured on 2026-11-01 (M-series Mac, colima 2 vCPU / 4 GiB): `just stack up` from no
cluster took 2m07s with a warm `target/`; a rerun with no change 16 s; `just
stack reload` after a one-line change in `scarab-server` 40 s, 9 s of it compiling.
A cold zigbuild of the server took 2m05s in the spike.

## Step images

Step Pods are created by the server, so their helper images cannot come from
the mount. `just stack up` builds them locally and loads them into the node:

| Image | Built from | Used as |
|---|---|---|
| `scarab-wsfetch:dev` | `docker/runtime/wsfetch.Dockerfile`: the runtime image plus the zigbuilt `scarab-wsfetch` | the fetch init container and the drain helper (`workspace.fetcherImage`) |
| `scarab-results-sidecar:dev` | `docker/sidecar` | the results sidecar (`scarab.sidecarImage`) |
| `scarab-credential-server:dev` | `docker/runtime/credential-server.Dockerfile`: the runtime image plus the zigbuilt `scarab-credential-server` | the credential server a Step Pod runs for a cloud identity read through it (`scarab.credentialServerImage`) |

Local builds keep these helpers in step with the tree. A published `edge` tag
is built from `main`, and a `scarab-wsfetch` older than the server fails every
drain. The clone and build libraries the stack installs are the pinned copies
in `crates/scarab-testkit/fixtures/libraries/` (see
[Libraries and plugins](#libraries-and-plugins)). The clone library runs the
published `ghcr.io/scarab-ci/clone` image it pins by digest, which the node
pulls; `just stack demo` and `just test chaos` run their Steps on the same
image, because it is `USER 65532` and has a shell.

Images are loaded as a one-platform archive (`docker save --platform` and
`kind load image-archive`). `kind load docker-image` imports every platform
and fails on a multi-arch image under the containerd image store. A load is
skipped when the node already has the same image.

## Postgres, MinIO, Forgejo and modes

`postgres.yaml` and `minio.yaml` run one Postgres (with
`track_commit_timestamp=on`, which `just test chaos` needs) and one MinIO, each on a
PVC. `forgejo.yaml` runs one Forgejo (SQLite on a PVC; see "Forgejo" below). A mode is a set of Helm values, and each mode has its own database and
bucket on those two servers:

| Mode | Recipe | Database | Bucket | Auth |
|---|---|---|---|---|
| dev | `just stack up` | `scarab` | `scarab-logs` | dev-insecure |
| dogfood | `just stack up dogfood` | `scarab_dogfood` | `scarab-dogfood` | GitHub login, GitHub App |
| e2e | `just test e2e` | `scarab_e2e` | `scarab-e2e` | dev-insecure; TLS in front of Forgejo |
| chaos | `just test chaos` | `scarab_chaos` | `scarab-chaos` | dev-insecure; Postgres and MinIO through toxiproxy; 2 servers, 2 Depot replicas |
| api | `just test api` | `scarab_api` | `scarab-api` | login for the access rules, then dev-insecure; emptied at each start |

Switching modes deletes the Depot's warm PVC. The warm tier caches blobs of
one bucket, and would otherwise serve the new mode reads its bucket cannot
back. The Depot is a cache (ADR-0066), so it refills from the bucket. A switch
is refused while step Pods (label `scarab.io/run`) of the current mode are
running, since they would carry on against the other mode's server, Depot and
secrets; `SCARAB_KIND_FORCE_SWITCH=1` switches anyway.

Dev secrets (master key, workspace token secret, results token secret) are
generated once into `deploy/kind/.state/` (gitignored, mode 600) and kept
across `just stack down`, so a kept database still decrypts.

## `just stack up dogfood`

This repository's own CI on Scarab, through the GitHub App, reached from
GitHub through a named Cloudflare tunnel. It reads
`~/.config/scarab/dogfood.env` key by key and never prints a value:

| Key | Use |
|---|---|
| `SCARAB_GITHUB_APP_ID`, `SCARAB_APP_PEM` | App mode; the PEM is mounted from a Secret |
| `SCARAB_GITHUB_WEBHOOK_SECRET` | `/webhooks/github` signatures |
| `SCARAB_MASTER_KEY`, `SCARAB_RESULTS_TOKEN_SECRET`, `SCARAB_WORKSPACE_TOKEN_SECRET` | release secrets |
| `SCARAB_ORG`, `SCARAB_REPO`, `SCARAB_INSTALL_ID` | the installation registered on a fresh database |
| `SCARAB_STEP_TIMEOUT_SECS` | default step deadline |
| `CLOUDFLARE_TUNNEL_TOKEN`, `DOGFOOD_HOSTNAME` | the tunnel; `just stack up dogfood` refuses without them |
| `SCARAB_OAUTH_CLIENT_ID`, `SCARAB_OAUTH_CLIENT_SECRET` | GitHub login through the GitHub App's OAuth client; `just stack up dogfood` refuses without them |
| `DOGFOOD_OWNER` | optional; the Owner as `github:<login>`, default `github:$SCARAB_ORG` |
| `DOGFOOD_MEMBER` | optional; a second GitHub account as `github:<login>`, granted the member role |

Each line is `KEY=value`; a leading `export `, CRLF line endings and one pair
of quotes around the value are accepted, and nothing else is interpreted.
`SCARAB_ORG` is required. `DOGFOOD_HOSTNAME` is a bare host name
(`https://` is dropped; a space or a path is refused). Secret values go into
the release as JSON-escaped Helm values, so quotes, backslashes and `#` are
kept as they are.

`cloudflared.yaml` runs cloudflared in token mode, so the route lives in the
Cloudflare Zero Trust dashboard: the tunnel's public hostname must point at
`http://scarab.scarab.svc.cluster.local:80` with Path `^/webhooks/`, so that
only GitHub's deliveries reach Scarab and every other path gets the tunnel's
catch-all 404. `publicUrl` is
`https://$DOGFOOD_HOSTNAME`. After the roll-out, `up.sh` grants the Owner and
the member their roles (see [Login](#login)) and registers the installation
with a signed `installation:created`, so a fresh database knows the
installation before GitHub sends anything.

The UI and API stay on the host. The server holds the GitHub App's key, so
the hostname carries only `/webhooks/`. Webhook signatures are checked on every
delivery.

### Login

The dogfood stack signs people in with GitHub, as a real install does: it has
the identity store (linked accounts), role bindings, API tokens and passkey
step-up, and no dev-insecure. Sign in at `http://localhost:<port>`, the port of
`SCARAB_ADDR` (`scarab.uiUrl`). Use `localhost`, not `127.0.0.1`: browsers
refuse passkeys on an IP address, and a sign-in started on `127.0.0.1` is sent
to `localhost` first. The session cookie is marked `Secure`, which Chrome and
Firefox accept on `http://localhost`; Safari may not, so use Chrome or Firefox.
The login callback is on `localhost` too, so nothing but `/webhooks/` needs to
be public.

Set it up once:

1. In the GitHub App's settings (the App has its own OAuth client), set the
   **Callback URL** to `http://localhost:8080/v1/auth/callback` (use your
   `SCARAB_ADDR` port), generate a **client secret**, and put the App's
   **Client ID** and that secret in `dogfood.env` as `SCARAB_OAUTH_CLIENT_ID`
   and `SCARAB_OAUTH_CLIENT_SECRET`. `up.sh` puts the secret in the Secret
   `scarab-oauth-github` through a temporary file, so it never shows in `ps`
   or the output.
2. Optionally set `DOGFOOD_MEMBER=github:<login>` to a second GitHub account,
   and `DOGFOOD_OWNER` when the Owner is not `github:$SCARAB_ORG`.

The login provider's id is `github`, so people are `github:<login>`. The Owner
is an Owner at every sign-in (`scarab.oauth.owners`). After the roll-out,
`up.sh` runs `deploy/kind/seed.sh`, which grants the Owner the owner role and
the member the member role in `SCARAB_ORG` with
`scarab-server admin grant --if-absent`, run in the server Pod against its
database, so both appear on the org's Members page. `--if-absent` grants only
to someone who has no role binding in the org, a revoked one included: when
the Owner changes or removes a role in the UI, the next `up` or `reload`
leaves it as the Owner set it. A grant needs someone who has signed in once.
Until then the script prints `sign in as github:<login> at
http://localhost:<port>, then run just stack seed dogfood`; that recipe runs the
grants again.

`SCARAB_ADDR` must be on `127.0.0.1` in dogfood mode; `up.sh` refuses another
address. The UI URL is `http://localhost:<port>`, and the UI and API are for
this machine only.

`just stack demo` refuses dogfood mode: it calls the API without a credential.

On a fresh database, `up.sh` also prints a checklist of the steps that now need
a passkey, which it used to do with plain curl (`just stack seed dogfood
checklist` prints it again). On an existing database it compares the clone
and build libraries installed in the org with their pinned copies in the
checkout (read with `psql` in the Postgres Pod) and
prints the step for each one that differs, and prints step 5 whenever the
build library's source is not trusted for the build sandbox:

1. Sign in at `http://localhost:<port>` as the Owner and enroll a passkey in
   Settings > Security. Every new database needs a new one.
2. Org settings > Environments: create `production` and make it eligible for
   all projects; the dogfood pipeline deploys to it.
3. Org settings > Libraries > Install: fetch
   `github.com/scarab-ci/source//clone.yaml@<commit>` (the commit
   seed.sh prints: the one the pinned copy comes from, `pins.env`), review it
   and install it under its default name, `scarab-ci::source::clone`. It runs
   the published `ghcr.io/scarab-ci/clone` image the file pins. Nothing is
   installed in a new org without this step.
   GitHub App mode mints the forge token per Run, so the source needs no
   trust. Dogfood runs against real GitHub, so installing from github.com is
   expected here; the dev and e2e modes install from the in-cluster Forgejo
   instead.
4. Org settings > Libraries > Install: fetch
   `github.com/scarab-ci/image//build.yaml@<commit>` the same way
   and install it under its default name, `scarab-ci::image::build`. The
   dogfood pipeline's `build` step invokes it: `build/build[arch=native]` builds and
   `build/push` would push.
   Installing it gives its source the build sandbox. The dogfood build does
   not push (its push Step runs with no credential and exits without
   pushing), so leave the registry credential and the forge credentials off
   and choose None for the cloud identity `registry`.
5. If the build library's page says its source,
   `github.com/scarab-ci/image//build.yaml`, does not have the build
   sandbox, allow it there.
6. To call the API, issue a token in Org settings > API tokens.

To check that the member is refused an admin action, sign in as the member and
open Org settings > Members, or `PUT` a binding with the member's API token:
both answer 403.

Once cloudflared has an edge connection, `up.sh` checks this from outside,
through Cloudflare: `GET /` and `GET /v1/repos` on `https://$DOGFOOD_HOSTNAME`
must both answer 404. When the local resolver has no answer for the name (a
cached "no such name" from before the DNS record existed), it resolves the
name through 1.1.1.1 with `dig` and passes `--resolve` to curl. Any other
answer, or none within a minute, scales cloudflared to 0 and fails
`just stack up dogfood` with a message naming the dashboard setting. The tunnel is
public for those few seconds. It then sends an unsigned
`POST /webhooks/github` and expects Scarab's 400 or 401.

`just stack up` switches back to dev and removes the tunnel.

### GitHub App settings

The webhook URL and secret are not enough. Two App settings must be right, and
when either is wrong nothing reports an error:

1. **Subscribe to events.** Under *Permissions & events > Subscribe to events*,
   check **Push** and **Pull request**. With an empty list, `push` and
   `pull_request` are never delivered, so nothing triggers. `installation` and
   `installation_repositories` still arrive (they do not depend on the list),
   so the repo registers and `GET /v1/repos` looks fine: the repo is
   registered, but nothing ever runs.
2. **Grant Commit statuses: read & write.** Without it, posting a status gets
   403 `Resource not accessible by integration`. Scarab logs it and
   dead-letters the status message after retries, but the Run still succeeds,
   so the PR never shows a status. Also grant **Contents: read** (clone),
   **Metadata: read**, and the Organization permission **Members: read**: the
   org's Members page lists org members who hold no role by checking them at
   sign-in. Without it that check gets 403 and only people with a role are
   listed.

After a permission change, GitHub asks an installation owner to approve the
new access by email; the change is not live until then.

## Kube safety

Every kubectl and helm call uses `deploy/kind/.kubeconfig` and checks first
that its server is the API port docker publishes for `scarab-dev-control-plane`
(`lib.sh`). The ambient `~/.kube/config` is never read.
`deploy/kind/kubectl.sh <args>` runs kubectl the same way.

A `scarab-dev` cluster without this worktree's mount or the host port (one
from another worktree, or one from before `SCARAB_ADDR` changed) is refused with the reason, since recreating it deletes
its Postgres and MinIO data. `SCARAB_KIND_RECREATE=1 just stack up` recreates it.
The host port is checked first, so a port held by something else stops
`just stack up` before anything is deleted.

`SCARAB_ADDR` is read by one helper (`scarab_addr` in `lib.sh`) for `up.sh`
and `just stack demo`: a trailing comment, quotes and CRLF are dropped, `localhost`
or an empty host means `127.0.0.1`, a missing port means `8080`.

## Tests on the release

`just test e2e` (`e2e.sh`) brings the release up in its e2e mode, with plugins
on, and leaves it there; `just stack up` switches it back to dev. It runs every
live suite in passes, and all passes run even when one fails; the exit code is
non-zero when any failed:

`e2e-passes.sh` is the table of the passes, in the order they run. A whole run
takes them all in one cluster. `just test e2e part=a` (or `b`, `c`) takes the
passes of one part: the cluster suites and plugin-argocd in a; e2e, file-inputs,
the Forgejo passes, web-ui and restore in b; crash_resume and signed-in in c. The
`depot-authz` gate runs in each part.

| Pass | What |
|---|---|
| e2e | `crates/scarab-e2e`: happy path, cancel, rerun Takes |
| file-inputs | the file parameter cases of `crates/scarab-e2e`, one at a time: one person may hold one upload at a time |
| forgejo-adapter | `scarab-forge-forgejo` `tests/live.rs` against the real Forgejo: pick-list pagination, hook signing, the push payload |
| forgejo-onboarding | add connection → pick-list → bind → hook → real push → Run, through the server; one test at a time |
| forgejo-https | the forge_token cases, over https |
| cluster | the executor's and the plugin runtime's live cluster suites, in namespace `scarab-kube-tests` |
| plugin-argocd | `plugin-verify.sh`: runs the published Argo CD plugin (github.com/scarab-ci/plugin-argocd) at the commit `plugins/argocd.env` pins, by digest. It starts a fake Argo CD (`plugins/fake-argocd.py`, in a stock python image) as a Pod and Service in the release namespace, installs the plugin through the API from the manifest in `acme/scarab-libs` on the in-cluster Forgejo (fetch, then install with the reviewed hash and the image by digest), binds its connection, then checks the isolation probe, the Pod's read of Argo CD through the broker with the bound credential, the `wait-live` gate (`plugins/gate-check.py`: two Runs wait through two connections while the fake goes through a rollout, one passes when it is live and one fails when it is given up), and that the kill switch makes the broker answer 403 and scales the workload to 0. It deletes the fake Argo CD when it ends. `scripts/pin_plugin_argocd.sh <release or commit>` moves the pin |
| web-ui | `ui/scarab-web-ui/e2e-live`: Playwright on Chromium against the web UI the release serves. A run started from the UI in an Environment that allows only `main` gets its input and its secret, and so does its rerun; a gate approved from the UI releases the step after it, and a rejected one ends the Run. The repository is `acme/verify-ui` on the in-cluster Forgejo. The first run downloads Chromium |
| restore | `restore.sh`: dumps the e2e database, then copies the bucket, and starts both as a second release `scarab-restore`, with its own namespaces, database `scarab_restore` and bucket `scarab-restore`. It runs the checks of the docs page "Backup and restore" on the copy in `role: api`, then lets its Runs go on in `role: converged` (`crates/scarab-e2e/tests/restore.rs`). Two checks must fail: another master key, and a pack taken out of the copy. It prints what it proved as `PROVED` lines. A NetworkPolicy keeps the copy from Forgejo. It removes the second release, its namespaces, its database and its bucket however it ends. `SCARAB_RESTORE_TRIALS=0.37.0 just test e2e restore` adds two trials by hand (`restore-trials.sh`): what a read says when the bucket has lost the object, and a dump of that older version started on this one |
| crash_resume | on its own: it kills the server every other case talks to |
| signed-in | `signed-in.sh`, last: turns login on for the same release (people sign in through the in-cluster Forgejo; the OAuth authorization server is on), runs the cases below, and puts the e2e values back however it ends. A person signs in with Chromium, enrolls a passkey on a virtual authenticator, and confirms a secret write with it (`ui/scarab-web-ui/e2e-live/passkey.spec.ts`). Another signs in with no role, is told so and refused the repository; an owner finds them on the org's Members page and makes them a Reader, and the same session then reads (`no-role.spec.ts`). The published MCP plugin (`plugins/mcp.env`, by digest) starts a Run with `run:<id>` and the Run has the source's file, while an installation whose `trigger_run` lacks `run.read` is refused with 403 (`crates/scarab-e2e/tests/mcp_file_reuse.rs`) |

`just test e2e <filter>` passes a nextest filter to every nextest pass; the
plugin-argocd, web-ui, restore and signed-in passes run only when the filter is part of their name
(so `just test e2e argocd` runs that one alone, with the nextest passes matching
nothing).

`e2e.sh` builds the release's binaries first, then builds the CLI and the test
binaries while the cluster comes up (output in `.state/e2e-build.log`). When that
build fails, the run stops before the first pass and prints it. The test binaries
run on the host. `test-env.sh` gives them what the host cannot reach directly:

- Postgres (for the e2e case that seeds a connection), Forgejo, the Depot and
  MinIO (for the cluster suites, whose test process stands in for the control
  plane) through `kubectl port-forward` on a free loopback port;
- the host address a Pod reaches the host at, for a test that is itself a
  server the cluster calls (`happy_path`'s fake forge, the Forgejo adapter's
  capture listener, the results listener of the executor suite). A listener on
  the host is asked for from a busybox Pod; the first of
  `host.docker.internal`, the kind network's gateway and `host.lima.internal`
  that answers wins. On macOS the gateway is the VM's, not the host's;
- the namespace step Pods run in. The release keeps the chart's default,
  `scarab-steps` (`<release namespace>-steps`), and `read_step_ns` reads it
  from the server's ConfigMap (`SCARAB_NAMESPACE`) for the e2e and chaos
  harnesses (`SCARAB_E2E_STEP_NAMESPACE`, `SCARAB_CHAOS_STEP_NAMESPACE`).
  `happy_path` checks that its step Pod is there and not in `scarab`. kind's
  network plugin enforces NetworkPolicy, and `up.sh` checks that it does.

At the start and before each pass, `e2e.sh` deletes finished step Pods
(`clear_finished_step_pods` in `lib.sh`, git-bug b152f93). A finished Pod keeps
its address in its status, and kind gives the address out again. kind's network
plugin, kindnetd, looks a Pod up by its address and prefers a running one.
While the new Pod is still Pending, as the Argo CD plugin's is during its
isolation check, kindnetd can pick the finished Pod and apply that one's
policies, so the check finds the network open and the plugin does not start.
kind v0.32.0 and v0.33.0 have the fault. kube-network-policies v1.1.3 and
v1.2.0 have the fix, and kindnetd took v1.2.0 on 2026-12-23; once a kind node
image has that kindnetd, the function can go.

A finished Pod is deleted only when the database of one of the five modes says
its Run has ended:

- A Pod of a live Run stays, also one of a mode that is switched off: when that
  mode comes back, its server reads the Pod to learn how the Step ended.
- A Pod whose Run is in none of the databases stays. When a query fails, nothing
  is deleted and the recipe prints a warning.
- A Run of another mode must have ended an hour ago, as for the server's own
  sweep, which asks only the database of the mode that is on.
- Once a pass has failed, every Failed Pod stays for `kubectl describe`.

The namespace `scarab-kube-tests` is the exception. The cluster suites make step
Pods there for Runs that no database holds, and nothing else uses it, so every
finished one goes at the same moments, a Failed one only while no pass has
failed.

This makes the fault less likely and does not rule it out. A Pod that finishes
during a pass can still share its address with a plugin Pod of the same pass,
and so can a finished Pod that stays, such as one of a live Run in another mode.
If a test that needs network policies fails, look for
the address of its Pod among the finished ones, and before a rerun save the
kindnetd log and the node's `nft list ruleset`.

`crash_resume` kills the server with SIGKILL from the kind node's PID
namespace (`crictl inspect` gives the container's PID on the node), so the
kubelet restarts the container in the same Pod.

Around the passes, the `depot-authz` gate reads the Depot's count of blob reads
outside the reading Step's token (`crates/scarab-e2e/tests/depot_authz.rs`). It
fails and names the Run, the Step and the blob when the suite added one, and
then makes one such read itself, which the Depot must count. A filter skips the
gate, except one that is part of its name (`just test e2e depot-authz` runs it
alone); `just test chaos` makes the same check after each scenario, over every
Depot Pod.

## `just test chaos`

`just test chaos` (`chaos.sh`) runs ADR-0077's fault scenarios on this release,
at two server replicas and two Depot replicas:

- rank 1, `mid-drain` and `mid-feed`: one Depot Pod deleted with grace 0 while a
  workspace drain is in flight, then while a fetcher pulls a Step's inputs;
- rank 2, `two-replicas` and `kill-server`: no fault, then the server replica
  that holds a launch claim SIGKILLed while its drain is in flight;
- rank 2 for log storage, `kill-tailer` (git-bug dbb1d7c): the server replica
  that holds a step's tail lease (it reads the step's log and stores it)
  SIGKILLed while the step prints 150 numbered lines, one a second, every
  tenth with a secret of Environment `chaos-logs`. The peer, or the restarted
  container, takes the lease over. Its Runs are dispatched from the Forgejo
  repo `scarab-admin/chaos-cache` (a secret needs an Environment, and an
  Environment a Project); the harness creates the Environment and stores a
  secret drawn from the seed there. It checks LG1 to LG3 below;
- rank 3, `pg-servers` and `pg-depot`: while a producer's drain is in flight,
  toxiproxy drops every byte between Postgres and the servers, or Postgres and
  the Depot, for 45 s, then closes those connections and lets new ones
  through. No server or Depot may restart;
- rank 4, `stop-leader`: the scheduler leader SIGSTOPped past its 30 s lease
  until a peer takes over, then SIGCONTed;
- `pause-node` (not an ADR-0077 rank): the whole kind node `docker pause`d
  while a producer's drain is owed, for longer than the 30 s lease TTL and
  claim window and shorter than the Pod's grace period, then `docker
  unpause`d. This is a host suspend: the kubelet, the egress mid-drain and
  both servers freeze together, and the wall clock jumps on the resume. Every
  Run must still succeed.

Server signals are sent from the kind node, because the server is PID 1 in its
container. The `scarab-chaos` binary (`crates/scarab-chaos`) fires the fault and
then checks the invariants.

```sh
just test chaos             # all ten scenarios, seed 1
just test chaos rank2       # one rank
just test chaos mid-feed 7  # one scenario, another seed
just test chaos rank3       # about 6 minutes
just test chaos pause-node  # about 8-10 minutes
just test chaos replay deploy/kind/.chaos/<dir>/scenario.json
```

What it does, in order:

1. Switches the release to chaos mode (`up.sh chaos`). The switch is refused
   while step Pods of the current mode run, and it deletes the Depot's PVCs:
   a warm cache filled from another bucket would serve reads the chaos bucket
   cannot back, and hide the faults this looks for. Chaos mode uses its own
   database and bucket on the same Postgres and MinIO, reached through
   toxiproxy (`toxiproxy.yaml`), with `replicaCount: 2`,
   `workspace.replicaCount: 2` and plugins off.
2. Submits three chained Runs at once. Each producer writes 64 files of 2 MiB
   of random bytes and their SHA-256 list into `/workspace`; each consumer
   inherits the workspace and checks every file against the list.
3. Watches the step Pods in the step namespace and the Depot Pods in the
   release namespace (kube watches, one JSONL line per change)
   until the planned Run's Pod shows the trigger, waits the planned delay, and
   deletes the planned Depot replica with `gracePeriodSeconds: 0`:
   - mid-drain: the producer's `step` container exited 0, its egress helper
     still runs, and the Pod has no `scarab.io/workspace-root` annotation
     (the drain record) yet;
   - mid-feed: the consumer's `scarab-workspace-init` fetcher is running.
4. Waits until every Run is terminal or the quiesce bound runs out: the
   lease TTL (30 s) + the workload's time (300 s) + the drain escalation
   (300 s), counted from the fault. Then waits, up to 45 s, until no Pod of
   the Runs runs or is being deleted, no Secret of a Pod that is gone, no
   Service and no NetworkPolicy is left, and no Step or launch or teardown
   message is open; for `stop-leader` this must hold for 5 s. A pack that a
   recorded drain has not committed yet is waited for until it is past I10's
   60 s, at most 75 s in all. A wait that runs out is a note in
   `scenario.json`, and the checker judges what is left.
5. Runs the checker and prints one line per invariant and a `VERDICT` line.
6. Cancels, through the API, every Run the chaos database still holds
   non-terminal (one the quiesce bound gave up on would otherwise resume
   beside the next session's workload; a scenario refuses to start while one
   is left). Then switches the release back to the mode that was active
   before (dev or dogfood; from e2e it goes to dev, as `just stack reload`
   does) and runs `just stack demo` there. When `up.sh chaos`
   refused or the build failed, the release was never switched: nothing is
   deleted or switched, and the recipe only exits.

The seed picks the target Run, the delay (2-10 s after the trigger for a
drain, 0-2 s for a feed) and the replica. Each scenario run writes a
directory under `deploy/kind/.chaos/` (gitignored; `SCARAB_CHAOS_DIR` moves
it):

| File | What |
|---|---|
| `scenario.json` | seed, plan, workload, quiesce bound, Run IDs, the fault with its trigger, its time and where it landed (`mid-drain`, `mid-feed`, `before-window`, `after-window`) |
| `pods.jsonl` | every change to a step Pod or a Depot Pod during the run |
| `verdict.json` | the checker's findings and, per green Attempt, the objects and bytes it read back |
| `release-log.txt` | server and Depot log lines that name a step Pod of the scenario's Runs, the fault's target or the replica it hit; written for every scenario |
| `fetcher-log.txt` | mid-feed only: the target fetcher's own log |
| `cache-log.txt` | the Cache probe's `cache restore` lines, one per cached Step Pod |

Each scenario but the two of rank 3 also runs a Cache probe beside its workload: a seed Run, waited
for before the workload, whose cached Step saves a Cache, and a probe Run,
submitted with the workload, whose cached Step restores it from the Cache's
home Depot replica. A Cache needs a Project, so the probe's pipeline is written
to the Forgejo repo `scarab-admin/chaos-cache`, which is bound (without a
webhook) through a fresh connection in the chaos database and dispatched
through the API. The verdict prints the hits, the misses and the restores from
a home replica. These lines are information only: a Cache miss is correct, so
it never fails or narrows a verdict, and the probe's Runs are not counted by
the invariants. A replay writes the recorded pipeline again with a new salt,
so its seed starts cold too.

A replay reads `scenario.json` and fires the same plan (target Run, delay,
replica) without drawing from the seed again. Timing still varies, so a replay
reproduces the class of the fault (where it landed), not the exact
interleaving.

The checker reads the chaos database and the bucket through port-forwards
straight to Postgres and MinIO, not through toxiproxy, and the kube API. It
does not take the API's or a Step's word for success:

| Id | Invariant (ADR-0077 §2) |
|---|---|
| I1a | at most one Pod UID per Attempt |
| I1b | Attempt N+1's step container starts after N's ended, or after N was journalled finished or superseded |
| I1c | per Step at most one succeeded Attempt, one `AttemptStarted` and one `AttemptFinished` per Attempt, and a Succeeded Step's evidence Attempt is that one |
| T1 | exactly one terminal `RunTransitioned` per Run, matching `runs.status` |
| I3 | every scenario Run terminal within the quiesce bound; none left with `creating = TRUE` |
| I4 | every green Attempt's snapshot closure is in committed packs; every tree and blob range is read from the bucket and hashed against its address; a member in another fence's pack needs a `depot_fence_borrows` edge |
| I8 | after quiesce, no Pod of a scenario Run is pending or running, and no per-Pod workspace Secret outlives its Pod |
| I10 | no uncommitted pack row older than 60 s for a fence that has a drain record; every committed pack's object exists at its recorded size |
| W1 | the workload's outcome (not an ADR-0077 §2 invariant): every scenario Run ends `succeeded`, and every green Attempt has an output snapshot |
| N1 | `pause-node` only: no Attempt finished with a lost-node cause ("workspace snapshot lost", "egress sidecar died"); any other failed Attempt is a warning |
| D1 | `two-replicas` only (git-bug 068cc0b): no two different server replicas drained the same scenario Pod over overlapping time. Each drain's interval comes from the replica's `ws-timing` line with `leg: drain` in `release-log.txt` (end = its timestamp, start = end − `total_ms`); a re-drive by another replica after the first drain ended passes. A drain that failed logs no `ws-timing` line. "drain helper exited 12 with no record posted" means a record POST failed (the Depot's `drain_state_incomplete` 422 at two Depot replicas, for one) and is printed as info |
| P1 | rank 3 only: no server or Depot container restarted, no server answered `/livez` with 503 during the cut, every server was ready and the scheduler lease renewed within 60 s of the cut's end, and no Depot Pod went unready |
| LG1 | `kill-tailer` only: the counting step's log, in its current part (the rows after its newest `source_restarted` marker), is every line once, whole and in order, or the stream ends in an `incomplete` or `not_stored` marker |
| LG2 | `kill-tailer` only: every stream's rows have `seq` 0..n with no gap, each row starts where the one before it ends, and each body has the row's length and digest |
| LG3 | `kill-tailer` only: the secret is in no object under `logs/<run>/` in the bucket, objects no row points at included, and not in `GET /v1/runs/{id}/logs`; a whole log has the placeholder `***` on each secret line |
| C1 | the Cache probe (git-bug 12e2f6b): when the probe's seed Run succeeded and no fault hit the Cache's home Depot replica, every restore of the probe Run is a hit from that home. Otherwise it is printed `not exercised` with the reason, and it has no minimum |

W1 is separate from the ADR's I-numbers because I3 and I4 as written there
accept a dead-lettered Run and a green Attempt with no snapshot. The workload
is built so that every Run succeeds: a Run that ends failed or dead-lettered
(git-bug e140121, a Depot outage that dead-letters Runs) fails W1 with its
Run id and status.

Completed step Pods stay in the step namespace on main, so I8 counts a Pod in
phase Succeeded or Failed as torn down. An uncommitted pack row of a fence
with no drain record (an abandoned drain) is reported as a warning: the pack
reclaimer removes it later (git-bug ad79c90). ADR-0077's I2, I5, I6, I7, I9
and I11 are not part of rank 1 and are not checked here.

A scenario whose fault did not test what it names is INCONCLUSIVE, not PASS:
no fault fired (the trigger never held, or every Run ended first), the fault
landed `before-window` or `after-window`, or the trigger condition no longer
held when it fired. So is one where an invariant looked at less than the
workload produces: T1 and I3 one per Run, I1a, I1c and I4 one per Attempt
(two per Run). An invariant that looked at nothing prints `not exercised`, not
`ok`. I1b compares a Step's consecutive Attempts, and a Depot fault causes no
retry, so rank 1 never exercises it; it is printed as such and not counted.

`kill-tailer` is INCONCLUSIVE when the kill hit a replica other than the
tail lease's owner (the owner kept renewing its leases after the kill), when
the target stream's output rows carry one writer term (nothing was stored
after the kill by a new writer), when no counting log was stored whole (all
markers), when no stored line carries the placeholder (the secret was never
printed, so LG3 could not have found it), or when LG1 or LG3 looked at fewer
logs or Runs than the workload has. It runs in no CI workflow: run it on a
machine with the kind stack and keep its `scenario.json` and `verdict.json`.

Rank 3's 45 s are past the 30 s lease TTL, claim window and wait for a
database connection, and short of what ends a server or a drain: a driver
counts as stalled after 60 s, `/livez` answers 503 after 90 s and a drain is
given up after 300 s. The servers and the Depot each reach Postgres through a
toxiproxy proxy of their own, so one is cut and the other is not. The harness
asks each server for `/livez` every 5 s of the cut, through the API server:
in chaos mode the kubelet restarts a server only after 120 s of failures, so
the cut is too short for a failing `/livez` to show as a restart. An answer
that does not come, or that the API server gives for a Pod it cannot reach, is
a note in `scenario.json`. A scenario
is INCONCLUSIVE when the cut began outside the drain window, when a query
through the cut proxy got an answer, when the cut was shorter than planned,
or when a cut server still renewed the scheduler lease. It ends with exit 2 when
toxiproxy does not report the cut, or when a connection opened before the cut
is still open after it. toxiproxy is cleared when any scenario starts, on every
return, on SIGINT and SIGTERM, and when `chaos.sh` exits.

N1 exists because the executor's lost-node verdict is an Infra failure that
the engine retries: the Run can still end `succeeded` on a second Attempt and
pass W1. `pause-node` pauses the node for min(grace − 120 s, 240 s), from the
target Pod's recorded `terminationGracePeriodSeconds`. The producer is a
workspace Pod with a grace of 600 s, so the pause is 240 s, and a scenario
takes about 8-10 minutes. A freeze longer than the grace is not survivable by
design: on the resume the kubelet SIGKILLs the egress sidecar and the Runs
dead-letter (git-bug 070d042, closed as not a bug), so the scenario stays
short of it. A scenario file that planned more than 240 s is refused. Its
trigger and window are `mid-drain`'s, with a delay of 0 to 2 s. It is
INCONCLUSIVE when the pause landed outside the drain window, when docker did
not report the node paused, when it did not outlast the 30 s lease TTL and
claim window, or when it reached the Pod's grace. The
harness unpauses the node on every path it controls (a guard on every
return, and a SIGINT or SIGTERM handler), and `chaos.sh` unpauses a paused
node when it starts and first thing when it exits. If chaos.sh itself is
killed (SIGKILL), `just stack up` and `just stack down` find the node paused
and unpause it, and say so. Its port-forwards are
kept open by a loop that restarts each one when it exits, and that ends once
chaos.sh is gone; after the unpause
the harness ends each (their PIDs are in `deploy/kind/.state/forward-*.pid`),
the loop re-opens it on the same port, and the harness waits until Postgres
and the kube API answer before it goes on. Its Pod watch re-lists when a list
takes over 30 s or the watch is quiet for 270 s.

Before the workload starts, the binary waits for the scenario's topology:
as many ready server Pods and Depot Pods as the scenario file records. A
replay of a 2+2 file on a release at another scale fails there (exit 2).

`just test chaos` exits 0 when every verdict passed, 1 when one failed (a finding:
keep the scenario file and replay it), 2 when a scenario could not run, and 3
when none failed but one was inconclusive (rerun it, or try another seed).
It also samples the kind node's memory every 5 s into
`deploy/kind/.chaos/memory-<time>.log` and prints the peak.

Measured on 2026-11-01 (colima 2 vCPU / 4 GiB): the kind node used 1.46 GiB
at 2+2 before the workload (Postgres, MinIO, Forgejo and toxiproxy included)
and 1.72 to 1.91 GiB at the peak with the step Pods running. One scenario
takes 3 to 5 minutes; `just test chaos` with both and the two mode switches took
about 9. With two server replicas, the drain of one Pod is driven from
both: one replica's drain helper often exits 12 (its record POST failed) and
the other replica's re-drive posts the record, with or without a fault.

## `just test api`

`just test api [seed]` (`api-test.sh`) tests the API from `openapi.json` with
[Schemathesis](https://schemathesis.io) 4.36.2. CI runs it on Tuesdays and by
hand (`.github/workflows/api-test.yml`), and not on pull requests. It empties
the database `scarab_api` and the bucket `scarab-api`, fills them
(`crates/scarab-e2e/tests/api_seed.rs`), and then:

1. **The sweep** calls every operation that needs a credential with none, with an
   invalid token, an expired one and a revoked one. Each call must get a 401. It
   then calls every write, and every read that is for admins, as a Reader, who
   must get a 403. A 404 or a 400 is a finding: it does not show that the role
   was checked. An unsigned webhook must get a 4xx.
2. **The callers.** Schemathesis sends requests made from `openapi.json` as
   nobody (to the public operations), as a Reader and as an Admin. Login is on,
   and a token cannot confirm with a passkey. A Reader who gets a 2xx from a
   write is a finding, unless the plan marks the operation `own`. So is an
   answer with something of the other org, `api-b`, in which nobody has a role.
3. **`deep` and `last`** run with no login, where a request gets past the access
   rules. `last` has the operations that take access or data away, so nothing
   runs after them.

An operation marked `must` has to answer a 2xx, or the run is red. A read has to
as each caller who may read it, and a write in `deep` or `last`. Without this a
run in which a caller is refused everything would pass. `answered.txt` in the
report lists the operations that answered no 2xx in any stage: what they do past
their refusals was not tested. Most need plugins, a passkey or a signed-in person.

There is no Owner among the callers. An owner of the install is a person who is
signed in, and no API token has that role.

In all of them a 500, a status the document does not name, and a body it does
not describe are findings.

The plan is `api-test/operations.txt`: one line for each operation. A Rust test,
`every_operation_has_a_class_in_the_api_test_plan`, fails on a new route that
has none, and on an operation without a credential in `openapi.json` that is not
marked `public` in the plan. An operation that answers a credential belongs to the class `sweep`,
which Schemathesis does not call.

**Nothing leaves the cluster.** A generated request can carry an address, and the
server would call it. So the server and the Depot of api mode start under a
NetworkPolicy (`api-egress.yaml`): they reach Postgres, MinIO, Forgejo, each
other, the cluster's DNS and the API server. Forgejo reaches the server and the
DNS, and the test's Pod reaches the server alone. Before the first request, and
after each restart of the server, the recipe proves it with a listener on your
machine: the test's Pod reached it before it had its policy, and now no Pod may.
If it cannot prove that, it exits 2. It looks for a replaced Pod after each
stage too. A name in a request is still looked up, so the DNS of your machine
may see one. The server runs with `scarab.role: api`, so a Run that a request
creates stays queued.

**One at a time.** `just test api` and `just stack up` hold a lock
(`.state/stack.lock`), and the second one stops with an error. The kernel frees
it when the process is gone, so there is nothing to delete after a kill. If a
run is killed, the next `just stack up` or `just test api` first removes the
test's Pod, then stops the server and the Depot, and only then removes their
policy.

**Time.** Each stage has a limit: 45 minutes in all. A stage that reaches it
writes its report and makes the run exit 2. The job has 100 minutes, and the
tokens last three hours.

**The report** is in `target/api-test`: for each stage the output, with the
requests that failed, and a JSON file with the verdict, and the server's
warnings and errors. It is
searched for the tokens of the run and for other credentials first. With one in
it, the report is deleted, the files are named and the recipe exits 2.

**Exit codes**: 0 no new failure; 1 a finding; 2 the API was not tested, or not
all of it, or the report held a credential. The same seed makes the same
requests, apart from the ids in the data, which are new each time.

**To accept a failure**, run `SCARAB_API_RECORD=1 just test api`, which writes
`target/api-test/known-failures.json` with the failures of this run added. That
run can still exit 1, as they were new to it. Copy the entries you accept to `api-test/known-failures.json`, and give each a
`reason` and a day it `expires`: at most 90 days ahead, or 30 for a 5xx. The
recipe does not start when the file is missing or an entry lacks one of them.
After its day an entry no longer hides the failure.

At the end the recipe removes the namespace `scarab-api-test` and the login
provider's Secret. The server of api mode keeps running under its policy.
`just stack up` starts dev mode again, and removes the policy.

## Forgejo

Forgejo runs in every mode, like Postgres and MinIO, so the Forgejo adapter is
checked against a real Forgejo (`data.forgejo.org/forgejo/forgejo:16.0.1`) and not
only against the shapes we believed it sends (git-bug 3863d5e: a hook created
with no `config.secret` shipped once). The server and step Pods reach it at
`http://scarab-forgejo.scarab.svc.cluster.local:3000`; the tests through a
port-forward. Two settings in `forgejo.yaml` are required:
`webhook.ALLOWED_HOST_LIST=*` (by default Forgejo refuses to deliver to
private addresses, and the tier would pass without testing ingest) and
`security.INSTALL_LOCK=true`.

`forgejo.sh` seeds it on every `up.sh`: an admin user (`scarab-admin`, a random
password in `.state/forgejo-admin-password`), a fresh API token (the earlier
`scarab-kind-*` tokens are revoked first), the working repos with a
`.scarab/ci.yaml` (a seed file whose content changed is updated in place), 55 filler repos (more than the adapter's page
size of 50, so the pick-list must page), an org repo reached by a team member
and a collaborator (with a Pipeline for the case where that collaborator, who
may only read, opens a pull request by a push to `refs/for/main`), the private repos of the forge_token cases, and `acme/verify-ui`, with the
pipelines of the browser and MCP cases. It writes
`.state/forgejo.env` (mode 600), the `SCARAB_TEST_FORGEJO_*` values the tests
read. Its hooks are stamped with `.state/forgejo-webhook-secret`, which the
release gets as `secrets.forgejoWebhookSecret`.

In e2e mode, `up.sh` also puts TLS in front of Forgejo (`forgejo-tls.yaml`: an
nginx that ends the TLS and passes the bytes on) and sets Forgejo's `ROOT_URL`
to `https://scarab-forgejo-tls.scarab.svc.cluster.local`. The forge_token cases
need an https clone URL that the server Pod and the step Pods both reach, over
TLS the clone image trusts. `up.sh` makes a CA and a certificate once, in
`.state/forgejo-tls`, and gives the CA to the server (`SSL_CERT_FILE`) and to
every step Pod (`GIT_SSL_CAPATH`, through the placement baseline). Nothing of it
is reachable from outside the cluster. The other modes delete it.

In e2e mode the release's `publicUrl` is the server's Service, where
Forgejo delivers hooks.

## Libraries and plugins

Nothing is installed in a new org, so the stack installs what its pipelines
and tests use through the same calls an org admin makes, from the in-cluster
Forgejo. No install reads github.com, and nothing has to be committed or
pushed first.

- `forgejo.sh` (every mode) seeds `<owner>/scarab-libs` for the Forgejo admin
  (`scarab-admin`), for `SCARAB_DEV_ORG` (default `thulasi-ram`) and for
  `PLUGIN_VERIFY_ORG` (default `acme`): `clone.yaml` and `build.yaml` (the
  pinned copies, `scripts/pin_libraries.sh`), `notify.yaml` (`.scarab/lib/notify.yaml`)
  and `argocd/manifest.json`
  (`plugins/argocd-manifest.json`, the pinned commit's copy). An org reads a private source
  only through its own connection and only from its own repositories, so each
  org gets its own copy, owned by a Forgejo user of the org's name.
- `libs.sh install <org>` makes a Forgejo connection for the org (replacing
  one an earlier run left: `forgejo.sh` revokes the previous token), fetches
  `scarab-forgejo.scarab.svc.cluster.local/<org>/scarab-libs//clone.yaml@<commit>`
  through it, installs it as `lib:scarab-ci::source::clone` (named in the
  request: the default would be `<org>::scarab-libs::clone`), and trusts that
  source with forge credentials through `/library-trust`, so its Step receives
  the connection's token. It installs `build.yaml` the same way as
  `lib:scarab-ci::image::build` and trusts that source for the build
  sandbox, so its build Step may run rootless BuildKit, and with the registry
  credential, so its push Step launches as a trusted one does. No pipeline of
  the stack pushes, so its push Step exits without pushing; without that
  trust it would run with no credential and exit the same way. The build
  library is not trusted with forge credentials, and the install gives it no
  cloud identity. Both Steps pull the images
  the library pins by digest (BuildKit from Docker Hub, `scarab-ci/image-push` from ghcr.io).
  `just stack up` runs it for `SCARAB_DEV_ORG`; `just test e2e` runs it for
  `scarab-admin`, the org of the forge_token cases.
- The forgejo-onboarding case installs `notify.yaml` from the same repository
  through its own connection; `plugin-verify.sh` reads `argocd/manifest.json`
  from `acme/scarab-libs` (`libs.sh connection acme`), and `signed-in.sh` reads
  `mcp/manifest.json` and `mcp-without-run-read/manifest.json` there.

Dogfood mode installs the clone and build libraries from github.com by hand
(steps 3 to 5 of its checklist above), as a real install against GitHub
does. Chaos mode installs nothing.

## CI

`.github/workflows/e2e.yml` runs `just test e2e` on PRs labelled `ci:full` and
weekly, so CI creates the same cluster with the same `up.sh`. On a PR it runs the
three parts as the jobs `e2e-a`, `e2e-b` and `e2e-c`, each in its own cluster. Each
hands on the names of the passes that passed and how many tests ran in each, and
the last job, `e2e`, fails unless every part ended with `success` and together
they ran the table: each pass once, each gate in every part, none without a test
(`scripts/e2e_parts.py`). The weekly run, and one started by hand, is the job
`e2e-whole`, every pass in one cluster: restore
then copies what the other passes left, and crash_resume restarts a server with
the history of the whole run. A PR without the
label runs `ci.yml` only (the workspace suite, no cluster). The runner gets
pinned kind, kubectl, Helm 4 and zig from `.github/actions/kind-tools`, and
`cargo-zigbuild`. With `cargo-zigbuild` installed, `up.sh` builds for
`x86_64-unknown-linux-gnu.2.36` there too: a plain `cargo build` on
ubuntu-latest links a newer glibc than the runtime image's (bookworm, 2.36).
`.github/workflows/e2e-cache.yml` compiles the same dependencies on main
(`e2e-build.sh`, no cluster) when their cache entry is missing, and the e2e jobs
only read that entry.
On a Linux runner the kind network's gateway is a host address, so the
Pod-side probe in `test-env.sh` finds it.

## Settings

| Variable | Default | Effect |
|---|---|---|
| `SCARAB_KIND_PROFILE` | `dev` | cargo profile for the binaries (`release` for a faster drain, slower build) |
| `SCARAB_KIND_SKIP_BUILD` | `0` | `1` uses the binaries already in `.mount/bin` |
| `SCARAB_KIND_BUILD_ONLY` | `0` | `1` builds and stages the server, wsfetch and credential-server, then stops: no image, no cluster |
| `SCARAB_KIND_SKIP_UI` | `0` | `1` builds no web UI and stages none; the server runs API-only and the web-ui pass fails |
| `SCARAB_KIND_FORCE_SWITCH` | `0` | `1` switches modes while step Pods are running (their Attempts fail on resume) |
| `SCARAB_KIND_RECREATE` | `0` | `1` deletes and recreates a `scarab-dev` cluster that does not fit (its data goes with it) |
| `SCARAB_DEV_ORG` | `thulasi-ram` | org whose `production` Environment dev mode seeds |
| `SCARAB_DOGFOOD_ENV` | `~/.config/scarab/dogfood.env` | the dogfood env file |
| `SCARAB_KIND_EXTRA_VALUES` | none | one more Helm values file, applied last; not remembered by `just stack reload` |
| `SCARAB_CHAOS_DIR` | `deploy/kind/.chaos` | where `just test chaos` writes scenario files, Pod records and verdicts |
