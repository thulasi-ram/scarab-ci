// An Environment's rules as its page shows them: five rows, each a name, its
// value in a few words and a quiet note, and the one sentence above them that
// says what a deploy needs. Pure, no DOM and no fetch.
//
// The rows read the form, so a closed row shows an edit not saved yet;
// `changedRules` says which those are. The sentence reads the stored rules.
import { cannotBeMet, resolveEntries, knownApprovers, rosterHeading, type ApproverDetail, type Entry } from "./approvers";
import { wholeNumber } from "./duration-unit";
import { hasEligibleProjects, isPermissive, splitList, type EligibilityLike, type RulesLike } from "./environment-overlays";
import {
  DEFAULT_MAX_APPROVAL_AGE_S,
  durationText,
  formHasApprovers,
  type ApprovalGateLike,
  type EnvironmentEditForm,
} from "./org-environments";
import { baselineAlone, deploySentence, refItems, type Seg } from "./repo-environments";

export type RuleKey = "approvers" | "refs" | "wait" | "gate" | "projects";

export const RULE_LABELS: Record<RuleKey, string> = {
  approvers: "Approvers",
  refs: "Branches and tags",
  wait: "Wait and reason",
  gate: "Approval gate",
  projects: "Projects",
};

export const RULE_KEYS = Object.keys(RULE_LABELS) as RuleKey[];

export type RuleText = { value: Seg[]; note?: string };

/** How many names a row lists before "and 6 more". */
const NAMED = 3;

/** `a, b, c and 6 more`, each name a piece of its own. */
function named(items: readonly Seg[]): Seg[] {
  const out: Seg[] = [];
  items.slice(0, NAMED).forEach((item, i) => {
    if (i > 0) out.push({ text: ", " });
    out.push(item);
  });
  if (items.length > NAMED) out.push({ text: ` and ${items.length - NAMED} more` });
  return out;
}

/** The form's seconds in words, or what was typed when they are none. */
function typedDuration(raw: string): string {
  const n = wholeNumber(raw);
  return n ? durationText(n) : `“${raw.trim()}”`;
}

const plain = (text: string): Seg[] => [{ text }];

function approversText(form: EnvironmentEditForm, entries: readonly Entry[]): RuleText {
  const others = form.gate.selfApproval === "refuse";
  if (entries.length === 0) {
    return { value: plain("None"), ...(others ? { note: "Whoever started a run can not approve it" } : {}) };
  }
  const required = form.gate.requiredApprovals.trim();
  const note = [`${required === "" ? "All" : required} required`, rosterHeading(entries)];
  if (others) note.push("not by whoever started the run");
  if (others && form.gate.unknownStarter === "usual_approvals") note.push("no second approval when that is unknown");
  return { value: named(entries.map((e) => ({ text: e.name }))), note: note.join(" · ") };
}

function refsText(form: EnvironmentEditForm): RuleText {
  const refs = splitList(form.baseline.allowedRefs);
  if (refs.length === 0) return { value: plain("Any") };
  const items = refItems(refs);
  const value: Seg[] = [];
  items.forEach((item, i) => value.push(...(i > 0 ? [{ text: ", " }, ...item] : item)));
  return { value };
}

function waitText(form: EnvironmentEditForm): RuleText {
  const wait = form.baseline.waitTimerS.trim();
  const waits = formHasApprovers(form.baseline) && wait !== "" && wait !== "0";
  return {
    value: plain(
      `${waits ? typedDuration(wait) : "No wait"} · reason ${form.baseline.requireReason ? "required" : "optional"}`,
    ),
  };
}

function gateText(form: EnvironmentEditForm): RuleText {
  if (!formHasApprovers(form.baseline)) return { value: plain("Not used"), note: "Needs an approver" };
  const g = form.gate;
  const adds = g.missingGateMode === "add";
  const expiry = g.addedGateExpiryS.trim() === "" ? "Gate never expires" : `Gate expires in ${typedDuration(g.addedGateExpiryS)}`;
  const age = g.maxApprovalAgeS.trim() === "" ? durationText(DEFAULT_MAX_APPROVAL_AGE_S) : typedDuration(g.maxApprovalAgeS);
  const newer = g.replaceWaitingRuns === "allow" ? "newer run replaces waiting runs" : "newer run waits its turn";
  const note = [...(adds ? [expiry] : []), `approval valid for ${age}`, newer].join(" · ");
  return {
    value: plain(adds ? "Added when missing" : "Run refused when missing"),
    note: note[0]!.toUpperCase() + note.slice(1),
  };
}

function projectsText(form: EnvironmentEditForm, org: string): RuleText {
  if (form.allProjects) return { value: plain(`All projects in ${org}`) };
  const patterns = splitList(form.patterns);
  if (patterns.length === 0) return { value: plain("None"), note: "Pipelines that name this environment are refused" };
  return { value: named(patterns.map((text) => ({ text, mono: true }))) };
}

/** What the row of `key` says. `entries` are the form's approvers, resolved. */
export function ruleText(
  key: RuleKey,
  form: EnvironmentEditForm,
  entries: readonly Entry[],
  org: string,
): RuleText {
  switch (key) {
    case "approvers":
      return approversText(form, entries);
    case "refs":
      return refsText(form);
    case "wait":
      return waitText(form);
    case "gate":
      return gateText(form);
    case "projects":
      return projectsText(form, org);
  }
}

const sameNames = (a: string, b: string) => splitList(a).join("\n") === splitList(b).join("\n");
/** Do two number fields store the same? `blank` is what an empty one means. */
const sameNumber = (a: string, b: string, blank: number | null) => {
  const stores = (raw: string) => (raw.trim() === "" ? blank : (wholeNumber(raw) ?? raw.trim()));
  return stores(a) === stores(b);
};

/** The rows `form` changed, in their order on the page. What a Save
 *  would store the same is no change (spacing, a default left blank), and
 *  neither is the hidden list while every project may deploy. */
export function changedRules(stored: EnvironmentEditForm, form: EnvironmentEditForm): RuleKey[] {
  const b = [stored.baseline, form.baseline] as const;
  const g = [stored.gate, form.gate] as const;
  const same: Record<RuleKey, boolean> = {
    approvers:
      sameNames(b[0].approvers, b[1].approvers) &&
      sameNumber(g[0].requiredApprovals, g[1].requiredApprovals, null) &&
      g[0].selfApproval === g[1].selfApproval &&
      g[0].unknownStarter === g[1].unknownStarter,
    refs: sameNames(b[0].allowedRefs, b[1].allowedRefs),
    wait:
      b[0].requireReason === b[1].requireReason &&
      (sameNumber(b[0].waitTimerS, b[1].waitTimerS, 0) || !formHasApprovers(b[1])),
    gate:
      g[0].missingGateMode === g[1].missingGateMode &&
      sameNumber(g[0].addedGateExpiryS, g[1].addedGateExpiryS, null) &&
      sameNumber(g[0].maxApprovalAgeS, g[1].maxApprovalAgeS, DEFAULT_MAX_APPROVAL_AGE_S) &&
      g[0].replaceWaitingRuns === g[1].replaceWaitingRuns,
    projects:
      stored.allProjects === form.allProjects && (form.allProjects || sameNames(stored.patterns, form.patterns)),
  };
  return RULE_KEYS.filter((k) => !same[k]);
}

/** The stored record the sentence reads. Structural. */
export type RuledEnvironmentLike = {
  protection: RulesLike & { approval_gate?: ApprovalGateLike | null };
  eligibility: EligibilityLike;
  approver_details?: readonly ApproverDetail[] | null;
  managed_by_chart?: { waiting?: readonly unknown[] } | null;
};

/** What a deploy needs here, and what stops every deploy, if anything does. */
export function environmentSentence(env: RuledEnvironmentLike): { text: Seg[]; open: boolean; problem: string | null } {
  if (!hasEligibleProjects(env.eligibility)) {
    return { text: plain("No project may deploy here."), open: false, problem: null };
  }
  const p = env.protection;
  const text = deploySentence(baselineAlone(env));
  if (isPermissive(p)) return { text: [{ text: "Not protected. " }, ...text], open: true, problem: null };
  const entries = resolveEntries(p.approvers, knownApprovers(p.approvers, env.approver_details));
  const stuck = cannotBeMet(p.approval_gate?.required_approvals ?? null, entries);
  const waiting = env.managed_by_chart?.waiting?.length ?? 0;
  if (waiting === 0) return { text, open: false, problem: stuck };
  // The chart names people and groups Scarab does not know: the page lists
  // them with what settles each, so this only counts them.
  const missing = `${waiting} approver${waiting === 1 ? " was" : "s were"} not found`;
  return { text, open: false, problem: stuck ? `${missing}, so nothing can be approved.` : `${missing}.` };
}

/** What a project's own overlay adds to the rules: `Adds 1 approver, a
 *  reason, a 5 minutes wait`, or that it adds nothing. */
export function overlayAdds(o: RulesLike): Seg[] {
  const parts: Seg[][] = [];
  const n = o.approvers.length;
  if (n > 0) parts.push(plain(`${n} approver${n === 1 ? "" : "s"}`));
  if (o.require_reason) parts.push(plain("a reason"));
  if (o.wait_timer_s > 0) parts.push(plain(`a wait of ${durationText(o.wait_timer_s)}`));
  if (o.allowed_refs.length > 0) {
    parts.push([{ text: "only " }, ...refItems(o.allowed_refs).flatMap((r, i) => (i > 0 ? [{ text: ", " }, ...r] : r))]);
  }
  if (parts.length === 0) return plain("Adds no rule");
  return [{ text: "Adds " }, ...parts.flatMap((p, i) => (i > 0 ? [{ text: ", " }, ...p] : p))];
}
