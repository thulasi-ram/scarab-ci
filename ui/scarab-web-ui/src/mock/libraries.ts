// Library fixtures for mock mode (`just ui mock`): libraries with every
// state tag (each one's manage page at
// /orgs/acme/settings/libraries/<id>/manage; deploy-helm's lists an earlier
// yanked version), a yank of a removed library and a stray trusted source on
// the list, a yank's impact, an upgrade to review, Runs whose Steps come from
// libraries (one with a yanked version), a plugin gate in each of its four
// states, a Pipeline that does not compile, and refused triggers in the Runs
// list. Page query parameters pick a variant, so each screen can be
// captured:
//
//   /orgs/acme/settings/libraries?libs=empty     the empty state
//   /orgs/acme/settings/libraries/review?source=…&grants=carry
//                                                an upgrade whose source holds
//                                                grants to confirm
//   /orgs/acme/settings/libraries/review?source=…&perms=listed
//                                                an upgrade to a version with a
//                                                permissions list: new, changed
//                                                and gone entries
//   /orgs/acme/settings/libraries/review?source=…&repo=another
//                                                an upgrade from another
//                                                repository that took the name
//   /orgs/acme/settings/libraries/b72d4f1e06/manage?perms=listed
//                                                its page, with cloud identities
//   /orgs/acme/settings/libraries/review?source=…&ref=…&stored=elsewhere
//                                                content stored before from
//                                                another fetch, under `main`
//   /orgs/acme/settings/libraries/review?source=…&ref=…&same=moved
//                                                deploy-helm's installed file,
//                                                the same at a new commit
//   /orgs/acme/settings/libraries/review?source=…&same=installed
//                                                deploy-helm at the ref and
//                                                commit installed
//   /acme/edge-gateway/runs/<PLUGIN>?gate=pass | exp | kill
//                                                (`&frames=` picks its plugin
//                                                frames: plugins/frames.ts;
//                                                `&conn=prod-eu` names the
//                                                gate's chosen connection,
//                                                `default` without it)
//   /acme/orders-api/run                         the compile errors (pick release)
//   /acme/orders-api?status=refused              refused rows
import type { components } from "../api/schema";
import { mockStepId, mockStepKey } from "./step-keys";
import { mockPluginFrames, pluginFrameRoute } from "./plugins";

type S = components["schemas"];
type RunStatusDto = S["RunStatusResponse"];
type StepStatusDto = S["StepStatusDto"];

const now = Date.now();
const min = 60_000;
const day = 86_400_000;
const ago = (ms: number) => now - ms;
const h = (prefix: string) => prefix.padEnd(64, "0");
const page = () => new URLSearchParams(window.location.search);

export const LIB_RUN_ID = "0190f8a2000071fb8c00a0760421aaaa";
export const YANK_RUN_ID = "0190f8a2000071fb8c00a0760096bbbb";
export const PLUGIN_RUN_ID = "0190f8a2000071fb8c00a0760422cccc";

const CLONE = h("a3c9e1f7b5d2");
const CLONE_NEW = h("b4d0f2a8c6e3");
const HELM = h("5d1e0c7a9b3f");
const HELM_NEW = h("0c4e7b2a91f5");
const PROBE = h("2c8f61d0a9e4");
const CLONE_SRC = "github.com/scarab-ci/source//clone.yaml@1f0e9d8c7b6a5f4e3d2c1b0a9f8e7d6c5b4a3f2e";
const HELM_SRC = "github.com/acme/scarab-libs//deploy-helm.yaml@8c2f4e1a9d7b3c5e0f6a2b8d4c1e7f9a3b5d2c6e";
const HELM_OLD_SRC = "github.com/acme/scarab-libs//deploy-helm.yaml@3a9e5c1f7b2d8e4a6c0f9b3d5e7a1c2f4b6d8e0a";
const KANIKO = h("7e2b9a4c1d08");
const KANIKO_SRC = "git.acme.dev/platform/scarab-libs//kaniko-build.yaml@0d9e6c2b7a15f3e1d9c7b5a3f1e9d7c5b3a1f9e7";
const KANIKO_YANK = {
  content_hash: KANIKO,
  name: "platform::scarab-libs::kaniko-build",
  source: KANIKO_SRC,
  reason: "pins kaniko v1.23.0, which prints registry credentials when a push fails",
  yanked_by: "a.kim",
  yanked_at: ago(2 * 3_600_000),
};
const HELM_NEW_SRC = "github.com/acme/scarab-libs//deploy-helm.yaml@d41f07b29c3e8a6f5b1d0c9e7a2f4b8c6d3e1a90";
/** deploy-helm's installed file, the same at a later commit. */
const HELM_MOVED_SRC = "github.com/acme/scarab-libs//deploy-helm.yaml@1a2b3c4d5e6f7a8b9c0d1e2f3a4b5c6d7e8f9a0b";
const YANK_REASON =
  "clone image 0.4.0 writes the forge token to the log when a fetch fails; upgrade to b4d0f2a8c6e3 (v0.4.1)";

// ── Settings › Libraries ─────────────────────────────────────────────────
/** The commit a pinned source names. */
const commitOf = (source: string) => source.slice(source.lastIndexOf("@") + 1);

/** The forge's ids of the repositories the fixtures come from. */
export const SCARAB_LIBS = 71_902_455;
const SCARAB_SOURCE = 88_140_237;

/** An installation fetched at `requested_ref` (a branch or tag), or pinned
 *  to its source's commit when none is given. */
const installation = (o: Partial<S["LibraryInstallationDto"]> & Pick<S["LibraryInstallationDto"], "id" | "name" | "content_hash" | "source">): S["LibraryInstallationDto"] => ({
  installed_by: "a.kim",
  installed_at: ago(6 * day),
  yanked: null,
  requested_ref: null,
  resolved_commit: commitOf(o.source),
  repository_id: SCARAB_LIBS,
  ...o,
});

const fullLibraries: S["OrgLibrariesDto"] = {
  installations: [
    installation({
      id: "3e81c0a9f2",
      name: "scarab-ci::source::clone",
      content_hash: CLONE,
      source: CLONE_SRC,
      requested_ref: "v0.4.0",
      repository_id: SCARAB_SOURCE,
      installed_at: ago(20 * day),
    }),
    installation({ id: "b72d4f1e06", name: "acme::scarab-libs::deploy-helm", content_hash: HELM, source: HELM_SRC, requested_ref: "v1.1.0" }),
    // Fetched pinned to a commit: no ref.
    installation({ id: "5c09e3a7d4", name: "acme::scarab-libs::http-probe", content_hash: PROBE, source: "github.com/acme/scarab-libs//http-probe.yaml@8c2f4e1a9d7b3c5e0f6a2b8d4c1e7f9a3b5d2c6e", installed_by: "j.lee" }),
    installation({
      id: "e4a61b8c39",
      name: "acme::scarab-libs::git-tag",
      content_hash: h("6a0d3e9f2b17"),
      // Moved to `main` after the branch moved; the file did not change.
      source: "github.com/acme/scarab-libs//git-tag.yaml@7d3e9a1c5b8f2e4a6c0d9b3f5e7a1c2d4b6f8e0a",
      requested_ref: "main",
      installed_at: ago(3 * day),
    }),
    installation({
      id: "91d7f05b2c",
      name: "platform::scarab-libs::kaniko-build",
      content_hash: KANIKO,
      source: KANIKO_SRC,
      requested_ref: "release/1.23",
      // Fetched before Scarab kept the id.
      repository_id: null,
      installed_by: "j.lee",
      installed_at: ago(12 * day),
      yanked: KANIKO_YANK,
    }),
  ],
  yanks: [
    KANIKO_YANK,
    // An earlier version of an installed library: on deploy-helm's manage page.
    {
      content_hash: h("91f03ac2d7e5"),
      name: "acme::scarab-libs::deploy-helm",
      source: HELM_OLD_SRC,
      reason: "ran helm without --atomic; a failed upgrade left payments-api half rolled out",
      yanked_by: "a.kim",
      yanked_at: ago(9 * day),
    },
    // A library no longer installed: the list page keeps its yank.
    {
      content_hash: h("c7a1e05f3b92"),
      name: "acme::scarab-libs::slack-notify",
      source: "github.com/acme/scarab-libs//slack-notify.yaml@6e2a9c4f1b8d3e7a0c5f2b9d4e6a1c8f3b7d0e52",
      reason: "printed the Slack webhook URL in the Step log",
      yanked_by: "j.lee",
      yanked_at: ago(30 * day),
    },
  ],
  trusted_sources: [
    {
      source: CLONE_SRC.replace(/@.*/, ""),
      repository_id: SCARAB_SOURCE,
      grant: "forge_credentials",
      trusted_by: "a.kim",
      trusted_at: ago(20 * day),
    },
    {
      source: "github.com/acme/scarab-libs//git-tag.yaml",
      repository_id: SCARAB_LIBS,
      grant: "forge_credentials",
      trusted_by: "a.kim",
      trusted_at: ago(3 * day),
    },
    // No installation comes from it now: the list page keeps it.
    {
      source: "github.com/acme/scarab-libs//release-notes.yaml",
      repository_id: SCARAB_LIBS,
      grant: "forge_credentials",
      trusted_by: "j.lee",
      trusted_at: ago(40 * day),
    },
  ],
};

function orgLibraries(): S["OrgLibrariesDto"] {
  if (page().get("libs") === "empty") return { installations: [], yanks: [], trusted_sources: [] };
  return fullLibraries;
}

const yankImpact: S["YankImpactDto"] = {
  content_hash: CLONE,
  running_steps: 1,
  runs: [
    { id: "0190f8a20000418", project: "payments-api", run_number: 418, status: "running", steps: ["checkout/git"], running_steps: [] },
    { id: YANK_RUN_ID, project: "orders-api", run_number: 96, status: "running", steps: ["checkout/git", "charts/git"], running_steps: ["checkout/git"] },
    { id: "0190f8a20000057", project: "edge-gateway", run_number: 57, status: "suspended", steps: ["checkout/git"], running_steps: [] },
  ],
};

const OLD = `kind: library
interface:
  inputs:
    - { name: release, type: string, validate: 'value.matches("^[a-z0-9-]+$")' }
    - { name: chart,   type: string, required: false, default: ./chart }
    - { name: image,   type: string }
steps:
  - id: render
    image: alpine/helm:3.15.4@sha256:4f1c…a07e
    command: [helm, template, "\${{ inputs.release }}", "\${{ inputs.chart }}"]
    env:
      - [IMAGE, "\${{ inputs.image }}"]
  - id: helm
    needs: [render]
    image: alpine/helm:3.15.4@sha256:4f1c…a07e
    command: [helm, upgrade, --install, --wait, "\${{ inputs.release }}", "\${{ inputs.chart }}"]
    env:
      - [IMAGE, "\${{ inputs.image }}"]
  - id: smoke
    needs: [helm]
    invoke: lib:acme::scarab-libs::http-probe
    with: { url: "https://\${{ inputs.release }}.internal.acme.dev/healthz" }`;
const NEW = `kind: library
interface:
  inputs:
    - { name: release, type: string, validate: 'value.matches("^[a-z0-9-]+$")' }
    - { name: chart,   type: string, required: false, default: ./chart }
    - { name: image,   type: string }
    - { name: timeout, type: number, required: false, default: 300 }
steps:
  - id: render
    image: alpine/helm:3.16.2@sha256:b83e…19c4
    command: [helm, template, "\${{ inputs.release }}", "\${{ inputs.chart }}"]
    env:
      - [IMAGE, "\${{ inputs.image }}"]
  - id: helm
    needs: [render]
    image: alpine/helm:3.16.2@sha256:b83e…19c4
    command: [helm, upgrade, --install, --atomic, --wait,
              --timeout, "\${{ inputs.timeout }}s",
              "\${{ inputs.release }}", "\${{ inputs.chart }}"]
    env:
      - [IMAGE, "\${{ inputs.image }}"]
      - [HELM_MAX_HISTORY, "20"]
  - id: smoke
    needs: [helm]
    invoke: lib:acme::scarab-libs::http-probe
    with: { url: "https://\${{ inputs.release }}.internal.acme.dev/healthz" }`;

/** The server's line diff (LCS), as `line_diff` writes it. */
function lineDiff(a: string, b: string): string {
  const x = a.split("\n");
  const y = b.split("\n");
  const L = Array.from({ length: x.length + 1 }, () => new Array<number>(y.length + 1).fill(0));
  for (let i = x.length - 1; i >= 0; i--)
    for (let j = y.length - 1; j >= 0; j--) L[i]![j] = x[i] === y[j] ? L[i + 1]![j + 1]! + 1 : Math.max(L[i + 1]![j]!, L[i]![j + 1]!);
  const out: string[] = [];
  let i = 0;
  let j = 0;
  while (i < x.length && j < y.length) {
    if (x[i] === y[j]) out.push(` ${x[i++]}`), j++;
    else if (L[i + 1]![j]! >= L[i]![j + 1]!) out.push(`-${x[i++]}`);
    else out.push(`+${y[j++]}`);
  }
  while (i < x.length) out.push(`-${x[i++]}`);
  while (j < y.length) out.push(`+${y[j++]}`);
  return out.join("\n") + "\n";
}

/** The grants the fetched upgrade gets from its source's trust: all three
 *  with `?grants=carry`, the registry credential with `?perms=listed`, none
 *  otherwise. */
const carriedGrants = (): S["TrustGrantDto"][] =>
  anotherRepository()
    ? []
    : page().get("grants") === "carry"
    ? ["build_sandbox", "forge_credentials", "registry_credential"]
    : listed()
      ? ["registry_credential"]
      : [];

// ── What a library asks the org for ──────────────────────────────────────
const listed = () => page().get("perms") === "listed";
type Asked = S["LibraryPermissionDto"];
const asks = (kind: Asked["kind"], name: string | null, steps: string[], o: Partial<Asked> = {}): Asked => ({
  key: name === null ? kind : `${kind}:${name}`,
  kind,
  name,
  reason: null,
  optional: false,
  steps,
  builds_dockerfile: false,
  change: null,
  changed_because: [],
  held: false,
  identity: null,
  ...o,
});
const permissions = (entries: Asked[], o: Partial<S["LibraryPermissionsDto"]> = {}): S["LibraryPermissionsDto"] => ({
  declared: false,
  entries,
  gone: [],
  inner: [],
  also_installed_as: [],
  installed_from_another_repository: [],
  ...o,
});
/** The identities chosen for deploy-helm's entries, kept until a reload. */
const chosen: Record<string, string> = { cluster: "deploy-aws" };
const probeInner: S["InnerLibraryDto"] = {
  library: "acme::scarab-libs::http-probe",
  installed: true,
  declared: false,
  entries: [],
};
/** deploy-helm's list; on an upgrade, against a version without most of it. */
const helmPermissions = (upgrade: boolean): S["LibraryPermissionsDto"] => {
  const change = (c: Partial<Asked>) => (upgrade ? c : {});
  const identity = (name: string) => ({ held: name in chosen, identity: chosen[name] ?? null });
  return permissions(
    [
      asks("cloud_identity", "cluster", ["helm"], {
        reason: "Upgrades the release in the cluster",
        ...identity("cluster"),
        ...change({ change: "changed", changed_because: ["The `helm` step's image is another one."] }),
      }),
      asks("cloud_identity", "charts", ["render"], {
        reason: "Pulls charts from a private bucket",
        optional: true,
        ...identity("charts"),
        ...change({ change: "new" }),
      }),
      asks("secret", "helm_repo_token", ["render"], {
        reason: "Private charts",
        ...change({ change: "new" }),
      }),
      asks("forge_credentials", null, ["render"], {
        reason: "Reads the chart from the repository",
        optional: true,
        ...change({ change: "new" }),
      }),
    ],
    {
      declared: true,
      gone: upgrade ? [{ key: "registry_credential", kind: "registry_credential", name: null, held: true }] : [],
      inner: [probeInner],
      also_installed_as: ["old-helm"],
    },
  );
};
/** What each installed library asks for, by installation id. */
const installedPermissions = (id: string): S["LibraryPermissionsDto"] => {
  switch (id) {
    case "3e81c0a9f2":
      return permissions([asks("forge_credentials", null, ["git"], { held: true })]);
    case "e4a61b8c39":
      return permissions([asks("forge_credentials", null, ["tag"], { held: true })]);
    case "91d7f05b2c":
      return permissions([
        asks("build_sandbox", null, ["build"], { builds_dockerfile: true }),
        asks("registry_credential", null, ["build"], { optional: true }),
      ]);
    case "b72d4f1e06":
      return listed() ? helmPermissions(false) : permissions([], { inner: [probeInner] });
    default:
      return permissions([]);
  }
};

/** deploy-helm as installed. */
const HELM_CURRENT = { content_hash: HELM, source: HELM_SRC, requested_ref: "v1.1.0", resolved_commit: commitOf(HELM_SRC) };

/** The repository a fetch read: the installed version's, or with
 *  `?repo=another` one that took its name since. */
const anotherRepository = () => page().get("repo") === "another";
/** A list as another repository's version has it: nothing held, all new. */
const fromAnother = (p: S["LibraryPermissionsDto"]): S["LibraryPermissionsDto"] => ({
  ...p,
  entries: p.entries.map((e) => ({ ...e, held: false, identity: null, change: "new", changed_because: [] })),
  gone: [],
  also_installed_as: [],
  installed_from_another_repository: p.also_installed_as,
});
const fetchedRepository = (): Pick<
  S["FetchedLibraryDto"],
  "repository" | "repository_id" | "repository_unread" | "repository_recorded" | "repository_changed"
> => {
  const id = anotherRepository() ? 93_417_006 : SCARAB_LIBS;
  return {
    repository_id: id,
    repository: { id, owner: "acme", created_at: anotherRepository() ? "2026-12-19T08:14:02Z" : "2024-03-01T10:22:41Z" },
    repository_unread: null,
    repository_recorded: false,
    repository_changed: anotherRepository(),
  };
};

/** Every fetch answers an upgrade of deploy-helm, at the ref it asked for
 *  (none when the source named a commit). With `?same=moved` it answers the
 *  installed file at a new commit, and with `?same=installed` the installed
 *  file at the installed ref and commit. */
const fetchedUpgrade = (ref: string | null): S["FetchedLibraryDto"] => {
  const same = page().get("same");
  if (same === "moved" || same === "installed") {
    const source = same === "moved" ? HELM_MOVED_SRC : HELM_SRC;
    return {
      name: "acme::scarab-libs::deploy-helm",
      content_hash: HELM,
      source,
      requested_ref: same === "moved" ? ref : HELM_CURRENT.requested_ref,
      resolved_commit: commitOf(source),
      content: OLD,
      current: HELM_CURRENT,
      diff: lineDiff(OLD, OLD),
      content_unchanged: true,
      carried_grants: carriedGrants(),
      permissions: permissions([], { inner: [probeInner] }),
      ...fetchedRepository(),
    };
  }
  return {
    name: "acme::scarab-libs::deploy-helm",
    content_hash: HELM_NEW,
    source: HELM_NEW_SRC,
    requested_ref: ref,
    resolved_commit: commitOf(HELM_NEW_SRC),
    content: NEW,
    current: HELM_CURRENT,
    diff: lineDiff(OLD, NEW),
    content_unchanged: false,
    carried_grants: carriedGrants(),
    permissions: anotherRepository()
      ? fromAnother(helmPermissions(true))
      : listed()
        ? helmPermissions(true)
        : permissions([], { inner: [probeInner] }),
    ...fetchedRepository(),
  };
};

// ── Runs ──────────────────────────────────────────────────────────────────
const lib = (name: string, hash: string, source: string, yanked = false): S["OriginLinkDto"] => ({ kind: "library", name, content_hash: hash, source, yanked });
const attempt = (startedMin: number, outcome = "succeeded", failure?: { failure: string; detail: string }): S["AttemptDto"] => ({
  id: "a1",
  started_at: ago(startedMin * min),
  // eventsOf() logs a finished attempt's AttemptFinished 40s after its start.
  finished_at: outcome === "running" ? null : ago(startedMin * min) + 40_000,
  failed: !!failure,
  outcome,
  ...(failure ? { failure: failure.failure, failure_detail: failure.detail } : {}),
});
const step = (o: Partial<StepStatusDto> & Pick<StepStatusDto, "id" | "status">): StepStatusDto => ({
  key: mockStepKey(o.id),
  attempts: o.attempt_list?.length ?? 0,
  attempt_list: [],
  needs: [],
  services: [],
  uses: [],
  ...o,
});
const runBase = (id: string, n: number, status: string, pipeline: string, title: string, steps: StepStatusDto[]): RunStatusDto => ({
  id,
  status,
  run_number: n,
  pipeline,
  trigger_title: title,
  origin_pr_base: null,
  params: {},
  snapshot_retention: { retention_days: 14, expired: false, pinned: false },
  rerun_etag: '"0"',
  steps,
});

const cloneO = (y = false) => [lib("scarab-ci::source::clone", y ? CLONE : CLONE_NEW, CLONE_SRC, y)];
const helmO = [lib("acme::scarab-libs::deploy-helm", HELM, HELM_SRC)];

const libRun = runBase(LIB_RUN_ID, 421, "running", "deploy", "Bump chart to 1.8.2", [
  step({ id: "checkout/git", status: "succeeded", origin: cloneO(), attempt_list: [attempt(6)] }),
  step({ id: "test", status: "succeeded", needs: ["checkout/git"], attempt_list: [attempt(5)] }),
  step({ id: "build", status: "succeeded", needs: ["checkout/git"], attempt_list: [attempt(5)] }),
  step({ id: "ship/render", status: "succeeded", needs: ["test", "build"], origin: helmO, attempt_list: [attempt(2)] }),
  step({ id: "ship/helm", status: "running", needs: ["ship/render"], origin: helmO, attempt_list: [attempt(1, "running")] }),
  step({
    id: "ship/smoke/probe",
    status: "pending",
    needs: ["ship/helm"],
    origin: [...helmO, lib("acme::scarab-libs::http-probe", PROBE, "github.com/acme/scarab-libs//http-probe.yaml@8c2f4e1a9d7b3c5e0f6a2b8d4c1e7f9a3b5d2c6e")],
  }),
]);

const yankDetail =
  "step `charts/git` uses `lib:scarab-ci::source::clone` version a3c9e1f7b5d2, which an org admin yanked: " + YANK_REASON;
const yankRun: RunStatusDto = {
  ...runBase(YANK_RUN_ID, 96, "failed", "deploy", "Pin the payments chart", [
    step({ id: "checkout/git", status: "succeeded", origin: cloneO(true), attempt_list: [attempt(12)] }),
    step({ id: "test", status: "succeeded", needs: ["checkout/git"], attempt_list: [attempt(11)] }),
    step({ id: "charts/git", status: "failed", needs: ["test"], origin: cloneO(true), attempt_list: [attempt(10, "failed", { failure: "config", detail: yankDetail })] }),
    step({ id: "ship/helm", status: "pending", needs: ["charts/git"], origin: helmO }),
  ]),
  yanked_libraries: [{ name: "scarab-ci::source::clone", content_hash: CLONE, reason: YANK_REASON, yanked_by: "a.kim", yanked_at: ago(11 * min), steps: ["checkout/git", "charts/git"] }],
};

function pluginRun(): RunStatusDto {
  const v = page().get("gate") ?? "wait";
  const reached = ago(6 * min - 19_000);
  // The server's word for where the gate's current wait stands; the page
  // shows it as sent.
  const gateState = { gate_state: (v === "pass" ? "passed" : v === "exp" ? "expired" : "open") as components["schemas"]["GateStateDto"] };
  const gateStep = step({
    id: "live",
    gate: "plugin",
    needs: ["bump"],
    status: v === "pass" ? "succeeded" : v === "exp" ? "failed" : "pending",
    origin: [{ kind: "plugin", name: "argocd-prod/wait-live", content_hash: h("e40b7c19d2a6") }],
    ...gateState,
    attempt_list: [{ id: "a1", started_at: reached, finished_at: v === "pass" || v === "exp" ? reached + 40_000 : null, failed: v === "exp", outcome: v === "pass" ? "succeeded" : v === "exp" ? "failed" : "running", ...(v === "exp" ? { failure: "gate", failure_detail: "not released within 1800s of its needs finishing" } : {}) }],
    plugin_gate: {
      releaser: "plugin:argocd-prod",
      installation: "argocd-prod",
      gate: "wait-live",
      connections: { argocd: page().get("conn") ?? "default" },
      plugin_state: v === "kill" ? "killed" : "enabled",
      ...(v === "kill" ? { killed_by: "a.kim", killed_at: ago(3 * min) } : {}),
      expires_after: 1800,
      waiting_since: v === "exp" ? ago(31 * min) : reached,
      expires_at: (v === "exp" ? ago(31 * min) : reached) + 1800 * 1000,
      inputs: { app: "payments-api", image: "ghcr.io/acme/payments-api:1.8.2@sha256:9f2c41ab" } as never,
      outputs: [{ name: "revision", type: "string", ...(v === "pass" ? { value: "4c1d9e2a7b30f68e5d1c" as never } : {}) }],
    },
    ...(v === "pass"
      ? { gate_resolution: { passed: true, reason: "released by plugin:argocd-prod", at: ago(2 * min), attempt: "a1", by: "plugin:argocd-prod" } }
      : v === "exp"
        ? { gate_resolution: { passed: false, reason: "not released within 1800s of its needs finishing", at: ago(min), attempt: "a1" } }
        : {}),
  });
  const run = runBase(PLUGIN_RUN_ID, 422, v === "exp" ? "failed" : "running", "deploy-prod", "Deploy 1.8.2 to production", [
    step({ id: "checkout/git", status: "succeeded", origin: cloneO(), attempt_list: [attempt(9)] }),
    step({ id: "build", status: "succeeded", needs: ["checkout/git"], attempt_list: [attempt(8)] }),
    step({ id: "bump", status: "succeeded", deploy: true, needs: ["build"], attempt_list: [attempt(7)] }),
    gateStep,
    step({ id: "sign-off", gate: "manual", status: "pending", needs: ["bump"], attempt_list: [{ id: "a1", started_at: reached, finished_at: null, failed: false, outcome: "running" }] }),
    step({ id: "announce", status: "pending", needs: ["live", "sign-off"] }),
  ]);
  // The plugin's own page below the gate's pane (plugins/frames.ts).
  return Object.assign(run, { plugin_frames: mockPluginFrames(v === "kill") });
}

function stepOrigin(run: string, stepId: string): S["StepOriginDto"] | null {
  const r = run === LIB_RUN_ID ? libRun : run === YANK_RUN_ID ? yankRun : run === PLUGIN_RUN_ID ? pluginRun() : null;
  const s = r?.steps.find((x) => x.id === stepId);
  if (!r || !s) return null;
  const helmInputs: S["BoundInputDto"][] = [
    { name: "release", kind: "literal", bound: "payments-api" as never },
    { name: "chart", kind: "literal", bound: "./chart" as never },
    { name: "image", kind: "template", bound: "${{ outputs.build.image }}" as never },
  ];
  return {
    step: s.id,
    pipeline: r.pipeline,
    chain: s.origin ?? [],
    inputs: s.id.startsWith("ship/")
      ? helmInputs
      : s.id === "live"
        ? [
            { name: "app", kind: "literal", bound: "payments-api" as never },
            { name: "image", kind: "template", bound: "${{ outputs.bump.image }}" as never },
          ]
        : (s.origin ?? []).length
          ? [{ name: "ref", kind: "template", bound: "${{ event.sha }}" as never }]
          : [],
    ...(s.status === "pending" || s.plugin_gate
      ? { render_note: "the Step renders when it launches" }
      : {
          rendered: {
            image: "alpine/helm:3.15.4@sha256:4f1ca07e",
            command: ["helm", "upgrade", "--install", "--wait", "payments-api", "./chart"],
            env: [["IMAGE", "ghcr.io/acme/payments-api@sha256:9f2c41ab"]],
          },
        }),
  };
}

const sse = (run: string) => (at: number, kind: unknown) => `data: ${JSON.stringify({ version: 1, run, at, kind })}\n\n`;
function eventsOf(r: RunStatusDto): string {
  const e = sse(r.id);
  const out = [e(ago(15 * min), { Raw: { trigger: { event: { kind: "push", branch: "main", ref: "refs/heads/main", sha: "3f9a2c1e8d7b6a5f4e3d2c1b0a9f8e7d6c5b4a3f", repo: { owner: "acme", name: "orders-api" } } }, actor: "r.okafor" } })];
  for (const s of r.steps) {
    for (const a of s.attempt_list ?? []) {
      out.push(e(a.started_at, { AttemptStarted: { step: s.id, attempt: a.id } }));
      if (a.outcome !== "running") {
        out.push(e(a.started_at + 40_000, { AttemptFinished: { step: s.id, attempt: a.id, ...(a.failure ? { failure: a.failure } : {}) } }));
      }
    }
  }
  return out.join("");
}

// ── Runs list: refused triggers ──────────────────────────────────────────
const refused: S["RefusedRunDto"][] = [
  {
    id: 2,
    pipeline: ".scarab/release.yaml",
    trigger_kind: "push",
    actor: "j.lee",
    git_ref: "refs/heads/main",
    sha: "3f9a2c1e8d7b6a5f4e3d2c1b0a9f8e7d6c5b4a3f",
    title: "Tag releases from the dispatch form",
    reason_kind: "compile",
    message: "pipeline: pipeline validation failed: …",
    created_at: ago(2 * min),
    errors: [] as S["CompileErrorDto"][],
  },
  {
    id: 1,
    pipeline: ".scarab/deploy.yaml",
    trigger_kind: "push",
    actor: "r.okafor",
    git_ref: "refs/heads/main",
    sha: "8d20f4a1c3e5b7d9f1a3c5e7b9d1f3a5c7e9b1d3",
    title: "Bump chart to 1.8.2",
    reason_kind: "yanked",
    message: "this Run uses a yanked library: " + yankDetail,
    created_at: ago(40 * min),
    errors: [{ kind: "other", message: "`checkout/git` uses `lib:scarab-ci::source::clone` a3c9e1f7b5d2, which is yanked: " + YANK_REASON }],
  },
];

const compileErrors: S["CompileErrorDto"][] = [
  {
    kind: "command_value",
    step: "tag",
    command_index: 3,
    read: "${{ inputs.version }}",
    message:
      "step `tag`: `command[3]` reads `${{ inputs.version }}`, a value from outside the Pipeline that is not of a fixed shape (a `choice`, boolean or number input, or `event.sha`, `event.number`, `event.issue`, `event.fork` or `event.kind`); Scarab puts no such value into a command. Pass it in `env:` (`env: [[VALUE, \"${{ inputs.version }}\"]]`) and read it from the environment (`\"$VALUE\"` in a shell script)",
  },
  {
    kind: "command_value",
    step: "ship",
    library: "acme::scarab-libs::deploy-helm",
    library_step: "helm",
    command_index: 4,
    read: "${{ inputs.release }}",
    input: "release",
    bound: "${{ inputs.service }}",
    message:
      "library `acme::scarab-libs::deploy-helm`, step `helm`: `command[4]` reads `${{ inputs.release }}`, which step `ship` binds with `with.release: ${{ inputs.service }}`, a value from outside the Pipeline that is not of a fixed shape (a `choice`, boolean or number input, or `event.sha`, `event.number`, `event.issue`, `event.fork` or `event.kind`); Scarab puts no such value into a command. Pass it in `env:` (`env: [[VALUE, \"${{ inputs.release }}\"]]`) and read it from the environment (`\"$VALUE\"` in a shell script)",
  },
];
refused[0]!.errors = compileErrors;

/** With `?refuse=once` the first install is refused, as when the source got a
 *  grant since the fetch. */
let refusedOnce = false;
/** deploy-helm after an upgrade with `?perms=listed`, kept until a reload, so
 *  its page offers to yank the version it replaced. */
let helmUpgraded: Partial<S["LibraryInstallationDto"]> = {};

/** The library, yank and plugin-gate routes, or null to fall through. */
export function libraryRoute(
  p: string,
  method: string,
  json: (body: unknown, init?: ResponseInit) => Response,
  body = "",
  search = "",
): Response | null {
  let m: RegExpMatchArray | null;
  if (/^\/v1\/orgs\/[^/]+\/libraries$/.test(p)) return json(orgLibraries());
  if ((m = p.match(/^\/v1\/orgs\/[^/]+\/library-installations\/([^/]+)$/))) {
    // Remove answers 204 and keeps nothing.
    if (method === "DELETE") return new Response(null, { status: 204 });
    const id = decodeURIComponent(m[1]!);
    const found = orgLibraries().installations.find((l) => l.id === id);
    return found
      ? json({ ...found, ...(id === "b72d4f1e06" ? helmUpgraded : {}), permissions: installedPermissions(id) })
      : new Response("not found", { status: 404 });
  }
  if (/^\/v1\/orgs\/[^/]+\/library-cloud-identities$/.test(p)) {
    if (method === "DELETE") {
      delete chosen[new URLSearchParams(search).get("request") ?? ""];
      return new Response(null, { status: 204 });
    }
    const req = JSON.parse(body || "{}") as S["ChooseLibraryIdentityRequest"];
    chosen[req.request] = req.identity;
    return json({ ...req, chosen_by: "a.kim", chosen_at: now });
  }
  if (/^\/v1\/orgs\/[^/]+\/libraries\/fetch$/.test(p)) {
    const req = JSON.parse(body || "{}") as { ref?: string };
    return json(fetchedUpgrade(page().get("stored") === "elsewhere" ? "main" : req.ref?.trim() || null));
  }
  if (/^\/v1\/orgs\/[^/]+\/library-installations$/.test(p) && method === "POST") {
    // Install echoes the reviewed version as installed now. Nothing is kept,
    // but with `?perms=listed`.
    const req = JSON.parse(body || "{}") as {
      name?: string;
      content_hash?: string;
      carry_grants?: string[];
      accept?: string[];
      cloud_identities?: Record<string, string | null>;
      requested_ref?: string | null;
      resolved_commit?: string;
    };
    if (page().get("refuse") === "once" && !refusedOnce) {
      refusedOnce = true;
      return new Response("the source holds more now; fetch again", { status: 409 });
    }
    // As the server: the install names exactly the carried grants.
    const carried = carriedGrants();
    const acked = [...new Set(req.carry_grants ?? [])].sort();
    if (acked.join(",") !== carried.join(",")) {
      return new Response(
        `the org trusts github.com/acme/scarab-libs//deploy-helm.yaml with ${carried.join(", ") || "no grant"}; name exactly those in carry_grants`,
        { status: 400 },
      );
    }
    if (listed()) {
      // And accepts each new or changed entry, and names every identity.
      const asked = helmPermissions(true).entries;
      const missing = asked.find((e) => e.change && !(req.accept ?? []).includes(e.key));
      if (missing) return new Response(`this version asks for \`${missing.key}\`; name it in accept`, { status: 400 });
      for (const [entry, identity] of Object.entries(req.cloud_identities ?? {})) {
        if (identity) chosen[entry] = identity;
        else delete chosen[entry];
      }
      helmUpgraded = {
        content_hash: HELM_NEW,
        source: HELM_NEW_SRC,
        requested_ref: req.requested_ref ?? null,
        resolved_commit: commitOf(HELM_NEW_SRC),
      };
    }
    const name = req.name ?? "acme::scarab-libs::deploy-helm";
    const was = fullLibraries.installations.find((l) => l.name === name);
    const src = req.content_hash === HELM_NEW ? HELM_NEW_SRC : (was?.source ?? HELM_NEW_SRC);
    // As the server: the install records the reviewed ref and commit, and
    // its source is the file pinned to that commit.
    const commit = req.resolved_commit ?? commitOf(src);
    return json(
      installation({
        id: was?.id ?? "0a6f2d9e41",
        name,
        content_hash: req.content_hash ?? HELM_NEW,
        source: `${src.slice(0, src.lastIndexOf("@"))}@${commit}`,
        requested_ref: req.resolved_commit
          ? (req.requested_ref ?? null)
          : req.content_hash === HELM_NEW
            ? "v1.2.0"
            : (was?.requested_ref ?? null),
        resolved_commit: commit,
        installed_at: now,
      }),
    );
  }
  if (/^\/v1\/orgs\/[^/]+\/library-yanks\/[^/]+$/.test(p) && method === "DELETE") {
    return new Response(null, { status: 204 });
  }
  if (/^\/v1\/orgs\/[^/]+\/library-yanks\/[^/]+\/impact$/.test(p)) return json(yankImpact);
  if (/^\/v1\/orgs\/[^/]+\/library-trust$/.test(p)) {
    // Echo a trust, without the commit; it is not kept.
    if (method === "POST") {
      const req = JSON.parse(body || "{}") as { source?: string; grant?: string };
      return json({
        source: (req.source ?? "").replace(/@.*/, ""),
        grant: req.grant ?? "forge_credentials",
        trusted_by: "a.kim",
        trusted_at: now,
      });
    }
    if (method === "DELETE") {
      // Gone for the life of the page, so the list shows it.
      const q = new URLSearchParams(search);
      const listed = fullLibraries.trusted_sources;
      const at = listed.findIndex((t) => t.source === q.get("source") && t.grant === q.get("grant"));
      if (at >= 0) listed.splice(at, 1);
      return new Response(null, { status: 204 });
    }
  }
  if (/^\/v1\/orgs\/[^/]+\/library-yanks$/.test(p) && method === "POST") {
    return json({
      content_hash: CLONE,
      name: "scarab-ci::source::clone",
      source: CLONE_SRC,
      reason: YANK_REASON,
      yanked_by: "a.kim",
      yanked_at: now,
    });
  }
  for (const r of [libRun, yankRun]) {
    if (p === `/v1/runs/${r.id}`) return json(r);
    if (p === `/v1/runs/${r.id}/events`) return new Response(eventsOf(r), { headers: { "content-type": "text/event-stream" } });
  }
  if (p === `/v1/runs/${PLUGIN_RUN_ID}`) return json(pluginRun());
  const frame = pluginFrameRoute(p, method, body, PLUGIN_RUN_ID, json);
  if (frame) return frame;
  if (p === `/v1/runs/${PLUGIN_RUN_ID}/events`) {
    return new Response(eventsOf(pluginRun()), { headers: { "content-type": "text/event-stream" } });
  }
  if ((m = p.match(/^\/v1\/runs\/([^/]+)\/(artifacts|services)$/)) && [LIB_RUN_ID, YANK_RUN_ID, PLUGIN_RUN_ID].includes(m[1]!)) {
    return json([]);
  }
  if ((m = p.match(/^\/v1\/runs\/([^/]+)\/steps\/([^/]+)\/origin$/))) {
    const o = stepOrigin(m[1]!, mockStepId(m[2]!));
    return o ? json(o) : null;
  }
  if (/^\/v1\/repos\/[^/]+\/orders-api\/refused-runs$/.test(p)) return json({ refused });
  if (/^\/v1\/repos\/[^/]+\/[^/]+\/refused-runs$/.test(p)) return json({ refused: [] });
  if (/^\/v1\/repos\/[^/]+\/orders-api\/pipelines$/.test(p)) {
    return json({
      sha: "3f9a2c1e8d7b6a5f4e3d2c1b0a9f8e7d6c5b4a3f",
      pipelines: [
        { name: "deploy", manual: true, api: false },
        { name: "release", manual: true, api: false },
      ],
    });
  }
  if (/^\/v1\/repos\/[^/]+\/orders-api\/pipelines\/release\/interface$/.test(p)) {
    return json(
      {
        code: "compile_failed",
        message: "pipeline: pipeline validation failed:\n  - " + compileErrors.map((e) => e.message).join("\n  - "),
        sha: "3f9a2c1e8d7b6a5f4e3d2c1b0a9f8e7d6c5b4a3f",
        errors: compileErrors,
      },
      { status: 400 },
    );
  }
  return null;
}

/** Summaries of the fixture Runs, for the orders-api Runs list. */
export const libraryRunSummaries = [
  { id: LIB_RUN_ID, status: "running", run_number: 421, created_at: ago(6 * min), duration_ms: 0, deploy: false, pipeline: "deploy", trigger_kind: "push", trigger_title: "Bump chart to 1.8.2", actor: "r.okafor", sha: "3f9a2c1e8d7b", git_ref: "refs/heads/main" },
  { id: YANK_RUN_ID, status: "failed", run_number: 96, created_at: ago(15 * min), duration_ms: 5 * min, deploy: false, pipeline: "deploy", trigger_kind: "push", trigger_title: "Pin the payments chart", actor: "j.lee", sha: "8d20f4a1c3e5", git_ref: "refs/heads/main" },
];
