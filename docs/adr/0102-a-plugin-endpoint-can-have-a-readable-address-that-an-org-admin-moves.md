# 0102. A Plugin endpoint can have a readable address that an org admin moves

- **Status:** Accepted
- **Date:** 2026-12-23
- **Deciders:** thulasi.ram (architect)
- **Builds on:** [0086](0086-agents-reach-scarab-through-a-plugin-endpoint.md) (Plugin endpoints, OAuth grants),
  [0073](0073-step-up-confirmation.md) (passkey confirmation)
- **Changes in 0086:** §1 (the installation's id is the only way to name an endpoint), §7 (what protected
  resource metadata says), §11 (how an uninstall ends grants)
- **Tickets:** git-bug 6cba003, e2b1bc6, 481293e

## Context

People connect claude.ai to the MCP Plugin at an address that holds the installation's random id:

```
https://scarab.example.com/v1/orgs/acme/plugin-installations/7fa20c91be/endpoints/mcp
```

The id survives an upgrade. It does not survive removing the Plugin and installing it again, so after that
everybody has to find the new address and set up their app again.

Today a token, a code and a refresh are matched to the installation through that URL alone. The grant stores
the installation's id and nothing compares it. That is safe only because the id in the URL dies with the
installation. An address that can move needs the comparison.

### Example

1. Amy, an admin of `acme`, opens the Plugin `mcp` and sets the address `mcp`. She confirms with her passkey.
   People can now use `https://scarab.example.com/v1/plugins/acme/mcp`. The long address still works.
2. Ben adds the new address to claude.ai and consents.
3. Amy removes the Plugin. Ben's connection ends. The address is listed under "free addresses" and answers
   nothing.
4. Amy installs the Plugin again. The name `mcp` is used up, so the installation is called `mcp-2`. She points
   the address at it with her passkey.
5. Ben's app keeps the same address and asks him to authorize again. The page names `mcp-2`.

## Decision

### 1. The address

```
https://<host>/v1/plugins/{org}/{label}
```

A **PluginEndpointAddress** is a label of an Org that points at one endpoint of one of its installations. The
label is not the installation's name, and installation names stay single-use.

An Org admin creates it, points it at another installation of the Org, or stops using it. Each asks for a
passkey every time and writes an event to the Org's security log, in the transaction that makes the change.
The Plugin has no say: its manifest cannot name or ask for an address.

- **A label is a DNS label**, as an installation name is: 1 to 63 lowercase letters, digits or `-`. Nothing in
  it needs escaping in a URL or a header, and two labels cannot differ only in case.
- **No label is reserved.** Nothing else is served under `/v1/plugins/`, and the admin routes live under
  `/v1/orgs/{org}/`, so a label cannot hide a route.
- **An endpoint has at most one address**, so the Plugin's page shows one. An endpoint that has one takes
  another only after it stops using the first.
- **A label is never deleted.** After its Plugin is removed, or an admin stops using it, it stays in the Org's
  list and answers nothing until an admin points it at a Plugin.

**The admin chooses the endpoint.** With one endpoint in the manifest there is nothing to choose. With
several, the dialog lists their paths. A "main endpoint" marker in the manifest would let the Plugin move the
address at an upgrade.

**Org names.** Creating an address needs an Org name of `[A-Za-z0-9._-]` only, and no other Org on the server
whose name differs only in case. Other Orgs keep the long address. Nothing folds case: `/v1/plugins/Acme/mcp`
and `/v1/plugins/acme/mcp` are different addresses. A twin that appears later stops new addresses in both Orgs;
existing ones keep working and can be moved. Otherwise anyone who can add an Org could end another Org's address.

### 2. A grant belongs to one installation

A code, a grant, its access tokens, its refresh secret and a DelegatedCallerHandle belong to one installation
id. For both kinds of address, each check reads what the address points at now and compares:

| Check | Not the grant's installation or endpoint |
|---|---|
| a request to the endpoint | 401, as for an unknown token |
| a code exchanged for a token | `invalid_grant` |
| a refresh | `invalid_grant`, and the grant is revoked |
| each PluginApi call with a handle | refused |

A code and a grant also store the endpoint's path, so an address moved to another endpoint of the same
installation ends its grants too.

**Moving an address gives the new Plugin nothing.** The move revokes every grant made at the address, and its
tokens, and deletes every code not exchanged yet, in the same transaction. It finds them by the address's path,
so also the ones made while the server had another public URL. Everybody authorizes again, also when the address
moves back later. The comparison above is what the rule depends on: a consent that finishes during the move
leaves a grant for the old installation, which no check accepts.

An uninstall revokes the installation's grants, and deletes its codes, in its own transaction, also while the
OAuth server is off.
Before, this was a separate write that could fail.

**The consent page and a move.** The page sends back the installation id it showed, and the passkey confirms
the whole request. If the address points elsewhere by then, the consent is refused with 409 and the page loads
again.

**The long address is a separate resource.** A token for one is refused at the other, and no check translates
between them. The request limits count by installation, so a second address does not double them.

### 3. What a caller without a token learns

Without a token the readable address says the same whether or not the Org, the label or the Plugin exists.

- **The endpoint** answers 401 before it reads anything about the address.
- **The discovery document** (RFC 9728) is built from the request alone, with no database read:

  ```json
  {
    "resource": "https://scarab.example.com/v1/plugins/acme/mcp",
    "authorization_servers": ["https://scarab.example.com"],
    "bearer_methods_supported": ["header"]
  }
  ```

  It has no `scopes_supported`, and the 401 names no scope. It answers 200 while the Plugin is killed. A path
  whose Org or label breaks the character rules of §1 is a 404, which depends on the request alone.
- **While the OAuth server is off**, all of it is 404, as for the long address.

**Why no scopes.** The list comes from the Plugin's manifest, so it would say which Plugin answers. RFC 9728 §2
recommends the field and does not require it. The MCP specification (2025-11-25) tells a client that finds no
scopes to leave `scope` out of its request. Scarab then offers everything the endpoint can be granted, and the
person chooses on the consent page. The token response lists what they chose.

**After sign-in.** A person with no role in the Org gets 404 at the consent page, whether or not the address
exists. A member can find out which labels exist by trying them.

**The metadata URL in a 401** is percent-encoded for both addresses (git-bug 481293e). Today a quote in the
long address's Org part can add parameters to the header.

### 4. The consent page warns about links

The first line of every consent page, for both addresses, is:

> **Only continue if you started this yourself.** If someone sent you this link, you would be giving them your
> access.

An outsider can guess a readable address, start a connection in their own app and send the consent link to a
member. The page is real, and a member who confirms gives the outsider's app their access. The passkey does
not stop a person who was talked into it. The owner accepted this. It holds today for anyone who knows the
long address.

### 5. Upgrades, the kill switch, several servers

**An upgrade** never moves an address.

- A version without the endpoint: the address still points at it and answers 404 to a token holder, as the long
  one does. The grants end at their next refresh. The upgrade review names the address, and the admin can point
  it elsewhere.
- A version that changes what the endpoint does: grants stay and never widen. An endpoint operation that is new
  or changed already needs a passkey from the admin.

**The kill switch** works as for the long address: 503 to a token holder, and the address and grants stay. The
state is the installation's, so there is no second switch to forget.

**Several servers.** Every request reads the address from Postgres and no server caches it, so the first
request after a move sees it on every server. A request already at the old Plugin may finish. Its token is
revoked, so its next PluginApi call is refused.

**Two admins at once.** Each change of an address adds one to its version, and a move or a stop names the
version the admin saw. If the address changed since, also when it points at the same Plugin again, it is refused
with 409 and changes nothing. A move also locks the target installation, so an uninstall or
an upgrade of it waits, or the move finds it changed.

### 6. How many people are connected

The Plugin's page and the move dialog say how many people are connected through the address: the different
people with a grant for this address and installation that has not ended. A person with two apps counts once.

For an address whose Plugin was removed, or that was stopped, the number is the people whose grants ended with
it. Revoked grants are kept, so it can be counted. The page shows the number and no names.

### 7. When the Org's connection goes

A label belongs to the Org record, which outlives its forge connections. After the last connection is removed,
the Plugins, their addresses and the grants stay, as members and secrets do.

An account that later takes the name does not get the Org. Scarab already refuses to join an existing Org by
name: an installation delivery must show the same forge account id, and an Org that no connection serves cannot
be assigned one. Addresses need no rule of their own.

## Consequences

- An app keeps its own settings per address, for example "always allow this tool". After a move the new Plugin
  gets them. Scarab cannot see or reset them, which is one more reason that a move needs a passkey.
- An endpoint request costs one more read by primary key for the address and one for the grant.
- During a rolling upgrade to the first version with this, servers of the older version answer 404 at a readable
  address. Set the first one after the upgrade.
- We have not tried how claude.ai behaves when an address moves. By the specifications it gets a 401, fails to
  refresh, and starts the consent again. The check belongs to the release's manual test.

## Alternatives considered

- **The installation's name in the URL.** Names are single-use, so a reinstall would still change the address.
  Reusing a name would hand the old Plugin's storage and audit trail to the new one.
- **A hash of the name.** The same limits, and nobody can read it.
- **A random alias that can move.** It tells an outsider nothing and needs none of §3. The owner wants an
  address a person can read and type.
- **Keeping the id on a reinstall.** The id names the Plugin's Kubernetes identity and its records. Two
  installations would share them.
- **A separate host for Plugins.** Another DNS name, certificate and ingress for every install, and the address
  would still change.
- **`/plugins/{org}/{label}` at the top level.** The web UI serves `/{org}/{repo}/{tab}` there, and a forge
  organization can be called `plugins`.
- **All delegable operations as `scopes_supported`.** The same for every address too, but a client asks for all
  it finds there (MCP), and it would list operations that the Plugin does not have.

Deleting a label for good, and addresses in the Helm values (0101), are not decided.
