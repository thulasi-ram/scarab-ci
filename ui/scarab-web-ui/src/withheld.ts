// What a Run's Steps were given less of than the Pipeline declares, as the
// Run page shows it: a line per item on the Step's pane, and on the Run a
// notice for what fork code is withheld (with what to do about it), one for
// the ServiceAccount a Step with cloud identities runs without, and one for
// the rest. The server sends each Step's `withheld` list and the Run's
// roll-up; `kind` and `cause` are open sets, so a value this UI does not know
// is shown as it is.
import type { RunStatus, StepStatus } from "./api/runs";
import { stepDisplayName } from "./run-page";

/** One thing a Step was given less of, with the sentence that says why. */
export type WithheldItem = { kind: string; cause: string; reason: string };
/** One kind of thing withheld from Steps of a Run, for one cause. */
export type RunWithheldItem = { kind: string; cause: string; steps: string[] };

/** The cause the fork-code notice covers. */
export const FORK_CODE = "fork_code";
/** The kind the ServiceAccount notice covers. */
export const SERVICE_ACCOUNT = "service_account";

/** What a Step was given less of, as a noun phrase for a list. */
const KIND_NOUN: Record<string, string> = {
  secrets: "secrets",
  // The per-step OIDC token servers up to 0.17 minted: older Runs record it.
  oidc_token: "the OIDC token",
  cloud_identity: "a cloud identity",
  forge_token: "the forge token",
  registry_credential: "the registry credential",
  results: "results",
  artifacts: "artifacts",
  resources: "resources",
  concurrency: "cancel-in-progress",
  replace_waiting: "replace-waiting",
  process_sandbox: "BuildKit's process sandbox",
  service_account: "the operator's ServiceAccount",
};

/** What a Step was given less of, as the label before its reason. */
const KIND_LABEL: Record<string, string> = {
  secrets: "Secrets withheld",
  oidc_token: "OIDC token",
  cloud_identity: "Cloud identity",
  forge_token: "Forge token",
  registry_credential: "Registry credential",
  results: "Results",
  artifacts: "Artifacts",
  resources: "Resources",
  process_sandbox: "Process sandbox",
  service_account: "ServiceAccount",
};

/** Why, in a few words, for the run-level list. */
const CAUSE_WORDS: Record<string, string> = {
  no_environment: "the run names no Environment",
  before_approval: "no approval admits the step yet",
  not_set: "not set",
  capped: "lifetime capped",
  unavailable: "the forge gave none",
  // A repository's own Step has no library, so the words name none.
  not_trusted: "not from a library the org trusts with it",
  no_ref: "the run names no branch or tag",
  skipped: "files not read",
  no_match: "a glob matched nothing",
  unreadable: "a file could not be read",
  not_collected: "this server collects none",
  overridden: "replaced by the operator's placement config",
  too_large: "too large",
  not_confirmed: "the build library did not confirm it",
  not_set_up: "this server is not set up to give it",
  not_repository_code: "the run may not build the repository's own code",
  form_not_served:
    "its plugin cannot serve it now: the plugin is killed, held by the plugin runtime or not installed, its exchange connection is not bound as passthrough or must be bound again, or the identity's settings no longer match what it accepts",
  no_longer_admitted: "the step's launch checks no longer admit it, so it is not renewed",
  changed: "its name now names another identity than the step launched with, so it is not renewed",
  not_chosen: "the org chose none for the step's library",
  other_library: "it is limited to a library, and this step is not known to be from it",
  permission_removed: "the org took back or changed its choice for the step's library since the run was created",
  environment_replaced: "the run's Environment was deleted and created again since the run was created",
  queued: "a deploy run, or one an Environment governs, waits its turn instead (replace-waiting replaces only runs that have not started deploying)",
};

/** Why, for a cause whose words depend on what was withheld: results that
 *  were not delivered are not the forge's doing. */
const KIND_CAUSE_WORDS: Record<string, Record<string, string>> = {
  results: { unavailable: "not delivered to the server" },
  process_sandbox: { not_collected: "this server collects no results, so the confirmation is not read" },
  cloud_identity: { not_set: "no identity of that name is defined at a scope the step reads, or its targets do not match what the step names" },
  concurrency: { not_repository_code: "a run of fork code, or one a comment started, waits its turn and never cancels another" },
  replace_waiting: {
    not_repository_code: "a run of fork code, or one a comment started, waits its turn and never replaces another",
    environment_refuses: "the run's Environment does not let a newer run replace its runs, so this run waits its turn",
  },
};

export function withheldNoun(kind: string, cause?: string): string {
  // Fork code keeps a read token: what it loses is the write access asked for.
  if (kind === "forge_token" && cause === FORK_CODE) return "forge write access";
  return KIND_NOUN[kind] ?? kind;
}

export function withheldLabel(kind: string): string {
  return KIND_LABEL[kind] ?? kind;
}

/** What the run-level list says for one entry outside the fork notice:
 *  "secrets: the run names no Environment". */
export function withheldEntryText(item: { kind: string; cause: string }): string {
  const words = KIND_CAUSE_WORDS[item.kind]?.[item.cause] ?? CAUSE_WORDS[item.cause] ?? item.cause;
  return `${withheldNoun(item.kind, item.cause)}: ${words}`;
}

/** The Steps an entry names, by display name, at most `max` of them:
 *  "build, ship and 4 more". Empty for an entry about the Run as a whole. */
export function stepsText(steps: readonly string[], max = 3): string {
  const names = steps.map(stepDisplayName);
  if (names.length <= max) {
    return names.length <= 1 ? (names[0] ?? "") : `${names.slice(0, -1).join(", ")} and ${names[names.length - 1]}`;
  }
  return `${names.slice(0, max).join(", ")} and ${names.length - max} more`;
}

/** One entry of the run-level list outside the fork notice, with the Steps
 *  it names: "results: files not read (build)". An entry about the Run as a
 *  whole names no Steps: "cancel-in-progress: a deploy run, … instead". */
export function withheldEntryLine(item: RunWithheldItem): string {
  const text = withheldEntryText(item);
  return item.steps.length > 0 ? `${text} (${stepsText(item.steps)})` : text;
}

/** Whether a list of run-level entries names any Step, so the notice can
 *  point at the Step for the reason. */
export function namesSteps(items: readonly RunWithheldItem[]): boolean {
  return items.some((w) => w.steps.length > 0);
}

/** A Step's items. A Step from a server that sends only `secrets_withheld`
 *  gets that one, worded as the server would. */
export function stepWithheld(step: Pick<StepStatus, "secrets_withheld" | "withheld">): WithheldItem[] {
  const items: WithheldItem[] = [...(step.withheld ?? [])];
  if (step.secrets_withheld && !items.some((w) => w.kind === "secrets" && w.cause === FORK_CODE)) {
    items.unshift({
      kind: "secrets",
      cause: FORK_CODE,
      reason: "the run is treated as code from a fork, so this step gets none of the secrets it declares",
    });
  }
  return items;
}

/** The Run's roll-up split for its notices: what fork code is withheld, the
 *  Steps with cloud identities that run without the operator's
 *  ServiceAccount (the Pipeline never declared it), and the rest. A Run from a server that sends only `secrets_withheld` gets
 *  the secrets entry, naming the Steps that say so. */
export function runWithheld(run: Pick<RunStatus, "secrets_withheld" | "withheld" | "steps">): {
  fork: RunWithheldItem[];
  serviceAccountSteps: string[];
  other: RunWithheldItem[];
} {
  const all: RunWithheldItem[] = [...(run.withheld ?? [])];
  if (run.secrets_withheld && !all.some((w) => w.kind === "secrets" && w.cause === FORK_CODE)) {
    all.unshift({
      kind: "secrets",
      cause: FORK_CODE,
      steps: run.steps.filter((s) => s.secrets_withheld).map((s) => s.id),
    });
  }
  return {
    fork: all.filter((w) => w.cause === FORK_CODE),
    serviceAccountSteps: all.filter((w) => w.kind === SERVICE_ACCOUNT).flatMap((w) => w.steps),
    other: all.filter((w) => w.cause !== FORK_CODE && w.kind !== SERVICE_ACCOUNT),
  };
}

/** A reason split into text and the names it quotes in backticks, which the
 *  page sets as code. */
export function reasonParts(reason: string): { text: string; code: boolean }[] {
  return reason
    .split(/(`[^`]*`)/)
    .filter((p) => p !== "")
    .map((p) => (p.length > 1 && p.startsWith("`") && p.endsWith("`") ? { text: p.slice(1, -1), code: true } : { text: p, code: false }));
}
