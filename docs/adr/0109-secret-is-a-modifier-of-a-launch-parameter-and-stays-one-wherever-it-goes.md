# 0109. Secret is a modifier of a launch parameter, and stays one wherever it goes

- **Status:** Accepted
- **Date:** 2027-01-01
- **Deciders:** thulasi.ram (architect)
- **Builds on:** [0076](0076-libraries-and-plugins-through-invoke.md) (libraries and plugin gates), [0096](0096-file-parameters.md)
  (File parameters), [0108](0108-a-launch-parameter-can-be-a-secret-and-can-be-marked-as-json.md) (secret parameters)
- **Changes in 0108:** §1 `type: secret` becomes `secret: true`, and a library may declare one; §3 a secret parameter no longer waits for
  the Environment's approval. The rest of 0108 stands
- **Tickets:** GitHub #413, #416

## Context

0108 made a secret a type of its own. Three things did not fit.

- **What the value is was lost.** A certificate is a file and a PIN is a number, but a secret was always text.
- **A Step that only prepares could not read it before the approval.** In an Environment with approvers, a Step that names a secret
  parameter counted as using the Environment's authority.
- **A library could not take one.** A team that shares a `rotate-password` library had to copy its Steps into each Pipeline.

### Example

Acme's Pipeline takes the new database password. `plan` prints which settings change, a person approves, and `apply` from a library
writes the password. Under 0108 `plan` waits for the approval it is meant to inform, and `apply` cannot come from a library.

## Decision

### 1. `secret: true` beside the type

```yaml
interface:
  inputs:
    - { name: new_password, secret: true }                  # a string
    - { name: db_creds, secret: true, format: json }
    - { name: pin, type: number, secret: true }
    - { name: client_cert, type: file, secret: true }
```

- It goes on a `string`, a `number` or a `file`. On a `boolean` or a `choice` it is refused: the file lists the possible values.
- A Step still names it with `secrets: [{ input: … }]` and gets it as a file in `/scarab/secrets/`.
- A secret number is checked to be a number, and the Step gets the text that was typed: `0042` keeps its zeros.
- A secret file may hold any bytes. It is not a File parameter: it is not placed in the Workspace, has no `path:` or `max_size:`,
  cannot be downloaded, and cannot be an environment variable. The 32 KiB limit of 0108 holds.
- `type: secret` is refused, with the line to write in its place. A Run that 0.35 started with one goes on, and can be rerun.

### 2. It is not Environment authority

Environment authority is what a Step gets only because an Environment governs its Run. The person who starts the Run brings this value,
with an Environment or without one, as they bring a file. So a Step that names it does not wait for the approval because of it.

To keep a Step behind the approval, mark it `deploy: true`, or write a Policy. A Run of fork code still cannot have one.

### 3. It is a secret everywhere it is passed

A library and a plugin gate declare a secret input the same way, and the caller fills it through `with:` like any other input:

```yaml
- id: rotate
  invoke: lib:acme::rotate-password
  with: { new_password: "${{ inputs.new_password }}" }
```

- The value in `with:` is exactly one secret input. What travels is its name: the compiler follows it through each library to the Run's
  input, and only the Step that names it at the end gets the value.
- Both sides must agree: a secret goes only into a secret input, of the same type, and with `format: json` when the callee declares it.
  Anything else does not compile. So no library can receive a secret in an input that the Run page shows.
- A library may pass it on to another library.
- A plugin gate gets the value, as the text that was typed, in the list of its open waits, which only that plugin can read. What is stored with the wait, and what
  people see, is the name of the Run's input.
- It needs no approval by an org admin. A library's `permissions:` are for what the library takes from the org. Here the Pipeline's author
  writes the handover in the Pipeline file, and the Run form says which library or plugin gets the value.

## Considered options

- **`type: secret-file` and `type: secret-number`.** Rejected: one word per pair, and each rule for a type would be written twice.
- **Keep `type: secret` as another way to write a secret string.** Rejected: 0.35 has been out for a day, and two forms would stay for good.
- **A mark that lets a secret be used before the approval**, as 0107 has for a cloud identity. Rejected: the org owns a cloud identity, so
  an admin decides when it is used. Nobody but the person who typed it owns this value.
- **A `secrets:` block on the invoke Step.** Rejected: a library already has inputs, and a second way to fill them says nothing more.

## Consequences

- A Pipeline of 0.35 with `type: secret` does not compile until its line is changed. A new IR version makes older replicas refuse a Run
  that has a secret input.
- In an Environment, a Step that names a secret input and uses nothing else of the Environment's authority now runs before the approval,
  and from a ref the Environment does not allow. A `gate: manual` with only such Steps after it is a plain gate, without the Environment's
  approver rules, and such a Step is no commit point of a `replace-waiting` group. The changelog says how to keep the approval.
- A Policy sees the secret inputs of a Step and of a plugin gate (`secret_inputs`).
- A Step that runs before the approval can print the value. Its log has `***` in place of the value and of each string of 16 bytes or more
  in a JSON one; a shorter string in it is not replaced. The docs show how to print only what changed.
- A plugin that gets a secret is trusted with it, as it is with its connections. Scarab does not look for the value in what the plugin
  returns.
