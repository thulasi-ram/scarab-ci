// Cloud identities as the settings pages show them: which scopes a page
// lists, how a row reads, the settings a certificate plugin declares, and the
// checks the forms make before sending. The server checks everything again
// and its answer wins. Pure functions, so the no-DOM vitest tier covers them.
import type {
  CloudIdentity,
  CloudIdentityPlugin,
  CloudIdentityScope,
  LibraryInstallation,
  LibraryLimit,
} from "./api/client";
import { trustCovers, trustKey, trustMatchKey } from "./libraries";

export const CLOUD_IDENTITIES_DOCS = "https://thulasi-ram.github.io/scarab-ci/usage/cloud-identities/";

/** The name a Step asks for an identity by: the server's rule. */
const NAME_RULE = /^[a-z0-9][a-z0-9-]{0,62}$/;

/** Why `name` cannot be an identity's name, or `null`. Empty is not a
 *  problem to show: the Create button stays off until it is filled. */
export function nameError(name: string): string | null {
  if (name === "" || NAME_RULE.test(name)) return null;
  return "Lowercase letters, digits and dashes, starting with a letter or digit, at most 63 characters.";
}

/** Is `identity` one the Org page lists: at Org or Environment scope, or
 *  a Project's in an Environment the Project may no longer deploy into,
 *  which only an org admin changes. A repository's page lists all of its
 *  Project's. */
export const onOrgPage = (identity: CloudIdentity) => !identity.project || identity.project_eligible === false;

/** Why no Step gets `identity` now, or `null`: its Project may no longer
 *  deploy into its Environment. It is kept, and used again once the
 *  Project is eligible. */
export function notUsedReason(identity: CloudIdentity): string | null {
  if (identity.project_eligible !== false) return null;
  return `Not used: ${identity.project} may not deploy into ${identity.environment}, so no Step gets it. It is used again once ${identity.project} is eligible.`;
}

/** The Environment of an identity that names none: Runs in any Environment
 *  can use it, and so can those with none. */
export const ANY_ENVIRONMENT = "Any, or none";

/** The Environment as a row and the forms show it. */
export const identityEnvironment = (identity: Pick<CloudIdentity, "environment">) =>
  identity.environment ?? ANY_ENVIRONMENT;

/** `only acme/web` for a Project's identity, which no other Project can use;
 *  `null` for the Org's. A repository's own page need not say it. */
export const onlyProject = (identity: Pick<CloudIdentity, "org" | "project">): string | null =>
  identity.project ? `only ${identity.org}/${identity.project}` : null;

/** The Environment choice of a new identity: what the form can offer. */
export type EnvironmentChoice =
  /** The page's own Environment. */
  | { state: "fixed"; name: string }
  /** Only an org admin defines an identity in an Environment. */
  | { state: "org-admin" }
  | { state: "loading" }
  /** The read failed: nothing can be created until it answers, because an
   *  empty list would look like an org with no Environments. */
  | { state: "failed"; why: string; retrying: boolean; retry: () => void }
  | { state: "ready"; names: readonly string[] };

/** The Environment `choice` creates in, with `picked` from its list (`""` is
 *  any, or none); `null` while that is not known. */
export function chosenEnvironment(choice: EnvironmentChoice, picked: string): string | null {
  switch (choice.state) {
    case "fixed":
      return choice.name;
    case "org-admin":
      return "";
    case "ready":
      return picked;
    default:
      return null;
  }
}

/** Which Runs get an identity usable before approval, for its form: those of
 *  one repository, or of every one that may deploy into the Environment. */
export const beforeApprovalRuns = (org: string, project: string | null | undefined, environment: string): string =>
  project ? `Runs of ${org}/${project} in ${environment}` : `Runs of every repository in ${environment}`;

/** The checkbox "Usable before approval" of the form: the Environment it is
 *  about, whether it can be changed, and whether it is ticked, which is what
 *  the form sends. `null` with no Environment, where the API takes no mark.
 *  `identity` is the one an edit shows; a new one has the Environment chosen
 *  (`null`: not known yet) and the box as it was last `ticked`. */
export function beforeApprovalMark(
  identity: Pick<CloudIdentity, "environment" | "usable_before_approval"> | undefined,
  chosen: string | null,
  ticked: boolean,
): { environment: string; fixed: boolean; checked: boolean } | null {
  const environment = identity ? identity.environment : chosen;
  if (!environment) return null;
  return { environment, fixed: identity !== undefined, checked: identity ? identity.usable_before_approval : ticked };
}

/** Does the allowed ref `pattern` take every branch? The server's `*` matches
 *  any text, `/` included. */
function takesEveryBranch(pattern: string): boolean {
  const head = pattern.replace(/\*+$/, "");
  return head !== pattern && "refs/heads/".startsWith(head);
}

/** What to say of an identity usable before approval in an Environment that
 *  allows every branch, or whose allowed refs could not be read (`null`), else
 *  `null`. `layers` is each layer's allowed refs (the Environment's, then the
 *  repository's own): a Run's ref has to match each one that has any. */
export function everyBranchWarning(
  environment: string,
  layers: readonly (readonly string[])[] | null,
  editing: boolean,
): string | null {
  const anyone = "anyone who can push a branch can use this identity with nobody asked";
  if (layers === null) {
    return `Could not read the allowed refs of ${environment}. If it allows every branch, ${anyone}.`;
  }
  if (layers.some((refs) => refs.length > 0 && !refs.some(takesEveryBranch))) return null;
  const set = editing ? `To change that, limit the allowed refs of ${environment}.` : `Set the allowed refs of ${environment} first.`;
  return `${environment} allows every branch, so ${anyone}. ${set}`;
}

/** May a caller change or delete `identity`: one that names an Environment
 *  needs an org admin (`orgAdmin`), because an Environment+Project identity
 *  wins over the Environment's own in that Environment's Runs. A Project's
 *  own identity needs only the repository's admin, who can see this page. */
export const mayChange = (identity: Pick<CloudIdentity, "environment">, orgAdmin: boolean) =>
  orgAdmin || !identity.environment;

/** The scope a new identity is created at: the page's level, and the
 *  Environment picked (`""` for none). */
export function createScope(project: string | undefined, environment: string): CloudIdentityScope {
  return {
    ...(project !== undefined ? { project } : {}),
    ...(environment ? { environment } : {}),
  };
}

/** Rows in the order a page lists them: those of any Environment first, then
 *  each Environment by name, each by identity name, the Org's before a
 *  Project's. */
export function sortIdentities(list: readonly CloudIdentity[]): CloudIdentity[] {
  return [...list].sort(
    (a, b) =>
      (a.environment ?? "").localeCompare(b.environment ?? "") ||
      a.name.localeCompare(b.name) ||
      (a.project ?? "").localeCompare(b.project ?? ""),
  );
}

/** One library the form can limit an identity to. `limit` is `null` for one
 *  whose repository id no fetch recorded, which the server refuses. */
export type LimitChoice = { key: string; label: string; limit: LibraryLimit | null };

const limitChoice = (source: string, id: number | null | undefined, label: string): LimitChoice => ({
  key: `${trustMatchKey(source)}#${id ?? ""}`,
  label,
  limit: id == null ? null : { source: trustKey(source), repository_id: id },
});

/** The key [`limitChoices`] gives `limit`; `""` for none. */
export const limitKey = (limit: LibraryLimit | null | undefined) =>
  limit ? limitChoice(limit.source, limit.repository_id, "").key : "";

/** The libraries the form offers: each installed file once per repository,
 *  and the one the identity is limited to (`held`) when it is no longer
 *  installed or the list could not be read. */
export function limitChoices(
  installed: readonly Pick<LibraryInstallation, "name" | "source" | "repository_id">[],
  held: LibraryLimit | null | undefined,
): LimitChoice[] {
  const out: LimitChoice[] = [];
  const add = (c: LimitChoice) => {
    if (!out.some((o) => o.key === c.key)) out.push(c);
  };
  for (const l of installed) {
    const file = trustKey(l.source);
    add(limitChoice(l.source, l.repository_id, l.repository_id == null ? `${file} · no repository id, see the library's page` : file));
  }
  if (held && !installed.some((l) => trustCovers(held, l))) {
    add(limitChoice(held.source, held.repository_id, `${held.source} · not installed from this repository`));
  }
  return out;
}

/** One setting a certificate plugin declares. */
export type SettingRule = CloudIdentityPlugin["settings"][number];

/** The plugins the form offers: those that can serve now, those that will
 *  once an org admin binds their exchange connection (a plugin just
 *  installed is set up in either order), and the one the identity names
 *  (`current`) whatever its state, so an edit shows it. */
export function pickablePlugins(installs: readonly CloudIdentityPlugin[], current: string): CloudIdentityPlugin[] {
  return installs.filter(
    (p) =>
      p.state === "serving" ||
      p.state === "connection_not_passthrough" ||
      p.state === "connection_host_changed" ||
      p.name === current,
  );
}

/** The server's words as a sentence. */
const sentence = (words: string) => `${words.charAt(0).toUpperCase()}${words.slice(1)}.`;

/** The plugin picked, once its settings are known: the form may send them
 *  only then, so an edit never sends empty settings by accident. Not known
 *  while the plugins load or failed to (`installs` undefined), with none
 *  picked, for a plugin the org no longer has, or for one the server cannot
 *  read (`why` says so). A plugin
 *  that cannot serve now is known, with a `warning`: the server takes an
 *  identity that names it. */
export function pickedPlugin(
  installs: readonly CloudIdentityPlugin[] | undefined,
  name: string,
): { known: true; plugin: CloudIdentityPlugin; warning: string | null } | { known: false; why: string | null } {
  if (installs === undefined || name === "") return { known: false, why: null };
  const plugin = installs.find((p) => p.name === name);
  if (!plugin) {
    return {
      known: false,
      why: `Plugin ${name} is not installed in the org, or was not approved to provide step credentials, so its settings are unknown. Pick another plugin.`,
    };
  }
  if (plugin.reason && plugin.settings.length === 0) {
    return { known: false, why: `${sentence(plugin.reason)} Its settings are unknown here.` };
  }
  const warning = plugin.reason
    ? `${sentence(plugin.reason)} Steps get no credential from it.`
    : plugin.state === "killed"
      ? `Plugin ${name} is killed: Steps get no credential from it until an org admin enables it.`
      : plugin.state === "held"
        ? `The plugin runtime holds plugin ${name}: Steps get no credential from it until it runs again.`
        : plugin.state === "connection_not_passthrough"
          ? `Plugin ${name}'s exchange connection is not bound as passthrough: Steps get no credential from it until an org admin binds it on the plugin's page.`
          : plugin.state === "connection_host_changed"
            ? `The host plugin ${name} declares changed since its exchange connection was bound: Steps get no credential from it until an org admin binds it again on the plugin's page.`
            : null;
  return { known: true, plugin, warning };
}

/** What the plugin list shows beside a plugin that cannot serve now;
 *  empty for one that serves. */
export function pluginStateLabel(state: CloudIdentityPlugin["state"]): string {
  switch (state) {
    case "serving":
      return "";
    case "killed":
      return "killed";
    case "held":
      return "held";
    case "connection_not_passthrough":
      return "connection not bound as passthrough";
    case "connection_host_changed":
      return "connection must be bound again";
    case "unreadable":
      return "cannot be read";
  }
}

/** Why `value` breaks `rule`, or `null`. The pattern is matched whole, as
 *  the server anchors it; a pattern JavaScript cannot compile is left to the
 *  server. */
export function settingError(rule: SettingRule, value: string): string | null {
  if (value === "") return rule.optional ? null : "Required.";
  let re: RegExp;
  try {
    re = new RegExp(`^(?:${rule.pattern})$`);
  } catch {
    return null;
  }
  return re.test(value) ? null : `Does not match the plugin's pattern ${rule.pattern}`;
}

/** The settings to send: every filled value, an empty optional one left out. */
export function filledSettings(rules: readonly SettingRule[], values: Record<string, string>): Record<string, string> {
  const out: Record<string, string> = {};
  for (const r of rules) {
    const v = (values[r.name] ?? "").trim();
    if (v !== "") out[r.name] = v;
  }
  return out;
}

const strings = (values: unknown): Record<string, string> => {
  const out: Record<string, string> = {};
  for (const [k, v] of Object.entries((values ?? {}) as Record<string, unknown>)) {
    if (typeof v === "string") out[k] = v;
  }
  return out;
};

/** The settings an identity holds, as strings, for an edit form. */
export const heldSettings = (identity: Pick<CloudIdentity, "settings">): Record<string, string> =>
  strings(identity.settings);

/** The names of an identity's targets, sorted; empty for one with none. */
export const targetNames = (identity: Pick<CloudIdentity, "targets">): string[] =>
  Object.keys(identity.targets ?? {}).sort();

/** The most targets one identity takes: the server's rule. */
export const MAX_TARGETS = 32;

/** One target as the form holds it: a token identity's audience, or a
 *  certificate one's settings. */
export type TargetDraft = { name: string; audience: string; settings: Record<string, string> };

/** The targets an identity holds, for an edit form. */
export function heldTargets(identity: Pick<CloudIdentity, "form" | "targets">): TargetDraft[] {
  const held = (identity.targets ?? {}) as Record<string, unknown>;
  return targetNames(identity).map((name) => {
    const values = strings(held[name]);
    return identity.form === "token"
      ? { name, audience: values.audience ?? "", settings: {} }
      : { name, audience: "", settings: values };
  });
}

/** Why the target at `index` cannot have its name, or `null`. As for an
 *  identity's name, empty is not a problem to show. */
export function targetNameError(drafts: readonly TargetDraft[], index: number): string | null {
  const name = drafts[index]?.name.trim() ?? "";
  if (name === "") return null;
  if (drafts.some((d, i) => i < index && d.name.trim() === name)) return `Another target is named ${name}.`;
  return nameError(name);
}

/** Whether the targets can be sent: at least one, each with a name of its own
 *  and an audience, or settings its plugin's `rules` take (`null` for a token
 *  identity, which has none). */
export function targetsReady(drafts: readonly TargetDraft[], rules: readonly SettingRule[] | null): boolean {
  return (
    drafts.length > 0 &&
    drafts.length <= MAX_TARGETS &&
    drafts.every(
      (d, i) =>
        d.name.trim() !== "" &&
        targetNameError(drafts, i) === null &&
        (rules === null
          ? d.audience.trim() !== ""
          : rules.every((r) => settingError(r, (d.settings[r.name] ?? "").trim()) === null)),
    )
  );
}

/** What a save does to Steps that use an identity as it is now, one line
 *  each. `was` is the names it has, empty with `had` set for an identity that
 *  exists with none; a new identity has no Steps yet. */
export function targetChangeNotes(
  had: boolean,
  was: readonly string[],
  now: readonly string[],
): string[] {
  if (!had) return [];
  const underWay = (which: string) =>
    `In Runs under way, a step that names ${which} gets no credential if it has not started, and a running one's is not renewed.`;
  if (was.length === 0) {
    return now.length === 0
      ? []
      : [
          "A Pipeline that uses this identity is refused until it names a target: `target` on the step, or `targets` where it invokes a library.",
          underWay("no target"),
        ];
  }
  if (now.length === 0) {
    return ["A Pipeline that names a target of this identity is refused until it names none.", underWay("a target")];
  }
  const notes: string[] = [];
  const removed = was.filter((t) => !now.includes(t));
  if (removed.length > 0) {
    const names = removed.join(" or ");
    notes.push(`A Pipeline that names ${names} is refused.`, underWay(names));
  }
  if (now.some((t) => !was.includes(t))) {
    notes.push("Every step and library that may have this identity can use a target you add.");
  }
  return notes;
}

/** The JWKS as text to paste into a cloud. */
export const jwksText = (jwks: unknown) => JSON.stringify(jwks, null, 2);
