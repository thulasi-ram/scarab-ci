// One row of the Runs list, as words: the status mark, the headline, line 2
// (the trigger, where the Run came from, a deploy Run's Environment), the
// status word and its hover card, the order and day groups of the list, and
// the Runs that arrive while it is read. Pure, so the list and its tests agree
// without a DOM.
import type { components } from "./api/schema";
import { expiryWaitSecs, rejecterSegments, waitText, type Segment } from "./gates";
import { statusWord, stepDisplayName } from "./run-page";

/** The glyph inside a row's status mark. `null` draws the mark with no glyph:
 *  a spinning ring for a running Run, a dashed ring for a pending one. */
export function statusGlyph(status: string): string | null {
  switch (status) {
    case "succeeded":
      return "check";
    case "failed":
      return "x";
    case "dead_lettered":
      return "exclamation";
    case "cancelled":
      return "minus";
    case "suspended":
      return "pause";
    // A failed Run whose every failed step is a gate someone rejected.
    case "rejected":
      return "octagon-x";
    case "refused":
      return "ban";
  }
  return null;
}

/** A branch or tag ref without its `refs/heads/` or `refs/tags/` prefix. */
export function shortRef(ref: string | null | undefined): string | null {
  if (!ref) return null;
  return ref.replace(/^refs\/(heads|tags)\//, "");
}

/** The pull request number in a `refs/pull/<n>/head` ref, which is what a
 *  pull_request Run records as its ref. */
export function pullNumber(ref: string | null | undefined): number | null {
  const m = /^refs\/pull\/(\d+)\//.exec(ref ?? "");
  return m ? Number(m[1]) : null;
}

/** The branch the Branch filter lists and matches for a Run: a push's or a
 *  manual Run's branch, a tag, or a pull request's head branch (what line 2
 *  shows). A pull request ref (`refs/pull/7/head`) is never a branch. */
export function runBranch(o: { kind?: string | null; ref?: string | null; head?: string | null }): string | null {
  const ref = o.ref && !o.ref.startsWith("refs/pull/") ? shortRef(o.ref) : null;
  if (o.kind === "pull_request") return o.head || ref;
  return ref;
}

/** Line 1's headline. `muted` marks a stand-in for a Run that has none. */
export function runHeadline(kind: string | null | undefined, title: string | null | undefined): { text: string; muted: boolean } {
  // A cron Run's title is its expression, which line 2 shows.
  if (kind === "cron") return { text: "Scheduled run", muted: false };
  if (title) return { text: title, muted: false };
  return { text: kind === "api" ? "Started from the API" : "No headline", muted: true };
}

/** What the phrase is built from. */
export type Origin = {
  kind?: string | null;
  /** The ref as the server records it (`refs/heads/main`, `refs/pull/7/head`). */
  ref?: string | null;
  pr?: number | null;
  /** A pull request's head branch, from a server that sends it. */
  head?: string | null;
  /** A pull request's base branch. */
  base?: string | null;
  /** A cron Run's title: the expression that fired. */
  title?: string | null;
};

/** One piece of the phrase. `pr` is the forge link; `arrow` carries its own
 *  spaces when drawn (` → `, or `→ ` when it leads). */
export type PhrasePart =
  | { t: "text"; text: string }
  | { t: "mono"; text: string }
  | { t: "muted"; text: string }
  | { t: "arrow" }
  | { t: "pr"; n: number };

/** Line 2's first column: the trigger in words, with the PR number or the
 *  tag beside it (`pr #213`, `tag v0.7.2`). The words are lowercase, so
 *  they read at one size. `muted` is a Run with no trigger
 *  recorded, whose words span the first two columns. */
export type KindCell = { word: string; token: PhrasePart | null; muted: boolean };

/** Line 2's first two parts: the trigger (a fixed column) and where the Run
 *  came from (which gives way first). `push` + `main`; `pr #213` +
 *  `feat/x → main`; `tag v0.7.2` + nothing; `manual` + `on feat/x`;
 *  `schedule` + `0 2 * * * on main`. A pull_request Run records
 *  `refs/pull/<n>/head`, so its head branch comes from `head`; without it the
 *  phrase is `→ main`, and `tight` is set: it follows the trigger with no
 *  column gap. */
export function kindFirst(o: Origin): { kind: KindCell; where: PhrasePart[]; tight: boolean } {
  const line = kindAndWhere(o);
  return { ...line, tight: line.where[0]?.t === "arrow" };
}

function kindAndWhere(o: Origin): { kind: KindCell; where: PhrasePart[] } {
  const ref = o.ref ?? null;
  const branch = ref && !ref.startsWith("refs/pull/") ? shortRef(ref) : null;
  const on: PhrasePart[] = branch ? [{ t: "mono", text: branch }] : [];
  const cell = (word: string, token: PhrasePart | null = null): KindCell => ({ word, token, muted: false });
  switch (o.kind) {
    case null:
    case undefined:
    case "":
      return { kind: { word: "no trigger recorded", token: null, muted: true }, where: [] };
    case "push":
      return { kind: cell("push"), where: branch ? [{ t: "mono", text: branch }] : [] };
    case "pull_request": {
      const n = o.pr ?? pullNumber(ref);
      // The number and the head branch say which change it is; the base
      // branch is left out. A Run saved before head branches were kept
      // falls back to `→ base`.
      const head = o.head || branch;
      const where: PhrasePart[] = head
        ? [{ t: "mono", text: head }]
        : o.base
          ? [{ t: "arrow" }, { t: "mono", text: o.base }]
          : [];
      return { kind: cell("pr", n != null ? { t: "pr", n } : null), where };
    }
    case "tag":
    case "release":
      return { kind: cell(o.kind, branch ? { t: "mono", text: branch } : null), where: [] };
    case "cron":
      // The schedule's own expression is what tells two scheduled Runs apart.
      return { kind: cell("schedule"), where: o.title ? [{ t: "mono", text: o.title }] : [] };
    case "manual":
      return { kind: cell("manual"), where: on };
    case "api":
      return { kind: cell("api"), where: on };
    default:
      return { kind: cell(o.kind.replace(/_/g, " ")), where: on };
  }
}

/** The first column as plain text, as it reads on screen. */
export function kindText(k: KindCell): string {
  return k.token ? `${k.word} ${phraseText([k.token])}` : k.word;
}

/** The author's place on line 2: the Actor, or a muted `—` (a schedule has
 *  no author; its kind column already says `schedule`). */
export function authorSlot(_kind: string | null | undefined, actor: string | null | undefined): { text: string; muted: boolean } {
  if (actor) return { text: actor, muted: false };
  return { text: "—", muted: true };
}

/** A name cut to `max` characters with "…" at the end. Pipeline and
 *  Environment names are set in Mono, so a character count is a width, and
 *  the cut leaves no gap before what follows (a CSS ellipsis does). */
export function cutName(name: string, max = 24): string {
  const chars = [...name];
  return chars.length <= max ? name : chars.slice(0, max - 1).join("") + "…";
}

/** The phrase as plain text, as it reads on screen. */
export function phraseText(parts: PhrasePart[]): string {
  return parts
    .map((p, i) => {
      switch (p.t) {
        case "arrow":
          return i === 0 ? "→ " : " → ";
        case "pr":
          return `#${p.n}`;
        default:
          return p.text;
      }
    })
    .join("");
}

/** A deploy Run's mark at the end of line 2: the Environment it deploys into
 *  (cut at 18 characters), or `deploy` when it names none. `null` for a Run
 *  that does not deploy. */
export type DeployTag = { text: string; title: string };

export function deployTag(deploy: boolean | null | undefined, environment: string | null | undefined): DeployTag | null {
  if (!deploy) return null;
  if (!environment) return { text: "deploy", title: "deploy run" };
  return { text: cutName(environment, 18), title: `deploy run into ${environment}` };
}

/** Line 2 as the parts it shows, in their order on screen: the trigger,
 *  where the Run came from, the short hash, the author, and a deploy Run's
 *  Environment last. Empty parts are left out. */
export function lineTwoParts(l: {
  kind: KindCell;
  where: PhrasePart[];
  sha?: string | null;
  author: { text: string };
  deploy: DeployTag | null;
}): string[] {
  const parts = [kindText(l.kind), phraseText(l.where), l.sha ? l.sha.slice(0, 7) : "—", l.author.text];
  if (l.deploy) parts.push(l.deploy.text);
  return parts.filter((p) => p !== "");
}

// ── The status word and line 3 ──────────────────────────────────────────────────────

/** The runs list fields the status phrase reads. Each is optional, so an
 *  older server's rows read as plain status words. */
export type RunRowFields = Partial<
  Pick<
    components["schemas"]["RunSummaryDto"],
    "replaced_by" | "replaced_while" | "failed_step" | "failed_steps_count" | "waiting_for" | "failed_gate"
  >
>;

/** What a Run waits for, by gate kind: "approval", "a timer". */
export function waitingWord(kind: string): string {
  switch (kind) {
    case "manual":
    case "environment_approval":
      return "approval";
    case "timer":
      return "a timer";
    case "external":
      return "an external check";
    case "plugin":
      return "a plugin";
  }
  return kind.replace(/_/g, " ");
}

/** How a Run was replaced: `number` is the replacing Run's `#N` when that
 *  Run is on the page, else `null`. */
export type Replaced = { number: number | null };

/** A piece of the status word's hover card: words, or a value set in Mono
 *  (a step name, a Run number). */
export type DetailPart = { t: "text"; text: string } | { t: "mono"; text: string };

/** What the status word leaves out, for its hover card. `text` is the card
 *  as one line (its accessible description). */
export type StatusDetail = { parts: DetailPart[]; text: string; tone: "failed" | "rejected" | "waiting" | "replaced" };

/** A refused trigger's card: why it was refused, then each fix, then the
 *  other errors, one to a line. A message may hold a YAML snippet to paste,
 *  so its own lines are kept. */
export function refusalDetail(what: string, fixes: string[], others: string[]): StatusDetail {
  const lines = [what, ...fixes, ...others];
  return detail("failed", { t: "text", text: lines.join("\n") });
}

/** The status word's card: `open` while it shows; `pinned` while it stays
 *  open for its text to be selected and copied. */
export type CardState = { open: boolean; pinned: boolean };

export const CLOSED_CARD: CardState = { open: false, pinned: false };

/** What happens to the card:
 *  - `preview`: the mouse rests on the word, or the keyboard focuses it;
 *  - `unpreview`: the mouse leaves the word, or the word loses focus;
 *  - `toggle`: a click, a tap, Enter or Space on the word;
 *  - `escape`, `outside` (a press on neither the word nor the card),
 *    `scroll` (of the page, not of the card) and `resize`. */
export type CardEvent = "preview" | "unpreview" | "toggle" | "escape" | "outside" | "scroll" | "resize";

/** The card after `e`. A preview opens it; leaving the word or losing focus
 *  closes a preview but not a pinned card; a click pins it, a second click
 *  closes it; Escape, a press elsewhere, a scroll or a resize close it. */
export function cardNext(s: CardState, e: CardEvent): CardState {
  switch (e) {
    case "preview":
      return s.open ? s : { open: true, pinned: false };
    case "unpreview":
      return s.pinned ? s : CLOSED_CARD;
    case "toggle":
      return s.pinned ? CLOSED_CARD : { open: true, pinned: true };
    default:
      return CLOSED_CARD;
  }
}

/** The right column's one word (`tone` is the status whose ink it takes),
 *  and its hover card's detail when there is one. */
export type RowStatusView = { word: string; tone: string; detail: StatusDetail | null };

const detail = (tone: StatusDetail["tone"], ...parts: DetailPart[]): StatusDetail => ({
  parts,
  text: parts.map((p) => p.text).join(""),
  tone,
});

/** Where a Run of a `replace-waiting` group was stopped, as the end of
 *  `replaced by #130 …`. Nothing had deployed in any of them. */
export function replacedWhileText(w: string): string {
  switch (w) {
    case "queued":
      return "while queued";
    case "awaiting_approval":
      return "while waiting for approval";
    case "before_commit_point":
      return "before it started deploying";
  }
  return w.replace(/_/g, " ");
}

/** The Run that replaced this one, when it was replaced: only a cancelled
 *  Run is. A Run in any other status with `replaced_by` set reads as its own
 *  status and keeps its own place in the list. */
export function replacedBy(r: { status: string; replaced_by?: string | null }): string | null {
  return r.status === "cancelled" ? (r.replaced_by ?? null) : null;
}

/** A gate's rejecter as card parts: ids and names set in Mono stay Mono. */
function segmentParts(segs: readonly Segment[]): DetailPart[] {
  return segs.map((g) => (g.role === "mono" || g.role === "id" ? { t: "mono", text: g.text } : { t: "text", text: g.text }));
}

/** A failed Run that a gate stopped: `Rejected`, with `rejected by a.kim:
 *  not today`, when every failed step is a gate someone rejected; else
 *  `Failed`, with `approval expired after 30m`, or with the other failed step
 *  first (`failed at build +1 · rejected by a.kim` when a third step failed). */
function gateStopStatus(g: NonNullable<RunRowFields["failed_gate"]>, failedSteps: number | null | undefined): RowStatusView {
  // `failedSteps` counts every failed step: the gate that stopped the Run and
  // `other_failed_step` are two of them, the rest follow as `+N`.
  const more = (failedSteps ?? 0) - 2;
  const other: DetailPart[] = g.other_failed_step
    ? [
        { t: "text", text: "failed at " },
        { t: "mono", text: `${stepDisplayName(g.other_failed_step)}${more > 0 ? ` +${more}` : ""}` },
        { t: "text", text: " · " },
      ]
    : [];
  if (g.outcome === "rejected") {
    const who = segmentParts(rejecterSegments(g.by, g.via));
    if (other.length > 0) {
      return { word: "Failed", tone: "failed", detail: detail("failed", ...other, { t: "text", text: "rejected by " }, ...who) };
    }
    const reason = g.reason?.trim() ? [{ t: "text", text: `: ${g.reason.trim()}` } as DetailPart] : [];
    return { word: "Rejected", tone: "rejected", detail: detail("rejected", { t: "text", text: "rejected by " }, ...who, ...reason) };
  }
  const secs = expiryWaitSecs(g.reason);
  const expired = secs != null ? `approval expired after ${waitText(secs)}` : "approval expired";
  return { word: "Failed", tone: "failed", detail: detail("failed", ...other, { t: "text", text: expired }) };
}

/** A row's status: `Failed`, with `failed at test · macos +1` in its card;
 *  `Rejected` or `Failed` for a Run a gate stopped (see `gateStopStatus`);
 *  `Waiting`, with `waiting for approval`; a cancelled Run that a newer one
 *  replaced reads `Replaced`, with `replaced by #130`, and, when a
 *  `replace-waiting` group replaced it, where it stopped (`while waiting for
 *  approval`); else the plain word
 *  and no card. An older server's row, without the runs list fields, reads
 *  its word. */
export function rowStatus(r: { status: string } & RunRowFields, replaced: Replaced | null): RowStatusView {
  if (replaced && r.status === "cancelled") {
    const by: DetailPart[] =
      replaced.number != null
        ? [{ t: "text", text: "replaced by " }, { t: "mono", text: `#${replaced.number}` }]
        : [{ t: "text", text: "replaced by a newer Run" }];
    const stage = r.replaced_while ? replacedWhileText(r.replaced_while) : null;
    const d = detail("replaced", ...by, ...(stage ? [{ t: "text" as const, text: ` ${stage}` }] : []));
    return { word: "Replaced", tone: "cancelled", detail: d };
  }
  if (r.status === "suspended") {
    const d = r.waiting_for ? detail("waiting", { t: "text", text: `waiting for ${waitingWord(r.waiting_for.kind)}` }) : null;
    return { word: "Waiting", tone: r.status, detail: d };
  }
  if (r.status === "failed" && r.failed_gate) return gateStopStatus(r.failed_gate, r.failed_steps_count);
  const word = statusWord(r.status);
  if ((r.status === "failed" || r.status === "dead_lettered") && r.failed_step) {
    const more = (r.failed_steps_count ?? 1) - 1;
    const step = `${stepDisplayName(r.failed_step)}${more > 0 ? ` +${more}` : ""}`;
    return { word, tone: r.status, detail: detail("failed", { t: "text", text: "failed at " }, { t: "mono", text: step }) };
  }
  return { word, tone: r.status, detail: null };
}

// ── Replaced Runs ──────────────────────────────────────────────────────────

/** A Run a newer one replaced, kept with the top row that replaced it. */
export type ReplacedKid<T> = { row: T; replaced: Replaced };

/** The Runs a top row replaced, newest first (a chain included). */
export type ReplacedGroup<T> = { kids: ReplacedKid<T>[] };

/** A top row of the list once replaced Runs are placed. `replaced` is set on
 *  every Run that has a replacer; `group` holds the Runs this one replaced,
 *  or is null when it replaced none on the page. */
export type Placed<T> = { row: T; replaced: Replaced | null; group: ReplacedGroup<T> | null };

type RowLike = { kind: string; at: number };
type RunLike = { id: string; run_number?: number | null; replaced_by?: string | null };

/** Takes each replaced Run out of the list and into the group of the Run that
 *  replaced it, following the chain to the newest (a Run replaced twice goes
 *  with the third). A group keeps time order, newest first. A Run whose
 *  replacer is not in `rows` (not loaded, or hidden by a filter) keeps its
 *  place and has `replaced.number` null. `rows` is newest first; refused
 *  triggers never replace or get replaced. */
export function placeReplaced<T extends RowLike>(rows: readonly T[], run: (row: T) => RunLike | null): Placed<T>[] {
  const byId = new Map<string, T>();
  for (const row of rows) {
    const r = run(row);
    if (r) byId.set(r.id, row);
  }
  // The newest Run of the chain that is on the page, or null when the direct
  // replacer is not.
  const top = (row: T): T | null => {
    let cur = row;
    const seen = new Set<string>();
    for (;;) {
      const r = run(cur)!;
      seen.add(r.id);
      const next = r.replaced_by ? byId.get(r.replaced_by) : undefined;
      if (!next || seen.has(run(next)!.id)) return cur === row ? null : cur;
      cur = next;
    }
  };
  const replacedOf = (row: T): Replaced | null => {
    const by = run(row)?.replaced_by;
    if (!by) return null;
    const rep = byId.get(by);
    return { number: rep ? (run(rep)!.run_number ?? null) : null };
  };
  const under = new Map<T, ReplacedKid<T>[]>();
  for (const row of rows) {
    const t = run(row) ? top(row) : null;
    if (!t) continue;
    const kids = under.get(t) ?? [];
    kids.push({ row, replaced: replacedOf(row)! });
    under.set(t, kids);
  }
  const placed = new Set<T>();
  for (const kids of under.values()) for (const k of kids) placed.add(k.row);
  const out: Placed<T>[] = [];
  for (const row of rows) {
    if (placed.has(row)) continue;
    const kids = under.get(row);
    out.push({ row, replaced: replacedOf(row), group: kids ? { kids } : null });
  }
  return out;
}

/** The strip's words after the count: `replaced Run`, `replaced Runs`. */
export function replacedNoun(n: number): string {
  return n === 1 ? "replaced Run" : "replaced Runs";
}

/** The strip's words: `1 replaced Run`, `3 replaced Runs`. */
export function replacedLabel(n: number): string {
  return `${n} ${replacedNoun(n)}`;
}

/** The numbers on a closed strip: `#148 #146 #144`, newest first. A Run with
 *  no number is left out; past five, the rest read `+N more`. */
export function replacedNumbers<T>(kids: readonly ReplacedKid<T>[], number: (row: T) => number | null | undefined): string {
  const ns = kids.map((k) => number(k.row)).filter((n): n is number => n != null);
  const shown = ns.slice(0, 5).map((n) => `#${n}`);
  if (ns.length > 5) shown.push(`+${ns.length - 5} more`);
  return shown.join(" ");
}

/** A replaced Run's start time beside the Run that replaced it: `14:05`, or
 *  `15 Dec 17:48` when it started on another day than `hostAt`. */
export function clockBeside(ms: number, hostAt: number): string {
  if (dayKey(ms) === dayKey(hostAt)) return clockTime(ms);
  const d = new Date(ms);
  const year = d.getFullYear() === new Date(hostAt).getFullYear() ? "" : ` ${d.getFullYear()}`;
  return `${d.getDate()} ${MONTHS[d.getMonth()]}${year} ${clockTime(ms)}`;
}

/** When the Runs of a group started, oldest to newest: `09:10 – 14:05`, one
 *  time for one Run. An end on another day than the replacer carries its
 *  date. */
export function replacedSpan<T extends RowLike>(group: ReplacedGroup<T>, hostAt: number): string {
  const { kids } = group;
  if (kids.length === 0) return "";
  const newest = clockBeside(kids[0].row.at, hostAt);
  if (kids.length === 1) return newest;
  return `${clockBeside(kids[kids.length - 1].row.at, hostAt)} – ${newest}`;
}

// ── Day groups ─────────────────────────────────────────────────────────────

const WEEKDAYS = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
const MONTHS = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

/** The local calendar day of an instant, as a key that sorts and compares. */
function dayKey(ms: number): string {
  const d = new Date(ms);
  return `${d.getFullYear()}-${d.getMonth()}-${d.getDate()}`;
}

/** A day header's name in local time: `Today`, `Yesterday`, else
 *  `Saturday 22 Nov` (with the year when it is not this year's). */
export function dayLabel(ms: number, now: number): string {
  const d = new Date(ms);
  if (dayKey(ms) === dayKey(now)) return "Today";
  const y = new Date(now);
  y.setDate(y.getDate() - 1);
  if (dayKey(ms) === dayKey(y.getTime())) return "Yesterday";
  const year = d.getFullYear() === new Date(now).getFullYear() ? "" : ` ${d.getFullYear()}`;
  return `${WEEKDAYS[d.getDay()]} ${d.getDate()} ${MONTHS[d.getMonth()]}${year}`;
}

/** A local clock time, `14:05`. */
export function clockTime(ms: number): string {
  const d = new Date(ms);
  return `${String(d.getHours()).padStart(2, "0")}:${String(d.getMinutes()).padStart(2, "0")}`;
}

/** One local day of the list. `at` is its first row's time: the header's
 *  name is `dayLabel(at, now)`, read where it is drawn, so the groups do not
 *  depend on the clock. */
export type DayGroup<T> = { key: string; at: number; items: Placed<T>[]; count: number; failed: number };

/** Splits the top rows into local days, in list order. Replaced Runs go with
 *  the row that replaced them and are not counted: a header counts the rows
 *  it shows closed, so it does not change when a group opens. `failed`
 *  counts failed and dead-lettered Runs and refused triggers. */
export function dayGroups<T extends RowLike>(items: readonly Placed<T>[], status: (row: T) => string): DayGroup<T>[] {
  const out: DayGroup<T>[] = [];
  for (const item of items) {
    const key = dayKey(item.row.at);
    let g = out[out.length - 1];
    // `count` is the rows shown (top rows), so it can differ from the status
    // segments' counts, which count every Run.
    if (!g || g.key !== key) {
      g = { key, at: item.row.at, items: [], count: 0, failed: 0 };
      out.push(g);
    }
    g.items.push(item);
    g.count += 1;
    const s = status(item.row);
    if (s === "failed" || s === "dead_lettered" || s === "refused") g.failed += 1;
  }
  return out;
}

/** One entry of the flattened list: a day header, a top row, the strip under
 *  a row that replaced others, or one of those replaced Runs while its strip
 *  is open. `hostKey` is the strip's replacer's key; `host` is that row. */
export type ListEntry<T> =
  | { t: "day"; g: DayGroup<T> }
  | { t: "row"; item: Placed<T> }
  | { t: "strip"; host: Placed<T>; hostKey: string; group: ReplacedGroup<T>; open: boolean }
  | { t: "kid"; item: ReplacedKid<T>; host: Placed<T>; last: boolean };

/** The day groups flattened to keys, so a `<For>` over the keys keeps each
 *  entry's DOM across polls. A day is `d:<day>`, a row its own `key`, a strip
 *  `s:<the replacer's key>`; a replaced Run keeps its own key and is listed
 *  only while its replacer's key is in `open`. */
export function listEntries<T extends RowLike>(
  groups: readonly DayGroup<T>[],
  open: ReadonlySet<string>,
  key: (row: T) => string,
): { order: string[]; byKey: Map<string, ListEntry<T>> } {
  const order: string[] = [];
  const byKey = new Map<string, ListEntry<T>>();
  const add = (k: string, e: ListEntry<T>) => {
    order.push(k);
    byKey.set(k, e);
  };
  for (const g of groups) {
    let dk = `d:${g.key}`;
    while (byKey.has(dk)) dk += "+";
    add(dk, { t: "day", g });
    for (const item of g.items) {
      const hostKey = key(item.row);
      add(hostKey, { t: "row", item });
      const group = item.group;
      if (!group || group.kids.length === 0) continue;
      const isOpen = open.has(hostKey);
      add(`s:${hostKey}`, { t: "strip", host: item, hostKey, group, open: isOpen });
      if (!isOpen) continue;
      group.kids.forEach((kid, i) => add(key(kid.row), { t: "kid", item: kid, host: item, last: i === group.kids.length - 1 }));
    }
  }
  return { order, byKey };
}

/** A day header's summary: `9 runs · 3 failed or refused`, as its two parts. */
export function daySummary(g: { count: number; failed: number }): { runs: string; failed: string | null } {
  return {
    runs: `${g.count} ${g.count === 1 ? "run" : "runs"}`,
    failed: g.failed > 0 ? `${g.failed} failed or refused` : null,
  };
}

// ── Runs that arrive while the list is read ──────────────────────────────

/** Splits the latest rows into the ones on screen and the ones that arrived
 *  since the reader last asked for them (`seen` holds the keys on screen).
 *  A row on screen keeps its place and takes its new fields; an arrived row
 *  waits behind the `N new Runs` pill, so the list does not move under the
 *  reader. Order is kept in both parts. */
export function splitArrived<T>(
  rows: readonly T[],
  key: (row: T) => string,
  seen: ReadonlySet<string>,
): { shown: T[]; arrived: T[] } {
  const shown: T[] = [];
  const arrived: T[] = [];
  for (const row of rows) (seen.has(key(row)) ? shown : arrived).push(row);
  return { shown, arrived };
}

/** What happens to the Runs of the view that arrived: with rows on screen
 *  they wait behind the pill (`pill` is how many); with none on screen
 *  nothing would move, so they are shown at once (`showNow`). */
export function arrivedView(onScreen: number, arrived: number): { showNow: boolean; pill: number } {
  if (arrived === 0) return { showNow: false, pill: 0 };
  if (onScreen === 0) return { showNow: true, pill: 0 };
  return { showNow: false, pill: arrived };
}

/** The pill's words: `1 new Run`, `3 new Runs`. */
export function arrivedLabel(n: number): string {
  return `${n} new ${n === 1 ? "Run" : "Runs"}`;
}
