# 0090. Cloud identities

- **Status:** Accepted
- **Date:** 2026-12-09
- **Deciders:** thulasi.ram (architect)
- **Builds on:** [0037](0037-environment-governance.md) (Environments, scoped secrets),
  [0072](0072-plugins-a-governed-extension-point.md) (plugins hold no long-lived credential; the broker),
  [0086](0086-agents-reach-scarab-through-a-plugin-endpoint.md) (closed set of extension points)
- **Replaces:** the per-step OIDC token (`SCARAB_OIDC_TOKEN_FILE`) and its public issuer
- **Tickets:** see the cloud identity tickets in git-bug

> **Note (2026-12-29):** [0105](0105-a-cloud-identity-can-have-several-targets.md) changes two things here. An identity can
> have several named targets, each with its own settings or audience, in place of one set. A
> certificate can then carry the target's name in UID, and a token in the claim `scarab.target`.
>
> **Note (2026-12-29):** [0107](0107-a-cloud-identity-can-be-usable-before-approval.md) makes one exception to a cloud
> identity being Environment authority: a Step that uses only identities an org admin marked usable before approval waits
> for no approval. Their certificate's OU and token's `scarab.environment` say `before-approval-<Environment id>`.

## Context

Today every Step that passes the launch checks gets an OIDC token at `SCARAB_OIDC_TOKEN_FILE`,
whether it needs one or not. A cloud trusts that token by fetching Scarab's JWKS from a public
URL, so an install has to publish its issuer on the internet. Steps that use AWS without the
token use a ServiceAccount from a placement profile (IRSA), and every Step on that profile gets
the same role.

The owner's rule (2026-12-09): Scarab hands each Step only the cloud role it asks for; it works
on AWS, GCP and other providers; and it is internal, with no public URL.

A cloud can trust a credential without fetching anything: the key or CA is uploaded to the cloud
once. AWS IAM Roles Anywhere takes an uploaded X.509 CA (a trust anchor, one per account and
region). GCP Workload Identity Federation takes an uploaded JWKS (one per provider). Vault,
Kubernetes and OCI take uploaded keys too. Azure takes a certificate only per app registration,
so it is deferred.

## Decision

### A cloud identity is a governed resource that a Step asks for

- A **cloud identity** is a named record defined at a secret scope (Org, Project, Environment,
  Environment+Project), resolved most specific first like a secret. It holds its form (`token`
  or `certificate`), the token audience or the plugin that serves it, and that plugin's settings
  (for AWS: role, profile and trust anchor ARNs and the region). Core keeps the settings as
  opaque values; only the plugin knows what they mean.
- Each identity has an opaque id. The id is the credential's subject, so the subject reveals no
  repository or ref and cannot be guessed. Scope, name and form are fixed at creation: moving an
  identity to another scope creates a new one with a new id, so the cloud's trust rule has to be
  changed on purpose.
- A Step asks for identities by name: `identities: [deploy-aws]`. A Step that asks for none gets
  nothing.
- In an Environment-governed Run, a cloud identity is Environment authority: the Environment's
  allowed refs, approval gate and fork pull request rules apply to it unchanged, and every launch
  is admitted again.
- In a Run with no Environment, a Step can use an identity defined at Org or Project scope (sccache
  on S3, private image pulls, a read-only role for pull request builds). It gets one only when it
  builds the repository's own code: not for a fork, a comment-triggered Run, or a follow-up of a
  fork's Run. These are the rules the per-step OIDC token's `env=none` subject used. The
  credential names the Environment as `none`, so a trust rule that pins an Environment never
  matches it.
- Library Steps never name identities. A Library declares a slot and the invoking Pipeline binds
  an identity to it, as `registry_auth` works (ADR-0084).
- Creating, changing or deleting an identity needs a step-up, and Administer on its Project for
  Project scope or on the Org for any scope that names an Environment. Otherwise a Project admin
  could define an Environment+Project identity that wins over the Environment's own and send an
  approved deploy to an account they own.

### Scarab signs a short credential for one Step

- Each install has two signing keys used for nothing else: an RSA key for tokens and a CA for
  certificates. They are files mounted from a Kubernetes Secret, never stored in Postgres. A key
  file may hold several keys (the first signs, all are published), so keys rotate without a gap.
  `scarab identity export` prints the JWKS and the CA bundle. The operator uploads them to the
  cloud once; nothing is fetched from Scarab.
- The issuer is a string that starts with `https://` (GCP requires that form) and is never fetched.
- A token carries the identity id as `sub`, the identity's `aud`, and claims for the org,
  Project, Environment, Run, attempt and Step. It lives 10 minutes.
- A certificate is signed from a CSR the plugin sends for each exchange, so no private key leaves
  the plugin. Core ignores the CSR's subject: CN is the identity id, OU the Environment's id (or
  `none`), O the org. It lives 5 minutes. The CA has `pathLen=0`.
- The Environment's id is opaque and fixed when the Environment is created, never its name: an
  Environment deleted and re-created under the same name does not inherit cloud trust.
- The cloud's trust rule pins the identity id and the Environment id. Without the identity pin,
  any identity in that Environment could assume the role. The plugin's docs give the exact rule.

### Core delivers tokens; a plugin serves clouds that need an exchange

Core has no cloud-specific code. Cloud specifics live in plugins.

- **Token form, no plugin.** Core writes the token to `/scarab/identity/<name>/token` in the
  Step's Pod and replaces it at half its life. GCP reads it through an `external_account`
  config with a file credential source; Vault and Kubernetes token auth read it the same way.
- **Certificate form, through a plugin.** A new extension point, `step_credential`, behind its
  own capability: the plugin sends a CSR, core signs it, and the plugin exchanges the certificate
  with the cloud and returns the credential document the Step's SDK reads. The certificate and
  its key never reach the Step container.
- **Environment variables are bindings.** The plugin's manifest names each variable and binds it
  to a value core supplies: the credential server's address, its token file, or one of the
  identity's settings. The plugin never chooses a value. Core refuses loader, proxy and endpoint
  names (`LD_*`, `*_PROXY`, `NODE_OPTIONS`, `BASH_ENV`, `*_ENDPOINT_URL`, `*_CA_BUNDLE`, and the
  like), because a plugin that could set them would run code in, or redirect, a Step that holds
  the Run's secrets.
- **Passthrough connection with exchange rules.** The plugin reaches the cloud through a
  PluginConnection with a fixed destination and no credential. (Amended below: the host may
  have one checked blank.) The manifest declares each request
  the plugin may send: method, path, and every body field and header, each bound to an identity
  setting, the certificate core issued for this exchange, or a constant. The broker refuses a
  request with any other field, value or header, and journals every call. The destination host
  alone does not pin the cloud account (`rolesanywhere.<region>.amazonaws.com` serves every
  account), so the bindings are what stop a plugin sending a credential to another account. Core
  checks names and values only; it does not know what they mean.
  > **Amended 2026-12-22 (git-bug b4f62b0).** The approved manifest may declare the host with one
  > blank, such as `rolesanywhere.{region}.amazonaws.com`, so one installation serves many regions.
  > Core fills the blank from the identity's own setting, never from the plugin's request, and only
  > with one DNS label that matches the manifest's pattern. An org admin still binds the connection,
  > and binds it again when an upgrade changes the host. An exchange declares one host form: AWS
  > China and FIPS endpoints do not fit AWS's form. China is not supported; FIPS needs an
  > installation of its own, bound to a fixed host.
  >
  > **Also amended 2026-12-22 (git-bug b4f62b0).** The manifest may declare response headers for the
  > broker to pass back to the plugin, for a cloud that names its error in one. An org admin approves
  > them with the rest of the manifest. When an exchange fails, the Run page shows only what core
  > itself saw from the cloud: the status and the declared error type. The plugin's own words stay in
  > the server log, because they are text the plugin chose and could carry a credential.
- **AWS** (`scarab-ci/plugin-aws`): the plugin calls Roles Anywhere `CreateSession`, with the
  role, profile and trust anchor bound to the identity's settings. Core refreshes about every 7
  minutes. A credential server container in the Pod serves the credential document on
  `127.0.0.1` to the AWS SDK's container credential provider, checking a token file mounted only
  in the Step container. It starts as the first native sidecar, behind a startup probe, so no
  service container can take its port first; a restart fails the Step.
- **Refresh.** One term-fenced lease per Attempt owns the refresh, on any server replica. The
  first exchange happens before the Pod is created; if it fails, the launch fails as an
  infrastructure failure and can be retried. Refresh runs only while the Attempt runs, and only
  replaces the Pod's Secret, never creates it, so a deleted Pod's Secret does not come back. A
  failed refresh is recorded on the Attempt with the time the credential expires.
- Values are written to one Kubernetes Secret per Pod, mounted as a whole volume so the kubelet
  updates the files. Each value is recorded in the Value ledger before it is written, so logs
  are redacted.

### The per-step OIDC token goes away

`SCARAB_OIDC_TOKEN_FILE`, the token minted for every eligible Step and the chart's public issuer
settings are removed. The rules that chose the `env=none` subject stay, for identities in Runs
with no Environment. To upgrade: create a `token` identity with the audience, upload the JWKS
from `scarab identity export` to the cloud, change the trust rule to the identity id, and add
`identities:` to the Steps that need it.

## Consequences

- A Step gets a cloud role only by asking for it, and only through the Environment's rules or,
  with no Environment, the rules for the repository's own code.
- No public URL, and no cloud key in Scarab.
- One upload per AWS account and region or per GCP provider, not per identity. An AWS account can
  hold more than one trust anchor, which is how the CA rotates.
- Credentials cannot be revoked once issued. How long a leaked one works is set by the cloud, not
  by Scarab: on AWS, the Roles Anywhere profile's `durationSeconds`, which must be 900 (the plugin
  docs say so; core cannot check it); on GCP, the access token GCP issues for the exchange, about
  an hour. The 10-minute token and 5-minute certificate only bound when a new exchange can start.
- The plugin sees the cloud credentials it obtains. It can send them only in requests whose every
  field the manifest pins, and it can return to a Step only strings it received in that same
  exchange: core refuses a credential document holding a long string that none of the
  exchange's passthrough responses carried. It can still show them in its own UI frame.
  > **Amended 2026-12-22 (git-bug b4f62b0).** Only the exchange's successful responses count as a
  > source of credentials. The strings of a response in which the cloud refused, and the values of
  > declared response headers, do not count, so a document that holds a long one is refused.
- Anyone who controls the Scarab server or its signing keys can sign for any identity. The keys
  are per install.
- The Step container holds the credentials it was given, so every process in it can use them.
- A privileged container can read every Secret volume on its node. A privileged grant will
  require a placement profile marked isolated, which protects secrets and identities alike.
- Shared IRSA ServiceAccounts on placement profiles and the node metadata endpoint still give
  roles outside this model. Blocking metadata access for step Pods and governing placement
  ServiceAccounts follow once the AWS plugin exists.
- Azure is not covered.
