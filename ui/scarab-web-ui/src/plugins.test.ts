import { describe, it, expect } from "vitest";
import {
  appendJournalPage,
  pluginChips,
  pluginManageHref,
  pluginVersion,
  connectionBaseUrlError,
  formatBytes,
  journalEmptyText,
  journalEntryView,
  journalParams,
  credentialBadge,
  credentialError,
  imageError,
  ruleLabel,
  isInsecureHttp,
  passthroughBaseUrlError,
  toConnectionBody,
  installNameError,
  gateFieldLabel,
  manifestReview,
  manifestSourceError,
  runtimeBadge,
  shortDigest,
  stateBadge,
  storageClaimError,
  storageMountPathError,
  suggestedInstallName,
  toInstallBody,
  toManifestFetchBody,
  toStorageBody,
  imageRepositoryError,
  manifestImageFact,
  sourceLabel,
  toUpgradeBody,
  toUpgradeFetchBody,
  upgradeDiffCounts,
  upgradeDiffView,
  linkSlotChangeLine,
  linkClearedNotice,
  linkFieldRefill,
  linkSavedNotice,
  upgradeStepUpLine,
  imageChangesTheAnswer,
  upgradeDrops,
  linkIsSet,
  upgradeKeepsLine,
} from "./plugins";

const REPO = "ghcr.io/acme/scarab-plugin-argocd";
const DIGEST = "4f2a1c9e7b3d".padEnd(64, "0");
const IMAGE = `${REPO}@sha256:${DIGEST}`;

describe("installNameError", () => {
  it("accepts a DNS-1123 label and refuses everything else", () => {
    expect(installNameError("argocd-prod")).toBeNull();
    expect(installNameError("a".repeat(63))).toBeNull();
    expect(installNameError("")).toMatch(/required/);
    expect(installNameError("ArgoCD")).toMatch(/not a valid name/);
    expect(installNameError("-argo")).toMatch(/not a valid name/);
    expect(installNameError("argo-")).toMatch(/not a valid name/);
    expect(installNameError("a".repeat(64))).toMatch(/not a valid name/);
  });

  it("refuses a name already installed", () => {
    expect(installNameError("argocd", ["argocd"])).toMatch(/already installed/);
  });
});

const COMMIT = "6e1d0c9b8a7f6e5d4c3b2a1f0e9d8c7b6a5f4e3d";
const SOURCE = `github.com/acme/scarab-plugin-argocd//plugin.json@${COMMIT}`;
const SHA = "b7e3".padEnd(64, "9");

describe("imageError", () => {
  it("is quiet while empty, and wants a digest", () => {
    expect(imageError("")).toBeNull();
    expect(imageError(`${REPO}:v1.2.0`)).toMatch(/@sha256:/);
    expect(imageError(IMAGE)).toBeNull();
  });

  it("refuses a short or upper-case digest, and a missing repository", () => {
    expect(imageError(`${REPO}@sha256:abc`)).toMatch(/64 lowercase hex/);
    expect(imageError(`${REPO}@sha256:${DIGEST.toUpperCase()}`)).toMatch(/64 lowercase hex/);
    expect(imageError(`@sha256:${DIGEST}`)).toMatch(/repository/);
  });

  it("accepts any repository pinned by digest", () => {
    expect(imageError(`registry.example.com/team/argocd@sha256:${DIGEST}`)).toBeNull();
    expect(imageError(`argocd@sha256:${DIGEST}`)).toBeNull();
  });
});

describe("manifest source", () => {
  it("wants a .json, .yaml or .yml file pinned to a full commit", () => {
    expect(manifestSourceError("")).toBeNull();
    expect(manifestSourceError(SOURCE)).toBeNull();
    expect(manifestSourceError(`git.acme.dev/platform/plugins//argocd/plugin.yml@${COMMIT}`)).toBeNull();
    expect(manifestSourceError(`github.com/acme/p//plugin.yaml@${COMMIT}`)).toBeNull();
    expect(manifestSourceError("github.com/acme/p//plugin.json@main")).toMatch(/full commit id/);
    expect(manifestSourceError(`github.com/acme/p//plugin.toml@${COMMIT}`)).toMatch(/\.json, \.yaml or \.yml/);
    expect(manifestSourceError(`github.com/acme/p/plugin.json@${COMMIT}`)).toMatch(/\/\//);
  });

  it("sends the connection only when one is picked", () => {
    expect(toManifestFetchBody({ source: ` https://${SOURCE} `, connection: "" })).toEqual({ body: { source: SOURCE } });
    expect(toManifestFetchBody({ source: SOURCE, connection: "gh-acme" })).toEqual({
      body: { source: SOURCE, connection: "gh-acme" },
    });
    expect(toManifestFetchBody({ source: "", connection: "" }).error).toMatch(/required/);
  });
});

describe("toInstallBody", () => {
  const form = { name: "argocd-prod", image: IMAGE, config: {}, storage: { claim: "", mount_path: "" } };
  const reviewed = { source: SOURCE, manifest_sha256: SHA };

  it("sends the reviewed source and hash, omitting config and storage when blank", () => {
    expect(toInstallBody({ ...form, config: { ARGOCD_UI_URL: "  " } }, reviewed)).toEqual({
      body: { name: "argocd-prod", image: IMAGE, source: SOURCE, manifest_sha256: SHA },
    });
  });

  it("sends the connection the manifest was read through", () => {
    expect(toInstallBody(form, { ...reviewed, connection: "gh-acme" }).body?.connection).toBe("gh-acme");
  });

  it("sends only the config values that are set, trimmed, and the storage when named", () => {
    const r = toInstallBody(
      {
        ...form,
        config: { ARGOCD_UI_URL: " https://argo.example ", OWNER_ANNOTATION: "" },
        storage: { claim: "argocd-state", mount_path: "" },
      },
      reviewed,
    );
    expect(r.body?.config).toEqual({ ARGOCD_UI_URL: "https://argo.example" });
    expect(r.body?.storage).toEqual({ claim: "argocd-state" });
  });

  it("reports the first problem: no review, then name, image and storage", () => {
    expect(toInstallBody(form, null).error).toMatch(/review it first/);
    expect(toInstallBody({ ...form, name: "Bad" }, reviewed).error).toMatch(/not a valid name/);
    expect(toInstallBody({ ...form, image: "" }, reviewed).error).toMatch(/image is required/);
    expect(toInstallBody({ ...form, image: REPO }, reviewed).error).toMatch(/@sha256:/);
    expect(toInstallBody({ ...form, storage: { claim: "", mount_path: "/data" } }, reviewed).error).toMatch(
      /claim's name/i,
    );
    expect(toInstallBody({ ...form, name: "argocd" }, reviewed, { taken: ["argocd"] }).error).toMatch(
      /already installed/,
    );
  });
});

describe("manifestReview", () => {
  const fetched = {
    manifest_sha256: SHA,
    manifest: {
      plugin: "argocd",
      capabilities: ["use_connection", "resolve_gates", "some_new_thing"],
      connections: [
        {
          name: "argocd",
          auth_schemes: ["bearer"],
          read_rules: [
            { method: "GET", path: "/api/version", query: [] },
            { method: "GET", path: "/api/v1/applications/*", query: ["appNamespace", "project"] },
          ],
        },
      ],
      config_keys: ["ARGOCD_UI_URL"],
      gates: [
        {
          name: "wait-live",
          description: "Pass when the Application is synced.",
          inputs: [
            { name: "app", type: "string", required: true },
            { name: "timeout", type: "number", required: false },
          ],
          outputs: [{ name: "revision", type: "string", required: true }],
        },
      ],
    },
    installed: [
      { name: "argocd", image: IMAGE, manifest_sha256: SHA },
      { name: "argocd-us", image: IMAGE, manifest_sha256: "91c0".padEnd(64, "2") },
    ],
  };

  it("lists everything the manifest asks for, in its order", () => {
    const r = manifestReview(fetched);
    expect(r.plugin).toBe("argocd");
    expect(r.capabilities.map((c) => c.key)).toEqual(["use_connection", "resolve_gates", "some_new_thing"]);
    // A capability this UI does not know still shows, by its key.
    expect(r.capabilities[2]!.label).toBe("some new thing");
    expect(r.connections).toEqual([
      {
        name: "argocd",
        auth: "bearer",
        rules: ["GET /api/version", "GET /api/v1/applications/* ?appNamespace&project"],
      },
    ]);
    expect(r.configKeys).toEqual(["ARGOCD_UI_URL"]);
    expect(r.gates).toEqual([
      {
        name: "wait-live",
        description: "Pass when the Application is synced.",
        inputs: ["app: string", "timeout: number?"],
        outputs: ["revision: string"],
      },
    ]);
  });

  it("lists the step credential values the plugin chooses", () => {
    expect(manifestReview(fetched).stepCredentialPluginChosen).toEqual([]);
    const r = manifestReview({
      ...fetched,
      manifest: {
        ...fetched.manifest,
        step_credential_plugin_chosen: ["exchange create_session: header authorization"],
      },
    });
    expect(r.stepCredentialPluginChosen).toEqual(["exchange create_session: header authorization"]);
  });

  it("lists each UI contribution with where it shows and what it cannot do", () => {
    expect(manifestReview(fetched).ui).toEqual([]);
    const r = manifestReview({
      ...fetched,
      manifest: { ...fetched.manifest, ui: [{ point: "step_panel", entry: "step.html", height: 300 }] },
    });
    expect(r.ui).toEqual([
      {
        point: "step_panel",
        entry: "step.html",
        height: 300,
        line: "Adds UI below the panel of its gate steps. It runs sandboxed: it cannot act as you or read Scarab.",
      },
    ]);
  });

  it("lists each link slot, with the connection its form starts from", () => {
    expect(manifestReview(fetched).links).toEqual([]);
    const r = manifestReview({
      ...fetched,
      manifest: {
        ...fetched.manifest,
        links: [
          { name: "dashboard", description: "The Application in Argo CD", prefill_from_connection: "argocd" },
          { name: "docs", description: "The runbook", prefill_from_connection: null },
        ],
      },
    });
    expect(r.links).toEqual([
      { name: "dashboard", description: "The Application in Argo CD", prefill: "argocd" },
      { name: "docs", description: "The runbook", prefill: null },
    ]);
  });

  it("says which installations approved this exact manifest", () => {
    expect(manifestReview(fetched).installed).toEqual([
      { name: "argocd", image: IMAGE, sameManifest: true },
      { name: "argocd-us", image: IMAGE, sameManifest: false },
    ]);
  });

  it("labels a gate field and suggests a free installation name", () => {
    expect(gateFieldLabel({ name: "app", type: "string", required: true })).toBe("app: string");
    expect(suggestedInstallName("argocd", [])).toBe("argocd");
    expect(suggestedInstallName("argocd", ["argocd", "argocd-2"])).toBe("argocd-3");
  });
});

describe("badges", () => {
  it("calls a killed installation out as danger", () => {
    expect(stateBadge("killed").tone).toBe("danger");
    expect(stateBadge("enabled").tone).toBe("ok");
  });

  it("maps the runtime vocabulary, unknown values muted rather than healthy", () => {
    expect(runtimeBadge("running")).toMatchObject({ label: "running", tone: "ok" });
    expect(runtimeBadge("probing").tone).toBe("motion");
    expect(runtimeBadge("pending").tone).toBe("motion");
    expect(runtimeBadge("probe_failed")).toMatchObject({ label: "probe failed", tone: "danger" });
    expect(runtimeBadge("error").tone).toBe("danger");
    expect(runtimeBadge("stopped").tone).toBe("muted");
    expect(runtimeBadge("hibernating")).toMatchObject({ label: "hibernating", tone: "muted" });
  });

  // Kills: an installation the server cannot read listed as running.
  it("says unreadable in place of the runtime status, beside killed", () => {
    const unreadable = { reason: "plugin `aws` needs Scarab 0.27.0 or later; this server is 0.26.0" };
    const labels = (state: string) =>
      pluginChips({ state, runtime_status: "running", unreadable }).map((c) => c.label);
    expect(labels("enabled")).toEqual(["unreadable"]);
    expect(labels("killed")).toEqual(["killed", "unreadable"]);
  });
});

describe("shortDigest", () => {
  it("shortens an image's digest, or a bare one", () => {
    expect(shortDigest(IMAGE)).toBe("sha256:4f2a1c9e7b3d");
    expect(shortDigest(DIGEST)).toBe("sha256:4f2a1c9e7b3d");
  });

  it("leaves a tag-pinned image alone", () => {
    expect(shortDigest(`${REPO}:dev`)).toBe(`${REPO}:dev`);
  });
});

describe("connection binding", () => {
  const form = { base_url: "https://argocd.acme.example", credential: "tok", ca_pem: "" };

  it("accepts an https destination and drops a blank CA", () => {
    expect(toConnectionBody(form)).toEqual({
      body: { base_url: "https://argocd.acme.example", credential: "tok" },
    });
  });

  it("refuses what the server refuses", () => {
    expect(connectionBaseUrlError("")).toBeNull();
    expect(connectionBaseUrlError("argocd.acme.example")).toMatch(/absolute URL/);
    expect(connectionBaseUrlError("ftp://argocd.acme.example")).toMatch(/http or https/);
    expect(connectionBaseUrlError("https://u:p@argocd.acme.example")).toMatch(/user or password/);
    expect(connectionBaseUrlError("https://argocd.acme.example/?x=1")).toMatch(/query/);
    expect(connectionBaseUrlError("https://argocd.acme.example/#x")).toMatch(/query or fragment/);
    expect(connectionBaseUrlError("https://argocd.acme.example/argo")).toBeNull();
  });

  it("always needs the credential, as a bearer token", () => {
    expect(toConnectionBody({ ...form, credential: "" }).error).toMatch(/every save sends it again/);
    expect(toConnectionBody({ ...form, credential: "two words" }).error).toMatch(/no spaces/);
    expect(credentialError("a\nb")).toMatch(/no spaces/);
  });

  it("binds a passthrough slot with no credential", () => {
    expect(toConnectionBody({ ...form, credential: "" }, true)).toEqual({
      body: { base_url: "https://argocd.acme.example" },
    });
    expect(credentialBadge({ configured: true, credential_set: false, auth_scheme: "none" }).label).toBe(
      "passthrough",
    );
  });

  // Kills: a template bound that the manifest does not declare, or one the
  // form rewrote: the server compares it with the manifest's as typed.
  it("binds a passthrough slot to its template as declared, or to a fixed host", () => {
    const template = "https://sessions.{region}.vendor.example";
    const body = (base_url: string, declared: string | null) =>
      toConnectionBody({ ...form, base_url }, true, declared);
    for (const base_url of [template, `${template}/`, "https://proxy.example:8443"]) {
      expect(body(base_url, template)).toEqual({ body: { base_url } });
    }
    for (const base_url of [
      "https://other.{region}.vendor.example",
      `${template}/sessions`,
      "http://sessions.{region}.vendor.example",
      "https://sessions.{zone}.vendor.example",
    ]) {
      const refused = `Not the host the plugin's manifest declares. Give ${template} exactly, or a fixed https://host[:port].`;
      expect(passthroughBaseUrlError(base_url, template)).toBe(refused);
      expect(body(base_url, template)).toEqual({ error: refused });
    }
    expect(body(template, null).error).toMatch(/declares no host with a placeholder/);
    expect(passthroughBaseUrlError("https://proxy.example/?x=1", template)).toMatch(/query/);
  });

  it("flags plain http and refuses a CA on it", () => {
    expect(isInsecureHttp("http://argocd.svc:8080")).toBe(true);
    expect(isInsecureHttp("https://argocd.svc")).toBe(false);
    expect(toConnectionBody({ ...form, base_url: "http://argocd.svc" }).body).toBeDefined();
    const pem = "-----BEGIN CERTIFICATE-----\nMII…\n-----END CERTIFICATE-----";
    expect(toConnectionBody({ ...form, base_url: "http://argocd.svc", ca_pem: pem }).error).toMatch(
      /https destination only/,
    );
    expect(toConnectionBody({ ...form, ca_pem: "not pem" }).error).toMatch(/PEM/);
    expect(toConnectionBody({ ...form, ca_pem: pem }).body?.ca_pem).toBe(pem);
  });

  it("shows a read rule with the only query keys it allows", () => {
    expect(ruleLabel({ method: "GET", path: "/api/version", query: [] })).toBe("GET /api/version");
    expect(ruleLabel({ method: "GET", path: "/api/v1/applications/*", query: ["appNamespace", "project"] })).toBe(
      "GET /api/v1/applications/* ?appNamespace&project",
    );
  });

  it("says set / not set / not bound — and never anything of the credential", () => {
    expect(credentialBadge({ configured: false, credential_set: false }).label).toBe("not bound");
    expect(credentialBadge({ configured: true, credential_set: true })).toMatchObject({
      label: "credential set",
      tone: "ok",
    });
    expect(credentialBadge({ configured: true, credential_set: false }).tone).toBe("danger");
  });
});

describe("storage", () => {
  it("takes a claim name the way Kubernetes names a PVC", () => {
    expect(storageClaimError("argocd-state")).toBeNull();
    expect(storageClaimError("state.v2")).toBeNull();
    expect(storageClaimError("")).toMatch(/Enter/);
    for (const bad of ["Data", "-data", "data-", "data..v2", "data_v2", "a/b"]) {
      expect(storageClaimError(bad), bad).toMatch(/Not a claim name/);
    }
  });

  it("refuses a mount path that is relative, the root, or over a runtime mount", () => {
    expect(storageMountPathError("")).toBeNull();
    expect(storageMountPathError("/data")).toBeNull();
    expect(storageMountPathError("/var/lib/argocd/")).toBeNull();
    expect(storageMountPathError("/tmpdata")).toBeNull();
    expect(storageMountPathError("data")).toMatch(/absolute/);
    expect(storageMountPathError("/")).toMatch(/cannot be \//);
    expect(storageMountPathError("/data/../tmp")).toMatch(/parts/);
    for (const bad of ["/tmp", "/tmp/x", "/var/run/secrets", "/var", "/etc", "/proc/self"]) {
      expect(storageMountPathError(bad), bad).toMatch(/overlaps/);
    }
  });

  it("omits a blank mount path so the server's default applies", () => {
    expect(toStorageBody({ claim: " argocd-state ", mount_path: " " })).toEqual({
      body: { claim: "argocd-state" },
    });
    expect(toStorageBody({ claim: "argocd-state", mount_path: "/srv" })).toEqual({
      body: { claim: "argocd-state", mount_path: "/srv" },
    });
    expect(toStorageBody({ claim: "", mount_path: "/srv" }).error).toMatch(/Enter/);
    expect(toStorageBody({ claim: "argocd-state", mount_path: "/tmp" }).error).toMatch(/overlaps/);
  });
});

describe("broker journal", () => {
  it("sends only the filters that are set, and the cursor once there is one", () => {
    expect(journalParams({ phase: "", deniedOnly: false })).toEqual({ limit: 100 });
    expect(journalParams({ phase: "refused", deniedOnly: true }, 41)).toEqual({
      limit: 100,
      before: 41,
      phase: "refused",
      denied: true,
    });
    expect(journalParams({ phase: "end", deniedOnly: false }, null)).toEqual({ limit: 100, phase: "end" });
  });

  it("appends an older page without repeating a row", () => {
    const shown = [{ id: 9 }, { id: 8 }];
    expect(appendJournalPage(shown, [{ id: 8 }, { id: 7 }]).map((e) => e.id)).toEqual([9, 8, 7]);
  });

  it("formats bytes in binary units, and nothing for a row without them", () => {
    expect(formatBytes(null)).toBe("");
    expect(formatBytes(0)).toBe("0 B");
    expect(formatBytes(1536)).toBe("1.5 KiB");
    expect(formatBytes(50 * 1024 * 1024)).toBe("50 MiB");
  });

  it("shows query names, never values, and marks refusals and cut streams", () => {
    const refused = journalEntryView({
      phase: "refused",
      path: "/api/v1/applications",
      query_keys: ["token", "project"],
      status: 403,
      denied_reason: "query",
    });
    expect(refused.path).toBe("/api/v1/applications?token&project");
    expect(refused.tone).toBe("danger");
    expect(refused.reason).toBe("query");
    expect(refused.bytes).toBe("");
    const cut = journalEntryView({
      phase: "end",
      path: "/api/v1/stream/applications",
      query_keys: [],
      status: 200,
      bytes: 2048,
      duration_ms: 1200,
      denied_reason: "cut: killed",
    });
    expect(cut.tone).toBe("danger");
    expect(cut.duration).toBe("1200 ms");
    const ok = journalEntryView({ phase: "head", path: "/api/version", query_keys: [], status: 200 });
    expect(ok.tone).toBe("ok");
    expect(ok.status).toBe("200");
  });

  it("says plainly when nothing was recorded, and when filters hide everything", () => {
    expect(journalEmptyText({ phase: "", deniedOnly: false })).toBe("No requests recorded in the last 14 days.");
    expect(journalEmptyText({ phase: "head", deniedOnly: false })).toBe(
      "No requests match these filters in the last 14 days.",
    );
  });
});

describe("the list and manage pages", () => {
  it("tags a killed installation killed, and any other by what its runtime reports", () => {
    expect(pluginChips({ state: "killed", runtime_status: "stopped" }).map((b) => b.label)).toEqual(["killed"]);
    expect(pluginChips({ state: "enabled", runtime_status: "running" }).map((b) => [b.label, b.tone])).toEqual([
      ["running", "ok"],
    ]);
    expect(pluginChips({ state: "enabled", runtime_status: "probe_failed" }).map((b) => [b.label, b.tone])).toEqual([
      ["probe failed", "danger"],
    ]);
  });
  it("names the version by the commit the manifest was read at", () => {
    expect(pluginVersion({ source: `github.com/acme/plugin//manifest.json@${"6e1d0c9b".repeat(5)}` })).toBe("6e1d0c9");
    expect(pluginVersion({ source: null })).toBeNull();
  });
  it("links an installation's manage page by its id", () => {
    expect(pluginManageHref("acme", { id: "4f2a1c9e7b" })).toBe("/orgs/acme/settings/plugins/4f2a1c9e7b/manage");
  });
});

describe("the recorded source and the manifest's image", () => {
  const REPO = "ghcr.io/acme/argocd";
  const digest = (c: string) => `@sha256:${c.repeat(64)}`;
  it("says when the source was not recorded", () => {
    expect(sourceLabel({ source: null })).toBe("source not recorded");
    expect(sourceLabel({ source: "github.com/a/b//m.json@x" })).toBe("github.com/a/b//m.json@x");
  });
  it("flags a manifest that names no image, and states the one that does", () => {
    expect(manifestImageFact({ image: null }).warn).toBe(true);
    expect(manifestImageFact({}).text).toMatch(/does not name its image/);
    expect(manifestImageFact({ image: REPO })).toEqual({ text: `runs only an image of ${REPO}`, warn: false });
  });
  it("refuses an image of another repository than the one the manifest names", () => {
    expect(imageRepositoryError(`${REPO}${digest("a")}`, REPO)).toBeNull();
    expect(imageRepositoryError(`ghcr.io/evil/argocd${digest("a")}`, REPO)).toMatch(/only images of ghcr.io\/acme\/argocd/);
    expect(imageRepositoryError(`ghcr.io/evil/argocd${digest("a")}`, null)).toBeNull();
    // A malformed image is imageError's to report.
    expect(imageRepositoryError("ghcr.io/evil/argocd:v1", REPO)).toBeNull();
  });
});

describe("the upgrade dialog", () => {
  const commit = "c".repeat(40);
  const recorded = `github.com/acme/argocd//manifest.json@${"1".repeat(40)}`;
  it("reads the recorded source at a bare commit, or another whole source", () => {
    expect(toUpgradeFetchBody({ ref: commit, connection: "", image: "" }, recorded)).toEqual({
      body: { commit },
    });
    const other = `github.com/acme/other//manifest.json@${commit}`;
    expect(toUpgradeFetchBody({ ref: `https://${other}`, connection: "forge-1", image: "" }, recorded)).toEqual({
      body: { source: other, connection: "forge-1" },
    });
  });
  it("needs the whole source when none was recorded, and checks the image shape", () => {
    expect(toUpgradeFetchBody({ ref: commit, connection: "", image: "" }, null).error).toMatch(/not recorded/);
    expect(toUpgradeFetchBody({ ref: "", connection: "", image: "" }, null).error).toMatch(/source/);
    expect(toUpgradeFetchBody({ ref: commit, connection: "", image: "x:latest" }, recorded).error).toMatch(/digest/);
    expect(toUpgradeFetchBody({ ref: commit, connection: "", image: `x@sha256:${"a".repeat(64)}` }, recorded)).toEqual({
      body: { commit, image: `x@sha256:${"a".repeat(64)}` },
    });
  });
  it("sends the reviewed hashes and refuses an image the new manifest does not name", () => {
    const reviewed = {
      source: `${recorded.slice(0, -40)}${commit}`,
      connection: null,
      manifest_sha256: "n".repeat(64),
      current_manifest_sha256: "o".repeat(64),
      manifest: { image: "ghcr.io/acme/argocd" },
    };
    expect(toUpgradeBody("x", null).error).toMatch(/review/);
    expect(toUpgradeBody(`ghcr.io/evil/argocd@sha256:${"a".repeat(64)}`, reviewed).error).toMatch(/only images/);
    expect(toUpgradeBody(`ghcr.io/acme/argocd@sha256:${"a".repeat(64)}`, reviewed)).toEqual({
      body: {
        image: `ghcr.io/acme/argocd@sha256:${"a".repeat(64)}`,
        source: reviewed.source,
        manifest_sha256: reviewed.manifest_sha256,
        expected_current_sha256: reviewed.current_manifest_sha256,
      },
    });
  });
  it("lists the diff's non-empty groups in a fixed order and sums them", () => {
    const g = (added: string[], removed: string[], unchanged: string[]) => ({ added, removed, unchanged });
    const groups = upgradeDiffView({
      image: g([], [], ["ghcr.io/acme/argocd"]),
      read_rules: g(["argocd: GET /api/v1/account"], ["argocd: GET /api/version"], ["argocd: GET /x"]),
      capabilities: g([], [], ["use_connection"]),
      gates: g([], [], []),
    });
    expect(groups.map((x) => x.key)).toEqual(["capabilities", "read_rules", "image"]);
    expect(groups[1]).toEqual({
      key: "read_rules",
      title: "Read rules",
      added: ["argocd: GET /api/v1/account"],
      removed: ["argocd: GET /api/version"],
      changed: [],
      unchanged: ["argocd: GET /x"],
    });
    expect(upgradeDiffCounts(groups)).toEqual({ added: 1, removed: 1, changed: 0, unchanged: 3 });
  });
  // An endpoint operation the server lists as both removed and added is one
  // change, shown with what it may now do before and after; a new one shows
  // what it may use. A name alone hid the new `may` list (flow audit B13).
  it("shows a changed endpoint operation's may list before and after, and a new one's", () => {
    const [ops] = upgradeDiffView({
      endpoint_operations: { added: ["mcp/tools_call", "mcp/read_run"], removed: ["mcp/tools_call"], unchanged: [] },
      endpoint_operations_changed: [
        {
          name: "mcp/tools_call",
          old: 'POST "/method"="tools/call"; may run.read',
          new: 'POST "/method"="tools/call"; may repo.dispatch, run.cancel, run.read',
          what: "may now also: repo.dispatch, run.cancel",
        },
      ],
      new_endpoint_operations: [{ name: "mcp/read_run", line: 'POST "/method"="read"; may run.read' }],
    });
    expect(ops).toEqual({
      key: "endpoint_operations",
      title: "Endpoint operations",
      added: ['mcp/read_run: POST "/method"="read"; may run.read'],
      removed: [],
      changed: [
        {
          line: "mcp/tools_call: may now also: repo.dispatch, run.cancel",
          was: 'POST "/method"="tools/call"; may run.read',
          now: 'POST "/method"="tools/call"; may repo.dispatch, run.cancel, run.read',
        },
      ],
      unchanged: [],
    });
    expect(upgradeDiffCounts([ops!])).toEqual({ added: 1, removed: 0, changed: 1, unchanged: 0 });
  });
  it("says what a UI contribution in the diff lets the plugin do", () => {
    const [ui] = upgradeDiffView({ ui: { added: ["run_panel"], removed: [], unchanged: ["step_panel"] } });
    expect(ui!.title).toBe("UI");
    expect(ui!.added).toEqual([
      "run_panel: Adds UI below the step graph of Runs that use its gates. It runs sandboxed: it cannot act as you or read Scarab.",
    ]);
    expect(ui!.unchanged[0]).toMatch(/^step_panel: Adds UI below the panel of its gate steps\./);
  });
  it("says what an upgrade does to each link slot's base URL", () => {
    const [links] = upgradeDiffView({
      links: { added: ["logs"], removed: ["docs"], unchanged: ["dashboard", "status"] },
      links_changed: [
        {
          name: "dashboard",
          old_description: "The app",
          new_description: "The app in Argo CD",
          old_prefill_from_connection: "argocd",
          new_prefill_from_connection: "argocd",
        },
        {
          name: "status",
          old_description: "Status",
          new_description: "Status",
          old_prefill_from_connection: null,
          new_prefill_from_connection: "argocd",
        },
      ],
    });
    expect(links).toEqual({
      key: "links",
      title: "Links",
      added: ["logs"],
      removed: ["docs: its base URL is cleared"],
      changed: [],
      unchanged: [
        'dashboard: its description was "The app", now "The app in Argo CD". Its base URL is kept.',
        "status: the connection its form starts from was none, now argocd. Its base URL is kept.",
      ],
    });
    expect(links!.unchanged.join(" ")).not.toMatch(/prefill/);
  });
  // The banner said config, connections and links were kept while the
  // upgrade deleted them (flow audit C17): it names each value, credential
  // and base URL this upgrade deletes, and only those that are set.
  it("names what an upgrade deletes from the installation as it stands", () => {
    const g = (removed: string[]) => ({ added: [], removed, unchanged: [] });
    const upgrade = {
      diff: { connections: g(["github", "slack"]), links: g(["docs", "status"]) },
      manifest: { config_keys: ["ARGOCD_UI_URL"] },
    };
    const drops = upgradeDrops(upgrade, {
      config: { ARGOCD_UI_URL: "https://argo", OLD_KEY: "x" },
      boundConnections: ["argocd", "github"],
      setLinks: ["docs"],
    });
    expect(drops).toEqual([
      "the value of config key OLD_KEY",
      "connection github and its credential",
      "the base URL of link docs",
    ]);
    expect(upgradeKeepsLine(drops)).toEqual({
      label: "Deleted",
      value:
        "the value of config key OLD_KEY; connection github and its credential; the base URL of link docs. The name, id, storage, state and everything else are kept.",
    });
    expect(upgradeDrops(upgrade, { config: {}, boundConnections: ["argocd"], setLinks: [] })).toEqual([]);
    // Lists the page could not read are not taken as empty.
    expect(upgradeDrops(upgrade, { config: {}, boundConnections: null, setLinks: null })).toEqual([
      "connection github and its credential, if set",
      "connection slack and its credential, if set",
      "the base URL of link docs, if set",
      "the base URL of link status, if set",
    ]);
    // The server's list of deleted connections is counted, not listed: the
    // dialog lists them once, in its own box.
    expect(
      upgradeDrops(
        { ...upgrade, deleted_connections: ["argocd/qa", "github/default"] },
        { config: {}, boundConnections: null, setLinks: [] },
      ),
    ).toEqual(["2 connections and their credentials"]);
    expect(
      upgradeDrops({ ...upgrade, deleted_connections: [] }, { config: {}, boundConnections: null, setLinks: [] }),
    ).toEqual([]);
    expect(upgradeKeepsLine([]).label).toBe("Kept");
    // Before the new manifest is read, nothing is claimed as kept that it
    // may delete.
    expect(upgradeKeepsLine(null).value).toMatch(/is deleted/);
  });
  // A link slot bound only per connection (qa, prod) has no `default`
  // binding: the review counted it as not set, while the upgrade that drops
  // the slot deletes its base URLs.
  it("counts a link slot as set when any of its connections has a base URL", () => {
    const b = { base_url: "https://argocd.acme.example", set_at: 1 };
    expect(linkIsSet({ binding: b, connections: [] })).toBe(true);
    expect(linkIsSet({ binding: null, connections: [{ binding: null }, { binding: b }] })).toBe(true);
    expect(linkIsSet({ binding: null, connections: [{ binding: null }] })).toBe(false);
    expect(linkIsSet({ connections: [] })).toBe(false);
  });
  it("gives a changed link slot's old and new description and form connection together", () => {
    expect(
      linkSlotChangeLine({
        name: "dashboard",
        old_description: "a",
        new_description: "b",
        old_prefill_from_connection: "argocd",
        new_prefill_from_connection: null,
      }),
    ).toBe('dashboard: its description was "a", now "b"; the connection its form starts from was argocd, now none. Its base URL is kept.');
  });
  it("says whether a passkey is needed from the server's answer", () => {
    expect(upgradeStepUpLine({ needs_step_up: true })).toMatch(/confirm with your passkey/);
    expect(upgradeStepUpLine({ needs_step_up: false })).toMatch(/keeps the installed image .* no passkey/);
  });
  it("drops the server's answer only for another well-formed image", () => {
    const judged = `ghcr.io/acme/argocd@sha256:${"a".repeat(64)}`;
    // A new digest of the same repository changes the answer: new code.
    expect(imageChangesTheAnswer(`ghcr.io/acme/argocd@sha256:${"b".repeat(64)}`, judged)).toBe(true);
    expect(imageChangesTheAnswer(` ${judged} `, judged)).toBe(false);
    expect(imageChangesTheAnswer("ghcr.io/acme/argocd@sha256:bb", judged)).toBe(false);
    expect(imageChangesTheAnswer("", judged)).toBe(false);
  });
});

describe("a link slot's form", () => {
  it("is filled from its connection when that arrives, while the slot is not set and the field untouched", () => {
    expect(linkFieldRefill({ bound: false, touched: false, prefill: "https://argo.example" })).toBe("https://argo.example");
    expect(linkFieldRefill({ bound: true, touched: false, prefill: "https://argo.example" })).toBeNull();
    expect(linkFieldRefill({ bound: false, touched: true, prefill: "https://argo.example" })).toBeNull();
    expect(linkFieldRefill({ bound: false, touched: false, prefill: null })).toBeNull();
  });

  it("says that Run pages already open catch up within about 10 minutes", () => {
    expect(linkSavedNotice("dashboard", "https://argo.example")).toBe(
      "dashboard now opens under https://argo.example. Run pages already open pick up the change within about 10 minutes.",
    );
    expect(linkClearedNotice("dashboard", true)).toMatch(
      /^dashboard is cleared: .* Run pages already open pick up the change within about 10 minutes\.$/,
    );
  });

  it("treats a clear of a slot someone already cleared as cleared", () => {
    expect(linkClearedNotice("dashboard", false)).toBe(
      "dashboard was already cleared: the plugin's page shows no link there.",
    );
  });
});
