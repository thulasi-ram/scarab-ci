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
  return `${person(d)} deleted these ${WORDS[kind]} on ${dayMonth(d.requested_at)}, before their retention ended.`;
}

function listed(words: string[]): string {
  return words.length < 2 ? words.join("") : `${words.slice(0, -1).join(", ")} and ${words[words.length - 1]}`;
}

/** The first line of a deletion: who deleted what, and when. */
export function deletionTitle(d: FileDeletion): string {
  const what = listed(d.kinds.map((k) => WORDS[k.kind as DeletedKind] ?? k.kind));
  return `${person(d)} deleted this run's ${what} on ${dayMonth(d.requested_at)}`;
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
    return { kind, state: "deleted", detail: k.objects > 0 ? size : "none were stored" };
  }
  if (k.kept > 0) {
    return { kind, state: `${k.kept} kept for now`, detail: "another run needs them" };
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

/** What stays, for the person who is about to delete the outputs; null when no other
 *  Run needs one. `unknown`: the server could not tell. */
export function keptText(p: FileDeletionPreview): string | null {
  const parts = [
    p.outputs_needed ? count(p.outputs_needed, "stored output") : "",
    p.uploaded_files_needed ? count(p.uploaded_files_needed, "uploaded file") : "",
  ].filter(Boolean);
  const n = (p.outputs_needed ?? 0) + (p.uploaded_files_needed ?? 0);
  if (n === 0) return null;
  return `${listed(parts)} ${n === 1 ? "is" : "are"} kept for now, because another run needs ${n === 1 ? "it" : "them"}. Nobody can read ${n === 1 ? "it" : "them"} here, and ${n === 1 ? "it is" : "they are"} deleted when that run no longer does.`;
}

/** Until when the Run cannot be rerun, when its outputs are to go. */
export function blockedText(p: FileDeletionPreview): string {
  const until = p.outputs_finished_about != null ? `until about ${dayMonth(p.outputs_finished_about)}` : "for as long as another run needs its outputs";
  const longer = p.outputs_finished_about != null && p.needed_by_more ? ", or longer" : "";
  return `This run cannot be rerun, retried or kept ${until}${longer}.`;
}

/** What is wrong with a reason, if anything. */
export function reasonProblem(reason: string): string | null {
  const n = [...reason.trim()].length;
  return n > MAX_REASON ? `${n} characters: the longest is ${MAX_REASON}` : null;
}
