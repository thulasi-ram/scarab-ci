# Handoff: ADR 0096 (several named connections per plugin slot), PR #326

## Where things stand

- **PR:** https://github.com/thulasi-ram/scarab-ci/pull/326, branch `docs/adr-0096-plugin-connections`, one commit `d595262b0`, docs only.
- **ADR:** `docs/adr/0096-a-plugin-connection-slot-may-hold-several-named-connections.md`, status **Proposed**. It holds all 11 decisions, the consequences and the rejected alternatives. Read it; this handoff doesn't repeat it.
- Also in the PR: the PluginConnection row of `CONTEXT.md`, and a row in `docs/adr/README.md`.
- **Nothing is built.** The owner has to accept the ADR before any build starts. An ambiguous reply is not approval.
- Repo: `/Users/thulasiram/workspace/personal/scrarab-ci` (product `scarab`). Read `CLAUDE.md`, `CONTEXT.md`, `docs/WRITING.md`.
- Started from: `docs/handoffs/plugin-contract-multi-instance.md`. It's untracked on `main`, and this ADR supersedes its proposal (see "Principles" for what changed).

## What the owner wanted overall

The owner runs 5 Argo CDs, which today means 5 plugin installations: 5 approvals, upgrades, bindings and Pods. Their framing, from the session before this one: **"If we say core work is needed, then our interface with plugin is not concrete enough."** Talking to N instances of a service is an ordinary plugin need, so the plugin contract should cover it once, for every plugin, with no case for one vendor.

## Principles

### Carried in from the earlier handoff (and what happened to each)

1. **A generic contract, no vendor special cases.** Kept.
2. **"The plugin chooses; core authorizes at the broker."** Revised. Core resolves the chosen connection at Run creation, and the broker doesn't check per call (decision 1).
3. **"Core enforces the Environment boundary, not plugin goodwill."** Replaced. The boundary is the **installation** (its own Pod, "plugins whose gates may run here" per Environment, vendor RBAC). Core enforces it structurally, not with per-call checks inside one installation.
4. **Ordinary needs need no core change.** Kept: a 6th instance in a group is a binding.
5. **Backward compatible.** Kept: today's binding becomes `default`, today's broker route still works, and new manifest fields are absent unless declared, so manifest hashes don't change.

### Established in this session (owner's words where quoted)

- **"Without proper isolation we should not mix staging and prod ones."** No soft boundary presented as security. Isolation is real (separate installations) or it isn't claimed.
- **"We also should see plugins as trusted process so guardrails is fine."** Core's checks on the chosen connection (`default`, unknown names refused, `run.create` deny rules) are guardrails against mistakes, never containment.
- **A choice rule is not a grant.** Policy can deny a pipeline's connection *choice*. `PluginsAllowed` (the grant) lists installations only, so a new connection needs no policy edit.
- **No hidden aliasing.** No connection renames and no old installation names as aliases. A stale name fails loudly at Run creation.
- **Decided at Run creation.** A connection name is a literal or exactly `${{ inputs.<name> }}`, following the `registry_auth: ${{ inputs.push }}` precedent, so Run creation and policy see the resolved name.
- **Choice rules must fail closed.** Write them by naming what may be chosen; a deny-by-name rule fails open when a new name appears.
- **The step's top level stays lean.** Settings that only make sense with `invoke:` go inside the `invoke:` map.

## Every owner pushback, with the rationale and what they were looking for

That's 8 pushbacks or challenges this session, plus 1 request for concrete examples and 1 idea of their own. In order:

| # | The owner said | What they were pushing on | What they were looking for | Outcome |
|---|---|---|---|---|
| — | "in 3 show how pipeline looks like" | An abstract option ("reading 3") with no concrete YAML | Real pipelines, before and after | Page with today's and the proposed YAML. Settled form A plus an override. |
| 1 | "either make invoke a dictionary or introduce invoke_options without keeping connections at top level" | I'd put `connections:` as a new top-level step key | No step keys that only mean something with `invoke:` (same spirit as ADR-0091 grouping gate settings under `gate:`) | `invoke:` as a map keyed by kind, string kept as the short form (decision 2) |
| 2 | "whats the rationale for this question?" | I asked about "calls with no wait" without saying why it mattered | Stakes first: why a question exists before its options | I explained that the scope check is only as strong as its exception for calls with no wait |
| 3 | "where is this no wait feature?" | I'd described a gap in *my own proposal* as if it were a feature in the code | A clear line between what exists and what's proposed | Clarified: today the broker knows only the installation, and no wait concept exists |
| 4 | "who has this wait token? plugin or broker?" | The mechanism was vague | Who holds what, end to end | Core issues it, the plugin presents it, the broker checks it. This simplified to a plain wait reference, since a secret adds nothing. |
| 5 | "This kind of security should have been there earlier in single plugin world as well right?" | Whether the security need was new or a gap that was always there | Consistency: if it matters, why didn't it matter before? | With one connection per installation plus `PluginsAllowed`, the boundary was structural. The new need appears only when one installation serves several Environments. Attribution in the journal was a real gap all along. |
| 6 | "plugins can also not be scoped to a run, it can add feature to scarab, Lets think through this fully" | My model was centred on gates and Runs | Generality across every way a plugin is used (UI, endpoints/MCP, background), thought through fully | Listed every use, plus a skeptical audit. It found blockers: actions and event delivery were dropped by ADR-0076 §8; roles bind to the org or a Project, never an Environment, so callers can't be checked. |
| 7 | "Overall I'm thinking this is not so good idea. Without proper isolation we should not mix staging and prod ones." | The whole per-Run scoping design: soft against a compromised plugin, leaky through caches, Run-only, costly | Real isolation or none | **Direction reversed.** The installation is the only boundary and connections are grouped by trust. Run-scoped connections are recorded as rejected in the ADR. |
| — (idea) | "instead of binding connection to env, we should bind connection to a plugin policy? that will make the binding more powerful?" | — | More expressive rules through the existing policy engine | Audited. `run.create` deny rules see the chosen connection as a *choice rule*; the grant stays per installation (decision 4). |
| 8 | "not a fan of @ in url, is that valid?" | `{slot}@{connection}` in the path | Conventional URLs with no surprising characters | It's valid per RFC 3986, but replaced by `/slots/{slot}/connections/{name}/…` (decision 6) |

Their final steer: "include our principles and how many times I have pushed back for what, what was the rationale, what was I looking for", which is this section.

### Mistakes I made that they caught or that review caught (avoid repeating)

- I offered options without letters, so their "C is good" was ambiguous. I asked rather than guessed.
- I presented a consequence of my own proposal ("calls with no wait") as if it were a feature that exists.
- I claimed "every write is Run-backed by design" from ADR-0072 §4, but ADR-0076 §8 dropped PluginActions (the audit caught it).
- A per-Run scope check let a wrong connection through within one Run (`live-us` vs `live-eu`); the audit caught it.
- An edit of mine dropped the ADR's "Open" heading; I caught and fixed it.

## How the owner likes to work (as observed in this session)

- They want a local HTML page per grill question: side-by-side options, a "what happens when" table, one running analogy with its limits stated (memory `explain-with-examples-and-analogies`).
- One question at a time, each with stakes, options and a recommended pick, asked in prose, not option menus.
- New ideas go through a skeptical auditor, then my own check against the code, before I recommend (memory `audit-new-ideas-before-recommending`). I ran two audits: the general call-context model, and the policy-binding idea.
- Precise compound names. No "v1/v2" talk.

## Open follow-ups

1. **The owner accepts or amends ADR 0096 on PR #326.** On acceptance: set Status to Accepted in the ADR and in `docs/adr/README.md`. Merging: memory `merge-when-green-authorized` covers PRs once required checks are green (`just pr 326`). Confirm the owner wants a Proposed ADR merged before acceptance; earlier ADRs were merged as Accepted.
2. **After acceptance:** slice the build into tracer-bullet issues. The consequences section lists the pieces: the connection table key `(installation, slot, name)`, the broker route and journal column, the `invoke:` map plus `connections:` in `scarab-pipeline`, the `run.create` input field (an `Option`, see memory `policy-input-fields-must-be-optional`), `whoami`, per-connection budget and suspend, link bindings per connection, the admin UI, the Run page and `scarab validate`.
3. **`scarab-ci/plugin-argocd`:** include the connection in the `(app, image)` read cache key (`src/ui/mod.rs:85-88`), and adopt `multiple`, `whoami` and the new route in its next release.
4. **Docs, once built:** `ui/scarab-docs-ui/src/content/docs/usage/deploying-with-argo-cd.mdx:~154-162` documents one installation per Argo CD. Update it to grouping by trust, with the warning that merged connections aren't isolated from each other.
5. **Not this session's, leave alone:** a staged `.vscode/mcp.json` deletion on `main`; untracked `docs/handoffs/adr-0095-s1-and-suspend.md` (another session); untracked `docs/handoffs/plugin-contract-multi-instance.md` (the input to this session, now superseded; ask the owner before deleting or committing it).

## Artifacts from the grill (session scratchpad, may be cleared)

These are the HTML pages under `/private/tmp/claude-502/s/791581689186/scratchpad/`:

- `plugin-instances-q1.html`
- `plugin-instances-pipeline.html`
- `plugin-instances-invoke-shape.html`
- `plugin-instances-q2-no-wait.html`
- `plugin-instances-call-context.html` (the rejected design and the audit findings)
- `plugin-connections-q-default.html`
- `plugin-connections-q-names.html`
- `plugin-connections-q-address.html`
- `plugin-connections-q-controls.html`
- `plugin-connections-q-manifest.html`
- `plugin-connections-q-library.html`
- `plugin-connections-q-migration.html`
- `plugin-connections-q-links.html`

The `plugin-argocd/` folder there is a clone of `scarab-ci/plugin-argocd` at `51a374a`.

## Suggested skills

- **`to-issues`**: once the owner accepts ADR 0096, to slice the build into tracer-bullet issues.
- **`grill-with-docs`**: if the owner wants to reopen any decision. It keeps `CONTEXT.md` and the ADR in step.
- **`bro`**: when explaining any decision to the owner. They asked for examples, cases and an analogy rather than dense rule sentences.
- **`afk`**: if the owner hands off the build for unattended work after acceptance (memory `afk-orchestrator-thin`).
- **`code-review` / `security-review`**: on the build PRs. Red team with Fable before release (memory `red-team-uses-fable`).
