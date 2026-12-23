// Plugins in the mock: the Argo CD installation, its manifest and upgrade,
// its connections, its link slots and its broker journal.
import {
  type BrokerJournalEntryDto,
  type FetchedPluginManifestDto,
  type FetchedPluginUpgradeDto,
  type PluginConnectionDto,
  type PluginInstallationDto,
  type PluginLinkDto,
  type PluginManifestDto,
  type PluginSlotConnectionDto,
  ago,
  json,
  min,
  now,
} from "./base";
import type { components } from "../api/schema";
import type { PluginFrameDto } from "../api/pluginFrames";

// ── Plugins — Settings › Plugins. `argocd` is running; `argocd-us` is
// killed; `argocd-staging` is held by a failed isolation probe. Each has a
// manage page at /orgs/acme/settings/plugins/<id>/manage. Writes echo a
// record and persist nothing, except an install and an upgrade, kept until
// the page reloads. `argocd-us` was installed before sources were recorded.
// An upgrade-fetch of `argocd-staging` reads a wider manifest (a read rule
// and a gate added); of any other installation, a narrower one (the version
// rule removed). Either needs a passkey with an image other than the
// installed one; only the narrower one on the installed image, read from
// the recorded repository and file at any commit, needs none. A source in
// another repository or file needs a passkey.
const ARGOCD_REPO = "ghcr.io/thulasi-ram/scarab-plugin-argocd";
const argocdManifest: PluginManifestDto = {
  plugin: "argocd",
  image: ARGOCD_REPO,
  capabilities: ["use_connection", "resolve_gates", "contribute_ui"],
  connections: [
    {
      name: "argocd",
      auth_schemes: ["bearer"],
      multiple: true,
      read_rules: [
        { method: "GET", path: "/api/version", query: [] },
        { method: "GET", path: "/api/v1/applications", query: ["projects", "selector", "appNamespace"] },
        { method: "GET", path: "/api/v1/applications/*", query: ["appNamespace", "project"] },
        { method: "GET", path: "/api/v1/applications/*/managed-resources", query: ["appNamespace", "project"] },
        {
          method: "GET",
          path: "/api/v1/stream/applications",
          query: ["resourceVersion", "appNamespace", "projects", "name", "selector"],
        },
      ],
    },
  ],
  config_keys: ["OWNER_ANNOTATION"],
  gates: [
    {
      name: "wait-live",
      description:
        "Pass when Argo CD reports the Application synced, healthy and serving the given image; fail when Argo CD has given up on its sync.",
      inputs: [
        { name: "app", type: "string", required: true },
        { name: "image", type: "string", required: true },
      ],
      outputs: [{ name: "revision", type: "string", required: true }],
    },
  ],
  endpoints: [],
  endpoint_operations: [],
  step_credential: [],
  step_credential_plugin_chosen: [],
  ui: [{ point: "step_panel", tier: "framed", entry: "step.html", height: 300 }],
  links: [
    {
      name: "dashboard",
      description: "The Application in Argo CD",
      prefill_from_connection: "argocd",
    },
    {
      name: "argocd-ui",
      description: "The Application in the Argo CD of the connection the step chose",
      per_connection_of: "argocd",
    },
  ],
};
const ARGOCD_MANIFEST_SHA = "b7e3".padEnd(64, "9");
export const ARGOCD_SOURCE_PATH = "github.com/acme/scarab-plugin-argocd//manifest.json";
// What an upgrade-fetch of `name` reads (see above), with its diff against
// the installed manifest.
const ruleText = (r: { method: string; path: string; query: string[] }) =>
  `argocd: ${r.method} ${r.path}${r.query.length ? ` ?${r.query.join("&")}` : ""}`;
export const fetchedPluginUpgrade = (
  installed: PluginInstallationDto,
  source: string,
  connection: string | null,
  image: string | null,
): FetchedPluginUpgradeDto => {
  const wider = installed.name === "argocd-staging";
  const rules = argocdManifest.connections[0]!.read_rules;
  const added = wider ? [{ method: "GET", path: "/api/v1/account", query: [] }] : [];
  const kept = wider ? rules : rules.filter((r) => r.path !== "/api/version");
  const manifest: PluginManifestDto = {
    ...argocdManifest,
    connections: [{ ...argocdManifest.connections[0]!, read_rules: [...kept, ...added] }],
    gates: wider
      ? [...argocdManifest.gates, { ...argocdManifest.gates[0]!, name: "wait-synced", description: "Pass when the Application is synced." }]
      : argocdManifest.gates,
  };
  const group = (a: string[], r: string[], u: string[]) => ({ added: a, removed: r, unchanged: u });
  return {
    source,
    connection,
    content: JSON.stringify(manifest, null, 2) + "\n",
    manifest,
    manifest_sha256: (wider ? "c4d1" : "a9f0").padEnd(64, "7"),
    current_manifest_sha256: installed.manifest_sha256,
    current_image: installed.image,
    // A commit that starts `de1e7e` reads a manifest that drops the `qa`
    // connection's auth scheme: the upgrade deletes it, and lists the open
    // wait that chose it.
    ...(/@de1e7e/.test(source)
      ? {
          deleted_connections: ["argocd/qa"],
          open_waits_on_deleted_connections: pluginOpenWaits(installed.name).filter((w) => w.connections.argocd === "qa"),
        }
      : { deleted_connections: [], open_waits_on_deleted_connections: [] }),
    addresses_without_endpoint: [],
    diff: {
      capabilities: group([], [], [...argocdManifest.capabilities]),
      connections: group([], [], ["argocd"]),
      multiple: group([], [], ["argocd"]),
      auth_schemes: group([], [], ["argocd: bearer"]),
      read_rules: group(
        added.map(ruleText),
        wider ? [] : rules.filter((r) => r.path === "/api/version").map(ruleText),
        kept.map(ruleText),
      ),
      config_keys: group([], [], [...argocdManifest.config_keys]),
      gates: group(wider ? ["wait-synced"] : [], [], ["wait-live"]),
      image: group([], [], [ARGOCD_REPO]),
      minimum_scarab_version: group([], [], []),
      endpoint_operations: group([], [], []),
      ui: group([], [], ["step_panel"]),
      links: group([], [], ["argocd-ui", "dashboard"]),
      step_credential: group([], [], []),
      links_changed: [],
      new_endpoint_operations: [],
      endpoint_operations_changed: [],
      gates_changed: [],
      ui_changed: [],
    },
    ...(() => {
      const reasons = [
        ...(wider ? ["adds read rule `argocd: GET /api/v1/account`", "adds gate `wait-synced`"] : []),
        ...(image && image !== installed.image
          ? [`runs new code: image \`${image}\` instead of \`${installed.image}\``]
          : []),
      ];
      // Where a manifest comes from is its source less the commit.
      const origin = (s: string | null | undefined) => (s ? s.slice(0, s.lastIndexOf("@")) : null);
      const recorded = (v: string | null | undefined) => v || "(none recorded)";
      if (reasons.length === 0) {
        const was = installed.source;
        if (!origin(was) || origin(was) !== origin(source)) {
          reasons.push(`manifest_source = ${source}`, `was manifest_source = ${recorded(was)}`);
        }
        if ((installed.source_connection ?? null) !== connection) {
          reasons.push(
            `manifest_connection = ${recorded(connection)}`,
            `was manifest_connection = ${recorded(installed.source_connection)}`,
          );
        }
      }
      return { step_up_reasons: reasons, needs_step_up: reasons.length > 0 };
    })(),
  };
};
// What `POST …/plugin-fetch` returns for any source: the Argo CD manifest,
// and the org's two installations of it (one approved with an older
// manifest).
export const fetchedArgocdManifest = (source: string): FetchedPluginManifestDto => ({
  source: source || "github.com/acme/scarab-plugin-argocd//plugin.json@6e1d0c9b8a7f6e5d4c3b2a1f0e9d8c7b6a5f4e3d",
  content: JSON.stringify(argocdManifest, null, 2) + "\n",
  manifest: argocdManifest,
  manifest_sha256: ARGOCD_MANIFEST_SHA,
  installed: [
    { name: "argocd", image: `${ARGOCD_REPO}@sha256:${"4f2a1c9e7b3d".padEnd(64, "0")}`, manifest_sha256: ARGOCD_MANIFEST_SHA },
    { name: "argocd-us", image: `${ARGOCD_REPO}@sha256:${"d81e6b02c4aa".padEnd(64, "0")}`, manifest_sha256: "91c0".padEnd(64, "2") },
  ],
});
export const pluginInstallation = (
  name: string,
  digest: string,
  o: Partial<PluginInstallationDto>,
): PluginInstallationDto => ({
  id: name === "argocd" ? "4f2a1c9e7b" : "9c0d33a1e5",
  org: "acme",
  name,
  plugin: "argocd",
  principal: `plugin:${name}`,
  image: `${ARGOCD_REPO}@sha256:${digest.padEnd(64, "0")}`,
  manifest_sha256: ARGOCD_MANIFEST_SHA,
  source: `${ARGOCD_SOURCE_PATH}@6e1d0c9b8a7f6e5d4c3b2a1f0e9d8c7b6a5f4e3d`,
  source_connection: null,
  config: {},
  state: "enabled",
  runtime_status: "running",
  runtime_message: "",
  probe_passed_at: ago(6 * 60 * min),
  approved_by: "a.kim",
  approved_at: ago(12 * 24 * 60 * min),
  killed_at: null,
  killed_by: null,
  manifest: argocdManifest,
  storage: null,
  ...o,
});
// `aws` serves certificate cloud identities: its manifest declares the
// settings an identity holds, the one request it may send Roles Anywhere,
// the host template those requests go to, and the variables it sets in the
// Step.
const AWS_REPO = "ghcr.io/scarab-ci/plugin-aws";
// The settings an `aws` identity holds: the manifest's `setting` lines, and
// what the plugins read for the identity form answers.
const awsSettings = [
  { name: "profile_arn", optional: false, pattern: "arn:aws:rolesanywhere:[a-z0-9-]+:[0-9]{12}:profile/[0-9a-f-]{36}" },
  { name: "region", optional: false, pattern: "[a-z]{2}(-[a-z]+)+-[0-9]" },
  { name: "role_arn", optional: false, pattern: "arn:aws:iam::[0-9]{12}:role/[A-Za-z0-9+=,.@_/-]{1,512}" },
  {
    name: "trust_anchor_arn",
    optional: false,
    pattern: "arn:aws:rolesanywhere:[a-z0-9-]+:[0-9]{12}:trust-anchor/[0-9a-f-]{36}",
  },
];
/** The host the `aws` manifest declares, as a base URL. */
const AWS_BASE_URL_TEMPLATE = "https://rolesanywhere.{region}.amazonaws.com";
const awsManifest: PluginManifestDto = {
  plugin: "aws",
  image: AWS_REPO,
  capabilities: ["use_connection", "provide_step_credentials"],
  connections: [{ name: "rolesanywhere", auth_schemes: ["none"], multiple: false, read_rules: [] }],
  config_keys: [],
  gates: [],
  endpoints: [],
  endpoint_operations: [],
  step_credential: [
    ...awsSettings.map(
      (r) => `setting ${r.name}${r.optional ? " (optional)" : ""} matches ${JSON.stringify(r.pattern)}`,
    ),
    `exchange host = ${AWS_BASE_URL_TEMPLATE}, {region} = setting region (one DNS label)`,
    'exchange create_session: POST /sessions on connection rolesanywhere; header authorization = pattern "AWS4-X509-ECDSA-SHA256 Credential=[0-9]+/[0-9]{8}/[a-z0-9-]+/rolesanywhere/aws4_request, SignedHeaders=[a-z0-9;-]+, Signature=[0-9a-f]+"; header content-type = "application/json"; header x-amz-date = pattern "[0-9]{8}T[0-9]{6}Z"; header x-amz-x509 = the issued certificate; body "profileArn" = setting profile_arn; body "roleArn" = setting role_arn; body "trustAnchorArn" = setting trust_anchor_arn',
    "env AWS_CONTAINER_CREDENTIALS_FULL_URI = the credential server's address",
    "env AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE = the credential server's token file",
  ],
  step_credential_plugin_chosen: [
    "exchange create_session: header authorization",
    "exchange create_session: header x-amz-date",
  ],
  ui: [],
  links: [],
};
// `mcp-2` registers an endpoint that apps connect to; its readable address is
// still free (see "Readable addresses" below).
const MCP_REPO = "ghcr.io/scarab-ci/plugin-mcp";
const mcpManifest: PluginManifestDto = {
  plugin: "mcp",
  image: MCP_REPO,
  capabilities: [],
  connections: [],
  config_keys: [],
  gates: [],
  trust_tier: "trusted_service",
  endpoints: ["mcp"],
  endpoint_operations: [
    'mcp/get_run: POST {"method":"tools/call","params":{"name":"get_run"}}; may run.read; writes 0',
    'mcp/rerun_step: POST {"method":"tools/call","params":{"name":"rerun_step"}}; may step.rerun; writes 1',
  ],
  step_credential: [],
  step_credential_plugin_chosen: [],
  ui: [],
  links: [],
};
export const plugins: PluginInstallationDto[] = [
  pluginInstallation("argocd", "4f2a1c9e7b3d", {
    runtime_message: "watching 6 applications",
    storage: {
      claim: "argocd-state",
      mount_path: "/data",
      owner_annotation: "scarab.io/plugin-installation",
      owner_annotation_value: "acme/argocd",
    },
  }),
  pluginInstallation("argocd-us", "d81e6b02c4aa", {
    state: "killed",
    runtime_status: "stopped",
    runtime_message: "scaled to zero by the kill switch",
    killed_by: "j.lee",
    killed_at: ago(90 * min),
    approved_at: ago(5 * 24 * 60 * min),
    source: null,
  }),
  pluginInstallation("argocd-staging", "7b1c40e9d2f6", {
    id: "2b7e90f1c4",
    runtime_status: "probe_failed",
    runtime_message: "the isolation probe reached 10.96.0.1:443; this cluster does not enforce the plugin's NetworkPolicy",
    probe_passed_at: null,
    approved_by: "j.lee",
    approved_at: ago(2 * 60 * min),
    config: {},
  }),
  pluginInstallation("aws", "5c3e8a1f9d20", {
    id: "6d1f0a8e3b",
    plugin: "aws",
    image: `${AWS_REPO}@sha256:${"5c3e8a1f9d20".padEnd(64, "0")}`,
    manifest_sha256: "a51c".padEnd(64, "4"),
    source: `github.com/scarab-ci/plugin-aws//manifest.json@${"3b9d".padEnd(40, "1")}`,
    runtime_message: "",
    approved_at: ago(10 * 24 * 60 * min),
    manifest: awsManifest,
  }),
  pluginInstallation("mcp-2", "b20f7d6e31c8", {
    id: "e07b5a92c6",
    plugin: "mcp",
    image: `${MCP_REPO}@sha256:${"b20f7d6e31c8".padEnd(64, "0")}`,
    manifest_sha256: "c90a".padEnd(64, "6"),
    source: `github.com/scarab-ci/plugin-mcp//manifest.json@${"7e21".padEnd(40, "4")}`,
    approved_at: ago(2 * 24 * 60 * min),
    manifest: mcpManifest,
  }),
];
// Connections: `argocd` is bound over https; `argocd-us` was
// bound to an in-cluster Service over plain http (the flagged case); `aws`'s
// exchange slot is bound as passthrough, so it serves cloud identities. The
// credential itself is never part of any response.
// The slot's own fields describe its `default` connection; `connections`
// lists every connection bound in it, `default` first.
export const pluginConnection = (
  slot: string,
  o: Partial<PluginConnectionDto>,
  others: PluginSlotConnectionDto[] = [],
): PluginConnectionDto => {
  const c: PluginConnectionDto = {
    slot,
    auth_schemes: ["bearer"],
    read_rules: argocdManifest.connections[0]!.read_rules,
    configured: true,
    base_url: "https://argocd.acme.example",
    auth_scheme: "bearer",
    credential_set: true,
    ca_pem: null,
    insecure_http: false,
    updated_by: "a.kim",
    updated_at: ago(12 * 24 * 60 * min),
    multiple: false,
    connections: [],
    ...o,
  };
  const own: PluginSlotConnectionDto[] = c.configured
    ? [
        {
          name: "default",
          base_url: c.base_url ?? "",
          auth_scheme: c.auth_scheme ?? "bearer",
          credential_set: c.credential_set,
          ca_pem: c.ca_pem ?? null,
          insecure_http: c.insecure_http,
          updated_by: c.updated_by ?? "a.kim",
          updated_at: c.updated_at ?? ago(12 * 24 * 60 * min),
          last_call_at: ago(5 * min),
        },
      ]
    : [];
  return { ...c, connections: [...own, ...others] };
};
/** One named connection of a slot, as the list carries it. */
export const slotConnection = (name: string, o: Partial<PluginSlotConnectionDto> = {}): PluginSlotConnectionDto => ({
  name,
  base_url: `https://argocd.${name}.acme.example`,
  auth_scheme: "bearer",
  credential_set: true,
  ca_pem: null,
  insecure_http: false,
  updated_by: "j.lee",
  updated_at: ago(3 * 24 * 60 * min),
  last_call_at: ago(14 * min),
  suspended_at: null,
  suspended_by: null,
  ...o,
});
const MOCK_CA = "-----BEGIN CERTIFICATE-----\nMIIBmock\n-----END CERTIFICATE-----";
// `argocd`'s slot holds `default`, `staging` and `qa` (suspended, behind an
// internal CA); `argocd-staging`'s holds none yet. Writes are kept until the
// page reloads. `?connections=cap` fills `argocd`'s slot to the 32 it may
// hold, `?connections=error` makes the list answer 503,
// `?connections=loading` never answers it, and `?connections=stepup` answers
// a bind, a resume and a per-connection link with the server's passkey
// refusal, so the step-up dialog shows (the mock cannot take a passkey, so
// Cancel returns the refusal to the dialog). Without it the mock asks none.
export const pluginConnections: Record<string, PluginConnectionDto[]> = {
  argocd: [
    pluginConnection("argocd", { multiple: true }, [
      slotConnection("qa", {
        base_url: "https://argocd-qa.internal.acme.example:8443",
        ca_pem: MOCK_CA,
        last_call_at: ago(3 * 60 * min),
        suspended_at: ago(3 * 60 * min),
        suspended_by: "j.lee",
      }),
      slotConnection("staging"),
    ]),
  ],
  "argocd-staging": [
    pluginConnection("argocd", { multiple: true, configured: false, base_url: null, auth_scheme: null, credential_set: false }),
  ],
  "argocd-us": [
    pluginConnection("argocd", {
      base_url: "http://argocd-server.argocd.svc:80",
      insecure_http: true,
      updated_by: "j.lee",
    }),
  ],
  aws: [
    pluginConnection("rolesanywhere", {
      auth_schemes: ["none"],
      read_rules: [],
      base_url: AWS_BASE_URL_TEMPLATE,
      base_url_template: AWS_BASE_URL_TEMPLATE,
      auth_scheme: "none",
      credential_set: false,
    }),
  ],
};
export type ConnectionScene = "default" | "cap" | "error" | "loading" | "stepup";
let connectionScene: ConnectionScene = "default";
/** Pick the Connections section's state from `?connections=`. */
export function setConnectionScene(name: string | null): void {
  connectionScene = (["cap", "error", "loading", "stepup"] as const).find((s) => s === name) ?? "default";
  if (connectionScene === "cap") {
    const slot = pluginConnections.argocd![0]!;
    for (let i = 1; slot.connections.length < 32; i++) {
      slot.connections.push(
        slotConnection(`preview-${String(i).padStart(2, "0")}`, {
          base_url: `https://argocd-preview-${String(i).padStart(2, "0")}.preview.acme.example`,
          last_call_at: ago((i % 9) * 60 * min + 30 * min),
        }),
      );
    }
  }
}
// Open waits of each installation's gates, and the connection each chose.
// `argocd`: three chose `default`, two `staging`, one `qa`, so removing
// `staging` is refused.
type OpenWait = {
  run_id: string;
  project: string;
  step: string;
  waiting_since: number;
  connections: Record<string, string>;
};
const argocdWaits: OpenWait[] = [
  { run_id: "0f3a9c41e7a2d6b8", project: "payments", step: "live-prod", waiting_since: ago(4 * min), connections: { argocd: "default" } },
  { run_id: "2d9e48b0c1f37a55", project: "ledger", step: "live-prod", waiting_since: ago(12 * min), connections: { argocd: "default" } },
  { run_id: "4be2c90d7a1e3f60", project: "payments", step: "live-qa", waiting_since: ago(185 * min), connections: { argocd: "qa" } },
  { run_id: "9c41e7a2b85d0f13", project: "payments", step: "live-staging", waiting_since: ago(25 * min), connections: { argocd: "staging" } },
  { run_id: "c5f1e2a9d47b3c08", project: "search", step: "live-prod", waiting_since: ago(40 * min), connections: { argocd: "default" } },
  { run_id: "e07b5d1f62a94c3e", project: "payments", step: "live-staging", waiting_since: ago(70 * min), connections: { argocd: "staging" } },
];
export function pluginOpenWaits(name: string): OpenWait[] {
  return name === "argocd" ? argocdWaits : [];
}
// Link slots: `argocd`'s `dashboard` is bound; `argocd-us`'s was never set,
// so its form offers the `argocd` connection's base URL. A cleared slot
// keeps its last base URL (`last`).
export const pluginLink = (slot: string, base_url: string | null, last: string | null = null): PluginLinkDto => ({
  slot,
  description: "The Application in Argo CD",
  prefill_from_connection: "argocd",
  binding: base_url ? { base_url, updated_by: "a.kim", updated_at: ago(3 * 24 * 60 * min) } : null,
  last_base_url: base_url ? null : last,
  connections: [],
});
// `argocd-ui` is set once per connection of `argocd`: for `default` and
// `staging`; `qa` had one, since cleared.
export const linkBinding = (base_url: string) => ({ base_url, updated_by: "a.kim", updated_at: ago(3 * 24 * 60 * min) });
export const perConnectionLink = (
  connections: PluginLinkDto["connections"],
): PluginLinkDto => ({
  slot: "argocd-ui",
  description: "The Application in the Argo CD of the connection the step chose",
  prefill_from_connection: null,
  per_connection_of: "argocd",
  binding: connections.find((c) => c.connection === "default")?.binding ?? null,
  last_base_url: null,
  connections,
});
export const pluginLinks: Record<string, PluginLinkDto[]> = {
  argocd: [
    perConnectionLink([
      { connection: "default", binding: linkBinding("https://argocd.acme.example") },
      { connection: "qa", binding: null, last_base_url: "https://argocd-qa.old.acme.example" },
      { connection: "staging", binding: linkBinding("https://argocd.staging.acme.example") },
    ]),
    pluginLink("dashboard", "https://argocd.acme.example"),
  ],
  "argocd-us": [pluginLink("dashboard", null)],
};
// Broker journal: `argocd`'s last few hours, newest first —
// application reads (a `head` and an `end` row each), a watch stream cut by a
// re-bind, and refusals: a query key no rule lists and a path no rule admits.
// Enough rows for a second page. `argocd-us` has recorded nothing.
export const brokerJournal: Record<string, BrokerJournalEntryDto[]> = (() => {
  const rows: BrokerJournalEntryDto[] = [];
  let id = 4100;
  const apps = ["checkout", "payments", "search", "ledger"];
  // Oldest first; reversed at the end.
  for (let i = 0; i < 70; i++) {
    const started = ago((6 * 60 - i * 5) * min);
    const req = `5c1e${(1000 + i).toString(16)}-7a2b-4c1d-9e3f-0b4a2d6c8e1f`;
    const connection = i % 5 === 1 ? "staging" : i % 7 === 3 && i < 30 ? "qa" : "default";
    const base = { request_id: req, slot: "argocd", connection, method: "GET", started_at: started };
    if (i % 17 === 5) {
      rows.push({
        ...base,
        id: id++,
        phase: "refused",
        path: "/api/v1/applications",
        upstream_path: null,
        query_keys: ["projects", "refresh"],
        rule: null,
        status: 403,
        bytes: null,
        duration_ms: 0,
        denied_reason: "query",
      });
      continue;
    }
    if (i % 23 === 11) {
      rows.push({
        ...base,
        id: id++,
        phase: "refused",
        path: "/api/v1/session",
        upstream_path: null,
        query_keys: [],
        rule: null,
        status: 403,
        bytes: null,
        duration_ms: 0,
        denied_reason: "no read rule",
      });
      continue;
    }
    const stream = i === 40;
    const app = apps[i % apps.length]!;
    const path = stream ? "/api/v1/stream/applications" : `/api/v1/applications/${app}`;
    const rule = stream ? "GET /api/v1/stream/applications" : "GET /api/v1/applications/*";
    const query_keys = stream ? ["projects", "resourceVersion"] : ["appNamespace"];
    const forwarded = { ...base, path, upstream_path: path, query_keys, rule, status: 200 };
    rows.push({ ...forwarded, id: id++, phase: "head", bytes: null, duration_ms: 40 + (i % 9) * 7, denied_reason: null });
    rows.push({
      ...forwarded,
      id: id++,
      phase: "end",
      bytes: stream ? 186_412 : 3_100 + (i % 13) * 517,
      duration_ms: stream ? 47 * min : 55 + (i % 9) * 9,
      denied_reason: stream ? "cut: the connection was re-bound" : null,
    });
  }
  // Since `qa` was suspended: its calls refused, and the stream it had open
  // cut.
  const qa = { slot: "argocd", connection: "qa", method: "GET", upstream_path: null, rule: null, bytes: null };
  rows.push({
    ...qa,
    id: id++,
    request_id: "6a2f0c11-7a2b-4c1d-9e3f-0b4a2d6c8e1f",
    phase: "end",
    started_at: ago(3 * 60 * min + 2 * min),
    path: "/api/v1/stream/applications",
    upstream_path: "/api/v1/stream/applications",
    query_keys: ["projects"],
    rule: "GET /api/v1/stream/applications",
    status: 200,
    bytes: 52_118,
    duration_ms: 2 * min,
    denied_reason: "cut: suspended",
  });
  for (const [n, at] of [[0, 3 * 60 - 20], [1, 50], [2, 12]] as const) {
    rows.push({
      ...qa,
      id: id++,
      request_id: `6a2f0c2${n}-7a2b-4c1d-9e3f-0b4a2d6c8e1f`,
      phase: "refused",
      started_at: ago(at * min),
      path: "/api/v1/applications/payments",
      query_keys: ["appNamespace"],
      status: 403,
      duration_ms: 0,
      denied_reason: "suspended",
    });
  }
  // Ids follow time, as on the server, so `before` pages them.
  rows.sort((x, y) => x.started_at - y.started_at || x.id - y.id);
  rows.forEach((r, n) => (r.id = 4100 + n));
  return { argocd: rows.reverse(), "argocd-us": [] };
})();

/** `GET /v1/orgs/{org}/cloud-identities/plugins`: each installation that
 *  provides step credentials, with its state and settings. It serves only
 *  with its passthrough slot (the one whose schemes allow `none`) bound with
 *  no credential. */
export function cloudIdentityPlugins() {
  const passthrough = (p: PluginInstallationDto) => {
    const slot = p.manifest?.connections.find((c) => c.auth_schemes.includes("none"))?.name;
    return (pluginConnections[p.name] ?? []).some((c) => c.slot === slot && c.auth_scheme === "none");
  };
  return plugins
    .filter((p) => p.manifest?.capabilities.includes("provide_step_credentials"))
    .map((p) => ({
      name: p.name,
      plugin: p.plugin,
      state:
        p.state === "killed"
          ? "killed"
          : p.runtime_status === "probe_failed"
            ? "held"
            : passthrough(p)
              ? "serving"
              : "connection_not_passthrough",
      settings: p.plugin === "aws" ? awsSettings : [],
    }));
}

// ── Connection writes: bind, suspend, resume and remove a named connection,
// the open waits, and the per-connection link slots. Kept in memory until the
// page reloads. No passkey is asked here: the mock cannot take one.

const DNS1123_LABEL = /^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$/;
/** As the server stores a base URL: no trailing `/`. `null` when it is not
 *  an http(s) URL. */
const storedUrl = (raw: string) => {
  try {
    const u = new URL(raw.trim());
    return u.protocol === "https:" || u.protocol === "http:" ? u.href.replace(/\/+$/, "") : null;
  } catch {
    return null;
  }
};
/** The slot's own fields describe its `default`. */
function syncDefault(slot: PluginConnectionDto) {
  const d = slot.connections.find((c) => c.name === "default");
  Object.assign(slot, {
    configured: !!d,
    base_url: d?.base_url ?? null,
    auth_scheme: d?.auth_scheme ?? null,
    credential_set: d?.credential_set ?? false,
    ca_pem: d?.ca_pem ?? null,
    insecure_http: d?.insecure_http ?? false,
    updated_by: d?.updated_by ?? null,
    updated_at: d?.updated_at ?? null,
  });
  slot.connections.sort((a, b) => (a.name === "default" ? -1 : b.name === "default" ? 1 : a.name.localeCompare(b.name)));
}

/** `GET …/connections` under the scene `?connections=` picked. */
export function connectionList(name: string): Response {
  if (name === "argocd" && connectionScene === "error") {
    return new Response("the plugin store is unavailable", { status: 503 });
  }
  if (name === "argocd" && connectionScene === "loading") {
    // A body that never ends: the list stays loading.
    return new Response(new ReadableStream({ start() {} }), { headers: { "content-type": "application/json" } });
  }
  return json(pluginConnections[name] ?? []);
}

/** The server's `403 step_up_required` for `op`, as the step-up dialog reads
 *  it. */
export function stepUpRefusal(op: string, operation: string, mode: "action" | "window", target: string, changes: string[]) {
  return json(
    {
      code: "step_up_required",
      message: "This needs a step-up confirmation: confirm with your passkey.",
      mode,
      op,
      summary: { operation, target, changes },
      challenge: {
        id: "mock-challenge",
        public_key: {
          challenge: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
          rpId: "localhost",
          allowCredentials: [],
          userVerification: "required",
        },
        expires_at: Date.now() + 2 * min,
      },
    },
    { status: 403 },
  );
}

export function pluginConnectionRoute(p: string, method: string, body: string): Response | null {
  let m = p.match(/^\/v1\/orgs\/[^/]+\/plugins\/([^/]+)\/open-waits$/);
  if (m) return json({ waits: pluginOpenWaits(decodeURIComponent(m[1]!)), truncated: false });

  m = p.match(/^\/v1\/orgs\/[^/]+\/plugins\/([^/]+)\/slots\/([^/]+)\/connections\/([^/]+)(?:\/(suspend|resume))?$/);
  if (m) {
    const [inst, slotName, name, verb] = [m[1], m[2], m[3], m[4]].map((x) => (x ? decodeURIComponent(x) : x)) as [
      string,
      string,
      string,
      string | undefined,
    ];
    if (!plugins.some((x) => x.name === inst)) return new Response("no such installation", { status: 404 });
    const slot = (pluginConnections[inst] ?? []).find((c) => c.slot === slotName);
    if (!slot) return new Response(`the manifest declares no connection slot \`${slotName}\``, { status: 400 });
    const i = slot.connections.findIndex((c) => c.name === name);
    if (verb) {
      if (i < 0) return new Response(`no connection \`${name}\` in slot \`${slotName}\``, { status: 404 });
      // Resuming asks for a passkey (a window will do), as on the server.
      if (verb === "resume" && connectionScene === "stepup") {
        return stepUpRefusal("plugin_connection.resume", "Resume a suspended plugin connection", "window", `acme/${inst}/${slotName}/${name}`, []);
      }
      const c = slot.connections[i]!;
      slot.connections[i] =
        verb === "suspend"
          ? { ...c, suspended_at: c.suspended_at ?? Date.now(), suspended_by: c.suspended_by ?? "a.kim" }
          : { ...c, suspended_at: null, suspended_by: null };
      return json(slot.connections[i]);
    }
    if (method === "DELETE") {
      if (i < 0) return new Response(`no connection \`${name}\` in slot \`${slotName}\``, { status: 404 });
      const chose = pluginOpenWaits(inst).filter((w) => (w.connections[slotName] ?? "default") === name);
      if (chose.length > 0) {
        return json(
          {
            code: "connection_chosen_by_open_waits",
            message:
              `connection \`${name}\` of slot \`${slotName}\` is the chosen connection of open waits: ` +
              `${chose.map((w) => `Run \`${w.run_id}\` step \`${w.step}\``).join(", ")}; remove it once they end, or reject them first`,
          },
          { status: 409 },
        );
      }
      slot.connections.splice(i, 1);
      syncDefault(slot);
      return new Response(null, { status: 204 });
    }
    // PUT: bind it, replacing any binding of that name.
    if (!DNS1123_LABEL.test(name)) return new Response(`\`${name}\` is not a DNS-1123 label`, { status: 400 });
    if (!slot.multiple && name !== "default") {
      return new Response(`slot \`${slotName}\` holds only \`default\``, { status: 400 });
    }
    if (i < 0 && slot.connections.length >= 32) {
      return new Response(`slot \`${slotName}\` already holds 32 connections, the most it may`, { status: 409 });
    }
    const req = JSON.parse(body || "{}") as { base_url?: string; credential?: string | null; ca_pem?: string | null };
    const asked = (req.base_url ?? "").trim().replace(/\/+$/, "");
    // A passthrough slot takes its host template as it is, and no other URL
    // with a placeholder.
    const base = asked === slot.base_url_template ? asked : storedUrl(asked);
    if (!base) return new Response("base_url must be an http or https URL", { status: 400 });
    if (slot.auth_schemes.includes("none") && base !== slot.base_url_template && /[{}]|%7[bd]/i.test(base)) {
      return new Response("base_url holds a placeholder but is not the host the plugin's manifest declares", { status: 400 });
    }
    // Every bind asks for its own passkey, as on the server; the credential
    // is not in the summary.
    if (connectionScene === "stepup") {
      return stepUpRefusal("plugin_connection.put", "Set a plugin connection", "action", `acme/${inst}/${slotName}/${name}`, [
        `base_url = ${base}`,
        `base_url host = ${base.replace(/^https?:\/\//, "").replace(/[:/].*$/, "")}`,
        "credential = (hidden)",
      ]);
    }
    const passthrough = slot.auth_schemes.includes("none");
    const was = i >= 0 ? slot.connections[i] : undefined;
    const bound = slotConnection(name, {
      base_url: base,
      auth_scheme: passthrough ? "none" : "bearer",
      credential_set: !passthrough,
      ca_pem: req.ca_pem ?? null,
      insecure_http: base.startsWith("http://"),
      updated_by: "a.kim",
      updated_at: Date.now(),
      last_call_at: was?.last_call_at ?? null,
      suspended_at: was?.suspended_at ?? null,
      suspended_by: was?.suspended_by ?? null,
    });
    if (i >= 0) slot.connections[i] = bound;
    else slot.connections.push(bound);
    syncDefault(slot);
    return json(bound);
  }

  m = p.match(/^\/v1\/orgs\/[^/]+\/plugins\/([^/]+)\/links\/([^/]+)\/connections\/([^/]+)$/);
  if (m) {
    const [inst, slotName, name] = [m[1]!, m[2]!, m[3]!].map(decodeURIComponent) as [string, string, string];
    const link = (pluginLinks[inst] ?? []).find((l) => l.slot === slotName && l.per_connection_of);
    if (!link) return new Response(`no link slot \`${slotName}\` set per connection`, { status: 404 });
    const at = link.connections.findIndex((c) => c.connection === name);
    const had = at >= 0 ? link.connections[at]! : null;
    let next: PluginLinkDto["connections"][number];
    if (method === "DELETE") {
      if (!had?.binding) {
        return json(
          { code: "link_not_set", message: `link slot \`${slotName}\` has no base URL for \`${name}\`` },
          { status: 404 },
        );
      }
      next = { connection: name, binding: null, last_base_url: had.binding.base_url };
    } else {
      const base = storedUrl((JSON.parse(body || "{}") as { base_url?: string }).base_url ?? "");
      if (!base) return new Response("base_url must be an http or https URL", { status: 400 });
      // A base URL other than the one it has, or had last, asks for a
      // passkey, as on the server.
      const was = had?.binding?.base_url ?? had?.last_base_url;
      if (connectionScene === "stepup" && (!was || storedUrl(was) !== base)) {
        return stepUpRefusal("plugin_link.put", "Set a plugin link", "action", `acme/${inst}/${slotName}/${name}`, [
          `base_url = ${base}`,
          `base_url host = ${new URL(base).hostname}`,
        ]);
      }
      next = { connection: name, binding: linkBinding(base), last_base_url: null };
    }
    if (at >= 0) link.connections[at] = next;
    else link.connections.push(next);
    link.connections.sort((a, b) =>
      a.connection === "default" ? -1 : b.connection === "default" ? 1 : a.connection.localeCompare(b.connection),
    );
    if (name === "default") link.binding = next.binding ?? null;
    return method === "DELETE" ? new Response(null, { status: 204 }) : json(next);
  }
  return null;
}

// Plugin frames in mock mode: the plugin gate Run (libraries.ts) lists a
// frame of `argocd-prod`, and the mint answers with a page the Vite dev server
// serves from `mock-frames/` (vite.config.ts, mock mode only). Pick which
// frames the Run lists with `?frames=`:
//
//   /acme/edge-gateway/runs/<PLUGIN>               a frame below the `live` gate's pane
//   /acme/edge-gateway/runs/<PLUGIN>?frames=run    a frame below the step graph
//   /acme/edge-gateway/runs/<PLUGIN>?frames=both   both
//   /acme/edge-gateway/runs/<PLUGIN>?frames=none   none
//
// The mint hands out one bound link slot, `dashboard`, under the mock Argo
// CD's address. A Playwright spec can point the mint at another page, bind
// other link slots, shorten the token's life, refuse the mint, or make the
// first token one the frame's data route refuses, by setting
// `window.__scarabMockFrame` before the app boots:
// `{ entry, links, expiresInMs, refuse: {status, code?}, refuseFirstToken }`.
// The mock counts the sessions it mints in `window.__scarabMockFrameMints`.

/** The mock's `argocd-prod` installation, the releaser of the plugin gate. */
export const MOCK_FRAME_INSTALLATION = "5c3e8a1d07";
const NAME = "argocd-prod";

type MockFrameKnobs = {
  entry?: string;
  /** The bound link slots: slot name to base URL. */
  links?: Record<string, string>;
  expiresInMs?: number;
  /** Refuse every mint with this status, and `code` in a JSON body. */
  refuse?: { status: number; code?: string };
  /** Give out a first token the mock data route refuses (401). */
  refuseFirstToken?: boolean;
};
const knobs = (): MockFrameKnobs =>
  (window as unknown as { __scarabMockFrame?: MockFrameKnobs }).__scarabMockFrame ?? {};

/** The frames the plugin gate Run lists, by the page's `?frames=`. A killed
 *  installation lists none, as the server does. */
export function mockPluginFrames(killed: boolean): PluginFrameDto[] {
  if (killed) return [];
  const which = new URLSearchParams(window.location.search).get("frames") ?? "step";
  const step: PluginFrameDto = {
    installation_id: MOCK_FRAME_INSTALLATION,
    installation_name: NAME,
    point: "step_panel",
    step: "live",
    height: 300,
  };
  const run: PluginFrameDto = {
    installation_id: MOCK_FRAME_INSTALLATION,
    installation_name: NAME,
    point: "run_panel",
    height: 120,
  };
  return which === "none" ? [] : which === "run" ? [run] : which === "both" ? [step, run] : [step];
}

let minted = 0;

/** `POST /v1/runs/{run}/plugin-frames` for `runId`, or `null` for any other
 *  request. */
export function pluginFrameRoute(
  p: string,
  method: string,
  body: string,
  runId: string,
  json: (body: unknown, init?: ResponseInit) => Response,
): Response | null {
  if (method !== "POST" || p !== `/v1/runs/${runId}/plugin-frames`) return null;
  let req: { installation_id?: string; point?: string };
  try {
    req = JSON.parse(body) as typeof req;
  } catch {
    return new Response("the body is not JSON", { status: 400 });
  }
  if (req.installation_id !== MOCK_FRAME_INSTALLATION) {
    return new Response("no such installation in this org", { status: 404 });
  }
  const k = knobs();
  if (k.refuse) {
    const { status, code } = k.refuse;
    return code ? json({ code, message: `refused: ${code}` }, { status }) : new Response("refused", { status });
  }
  const entry = k.entry ?? (req.point === "run_panel" ? "run.html" : "step.html");
  minted += 1;
  (window as unknown as { __scarabMockFrameMints?: number }).__scarabMockFrameMints = minted;
  return json({
    frame_url: `${window.location.origin}/v1/plugin-frames/${MOCK_FRAME_INSTALLATION}/${entry}`,
    // The mock data route (mock-frames/serve.ts) takes `mock-token-<n>` only.
    token: k.refuseFirstToken && minted === 1 ? "refused-token-1" : `mock-token-${minted}`,
    expires_at: Date.now() + (k.expiresInMs ?? 10 * 60_000),
    links: k.links ?? { dashboard: "https://argocd.acme.example" },
  });
}

// ── Readable addresses ─────────────────────────────────────────────────────
// The readable addresses of `acme`'s plugin endpoints, and the consent page
// of an app that connects through one. `mcp` is free: the plugin of that name
// was removed, and `mcp-2` was installed since. Writes are kept until the
// page reloads.
type AddressDto = components["schemas"]["PluginEndpointAddressDto"];

const PREFIX = "https://scarab.example.com/v1/plugins/acme/";

const addresses: AddressDto[] = [
  {
    label: "mcp",
    url: `${PREFIX}mcp`,
    installation_id: "9c41d07ae2",
    installation_name: "mcp",
    endpoint_path: "mcp",
    version: 2,
    set_by: "a.kim",
    set_at: ago(40 * 24 * 60 * min),
    ended_at: ago(3 * 24 * 60 * min),
    people: 12,
  },
];

/** With `?addresses=stepup`, a change asks for a passkey, as on the server. */
const asksPasskey =
  typeof window !== "undefined" && new URLSearchParams(window.location.search).get("addresses") === "stepup";

const registering = (id: string, path: string): PluginInstallationDto | undefined =>
  plugins.find((p) => p.id === id && p.manifest?.endpoints.includes(path));

const refuse = (status: number, why: string) => new Response(why, { status });

function changeAddress(label: string, stop: boolean, body: string): Response {
  const req = JSON.parse(body || "{}") as { installation_id?: string; endpoint_path?: string; version?: number };
  const i = addresses.findIndex((a) => a.label === label);
  const was = addresses[i];
  if ((was?.version ?? 0) !== req.version) return refuse(409, "the address changed since it was listed");
  if (asksPasskey) {
    return stop
      ? stepUpRefusal("plugin_address.stop", "Stop using a plugin's readable address", "action", `${PREFIX}${label}`, [])
      : stepUpRefusal("plugin_address.set", "Point a readable address at a plugin", "action", `${PREFIX}${label}`, []);
  }
  if (stop) {
    if (!was) return refuse(404, "not found");
    addresses[i] = { ...was, version: was.version + 1, ended_at: Date.now() };
    return json(addresses[i]);
  }
  const at = registering(req.installation_id ?? "", req.endpoint_path ?? "");
  if (!at) return refuse(404, "not found");
  const made: AddressDto = {
    label,
    url: `${PREFIX}${label}`,
    installation_id: at.id,
    installation_name: at.name,
    endpoint_path: req.endpoint_path!,
    version: (was?.version ?? 0) + 1,
    set_by: "a.kim",
    set_at: Date.now(),
    people: 0,
  };
  if (was) addresses[i] = made;
  else addresses.push(made);
  return json(made);
}

/** What the consent page shows for `mcp-2`'s endpoint. A request with state
 *  `moved` finds, on the first consent, that the address was pointed at
 *  `mcp-3` since the page was shown. */
let movedTo: string | null = null;
function consentRequest(resource: string) {
  return {
    client_id: "https://claude.ai/oauth/mcp-client",
    client_host: "claude.ai",
    redirect_uri: "https://claude.ai/api/mcp/auth_callback",
    org: "acme",
    installation_id: movedTo ?? "e07b5a92c6",
    installation_name: movedTo ? "mcp-3" : "mcp-2",
    plugin: "mcp",
    endpoint_path: "mcp",
    resource,
    operations: [
      { id: "run.read", label: "read Runs and Steps", selected: true },
      { id: "step.logs.read", label: "read logs", selected: true },
      { id: "step.rerun", label: "rerun Steps", selected: false },
    ],
    role: "member",
  };
}

export function pluginAddressRoute(p: string, method: string, body: string): Response | null {
  if (/^\/v1\/orgs\/[^/]+\/plugin-addresses$/.test(p)) return json({ url_prefix: PREFIX, addresses });
  const one = p.match(/^\/v1\/orgs\/[^/]+\/plugin-addresses\/([^/]+?)(\/stop)?$/);
  if (one) return changeAddress(decodeURIComponent(one[1]!), one[2] !== undefined, body);
  if (method !== "POST") return null;
  if (p === "/v1/oauth/authorization-requests") {
    return json(consentRequest((JSON.parse(body) as { resource: string }).resource));
  }
  if (p === "/v1/oauth/consent") {
    const req = JSON.parse(body) as { redirect_uri: string; state?: string; installation_id: string };
    if (req.state === "moved" && !movedTo) movedTo = "51d8c3f0b7";
    if (req.installation_id !== (movedTo ?? "e07b5a92c6")) {
      return refuse(409, "this address points at another plugin now; check what it is and authorize again");
    }
    return json({ redirect_to: "/settings/profile?connected=claude.ai" });
  }
  return null;
}
