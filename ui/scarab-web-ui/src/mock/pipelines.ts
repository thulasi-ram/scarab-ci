// The Run pipeline page in the mock: branches and tags, the catalog, each
// pipeline's inputs and steps, and the recent runs.
//
//   /acme/scarab/run          a small repository: no categories, every input type
//   /acme/inventory-svc/run   a large one: 28 pipelines in categories, one that
//                             cannot be read, 144 branches, 60 tags
//   /acme/orders-api/run      the compile errors (pick release; libraries.ts)
//
// A spec makes the list of branches fail by setting
// `window.__scarabMockRefsFail` before the app boots.
import type { components } from "../api/schema";
import type { SecretStep } from "../params";
import { ago, json, min, type RunStatusDto, withStepKeys } from "./base";
import {
  ENV_GATE_RUN_ID,
  FILE_REUSED_RUN_ID,
  MOCK_PIPELINE_SHA,
  mockMovedSha,
  RICH_RUN_ID,
  RUN_ID,
  runStatus,
  SECRET_RUN_ID,
} from "./runs";

type Step = components["schemas"]["PipelineStepDto"];
type Environment = components["schemas"]["PipelineEnvironmentDto"];
type Recent = components["schemas"]["PipelineRecentRunsResponse"];
type Entry = components["schemas"]["CatalogEntry"];
type Ref = components["schemas"]["RefDto"];

type Repo = {
  refs: Ref[];
  catalog: Entry[];
  inputs: Record<string, unknown[]>;
  secretSteps: Record<string, Record<string, SecretStep[]>>;
  steps: Record<string, Step[]>;
  environments: Record<string, Environment>;
  recent: Recent;
};

const hour = 60 * min;
const day = 24 * hour;

/** Steps written as `id<need,need`, a gate as `id?kind<need`. */
const steps = (...written: string[]): Step[] =>
  written.map((w) => {
    const [head, needs] = w.split("<") as [string, string?];
    const [id, gate] = head.split("?") as [string, string?];
    return {
      id,
      needs: needs ? needs.split(",") : [],
      ...(gate ? { gate: gate === "approvers" ? "manual" : gate } : {}),
      environment_approval_gate: gate === "approvers",
      deploy: id === "rollout",
      origin: [],
    };
  });

/** A pipeline's last runs, newest first: `o` succeeded, `x` failed. */
const ran = (pipeline: string, newest: number, number: number, pattern: string, usual: number, id?: string) => ({
  pipeline,
  runs: pattern.split("").map((c, i) => ({
    id: i === 0 && id ? id : `0190f8a20000${pipeline.length.toString(16)}fb8c${String(number - i * 3).padStart(16, "0")}`,
    run_number: number - i * 3,
    status: c === "x" ? "failed" : "succeeded",
    created_at: ago(newest + i * 9 * hour),
    duration_ms: Math.round(usual * (0.7 + ((i * 37) % 11) / 16)),
  })),
  usual_duration_ms: usual,
});

// ── acme/scarab: every input type ───────────────────────────────────────────

// `release` takes a spread of typed inputs, `deploy` a few, `docs` none,
// `release-notes` a file, and one file does not parse.
const small: Repo = {
  refs: [
    { name: "main", kind: "branch", short_sha: MOCK_PIPELINE_SHA.slice(0, 7) },
    { name: "feature/shared-postgres", kind: "branch", short_sha: "4be1f2a" },
    // The head branch of pull request #131.
    { name: "feat/shared-postgres", kind: "branch", short_sha: "7c2e91d" },
    { name: "v0.8.0", kind: "tag", short_sha: "c0790f1" },
  ],
  catalog: [
    { name: "ci", manual: true, api: false },
    { name: "release", manual: true, api: true },
    { name: "deploy", manual: true, api: false },
    { name: "docs", manual: true, api: false },
    { name: "release-notes", manual: true, api: true },
    { name: "rotate-password", manual: true, api: false },
    { name: "nightly-bench", manual: false, api: false, error: "line 14: unknown key `timout` (did you mean `timeout`?)" },
  ],
  inputs: {
    release: [
      { name: "version", type: "string", required: true, description: "Semver of the release, without the leading v." },
      { name: "channel", type: "choice", required: true, options: ["stable", "beta", "nightly"], description: "Where the images are published." },
      { name: "platforms", type: "choice", required: false, default: "linux/amd64,linux/arm64", options: ["linux/amd64", "linux/arm64", "linux/amd64,linux/arm64"] },
      { name: "parallelism", type: "number", required: false, default: 4, description: "Build jobs run at once." },
      { name: "sign_images", type: "boolean", required: false, default: true, description: "Sign every pushed image with the release key." },
      { name: "dry_run", type: "boolean", required: false, default: false, description: "Build and test, push nothing." },
      { name: "notes", type: "string", required: false, default: "", description: "Extra text for the GitHub Release body." },
    ],
    deploy: [
      { name: "environment", type: "choice", required: true, options: ["staging", "production"] },
      { name: "image_tag", type: "string", required: true },
      { name: "canary", type: "boolean", required: false, default: false },
    ],
    "rotate-password": [
      { name: "new_password", type: "string", secret: true, required: true, description: "The password to set." },
      { name: "db_creds", type: "string", secret: true, required: true, format: "json", description: "The database account to change." },
      { name: "client_cert", type: "file", secret: true, required: true, description: "The certificate to sign in with." },
      { name: "options", type: "string", required: false, default: "{}", format: "json", description: "Settings of the rotation." },
    ],
    "release-notes": [
      {
        name: "notes",
        type: "file",
        required: true,
        path: "notes/release.md",
        max_size: 5 * 1024 * 1024,
        description: "The release notes, in Markdown.",
      },
      { name: "version", type: "string", required: true },
    ],
  },
  secretSteps: {
    "rotate-password": {
      new_password: [{ step: "rotate" }],
      db_creds: [{ step: "rotate" }, { step: "check" }],
      client_cert: [{ step: "notify/send", library: "acme::notify" }],
    },
  },
  steps: {
    ci: steps("clone", "lint<clone", "test<clone", "build<clone", "report<lint,test,build"),
    release: steps("clone", "test<clone", "build-amd64<test", "build-arm64<test", "publish<build-amd64,build-arm64"),
    deploy: steps("clone", "build<clone", "qa?manual<build", "environment-approval?approvers<qa", "rollout<environment-approval"),
    docs: steps("clone", "site<clone"),
    "release-notes": steps("publish"),
    "rotate-password": steps("rotate", "check<rotate", "notify/send<check"),
  },
  environments: { deploy: { name: "production", approvals: 2, reason_required: false } },
  recent: {
    pipelines: [
      ran("ci", 2 * hour, 142, "oooxoooooo", 7 * min, RUN_ID),
      ran("deploy", 5 * hour, 152, "ooxoo", 9 * min, ENV_GATE_RUN_ID),
      ran("release", 26 * hour, 131, "oooo", 21 * min, RICH_RUN_ID),
      ran("release-notes", 2 * day, 126, "ooo", min, FILE_REUSED_RUN_ID),
      ran("rotate-password", 15 * day, 131, "xo", 2 * min, SECRET_RUN_ID),
    ],
    more: false,
    your_pipelines: [
      { pipeline: "ci", at: ago(2 * hour) },
      { pipeline: "deploy", at: ago(5 * hour) },
    ],
    your_refs: [{ git_ref: "refs/heads/feat/shared-postgres", at: ago(5 * hour) }],
  },
};

// ── acme/inventory-svc: many pipelines, branches and tags ───────────────────

const CATEGORIES: Record<string, string[]> = {
  Deploy: ["canary", "deploy", "deploy-docs", "deploy-edge", "deploy-search", "promote", "rollback", "smoke"],
  Build: ["build-base-image", "ci", "e2e", "nightly", "release"],
  Data: ["backfill-orders", "data-export", "db-migrate", "db-restore", "index-rebuild", "seed-staging", "sync-catalog"],
  Infrastructure: ["purge-cdn", "rotate-keys", "terraform-apply", "terraform-plan"],
};
const UNCATEGORIZED = ["bench", "bump-deps", "license-check", "stale-branches"];

const AREAS = ["checkout", "search", "stock", "pricing", "returns", "supplier-feed", "barcode", "warehouse"];
const TOPICS = ["retry", "index", "timeouts", "cache", "audit-log", "pagination"];
const KINDS = ["feat", "fix", "chore"];
const sha7 = (n: number) => (0x9e3779b1 * (n + 7)).toString(16).padStart(8, "0").slice(-7);

const INVENTORY_DEPLOY_RUN_ID = "0190f8a2000071fb8c00d0000000a141";

const large: Repo = {
  refs: [
    ...[
      "main",
      ...KINDS.flatMap((k) => AREAS.flatMap((a) => TOPICS.map((t) => `${k}/${a}-${t}`))).slice(0, 143),
    ]
      .sort()
      .map((name, i) => ({ name, kind: "branch", short_sha: sha7(i) })),
    ...Array.from({ length: 60 }, (_, i) => `v2.${i}.0`)
      .sort()
      .map((name, i) => ({ name, kind: "tag", short_sha: sha7(200 + i) })),
  ],
  catalog: [
    ...Object.entries(CATEGORIES).flatMap(([display_category, names]) =>
      names.map((name) => ({ name, display_category, manual: true, api: false })),
    ),
    ...UNCATEGORIZED.map((name) => ({ name, manual: true, api: false })),
    { name: "perf", manual: false, api: false, error: "line 8: unknown key `retires` (did you mean `retries`?)" },
  ].sort((a, b) => (a.name < b.name ? -1 : 1)),
  inputs: {
    deploy: [
      { name: "environment", type: "choice", required: true, options: ["staging", "production"], description: "Where to deploy." },
      { name: "image_tag", type: "string", required: true, description: "The image to roll out." },
      { name: "canary", type: "boolean", required: false, default: false, description: "Send 5% of the traffic first." },
    ],
    release: [
      { name: "version", type: "string", required: true, description: "Without the leading v." },
      { name: "channel", type: "choice", required: true, options: ["stable", "beta", "nightly"] },
    ],
  },
  secretSteps: {},
  steps: {
    deploy: steps("clone", "build<clone", "approve?approvers<build", "rollout<approve", "verify<rollout"),
    release: steps("clone", "test<clone", "build-amd64<test", "build-arm64<test", "publish<build-amd64,build-arm64"),
    ci: steps("clone", "lint<clone", "test<clone", "build<clone", "report<lint,test,build"),
    "terraform-apply": steps("plan", "approve?approvers<plan", "apply<approve"),
  },
  // An Environment with a group among its approvers: the number is not known.
  environments: {
    deploy: { name: "production", approvals: 2, reason_required: false },
    "terraform-apply": { name: "infra", reason_required: true },
  },
  recent: {
    pipelines: [
      ran("deploy", 2 * hour, 141, "ooxoooxoo", 9 * min, INVENTORY_DEPLOY_RUN_ID),
      ran("release", 20 * hour, 137, "ooooo", 21 * min),
      ran("ci", 12 * min, 143, "oxoooooxoo", 6 * min),
      ...[...Object.values(CATEGORIES).flat(), ...UNCATEGORIZED]
        .filter((n) => !["deploy", "release", "ci", "stale-branches", "db-restore"].includes(n))
        .map((n, i) => ran(n, (i + 3) * 7 * hour, 120 - i, "ooxooooxoo".slice(i % 5), (2 + (i % 9)) * min)),
    ],
    more: false,
    your_pipelines: [
      { pipeline: "deploy", at: ago(2 * hour) },
      { pipeline: "ci", at: ago(6 * hour) },
      { pipeline: "release", at: ago(20 * hour) },
      { pipeline: "db-migrate", at: ago(3 * day) },
    ],
    your_refs: [
      { git_ref: "refs/heads/fix/checkout-timeouts", at: ago(2 * hour) },
      { git_ref: "refs/heads/main", at: ago(6 * hour) },
      { git_ref: "refs/heads/feat/search-index", at: ago(2 * day) },
    ],
  },
};

const repoOf = (name: string) => (name === "inventory-svc" ? large : small);
const refsFail = () => (globalThis as unknown as { __scarabMockRefsFail?: boolean }).__scarabMockRefsFail;

/** The page's reads, or null for another path. */
export function pipelinesRoute(p: string, search: string): Response | null {
  if (p === `/v1/runs/${INVENTORY_DEPLOY_RUN_ID}`) {
    return json(withStepKeys({
      ...runStatus,
      id: INVENTORY_DEPLOY_RUN_ID,
      status: "succeeded",
      run_number: 141,
      pipeline: "deploy",
      params: { environment: "staging", image_tag: "v2.58.0", canary: true },
    } as unknown as RunStatusDto));
  }
  const m = p.match(/^\/v1\/repos\/[^/]+\/([^/]+)\/(refs|pipelines|pipelines\/recent-runs|pipelines\/([^/]+)\/interface)$/);
  if (!m) return null;
  const repo = repoOf(m[1]!);
  const query = new URLSearchParams(search);
  switch (m[2]) {
    // `q` filters by name, as the server does. The RETRIES run's branch
    // `fix/flaky-checkout` is not listed: it was deleted after its Run.
    case "refs": {
      if (refsFail()) return new Response("the forge did not answer in time", { status: 400 });
      const q = (query.get("q") ?? "").toLowerCase();
      return json({ refs: repo.refs.filter((r) => r.name.toLowerCase().includes(q)), default_branch: "main" });
    }
    case "pipelines":
      return json({ sha: MOCK_PIPELINE_SHA, pipelines: repo.catalog });
    case "pipelines/recent-runs":
      return json(m[1] === "orders-api" ? { pipelines: [], more: false, your_pipelines: [], your_refs: [] } : repo.recent);
  }
  return interfaceAnswer(repo, decodeURIComponent(m[3]!), query.get("ref") ?? "");
}

function interfaceAnswer(repo: Repo, name: string, asked: string): Response {
  // A ref the forge does not know (a deleted branch) fails as GitHub's
  // commits API answers it, wrapped as the server wraps it.
  // A branch or tag may be named in full, as the form reads it again.
  const ref = asked.replace(/^refs\/(heads|tags)\//, "");
  const commit = /^[0-9a-f]{7,40}$/.test(ref);
  if (ref && !commit && ref !== "HEAD" && !repo.refs.some((r) => r.name === ref)) {
    return new Response(
      `pipeline failed to compile: forge api error: 422 Unprocessable Entity: {"message":"No commit found for SHA: ${ref}","status":"422"}`,
      { status: 400 },
    );
  }
  // Named by its bare name or, as "New run with these inputs" names it, by
  // its file's path, as the server reads it.
  const bare = name.replace(/^\.scarab\//, "").replace(/\.ya?ml$/, "");
  const entry = repo.catalog.find((c) => c.name === name || c.name === bare);
  if (!entry || entry.error) return new Response(`no pipeline "${name}"`, { status: 404 });
  return json({
    sha: (!commit && mockMovedSha()) || MOCK_PIPELINE_SHA,
    manual: entry.manual,
    api: entry.api,
    inputs: repo.inputs[entry.name] ?? [],
    secret_steps: repo.secretSteps[entry.name],
    steps: repo.steps[entry.name] ?? steps("clone", `${entry.name}<clone`),
    environment: repo.environments[entry.name],
  });
}
