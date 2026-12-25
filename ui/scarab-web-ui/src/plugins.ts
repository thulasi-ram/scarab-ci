// Plugin installations, as the UI has to reason about them. Pure — no DOM,
// no fetch — so the Settings › Plugins panel and its tests agree on what a
// form sends and what a badge says.
//
// A PluginInstallation is an org's approval of exactly (image digest,
// manifest). Every plugin installs the same way: the admin names the
// manifest's git source, reads what it asks for, and installs an image pinned
// by digest. Who publishes it changes nothing. The server may still refuse an
// install (a 403 or 409), and its text is shown verbatim. These helpers only
// let the form say what is wrong before the round trip — where the two could
// disagree the server wins.
import { pinnedSourceError } from "./libraries";
import { orgHref } from "./settings-nav";
import { uiContributionLine } from "./plugin-frame";
import { parseJournalConnectionKey } from "./plugin-connections";

/** A PluginInstallation name: a DNS-1123 label, as the server checks it. */
const DNS1123_LABEL = /^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$/;
const SHA256_HEX = /^[0-9a-f]{64}$/;

/** Why `source` is not a plugin manifest source
 *  (`<host>/<owner>/<repo>//<path>@<commit>`, the path `.json`, `.yaml` or
 *  `.yml`), or `null`. An empty field is not an error yet. */
export function manifestSourceError(source: string): string | null {
  return pinnedSourceError(source, {
    ext: /\.(json|ya?ml)$/,
    example: "scarab-plugin//manifest.json",
    hint: "The manifest is a repo-relative .json, .yaml or .yml path.",
  });
}

/** The manifest fetch form as the dialog holds it. */
export type ManifestFetchForm = {
  source: string;
  /** A ForgeConnection id; empty = read anonymously. */
  connection: string;
};

/** What `POST …/plugin-fetch` carries — structurally the generated
 *  `FetchPluginManifestRequest`. */
export type ManifestFetchBody = { source: string; connection?: string };

/** The body for `form`, or the first reason it cannot be sent. */
export function toManifestFetchBody(
  form: ManifestFetchForm,
): { body: ManifestFetchBody; error?: undefined } | { body?: undefined; error: string } {
  const source = form.source.trim().replace(/^https:\/\//, "");
  if (!source) return { error: "A source is required." };
  const problem = manifestSourceError(source);
  if (problem) return { error: problem };
  const connection = form.connection.trim();
  return { body: connection ? { source, connection } : { source } };
}

/** Why `name` cannot name a new installation, or `null` if it can. `taken`
 *  is the org's current installations; a RETIRED name (uninstalled once) is
 *  invisible here, so the server's 409 is the only answer to that one. */
export function installNameError(name: string, taken: readonly string[] = []): string | null {
  if (name.length === 0) return "A name is required.";
  if (!DNS1123_LABEL.test(name)) {
    return `"${name}" is not a valid name: lowercase letters, digits and "-", at most 63, starting and ending with a letter or digit.`;
  }
  if (taken.includes(name)) return `${name} is already installed — names are never reused.`;
  return null;
}

/**
 * Why `image` cannot be installed, or `null` if it can (or is still empty —
 * the form stays unsubmittable then, without shouting at a blank field).
 *
 * A plugin installs only by digest: `<repository>@sha256:<64 lowercase hex>`,
 * from any repository. A tag can change under the same name, and what an
 * admin approves is the digest.
 */
export function imageError(image: string): string | null {
  if (image.length === 0) return null;
  const at = image.indexOf("@sha256:");
  if (at < 0) return "Pin the image by digest: append @sha256:<digest> — a tag can change under you.";
  const repo = image.slice(0, at);
  const digest = image.slice(at + "@sha256:".length);
  if (repo === "" || /\s/.test(repo)) return "Name the image repository before @sha256:.";
  if (!SHA256_HEX.test(digest)) return "The digest must be 64 lowercase hex characters.";
  return null;
}

/** The install form as the dialog holds it. */
export type InstallForm = {
  name: string;
  image: string;
  /** Values for the manifest's `config_keys`; blank ones are not sent. */
  config: Record<string, string>;
  /** Blank claim = no storage. */
  storage: StorageForm;
};

/** The reviewed manifest an install names: what `POST …/plugin-fetch`
 *  returned, and the connection it was read through. */
export type ReviewedManifest = {
  source: string;
  manifest_sha256: string;
  connection?: string;
};

/** What `POST /v1/orgs/{org}/plugins` carries — structurally the generated
 *  `InstallPluginRequest`. */
export type InstallBody = {
  name: string;
  image: string;
  source: string;
  manifest_sha256: string;
  connection?: string;
  config?: Record<string, string>;
  storage?: StorageBody;
};

/** The body for `form` against the manifest just reviewed, or the first
 *  reason it cannot be sent. */
export function toInstallBody(
  form: InstallForm,
  reviewed: ReviewedManifest | null,
  opts: { taken?: readonly string[] } = {},
): { body: InstallBody; error?: undefined } | { body?: undefined; error: string } {
  if (!reviewed) return { error: "Read the manifest and review it first." };
  const nameProblem = installNameError(form.name, opts.taken);
  if (nameProblem) return { error: nameProblem };
  const image = form.image.trim();
  if (!image) return { error: "An image is required." };
  const imageProblem = imageError(image);
  if (imageProblem) return { error: imageProblem };
  let storage: StorageBody | undefined;
  if (form.storage.claim.trim() !== "" || form.storage.mount_path.trim() !== "") {
    const built = toStorageBody(form.storage);
    if (!built.body) return { error: built.error };
    storage = built.body;
  }
  const config = Object.fromEntries(
    Object.entries(form.config)
      .map(([k, v]) => [k, v.trim()] as const)
      .filter(([, v]) => v !== ""),
  );
  return {
    body: {
      name: form.name,
      image,
      source: reviewed.source,
      manifest_sha256: reviewed.manifest_sha256,
      ...(reviewed.connection ? { connection: reviewed.connection } : {}),
      ...(Object.keys(config).length > 0 ? { config } : {}),
      ...(storage ? { storage } : {}),
    },
  };
}

// ── Manifest review ──────────────────────────────────────────────────────
// What the install dialog shows of a fetched manifest before an admin
// approves it: every capability, connection slot, config key and gate, and
// the org's installations of the same plugin.

/** What a capability lets the plugin do, as the review shows it. */
const CAPABILITY: Record<string, string> = {
  use_connection: "send reads through the broker on its connections",
  resolve_gates: "pass or fail the gates it defines",
  approve_gates: "approve gates",
  report_deployments: "report deployments",
  subscribe_events: "subscribe to events",
  offer_actions: "offer actions",
  contribute_ui: "show its own pages on the Run page, sandboxed",
  provide_step_credentials: "make the cloud credentials of the certificate identities that name it",
};

/** A gate input or output: `name: type`, `?` when a Pipeline may omit it. */
export function gateFieldLabel(f: { name: string; type: string; required: boolean }): string {
  return `${f.name}: ${f.type}${f.required ? "" : "?"}`;
}

/** An installation of the same plugin, and whether it approved this exact
 *  manifest. */
export type InstalledView = { name: string; image: string; sameManifest: boolean };

/** A fetched manifest as the review lists it. */
export type ManifestReview = {
  plugin: string;
  capabilities: { key: string; label: string }[];
  connections: { name: string; auth: string; rules: string[] }[];
  configKeys: string[];
  gates: { name: string; description: string; inputs: string[]; outputs: string[] }[];
  /** Each request the plugin's endpoints take, one line each. */
  endpointOperations: string[];
  /** Its step credential registration, one line per setting, request to
   *  the cloud and Step variable. */
  stepCredential: string[];
  /** The values in those requests the plugin chooses (headers bound to a
   *  pattern), one line each. */
  stepCredentialPluginChosen: string[];
  /** `trusted_service` when it registers an endpoint, else `null`. */
  trustTier: string | null;
  /** The oldest Scarab the manifest names; `null` when it names none. */
  minimumScarabVersion: string | null;
  /** Each page it shows on the Run page: where, which file, how tall at
   *  first, and what that lets it do. */
  ui: { point: string; entry: string; height: number; line: string }[];
  /** Each link slot its pages may name: an org admin binds it to a base
   *  URL after the install, and the page shows no link there until then. */
  links: { name: string; description: string; prefill: string | null }[];
  installed: InstalledView[];
};

/** The review of `fetched`: everything its manifest asks for, in the
 *  manifest's order, and the org's installations of the same plugin. */
export function manifestReview(fetched: {
  manifest: {
    plugin: string;
    capabilities: readonly string[];
    connections: readonly {
      name: string;
      auth_schemes: readonly string[];
      read_rules: readonly { method: string; path: string; query: readonly string[] }[];
    }[];
    config_keys: readonly string[];
    gates: readonly {
      name: string;
      description: string;
      inputs: readonly { name: string; type: string; required: boolean }[];
      outputs: readonly { name: string; type: string; required: boolean }[];
    }[];
    endpoint_operations?: readonly string[];
    step_credential?: readonly string[];
    step_credential_plugin_chosen?: readonly string[];
    trust_tier?: string | null;
    ui?: readonly { point: string; entry: string; height: number }[] | null;
    links?: readonly { name: string; description: string; prefill_from_connection?: string | null }[] | null;
    minimum_scarab_version?: string | null;
  };
  manifest_sha256: string;
  installed: readonly { name: string; image: string; manifest_sha256: string }[];
}): ManifestReview {
  const m = fetched.manifest;
  return {
    plugin: m.plugin,
    capabilities: m.capabilities.map((key) => ({ key, label: CAPABILITY[key] ?? key.replace(/_/g, " ") })),
    connections: m.connections.map((c) => ({
      name: c.name,
      auth: c.auth_schemes.join(", "),
      rules: c.read_rules.map(ruleLabel),
    })),
    configKeys: [...m.config_keys],
    gates: m.gates.map((g) => ({
      name: g.name,
      description: g.description,
      inputs: g.inputs.map(gateFieldLabel),
      outputs: g.outputs.map(gateFieldLabel),
    })),
    endpointOperations: [...(m.endpoint_operations ?? [])],
    stepCredential: [...(m.step_credential ?? [])],
    stepCredentialPluginChosen: [...(m.step_credential_plugin_chosen ?? [])],
    trustTier: m.trust_tier ?? null,
    minimumScarabVersion: m.minimum_scarab_version ?? null,
    ui: (m.ui ?? []).map((u) => ({ point: u.point, entry: u.entry, height: u.height, line: uiContributionLine(u.point) })),
    links: (m.links ?? []).map((l) => ({
      name: l.name,
      description: l.description,
      prefill: l.prefill_from_connection ?? null,
    })),
    installed: fetched.installed.map((i) => ({
      name: i.name,
      image: i.image,
      sameManifest: i.manifest_sha256 === fetched.manifest_sha256,
    })),
  };
}

/** What the review says about the image a manifest names. A manifest that
 *  names its repository runs only an image of it; one that names none runs
 *  any image an admin pairs it with, which the review flags. */
export function manifestImageFact(manifest: { image?: string | null }): {
  text: string;
  warn: boolean;
} {
  return manifest.image
    ? { text: `runs only an image of ${manifest.image}`, warn: false }
    : {
        text: "The manifest does not name its image: any repository can be paired with it. Check the image below is the publisher's.",
        warn: true,
      };
}

/** Why `image` cannot run with a manifest that names `named`, or `null`.
 *  The server checks this too; the form says it before the round trip. */
export function imageRepositoryError(image: string, named: string | null | undefined): string | null {
  const i = image.trim();
  if (!named || i === "" || imageError(i)) return null;
  const repo = imageRepository(i);
  return repo === named ? null : `The manifest runs only images of ${named}, not ${repo}.`;
}

/** The manage page's line for where the manifest was read. */
export function sourceLabel(p: { source?: string | null }): string {
  return p.source ?? "source not recorded";
}

// ── Upgrade ──────────────────────────────────────────────────────────────
// An upgrade reads a new manifest (by default the recorded source's file at
// a new commit), shows what it adds, removes and keeps against the installed
// one, and applies it with an image. The server decides whether it needs a
// passkey: a new image digest is new code and always does, and so does a
// manifest that asks for more. Only a narrower manifest on the installed
// image needs none.

const FULL_COMMIT = /^([0-9a-f]{40}|[0-9a-f]{64})$/;

/** The upgrade form as the dialog holds it. */
export type UpgradeFetchForm = {
  /** A full commit id (the recorded source at it) or a whole source. */
  ref: string;
  /** A ForgeConnection id; empty = the recorded one with a commit, or
   *  anonymous with a source. */
  connection: string;
  image: string;
};

/** What `POST …/plugins/{name}/upgrade-fetch` carries — structurally the
 *  generated `FetchPluginUpgradeRequest`. */
export type UpgradeFetchBody = {
  source?: string;
  commit?: string;
  connection?: string;
  image?: string;
};

/** The body for `form`, or the first reason it cannot be sent. A bare
 *  commit needs a recorded source to read it in. */
export function toUpgradeFetchBody(
  form: UpgradeFetchForm,
  recordedSource: string | null | undefined,
): { body: UpgradeFetchBody; error?: undefined } | { body?: undefined; error: string } {
  const ref = form.ref.trim().replace(/^https:\/\//, "");
  if (!ref) return { error: recordedSource ? "Enter the new commit or a source." : "Enter the new manifest's source." };
  const image = form.image.trim();
  if (image) {
    const problem = imageError(image);
    if (problem) return { error: problem };
  }
  const connection = form.connection.trim();
  const rest = { ...(connection ? { connection } : {}), ...(image ? { image } : {}) };
  if (FULL_COMMIT.test(ref)) {
    if (!recordedSource) {
      return { error: "This installation's source was not recorded: enter the whole source, not only a commit." };
    }
    return { body: { commit: ref, ...rest } };
  }
  const problem = manifestSourceError(ref);
  if (problem) return { error: problem };
  return { body: { source: ref, ...rest } };
}

/** The reviewed upgrade an apply names: what `…/upgrade-fetch` returned. */
export type ReviewedUpgrade = {
  source: string;
  connection?: string | null;
  manifest_sha256: string;
  current_manifest_sha256: string;
  manifest: { image?: string | null };
};

/** What `POST …/plugins/{name}/upgrade` carries — structurally the
 *  generated `UpgradePluginRequest`. */
export type UpgradeBody = {
  image: string;
  source: string;
  connection?: string;
  manifest_sha256: string;
  expected_current_sha256: string;
};

/** The body for upgrading to `reviewed` with `image`, or the first reason it
 *  cannot be sent. */
export function toUpgradeBody(
  image: string,
  reviewed: ReviewedUpgrade | null,
): { body: UpgradeBody; error?: undefined } | { body?: undefined; error: string } {
  if (!reviewed) return { error: "Read the new manifest and review it first." };
  const i = image.trim();
  if (!i) return { error: "An image is required." };
  const problem = imageError(i) ?? imageRepositoryError(i, reviewed.manifest.image);
  if (problem) return { error: problem };
  return {
    body: {
      image: i,
      source: reviewed.source,
      ...(reviewed.connection ? { connection: reviewed.connection } : {}),
      manifest_sha256: reviewed.manifest_sha256,
      expected_current_sha256: reviewed.current_manifest_sha256,
    },
  };
}

/** One group of a manifest diff, as the server sends it. */
export type DiffGroup = { added: readonly string[]; removed: readonly string[]; unchanged: readonly string[] };

/** An item both manifests name whose definition changed, as the server
 *  sends it: its approval line before and after, and what changed. */
export type ItemChange = { name: string; old: string; new: string; what: string };

/** An item only the new manifest has, with its approval line. */
export type ItemAdded = { name: string; line: string };

/** A changed item as the upgrade dialog shows it: one line saying what
 *  changed, then the line before and after. */
export type ChangedItemView = { line: string; was: string; now: string };

/** A group as the upgrade dialog shows it. An item whose definition changed
 *  is in `changed`, not in `added` and `removed`. */
export type DiffGroupView = {
  key: string;
  title: string;
  added: string[];
  removed: string[];
  changed: ChangedItemView[];
  unchanged: string[];
};

const DIFF_GROUPS: [string, string][] = [
  ["capabilities", "Capabilities"],
  ["connections", "Connections"],
  ["auth_schemes", "Auth schemes (a binding whose scheme is removed is dropped, with its credential)"],
  ["read_rules", "Read rules"],
  ["gates", "Gates"],
  ["endpoint_operations", "Endpoint operations"],
  ["step_credential", "Step credentials"],
  ["ui", "UI"],
  ["links", "Links"],
  ["config_keys", "Config keys"],
  ["image", "Named image"],
  ["minimum_scarab_version", "Minimum Scarab version"],
];

/** How long a Run page already open may show a link slot's old base URL:
 *  its frame session's 10 idle minutes, after which it mints again and gets
 *  the slot's current one. */
const OPEN_PAGES_CATCH_UP = "Run pages already open pick up the change within about 10 minutes.";

/** The notice after an org admin set link slot `slot` to `baseUrl`. */
export function linkSavedNotice(slot: string, baseUrl: string): string {
  return `${slot} now opens under ${baseUrl}. ${OPEN_PAGES_CATCH_UP}`;
}

/** The notice after a clear of link slot `slot`: `removed` is false when
 *  it had no base URL to clear (someone cleared it first), which counts as
 *  cleared too. */
export function linkClearedNotice(slot: string, removed: boolean): string {
  return removed
    ? `${slot} is cleared: the plugin's page shows no link there. ${OPEN_PAGES_CATCH_UP}`
    : `${slot} was already cleared: the plugin's page shows no link there.`;
}

/** What a link slot's base-URL field becomes when the connection its form
 *  starts from is read (or read again): that connection's base URL, while
 *  the slot has no base URL and had none (`bound` is false: never set) and
 *  the admin has not typed in the field; `null` (keep what it holds)
 *  otherwise. */
export function linkFieldRefill(s: { bound: boolean; touched: boolean; prefill: string | null }): string | null {
  return !s.bound && !s.touched && s.prefill ? s.prefill : null;
}

/** A link slot both manifests declare whose description or prefill
 *  connection changed, as the server sends it. */
export type LinkSlotChange = {
  name: string;
  old_description: string;
  new_description: string;
  old_prefill_from_connection?: string | null;
  new_prefill_from_connection?: string | null;
};

/** What the upgrade dialog says about a kept link slot that changed: its
 *  old and new description, and the connection its form starts from before
 *  and after. Its base URL is kept. */
export function linkSlotChangeLine(c: LinkSlotChange): string {
  const parts: string[] = [];
  if (c.old_description !== c.new_description) {
    parts.push(`its description was "${c.old_description}", now "${c.new_description}"`);
  }
  const was = c.old_prefill_from_connection ?? null;
  const now = c.new_prefill_from_connection ?? null;
  if (was !== now) {
    parts.push(`the connection its form starts from was ${was ?? "none"}, now ${now ?? "none"}`);
  }
  return `${c.name}: ${parts.length ? `${parts.join("; ")}. ` : ""}Its base URL is kept.`;
}

/** The upgrade's diff as the dialog lists it: every group that has
 *  anything, in a fixed order. A UI contribution, which the server names by
 *  its point, also says what it lets the plugin do. A removed link slot
 *  says that its base URL is cleared; a kept one that changed
 *  (`links_changed`) gives its old and new description. */
export function upgradeDiffView(diff: {
  [key: string]: DiffGroup | readonly LinkSlotChange[] | readonly ItemChange[] | readonly ItemAdded[] | undefined;
  links_changed?: readonly LinkSlotChange[];
  endpoint_operations_changed?: readonly ItemChange[];
  new_endpoint_operations?: readonly ItemAdded[];
  gates_changed?: readonly ItemChange[];
  ui_changed?: readonly ItemChange[];
}): DiffGroupView[] {
  const changedLinks = diff.links_changed ?? [];
  // What each changed endpoint operation, gate and UI entry now does, and
  // what each new endpoint operation may use: a name alone does not say.
  const changes: Record<string, readonly ItemChange[]> = {
    endpoint_operations: diff.endpoint_operations_changed ?? [],
    gates: diff.gates_changed ?? [],
    ui: diff.ui_changed ?? [],
  };
  const newOperations = diff.new_endpoint_operations ?? [];
  return DIFF_GROUPS.flatMap(([key, title]) => {
    const g = diff[key];
    if (!g || !("added" in g) || g.added.length + g.removed.length + g.unchanged.length === 0) return [];
    const changed = (changes[key] ?? []).filter((c) => g.added.includes(c.name) && g.removed.includes(c.name));
    const isChanged = (x: string) => changed.some((c) => c.name === x);
    const say = key === "ui" ? (p: string) => `${p}: ${uiContributionLine(p)}` : (x: string) => x;
    const added =
      key === "endpoint_operations"
        ? (x: string) => {
            const a = newOperations.find((o) => o.name === x);
            return a ? `${x}: ${a.line}` : x;
          }
        : say;
    const removed = key === "links" ? (x: string) => `${x}: its base URL is cleared` : say;
    const kept =
      key === "links"
        ? (x: string) => {
            const c = changedLinks.find((l) => l.name === x);
            return c ? linkSlotChangeLine(c) : x;
          }
        : say;
    return [
      {
        key,
        title,
        added: g.added.filter((x) => !isChanged(x)).map(added),
        removed: g.removed.filter((x) => !isChanged(x)).map(removed),
        changed: changed.map((c) => ({ line: `${c.name}: ${c.what}`, was: c.old, now: c.new })),
        unchanged: g.unchanged.map(kept),
      },
    ];
  });
}

/** Everything the upgrade adds, removes, changes and keeps, summed over the
 *  groups. */
export function upgradeDiffCounts(groups: readonly DiffGroupView[]): {
  added: number;
  removed: number;
  changed: number;
  unchanged: number;
} {
  return groups.reduce(
    (n, g) => ({
      added: n.added + g.added.length,
      removed: n.removed + g.removed.length,
      changed: n.changed + g.changed.length,
      unchanged: n.unchanged + g.unchanged.length,
    }),
    { added: 0, removed: 0, changed: 0, unchanged: 0 },
  );
}

/** What an upgrade deletes from the installation as it stands: values of
 *  config keys the new manifest does not declare, the bindings and
 *  credentials of connection slots it drops, and the base URLs of link
 *  slots it drops. Only what is set is listed; an unbound slot loses
 *  nothing. A list the page could not read (`null`) is not taken as
 *  empty: each slot the upgrade drops is named, "if set". */
export function upgradeDrops(
  upgrade: {
    diff: { connections: DiffGroup; links: DiffGroup };
    manifest: { config_keys: readonly string[] };
    /** The connections the server says the upgrade deletes, `<slot>/<name>`:
     *  when given, they are counted here (the dialog lists them) rather
     *  than read from the dropped slots. */
    deleted_connections?: readonly string[];
  },
  installed: {
    config: Record<string, string>;
    boundConnections: readonly string[] | null;
    setLinks: readonly string[] | null;
  },
): string[] {
  const config = Object.keys(installed.config)
    .filter((k) => !upgrade.manifest.config_keys.includes(k))
    .map((k) => `the value of config key ${k}`);
  const dropped = (removed: readonly string[], set: readonly string[] | null, say: (s: string) => string) =>
    set === null ? removed.map((s) => `${say(s)}, if set`) : removed.filter((s) => set.includes(s)).map(say);
  const n = upgrade.deleted_connections?.length ?? 0;
  const connections = upgrade.deleted_connections
    ? n > 0
      ? [n === 1 ? "1 connection and its credential" : `${n} connections and their credentials`]
      : []
    : dropped(upgrade.diff.connections.removed, installed.boundConnections, (s) => `connection ${s} and its credential`);
  const links = dropped(upgrade.diff.links.removed, installed.setLinks, (s) => `the base URL of link ${s}`);
  return [...config, ...connections, ...links];
}

/** Whether a link slot holds a base URL: its own (the `default`
 *  connection's) or one set for a connection of a slot it is bound once per
 *  connection of. An upgrade that drops the slot deletes them all. */
export function linkIsSet(l: {
  binding?: unknown;
  connections: readonly { binding?: unknown }[];
}): boolean {
  return !!l.binding || l.connections.some((c) => !!c.binding);
}

/** The upgrade dialog's line on what the installation keeps and what the
 *  upgrade deletes: before a manifest is read it can only say what is
 *  always kept. */
export function upgradeKeepsLine(drops: readonly string[] | null): { label: string; value: string } {
  if (drops === null) {
    return {
      label: "Kept",
      value:
        "the name, id, storage and state. A config value, connection or link the new manifest does not declare is deleted.",
    };
  }
  if (drops.length === 0) {
    return { label: "Kept", value: "the name, id, config, storage, state, connections and links" };
  }
  return {
    label: "Deleted",
    value: `${drops.join("; ")}. The name, id, storage, state and everything else are kept.`,
  };
}

/** What `PUT …/links/{slot}` carries: the base URL as typed, trimmed, or
 *  the first reason it cannot be sent. */
export function toLinkBody(input: string): { body: { base_url: string }; error?: undefined } | { body?: undefined; error: string } {
  const base_url = input.trim();
  if (!base_url) return { error: "Enter a base URL." };
  const problem = connectionBaseUrlError(base_url);
  if (problem) return { error: problem };
  return { body: { base_url } };
}

/** The dialog's line on confirmation, from the server's answer. */
export function upgradeStepUpLine(fetched: { needs_step_up: boolean }): string {
  return fetched.needs_step_up
    ? "This upgrade asks you to confirm with your passkey, as an install does:"
    : "This upgrade keeps the installed image and asks for nothing new, so it needs no passkey.";
}

/** Whether a changed image field makes the server's answer stale: a full,
 *  well-formed image other than the one the answer was judged with. A
 *  half-typed value changes nothing yet. */
export function imageChangesTheAnswer(image: string, judgedWith: string): boolean {
  const i = image.trim();
  return i !== "" && imageError(i) === null && i !== judgedWith;
}

/** A name for a new installation: the plugin's own name, or `<plugin>-2`,
 *  `-3`, … while that is taken. */
export function suggestedInstallName(plugin: string, taken: readonly string[]): string {
  if (!taken.includes(plugin)) return plugin;
  for (let n = 2; ; n++) {
    const name = `${plugin}-${n}`;
    if (!taken.includes(name)) return name;
  }
}

/** A badge's colour, in the StatusBadge palette's terms: `ok` = a healthy
 *  terminal, `motion` = in progress, `danger` = needs an operator, `muted` =
 *  not running and not a fault. */
export type BadgeTone = "ok" | "motion" | "danger" | "muted";
export type Badge = { label: string; tone: BadgeTone; title: string };

/** Whether core accepts the installation's broker calls. */
export function stateBadge(state: string): Badge {
  return state === "killed"
    ? {
        label: "killed",
        tone: "danger",
        title: "Killed: its broker calls are refused until an admin enables it again.",
      }
    : { label: "enabled", tone: "ok", title: "Enabled: its broker calls are accepted." };
}

const RUNTIME: Record<string, Badge> = {
  pending: { label: "pending", tone: "motion", title: "Waiting for the plugin runtime to start it." },
  probing: {
    label: "probing",
    tone: "motion",
    title: "Running the isolation probe: the plugin must reach the broker and nothing else.",
  },
  running: { label: "running", tone: "ok", title: "Running, and its isolation probe passed." },
  probe_failed: {
    label: "probe failed",
    tone: "danger",
    title:
      "Held by the isolation probe: it failed (this cluster does not enforce the plugin's NetworkPolicy), or none has passed for 12 hours. The message says which.",
  },
  error: { label: "error", tone: "danger", title: "The plugin runtime could not run it." },
  stopped: { label: "stopped", tone: "muted", title: "Not running." },
};

/** What the plugin runtime last observed of the workload. Unknown values
 *  (a newer server) read muted rather than healthy. */
export function runtimeBadge(status: string): Badge {
  return RUNTIME[status] ?? { label: status.replace(/_/g, " "), tone: "muted", title: status };
}

/** The state tags of one installation on the Plugins list: killed, or what
 *  the runtime last observed (a killed one is scaled to zero, so its runtime
 *  says nothing more). One the server cannot read says so instead: what the
 *  runtime recorded of it may be another server's. */
export function pluginChips(p: {
  state: string;
  runtime_status: string;
  unreadable?: { reason: string } | null;
}): Badge[] {
  const killed = p.state === "killed" ? [stateBadge(p.state)] : [];
  if (p.unreadable) return [...killed, { label: "unreadable", tone: "danger", title: p.unreadable.reason }];
  return killed.length > 0 ? killed : [runtimeBadge(p.runtime_status)];
}

/** The manage page of one installation in `org`, by its server-minted id. */
export function pluginManageHref(org: string, p: { id: string }): string {
  return `${orgHref(org, "plugins")}/${encodeURIComponent(p.id)}/manage`;
}

/** `…@sha256:4f2a1c9e7b3d…` → `sha256:4f2a1c9e7b3d`; a bare hex digest is
 *  shortened the same way. Anything without a digest is returned as is. */
export function shortDigest(imageOrDigest: string, chars = 12): string {
  const at = imageOrDigest.indexOf("sha256:");
  const hex = at >= 0 ? imageOrDigest.slice(at + "sha256:".length) : imageOrDigest;
  if (!/^[0-9a-f]{12,}$/.test(hex)) return imageOrDigest;
  return `sha256:${hex.slice(0, chars)}`;
}

/** The version an installation runs, as the list shows it: the commit its
 *  manifest was read at, cut to 7 characters. `null` when the source was not
 *  recorded. */
export function pluginVersion(p: { source?: string | null }): string | null {
  const commit = p.source?.match(/@([0-9a-f]{40,64})$/)?.[1];
  return commit ? commit.slice(0, 7) : null;
}

/** The repository part of `<repository>@sha256:<digest>`. */
export function imageRepository(image: string): string {
  const at = image.indexOf("@");
  return at >= 0 ? image.slice(0, at) : image;
}

// --- PluginConnections ----------------------------------------
// An admin binds each manifest connection slot to the ONE destination the
// broker may send the plugin's requests to, and the credential it adds. The
// credential is write-only: the server never returns it, so the form only
// ever says "set" / "not set", and every save sends it again — a new
// destination never inherits a credential entered for another.

/** The bind form as the panel holds it. */
export type ConnectionForm = {
  base_url: string;
  /** Always typed afresh; never prefilled (the server cannot give it back). */
  credential: string;
  /** PEM certificates trusted INSTEAD of the platform roots; blank = none. */
  ca_pem: string;
};

/** What `PUT …/plugins/{name}/connections/{slot}` carries — structurally the
 *  generated `PutPluginConnectionRequest`. */
export type ConnectionBody = { base_url: string; credential?: string; ca_pem?: string };

/** Why `url` cannot be a connection's destination, or `null` if it can (or
 *  is still empty). Mirrors the server: an absolute http(s) URL with a host,
 *  no user/password, query or fragment. */
export function connectionBaseUrlError(url: string): string | null {
  const raw = url.trim();
  if (raw === "") return null;
  let u: URL;
  try {
    u = new URL(raw);
  } catch {
    return "Not an absolute URL — it is https://host[:port][/prefix].";
  }
  if (u.protocol !== "https:" && u.protocol !== "http:") return "The destination must be http or https.";
  if (!u.hostname) return "The destination needs a host.";
  if (u.username || u.password) return "No user or password in the URL — the credential goes in its own field.";
  if (u.search || u.hash || raw.includes("?") || raw.includes("#")) {
    return "No query or fragment: the plugin's own request supplies those.";
  }
  return null;
}

/** Why `url` cannot be a passthrough slot's destination, or `null`: it is
 *  the slot's `template` exactly (the host the manifest declares, with one
 *  `{setting}`), or a fixed URL {@link connectionBaseUrlError} admits. The
 *  template is compared as typed: browsers disagree on braces in a host. */
export function passthroughBaseUrlError(url: string, template: string | null): string | null {
  const raw = url.trim().replace(/\/+$/, "");
  if (template !== null && raw === template) return null;
  if (/[{}]/.test(raw)) {
    return template !== null
      ? `Not the host the plugin's manifest declares. Give ${template} exactly, or a fixed https://host[:port].`
      : "The plugin's manifest declares no host with a placeholder. Give a fixed https://host[:port].";
  }
  return connectionBaseUrlError(url);
}

/** Plain http: the credential would cross the network in the clear. Allowed
 *  (an in-cluster Service, say), never silently. */
export function isInsecureHttp(url: string): boolean {
  return url.trim().toLowerCase().startsWith("http://");
}

export const INSECURE_HTTP_WARNING =
  "Plain http: the broker sends the credential unencrypted to this destination. Use it only for a destination inside a network you trust.";

/** Why `credential` cannot be sent as a bearer token, or `null`. */
export function credentialError(credential: string): string | null {
  const t = credential.trim();
  if (t === "") return "Enter the credential — every save sends it again, so a destination never keeps one entered for another.";
  if (!/^[\x21-\x7e]+$/.test(t)) return "A bearer token is visible ASCII with no spaces.";
  return null;
}

/** The body for `form`, or the first reason it cannot be sent. `template` is
 *  a passthrough slot's `base_url_template`. */
export function toConnectionBody(
  form: ConnectionForm,
  passthrough = false,
  template: string | null = null,
): { body: ConnectionBody; error?: undefined } | { body?: undefined; error: string } {
  const base_url = form.base_url.trim();
  if (!base_url) return { error: "Enter the destination's base URL." };
  const urlProblem = passthrough ? passthroughBaseUrlError(base_url, template) : connectionBaseUrlError(base_url);
  if (urlProblem) return { error: urlProblem };
  const credProblem = passthrough ? null : credentialError(form.credential);
  if (credProblem) return { error: credProblem };
  const ca = form.ca_pem.trim();
  if (ca && isInsecureHttp(base_url)) return { error: "A CA applies to an https destination only." };
  if (ca && !ca.includes("-----BEGIN CERTIFICATE-----")) {
    return { error: "The CA must be PEM certificates (-----BEGIN CERTIFICATE-----…)." };
  }
  return {
    body: {
      base_url,
      ...(passthrough ? {} : { credential: form.credential.trim() }),
      ...(ca ? { ca_pem: ca } : {}),
    },
  };
}

/** A read rule as the approval screen shows it: `GET /api/v1/applications/*
 *  ?appNamespace&project` — the method, the path pattern, and the only query
 *  keys a request under it may carry (none listed = no query at all). */
export function ruleLabel(r: { method: string; path: string; query: readonly string[] }): string {
  const base = `${r.method} ${r.path}`;
  return r.query.length > 0 ? `${base} ?${r.query.join("&")}` : base;
}

/** A connection slot's credential, as a badge: the only thing ever shown of
 *  it. A binding whose secret went missing reads "not set" too. */
export function credentialBadge(c: {
  configured: boolean;
  credential_set: boolean;
  auth_scheme?: string | null;
}): Badge {
  if (!c.configured) {
    return {
      label: "not bound",
      tone: "muted",
      title: "No destination or credential yet: the broker refuses the plugin's requests on this connection.",
    };
  }
  if (c.auth_scheme === "none") {
    return {
      label: "passthrough",
      tone: "ok",
      title: "No credential: the broker forwards only the plugin's own signed step credential exchange requests here.",
    };
  }
  return c.credential_set
    ? { label: "credential set", tone: "ok", title: "Stored in the secret store. It is never shown again." }
    : {
        label: "credential not set",
        tone: "danger",
        title: "The binding's credential is missing from the secret store: bind it again.",
      };
}

// ── Storage ────────────────────────────────────────────────
// A plugin may mount ONE PersistentVolumeClaim that an operator created in
// the plugin namespace. Scarab mounts it; it never creates, backs up or reads
// it. The server is the authority on these rules; the form mirrors them so a
// typo is caught before the request.

/** Where the claim is mounted when no path is given. */
export const DEFAULT_STORAGE_MOUNT_PATH = "/data";

/** What the panel says about storage, wherever it shows it. */
export const STORAGE_NOTE =
  "Scarab mounts this claim read-write into the plugin's Pod. It does not create, back up or read it, and the data is outside what Scarab keeps.";

/** Paths the plugin runtime or the kubelet mounts: a storage mount path may
 *  not be one of them, under one, or above one. */
const RESERVED_MOUNT_PATHS = [
  "/tmp",
  "/var/run/secrets",
  "/run/secrets",
  "/etc/hosts",
  "/etc/hostname",
  "/etc/resolv.conf",
  "/dev",
  "/proc",
  "/sys",
];

/** Why `claim` is not a PersistentVolumeClaim name, or `null`. */
export function storageClaimError(claim: string): string | null {
  const c = claim.trim();
  if (c === "") return "Enter the PersistentVolumeClaim's name.";
  const label = /^[a-z0-9]([-a-z0-9]*[a-z0-9])?$/;
  if (c.length > 253 || !c.split(".").every((l) => label.test(l))) {
    return "Not a claim name: lowercase letters, digits, \"-\" and \".\", starting and ending with a letter or digit.";
  }
  return null;
}

/** Why `path` cannot be the mount path, or `null` (blank = the default). */
export function storageMountPathError(path: string): string | null {
  const p = path.trim().replace(/(.)\/+$/, "$1");
  if (p === "") return null;
  if (!p.startsWith("/")) return "The mount path must be absolute.";
  if (p === "/") return "The mount path cannot be /.";
  if (p.length > 256) return "The mount path is longer than 256 characters.";
  const parts = p.slice(1).split("/");
  if (parts.some((x) => x === "" || x === "." || x === "..")) {
    return "No empty, \".\" or \"..\" parts in the mount path.";
  }
  if (!parts.every((x) => /^[A-Za-z0-9._-]+$/.test(x))) {
    return "The mount path may hold only letters, digits, \".\", \"_\", \"-\" and \"/\".";
  }
  const within = (inner: string, outer: string) => inner === outer || inner.startsWith(`${outer}/`);
  const hit = RESERVED_MOUNT_PATHS.find((r) => within(p, r) || within(r, p));
  if (hit) return `The mount path overlaps ${hit}, which the plugin runtime or the kubelet mounts.`;
  return null;
}

/** The storage form as the panel holds it. */
export type StorageForm = { claim: string; mount_path: string };

/** What `PUT …/plugins/{name}/storage` carries. */
export type StorageBody = { claim: string; mount_path?: string };

/** The body for `form`, or the first reason it cannot be sent. */
export function toStorageBody(
  form: StorageForm,
): { body: StorageBody; error?: undefined } | { body?: undefined; error: string } {
  const claimProblem = storageClaimError(form.claim);
  if (claimProblem) return { error: claimProblem };
  const pathProblem = storageMountPathError(form.mount_path);
  if (pathProblem) return { error: pathProblem };
  const mount_path = form.mount_path.trim();
  return { body: { claim: form.claim.trim(), ...(mount_path ? { mount_path } : {}) } };
}

// ── Broker journal ───────────────────────────────────────────────────────
// Every request a plugin sends to the CredentialBroker is journaled: one
// `refused` row when the broker answered it itself, or a `head` row (the
// upstream's response head arrived) and an `end` row (its body ended) when
// it was forwarded. Rows are kept 14 days. Query values are never returned,
// only the parameter names.

/** The phase filter as the panel holds it; `""` = every phase. */
export type JournalPhaseFilter = "" | "refused" | "head" | "end";
export type JournalFilter = {
  phase: JournalPhaseFilter;
  deniedOnly: boolean;
  /** `<slot>/<connection>`, or `""` (absent) for every connection. */
  connection?: string;
};

/** The query parameters of `GET …/plugins/{name}/broker-journal`. */
export type JournalParams = {
  limit?: number;
  before?: number;
  phase?: "refused" | "head" | "end";
  denied?: boolean;
  slot?: string;
  connection?: string;
};

export const JOURNAL_PAGE = 100;

/** The parameters for one page under `filter`; `before` continues from the
 *  previous page's `next_before`. Unset filters are not sent. */
export function journalParams(filter: JournalFilter, before?: number | null): JournalParams {
  return {
    limit: JOURNAL_PAGE,
    ...(before != null ? { before } : {}),
    ...(filter.phase ? { phase: filter.phase } : {}),
    ...(filter.deniedOnly ? { denied: true } : {}),
    ...(parseJournalConnectionKey(filter.connection) ?? {}),
  };
}

/** `shown` followed by the rows of an older page, each id once (a page read
 *  twice, from a double click, adds nothing). */
export function appendJournalPage<T extends { id: number }>(shown: readonly T[], older: readonly T[]): T[] {
  const seen = new Set(shown.map((e) => e.id));
  return [...shown, ...older.filter((e) => !seen.has(e.id))];
}

/** A byte count for a table cell: `512 B`, `1.5 KiB`, `3.2 MiB`; `""` when
 *  the row has none. */
export function formatBytes(n: number | null | undefined): string {
  if (n == null) return "";
  if (n < 1024) return `${n} B`;
  const units = ["KiB", "MiB", "GiB", "TiB"];
  let v = n / 1024;
  let u = 0;
  while (v >= 1024 && u < units.length - 1) {
    v /= 1024;
    u += 1;
  }
  return `${v < 10 ? v.toFixed(1) : Math.round(v)} ${units[u]}`;
}

/** A journal row as the table shows it. */
export type JournalEntryView = {
  phase: string;
  tone: BadgeTone;
  /** The path as the plugin sent it, then the query's parameter names. */
  path: string;
  rule: string;
  status: string;
  bytes: string;
  duration: string;
  /** Why it was refused or cut short; `""` otherwise. */
  reason: string;
};

/** The table's view of `e`. A refused row and a cut stream read as danger;
 *  a 2xx as ok; anything else muted. */
export function journalEntryView(e: {
  phase: string;
  path: string;
  query_keys: readonly string[];
  rule?: string | null;
  status?: number | null;
  bytes?: number | null;
  duration_ms?: number | null;
  denied_reason?: string | null;
}): JournalEntryView {
  const reason = e.denied_reason ?? "";
  const tone: BadgeTone =
    e.phase === "refused" || reason !== ""
      ? "danger"
      : e.status != null && e.status >= 200 && e.status < 300
        ? "ok"
        : "muted";
  return {
    phase: e.phase,
    tone,
    path: e.query_keys.length > 0 ? `${e.path}?${e.query_keys.join("&")}` : e.path,
    rule: e.rule ?? "",
    status: e.status != null ? String(e.status) : "",
    bytes: formatBytes(e.bytes),
    duration: e.duration_ms != null ? `${e.duration_ms} ms` : "",
    reason,
  };
}

/** The empty-table text: plain when nothing is filtered. */
export function journalEmptyText(filter: JournalFilter): string {
  return filter.phase || filter.deniedOnly || filter.connection
    ? "No requests match these filters in the last 14 days."
    : "No requests recorded in the last 14 days.";
}
