// The repository's Environments tab: one table, a row per org Environment
// this repository may use (or still holds rules in). Pure, no DOM and no
// fetch, so the table and its tests agree on every cell and sentence.
//
// The row's Approvers, Refs and Wait cells read the server's `effective`
// block (the baseline merged with this repository's overlay); the merge is
// never redone here. The expanded row sets the two layers side by side:
// what the org baseline sets and what this repository adds on top.
import {
  cannotBeMet,
  headCount,
  knownApprovers,
  namesAGroup,
  peopleCount,
  resolveEntries,
  type ApproverDetail,
  type Entry,
} from "./approvers";
import type { RulesLike } from "./environment-overlays";
import { durationText } from "./org-environments";

/** An Environment as this repository sees it. Structural, so the generated
 *  `ProjectEnvironment` satisfies it. */
export type RepoEnvLike = {
  eligible: boolean;
  baseline: RulesLike;
  overlay?: RulesLike | null;
  effective: {
    approvers: readonly string[];
    allowed_ref_layers: readonly (readonly string[])[];
    wait_timer_s: number;
    require_reason: boolean;
    approval_gate?: { required_approvals?: number | null } | null;
  };
  /** What each of `effective.approvers` stands for, one for one. */
  approver_details?: readonly ApproverDetail[] | null;
  privilege_grant?: {
    privileged_images: readonly unknown[];
    permit_k8s_overlay: boolean;
  } | null;
};

/** An org Environment read as a repository with no overlay sees it: the
 *  baseline is what is in force. */
export function baselineAlone(env: {
  protection: RulesLike & { approval_gate?: { required_approvals?: number | null } | null };
  approver_details?: readonly ApproverDetail[] | null;
}): RepoEnvLike {
  const p = env.protection;
  return {
    eligible: true,
    baseline: p,
    overlay: null,
    effective: {
      approvers: p.approvers,
      allowed_ref_layers: [p.allowed_refs],
      wait_timer_s: p.wait_timer_s,
      require_reason: p.require_reason,
      approval_gate: p.approval_gate,
    },
    approver_details: env.approver_details,
  };
}

/** A ref as people say it: `refs/heads/main` → `main`, `refs/tags/v*` → `v*`.
 *  Anything else is shown as written. */
export function shortRef(ref: string): string {
  return ref.replace(/^refs\/heads\//, "").replace(/^refs\/tags\//, "");
}

/** The Refs cell: `Any` when no layer restricts, else each restricting
 *  layer's refs, short. A ref must match every layer, so two layers read
 *  `main and release/*`. */
export function refsCell(layers: readonly (readonly string[])[]): string {
  const restricting = layers.filter((l) => l.length > 0);
  if (restricting.length === 0) return "Any";
  return restricting.map((l) => l.map(shortRef).join(", ")).join(" and ");
}

/** A wait in short form: `30 s`, `5 min`, `1 h`, `1 h 30 min`. */
export function waitShort(seconds: number): string {
  const h = Math.floor(seconds / 3600);
  const m = Math.floor((seconds % 3600) / 60);
  const s = seconds % 60;
  const parts: string[] = [];
  if (h > 0) parts.push(`${h} h`);
  if (m > 0) parts.push(`${m} min`);
  if (s > 0 && h === 0) parts.push(`${s} s`);
  return parts.join(" ") || "0 s";
}

/** The Wait cell, and what hovering it says. The timer waits on the approval
 *  gate, so with no approvers it does nothing and the cell reads `—`. */
export function waitCell(effective: RepoEnvLike["effective"]): { text: string; title?: string } {
  const wait = effective.wait_timer_s;
  if (wait <= 0) return { text: "—" };
  if (effective.approvers.length === 0) {
    return { text: "—", title: `Does nothing: the ${waitShort(wait)} timer needs approvers` };
  }
  return {
    text: waitShort(wait),
    title: "A minimum wait on the approval gate, counted from when its wait opens. Approvals given early count when it runs out.",
  };
}

/** The list `refs`, entries of either layer, with the names the server
 *  gave. */
const named = (env: RepoEnvLike, refs: readonly string[]): Entry[] =>
  resolveEntries(refs, knownApprovers(env.effective.approvers, env.approver_details));

/** How many of the baseline's people must approve, or `null` when every
 *  entry of it must be met. People alone cannot be asked for more approvals
 *  than there are of them; a group's entry stands for many. */
function baselineCount(env: RepoEnvLike): number | null {
  const base = env.baseline.approvers;
  const set = env.effective.approval_gate?.required_approvals ?? null;
  return set === null || base.some(namesAGroup) ? set : Math.min(set, base.length);
}

/** Why no deploy from this repository can get enough approvals, or `null`:
 *  the baseline's rule, then the overlay's, whose every entry must be met. */
const deploysWait = (env: RepoEnvLike): string | null =>
  cannotBeMet(baselineCount(env), named(env, env.baseline.approvers)) ??
  cannotBeMet(null, named(env, env.overlay?.approvers ?? []));

/** How many approvals a deploy needs: the baseline's required count (every
 *  baseline approver when it sets none), plus each approver the overlay adds.
 *  An overlay approver who is also a baseline approver counts toward both.
 *  With a group in the baseline the count can be above the number of entries:
 *  that many different people must approve. */
export function approvalsNeeded(env: RepoEnvLike): number {
  const base = env.baseline.approvers;
  const added = [...new Set(env.overlay?.approvers ?? [])];
  const required = baselineCount(env) ?? base.length;
  const overlap = added.filter((a) => base.includes(a)).length;
  return added.length + Math.max(0, required - overlap);
}

/** The Approvers cell: `—`, the count, or `1 of 3` when fewer approvals are
 *  needed than there are people who can approve. `Nobody` or `Not enough
 *  people` when no deploy can get its approvals, with why in `problem`. */
export function approversCell(env: RepoEnvLike): { text: string; problem?: string } {
  if (env.effective.approvers.length === 0) return { text: "—" };
  const total = headCount(named(env, env.effective.approvers)).people;
  const problem = deploysWait(env);
  if (problem) return { text: total === 0 ? "Nobody" : "Not enough people", problem };
  const needed = approvalsNeeded(env);
  return { text: needed < total ? `${needed} of ${total}` : String(total) };
}

/** The approvers this repository's overlay adds to the baseline's. */
export function addedApprovers(env: RepoEnvLike): string[] {
  return [...new Set(env.overlay?.approvers ?? [])].filter((a) => !env.baseline.approvers.includes(a));
}

/** The overlay sets a rule other than an approver that the baseline does not
 *  already set at least as strictly. */
function tightensBeyondApprovers(env: RepoEnvLike): boolean {
  const o = env.overlay;
  if (!o) return false;
  return (
    o.allowed_refs.length > 0 ||
    o.wait_timer_s > env.baseline.wait_timer_s ||
    (o.require_reason && !env.baseline.require_reason)
  );
}

/** No rule protects a deploy: no approver, any ref, no reason. A wait timer
 *  alone protects nothing, since it needs approvers. */
export function protectsNothing(effective: RepoEnvLike["effective"]): boolean {
  return (
    effective.approvers.length === 0 &&
    effective.allowed_ref_layers.every((l) => l.length === 0) &&
    !effective.require_reason
  );
}

/** The This repo cell: a chip saying what this repository's overlay adds, a
 *  warning when nothing protects a deploy, or `null` (the baseline alone). */
export function repoChip(env: RepoEnvLike): { text: string; warn: boolean } | null {
  if (!env.eligible) return { text: "Not eligible", warn: true };
  if (env.overlay) {
    const n = addedApprovers(env).length;
    const parts: string[] = [];
    if (n > 0) parts.push(`+${n} approver${n === 1 ? "" : "s"}`);
    if (tightensBeyondApprovers(env)) parts.push("tightened");
    return { text: parts.join(", ") || "adds nothing", warn: false };
  }
  if (protectsNothing(env.effective)) return { text: "No rules", warn: true };
  return null;
}

/** A piece of a sentence; `mono` pieces are refs, shown in the mono face. */
export type Seg = { text: string; mono?: boolean };

/** The sentence as plain text, mono pieces in backticks (for tests and
 *  titles). */
export function segmentsText(segs: readonly Seg[]): string {
  return segs.map((s) => (s.mono ? `\`${s.text}\`` : s.text)).join("");
}

/** Refs as people say them, each its own pieces: `main`, `v*` tags. */
export const refItems = (refs: readonly string[]): Seg[][] =>
  refs.map((ref) => {
    const short = { text: shortRef(ref), mono: true };
    return ref.startsWith("refs/tags/") ? [short, { text: " tags" }] : [short];
  });

/** One layer's refs as words: `main`, `release/*` or a `v*` tag. */
function refPhrase(layer: readonly string[]): Seg[] {
  const items: Seg[][] = layer.map((ref) =>
    ref.startsWith("refs/tags/")
      ? [{ text: "a " }, { text: shortRef(ref), mono: true }, { text: " tag" }]
      : [{ text: shortRef(ref), mono: true }],
  );
  const out: Seg[] = [];
  items.forEach((item, i) => {
    if (i > 0) out.push({ text: i === items.length - 1 ? " or " : ", " });
    out.push(...item);
  });
  return out;
}

/** What a deploy from this repository needs, in one sentence:
 *  "A deploy from `main` or a `v*` tag needs 3 approvals and a reason, then
 *  waits 5 minutes." One approver is named. A wait timer with no approvers is left out: it does
 *  nothing. */
export function deploySentence(env: RepoEnvLike): Seg[] {
  if (!env.eligible) return [{ text: "Deploys from this repo are refused here." }];
  const e = env.effective;
  const layers = e.allowed_ref_layers.filter((l) => l.length > 0);
  const out: Seg[] = [{ text: "A deploy from " }];
  if (layers.length === 0) out.push({ text: "any branch or tag" });
  layers.forEach((layer, i) => {
    if (i > 0) out.push({ text: " that also matches " });
    out.push(...refPhrase(layer));
  });

  const n = e.approvers.length > 0 ? approvalsNeeded(env) : 0;
  const needs: string[] = [];
  const only = e.approvers.length === 1 ? named(env, e.approvers)[0]!.name : null;
  // A group nobody can name any more is counted, not shown as its id.
  if (n === 1 && only !== null && !namesAGroup(only)) needs.push(`approval from ${only}`);
  else if (n > 0) needs.push(`${n} approval${n === 1 ? "" : "s"}`);
  if (e.require_reason) needs.push("a reason");
  out.push({ text: ` needs ${needs.join(" and ") || "no approval"}` });
  if (n > 0 && e.wait_timer_s > 0) out.push({ text: `, then waits ${durationText(e.wait_timer_s)}` });
  out.push({ text: "." });

  // Merge neighbouring plain pieces, so the sentence is as few nodes as it
  // can be and tests compare whole words.
  return out.reduce<Seg[]>((acc, s) => {
    const last = acc[acc.length - 1];
    if (last && !last.mono && !s.mono) last.text += s.text;
    else acc.push({ ...s });
    return acc;
  }, []);
}

/** One row of the expanded diff: a rule, the org's value, the value in force
 *  for this repository, and whether this repository changed it. `mono` when
 *  the values are ids or refs. */
export type RuleDiffRow = { rule: string; org: string; now: string; changed: boolean; mono: boolean };

/** The expanded row's side-by-side diff: each rule as the org sets it and as
 *  it applies here. An overlay only tightens, so a rule changes when the
 *  overlay adds to it: an approver the org already has, a shorter wait or a
 *  reason the org already asks for changes nothing. Privileges are this
 *  repository's grant; the org sets none. */
export function ruleDiff(env: RepoEnvLike): RuleDiffRow[] {
  const b = env.baseline;
  const o = env.overlay;
  const none = "none";
  const added = addedApprovers(env);
  const refsB = b.allowed_refs.map(shortRef).join(", ");
  const refsO = o && o.allowed_refs.length > 0 ? o.allowed_refs.map(shortRef).join(", ") : "";
  const wait = Math.max(b.wait_timer_s, o?.wait_timer_s ?? 0);
  const grant = env.privilege_grant;
  let privileges = none;
  if (grant && (grant.privileged_images.length > 0 || grant.permit_k8s_overlay)) {
    const n = grant.privileged_images.length;
    const parts: string[] = [];
    if (n > 0) parts.push(`${n} privileged image${n === 1 ? "" : "s"}`);
    if (grant.permit_k8s_overlay) parts.push("raw k8s_overlay allowed");
    privileges = parts.join(", ");
  }
  // A person by handle, a group by name and how many people it has.
  const names = (refs: readonly string[]) =>
    named(env, refs)
      .map((e) => (e.kind === "person" ? e.name : `${e.name} (${peopleCount(e.size)})`))
      .join(", ") || none;
  return [
    {
      rule: "Approvers",
      org: names(b.approvers),
      now: names([...b.approvers, ...added]),
      changed: added.length > 0,
      mono: true,
    },
    {
      rule: "Refs",
      org: refsB || "Any",
      // A ref must match every layer, so two layers read `main and release/*`.
      now: [refsB, refsO].filter((r) => r !== "").join(" and ") || "Any",
      changed: refsO !== "",
      mono: true,
    },
    {
      rule: "Wait",
      org: b.wait_timer_s > 0 ? waitShort(b.wait_timer_s) : none,
      now: wait > 0 ? waitShort(wait) : none,
      changed: !!o && o.wait_timer_s > b.wait_timer_s,
      mono: false,
    },
    {
      rule: "Reason",
      org: b.require_reason ? "Required" : none,
      now: b.require_reason || o?.require_reason ? "Required" : none,
      changed: !!o?.require_reason && !b.require_reason,
      mono: false,
    },
    { rule: "Privileges", org: none, now: privileges, changed: privileges !== none, mono: false },
  ];
}
