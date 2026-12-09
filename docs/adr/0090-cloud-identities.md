# 0090. Cloud identities

- **Status:** Proposed
- **Date:** 2026-12-09
- **Deciders:** thulasi.ram (architect)
- **Builds on:** [0037](0037-environment-governance.md) (Environments, scoped secrets),
  [0072](0072-plugins-a-governed-extension-point.md) (plugins hold no long-lived credential; the broker),
  [0086](0086-agents-reach-scarab-through-a-plugin-endpoint.md) (closed set of extension points)
- **Replaces:** the per-step OIDC token (`SCARAB_OIDC_TOKEN_FILE`) and its public issuer
- **Tickets:** see the cloud identity tickets in git-bug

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
  (for AWS: role, profile and trust anchor ARNs and the region).
- Each identity has an opaque id. The id is the credential's subject, so the subject reveals no
  repository or ref and cannot be guessed.
- A Step asks for identities by name: `identities: [deploy-aws]`. A Step that asks for none gets
  nothing.
- Only an Environment-governed Run gets identities, as with `secrets:`: a Pipeline that has
  `identities:` on a Step and no `environment:` gets a diagnostic. A cloud identity is
  Environment authority, so the Environment's allowed refs, approval gate and fork pull request
  rules apply to it unchanged, and every launch is admitted again.
- Creating, changing or moving an identity is a settings change that needs Administer on its
  scope and a step-up.

### Scarab signs a short credential for one Step

- Each install has two signing keys used for nothing else: an RSA key for tokens and a CA for
  certificates. `scarab identity export` prints the JWKS and the CA certificate. The operator
  uploads them to the cloud once; nothing is fetched from Scarab.
- A token carries the identity id as `sub`, the identity's `aud`, and claims for the org,
  Project, Environment, Run, attempt and Step. It lives 10 minutes.
- A certificate has the identity id as CN and the Environment as OU. It lives 5 minutes.
- The cloud's trust rule pins the identity id and the Environment.

### Core delivers tokens; a plugin serves clouds that need an exchange

- **Token form, no plugin.** Core writes the token to `/scarab/identity/<name>/token` in the
  Step's Pod and replaces it before it expires. GCP reads it through an `external_account`
  config with a file credential source; Vault and Kubernetes token auth read it the same way.
- **Certificate form, through a plugin.** A new extension point, `step_credential`, behind its
  own capability: core signs the certificate and calls the plugin, which exchanges it with the
  cloud and returns files and environment variables. Core accepts only the environment names the
  plugin's manifest declares and files under `/scarab/identity/<name>/`. The certificate and its
  key never reach the Step container.
- **AWS** (`scarab-ci/plugin-aws`): the plugin calls Roles Anywhere `CreateSession` for 15-minute
  STS credentials. Core refreshes them about every 7 minutes. A credential server container in
  the Pod serves them on `127.0.0.1` to the AWS SDK's container credential provider
  (`AWS_CONTAINER_CREDENTIALS_FULL_URI`), checking a token file mounted only in the Step
  container.
- Values are written to one Kubernetes Secret per Pod, mounted as a whole volume so the kubelet
  updates the files. Each value is recorded in the Value ledger before it is written, so logs
  are redacted.
- The plugin reaches the cloud through a **passthrough** PluginConnection: a fixed destination,
  no credential, `POST` allowed, every call journaled. The plugin signs with the certificate core
  gave it. Plugin Pods keep no direct egress.

### The per-step OIDC token goes away

`SCARAB_OIDC_TOKEN_FILE`, the token minted for every eligible Step, the `env=none` subject and
the chart's public issuer settings are removed. To upgrade: create a `token` identity with the
audience, upload the JWKS from `scarab identity export` to the cloud, change the trust rule to the
identity id, and add `identities:` to the Steps that need it.

## Consequences

- A Step gets a cloud role only by asking for it in an Environment-governed Run, and only the
  Environment's rules let it through.
- No public URL, and no cloud key in Scarab.
- One upload per AWS account and region or per GCP provider, not per identity.
- Credentials cannot be revoked once issued. A leaked AWS credential works for at most 15 minutes
  after its last refresh; a token for at most 10.
- Anyone who controls the Scarab server or its signing keys can sign for any identity. The keys
  are per install.
- The Step container holds the credentials it was given, so every process in it can use them.
- Shared IRSA ServiceAccounts on placement profiles and the node metadata endpoint still give
  roles outside this model. Blocking metadata access for step Pods and governing placement
  ServiceAccounts follow once the AWS plugin exists.
- Azure is not covered.

## Open, pending audit

- Refusing identities to Steps that come from an invoked Library.
- Keeping step Pods that hold identities off nodes that run privileged Steps.
