# scarab Helm chart

Deploys **scarab-server** (one binary, selectable roles) onto Kubernetes,
with the RBAC it needs to launch one Pod per step in the step namespace
(`<release namespace>-steps` by default).

## Prerequisites

- Kubernetes 1.25+; 1.30+ for the step Pod admission policy
- A Postgres database (the durable outbox / coordination bus). Without it the
  server runs API-only.
- An S3-compatible object store for logs/artifacts (AWS S3 or in-cluster MinIO)
  for production; a local dir fallback exists for dev.
- The image published by `.github/workflows/image.yml`
  (`ghcr.io/thulasi-ram/scarab-server`).

## Install

Every `v*` tag publishes this chart to `oci://ghcr.io/thulasi-ram/charts/scarab`
at the same version as the images (`.github/workflows/image.yml`, `chart` job),
so a released chart's default `image.tag` (its `appVersion`) always exists:

```sh
helm upgrade --install scarab oci://ghcr.io/thulasi-ram/charts/scarab \
  --version 0.37.0 --namespace scarab --create-namespace -f values.yaml
```

The images and the chart are signed by that workflow. The installation docs
have the commands that check them, and say how to pin the four images by digest:
[Verify a release](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#verify-a-release).

From a checkout, point at the directory instead (and pin `image.tag`, because the
in-tree `appVersion` may be ahead of the last release):

```sh
helm upgrade --install scarab deploy/helm/scarab \
  --namespace scarab --create-namespace \
  --set image.tag=edge \
  --set secrets.databaseUrl='postgres://scarab:scarab@postgres.scarab.svc:5432/scarab' \
  --set scarab.s3.bucket=scarab-logs \
  --set scarab.s3.endpoint=http://minio.scarab.svc:9000 \
  --set secrets.s3AccessKey=scarab \
  --set secrets.s3SecretKey=scarabsecret
```

For production, keep credentials out of `--set`: create a Secret whose keys are
the `SCARAB_*` env var names and reference it with `secrets.existingSecret`.

```sh
kubectl -n scarab create secret generic scarab-env \
  --from-literal=SCARAB_DATABASE_URL=... \
  --from-literal=SCARAB_S3_ACCESS_KEY=... \
  --from-literal=SCARAB_S3_SECRET_KEY=... \
  --from-literal=SCARAB_MASTER_KEY="$(head -c 32 /dev/urandom | base64)"

helm upgrade --install scarab deploy/helm/scarab -n scarab \
  --set secrets.existingSecret=scarab-env --set scarab.s3.bucket=scarab-logs
```

The server gets every key of that Secret. The Data Depot gets only the keys it
reads: `SCARAB_DATABASE_URL`, `SCARAB_WORKSPACE_TOKEN_SECRET`, the
`SCARAB_S3_*` ones, `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`,
`AWS_SESSION_TOKEN` and the `PG*` ones its Postgres client knows
(listed at `workspace.extraSecretKeys` in `values.yaml`). If its AWS client
needs another key of the Secret, name it there.

On EKS you can drop the S3 keys: leave `SCARAB_S3_ACCESS_KEY` /
`SCARAB_S3_SECRET_KEY` unset and Scarab uses AWS's ambient credential chain
(IRSA, Pod Identity, instance role). Annotate both ServiceAccounts with the
role, because the server and the workspace StatefulSet both reach the bucket:
`serviceAccount.annotations` and `workspace.serviceAccount.annotations`, e.g.
`eks.amazonaws.com/role-arn: arn:aws:iam::<acct>:role/scarab`. Step Pods run
under neither ServiceAccount, so they do not inherit the role.

## Master keys and value ledgers

Every replica must use the same master keys. `SCARAB_MASTER_KEYS` is a
comma-separated list of base64 32-byte keys: the first encrypts, the rest only
decrypt (`SCARAB_MASTER_KEY` sets one key). Scarab encrypts stored secrets with
them, and each step's value ledger: the secret values a launch hands the step,
which the server redacts the step's log with. A replica that cannot decrypt a
step's ledger stores none of that step's log and leaves it to a replica that
can.

To rotate a key, add the new key after the active one on every replica and roll
them out, then move it to the front on every replica and roll them out again.
At boot each replica rewraps the stored secrets under the active key. A ledger
generation cannot be rewrapped (its encryption is bound to its step and
generation), so it stays under the key it was sealed with until the ledger is
deleted. Remove the old key only when `scarab_secrets_rows_under_nonactive_key`
reads 0 on every replica. The metric counts the stored secrets and the ledger
generations still under a key that is not the active one, as of the replica's
boot, so restart the replicas to read it again. It reaches 0 at most 24.5 hours
after the key stopped being active, the longest a ledger lives. Removing the key
earlier stops the logs of running steps from being stored, and a re-drive of
such a step fails.

One replica revokes forge tokens and deletes ledgers: the one that holds the
lease `ledger-sweep`, every 30 seconds, in a task of its own beside the
scheduler. It waits at most 20 seconds for one step's revocations; a failed
revocation is tried again after 1 minute, doubling to an hour, and a ledger is
deleted anyway 24.5 hours after its first generation once its step is not
running.

## Login (`scarab.oauth`, ADR-0049)

Scarab authenticates operators against a **forge-agnostic OAuth/OIDC provider**:
the endpoints are explicit values, so GitHub, Forgejo and any OIDC issuer are the
same code path. Without one the server has no authenticator and **refuses to
start** (ADR-0048). The only other way to start it is `scarab.devInsecure`, where
every caller is a synthetic Owner.

The four endpoints and ids are chart values. The **client secret never is**: it
comes by reference from a Secret you manage out-of-band, like the App PEM below:

```sh
kubectl -n scarab create secret generic scarab-oauth \
  --from-literal=oauth-client-secret=<client secret>

helm upgrade --install scarab deploy/helm/scarab -n scarab \
  --set scarab.oauth.clientId=Iv1.0123456789abcdef \
  --set scarab.oauth.authorizeUrl=https://github.com/login/oauth/authorize \
  --set scarab.oauth.tokenUrl=https://github.com/login/oauth/access_token \
  --set scarab.oauth.userinfoUrl=https://api.github.com/user \
  --set scarab.oauth.scopes='read:user' \
  --set 'scarab.oauth.owners={alice,bob}' \
  --set secrets.oauthClientSecret.name=scarab-oauth
```

That renders `SCARAB_OAUTH_CLIENT_ID` / `_AUTHORIZE_URL` / `_TOKEN_URL` /
`_USERINFO_URL` (+ optional `_SCOPES`, `_OWNERS` comma-joined) into the ConfigMap,
and injects `SCARAB_OAUTH_CLIENT_SECRET` into the container with a `secretKeyRef`.
For a Forgejo host the same four point at `/login/oauth/authorize`,
`/login/oauth/access_token` and `/api/v1/user` on your instance.

`scarab.oauth.owners` are the provider subjects granted **Owner** at login
(a bootstrap measure until scoped RBAC, ADR-0049 C2). What everyone else can read is
`scarab.oauth.signInReads`: `roles` (nothing until somebody gives them a role, the default)
or `everyone` (every org).
An empty owners list means nobody can administer the install, and the
chart warns about this on install. An entry matches the subject **or** a verified email claim.
An entry that is a login goes to the first person who signs in with it: have the person sign in
first, then add the entry. At start the server logs a warning for each entry nobody has signed in
as. Someone taken off the list loses the role as soon as the servers run with the new list, also in a
session they have open. Someone added to it signs in again to get it.

`scarab.tokens.maxDays` (1 to 365, default 365) is the most days a new API token, a service account's
token or a connected app lasts, and `scarab.sessions.maxHours` (1 to 24, default 24) how long a new session
does. Tokens and sessions that exist keep their expiry.

### Plain OAuth2 vs OIDC (`scarab.oauth.issuer`)

Leaving `scarab.oauth.issuer` empty is **plain OAuth2**: the provider returns no
`id_token` and the Principal comes from `userinfoUrl`. This is how GitHub and
Forgejo work, and it is the default.

Setting it turns on **OIDC mode**: the `id_token` is verified against that
issuer's discovery document and JWKS (`iss`, `aud`, `exp`, `nonce`, RS256) and
its claims become authoritative, with userinfo as fallback only when no
`id_token` comes back. Use it for Dex, Keycloak, or Google:

```bash
  --set scarab.oauth.issuer=https://dex.example.com \
  --set 'scarab.oauth.owners={alice@example.com}'
```

With an OIDC issuer, `sub` is typically an opaque per-client id, so prefer the
**verified email** in `owners`. An unverified email never grants Owner. Setting
`issuer` *without* the four endpoints is a render error, same as any other
partial provider.

### Several providers (`scarab.oauth.providers`, ADR-0069)

Each sign-in is pinned to a Scarab Principal by the provider's **immutable** user
id (OIDC `sub`, or GitHub/Forgejo's numeric `id`), never by the login, so a
recycled login cannot inherit someone's roles. The provider above keeps issuing
the same bare ids as before (`alice`), so upgrading changes no existing binding.
Set `scarab.oauth.forgeUrl` to the forge it signs into (`https://api.github.com`
for GitHub, the web host for Forgejo) so a forge-permission import resolves
through it.

Additional providers issue ids in their own namespace (`okta:ada@example.com`,
`forgejo:alice`) and share the one callback URL:

```yaml
scarab:
  oauth:
    owners: [alice, "okta:ada@example.com"]
    providers:
      - id: okta
        name: Okta
        clientId: 0oa1example
        authorizeUrl: https://acme.okta.com/oauth2/v1/authorize
        tokenUrl: https://acme.okta.com/oauth2/v1/token
        userinfoUrl: https://acme.okta.com/oauth2/v1/userinfo
        issuer: https://acme.okta.com
        scopes: openid profile email
        clientSecret: { name: okta-oauth, key: client-secret }
```

With more than one provider an owners email must be qualified as
`<provider>:<email>`. It is honoured only when that provider asserts the address
verified, so the weakest configured IdP cannot create an Owner. A bare email refuses boot.

#### Link-only providers

`login: false` on an entry (or `scarab.oauth.login: false` for the provider
above) makes it link-only. It is not on the sign-in page and a sign-in through
it is refused, but a signed-in person can link their account on it under
Account settings › Profile, and with `forgeUrl` set a push from that account
names them. Use it when people sign in through one IdP:

```yaml
scarab:
  oauth:
    owners: ["okta:ada@example.com"]
    providers:
      - id: okta
        # … as above
      - id: github
        name: GitHub
        clientId: Iv1.example
        authorizeUrl: https://github.com/login/oauth/authorize
        tokenUrl: https://github.com/login/oauth/access_token
        userinfoUrl: https://api.github.com/user
        forgeUrl: https://api.github.com
        login: false
        clientSecret: { name: github-oauth, key: client-secret }
```

The server refuses to boot when no provider has `login: true`, or when an
owners email is qualified by a link-only provider (`github:ada@example.com`).
To move an install whose GitHub provider signs people in today, and for what
happens to sessions and tokens already issued, see the docs page
*Policies › Linking a forge account without signing in with it*.

**A provider needs all five values or none.** The server refuses to boot on a partially configured
provider, so the chart refuses to render one: a missing endpoint, or a login
config with no reachable client secret, **fails `helm upgrade`** with the exact
value to set. If you already use `secrets.existingSecret`, you may supply
`SCARAB_OAUTH_CLIENT_SECRET` as a key of it and leave
`secrets.oauthClientSecret.name` empty.

**`devInsecure` cannot be combined with `scarab.oauth`.** Setting
`scarab.devInsecure=true` *and* `scarab.oauth.*` fails the render; neither
setting overrides the other. Dev-insecure mode would silently make every caller
an Owner again and disable the login you just configured. Pick one.

## The GitHub App credential (bootstrap-free)

In App mode (`scarab.githubAppId`) the credential a GitHub connection
authenticates with is the App's private-key PEM. It can be stored in Postgres at
the reserved `_forge` scope via `POST /v1/secrets` (ADR-0046), but that has a
bootstrap ordering problem for a cluster: the server must already be up to
accept the credential it needs, and the credential is lost with the database. So the
chart can also hand the PEM to the server **at boot**, which survives a database
recreate and needs no API call:

```sh
# GitOps-native: the PEM stays in a Secret you manage out-of-band
# (external-secrets / sealed-secrets / SOPS), mounted as a file.
kubectl -n scarab create secret generic scarab-github-app \
  --from-file=github-app.pem=./my-app.private-key.pem

helm upgrade --install scarab deploy/helm/scarab -n scarab \
  --set scarab.githubAppId=123456 \
  --set secrets.githubAppPemSecret.name=scarab-github-app
```

The chart projects that key read-only at `/etc/scarab/forge/<key>` and sets
`SCARAB_GITHUB_APP_PEM_FILE`; an unreadable path is a boot failure (ADR-0048),
never a silent downgrade. A boot-supplied PEM **overrides** the DB-stored
`_forge` credential for GitHub App-mode connections, so an absent one is expected
and not reported as degraded.

There are two other ways to supply it: `secrets.githubAppPem` (inline value,
rendered into the chart Secret as `SCARAB_GITHUB_APP_PEM`) and a
`SCARAB_GITHUB_APP_PEM` key in your own `secrets.existingSecret`. Inline wins
over the mounted file. Prefer the mounted file: no key material passes through
Helm values.

**This covers the credential only.** Which installations and repos exist is
separate durable state, registered by the App's `installation` /
`installation_repositories` webhook deliveries (or, for the local dogfood stack,
the signed synthetic `installation` event `just stack up dogfood` sends). A fresh database still needs one delivery.

## Cloud identities (`scarab.cloudIdentity`, ADR-0090)

A Step that asks for a cloud identity (`identities: [deploy-gcp]`) gets a short-lived credential
for it, signed by keys only this install holds. The cloud is given the public half once; nothing
is fetched from Scarab, so the server needs no public URL. What a cloud identity is, and how to
set one up on a cloud, is on the docs page "Cloud identities".

Write the keys with `scarab-server identity keygen`. It needs no database, and it refuses to
replace a file that exists: clouds trust these keys, and a new set means changing every cloud's
trust.

```sh
scarab-server identity keygen ./cloud-identity-keys --name prod
kubectl -n scarab create secret generic scarab-cloud-identity \
  --from-file=./cloud-identity-keys/token-key.pem \
  --from-file=./cloud-identity-keys/ca.pem \
  --from-file=./cloud-identity-keys/ca-key.pem
```

```yaml
scarab:
  cloudIdentity:
    issuer: https://scarab.example.com   # every token's `iss`; never fetched
    keysSecret: scarab-cloud-identity
```

The chart mounts the three files read-only into the server at `/etc/scarab/cloud-identity` and
sets `SCARAB_CLOUD_IDENTITY_ISSUER`, `_TOKEN_KEY_FILE`, `_CA_FILE` and `_CA_KEY_FILE`. Set both
values or neither: the chart refuses half, and so does the server. The issuer must start with
`https://` (GCP requires that form). The server reads the keys at boot and does not start when a
file is missing, a key is under 2048 bits, or the CA key is not the CA's.

A Step that reads a certificate identity's credential document through the credential server
gets that server as a sidecar in its Pod, listening on `127.0.0.1:29090`. Its image is
`scarab.credentialServerImage`, by default the server image's tag (`image.tag`, else the
chart's appVersion).

`scarab identity export --jwks` then prints the JWKS to give the cloud, and `--ca` the CA bundle.
To change keys without a gap, put the next key second in the file and give the cloud the new
JWKS, then move it first: the first key signs, and every key in the file is published.

The per-step OIDC token (`scarab.oidcIssuer`, `scarab.oidcPublicKeys`,
`scarab.oidcTokenMaxTtlSecs`) was removed in 0.18. The chart renders nothing for those values, and
the install notes name any that is still set. The CHANGELOG lists the upgrade steps.

## Declarative connections (`scarab.connections`, ADR-0060 part D)

A forge connection can be **declared in config** instead of created through the
UI. Config-declared connections are provisioned at boot, are **authoritative**,
and are read-only in the UI ("managed by configuration"). This is the only way to
onboard a Forgejo host, and its repos as Projects, without any API call.

```sh
kubectl -n scarab create secret generic scarab-forgejo \
  --from-literal=FORGEJO_CI_TOKEN=<token>

helm upgrade --install scarab deploy/helm/scarab -n scarab \
  --set secrets.existingSecret=scarab-forgejo \
  --set-json 'scarab.connections=[{"id":"forgejo-main","kind":"forgejo","org":"acme","base_url":"https://git.example.com","credential":{"env":"FORGEJO_CI_TOKEN"},"repos":["acme/widgets"]}]'
```

A connection serves one org, named by `org` or taken from the owner of its `repos`
when they all have one. Every repo in `repos` must be owned by that org, or the boot
fails.

The block is rendered verbatim into a mounted ConfigMap and
`SCARAB_CONNECTIONS_FILE` points at it, so the keys are the **server's** schema
(`base_url`, `secret_ref`: snake_case, not the chart's camelCase). An unknown key
fails the boot with an error instead of being ignored (ADR-0048).

**Each connection has exactly one owner.** A connection is owned by the config
*or* by the database. Declaring an id the database already owns (e.g. one a
GitHub `installation` delivery created) **refuses the boot** with an error,
rather than letting the two copies drift apart with nothing to decide between
them. Removing an entry hands ownership back to the UI. It never deletes the
connection, because each of its repo bindings is a Project, and deleting it would
disable those repositories.

To hand back the last ones, write `connections: []`. The default, `null`, renders
no file, and the server then changes nothing: the connections stay read-only and
its log names them. An upgrade whose values file was forgotten looks like that. A
connection whose token comes from `credential.env` or `credential.file` has no
token until the values are back.

**Credentials resolve by one path: env override, then Scarab's secret store.**
`credential: {env: VAR}` / `{file: PATH}` supply the material from the deployment
(missing or empty ⇒ boot failure); `credential: {secret_ref: HANDLE}` resolves the
`_forge`-scoped handle at use-time (unregistered ⇒ reported DEGRADED, since only
the running server can store it). `SCARAB_GITHUB_APP_PEM[_FILE]` above is the same
mechanism, applied kind-wide to GitHub App-mode connections.

A block that cannot be applied, because one of its connections clashes with the
database, writes nothing of itself, and the log names every clash.

## Environments and Policies (`scarab.orgSettings`, ADR-0101)

An org's Environments and Policies can be kept in the values instead of the UI.
The ones listed there are applied at the server's start, all or none, and are
read-only in the UI. The format, and what each field means, are in
[Org settings from the Helm chart](https://thulasi-ram.github.io/scarab-ci/usage/org-settings-from-helm/).

```yaml
scarab:
  orgSettings:
    - org: acme
      environments:
        - name: production
          eligibility: { projects: [web] }
          approvers: [{ kind: group, name: release-managers }]
          protection: { allowed_refs: [refs/heads/main] }
```

The block renders into a ConfigMap that the server mounts, and a change to it
restarts the server. `orgSettings: []` renders an empty list, which gives every
item back to the UI. The default, `null`, renders no file, and the server then
changes nothing: do not delete the key to give the last item back.

**The check before an upgrade.** With an entry in `scarab.orgSettings`, the chart has a
`pre-upgrade` hook Job, `<fullname>-config-check` (`scarab-config-check` for a
release named `scarab`), that runs
`scarab-server config check` from the new image. It compares `scarab.orgSettings`
and `scarab.connections` with the database and fails the upgrade when one of
these would refuse the new server's start, while the old servers still run. It
writes nothing. It does not read the credentials of the connections or any other
setting, and [What it does not
see](https://thulasi-ram.github.io/scarab-ci/usage/org-settings-from-helm/#what-it-does-not-see)
lists the rest.

- It is a hook, so it runs before the release's own ConfigMaps change. It brings
  the new values in a ConfigMap of its own, and the database URL in a Secret of
  its own, or refers to the database keys of `secrets.existingSecret`. All three
  are deleted when the check passes.
- When it fails, the Job stays: `kubectl logs job/scarab-config-check`.
  Helm 4 prints that log itself.
  When there is no log, the Pod did not start: `kubectl describe job/scarab-config-check`.
- A `NetworkPolicy` that limits who may reach Postgres must allow the Pods labelled
  `app.kubernetes.io/name: scarab-config-check`. `helm upgrade` fails when the
  check cannot reach the database.
- Argo CD runs it as a `PreSync` hook, before the first sync too. There it passes
  when it cannot reach the database, and its log says `NOT COMPARED`.
- `persistentVolumeClaim` and `csi` volumes of `extraVolumes` are not mounted, and
  `affinity.podAntiAffinity` is left out, so that the Pod can start.
- It does not run on `helm install`, where no server runs that it could protect,
  nor with `--no-hooks` or `configCheck.enabled: false`. The server's start makes
  the same comparison.

## Where step Pods run (`scarab.namespace`)

Step Pods run pipeline code, so by default they run in a namespace of their
own, `<release namespace>-steps`, not beside the server's Secret, its
ServiceAccount and the Data Depot. The chart renders that namespace and a Role
in it for the server's ServiceAccount: step Pods and their logs, exec and
events, the Secrets the server creates for each Pod, and the Services and
NetworkPolicies of shared services. Step Pods reach the Data Depot and the
server's results API through Services by their full DNS names, so the server
needs no Kubernetes API rights in its own namespace for them.

| Values | Step Pods run in |
|--------|------------------|
| `scarab.namespace` empty (default) | `<release namespace>-steps`, which the chart creates |
| `scarab.namespace` empty, `scarab.createNamespace: false` | the release namespace, beside the server |
| `scarab.namespace` empty, `rbac.create: false` | the release namespace, where you grant the server's ServiceAccount its rights |
| `scarab.namespace` empty, `scarab.executor: local` | no step Pods; the chart renders no Namespace |
| `scarab.namespace: <name>` | `<name>`, which you create before the install; the chart renders the Role into it |
| `scarab.namespace: <release namespace>` | the release namespace, beside the server (the behaviour up to 0.4.4) |

Creating a Namespace needs cluster-wide rights. An installer with rights only in
the release namespace sets `scarab.createNamespace: false`, or names a namespace
that already exists in `scarab.namespace`. To keep step Pods apart and create
the namespace yourself, set `scarab.namespace: <release namespace>-steps` and
create it before the install. With `rbac.create: false` the chart renders no
Role, so the default is the release namespace, where your own RoleBinding is;
name another namespace only if you grant the server's ServiceAccount the
executor's rights there (`templates/rbac.yaml` lists them). A release namespace
longer than 57 characters makes `<release namespace>-steps` too long: the
render fails and asks for `scarab.namespace`.

What you set up for step Pods belongs in the step namespace: a LimitRange or
ResourceQuota, `imagePullSecrets` on its `default` ServiceAccount, and every
ServiceAccount a placement profile names (an IRSA role's, for example).

The chart renders no Pod Security label on the namespace: a `rootless-buildkit`
step needs an Unconfined seccomp profile, which the `baseline` level refuses.
`helm uninstall` leaves the namespace and any step Pods in it
(`helm.sh/resource-policy: keep`); a reinstall under the same release name and
namespace adopts it again.

## The step Pod admission policy (`scarab.admissionPolicy`)

Any Pod can mount any Secret and run as any ServiceAccount in its own namespace: the kubelet
resolves those references without asking the Pod's ServiceAccount, and RBAC cannot limit `create
pods` by what the Pod refers to. Scarab's Pod builder keeps step Pods off the server's Secret and
ServiceAccount. The chart also installs a ValidatingAdmissionPolicy, so the cluster refuses such a
Pod if Scarab has a bug.

The policy holds every Pod the server's ServiceAccount creates in the step namespace, in both
namespace modes: `<release namespace>-steps`, and `scarab.namespace` set to the release namespace.
It refuses a Pod that:

- names a Secret in a Secret volume, a projected volume, an env `secretKeyRef` or an `envFrom`
  `secretRef`, other than the Pod's own per-Pod Secrets (`<pod>-v-secrets`, `<pod>-v-token`,
  `<pod>-v-registry`, `<pod>-v-identity`, `<pod>-workspace`, the `<pod>-v-oidc` a server up to
  0.17 wrote, and the names a server before 0.7 wrote: `<pod>-secrets`, `<pod>-token`,
  `<pod>-registry`, `<pod>-oidc`), the
  Secrets your `scarab.placement` baseline and profiles name, and
  `scarab.admissionPolicy.allowSecrets`;
- runs as a ServiceAccount other than `default`, the ServiceAccounts your placement baseline and
  profiles name, and `scarab.admissionPolicy.allowServiceAccounts`;
- has a `hostPath` volume, `hostNetwork`, `hostPID` or `hostIPC`.

The old names are allowed so that Pods a 0.6 server made still pass during an upgrade. Upgrade the
chart with the server image: under a 0.6 chart's policy, which lists only the old names, every step
Pod a 0.7 server makes with one of the `-v-` Secrets is refused, and its step fails.

The policy cannot tell which profile a Pod was placed with, so a Secret or ServiceAccount any
profile names is allowed on every step Pod. It does not check `privileged` or added capabilities:
Scarab allows those per step by grant, which the policy cannot see. Use Pod Security on the step
namespace for those (see above for why the chart sets no label). It does not check `imagePullSecrets`. Nor does it check CSI
`nodePublishSecretRef`, the Secret references of the older in-tree volume types, or ConfigMap
references: when step Pods share the release namespace, the server's ConfigMaps sit beside them.

The server's own Pods are not held by it when they share the namespace: the ReplicaSet and
StatefulSet controllers create the server's and the Data Depot's Pods, not the server's
ServiceAccount. Plugin Pods and the plugin isolation probe run in `plugins.namespace`, which the
chart keeps apart from the step namespace and labels Pod Security `restricted`.

The two allow lists are for names the chart cannot see, such as the profiles of a placement file
you mount through `extraVolumes` instead of `scarab.placement`.

A step whose Pod the policy refuses fails with the policy's reason, for example `Scarab step Pod
policy: a Secret volume names a Secret that is not the Pod's own`; the Run does not retry the
launch.

The policy and its binding are cluster-scoped: the account that runs `helm install` or `helm
upgrade` needs rights to create `validatingadmissionpolicies` and
`validatingadmissionpolicybindings` (`admissionregistration.k8s.io`). With `scarab.createNamespace:
false`, the setting for an installer with rights in the release namespace only, the chart leaves
the policy out and the install notes say so; set `scarab.admissionPolicy.enabled: true` to install
it anyway. `enabled: auto` (the default) means on unless `scarab.createNamespace` is false.

The policy needs Kubernetes 1.30 or later (`admissionregistration.k8s.io/v1`). On an older cluster
the chart installs no policy and the install notes say so. `helm template` without a cluster
cannot see the API: pass `--api-versions
admissionregistration.k8s.io/v1/ValidatingAdmissionPolicy` or set `scarab.admissionPolicy.force:
true`.

To try it before it refuses anything, run it in Audit mode: the API server creates the Pod and records what it
would have refused in its audit log (when the API server has audit logging on).

```yaml
scarab:
  admissionPolicy:
    validationActions: [Audit]
```

When the audit log shows no `scarab-step-pods.*` refusals for your pipelines, set it back to
`[Deny]`.

With the policy on, the render fails when:

- your placement baseline or a profile sets a `hostPath` volume, `hostNetwork`, `hostPID` or
  `hostIPC`: every step Pod placed with it would be refused. The error names the baseline or the
  profile. Remove the field, or set `scarab.admissionPolicy.enabled: false`.
- step Pods share the release namespace and the server's ServiceAccount is one the policy allows:
  `default` (with `serviceAccount.create: false` and no `serviceAccount.name`), or a name in a
  profile or `allowServiceAccounts`. A step Pod could then run as the server. Give the server its
  own ServiceAccount, run step Pods in another namespace, or turn the policy off.

| Key | Default | Notes |
|-----|---------|-------|
| `scarab.admissionPolicy.enabled` | `auto` | `auto`: on unless `scarab.createNamespace` is false; `true`; `false` |
| `scarab.admissionPolicy.force` | `false` | install it even when Helm cannot see the API |
| `scarab.admissionPolicy.validationActions` | `[Deny]` | `[Audit]` for a trial, `[Warn]` to warn the server only |
| `scarab.admissionPolicy.failurePolicy` | `Fail` | `Fail` refuses a Pod when the policy cannot be evaluated |
| `scarab.admissionPolicy.allowSecrets` | `[]` | Secrets a step Pod may name besides its own and the placement config's |
| `scarab.admissionPolicy.allowServiceAccounts` | `[]` | ServiceAccounts a step Pod may run as besides `default` and the placement config's |

The policy is `templates/admission-policy.yaml`.

## Node metadata (`scarab.nodeMetadata`)

A cloud's node metadata service gives the node's own role to any Pod that asks. The chart writes a
NetworkPolicy, `<release>-node-metadata`, in the namespace step Pods run in. It closes
`scarab.nodeMetadata.addresses` to the Pods the server makes for Runs and leaves every other address
open.

| Key | Default | Notes |
|-----|---------|-------|
| `scarab.nodeMetadata.block` | `true` | `false`: every Step of the install may use the node's role |
| `scarab.nodeMetadata.allowedOrgs` | `[]` | orgs whose Pods may use it all the same, fork pull requests' included |
| `scarab.nodeMetadata.addresses` | see `values.yaml` | CIDRs to close |

`kubectl get networkpolicy <release>-node-metadata -o yaml` shows a long list of IPv6 ranges, 136
with the default addresses. Together they are every IPv6 address except the listed ones. The policy
has no IPv6 `except`, because AWS's network policy agent (v1.2.7, for one; v1.6.0 has a fix) fails on
one in an IPv4 cluster and then drops addresses the policy allows, DNS among them. To read what is
closed, read the chart value.

It works only if the cluster's network enforces NetworkPolicy; otherwise it closes nothing and
nothing says so. To check, run a Pod the policy selects and one it does not. The first must time
out, and the second must get an answer, an HTTP error included:

```sh
for labels in app.kubernetes.io/managed-by=scarab,scarab.io/run=check app=check; do
  kubectl -n <step namespace> run metadata-check --rm -i --restart=Never --image=busybox:1.36 \
    --labels="$labels" -- sh -c 'sleep 10; wget -T 3 -S -O /dev/null http://169.254.169.254/'
done
```

Kubernetes adds policies up. An egress policy of yours that allows these addresses opens them
again, and this one opens everything else yours closes: if you already limit the egress of step
Pods, set `block: false` and leave these addresses out of yours. The install stops when Helm finds
such a policy; `helm template` and Argo CD cannot look. The docs page "Deploy with Helm", "The node
metadata service", covers the EKS hop limit, EKS Pod Identity and what a blocked Step looks like.

## Step Pod placement (`scarab.placement`, ADR-0055)

Step Pods and shared service Pods are created by the server at run time, so the
chart's `tolerations` / `nodeSelector` (which place the **server**) never reach
them. On a cluster whose every node pool is tainted, step Pods (checkout Steps
included) and service Pods stay `Pending` until you give them tolerations here:

```yaml
scarab:
  placement:
    baseline:            # merged onto EVERY step Pod and shared service Pod
      spec:
        tolerations:
          - { key: dedicated, operator: Equal, value: ci, effect: NoSchedule }
        nodeSelector:
          pool: ci
    profiles:            # opt-in per step: `placement_profiles: [big]`;
                         # `default: true` marks the one a step that names
                         # none, and a service Pod, get
      - name: big
        k8s:
          spec:
            nodeSelector: { pool: ci-large }
      - name: ecr-push   # a push role: only for a step that pushes
        registry_auth_only: true
        k8s:
          spec:
            serviceAccountName: ecr-pusher
      - name: shed       # nodes for steps with a privileged grant
        privileged_only: true
        k8s:
          spec:
            # `pool: null` drops the baseline's `pool`; without it a node
            # needs both labels
            nodeSelector: { pool: null, dedicated: scarab-privileged }
            tolerations:
              - { key: dedicated, operator: Equal, value: scarab-privileged, effect: NoSchedule }
```

**Mark a profile that grants push access `registry_auth_only: true`.** Pipeline
authors name profiles, so without the marker any step could ask for a
ServiceAccount with a push role. With it, the server applies the profile only to
a step with `registry_auth` that the launch found eligible for a credential (a
step from a library the org trusts with the registry credential, not a fork pull
request);
named on any other step it fails that step's launch, and on a fork's push step it
is left out. For `lib:scarab-ci::image::build`, route it to the push step:
`placement_profiles: { build: [arm64], push: [ecr-push] }`. A marked profile
cannot also be `default: true`; the server refuses that config at boot.

**A step with a privileged grant runs only on a profile marked `privileged_only: true`.** A
privileged grant is `privileged`, or a capability beyond Docker's default set. Such a step may be
able to read the Secrets of every Pod on its node, another privileged step's included. With one such profile the
server places these steps itself and leaves the `default: true` profile out; with several, each step
names one in `placement_profiles`; with none, the Run is refused. No other step may name such a
profile. The chart and the server refuse one that does not say where its Pods run (a `nodeSelector`,
a required node affinity or a `runtimeClassName`), that is also `default` or `registry_auth_only`,
or that shares its name with another profile. Scarab does not look at the nodes: label and taint
them yourself, and tolerate that taint in this profile alone. The docs page "Deploy with Helm",
"Nodes for privileged steps", has the commands. On a cluster that cannot set nodes apart,
`allow_privileged_on_shared_nodes: true` lets these steps run beside other Pods while no profile is
`privileged_only`.

**Code from a fork may not name every profile.** The author of a fork's pull request writes the
pipeline its Run reads, so they choose its profiles. A fork may name a profile that has only the
fields in this table and no `only_for`. Any other field closes the profile to forks, a misspelled one
or one set to `null` included, and a Run of fork code whose step names it is refused.

| In the fragment | What a fork's profile may have |
|---|---|
| `metadata` | the annotations `karpenter.sh/do-not-disrupt` and `cluster-autoscaler.kubernetes.io/safe-to-evict`; no labels |
| `spec` | `nodeSelector`, `tolerations`, `affinity`, `topologySpreadConstraints`, `schedulerName`, `priorityClassName`, `priority`, `preemptionPolicy`, `resources`, `terminationGracePeriodSeconds`, `activeDeadlineSeconds`, `dnsPolicy`, `dnsConfig`, `hostAliases`, `enableServiceLinks`, `imagePullSecrets` |
| `spec`, with these values only | `serviceAccountName` as `default` or empty; `automountServiceAccountToken`, `hostPID`, `hostIPC` and `hostNetwork` as `false` |
| `spec.volumes` | `emptyDir`, `configMap`, `downwardAPI`, and `projected` with sources of the last two |
| `spec.containers` | only `step`, with `resources` (requests and limits), `imagePullPolicy`, `env` and `envFrom` that read no Secret, and `volumeMounts` of volumes the same profile declares |

So a profile with a ServiceAccount, a Secret, any `securityContext`, a `runtimeClassName`, a label, a
cloud role annotation, an init container, or an NFS, CSI, `hostPath` or PersistentVolumeClaim volume
is closed. At start the server logs each closed profile that has no `allow_fork_code` mark, with the
first field that closes it, or `only_for`. Set `allow_fork_code: true` on a profile a fork may have
whatever it holds, and `allow_fork_code: false` on one it may not, such as nodes that cost much.

Two things in the table are given to the fork. It chooses the image, so it can pull any image an
`imagePullSecrets` reaches and copy what is in it. It can also read a literal `env` value, so keep
tokens out of those. Scarab does not see what a node can reach, so mark such profiles yourself.

A fork's step gets the baseline and the `default: true` profile without naming them; the server
warns at start when one of them sets a ServiceAccount, gives a Secret or opens the node.
`allow_fork_code: false` on the default profile is refused.

**`only_for` opens a profile to some Orgs and Projects only.** Without it a step of any Project may
name the profile:

```yaml
scarab:
  placement:
    profiles:
      - name: gpu
        only_for:
          orgs: [acme]               # every Project of the Org
          projects: [globex/render]  # and this one
        k8s:
          spec:
            nodeSelector: { gpu: a100 }
```

A Run whose step names the profile in another Project is refused when it is created. The refusal
names the step and the profile and does not say who may have it. Each launch checks again, so a step
of another Project's Run from before you added the list fails. A Run with no repository gets no
profile that has `only_for`.

`only_for` limits who may name the profile, not who can reach its nodes. Taint the nodes and tolerate
the taint in this profile. If `author_overlay.toleration_keys` lists the taint's key, a step of any
Project can tolerate it in its own `k8s_overlay` where its Environment permits one.

- **Names.** They are the names on the forge, in any case. After you rename or move a repository, its
  new Runs are refused until you edit the list. Remove the old name: whoever has a repository of that
  name later gets the profile. A Rerun uses the name its Run was created with.
- **Code from a fork.** A fork's pull request runs in the Project it is opened on, so in a listed one.
  It may still not name the profile, whatever the profile holds, unless you set
  `allow_fork_code: true`. A `registry_auth_only` profile does not refuse the Run: a fork's push step
  runs and the profile is left out, as without `only_for`.
- **On a `privileged_only` profile.** Scarab adds only a profile that is open to the Project. When the
  install has such profiles and none is open to the Project, its steps with a privileged grant are
  refused, also with `allow_privileged_on_shared_nodes: true`.
- **What the chart and the server refuse.** `only_for` on the `default: true` profile, on a profile
  that shares its name with another, empty or without a value, and an entry that is not a name:
  `acme/*` (write `orgs: [acme]`), `acme/web.git` or a URL.
- **Upgrade and rollback.** Finish the upgrade to a version that has `only_for` before you add the
  key: a server Pod of the older version that is still running does not check it. While that second
  change rolls out, a server Pod with the old config does not check it either. An older server
  does not start with a config that has it, so remove `only_for` before you install an older version.
  The profile is then open to every Project; remove the whole profile if it must not be.

**`baseline` and `k8s` are Pod fragments, not pod-spec fragments.** They are
strategic-merged onto the whole Pod, as Kubernetes does, so tolerations live
under `spec:`. Containers, volumes and env merge by name; a profile's
`tolerations` are added to the baseline's. The pipeline syntax page has the
full rules.

The block is rendered verbatim into a mounted ConfigMap and
`SCARAB_PLACEMENT_CONFIG_FILE` points at it, so the keys are the **server's**
schema (`baseline`, `default_resources`, `omit_step_cpu_limit`, `prefer_upstream_node`, `profiles`, `author_overlay`,
`allow_privileged_on_shared_nodes`).
The server silently accepts
two mistakes: an unknown top-level key, and a fragment key other than
`metadata`/`spec` (dropped when the merged Pod is decoded). Either one leaves
every step Pod `Pending` with no error. The chart **fails the render** on both
instead. A change rolls the server (it is read once at boot).

### Step resources (`default_resources`, `omit_step_cpu_limit`)

```yaml
scarab:
  placement:
    default_resources:
      cpu_millis: 500          # requests
      memory_mib: 1024
      memory_limit_mib: 2048   # optional limits; unset, a limit is the request
    omit_step_cpu_limit: true  # no CPU limit on any step container
```

Each axis (CPU, memory) a step's own `resources` does not mention is taken from
`default_resources`, request and limit together. A limit without its request,
below it, or zero stops the server at boot.

`omit_step_cpu_limit` drops the CPU limit from every step container (and a
debug Pod's shell), whatever the step or `default_resources` says. The CPU
request stays. A pipeline cannot turn it on or off. Turn it on when CPU limits
slow your builds: the kernel throttles a container at its CPU limit even when
the node has idle CPU. Memory limits are kept, so a require-resource-limits
policy that checks `requests.cpu`, `requests.memory` and `limits.memory` still
admits the Pods.

Scarab does not cap how far a limit may sit above its request. To cap it, give
the steps namespace a `LimitRange` with `maxLimitRequestRatio`; the pipeline
syntax page shows one.

### Node stickiness (`prefer_upstream_node`)

```yaml
scarab:
  placement:
    prefer_upstream_node: false  # default true
```

A step with exactly one upstream step gets a soft node affinity (`preferredDuringScheduling`,
weight 50) for the node its upstream's latest successful Pod ran on, where the images the upstream
pulled may already be cached. The workspace is not node-local: a step fetches it from the Depot.
A step with no upstream or several gets none, and neither does one whose upstream is a gate or
whose upstream Pod is gone. The term is added to any affinity the baseline or a profile sets; it
never replaces one. Set `false` to turn it off.

### Keys a step's own overlay may set (`author_overlay`)

Where an Environment permits it, a step can carry its own `k8s_overlay`. Labels,
annotations and tolerations in it are refused unless their key is listed here:

```yaml
scarab:
  placement:
    author_overlay:
      label_keys: [team, cost-center]
      annotation_keys: ["karpenter.sh/do-not-disrupt", "prometheus.io/*"]
      toleration_keys: [nvidia.com/gpu]
```

Each entry is an exact key, `prefix/*` (every key under that prefix) or `*`
(every key without a prefix). Nothing is listed by default. Keys under
`scarab.io/`, `scarab.dev/`, `app.kubernetes.io/` and `node-role.kubernetes.io/`,
the AppArmor and seccomp annotations, and a toleration with an empty or missing
key stay refused even when listed. A misspelled key inside `author_overlay`
stops the server at boot; a malformed entry fails validation. A label a
NetworkPolicy or Service selects on, or an annotation an admission webhook acts
on (an IAM role, a mesh or Vault injector), is safer in a placement profile,
which the operator writes.

## The workspace service (`workspace`, ADR-0061)

A second workload in the same release: a **StatefulSet** running the **same
image** with `SCARAB_ROLE=workspace`, holding a warm content-addressed store of
**Workspace Snapshots** on a PVC, with your object store behind it as the cold
archive. It is part of the standard path, not an optional speed-up, because a
fast path plus a fallback path means two code paths to reason about.

```sh
helm upgrade --install scarab deploy/helm/scarab -n scarab \
  --set secrets.workspaceTokenSecret="$(head -c 32 /dev/urandom | base64)" \
  --set workspace.persistence.size=50Gi
```

Why it is built this way:

- **Same image, one release.** That makes version skew between server and
  service impossible. It is also why this is a *role* on the converged binary
  rather than a fourth published artifact.
- **Its environment is its own.** The Pod reads the ConfigMap
  `<fullname>-workspace` and, one by one, the Secret keys it uses. The master
  keys, the webhook, results and gate secrets, login client secrets, the GitHub
  App key and the server's `scarab.extraEnv` entries are not in it. It still
  gets the server's database URL, which can read and write every table.
- **`SCARAB_ROLE=workspace` is set as an explicit `env` entry.** That one line
  matters: without it this StatefulSet runs a second converged control plane,
  driver loop included. Confirm it after any edit:
  ```sh
  helm template scarab deploy/helm/scarab -n scarab \
    --set scarab.devInsecure=true --set secrets.databaseUrl=x \
    --set secrets.masterKey=y --set secrets.workspaceTokenSecret=z \
    | yq 'select(.kind=="StatefulSet").spec.template.spec.containers[0].env'
  ```
- **The volume attaches to the SERVICE, never to a step Pod.** Every problem PVCs
  have per step (attach/detach latency at each boundary, stuck volumes when a
  spot node is reclaimed, per-node attachment quotas) comes from binding volumes
  to short-lived pods.
- **No RBAC.** It gets its own ServiceAccount with **no RoleBinding**. This is
  deliberate: a workspace replica creates no Pods, reads
  no Secrets through the API and execs into nothing.
- **`secrets.workspaceTokenSecret` must be different from
  `secrets.resultsTokenSecret`.** The results token carries no verb and never
  expires, so reusing it would turn a results-write credential into a content
  read+write credential, and would let the workspace service forge step results
  for any `{run, step, attempt}`.
- **Nothing renders without that secret.** A workspace service with no token
  secret would serve every step's inputs to anything that can reach the port, so
  the chart renders nothing rather than an open service.

Operating it: `/readyz` is *warm writable + cold reachable*, not the
control plane's database check. A warm tier that is out of space stays ready:
reads still work (a warm miss reads from the packs), and the Depot logs a
warning and counts `scarab_workspace_warm_full_total` instead. Any other warm
write failure (a read-only or failing volume) makes it unready. Because
readiness stays green on a full replica, alert on the metrics instead:
`rate(scarab_workspace_warm_full_total[5m]) > 0` (writes refused for space),
and `scarab_workspace_warm_inodes_free / scarab_workspace_warm_inodes_total`
below the floor's share (inodes running out).

The warm tier is bounded by **space** and by **inodes**. An LRU sweep runs
every 60 seconds and, once `scarab_workspace_warm_used_bytes` passes
`scarab_workspace_warm_budget_bytes` (`workspace.warmBudgetBytes`, default 90%
of the volume), evicts down to 80% of the budget. Used bytes are bytes on disk
(allocated blocks), so a 600-byte tree object counts as the 4 KiB block it
takes on ext4. The sweep also evicts when `scarab_workspace_warm_inodes_free`
falls under `scarab_workspace_warm_inodes_floor`
(`workspace.warmMinFreeInodesPercent`, default 10% of the volume's inodes):
the warm tier is mostly small tree objects, one inode each, and a 20Gi ext4
volume has 1,310,720 inodes, which a busy install used up at 12 GB. Under the
floor it evicts to 80% of the inode bound (28% free with the default). The
floor counts the whole filesystem's inodes, so like the byte default it is for
a volume dedicated to the warm tier only; on a shared disk set it to `0`. When
the floor asks for more than the warm tier holds, the sweep ignores it and
logs a warning.

It evicts content that is already durable in the packs first, then everything
else (cache-only content, and content whose drain hasn't committed yet). The
sweep does not evict a file whose mtime is under an hour old (a write sets it,
and a read refreshes it at most once an hour), with one exception: when free
inodes are under the floor, or a warm write was refused for space since the
last pass, content durable in a committed pack goes whatever its age. A burst
of cache-only or not-yet-committed content within the hour can still fill a
volume that is too small. A write refused for space when neither bound asks
for anything (a quota smaller than the volume, a budget above the real
capacity) makes the next pass evict a fifth of the warm tier's files, and
each pass after a new refusal does it again. The objects of a drain in
progress (a pack session that appended within the hour) are never evicted. `scarab_workspace_warm_full_total` counts the
refused writes. The Depot answers them with `507`, and a Step whose drain gets
one fails with "workspace snapshot lost: the Data Depot's warm tier is out of
space". `scarab_workspace_warm_evicted_bytes_total{class="cache_only"}`
climbing means the volume is too small for the working set and future reads
will miss. `scarab_workspace_warm_write_failed_total` climbing means snapshots
are still durable (cold succeeded) but the cache is not being filled.

How long a pass over its bounds takes before its first unlink: two walks of
the warm volume (time grows with its file count) and one pack-index question
about the oldest 10,000 files. A question that takes over 30 seconds or fails
ends the questions, and the pass evicts oldest first without them, so it may
evict cache-only content before content the packs can serve back. It unlinks
after each question and stops once both bounds are met.

On a release before 0.23.1, a full warm tier fails `/readyz`, so a rolling
update of the Depot waits for a Pod that cannot become Ready. Delete the
Depot's Pods once the upgrade is applied, and the StatefulSet starts them
from the new spec: `kubectl delete pod -n <namespace> -l
app.kubernetes.io/name=scarab-workspace,app.kubernetes.io/instance=<release>`
(this covers every replica when `workspace.replicaCount` is above 1).

**`workspace.persistence.storageClass` backs the warm CAS**, the Depot's
local cache tier in front of the cold object store (ADR-0066: the Depot is a
cache). The warm tier exists so that reads and writes are local syscalls, so
prefer local disk. An NFS-backed class adds a network round trip to every blob,
which is the cost the warm tier is there to remove.

**The volume must keep extended attributes (`user.*`).** The Depot records in
them which Org stored a file, because stored content is shared within an Org
only. Block and local volumes formatted ext4 or xfs usually keep them; NFS and
EFS usually do not. On a volume without them, a Cache restore is a miss unless
the Org also published all of that Cache as Step outputs, and every drain
uploads its cache directories again. The Depot checks when it starts; a line
from this command means the volume keeps none, or could not be written to:

```sh
kubectl logs -n <namespace> --tail=-1 \
  -l app.kubernetes.io/name=scarab-workspace,app.kubernetes.io/instance=<release> \
  | grep 'extended attributes'
```

A file keeps the marks of 32 Orgs. When one more Org stores the same file, the
oldest mark goes, and that Org's Caches that hold the file are a miss until a
Run saves them again, unless the Org also published the file. The Depot logs
`cache restore: not all of it was stored by the Run's Org; a miss` for such a
restore, and for a Cache saved before the upgrade described below.

**Reads by content hash are a separate limit.** With
`workspace.blobAuthz: enforce`, the default, a Step credential reads only the
files of the Step's own inputs and Caches. The Depot answers 403 to any other read and counts it in
`scarab_depot_blob_authz_would_deny_total{mode="enforce"}`. The body names the
blob and the Run, Step and Attempt. The Depot's log names them too, for the
first such read of each Depot process and then one in 100:

```sh
kubectl logs -n <namespace> --tail=-1 \
  -l app.kubernetes.io/name=scarab-workspace,app.kubernetes.io/instance=<release> \
  | grep "blob read outside the token's roots closure"
```

When the refused read is the Step's own input fetch, the fetch exits 3 without a
retry, the Attempt fails before the Step's commands start, and the Step is
launched again like after other infrastructure failures. A refused Cache restore
is a miss. We know of no Step whose own fetch is refused; if you see one, set
`log` and report it. `log` counts such reads and serves them, so a Step that
knows the hash of another Org's file can read it. `off` checks nothing.

**More than one replica.** Drains and input fetches can land on any replica.
Two replicas pass the ADR-0077 rank 1 fault runs (`just test chaos`). A Cache is the
exception: it lives only in one replica's warm tier. Above one replica the
chart renders one Service per replica, `<fullname>-workspace-<ordinal>`, and the
server gives each step Pod the replica chosen from its cache key, its home. The
Pod saves and restores that Cache through the home and sends everything else
through `<fullname>-workspace`. A home that is down, has evicted the Cache, or
is no longer the home after `workspace.replicaCount` changes is a cache miss:
the step rebuilds the directory. Changing the count moves about 1/N of the keys.
Change the count with `workspace.replicaCount` and a release upgrade, not
`kubectl scale`: the server reads the count from `SCARAB_WORKSPACE_REPLICAS`,
which the chart copies from that value, so after a scale it picks homes over
the old count until the release is upgraded.
The StatefulSet's `serviceName` is unchanged, so upgrading needs no migration.

**One replica is a single point of failure for Steps with `needs:`.** At
`workspace.replicaCount: 1`, when the Depot Pod moves to another node (a node
drain, a node replaced by an autoscaler, a spot interruption), its volume
detaches from the old node and attaches to the new one, which takes minutes.
A Step with `needs:` that starts meanwhile cannot fetch its inputs. It is
launched again after 15 seconds, then after a delay that doubles up to 5
minutes, and these attempts do not count against its retries. After
`scarab.depotOutageWaitSecs` (default 1800) from its first such failure, the
next one fails it and the Run dead-letters, with a message naming the Depot.
An attempt that gets past the fetch, or fails for another reason, ends the
wait.
Steps without `needs:` do not use the Depot to start. Three settings make a
move rarer or shorter:

- `workspace.podSecurityContext.fsGroupChangePolicy: OnRootMismatch` (the
  default) skips the kubelet's walk over every file of the warm tier on each
  start, which takes about a minute on a large one.
- `workspace.podAnnotations` puts annotations on the Depot Pods only, for
  example `karpenter.sh/do-not-disrupt: "true"` to keep a node autoscaler from
  moving it by choice. The shared `podAnnotations` reach the server and the
  Depot: one that makes an injector (Vault's, for example) put the server's
  secrets into the Pod does so in the Depot's Pod too. Turn it off there, for
  example with `vault.hashicorp.com/agent-inject: "false"` in
  `workspace.podAnnotations`, which wins.
- `workspace.podDisruptionBudget.enabled` renders a PodDisruptionBudget for
  the StatefulSet. It is off by default because at one replica a budget of
  `minAvailable: 1` blocks `kubectl drain` of the Depot's node until the
  budget or the Pod is deleted.

> **Unverified in this chart version:** per-availability-zone placement.

### Upgrading from 0.26: what the Data Depot's Pod gets

The Depot no longer gets the server's whole Secret and ConfigMap. Check three
things before you upgrade the chart:

- **`secrets.existingSecret`.** If the Depot's AWS client needs a key that is
  not in the list at `workspace.extraSecretKeys` in `values.yaml`, add its name
  there. Without it the Depot can fail to reach the bucket: it stays unready,
  and Steps wait for it. Every `PG*` variable the Postgres client reads is in
  the list. `PGSSLMODE` matters most: if it does not reach the Depot, a
  `verify-full` becomes `prefer`, which checks no certificate, and nothing
  fails. If you set it another way than in the Secret or `scarab.extraEnv`,
  check that the Depot's Pod has it.
- **`scarab.extraEnv`.** The Depot gets its own settings, `RUST_*`, `MALLOC_*`,
  `GLIBC_TUNABLES`, `AWS_*`, `PG*`, `SSL_CERT_*`, `TZ` and the proxy variables.
  Other entries reach the server only.
- **Depot settings kept in the Secret.** The Depot no longer reads
  `SCARAB_CAS_CONCURRENCY`, `SCARAB_DEPOT_BLOB_AUTHZ`, `RUST_LOG` or any other
  setting from there, only the keys in the list, and uses the chart's value or
  its default. Set `scarab.casConcurrency`, `workspace.blobAuthz` and
  `scarab.extraEnv.RUST_LOG`, or add the names to `workspace.extraSecretKeys`.
  For `SCARAB_DEPOT_BLOB_AUTHZ` the default is `enforce`, the strictest mode; a
  value of `workspace.blobAuthz` already won over the Secret.

The Depot logs once, at its start, the names of the `SCARAB_*` variables it got
and does not read. The upgrade restarts it once, as a new image does. After it,
a change to a server setting no longer restarts it.

**Several servers.** The servers build two indexes on `depot_drain_records` at
their start. One builds and the others wait. With `strategy.type: RollingUpdate`,
a 0.26 server that starts during the build (after an eviction, for example)
waits in a way that Postgres ends with `deadlock detected`: the building server
or the 0.26 one exits, Kubernetes starts it again, and the next start builds an
index that was left invalid. The default, `Recreate`, does not have this.

**Rollback.** For the Depot's Pod, `helm rollback` to 0.26 is enough. The
database needs the scripts in the
[changelog's "To roll back to 0.26"](https://github.com/thulasi-ram/scarab-ci/blob/main/CHANGELOG.md)
entry first.

### Upgrading from 0.25.0: stored content per organization

Migration 0153 adds `depot_packs.dedup_scope`, which Org stored a pack, and
0154 fills it in for the packs already stored.

- **Order: servers first, then the Data Depot.** Only a server migrates. A new
  Depot on the old schema answers 500 to drains and to their "do you have
  this?" question, and every Cache restore is a miss. Steps still fetch their
  inputs. One `helm upgrade` starts both, because the chart gives them the same
  image; a refused drain is repeated, and its Attempt fails only after 5
  minutes of failures. If you deploy the two apart, wait until a new server is
  ready before you upgrade the Depot.
- **What waits.** While 0153 runs, every question to `depot_packs` waits:
  drains, Cache restores and expiry. It adds one column with no default, so
  that is short. While 0154 runs, a drain that reuses content stored earlier
  can wait, and so can expiry. It writes one row per pack: about 2 seconds for
  90,000 packs on a laptop, more on a slow disk. Fetching inputs waits for
  neither. Each migration gives up after 5 seconds without its lock; the server
  then exits, and Kubernetes starts it again.
- **Mixed replicas.** Old servers and old Depots work on the new schema. An old
  Depot replica stores content without its Org, so other Runs upload it once
  more, and a Cache saved through that replica is a miss. It also still accepts
  another Org's content by hash. The limit to one Org holds once the last old
  replica is gone, so keep the roll short.
- **Reads by content hash are refused outside a Step's own inputs.**
  `workspace.blobAuthz` now defaults to `enforce`; it was `log`. A value you set
  is kept. Runs in flight go on: their credentials stay valid, and what a Step
  fetches is what its credential names. Each Depot replica applies its own
  version's default, so an old replica serves such reads until it is replaced.
  A Cache restore that starts on an old replica and goes on at a new one can be
  a miss. To go back, set `workspace.blobAuthz: log` (or `off`) and upgrade the
  release.
- **Caches saved before the upgrade are a miss** until a Run saves them again,
  unless the Org also published all of the Cache as Step outputs. A Run that
  only restores a Cache does not repair it.
- **Plugins.** Upgrade every server replica before you install a plugin whose
  manifest declares `exchange.host`, `response_headers`, `error_type_header` or
  `minimum_scarab_version`: 0.25.0 cannot read that manifest, lists none of the
  org's plugins, and its plugin runtime stops for every org. From 0.26.0 a
  server that cannot read an installation sets that one apart: the others work,
  its Deployment is left running, and an org admin can kill or uninstall it. So
  a later rollback to 0.26.0 needs no uninstall. When a plugin
  upgrade changes the host, an org admin binds the connection again; until then
  its identities give no credential.

To roll back: uninstall any plugin whose manifest declares one of those fields,
scale the server and the Data Depot to zero, back up the database, run, in this
order,
[`rollback/0155_revert.sql`](../../../crates/scarab-db-postgres/rollback/0155_revert.sql)
(two columns of the step credential exchanges),
[`rollback/0154_revert.sql`](../../../crates/scarab-db-postgres/rollback/0154_revert.sql)
and
[`rollback/0153_revert.sql`](../../../crates/scarab-db-postgres/rollback/0153_revert.sql)
(`psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f <file>`; a second run changes
nothing), then install the 0.25.0 chart. The Depot must be at zero too: one that
knows the column fails every drain without it. 0.25.0 shares stored content
across Orgs again.

### Upgrading from 0.15.0: an organization's own GitHub App

Migration 0134 adds the `github_apps` table (the GitHub Apps org admins
register, see [An organization's own GitHub App](https://thulasi-ram.github.io/scarab-ci/usage/github-apps/))
and a generated `forge_connections.github_app_id` column. Existing connections
keep the server's App; nothing changes until an admin registers an App.

To roll back: remove every registered App first (Organization settings ›
Connections › GitHub Apps; an App with connections is removed after its
connections are removed), scale the server to zero, back up the database, run
[`rollback/0134_revert.sql`](../../../crates/scarab-db-postgres/rollback/0134_revert.sql)
(`psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0134_revert.sql`; a second run
changes nothing; it refuses, naming them, while an App is registered), then the
revert scripts of the other migrations above 0132 this database ran, newest
first, then install the 0.15.0 chart.

### Upgrading from 0.9.0: one build library, in its own repository

No migration. The clone and build libraries moved out of Scarab's repository:
the clone library is `github.com/scarab-ci/source//clone.yaml` (invoked as
`lib:scarab-ci::source::clone`, its image published as
`ghcr.io/scarab-ci/clone`), and the build library is
`github.com/scarab-ci/image//build.yaml` (`lib:scarab-ci::image::build`).
Installations from `libs/clone.yaml` and `libs/build.yaml` keep working at the
commit they name and get no new versions. Trust is kept per source, so an org
admin installs from the new sources, trusts them, and changes each Pipeline's
`invoke:` (or installs the new files under the old names); see
[Moving the clone and build libraries](https://thulasi-ram.github.io/scarab-ci/usage/libraries/#moving-the-clone-and-build-libraries-to-their-new-repositories).

The build library now does what `libs/build-multiarch.yaml`,
`libs/build-layout.yaml` and `libs/image-index.yaml` did, and those three
files are no longer published. The changes below take effect when an org
installs the new build library.

- **Order: servers first, then the library.** Every Pipeline that invokes the
  new build library compiles to IR version 4, with one platform too, because
  the library reads its build steps as a list. Upgrade every server replica
  before an org re-installs the library. A server older than 0.8.0 cannot read
  IR version 4 and refuses each Run that invokes the library. To roll the
  server back, first put the library back to its earlier version.
- **Step ids and placement keys change.** The build step `<id>/image` is now
  `<id>/build[arch=native]` (one id per platform when `platforms` lists
  them). A placement map that names `image:` fails to compile; write
  `build:`. `<id>/push` and `push:` are unchanged.
- **`outputs.<id>.image` is gone.** Read `outputs.<id>.push`, set only when
  the image was pushed.
- **The removed libraries.** Change each Pipeline that invokes
  `build-multiarch` to invoke the build library with
  `platforms: linux/amd64,linux/arm64` and `push: true`; one invoke with the
  platforms listed replaces `build-layout` builds joined by `image-index`
  with `layouts`. `image-index` with `images` has no replacement yet. Then
  remove the three installations. Trust given to their sources does not reach
  the build library's source: trust it for the build sandbox, and with the
  registry credential to push.

### Upgrading from 0.8.4: Fork Run approval

Migration 0114 adds the table `org_fork_run_approval`: each org's Fork Run
approval setting. It is a new table, so it rewrites no row and locks no other
table; it waits at most 5 seconds for its lock, and on a busy database the
server stops with `canceling statement due to lock timeout` and runs it again
when the Pod restarts. It is numbered 0114, after 0112 and 0113, which two
other changes of this release line add. They can land in any order: the
migrator runs every migration a database has not run, whatever its number,
so a database that ran 0114 first still runs 0112 and 0113 when they arrive,
and none of the three depends on another. Every org starts on the default, `agent_started`: a Run of
fork code that an app started through an `oauth` token, or through a
plugin endpoint, waits for approval. Only the OAuth authorization server for
plugin endpoints issues such a token, and it is off until you set
`oauthServer.enabled`; until then no Run changes unless an admin picks `all`
(Org settings › Security).

A Run of fork code the setting holds gets one `manual` gate,
`fork-run-approval`, in front of every root step. A Rerun in such a Run waits
at the gate again, and asks the other gates between it and the rerun step
again too; a Retry does not.

0.8.4 is the release to roll back to: it reads a Run that has the gate, holds
it and its shared services at the gate, and never counts the gate as an
Environment approval gate. A server before 0.8.4 cannot load such a Run, so
do not roll back past 0.8.4 while one exists. On 0.8.4 the gate is weaker: an
issued API token releases it without a confirmation, and a Rerun of a Run
whose gate was released does not put the gate back (0.8.4 has no re-arm), so
the rerun steps start at once. So before rolling back, set the setting to
`off` and let the Runs that have the gate finish.

To roll back: set Fork Run approval to `off` in every org, approve or reject the
gates still waiting, scale the server to zero, back up the database, run
[`rollback/0114_revert.sql`](../../../crates/scarab-db-postgres/rollback/0114_revert.sql)
(`psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0114_revert.sql`; a second run
changes nothing), then the revert scripts of the other migrations above 0111
this database ran, newest first, then `0111_revert.sql` (see "Upgrading from
0.8.4: token kinds and operation lists"), then install the 0.8.4 chart. The
settings are dropped.

### Upgrading from 0.8.4: token kinds and operation lists

Migration 0111 adds four columns to `api_tokens`: `kind` (`NOT NULL DEFAULT
'issued'`), and the nullable `operations`, `audience` and `oauth_client`, and
one nullable column to `runs`, `origin_via`, the token that started a Run. No
row is rewritten, and every existing token reads as an issued token with no
operation list, so it works as before. A token minted with an operation list
is stored under a different hash, so a 0.8.4 replica still running during the
rolling update cannot find it and cannot let it use every operation its role
allows. The `ALTER` waits at most 5 seconds for
its lock on `api_tokens` and on `runs`; on a busy database the server stops with `canceling
statement due to lock timeout` and runs it again when the Pod restarts.

Two behaviour changes reach existing tokens. Every GET now names a read
operation (`run.read`, `step.logs.read`, …) instead of one shared `read`, so
the `op` of security events changes for reads. And an API token's approval of
any `manual` gate, a plain one included, now raises a confirmation request its
owner confirms; a script that approved plain gates with a token must confirm
each approval, or approve from a browser.

Migration 0112 adds two tables, `delegated_caller_handles` and
`delegated_call_journal`, for PluginApi: a plugin that registers an endpoint
calls the public API on the broker listener for one caller at a time. No
existing row is touched. A plugin whose manifest registers no endpoint works
as before. A plugin that registers one (a `trusted_service` plugin) installs
only from a digest of an image repository listed in
`plugins.trustedPublishers`, which is empty by default. The handles and the
journal live on the broker's own small database pool, but the API handlers a
plugin's delegated calls run read and write through the server's main pool,
as the public API does: a busy endpoint plugin shares that pool.

Migration 0113 adds three tables for the OAuth authorization server that
plugin endpoints use (`oauth_client_metadata_hosts`,
`oauth_authorization_codes`, `oauth_grants`). It is off until you set
`oauthServer.enabled` and `secrets.oauthRefreshKey`. A plugin whose manifest
registers an endpoint gets a Service, `scarab-plugin-endpoint-<id>`; the
server creates, changes or deletes Services only for such plugins, and the
chart grants it `services` in the plugin namespace for that. The plugin
namespace's baseline gains one NetworkPolicy, `plugin-endpoint-ingress`, on
every release whether or not an endpoint plugin is installed: it is part of
the baseline the runtime applies and checks for drift as a whole, and it
selects only Pods labelled `scarab.io/plugin-endpoint=true`, admitting the
server's Pods to their port 8080 and nothing else. A plugin without an
endpoint has no such label, so it still takes no ingress. A broker peer given as
`cidr:` (`SCARAB_PLUGIN_BROKER_PEER`, for a server outside the cluster)
admits every address in that range to the endpoint port, not only the
server. The endpoint's request limits are counted per server replica.

To roll back: scale the server to zero, back up the database, run, in this order,
[`rollback/0114_revert.sql`](../../../crates/scarab-db-postgres/rollback/0114_revert.sql)
(set the Fork Run approval setting to `off` in every org first),
[`rollback/0113_revert.sql`](../../../crates/scarab-db-postgres/rollback/0113_revert.sql)
(it revokes every connected app's access token),
[`rollback/0112_revert.sql`](../../../crates/scarab-db-postgres/rollback/0112_revert.sql)
and then
[`rollback/0111_revert.sql`](../../../crates/scarab-db-postgres/rollback/0111_revert.sql)
(`psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0111_revert.sql`; a second run
changes nothing), then install the 0.8.4 chart. A 0.8.4 server would let a
token with an operation list use every operation, so the revert revokes those
tokens before it drops the columns; their owners mint new ones. The 0112
revert drops the PluginApi tables and their journal. Uninstall endpoint plugins
before rolling back: the 0112 revert refuses to run while one is installed. The
rollback target is 0.8.4, not 0.8.3. To go back to 0.8.2, run `0110_revert.sql`
next.

### Upgrading from 0.8.3: rollback target for Fork Run approval

No migration. 0.9.0 adds Fork Run approval, an org setting that puts
a `manual` gate in front of a Run of fork code. 0.8.4 reads that gate; an
earlier 0.8.x server cannot load a Run that has it. Roll back from 0.9.0 to 0.8.4. On 0.8.4 such a Run waits at the gate as at any `manual` gate, and
a shared service waits until a Step that uses it may run. The gate is never an
Environment approval gate.

On 0.8.4 the gate is released like any `manual` gate: by anyone with write on
the repository, issued API tokens included, with no confirmation step. 0.9.0 is stricter: an API token cannot release
the gate itself, and its owner confirms each release.

0.9.0 also adds `extensions` to plugin manifests. 0.8.4 reads and
keeps the field of an installation 0.9.0 made, so the org's plugin list
still loads after a rollback, but it does not act on it: such a plugin gets no
endpoint and no trust tier on 0.8.4. 0.8.4 refuses to install, or upgrade to, a
manifest that declares `extensions`.

### Upgrading from 0.8.2: gate notes

Migration 0110 adds two nullable columns to `attempts`, `gate_note` and
`gate_note_at`: the note a plugin posts on its gate's open wait, which the Run
page shows. No row is rewritten. The `ALTER` waits at most 5 seconds for its
lock on `attempts`; on a busy database the server stops with `canceling
statement due to lock timeout` and runs it again when the Pod restarts.

To roll back: scale the server to zero, back up the database, run
[`rollback/0110_revert.sql`](../../../crates/scarab-db-postgres/rollback/0110_revert.sql)
(`psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0110_revert.sql`; a second run
changes nothing), then install the 0.8.2 chart. The notes are dropped. To go
back to 0.7.5, run `0109_revert.sql` next.

Plugin Deployments are renamed from `plugin-<id>` to
`scarab-plugin-<name>-<id>`. The server deletes each old Deployment and creates
the new one once the old Pod is gone, so a plugin is down for about 15 to 30
seconds after the upgrade. A 0.8.2 server knows only the old names: when you
roll back, delete the new Deployments while the server is scaled to zero
(`kubectl -n scarab-plugins delete deployment -l scarab.io/plugin-installation`),
or 0.8.2 starts a second copy of each plugin beside them.

### Upgrading from 0.7.7: build libraries and IR version 4

No migration. The library changes below take effect when an org admin
upgrades a library to the version this release tags.

- **Order: servers first, then libraries and `join`.** Upgrade every server
  replica before an org admin upgrades `build-multiarch`, and before any file
  calls `join`. A 0.7.7 server cannot parse the new `build-multiarch` (a matrix
  dimension written as text), so a Run that invokes it is refused at creation
  there; and it fails a trigger `when:` that calls `join`, so that delivery
  makes no Run. Redeliver the webhook, or rerun, once every replica is
  upgraded. To roll back to 0.7.7, first put the library back to its earlier
  version.
- **`build`'s push step needs step results.** With `push: true` it refuses
  (exit 2) when the server collects no step results, with
  `scarab: push refused: results are not collected, …; set the server's results
  token secret (SCARAB_RESULTS_TOKEN_SECRET, the chart value
  secrets.resultsTokenSecret)`. Earlier versions pushed without checking the
  layout against the build step's digest. Set `secrets.resultsTokenSecret` (or
  a `SCARAB_RESULTS_TOKEN_SECRET` key in `secrets.existingSecret`) before the
  orgs that push images upgrade the library. `build-multiarch` and
  `image-index` with `layouts` needed results already, and now fail with
  `scarab: index refused: results are not collected, …`, which names the same
  secret.
- **`build-multiarch`'s placement keys change.** Its `amd64` and `arm64`
  steps are now instances of one matrix step, `build`. An invoke whose
  `placement_profiles` map names `amd64:` or `arm64:` fails to compile, and the
  error names the key to write instead, `"build[arch=linux/amd64]"`. Step ids
  change from `app/amd64` to `app/build[arch=linux/amd64]`.
- **IR version 4.** A Pipeline that invokes the new `build-multiarch`, or any
  library step that reads a matrix step's instances, or a template, `when:` or
  `validate:` that calls `join`, compiles to IR version 4. A 0.7.7 server
  refuses to launch a step of such a Run. The chart's default
  `strategy: Recreate` stops every old server first; with a rolling update,
  rerun a step that failed that way once every replica runs the new version.
  To roll back to 0.7.7, let version-4 Runs finish first, or cancel them.

Two step id rules are new for every Pipeline: an id may not start with
`<invoke id>/` of an invoke beside it, and a `[` or `]` in an id must pair.
Neither was used in Scarab's own files.

### Upgrading from 0.7.5: leak-check limits

Migration 0109 adds the table `org_leak_check_limits`, which holds the limits
an org Owner sets on leak checks. It is a new table: it takes no lock on
another, and every org starts on the defaults (20 checks per person an hour,
40 a day).

To roll back: scale the server to zero
(`kubectl -n scarab scale deploy/scarab --replicas=0`), back up the database,
run
[`rollback/0109_revert.sql`](../../../crates/scarab-db-postgres/rollback/0109_revert.sql)
(`psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0109_revert.sql`; a second run
changes nothing), then install the 0.7.5 chart. The limits Owners set are
dropped. To go back to 0.7.2, run `0106_revert.sql` next.

### Upgrading from 0.7.2: saved pipeline files

Migrations 0106, 0107 and 0108 add nullable columns to `runs`: the pipeline
file a Run was created from (`pipeline_path`, `pipeline_source`,
`pipeline_source_sha`), the newer Run that replaced it (`superseded_by`) and a
pull request's head branch (`origin_pr_head`). No row is rewritten and none is
backfilled, so Runs from before the upgrade have no saved file, no recorded
replacement and no head branch. Each `ALTER` waits at most 5 seconds for its
lock on `runs`; on a busy database the server stops with `canceling statement
due to lock timeout`, Kubernetes restarts it, and it tries again. While one
waits, reads and writes of `runs` wait too, up to 5 seconds per migration.

To roll back: scale the server to zero
(`kubectl -n scarab scale deploy/scarab --replicas=0`), back up the database,
run
[`rollback/0106_revert.sql`](../../../crates/scarab-db-postgres/rollback/0106_revert.sql)
(`psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0106_revert.sql`; a second run
changes nothing), then install the 0.7.2 chart. The saved files, the
replacements and the head branches are dropped. To go back to 0.7.1, run
`0104_revert.sql` next.

### Upgrading from 0.7.1: webhook delivery outcomes

Migrations 0104 and 0105 record what each webhook delivery decided for each
Pipeline file, so a redelivery creates only the Runs it is missing.

- **0104** runs in a transaction with a 5-second lock timeout, as 0101 does. It
  adds the `webhook_delivery_pipelines` table, `runs.replaced_by`, and six
  columns on `webhook_deliveries` (`unfinished`, `config_sha`, `head_scope`,
  `head_sha`, `try_until`, `try_token`). No row is rewritten: `unfinished` has
  a constant default and the other columns are nullable. Each `ALTER` takes an
  ACCESS EXCLUSIVE lock for a moment; `runs` comes first, so while the
  migration waits for it no other table is locked. `runs` is written on every
  scheduler tick, so on a busy database the wait can pass 5 seconds; the
  server then stops with `canceling statement due to lock timeout`,
  Kubernetes restarts it, and it tries again. While it waits, reads and
  writes of `runs` wait too, up to 5 seconds per start attempt.
- **0105** builds `webhook_deliveries_at_idx` with `CREATE INDEX CONCURRENTLY`,
  outside a transaction, so deliveries go on being recorded while it builds. A
  build that fails leaves an invalid index; the server drops it and builds it
  again when it starts.

Deliveries recorded before the upgrade read as finished: a redelivery of one is
answered `duplicate delivery`, as in 0.7.1. During a rolling update, a delivery
a new server answered 502 is answered `duplicate delivery` if its redelivery
reaches a 0.7.1 server; redeliver it again once the rollout ends.

The retention sweeper now deletes deliveries older than
`retention.webhookDeliveryDays` (default 30, at least 7). `webhook_deliveries`
was never pruned before, so the first passes on an old database delete 1,000
deliveries at a time.

To roll back: scale the server to zero
(`kubectl -n scarab scale deploy/scarab --replicas=0`), back up the database,
run
[`rollback/0104_revert.sql`](../../../crates/scarab-db-postgres/rollback/0104_revert.sql)
(`psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0104_revert.sql`; it reverts 0105
too, and a second run changes nothing), then install the 0.7.1 chart. 0.7.1
reads every recorded delivery as done, including ones the newer server left
unfinished, and a Run a redelivery replaced becomes an ordinary `Failed` Run.
To go back to 0.6.x, run it before `0099_revert.sql`.

### Upgrading to 0.7.0

Read the Breaking changes of 0.7.0 in `CHANGELOG.md` first. 0.7 changes how
logs are stored and how the secret values they are redacted with are kept.

1. Let running Runs finish
   (`kubectl -n <step namespace> get pods -l scarab.io/run` lists none). A step
   or shared service that runs across the upgrade stores no log after it: its
   log gets the note "the rest of this log was not stored: this step was
   started by an earlier Scarab version, so its secret values are not known".
2. Keep `strategy.type: Recreate`, the default. Once migration 0099 has run,
   the database refuses log chunks from a 0.6 server, and a 0.6 server does not
   start. With `RollingUpdate`, the 0.6 servers still running store no log, and
   a step one of them launches gets the same note and no log.
3. Upgrade the chart with the image. A 0.7 server mounts its per-Pod Secrets
   under the `<pod>-v-…` names, and only the 0.7 admission policy allows them
   ([The step Pod admission policy](#the-step-pod-admission-policy-scarabadmissionpolicy)).

Migration 0099 adds the log stream and value ledger tables; its checks on
`log_chunks` are `NOT VALID`, so it scans no stored chunk. Migration 0100
builds `attempts_started_at_idx` with `CREATE INDEX CONCURRENTLY`, outside a
transaction. A build that fails leaves an invalid index: drop it
(`DROP INDEX CONCURRENTLY attempts_started_at_idx;`) and start the server
again. Forge tokens minted by 0.6 are not revoked after the upgrade (0.7
revokes only tokens in a value ledger); a GitHub App token expires an hour
after it was minted. Never drop the `log_chunks_fenced` check on `log_chunks`:
during a rolling update it stops a 0.6 server that is still running from
storing output it cannot redact.

To roll back: a 0.6 server does not start on a database that ran 0099 (its
migrator finds version 99, which it does not know). Let Runs finish and stop
new ones, scale the server to zero
(`kubectl -n scarab scale deploy/scarab --replicas=0`), back up the database,
run
[`rollback/0099_revert.sql`](../../../crates/scarab-db-postgres/rollback/0099_revert.sql)
once (`psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0099_revert.sql`; it reverts
0100 to 0103 too), then install the 0.6.1 chart. The revert deletes the notes of logs
stored by 0.7 and every value ledger; output rows stay, and 0.6 reads them as
before. Upgrading again runs 0099 to 0103 again.

Migration 0101 (the first release after 0.7.0) validates three of 0099's
checks on `log_chunks` when the server starts. It waits at most 5 seconds for
its lock on the table. A manual `VACUUM` or `ANALYZE`, an anti-wraparound
autovacuum or a `CREATE INDEX CONCURRENTLY` on `log_chunks` holds that lock
longer, so the server stops with `canceling statement due to lock timeout`,
Kubernetes restarts it, and it tries again; it starts once the other session
ends. A plain autovacuum gives way after about a second. Right after it,
migration 0102 adds the `values_too_large` reason to `log_chunks_reason`
(dropped and added again `NOT VALID`, so it scans no row). Its lock waits for
every other session on `log_chunks`: an open transaction that read the table
(a `pg_dump`, a long `SELECT`) makes it stop with the lock timeout, and while
it waits, up to 5 seconds, log reads and writes wait behind it. Migration 0103
validates that check again in its own transaction, under the same lock and
5-second wait as 0101, with one more scan of `log_chunks`. To go back to 0.7.0,
scale the server to zero, run
`DELETE FROM _sqlx_migrations WHERE version IN (101, 102, 103);` and install
0.7.0.

### Upgrading from 0.4.4 or earlier: step Pods move

Up to 0.4.4 an empty `scarab.namespace` meant the release namespace. Now, with
the k8s executor, `rbac.create: true` and `scarab.createNamespace: true` (the
defaults), it means `<release namespace>-steps`. If your values leave it empty,
the upgrade:

- creates the Namespace `<release namespace>-steps` and moves the executor's
  Role and RoleBinding there, so the server has no rights left over step Pods
  in the release namespace;
- leaves step Pods that are running in the release namespace where they are.
  The new server looks for a step's Pod only in the new namespace: for a step
  still running it finds none and marks the Attempt lost, and the step's retry
  policy decides whether a new Attempt runs, in the new namespace. It does not
  delete the old Pods.

Let running Runs finish before the upgrade
(`kubectl -n <release namespace> get pods -l scarab.io/run` lists none), or set
`scarab.namespace` to the release namespace to keep step Pods where they are.
Delete leftover Pods once they end
(`kubectl -n <release namespace> delete pods -l scarab.io/run`). Before the
upgrade, recreate in the new namespace what you set up for step Pods
([Where step Pods run](#where-step-pods-run-scarabnamespace)).

Creating a Namespace needs cluster-wide rights. If the account that runs
`helm upgrade` has rights only in the release namespace, the upgrade fails;
set `scarab.createNamespace: false` (step Pods stay in the release namespace),
or name a namespace that already exists in `scarab.namespace`.

Installs that already set `scarab.namespace`, set `rbac.create: false`, or run
the local executor see no change.

### Upgrading to 0.3.1

Read the Breaking changes of 0.3.1 in `CHANGELOG.md` first. Back up the
database, and keep the server Deployment's `strategy.type: Recreate`: database
migration 0093 gives every person an internal id, signs everyone out, and a
0.3.0 server must not run against the migrated database.

0.3.1 reads no release manifest and installs no library
into a new org: an org admin installs the clone library in each new org, and
on a Forgejo or GitHub token connection also trusts its source with forge
credentials. The values `scarab.libsManifest` and `plugins.argocdRepo` are
gone; the chart ignores them if your values still set them. Database
migration 0090 trusts the clone library's source in every org that had it
from 0.3.0's manifest, so those orgs keep cloning. Read the Breaking changes in
`CHANGELOG.md`; the docs site's Libraries and Deploying with Argo CD pages
describe how to install the clone library and a plugin.

### Upgrading to 0.3.0

Read the Breaking changes of 0.3.0 in `CHANGELOG.md` first. Two of them need an
action:

- The server Deployment now defaults to `strategy.type: Recreate`, because a
  0.2.x and a 0.3.0 server must not run at the same time. If you set
  `strategy` to `RollingUpdate`, set it back for this upgrade.
- The `clone:` Step kind is replaced by the first-party library
  `lib:thulasi-ram/clone`. A new org gets it installed when its first
  repository is bound; an org that existed before the upgrade does not. In
  each existing org, an org admin opens **Settings › Libraries › Install
  library**, picks the clone library from the release manifest, reviews it,
  and confirms with a passkey. (From 0.3.1 there is no
  release manifest: give the source
  `github.com/thulasi-ram/scarab-ci//libs/clone.yaml@<commit of a release tag>`
  instead.) Until then a push whose Pipeline invokes it is
  refused with "`lib:thulasi-ram/clone` is not installed in this org", shown as a
  refused row in the repository's Runs list.

### Upgrading from 0.2.1 or earlier

Up to 0.2.1 the StatefulSet's `volumeClaimTemplates` carried the chart and app
version as labels, and Kubernetes never lets an update change that field, so
every upgrade failed with `spec: Forbidden: updates to statefulset spec for
fields other than 'replicas', 'ordinals', 'template', ...`. From 0.2.2 the
template is version-free, but an existing StatefulSet still holds the old
labels. Delete it once, keeping its Pod and volume, then upgrade:

```sh
kubectl -n scarab delete sts --cascade=orphan \
  -l app.kubernetes.io/name=scarab-workspace,app.kubernetes.io/instance=<release>
helm upgrade scarab oci://ghcr.io/thulasi-ram/charts/scarab --version 0.2.2 ...
```

The recreated StatefulSet re-adopts the existing PVC by name (`cas-<sts>-0`);
the old PVC keeps its old labels. Expect
one restart of the workspace Pod. Later upgrades apply in place; the chart's CI
renders two versions and fails if any immutable StatefulSet field differs.

## Plugins (`plugins`, ADR-0072)

Off by default. `plugins.enabled=true` runs the plugin runtime: Scarab manages
one Deployment per installed plugin in the shared `plugins.namespace`, and
plugins talk to Scarab only through the **CredentialBroker**: a second listener
on `plugins.brokerPort`, exposed by the ClusterIP Service `<fullname>-broker`
and never through the ingress. No built plugin capability acts on Scarab yet
(ADR-0074 removed the Argo CD reporter), so you need this only to work on a
plugin. A plugin that needs storage brings its own: a PersistentVolumeClaim you
create in `plugins.namespace`, which the runtime mounts and Scarab never
manages.

It renders the namespace (labelled Pod Security `restricted`; set
`plugins.createNamespace=false` to bring your own, with that label), a Role
there, `get` on that one namespace, and a binding to `system:auth-delegator`
(TokenReview, which is how the broker verifies a plugin's projected token).

**The cluster must enforce NetworkPolicy.** The runtime writes a default-deny
policy plus one egress allowance, to the broker and nothing else. That excludes
DNS: the cluster resolver forwards any name upstream, so a DNS allowance would be a
tunnel out. Plugins are handed the broker by IP instead (the runtime resolves
the broker Service to its ClusterIP every pass). Before any plugin starts, and
every 6 h, the runtime runs an isolation probe in the namespace. On a cluster
whose CNI ignores NetworkPolicy the probe fails and the plugin stays down, its
installation showing `probe_failed` and why. A probe that cannot tell (its Pods
did not run, say) starts nothing and runs again on the next pass; a plugin
already running keeps running until 12 h after the last probe that passed, and
is then held as `probe_failed` too, until a probe passes. Each plugin Pod also
re-checks its own network in an `isolation-self-check` initContainer (the probe
image) before the plugin starts, on whichever node it landed: the broker
reachable; the API
server, the internet, `169.254.169.254` and DNS not. Until that passes the
plugin does not run. The probe's control Pod (never a plugin) uses the cluster
DNS, which must be the usual `kube-system` Pods labelled `k8s-app=kube-dns`.

## Key values

| Key | Default | Notes |
|-----|---------|-------|
| `image.repository` / `image.tag` | `ghcr.io/thulasi-ram/scarab-server` / appVersion | container image |
| `strategy` | `type: Recreate` | server Deployment update strategy: old server Pods stop before new ones start, so two versions never run Steps side by side. Switch to `RollingUpdate` only where a release's notes say mixed versions are safe |
| `scarab.role` | `converged` | `api` / `scheduler` / `executor` / `webhook` / `converged` |
| `scarab.executor` | `k8s` | `k8s` (prod) or `local` (dev only) |
| `scarab.namespace` | `<release ns>-steps` | namespace step Pods launch into (RBAC granted there); see [Where step Pods run](#where-step-pods-run-scarabnamespace) |
| `scarab.createNamespace` | `true` | render `<release ns>-steps` when `scarab.namespace` is empty; `false` runs step Pods in the release namespace |
| `scarab.s3.*` | — | object store; set `bucket` to enable S3/MinIO |
| `scarab.oauth.*` | — | OAuth/OIDC login: `clientId`, `authorizeUrl`, `tokenUrl`, `userinfoUrl`, `scopes`, `owners`, `issuer` (above) |
| `scarab.cloudIdentity.issuer` / `.keysSecret` | `""` = off | cloud identities: the `https://` issuer and the Secret holding `token-key.pem`, `ca.pem` and `ca-key.pem` (above) |
| `scarab.sidecarImage` | `""` (`ghcr.io/thulasi-ram/scarab-results-sidecar:<image.tag or appVersion>`) | the results sidecar in step Pods (`SCARAB_SIDECAR_IMAGE`); a whole image reference to use another |
| `scarab.credentialServerImage` | `""` (`ghcr.io/thulasi-ram/scarab-credential-server:<image.tag or appVersion>`) | the credential server a Step Pod runs for a certificate identity read through it (`SCARAB_CREDENTIAL_SERVER_IMAGE`); a whole image reference to use another |
| `scarab.clientIpHeader` | `""` = the connection's address | a header your proxy writes the client's address into (`SCARAB_CLIENT_IP_HEADER`), e.g. `X-Real-IP` or `X-Forwarded-For`; per-client limits (the plugin frame routes) read its last entry on a connection from `scarab.trustedProxies`. Only name a header your proxy overwrites or appends to; `Forwarded:` is not read. Needs `scarab.trustedProxies`, else the server does not start. Empty: behind a proxy every viewer shares one count |
| `scarab.trustedProxies` | `[]` | the address ranges (CIDR) your ingress controller connects to the server from (`SCARAB_TRUSTED_PROXIES`), as a list or one comma-separated string; `scarab.clientIpHeader` is read only on connections from them. List the ingress controller's range only: a range that also holds step Pods lets a step write the header and pick its own address |
| `scarab.audit.clientAddress` | `false` | store the client address with each sign-in and each refused one, and put it in the access log (`SCARAB_AUDIT_CLIENT_ADDRESS`). Personal data in many countries; see [Client addresses](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#client-addresses). With `ingress.enabled` the render fails without `scarab.clientIpHeader` |
| `scarab.privacyNoticeUrl` | `""` = no link | the `https` address of your company's own privacy notice, which the sign-in page links to (`SCARAB_PRIVACY_NOTICE_URL`) |
| `scarab.devInsecure` | `false` | ⚠ dev/eval only — no auth; mutually exclusive with `scarab.oauth` |
| `secrets.*` / `secrets.existingSecret` | — | sensitive `SCARAB_*` env |
| `secrets.oauthClientSecret.name` / `.key` | — / `oauth-client-secret` | OAuth client secret by reference from your own Secret (above) |
| `secrets.githubAppPemSecret.name` / `.key` | — / `github-app.pem` | mount the App PEM from your own Secret (above) |
| `scarab.connections` | `null` | declarative, config-owned forge connections (above). Not set: nothing changes. `[]`: every connection goes back to the UI |
| `scarab.orgSettings` | `null` | each org's Environments and Policies that the chart owns (above). Not set: nothing changes. `[]`: every item goes back to the UI |
| `configCheck` | `enabled: true` | the hook Job that checks `scarab.orgSettings` and `scarab.connections` before an upgrade; `podAnnotations` and `resources` for its Pod. No Job without an entry in `scarab.orgSettings` |
| `scarab.placement` | `{}` | step Pod baseline + PlacementProfiles (above); required on an all-tainted cluster |
| `scarab.placement.author_overlay` | nothing listed | label, annotation and toleration keys a step's own `k8s_overlay` may set (above) |
| `scarab.placement.allow_privileged_on_shared_nodes` | `false` | a step with a privileged grant runs beside other Pods while no profile is `privileged_only` (above) |
| `scarab.nodeMetadata.block` / `.allowedOrgs` / `.addresses` | `true` / `[]` / see `values.yaml` | closes the cloud's node metadata service to step Pods with a NetworkPolicy; see [Node metadata](#node-metadata-scarabnodemetadata) |
| `scarab.build.processSandbox` | `"on"` | `"on"`: the build library's build steps run in a Pod with its own user namespace (`hostUsers: false`, `procMount: Unmasked`), so BuildKit runs each Dockerfile `RUN` in its own PID namespace. Needs user namespaces for Pods: Kubernetes 1.33 or later (1.30 to 1.32 with the `UserNamespacesSupport` and `ProcMountType` feature gates on), containerd 2.0 or later with runc 1.2 or later, Linux 6.3 or later. On a cluster without them every build step fails with a message naming this value, at once when the server can read the node's events, otherwise after the step's start deadline. Build Pods are made for the sandbox; Scarab's build library from scarab-ci/image@cf12cc9 fails rather than build without it there and confirms it in a `process_sandbox` result, and a build step whose library does not confirm it (an older one, or another publisher's) is named on its Run. At start the server checks with a dry-run create and warns in its log and to org admins; the check changes nothing. A placement that sets `hostNetwork`, `hostPID`, `hostIPC` or `volumeDevices` (none of which Kubernetes allows with `hostUsers: false`) fails build steps before their Pod is created. Ids inside BuildKit run 0 to 65534, so a layer with files owned by 65535 is expected to fail. An org's build library from before scarab-ci/image@de22864 keeps BuildKit's no-sandbox flag in this Pod; move each org's to cf12cc9 or later. `"off"`: the build Pod of 0.11.1. Quote both: YAML reads a bare `on`/`off` as `true`/`false`, which mean the same (`SCARAB_BUILDKIT_PROCESS_SANDBOX`). See the docs page *Build steps and user namespaces* |
| `workspace.enabled` | `true` | the ADR-0061 workspace service; renders only when a workspace token secret exists (above) |
| `workspace.dataDir` | `/var/lib/scarab/cas` | where the warm tier's PVC is mounted (`SCARAB_WORKSPACE_DATA_DIR`) |
| `workspace.extraSecretKeys` | `[]` | keys of the Secret the Depot gets besides the ones it reads (above) |
| `workspace.persistence.size` / `.storageClass` | `20Gi` / cluster default | the warm tier's volume — bounded by SPACE via the LRU sweep (git-bug cba7165); prefer local disk (above); must keep `user.*` extended attributes (ext4 and xfs usually do, NFS and EFS usually do not), without which a Cache restore is a miss unless the Org also published all of that Cache (above) |
| `workspace.warmBudgetBytes` | `""` = 90% of the volume | warm space bound in plain bytes on disk (`SCARAB_WORKSPACE_WARM_BUDGET_BYTES`); the sweep evicts to 80% of it, committed-durable content first |
| `workspace.warmMinFreeInodesPercent` | `""` = 10 | share of the warm volume's inodes the sweep keeps free (`SCARAB_WORKSPACE_WARM_MIN_FREE_INODES_PERCENT`, 0 to 99); under it the sweep evicts even with bytes under budget. Dedicated volume only (it counts the whole filesystem); `0` turns it off, as on a shared disk; a filesystem with no fixed inode table has no floor |
| `workspace.fetcherImage` | `""` (`ghcr.io/thulasi-ram/scarab-wsfetch:<image.tag or appVersion>`) | the fetch init container and drain helper in every workspace Step Pod (`SCARAB_WSFETCH_IMAGE`); a whole image reference to use another |
| `workspace.blobAuthz` | `""` = `enforce` | which stored files a Step's Depot credential may read by content hash (`SCARAB_DEPOT_BLOB_AUTHZ`, ticket 52ef3aa). `enforce`: those of its own inputs and Caches, 403 for any other. `log`: the same check, but such a read is counted in `scarab_depot_blob_authz_would_deny_total` and served. `off`: no check. Under `enforce` and `log`, a Step whose input is gone from the warm tier, the packs and the cold tier gets a 500 for a blob the Depot has not already allowed it, where `off` would serve a blob that still exists |
| `workspace.replicaCount` | `1` | one per failure domain; above 1, one Service per replica carries each Cache to its home replica (above) |
| `workspace.podAnnotations` | `{}` | annotations on the workspace Pods only, over the shared `podAnnotations` (above) |
| `workspace.podSecurityContext` | `{fsGroupChangePolicy: OnRootMismatch}` | merged over the shared `podSecurityContext` for the workspace Pods (above) |
| `workspace.podDisruptionBudget.enabled` / `.minAvailable` / `.maxUnavailable` | `false` / `1` / `""` | a PodDisruptionBudget for the workspace StatefulSet; `maxUnavailable` wins when set. At one replica, `minAvailable: 1` blocks node drains (above) |
| `scarab.depotOutageWaitSecs` | `""` = 1800 | how long a Step waits for an unavailable Depot before it fails (`SCARAB_DEPOT_OUTAGE_WAIT_SECS`); `0` turns the wait off |
| `workspace.homeUrlTemplate` | `""` = `http://<fullname>-workspace-{ordinal}.<ns>.svc` | one replica's URL with `{ordinal}` (`SCARAB_WORKSPACE_HOME_URL_TEMPLATE`); set it only beside `scarab.workspaceUrl` in a split install |
| `secrets.workspaceTokenSecret` | — | HMAC secret for the workspace token; MUST differ from `resultsTokenSecret` (above) |
| `scarab.workspaceUrl` | — | override the in-cluster workspace Service URL (split installs) |
| `rbac.create` | `true` | Role/RoleBinding for Pod execution |
| `plugins.enabled` | `false` | the ADR-0072 plugin runtime + CredentialBroker (above) |
| `plugins.namespace` / `.createNamespace` | `scarab-plugins` / `true` | the shared plugin namespace; must enforce Pod Security `restricted`. A namespace of its own: the render fails on the release namespace, `scarab.namespace`, `default` or `kube-*` |
| `plugins.brokerPort` | `8090` | the broker listener and its ClusterIP Service port |
| `plugins.probeImage` | `""` = `busybox:1.36.1@sha256:73aa…` | the isolation probe's and the per-Pod self-check's image; digest-pin an override |
| `oauthServer.enabled` / `secrets.oauthRefreshKey` | `false` / `""` | the OAuth authorization server for plugin endpoints; the key (at least 32 random bytes, the same on every replica) derives refresh secrets. The render fails without it unless `secrets.existingSecret` is set, which must then hold `SCARAB_OAUTH_REFRESH_KEY` |
| `events.webhook.url` / `secrets.eventsWebhookSecret` | `""` / `""` | the address Scarab sends events to, and the key that signs them (`whsec_` and 24 to 64 random bytes in base64; `<new>,<old>` while you change it). Empty sends nothing. The render fails on an address without a key unless `secrets.existingSecret` is set, which must then hold `SCARAB_EVENTS_WEBHOOK_SECRET`. See [Sending events](https://thulasi-ram.github.io/scarab-ci/usage/sending-events/) |
| `events.webhook.name` / `events.webhook.startFrom` | `""` = `webhook` / `""` = `now` | what Scarab keeps its place in the logs under, and where a new name starts: `now`, or `beginning` for everything still stored |
| `scarab.accessLog` | `sensitive` | write a line to the server's log for each sensitive read: `sensitive`, or `off` for none. See [The access log](https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#the-access-log) |
| `metrics.port` | `9090` | the port of the server's `/metrics`, on the ClusterIP Service `<fullname>-metrics`; the API's port answers 404 for it. Empty leaves it on the API's port, for whoever can open the web UI. See [Who can read them](https://thulasi-ram.github.io/scarab-ci/usage/metrics/#who-can-read-them) |
| `serviceMonitor.enabled` / `serviceMonitor.interval` | `false` / `30s` | a ServiceMonitor for the server and one for the Data Depot, for the Prometheus Operator. See [Metrics and alerts](https://thulasi-ram.github.io/scarab-ci/usage/metrics/) |
| `prometheusRule.enabled` / `.labels` / `.selector` / `.rules.<name>.enabled` | `false` / `{}` / `""` / `true` | alerts for the Prometheus Operator. `selector` is for an install whose metrics are not read through the chart's ServiceMonitor; without either the render fails. See [Alerts](https://thulasi-ram.github.io/scarab-ci/usage/metrics/#alerts) |
| `plugins.trustedPublishers` | `[]` | image repositories (`registry/namespace/name`, compared whole) a plugin that registers an endpoint (`trusted_service`) may run from, pinned by digest; empty trusts none |
| `plugins.frameOrigin` | `""` = the web UI's origin | the origin (`https://host[:port]`) plugin pages are served from in their frames on the Run page (`SCARAB_PLUGIN_FRAME_ORIGIN`); the frame URLs, the frames' CSP and the web UI's `frame-src` use it |
| `ingress.enabled` | `false` | expose the HTTP API. The web UI, the CLI and the results sidecar name a Step by its key and need nothing from the proxy; an API caller that sends a Step id holding `/` needs a proxy that passes `%2F` on unchanged (with Envoy Gateway, `escapedSlashesAction: KeepUnchanged` in a `ClientTrafficPolicy`) |
| `scarab.resultsApiUrl` | `""` = `http://<fullname>.<ns>.svc` | where step Pods post results; leave it empty, or point it at the in-cluster Service, not at a gateway that redirects or rewrites paths |
| `service.type` / `service.nodePort` | `ClusterIP` / `""` | the API Service; with `NodePort`, `nodePort` fixes the port (empty => assigned) |
| `command` / `args` | `[]` / `[]` | override the server container's entrypoint and arguments; empty => the image's |
| `extraVolumes` / `extraVolumeMounts` | `[]` / `[]` | volumes added to the server Pod and mounted in its container, after the chart's own |
| `workspace.command` / `workspace.args` | `[]` / `[]` | the same override for the workspace container |
| `workspace.extraVolumes` / `workspace.extraVolumeMounts` | `[]` / `[]` | the same for the workspace Pod; Pod template only, never `volumeClaimTemplates` |

See `values.yaml` for every value. Every value maps to a `SCARAB_*` env var
read by `crates/scarab-server/src/base/config/`. `SCARAB_GITHUB_WEBHOOK_SECRET`
(`secrets.githubWebhookSecret`) verifies `/webhooks/github`. Each Forgejo
connection has its own webhook secret, kept in the secret store, and its hooks
post to `/webhooks/forgejo/<connection id>`. `SCARAB_FORGEJO_WEBHOOK_SECRET`
(`secrets.forgejoWebhookSecret`) verifies only the old shared `/webhooks/forgejo`,
for hooks not yet moved to their connection's endpoint; that endpoint closes
seven days after the upgrade to 0.14.0, so unset the value once no start lists
a repository whose hook has not moved. Supply either as a key of your own
`secrets.existingSecret` instead.

## References

- [ADR-0005 — Tenancy & deployment; Kubernetes as the only backend](../../../docs/adr/0005-tenancy-and-k8s-only.md)
- [ADR-0016 — Code architecture: hexagonal + adapter crates + converged binary](../../../docs/adr/0016-code-architecture.md)
- [ADR-0046 — Forge auth is adapter-internal; GitHub + Forgejo adapters in v1](../../../docs/adr/0046-forge-auth-and-multi-adapter.md)
- [ADR-0048 — Fail-closed startup](../../../docs/adr/0048-fail-closed-startup.md)
- [ADR-0049 — Identity & access: forge-agnostic OAuth/OIDC login](../../../docs/adr/0049-identity-and-access.md)
- [ADR-0061 — Workspace data path: workspace service + node driver, lazy materialisation](../../../docs/adr/0061-workspace-data-path.md)
- [ADR-0062 — Workspace Export: laziness without a node driver (the Farm and Export rungs)](../../../docs/adr/0062-workspace-export-lazy-without-node-driver.md)
- [ADR-0072 — Plugins: a governed extension point](../../../docs/adr/0072-plugins-a-governed-extension-point.md)
