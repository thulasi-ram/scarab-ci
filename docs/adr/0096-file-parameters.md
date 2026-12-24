# 0096. File parameters: a small file attached at launch, stored for the Run before it starts

- **Status:** Accepted
- **Date:** 2026-12-19
- **Deciders:** thulasi.ram (architect)
- **Builds on:** [0043](0043-launch-parameters-and-manual-dispatch.md) (launch parameters,
  manual dispatch), [0007](0007-data-passing-model.md) (Workspace Snapshots),
  [0067](0067-the-pack-is-the-record.md) (packs, drain records, borrow edges),
  [0065](0065-retention-cache-and-rederivation.md) (Cache), [0076](0076-libraries-and-plugins-through-invoke.md)
  (Libraries, `with:`), [0073](0073-step-up-confirmation.md) (step-up), [0086](0086-agents-reach-scarab-through-a-plugin-endpoint.md)
  (agents through a Plugin endpoint)
- **Tickets:** git-bug 0543d7c (blob-read `enforce` on signed credentials), 9c59274 (agent
  uploads with a step-up confirmation)

## Context

`scarab run` takes `--param key=value`, and every value is text. A person who wants to start a
release with hand-written notes, or a deploy with this week's values file, has no way to attach
a file. Putting the file in a text parameter fails above 128 KiB: Linux refuses a single
environment variable larger than that, and every Step gets its parameters as
`SCARAB_PARAM_<NAME>`.

The decisions below came from a grill on 2026-12-19, after two rounds of correctness and
security audits with an independent judge. The first design gave the file its own Pod-less Step
(`dataset`) that consumers listed in `needs:`. It was dropped: it needed a new launch unit routed
through every executor call site, a new DAG node, and rules refusing its Retry and Rerun.

Large files are out of scope. A Pipeline that needs one reads it from the user's own bucket with
a Cloud identity (ADR-0090), passing the object's path and digest as text parameters.

## Decision

### 1. A File parameter is a Parameter

```yaml
interface:
  inputs:
    - name: notes
      type: file
      path: notes/release.md   # where the file lands in a Step's Workspace
      max_size: 5MiB           # optional, at most the server cap
```

- The server caps a file at 10 MiB (an operator setting).
- A file input is `required`, with no `default`. A Pipeline that has one may trigger only on
  `manual` or `api`; the compiler refuses any other `on:` key.
- `path:` is checked at compile time: relative, no empty, `.` or `..` segment, no NUL, no `.git`
  segment anywhere, not under `.scarab/`. Two file inputs whose paths are equal, or one a prefix
  of the other, are refused.
- `SCARAB_PARAM_<NAME>` and `${{ inputs.<name> }}` give the declared path. `when:`, the
  concurrency key and the `run.create` Policies see the same path; the Policies also get the
  file's name, size and uploader as a new optional input field.
- A new IR version gate makes older replicas refuse these Runs at render.

### 2. The file is uploaded first, then claimed by one Run

- `POST /v1/repos/{org}/{repo}/uploads` needs Write on the Project. It has its own operation
  (`repo.upload`), which is not delegable to a Plugin and is `NotGoverned` in the step-up
  catalog, so the body streams instead of being buffered. The caller is authenticated, and a
  cookie request CSRF-checked, before the body is read.
- The server streams the body to `uploads/<org-id>/<project-id>/<upload-id>` in object storage,
  hashing it and aborting at the cap. Each person has a limit on concurrent uploads.
- An **Upload** row holds a random id, the project, sha256, size, filename (at most 255
  characters, control and bidi characters removed), the uploader and how they signed in.
- Only the person who uploaded it may put an Upload into a Run. Until 9c59274 ships, an app
  token (an `oauth` PrincipalToken or a Plugin handle) cannot upload at all.
- A dispatch names a file input as `{upload: <id>}` or `{from_run: <run>, param: <name>}`. It
  never accepts a digest. The pinned value the Run stores, `{filename, size, sha256}`, is a
  separate type only the server writes.
- Unclaimed Uploads expire. A sweeper deletes their rows and objects, and a bucket lifecycle
  rule on `uploads/` (about two days) catches anything it misses.

### 3. The file is stored for the Run before the Run starts

Run creation is a series of writes with `creating = TRUE`, not one transaction
(`launch/admission.rs:651`). The order is:

1. Check that the Upload exists, belongs to the caller and is unclaimed; run the `run.create`
   Policies.
2. Write the Run's first row.
3. Claim the Upload with a compare-and-set:
   `UPDATE uploads SET claimed_by_run = $run WHERE id = $1 AND claimed_by_run IS NULL AND <owner
   rule>`.
4. For each place the file must appear (the Pipeline's `path:`, and the `path:` of each Library
   input bound to it), build a nested one-file tree with `TreeEntry::new` and drain it to the
   Data Depot under the fence `(run, "param:<name>@<path>", "")`, with a token the server mints
   for that fence. The bytes are checked against the Upload's sha256 first.
5. Store one Run-level row per (param, path) with its tree root, then `finish_run_creation`.

If any step fails (the Depot is down, the claim lost a race), the Run ends Failed with "the file
could not be stored; nothing ran" and the claim is released. A Failed Run that never started is
shown like any other.

These are normal drains, so the existing drain record, borrow edges, `depot_expiry` and the pack
reclaimers handle the file as they handle any fence. The attempt `""` never equals a Step's
attempt id (`a<n>`), so the fence cannot collide with a Step's.

### 4. Every Step written in the Pipeline file gets the file; a Library Step only through `with:`

- A Step whose `scope` is absent or whose `scope.inputs` is `Run` is written in the Pipeline file
  (the rule `SCARAB_PARAM_*` already follows). Its Workspace gets the Run-level root for the
  Pipeline's path, appended as the last entry of its snapshot roots, so it wins over upstream
  snapshots at that path and comes before any Cache restore.
- A Library may declare `type: file` with its own `path:`. A caller binds it only to one of its
  own file inputs. The binding compiles to a dedicated form that names the caller's input and
  never passes through CEL; no literal, digest or matrix of files is accepted. A Library file
  input has no `default` and is `required`. Each Step sees the path of its own definition.
- The Run-level root is added only to the workspace token of a Step that receives the file.
- When a Step finishes, its drain publishes at that path what the Step inherited from its
  upstream snapshots (last root wins), or nothing if it inherited nothing. The drain sidecar
  walks the upstream roots itself; it does not trust the shared volume. So an edit a Step makes
  to the file stays in that Step, and a tracked repository file at the same path still reaches
  downstream Library Steps. This applies whether or not the Step declares `outputs:`.
- The fetcher's root list and its root-index mapping carry an entry for the Run-level root, and
  the expected collision with a tracked file at that path is not reported as an input collision.

### 5. A Run with a file input never saves a Cache

It restores Caches as usual. It saves none, because Runs fall back to the default branch's Cache
scope, including pull request Runs of fork code: a cached folder holding the file, or something a
tool derived from it, would reach them. Cache directories and `outputs:` entries that overlap
`path:` are refused at compile time.

### 6. A File parameter is not secret

Like any Parameter value, anyone who can see the Run can download the file from the Run page
(sent as an attachment, `application/octet-stream`, `nosniff`, `CSP: sandbox`, an RFC 6266
filename). The upload field and the docs say so. Secrets belong in Secrets.

### 7. Rerun reuses the file; a new Run may reuse an old Run's file

- Rerun and Retry always use the Run's own file. When it has expired (pack retention, 14 days
  after the Run ends unless pinned), the Rerun is refused with "the file has expired; start a new
  Run". A Rerun never takes a new file: an approved Environment approval gate stays approved
  through a Rerun (`scheduler/rerun.rs:333-345`), so a new file there would run unapproved.
- "Run again" fills the form with the old Run's file, shown with its name, size, age and
  uploader, and a Replace button. The dispatch sends `{from_run, param}`: same Project only, the
  caller must be able to read the source Run, and the file must not have expired. The new Run
  drains the file again under its own fence. When its own packs lack the file, that records a
  borrow edge (since 0.28.1; before, always), so the old Run's expiry cannot remove it. The new Run records which Run the file came from.

### 8. The CLI has a separate flag for files

`--file <name>=<path>` uploads a file; `--file <name>=run:<id>` reuses a Run's file; a path that
starts with `./` is always a path. `--param` stays plain text: a file input given through
`--param` is refused with a hint. The CLI never reuses a file unless told to.

### 9. Agents can only reuse, for now

The MCP Plugin's `trigger_run` may pass `run:<id>` for a file input, limited to the same Pipeline
and parameter. It cannot upload. Later, agents get files two ways: from the repository (a text
input naming a committed file, new files through pull requests), and through uploads a person
confirms with a step-up (9c59274). The Plugin wraps parameter values, filenames included, in
`untrusted-data` like logs and commit titles.

### 10. Blob-read `enforce` is not a prerequisite

In `log` mode a compromised helper token can read any blob whose hash it knows, in any org. That
is true today for every file in every Workspace, and a File parameter is no more sensitive than
the source code beside it. `enforce`, built on a signed credential the Depot verifies and ideally
also refused by the object store, is tracked in 0543d7c.

## Considered options

- **A Pod-less `dataset` Step that consumers `need`.** Rejected: a new launch unit through every
  executor call site (launch, adopt, cancel, results, teardown), a DAG node and Rerun rules, for
  what a Parameter already does: reach every Step written in the Pipeline file.
- **A separate fetch path from the staged object.** Rejected: a second materialiser, token claim
  and retention rule beside the existing Workspace fetch, and the place the symlink traversal
  bug fixed in 2e1a458 lived.
- **Presigned uploads straight to the bucket.** Not needed at 10 MiB; it needs a bucket the
  browser can reach and CORS. If added later, its signer gets a credential limited to
  `PutObject` on `uploads/*`.
- **A signed GET URL handed to the Step.** Rejected: the URL works as a password in the Run's
  parameters, and it expires before a later Retry.

## Consequences

- Stored data: an `uploads` table and a Run-level table of file roots (expand-only migrations),
  and a new shape in `runs.params`. The UI and the MCP Plugin must read the new shape before
  Runs use it.
- The drain sidecar's image must support the inherited-path rule before the server writes
  Run-level roots: an older helper that ignored the rule would publish the file into Step
  snapshots. The server passes the rule so that an older helper fails instead.
- Chaos checks I4 and I10 collect fences from Attempts only; they gain the Run-level fences.
- A Run whose creation is cut off by a crash is failed by the existing sweep after 10 minutes;
  the uploads sweeper releases its claim.
