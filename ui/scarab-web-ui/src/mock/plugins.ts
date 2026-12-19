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
  min,
} from "./base";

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
    deleted_connections: [],
    open_waits_on_deleted_connections: [],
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
      endpoint_operations: group([], [], []),
      ui: group([], [], ["step_panel"]),
      links: group([], [], ["dashboard"]),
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
// and the variables it sets in the Step.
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
const awsManifest: PluginManifestDto = {
  plugin: "aws",
  image: AWS_REPO,
  capabilities: ["use_connection", "provide_step_credentials"],
  connections: [{ name: "rolesanywhere", auth_schemes: ["none"], multiple: false, read_rules: [] }],
  config_keys: [],
  gates: [],
  endpoint_operations: [],
  step_credential: [
    ...awsSettings.map(
      (r) => `setting ${r.name}${r.optional ? " (optional)" : ""} matches ${JSON.stringify(r.pattern)}`,
    ),
    'exchange create_session: POST /sessions on connection rolesanywhere; header authorization = pattern "AWS4-X509-ECDSA-SHA256 Credential=[0-9]+/[0-9]{8}/[a-z0-9-]+/rolesanywhere/aws4_request, SignedHeaders=[a-z0-9;-]+, Signature=[0-9a-f]+"; header content-type = "application/json"; header x-amz-date = pattern "[0-9]{8}T[0-9]{6}Z"; header x-amz-x509 = the issued certificate; body "profileArn" = setting profile_arn; body "roleArn" = setting role_arn; body "trustAnchorArn" = setting trust_anchor_arn',
    "env AWS_CONTAINER_CREDENTIALS_FULL_URI = the credential server's address",
    "env AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE = the credential server's token file",
    "env AWS_REGION = setting region",
  ],
  step_credential_plugin_chosen: [
    "exchange create_session: header authorization",
    "exchange create_session: header x-amz-date",
  ],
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
export const pluginConnections: Record<string, PluginConnectionDto[]> = {
  argocd: [
    pluginConnection("argocd", { multiple: true }, [
      {
        name: "qa",
        base_url: "https://argocd.qa.acme.example",
        auth_scheme: "bearer",
        credential_set: true,
        ca_pem: null,
        insecure_http: false,
        updated_by: "j.lee",
        updated_at: ago(3 * 24 * 60 * min),
        last_call_at: ago(2 * 60 * min),
      },
    ]),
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
      base_url: "https://rolesanywhere.us-east-1.amazonaws.com",
      auth_scheme: "none",
      credential_set: false,
    }),
  ],
};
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
export const pluginLinks: Record<string, PluginLinkDto[]> = {
  argocd: [pluginLink("dashboard", "https://argocd.acme.example")],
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
    const base = { request_id: req, slot: "argocd", connection: "default", method: "GET", started_at: started };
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
  return { argocd: rows.reverse(), "argocd-us": [] };
})();

/** `GET /v1/orgs/{org}/cloud-identities/plugins`: each installation that
 *  provides step credentials, with its state and settings. It serves only
 *  with its passthrough slot (the one whose schemes allow `none`) bound with
 *  no credential. */
export function cloudIdentityPlugins() {
  const passthrough = (p: PluginInstallationDto) => {
    const slot = p.manifest.connections.find((c) => c.auth_schemes.includes("none"))?.name;
    return (pluginConnections[p.name] ?? []).some((c) => c.slot === slot && c.auth_scheme === "none");
  };
  return plugins
    .filter((p) => p.manifest.capabilities.includes("provide_step_credentials"))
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
