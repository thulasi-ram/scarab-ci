// What the Run dialog sends to start a run (`POST …/dispatch`).
//
// The dialog reads the pipeline's form at a commit, and the run must pin to
// that commit. It sends the branch or tag the form was read at, so the run
// records that ref (an Environment's allowed refs match it, and a branch's own
// commit is not treated as code from a fork), plus `sha`, the commit the form
// was read at. The server refuses with 409 when the branch has moved since.
// Only when the form was read at a commit with no branch or tag does the dialog
// send the commit itself.
//
// src/fixtures/dispatch-requests.json holds the bodies this builds; the server
// suite posts the same file.

import type { ForgeRef } from "./api/runs";

/** Where the form was read: a branch or tag, a name whose kind the page does
 * not know (the server finds the branch or tag it names), or a commit. */
export type FormRef =
  | { kind: "branch" | "tag" | "name"; name: string }
  | { kind: "commit" };

export type DispatchBody = {
  ref: string;
  sha: string;
  pipeline: string;
  params: Record<string, unknown>;
  kind: "manual";
  reason?: string;
};

/** The idempotency keys of one dialog's requests: the same request gets the
 * key it had, so sending it again after a lost answer starts no second run,
 * and a request the form was changed for gets a key of its own. */
export function requestKeys(random: () => string = randomKey): (body: DispatchBody) => string {
  const keys = new Map<string, string>();
  return (body) => {
    const request = JSON.stringify(body);
    const key = keys.get(request) ?? random();
    keys.set(request, key);
    return key;
  };
}

/** 128 random bits in hex. `crypto.randomUUID` does not exist on a page
 * served over plain http; `getRandomValues` does. */
function randomKey(): string {
  const bytes = crypto.getRandomValues(new Uint8Array(16));
  return Array.from(bytes, (b) => b.toString(16).padStart(2, "0")).join("");
}

const FULL_SHA = /^[0-9a-f]{40}$/;

/** The ref a dispatch names for `at`, the form read at commit `sha`. */
export function dispatchRef(at: FormRef, sha: string): string {
  switch (at.kind) {
    case "branch":
      return `refs/heads/${at.name}`;
    case "tag":
      return `refs/tags/${at.name}`;
    case "name":
      return at.name;
    case "commit":
      return sha;
  }
}

/** The dispatch body for a form read at `at`, resolved to commit `sha`. */
export function dispatchRequest(
  at: FormRef,
  form: { sha: string; pipeline: string; params: Record<string, unknown>; reason?: string },
): DispatchBody {
  const reason = form.reason?.trim();
  return {
    ref: dispatchRef(at, form.sha),
    sha: form.sha,
    pipeline: form.pipeline,
    params: form.params,
    kind: "manual",
    ...(reason ? { reason } : {}),
  };
}

/** Whether a dispatch from `at`, the form read at commit `sha`, starts at a
 * commit: a commit, or a name that is the start of that commit (a short SHA
 * typed in the launcher). The server records a name that is no branch or tag
 * as the commit it resolves to, and treats a run started at a commit as code
 * from a fork. `false` until the commit is known. */
export function startsAtCommit(at: FormRef, sha: string | undefined): boolean {
  if (at.kind === "commit") return true;
  if (at.kind !== "name" || !sha) return false;
  const name = at.name.trim().toLowerCase();
  return /^[0-9a-f]{4,}$/.test(name) && sha.toLowerCase().startsWith(name);
}

/** A ref as a run records it: `refs/heads/<name>`, `refs/tags/<name>`, a
 * commit SHA, or anything else as a name. */
export function formRefOf(ref: string): FormRef {
  if (FULL_SHA.test(ref)) return { kind: "commit" };
  const branch = /^refs\/heads\/(.+)$/.exec(ref);
  if (branch) return { kind: "branch", name: branch[1]! };
  const tag = /^refs\/tags\/(.+)$/.exec(ref);
  if (tag) return { kind: "tag", name: tag[1]! };
  return { kind: "name", name: ref };
}

/** What the launcher's ref field names: the branch or tag the ref picker
 * lists under that name, a full SHA as a commit, `HEAD` and anything the list
 * does not settle as a name. A name that is both a branch and a tag is left
 * to the server, which refuses it and says to qualify it. */
export function formRefTyped(typed: string, listed: ForgeRef[]): FormRef {
  if (FULL_SHA.test(typed) || typed.startsWith("refs/")) return formRefOf(typed);
  const kinds = new Set(listed.filter((r) => r.name === typed).map((r) => r.kind));
  if (kinds.size === 1) {
    const kind = [...kinds][0];
    if (kind === "branch" || kind === "tag") return { kind, name: typed };
  }
  return { kind: "name", name: typed };
}

/** What "New run with these inputs" dispatches for a run with a commit: the
 * branch or tag in `branch`, or the commit when there is none (a run started
 * at a commit, or a pull request's run that [`relaunchAt`] found no branch
 * for). `branch` is the trigger's branch: its ref without `refs/heads/`, so a
 * tag's ref stays whole. The dialog reads the form at the same value. */
export function formRefOfRun(t: { branch?: string; sha?: string }): FormRef {
  const branch = t.branch && t.branch !== t.sha ? t.branch : null;
  if (!branch) return { kind: "commit" };
  if (!branch.startsWith("refs/")) return { kind: "branch", name: branch };
  // Another `refs/` ref (`refs/pull/7/head`) names no branch or tag.
  const at = formRefOf(branch);
  return at.kind === "branch" || at.kind === "tag" ? at : { kind: "commit" };
}

/** The launcher's suggestions for the typed text: refs whose name contains
 * it, any case, with one named exactly that first, so Enter on `main` loads
 * `main` and not `backport/main-1.x`. Every ref for an empty field. */
export function matchRefs(typed: string, listed: ForgeRef[]): ForgeRef[] {
  const q = typed.trim().toLowerCase();
  if (!q) return listed;
  const hits = listed.filter((r) => r.name.toLowerCase().includes(q));
  const exact = hits.filter((r) => r.name === typed.trim());
  return [...exact, ...hits.filter((r) => !exact.includes(r))];
}

/** What the launcher's field takes for a suggestion picked from the list:
 * its name, or its full ref when a branch and a tag share the name, since the
 * server refuses a bare name that is both. */
export function pickedRef(picked: ForgeRef, listed: ForgeRef[]): string {
  const shared = listed.some((r) => r.name === picked.name && r.kind !== picked.kind);
  if (!shared) return picked.name;
  return picked.kind === "tag" ? `refs/tags/${picked.name}` : `refs/heads/${picked.name}`;
}

/** What a run's trigger recorded about where it started. */
export type RunStart = {
  kind?: string;
  branch?: string;
  ref?: string;
  sha?: string;
  tag?: string;
  /** A pull request's run: whether its code is a fork's. */
  fork?: boolean;
};

/** The head branch of a run of a pull request from the repository itself.
 * Only a recorded `fork: false` counts. An AGit pull request's head is a
 * `refs/` ref, not a branch. The server still decides what is fork code. */
function ownHeadBranch(t: RunStart, prHead: string | null | undefined): string | null {
  if (t.kind !== "pull_request" || t.fork !== false || !prHead) return null;
  return prHead.startsWith("refs/") ? null : prHead;
}

/** Where "New run with these inputs" reads the form for a run: `gitRef` to
 * read at, `refName` for the header, `at` for the dispatch, and whether the
 * branch may since have been deleted. A run that recorded a tag and no branch
 * (a tag push's, a release's) starts at the tag, with or without a commit: a
 * deleted tag is the form's error, never the commit instead. Else a run with a
 * commit starts from its branch, a pull request's run from `prHead` (the Run's
 * `origin_pr_head`) when the pull request is not from a fork, else the commit.
 * A comment's run records none of these: null. */
export function relaunchAt(
  t: RunStart,
  prHead?: string | null,
): {
  gitRef: string;
  refName: string | null;
  at: FormRef;
  branchMayBeGone: boolean;
} | null {
  const tagRef = t.ref?.startsWith("refs/tags/") ? t.ref : t.tag ? `refs/tags/${t.tag}` : null;
  if (tagRef && !t.branch) {
    return { gitRef: tagRef, refName: tagRef, at: formRefOf(tagRef), branchMayBeGone: false };
  }
  if (t.sha) {
    const recorded = t.branch ?? ownHeadBranch(t, prHead);
    const branch = recorded && recorded !== t.sha ? recorded : null;
    const at = formRefOfRun({ branch: branch ?? undefined, sha: t.sha });
    return { gitRef: branch ?? t.sha, refName: branch, at, branchMayBeGone: at.kind === "branch" };
  }
  return null;
}

/** The pipeline "New run with these inputs" names for a run: the file the
 * run was created from, as its manifest recorded it. The run's own
 * `pipeline` is the file's `name:` when the file has one, and the server
 * finds a pipeline by its file, not its `name:`. A run created before
 * Scarab recorded the file names its `pipeline`, which is the file name
 * when the file has no `name:`. Null for an inline run. */
export function relaunchPipeline(
  pipeline: string | null | undefined,
  manifest: { recorded: boolean; path?: string | null } | null,
): string | null {
  if (!pipeline) return null;
  return (manifest?.recorded && manifest.path) || pipeline;
}
