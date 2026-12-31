# 0108. A launch parameter can be a secret, and can be marked as JSON

- **Status:** Accepted
- **Date:** 2026-12-31
- **Deciders:** thulasi.ram (architect)
- **Builds on:** [0014](0014-secrets.md) (secrets), [0043](0043-launch-parameters-and-manual-dispatch.md)
  (launch parameters), [0078](0078-the-environment-adds-its-approval-gate.md) (the Environment approval gate),
  [0082](0082-a-log-part-redacts-a-values-tail-at-its-start.md) (log redaction), [0096](0096-file-parameters.md) (File parameters)
- **Changes in 0043:** §6 left secret parameters for later; this adds them
- **Ticket:** GitHub #412

## Context

A launch parameter is stored in clear text, shown on the Run and passed to Steps as an environment variable. So it cannot hold a
secret.

### Example

Acme has a Pipeline that sets a new password in an external secret store. A person starts it and has to give it the password. Today
they can type it in a `string` input, where everyone who can see the Run reads it; attach it as a file, which can be downloaded from
the Run; or save it as a Scarab secret first, which takes more rights and leaves a copy behind for a value used once.

Values like this are often JSON (`{"username": …, "password": …}`). So are values that are not secret, such as a deploy
configuration. A missing bracket shows up only when a Step fails to parse it.

## Decision

### 1. `type: secret`

```yaml
interface:
  inputs:
    - { name: new_password, type: secret }
    - { name: db_creds, type: secret, format: json }
steps:
  - id: rotate
    secrets:
      - input: new_password                        # /scarab/secrets/new_password
      - { input: db_creds, name: DB_CREDS }        # /scarab/secrets/DB_CREDS
```

- `input:` in a Step's `secrets:` names the parameter. A bare name stays a stored secret, so the two never mix, also when they have
  the same name. `name:` and `env: true` work as they do for a stored secret.
- Only a Step that names it gets it, as a file with the bytes that were sent. It is never in `SCARAB_PARAM_<NAME>`.
- The compiler refuses it in `${{ inputs.<name> }}`, `when:`, `approve_when`, `skip_when` and the concurrency key.
- It is always required, with no `default`, `options` or `validate:`. A Pipeline that has one may start only on `manual` or `api`.
  These are the rules of a file input (0096 §1).
- At most 8 in a Pipeline, 32 KiB each.
- A library cannot declare one yet.

### 2. `format: json` checks a value and changes nothing

It is allowed on `type: secret` and on `type: string`. The form, the CLI and the server refuse a value that is not valid JSON, before a
Run exists. For a secret the message names the input and never quotes the value. A `default` that is not valid JSON is refused at compile time.

Scarab does not read keys out of the value. A Step gets all of it, as a file for a secret and as it gets any other string for a
`string`, and reads what it needs, for example with `jq`.

### 3. It is governed like a stored secret, and needs no Environment

- A Pipeline with no `environment:` may use one. A stored secret needs an Environment because the Environment decides which Run gets
  it; here the person who starts the Run brings the value.
- In an Environment, no Step gets it before the approval. A Step that names one counts as using the Environment's authority.
- A Run of fork code does not get one: starting it with one is refused.

### 4. It is encrypted, and kept as long as a file input

The value is sealed before it is stored, in a table of its own, bound to its Run and its input name. The table takes part in
master-key rotation.

It is deleted when the Run ended longer ago than its pack retention (14 days by default, `SCARAB_RETENTION_PACK_DAYS` or the Run's
retention profile), unless the Run is pinned. This is the rule for a file input, so a Run's inputs expire together. The deletion does
not depend on `SCARAB_DEPOT_EXPIRY`: an operator who keeps old packs does not keep old passwords with them.

It is deleted at all, although it is encrypted, because the server can decrypt it, and because nobody has a page to
replace or remove a value that was typed into one Run. Backups of the database hold it until they expire.

A Rerun or Retry uses the Run's own value. After the deletion one that would run a Step naming the input is refused with "the secret
input has expired; start a new Run". A Rerun never asks for a new value, because an approval given before stays valid through a
Rerun (0096 §7).

### 5. People see a masked text, made once

The server makes it when it creates the Run. The Run, the API, events and Policies get only this text:

| Value | Shown |
|---|---|
| One line, 24 characters or more, with no space and none of `= : { [ " , ; \|` | the last 4 characters and the length |
| Any other single line | the length |
| Several lines | the number of lines and the length |

Four characters of a short value, of `PASSWORD=…`, or of a list such as `admin,pw12`, are too much of the secret. A
random password that holds one of these characters shows only its length. "New run with these inputs" leaves the field empty.

### 6. Logs

The value goes in the value ledger of each Step that mounts it, so the Step's log has `***` in its place. When the value is JSON, each
string in it of 16 bytes or more is replaced as well, as for a stored secret, with or without `format: json`. A shorter string printed
on its own is not replaced.

### 7. A person gives the value

- **Browser:** a masked box that keeps line breaks, with an eye that shows the value for 20 seconds. The Run page has no eye: the
  server never sends the value back.
- **CLI:** `--secret <name>` asks for it without showing it; `--secret <name>=@<path>` reads a file, `=-` reads stdin and
  `=env:<NAME>` an environment variable. `--param` is refused for a secret input, with a hint, because it would stay in the shell history.
- **Apps and agents** cannot give one, and cannot Rerun or Retry a Step that names one. A value in a tool call stays in the agent's
  transcript. The refusal has a link to the form for a person to open. An agent that uses a person's own API token cannot be told
  from that person.

## Considered options

- **`key:` to give a Step one value out of the JSON.** Left out: it needs rules for paths, lists, keys with a dot in them and missing
  keys. It can be added later without changing a Pipeline that works today.
- **A `type: json`.** Rejected: `format: json` works for a secret and for a string.
- **Delete the value when the Run ends**, as #412 asks. Rejected: a Step that failed on a network error could not be retried without
  starting over.
- **Keep it as long as the Run.** Rejected for the reasons in §4.

## Consequences

- An expand-only migration adds the table. A new IR version makes older replicas refuse a Run with a secret input or `format: json`.
- The plaintext travels apart from the resolved parameters from the request to the table, so that no code that prints or
  interpolates parameters can hold it. A request sends it as `{"secret": "<text>"}`, and any other shape is refused for this type.
- The digest that recognizes a repeated request uses a keyed hash of the value, so it cannot be used to guess a short one.
- `run.create` Policies get a new optional input field.
