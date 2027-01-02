// A Run's files that an admin has had deleted before their period was over: which of
// them a deletion covers, and what the Run page says of it. From the request on nobody
// can read them, whether or not their bytes are still stored.
import type { FileDeletion, FileDeletionPreview } from "./api/runs";
import type { components } from "./api/schema";
import { dayMonth } from "./fmt";
import { formatSize } from "./format";

export type NeedingRun = components["schemas"]["NeedingRunDto"];
export type DeletedKind = "logs" | "artifacts" | "outputs" | "uploaded_files" | "secret_inputs";
type KindProgress = components["schemas"]["FileDeletionKindDto"];

const WORDS: Record<DeletedKind, string> = {
  logs: "logs",
  artifacts: "artifacts",
  outputs: "stored outputs",
  uploaded_files: "uploaded files",
  secret_inputs: "secret inputs",
};

/** The longest reason the server takes, in characters. */
export const MAX_REASON = 200;

/** What a file belongs to: a try of a step, a shared service of a version, or the
 *  Run itself. */
export type FileOf = { step: string; attempt: string } | { version: number } | "run";

/** The latest deletion that covers the `kind` of `of`, if one does. While it is not
 *  finished it covers the whole Run. */
export function deletionOf(all: readonly FileDeletion[], kind: DeletedKind, of: FileOf): FileDeletion | null {
  const covers = (d: FileDeletion): boolean => {
    if (!d.kinds.some((k) => k.kind === kind)) return false;
    if (d.finished_at == null || of === "run") return true;
    if ("version" in of) return d.last_version != null && of.version <= d.last_version;
    return (d.attempts[of.step] ?? []).includes(of.attempt);
  };
  return all.find(covers) ?? null;
}

const person = (d: FileDeletion) => d.requested_by.display_name || d.requested_by.handle;

/** In place of the files of one kind: who deleted them, and when. */
export function deletedText(d: FileDeletion, kind: DeletedKind): string {
  const on = dayMonth(d.requested_at);
  return d.kinds.find((k) => k.kind === kind)?.state === "finished"
    ? `${person(d)} deleted these ${WORDS[kind]} on ${on}, before their retention ended.`
    : `${person(d)} asked on ${on} to delete these ${WORDS[kind]}. Nobody can read them any more.`;
}

function listed(words: string[]): string {
  return words.length < 2 ? words.join("") : `${words.slice(0, -1).join(", ")} and ${words[words.length - 1]}`;
}

/** The kinds worth a line: not one that had nothing stored. */
export const shownKinds = (d: FileDeletion) => d.kinds.filter((k) => k.state !== "finished" || k.objects > 0);

/** The first line of a deletion: who deletes what, and since when. */
export function deletionTitle(d: FileDeletion): string {
  const what = listed(d.kinds.map((k) => WORDS[k.kind as DeletedKind] ?? k.kind));
  const on = dayMonth(d.requested_at);
  return d.finished_at != null
    ? `${person(d)} deleted this run's ${what} on ${on}`
    : `${person(d)} is deleting this run's ${what}, asked on ${on}`;
}

/** Whether a Run may not go on: a deletion of its files is not finished. */
export const deleting = (all: readonly FileDeletion[]): boolean => all.some((d) => d.finished_at == null);

const count = (n: number, one: string) => `${n} ${n === 1 ? one : `${one}s`}`;

/** How far one kind is: a word, and the rest of the sentence. */
export function progressOf(k: KindProgress): { kind: string; state: string; detail: string } {
  const word = WORDS[k.kind as DeletedKind] ?? k.kind;
  const kind = word[0]!.toUpperCase() + word.slice(1);
  const size = k.kind === "secret_inputs" ? count(k.objects, "value") : `${count(k.objects, "object")}, ${formatSize(k.bytes)}`;
  if (k.state === "finished") {
    return { kind, state: "deleted", detail: size };
  }
  if (k.kept > 0) {
    return { kind, state: `${k.kept} kept for now`, detail: k.note ? afterReaders(k.note) : "another run needs them" };
  }
  return { kind, state: "being deleted", detail: k.note ? afterReaders(k.note) : size };
}

/** The server's note without "nobody can read them", which the notice says once. */
const afterReaders = (note: string) => note.replace(/^nobody can read them; /, "");

/** A Run that needs a file, as a link text: its number, and its repository when that is
 *  another one. */
export function needingLabel(run: NeedingRun, repo: string): string {
  const number = run.number != null ? `#${run.number}` : run.id.slice(0, 8);
  return run.repository === repo ? number : `${run.repository} ${number}`;
}

const day = (at: number) => `about ${dayMonth(at)}`;

/** What happens when `chosen` is deleted, a line each, for the person about to do it.
 *  The Runs that need an output follow the line `needed`. */
export function consequences(
  p: FileDeletionPreview,
  chosen: { logs: boolean; artifacts: boolean; outputs: boolean },
): { text: string; needed?: true }[] {
  const lines: { text: string; needed?: true }[] = [];
  if (!chosen.logs && !chosen.artifacts && !chosen.outputs) return lines;
  if (chosen.artifacts && !chosen.outputs) {
    lines.push({
      text: "A copy of each artifact stays in the stored output of its step. Select the stored outputs to delete that too.",
    });
  }
  if (chosen.outputs) {
    if (p.outputs_needed == null) {
      lines.push({
        text: "The server cannot tell now which runs need these outputs, and will refuse to delete them. Try again later.",
      });
    }
    const kept = [
      p.outputs_needed ? count(p.outputs_needed, "stored output") : "",
      p.uploaded_files_needed ? count(p.uploaded_files_needed, "uploaded file") : "",
    ].filter(Boolean);
    if (kept.length > 0) {
      const one = (p.outputs_needed ?? 0) + (p.uploaded_files_needed ?? 0) === 1;
      lines.push({
        text: `${listed(kept)} ${one ? "is" : "are"} kept until the runs that need ${one ? "it" : "them"} are old enough. Nobody can read ${one ? "it" : "them"} in this run.`,
        needed: true,
      });
    }
    if (p.outputs_from_others) {
      lines.push({
        text: "Files that an earlier run had already stored stay in that run, and can be read there.",
      });
    }
    if (p.caches > 0) {
      lines.push({ text: `${count(p.caches, "cache")} with files of this run will be forgotten. The next run starts without ${p.caches === 1 ? "it" : "them"}.` });
    }
  }
  lines.push({ text: blockedText(p, chosen.outputs) });
  if (chosen.outputs && p.secret_inputs > 0 && p.uploaded_files === 0) {
    lines.push({ text: "A step that needs a secret typed for this run can never be rerun after this. Start a new run instead." });
  }
  lines.push({ text: "The run, its results and its parameters stay. So do backups and old versions in the bucket." });
  return lines;
}

/** Whether, and until when, the Run cannot be rerun. */
export function blockedText(p: FileDeletionPreview, outputs: boolean): string {
  if (!outputs) return "This run cannot be rerun, retried or kept until they are deleted, most of the time within an hour.";
  if (p.uploaded_files > 0) {
    return `This run can never be rerun after this, because it was started with ${count(p.uploaded_files, "uploaded file")}. Start a new run instead.`;
  }
  if (p.outputs_finished_about == null) {
    return "This run cannot be rerun, retried or kept for as long as another run needs its outputs.";
  }
  const most = p.needed_by_more ? " at the latest, unless one of those runs is pinned" : "";
  return `This run cannot be rerun, retried or kept until ${day(p.outputs_finished_about)}${most}.`;
}

/** What is wrong with a reason, if anything. */
export function reasonProblem(reason: string): string | null {
  const n = [...reason.trim()].length;
  return n > MAX_REASON ? `${n} characters: the longest is ${MAX_REASON}` : null;
}
