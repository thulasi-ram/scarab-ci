# Handoff: File parameters (Scarab), after design, before implementation

Date: 2026-12-19. Product, crates and CLI are all `scarab`.

## Where things are

- **Design of record:** `docs/adr/0096-file-parameters.md` (Accepted). Read it first; this note does not repeat it.
- **Glossary:** `CONTEXT.md`, Parameter row (File parameter, Upload) and Cache row (no-save rule).
- **PR:** https://github.com/thulasi-ram/scarab-ci/pull/325. Branch `docs/file-parameters`, worktree `.workspaces/file-params`. Docs only: ADR 0096, the CONTEXT.md terms and this handoff.
- **Follow-up tickets (git-bug):**
  - `0543d7c`: Depot blob reads `enforce`, built on a signed credential the Depot verifies, ideally with the object store refusing too.
  - `9c59274`: agent uploads that need a step-up confirmation by the person the agent acts for.
- **Audit reports:** the two correctness and two security audits, each re-checked by an independent judge, are not in the repo. Their findings are folded into ADR 0096 (Context, Decision and Considered options).

## Principles the owner set by pushing back

Each one changed the design. Keep to them during implementation, and ask before reopening any.

- **Don't add machinery a Parameter already covers.** The owner asked "why do we need a Step?" for the file, which removed the Pod-less `dataset` Step. A file input reaches Steps the way any Parameter does (ADR 0096 §4, Considered options).
- **Shared CI is not a place for sensitive files.** The owner's reasoning: "someone should not upload sensitive files to CI which is shared". So the file is downloadable by anyone with Read, and secrets belong in Secrets (§6). Don't add confidentiality features for file inputs.
- **Small files only; large ones stay in the user's own storage.** The cap is 10 MiB. The owner confirmed 512 MB is a boundary case, not the target. Large data goes in the user's bucket and is read with a Cloud identity.
- **Staging gets its own prefix, guarded.** Uploads go to `uploads/` in the object store. Bucket permissions only protect the copy that sits there briefly; the Run's copy is protected by Scarab's own checks (§2, §3).
- **Enforcement should rest on verifiable credentials, not only on Scarab's code.** The owner wants blob-read `enforce` built on an OIDC-like signed credential, with the object store ideally refusing too (ticket 0543d7c). This also applies to any new storage access path.
- **A retry repeats; it never takes new input.** The owner asked whether a rerun should "expect the file again". Answer: Rerun/Retry reuse the Run's file, and a new file means a new Run (§7).
- **Agents get autonomy through review, not through trust.** Approved files come from the repository, where pull request review is the approval. Agent uploads wait for the person's step-up confirmation (ticket 9c59274). For now agents only reuse files (§9).
- **One explicit flag per meaning.** The CLI uses `--file`, and `--param` stays plain text (§8).

## Next steps, in order

1. **Merge PR #325 when its required checks are green.** The owner has authorized merge-when-green for PRs Claude opens (`just pr 325` checks them). Afterwards, remove the worktree with `git worktree remove .workspaces/file-params`.
2. **Design samples for the UI file picker.**
   - Show 2-4 samples before building anything (owner rule): whole-page boards with every state.
   - Required states:
     - the upload field, with a warning that anyone who can view the project's Runs can download the file;
     - upload progress;
     - the "Run again" card: name, size, "from Run #N", uploader, age, and a Replace button;
     - the expired state;
     - the parameter panel on the Run page, with a download link.
   - Every async button shows a spinner (existing UI rule).
3. **Docs page for file parameters.** Follow `docs/WRITING.md`. Cover:
   - the CLI `--file` flag;
   - that the file is not secret;
   - the pattern for large files: keep them in your own bucket, pass the path and digest as text parameters, and read them with a Cloud identity (ADR-0090);
   - the repository as the place for approved files agents can choose from.
4. **Implementation.** Split ADR 0096 into tracer-bullet tickets. The ADR's Consequences fix the order:
   - the UI and MCP Plugin read the new `runs.params` shape before any Run uses it;
   - the drain-sidecar image supports the inherited-path rule before the server writes Run-level roots;
   - the IR version gate comes first.

## Gotchas a fresh agent would miss

- **Run creation isn't atomic.** The first row is written before persist (`crates/scarab-server/src/launch/admission.rs:651`), so the claim is a compare-and-set, not a `FOR UPDATE` in one transaction.
- **The file is stored under fences owned by the Run:** `(run, "param:<name>@<path>", "")`, with normal drains. No Depot change is needed. Chaos I4 and I10 must learn about these fences (`crates/scarab-chaos/src/check/gather.rs:146-150`).
- **"Pipeline-file Step" means `scope` is None or `scope.inputs == Run`, never `scope.is_none()` alone** (`crates/scarab-pipeline/src/step.rs:306-315`).
- **Drains publish the content the Step inherited at the file's path.** They don't simply exclude the path, because `exclude_one` would wipe a tracked repo file (`crates/scarab-storage/src/lib.rs:791-830`). Exclusion today only runs when `outputs:` is empty.
- **Rerun re-arms only Fork Run approval gates** (`crates/scarab-engine/src/scheduler/rerun.rs:333-345`). That's why a Rerun must never take a new file.
- **OAuth refresh mints a new token id** (`crates/scarab-server/src/api/plugin/oauth_server.rs:617`). Bind app uploads to the grant, not the token.
- **Not verified yet:** whether the old UI and the MCP Plugin (in its own repo under the scarab-ci org) break on the `runs.params` object shape. The Plugin must also wrap parameter values in `untrusted-data`.
- **git-bug quirk:** `git bug bug new -F file` uses the body's first line as the title. Fix it with `git bug bug title edit <id> -t ... --non-interactive`.

## Owner preferences that applied here

- **Explaining designs:** use worked examples with named people and real files, one running analogy with a mapping table and where it breaks, and a local HTML page for grills. Don't stack conditions in one sentence.
- **Design questions:** one at a time, prose, with a pick and the stakes. No option menus. Only an explicit "go" starts a build.
- **Audits:** audit new ideas (auditor, then an independent judge, then own spot-checks) before recommending them. Use Opus for audits and red teams; Fable only for pre-release reviews.
- **Workflow:** worktrees under `.workspaces/`, one compiling worktree at a time, commit in logical units, and use the `just` recipes, never raw docker/kubectl/helm.

## Suggested skills

- `to-issues`: turn ADR 0096 into implementation tickets (git-bug).
- `prototype`: the UI picker samples, several variants side by side.
- `bro`: explaining any part of the design to the owner.
- `grill-with-docs`: if new design questions come up during implementation (it updates CONTEXT.md inline).
- `code-review`: once implementation PRs exist.
- `afk`: if the owner hands off the implementation to run unattended.
