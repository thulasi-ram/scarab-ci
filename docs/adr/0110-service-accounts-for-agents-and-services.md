# 0110. Service accounts for agents and services that act for no one person

- **Status:** Accepted
- **Date:** 2027-01-01
- **Deciders:** thulasi.ram (architect)
- **Builds on:** [0049](0049-identity-and-access.md) (roles), [0069](0069-identity-links.md) and [0080](0080-principals-have-an-internal-id.md) (Principals),
  [0073](0073-step-up-confirmation.md) (passkeys), [0078](0078-the-environment-adds-its-approval-gate.md) (the Environment approval gate),
  [0086](0086-agents-reach-scarab-through-a-plugin-endpoint.md) (PrincipalTokens, plugin endpoints, Fork Run approval)
- **Changes in 0086:** a third kind of PrincipalToken, `service`; a plugin endpoint accepts it beside `oauth`; an `issued` token can say that an
  agent or a service uses it
- **Changes in 0078:** a Run that a service account asked for needs the approval of two people

## Context

Every token in Scarab belongs to a person. It can do at most what that person can do at the time of the call, and it stops working when the
person loses access. That is right for an agent that works for one person. It is wrong for one that does not:

- **An agent in a team's channel.** Claude Tag, in a Slack channel, uses one credential for everybody there. Its documentation says that
  anyone in the channel can ask it to act with that credential, and that its signed token does not name the person who asked.
- **A service.** A monitoring system reads the status of Runs. Nobody is behind a request.

### Example

Alice connects Scarab to the agent in `#payments` with her own sign-in. Bob writes "@Claude deploy". The Run says that Alice started it.
When Alice leaves Acme, the agent stops, and so does the monitoring that used her API token.

The way around it today is a forge account made for the bot, which signs in to Scarab as a person would. Scarab then treats it as a
person: it can approve gates, give secret inputs and be named as an approver.

## Decision

### 1. One question decides: does one person stand behind each request?

| | For a person | Service account |
|---|---|---|
| When | one person stands behind each request | nobody does, or anyone of a group |
| Credential | a connected app (`oauth`), or an API token (`issued`) | a service account token (`service`) |
| May do | at most what the person may, at the time of the call | what its own role allows |
| Recorded as | "alice via claude.ai" | `service:acme/claude-payments` |
| When the person leaves | it stops | it goes on |

An agent for one person needs no service account. One agent can use both: in a channel it sends the service account's token, and in a direct
message the person's. Scarab goes by the token that arrives.

### 2. A service account is a Principal of one org

It is a Principal (0080) with the kind `service_account`; every other Principal has the kind `person`. It has:

- an id, as every Principal has, and the handle `service:<org>/<name>`, which never changes and is never given out again. A login provider
  cannot have the id `service`;
- a **contact**: a person or a group to ask about it. The contact gives it no access and gets none from it;
- **roles in its own org only**, on the org or on single repositories, up to Writer. A grant of Admin or Owner, or one in another org, is refused.

It has no sign-in identity, session or passkey. It cannot be linked or merged, and it cannot be named where a setting names people: as an
approver, a group's member, a maintainer of an Environment or an owner of the install.

Nobody can act as a service account. There is no permission to impersonate one: a person has their own access.

It is not the identity of a Plugin (`plugin:<name>`), which an installation has and which stays as it is.

### 3. An org admin creates it and its tokens

Creating one, giving it a role, and making a token each take an org admin in a signed-in browser, with a passkey. A token cannot do any of them.
Removing a role, revoking a token, and disabling or deleting a service account take an org admin and no passkey, as they only take access
away. All of them are in the org's security events.

Disabling stops its tokens until it is enabled again, which takes a passkey. Deleting revokes its tokens and removes its roles. The record
stays, so that old Runs still show its name.

The org's page lists each service account with its contact, its roles, its tokens and when it was last used. It warns when the contact has no
access to the org any more.

### 4. Its token

A `service` token (`scarab_sat_`) is shown once, stored as a hash, and lasts 1 to 365 days. It can do what its operation list, its role ceiling
and the service account's role at the time of the call all allow. Unlike for an API token, the operation list is required.

It works in one of two places, chosen when it is made:

- the public API, for a service or a script;
- **one plugin endpoint**, such as the MCP plugin's, for an agent. The form takes the place of the consent page and offers the operations that endpoint
  declares. The plugin gets a handle for the request and never the token, as with a connected app. The token is bound to the installation and
  the endpoint, so moving a readable address (0102) to another plugin does not take the token along. Plugin endpoints answer only where the operator has
  turned on Scarab's OAuth server, as today.

### 5. What it can never do

It has the limits of a connected app. It cannot approve a gate, give a secret input or upload a file, and it cannot create tokens. Where a person
would be asked for a passkey, it is refused, and nobody is sent a confirmation request. Fork Run approval counts a Run it starts as
started by an agent.

The code that tells an app from a person takes an unknown kind of token for an API token today. It has to name the kind `service`, and refuse a
kind it does not know.

### 6. It reads first

**Stage 1: reading.** A token's list can hold `repo.read`, `run.read`, `step.logs.read`, `step.workspace.read`, `run.artifacts.read` and, for the CLI's
`GET /v1/me`, `account.read`. The only role is Reader.
It cannot hold `run.files.read`: files that people give a Run as inputs stay with people and their own apps for now.

**Stage 2: acting.** Writer, and the operations to start, rerun, retry and cancel Runs and to reject a gate. It ships together with §7.

### 7. Two people approve what a service account asked for

Many orgs have a Policy that refuses the approval of the person who started the Run. With a service account that Policy lets everybody through:
Alice asks the agent to deploy, the Run says that `service:acme/claude-payments` started it, and Alice approves it. Scarab cannot see that she asked.

**The mark.** A Run is marked as asked for by a service account when one starts it, or asks for a Rerun, a Retry or a repeated gate check in it. The mark stays for
the life of the Run, also when a person reruns it later. A follow-up Run (`on: upstream`) has the mark of the Run before it.

**The need.** In a marked Run, an Environment approval gate needs what the Environment asks for, **and approvals from at least two different people**. An
Environment that asks for one approval then needs two, and one that asks for three still needs three. One of two people is then not the
person who asked. A person who approves for two entries of the approver list counts once.

**When it is checked.** At the gate, and again at each launch of a Step behind it. A Rerun does not ask the gate again when only the deploy Step is rerun.
So when Carol alone approved Bob's deploy and the agent then reruns it, the launch is refused, and the message says to rerun the gate. When two
people had approved, and their approvals are still valid, the Rerun launches.

- It is a setting of the Environment, on by default. An org admin turns it off with a passkey, or the Helm chart does for an Environment that the
  chart owns. A maintainer (0103) cannot turn it off, and a Project's overlay can only turn it on.
- The gate says: "A service account asked for this Run. Scarab does not know who asked it, so two people have to approve."
- When fewer than two people can approve, the gate waits and the Run page says so.
- It is core's rule and not a Policy. A Policy can refuse an approval. It cannot ask for one more: `require_approval` is not built.
- A server of an older version does not know the mark and would release a gate on one approval. Stage 2 therefore stays off until an operator
  turns it on, and the upgrade notes say to do that when every server runs the new version.

Policies get `run.service_account_asked` (true or false) at `run.create` and at `gate.resolve`. At `run.create` it is true for a follow-up of a marked Run too,
so an org that wants no service account near `prod` can refuse it there. A Rerun or a Retry makes no new Run and does not pass
`run.create`; for those the rule of two people holds.

### 8. An API token can say that an agent uses it

Scarab can tell a connected app from a person. It cannot tell who holds an API token, so an agent with Alice's token can give secret inputs as
Alice. Creating an API token now asks **who uses it**: "Me", or "An agent or a service, for me". The second has the limits of §5: it is still Alice's
and has at most her access. Runs and changes made with it record the choice, and Fork Run approval counts such a Run as started by an agent. The choice
cannot be changed later. Tokens that exist stay as they are. A request that does not answer the question is refused, so a script that
creates tokens through the API has to be changed.

## Not decided here

**Signing in without a stored token.** Some agents can prove who they are with a token their vendor signs; Claude Tag's names the Slack workspace
and channel. A service account could trust such an issuer, with the claims it must have, and trade the vendor's token for a Scarab token
of one hour. Nothing would be stored at the vendor. It needs its own ADR: which issuers an org may trust, how Scarab fetches their keys,
and what a wrong claim would let in.

## Consequences

- **Being in the channel is the access.** Everybody who can write there can read what the service account reads, logs included, without a role in
  Scarab. In stage 2 they can also cancel Runs, reject gates and start a Run that replaces waiting ones (0092), where its role and token allow it. The
  form says so. Use one service account for each channel or team, with roles on that team's repositories only.
- Scarab records which service account acted, and not who asked. The agent's own log is the place to look.
- An Environment without approvers has no gate, so in stage 2 a Writer service account can deploy there, as a person with Writer can.
- A channel agent with access to the forge can push a commit and start a Run that way. This ADR does not change that; the Run then names the forge
  account that pushed.
- All requests of one service account count as one caller's at a plugin endpoint (60 a minute), so a busy channel can reach that limit.
- A server of 0.36 does not know the kind `service` and refuses such a token. An API token marked as an agent's is a kind of its own, `agent`, so that 0.36
  refuses it too. Storing it the way tokens with an operation list are stored would not do: 0.36 accepts one that has both the mark and a list,
  and takes it for the person's own.
- The name "service account" is in our docs twice already, for the GCP one a Step can act as and the Kubernetes one a Pod runs as. Where they could
  be mixed up, the docs say "Scarab service account".
- When this is accepted, CONTEXT.md gets the term and the kinds of Principal.

## To check before stage 1 is built

We have read Claude Tag's documentation and tried nothing. It lists bearer tokens and fixed headers as ways to connect a tool. That one of them
reaches a remote MCP server with a token we made has to be seen once. If it does not, the agent uses the public API, or Scarab's token endpoint has to
take the client credentials grant.

## Alternatives considered

- **A service account under a person.** It would have the person's access and end with it, which is what a connected app and an API token are. A second name for
  that would hide the one difference that matters.
- **A bot account on the forge that signs in as a person.** It works today. Scarab cannot tell it from a person, so §5 and §7 cannot hold for it, and
  somebody keeps its password and passkey.
- **Impersonation, as in GCP.** Whoever may act as a service account gets its access, which then has to be watched as closely as the roles themselves.
  No use we know of needs it.
- **Ask the agent to say who asked.** The agent would write the name, and a log or a message can tell an agent what to write. It could be shown as a
  note. It cannot decide an approval.
- **Refuse that a service account starts a Run in an Environment with approvers.** Simpler than §7. It also refuses the plan that people would then approve,
  which is a reason to ask an agent in the first place. An org that wants this writes the Policy of §7.
- **Service accounts of the install, for all orgs.** One token would then reach several orgs, and no single org's admin could stop it.
