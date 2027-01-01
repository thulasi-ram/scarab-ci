// Runs in the mock: the run ids, the Run-Pipeline launcher's catalog, the
// dashboard's repos and runs, per-repo strips, manifests, the plain run detail,
// the GATES and ENVIRONMENT GATE runs, and the schedules.
import type { SecretStep } from "../params";
import { mockStepKey } from "./step-keys";
import {
  type RefusedRunDto,
  type RunManifestDto,
  type RunStatusDto,
  type RunSummaryDto,
  type ScheduleDto,
  ago,
  json,
  min,
  now,
} from "./base";

export const RUN_ID = "0190f8a2000071fb8c0011223344aabb";
// The RICH run — the Playwright walkthrough fixture: two versions (a
// RunRerunRequested boundary with superseded/shadowed attempts), a shared
// service + a docked sidecar, a pending manual gate, an artifact.
export const RICH_RUN_ID = "0190f8a2000071fb8c0099887766ccdd";
// The GATES run: one Deploy Run showing every external gate
// state — waiting, passed, failed with a reason. At
// /acme/edge-gateway/runs/<id>.
export const GATES_RUN_ID = "0190f8a2000071fb8c00d3e9107a1616";
// The ENVIRONMENT GATE run: a deploy into production with a plain QA gate
// and the approval gate production added. /acme/scarab/runs/<id>.
export const ENV_GATE_RUN_ID = "0190f8a2000071fb8c00e7a9b0c1d2e3";
// The MATRIX run: a failed plan over a cluster × phase matrix. Two cells
// failed (one on both of its tries, after waiting for a node), so the summary
// line names two root failures. /acme/scarab/runs/<id>.
export const MATRIX_RUN_ID = "0190f8a2000071fb8c00f00d4a7b1c33";
// The RETRIES run: a live run whose `unit` step passed on its third try and
// whose `e2e` step passed on its sixth, with cleared Pod conditions on
// earlier tries, two matrix cells waiting for a node right now, and artifacts
// that earlier tries also wrote. /acme/scarab/runs/<id>.
export const RETRIES_RUN_ID = "0190f8a2000071fb8c00a11c3e5d7f34";
// The REJECTED run: a.kim rejected its `approve` gate, its only failed step,
// so it reads Rejected. The first failed row of /acme/orders-api.
export const REJECTED_RUN_ID = "0190f8a2000071fb8c00d3e9107a2727";
// The FILE run: a `release-notes` run started with a file input, whose
// Inputs tab shows the file's name and size. Served by its own route only,
// in no run list. /acme/scarab/runs/<id>.
export const FILE_RUN_ID = "0190f8a2000071fb8c00f11e5a7c9d41";
// The REUSED FILE run: a later `release-notes` run that took the FILE run's
// file over ("New run with these inputs"). /acme/scarab/runs/<id>.
export const FILE_REUSED_RUN_ID = "0190f8a2000071fb8c00f11e5a7c9d42";
// The EXPIRED FILE run: a failed `release-notes` run past its retention, so
// its file has expired: its Rerun, Retry and rerun preview answer 409
// `file_expired`, and a new run from it asks for the file again.
export const FILE_EXPIRED_RUN_ID = "0190f8a2000071fb8c00f11e5a7c9d43";
// The SECRET run: started with two secrets, one of them deleted since, so its
// step cannot run again.
export const SECRET_RUN_ID = "0190f8a2000071fb8c00f11e5a7c9d44";

// ── Run pipeline launcher ─────────────────────────────────────────────────
// The manual catalog at any ref: `release` takes a spread of typed inputs,
// `deploy` a few, `docs` none, `release-notes` a file, and one file that does
// not parse.
export const MOCK_PIPELINE_SHA = "7c2e91d4b0a1f6e3c58d92a7b4e0f1c3d2a9b8e7";
export const MOCK_REFS = [
  { name: "main", kind: "branch", short_sha: MOCK_PIPELINE_SHA.slice(0, 7) },
  { name: "feature/shared-postgres", kind: "branch", short_sha: "4be1f2a" },
  // The head branch of pull request #131.
  { name: "feat/shared-postgres", kind: "branch", short_sha: "7c2e91d" },
  { name: "v0.8.0", kind: "tag", short_sha: "c0790f1" },
];
export const mockCatalog = [
  { name: "ci", manual: true, api: false },
  { name: "release", manual: true, api: true },
  { name: "deploy", manual: true, api: false },
  { name: "docs", manual: true, api: false },
  { name: "release-notes", manual: true, api: true },
  { name: "rotate-password", manual: true, api: false },
  { name: "nightly-bench", manual: false, api: false, error: "line 14: unknown key `timout` (did you mean `timeout`?)" },
];
export const mockInputs: Record<string, unknown[]> = {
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
};

/** The steps each secret input goes to (`secret_steps`). */
export const mockSecretSteps: Record<string, Record<string, SecretStep[]>> = {
  "rotate-password": {
    new_password: [{ step: "rotate" }],
    db_creds: [{ step: "rotate" }, { step: "check" }],
    client_cert: [{ step: "notify/send", library: "acme::notify" }],
  },
};

// The launcher's dispatch (`POST …/dispatch`) answers as the server does for
// the checks a body alone decides, and opens the RICH run otherwise. It
// records every body it is sent in `window.__scarabMockDispatches`, so a
// Playwright spec can read what the Run dialog sent. A spec makes the branch
// move under the form by setting `window.__scarabMockDispatchMoved` to the new
// commit before the app boots: a form read at a branch or tag then reads at
// that commit, and a dispatch whose `sha` is not that commit is refused with
// 409, as the server refuses it. The `Idempotency-Key` of each request is in
// `window.__scarabMockDispatchKeys`; a request with a key that started a run is
// answered with that run. `window.__scarabMockDispatchLost` is how many
// answers are lost: the run is started, and the page gets a network error.
type DispatchKnobs = {
  __scarabMockDispatches?: { ref?: string; sha?: string }[];
  __scarabMockDispatchMoved?: string;
  __scarabMockDispatchKeys?: string[];
  __scarabMockDispatchLost?: number;
};
/** The keys that started a run. */
const startedKeys = new Set<string>();
const dispatchKnobs = () => globalThis as unknown as DispatchKnobs;
const FULL_SHA = /^[0-9a-f]{40}$/;

/** The commit a branch or tag moved to, when a spec moved it. */
export function mockMovedSha(): string | undefined {
  return dispatchKnobs().__scarabMockDispatchMoved;
}

export function mockDispatch(raw: string, key: string): Response {
  const knobs = dispatchKnobs();
  const body = JSON.parse(raw || "{}") as { ref?: string; sha?: string; params?: Record<string, unknown> };
  (knobs.__scarabMockDispatches ??= []).push(body);
  (knobs.__scarabMockDispatchKeys ??= []).push(key);
  if (key && startedKeys.has(key)) {
    return json({ id: RICH_RUN_ID, status: "running", created_at: now, already_started: true });
  }
  // A file input names an Upload or the run to reuse its file from; the
  // expired run's file is refused as the server refuses it.
  for (const [name, v] of Object.entries(body.params ?? {})) {
    const reuse = v as { from_run?: unknown };
    if (reuse && typeof reuse === "object" && reuse.from_run === FILE_EXPIRED_RUN_ID) {
      return new Response(
        `invalid launch parameters:\n  - \`${name}\`: the file of Run #98 has expired; upload the file again`,
        { status: 400 },
      );
    }
  }
  if (body.sha !== undefined && !FULL_SHA.test(body.sha)) {
    return new Response("`sha` must be a full commit SHA: 40 lowercase hex characters", { status: 400 });
  }
  const moved = knobs.__scarabMockDispatchMoved;
  if (moved && body.sha && body.sha !== moved && !FULL_SHA.test(body.ref ?? "")) {
    const name = (body.ref ?? "").replace(/^refs\/(heads|tags)\//, "");
    return json(
      {
        code: "dispatch_ref_moved",
        message: `\`${name}\` moved to ${moved.slice(0, 7)} since the form was read at ${body.sha.slice(0, 7)}; read the form again`,
      },
      { status: 409 },
    );
  }
  if (key) startedKeys.add(key);
  if (knobs.__scarabMockDispatchLost) {
    knobs.__scarabMockDispatchLost -= 1;
    throw new TypeError("Failed to fetch");
  }
  return json({ id: RICH_RUN_ID, status: "pending" }, { status: 201 });
}

// A spec shows the notices of a run treated as code from a fork by setting
// `window.__scarabMockSecretsWithheld` to a step id before the app boots: the
// ENVIRONMENT GATE run, and that step of it, say the step gets none of its
// secrets and no credential for its cloud identity.
export function withSecretsWithheld(run: RunStatusDto): RunStatusDto {
  const step = (globalThis as unknown as { __scarabMockSecretsWithheld?: string }).__scarabMockSecretsWithheld;
  if (!step) return run;
  const withheld = [
    {
      kind: "secrets",
      cause: "fork_code",
      reason: "the run is treated as code from a fork, so this step gets none of the secrets it declares: `DEPLOY_TOKEN`",
    },
    {
      kind: "cloud_identity",
      cause: "fork_code",
      reason:
        "the run is treated as code from a fork, so this step gets no credential for cloud identity `deploy-aws`",
    },
  ];
  return {
    ...run,
    secrets_withheld: true,
    withheld: withheld.map(({ kind, cause }) => ({ kind, cause, steps: [step] })),
    steps: run.steps.map((s) => (s.id === step ? { ...s, secrets_withheld: true, withheld } : s)),
  };
}

// ── /v1/repos (dashboard: first 4 → "most active" cards; count → "repos · 7")
export const proj = (project: string, mins: number | null) => ({
  org: "acme",
  project,
  name: project,
  owner: "acme",
  repo_url: `https://github.com/acme/${project}`,
  connection_id: "gh-acme",
  last_run_at: mins == null ? null : ago(mins * 60000),
  unreachable_since: null as number | null,
});
export const projects = [
  proj("scarab", 3),
  proj("orders-api", 21),
  proj("inventory-svc", 48),
  proj("edge-gateway", 120),
  proj("billing", 9),
  // Removed from the GitHub App's installation two days ago: kept, and
  // marked unreachable on its page, the org page and Connections.
  { ...proj("messaging", 300), unreachable_since: ago(2 * 24 * 60 * 60000) },
  proj("scarab-infra", null),
];

// ── /v1/runs (waiting on a gate: 2 suspended + 1 running with a reached gate) ─
const summary = (
  o: Partial<RunSummaryDto> & Pick<RunSummaryDto, "id" | "status">,
): RunSummaryDto => ({
  duration_ms: 0,
  created_at: ago(60000),
  deploy: false,
  ...o,
});
export const runs = [
  summary({
    id: "01984f10a1b24c7e8f0012ab34cd56ef",
    status: "suspended",
    org: "acme",
    project: "scarab",
    created_at: ago(12 * 60000),
    waiting_gates: [{ step: "approve", key: mockStepKey("approve"), kind: "manual", since: ago(10 * 60000) }],
    waiting_for: { step: "approve", kind: "manual" },
  }),
  summary({
    id: "01984f22bb334d8e9a1122cd44ef6600",
    status: "suspended",
    org: "acme",
    project: "billing",
    created_at: ago(27 * 60000),
    waiting_gates: [{ step: "release", key: mockStepKey("release"), kind: "manual", since: ago(20 * 60000) }],
    waiting_for: { step: "release", kind: "environment_approval" },
  }),
  // git-bug c489346: a gate holds only its dependents, so this run is still
  // `running` (its `version` sibling runs) while its `approve` gate waits.
  summary({
    id: "01984f35cc445e9fab2233de55f07711",
    status: "running",
    org: "acme",
    project: "orders-api",
    created_at: ago(6 * 60000),
    waiting_gates: [{ step: "approve", key: mockStepKey("approve"), kind: "manual", since: ago(4 * 60000) }],
  }),
  // A running run with no reached gate: not in the inbox.
  summary({
    id: "01984f40dd556fa0bc3344ef66018822",
    status: "running",
    org: "acme",
    project: "inventory-svc",
    created_at: ago(2 * 60000),
  }),
];
/** The `/v1/runs` fixture, for no-DOM tests of what the dashboard derives. */
export { runs as mockRuns };

// ── per-repo run strips (dashboard cards) — status+duration_ms drive bars ────
// Tune succeeded/failed ratios to the "N% pass" shown per card.
// Headlines for the filler runs, so every row reads like a real one.
const STRIP_TITLES = [
  "Retry flaky upload in the artifact step",
  "Bump tokio to 1.41",
  "Cache cargo registry between runs",
  "Split integration tests by crate",
  "Pin the base image by digest",
  "Fix timezone in the nightly report",
  "Drop the unused staging secret",
];
export const strip = (pattern: string, first = 120): { runs: RunSummaryDto[] } =>
  ({
    runs: pattern.split("").map((c, i) => ({
      id: `r${i}`,
      run_number: first - i,
      sha: (0x9e3779b1 * (first - i)).toString(16).padStart(8, "0").slice(-7) + "0".repeat(33),
      trigger_kind: "push",
      trigger_title: STRIP_TITLES[i % STRIP_TITLES.length],
      // Pushes land on main, with every fourth on a feature branch, by one
      // of three people, so a row names its branch and its author.
      git_ref: i % 4 === 1 ? "refs/heads/feat/cache-registry" : "refs/heads/main",
      actor: ["a.kim", "m.diaz", "j.rao"][i % 3],
      status: c === "x" ? "failed" : c === "c" ? "cancelled" : "succeeded",
      ...(c === "x" ? { failed_step: "test", failed_steps_count: 1 } : {}),
      duration_ms: 40000 + ((i * 37) % 11) * 22000,
      created_at: ago((i + 1) * 900000),
      // Every third run is a deploy — marked `deploy: true`, with an
      // `environment:` — so the runs list's pipeline/environment/deploys
      // filters have something to offer.
      pipeline: i % 3 === 2 ? "deploy" : "ci",
      deploy: i % 3 === 2,
      ...(i % 3 === 2 ? { environment: i % 2 ? "production" : "staging" } : {}),
    })),
  });
// Two of scarab's runs were started by its nightly schedule (trigger kind
// `cron`, titled with the expression, as the server records them), so the
// Runs tab's scheduled filter and the Schedules tab's Runs link have rows.
const scarabRuns = strip("ooxooooxooxooo");
for (const i of [3, 7]) {
  Object.assign(scarabRuns.runs[i]!, {
    trigger_kind: "cron",
    trigger_title: "0 2 * * *",
    pipeline: "nightly",
    actor: null,
  });
}
// The newest of scarab's runs, above the filler: pull request #131 pushed
// three times (each newer push cancelled the Run before it), a deploy held
// at its Environment's approval, a Run held at a manual gate, and a failed
// Run whose two plan cells failed. The last three open the run fixtures
// below and in rich-runs.ts; the pull request #131 Runs have no run page in the mock.
const pr131 = (o: Partial<RunSummaryDto> & Pick<RunSummaryDto, "id" | "status">): RunSummaryDto => ({
  trigger_kind: "pull_request",
  git_ref: "refs/pull/131/head",
  pr_number: 131,
  origin_pr_base: "main",
  origin_pr_head: "feat/shared-postgres",
  actor: "a.kim",
  trigger_title: "Wire shared postgres into the integration suite",
  duration_ms: 0,
  created_at: 0,
  pipeline: "ci",
  deploy: false,
  ...o,
});
scarabRuns.runs.unshift(
  pr131({
    id: "0190f8a2000071fb8c00c0ffee000003",
    status: "running",
    run_number: 155,
    sha: "e4d3c2b1a0f9e8d7c6b5a4f3e2d1c0b9a8f7e6d5",
    created_at: ago(90_000),
  }),
  pr131({
    id: "0190f8a2000071fb8c00c0ffee000002",
    status: "cancelled",
    run_number: 154,
    sha: "d3c2b1a0f9e8d7c6b5a4f3e2d1c0b9a8f7e6d5c4",
    duration_ms: 70_000,
    created_at: ago(4 * 60_000),
    replaced_by: "0190f8a2000071fb8c00c0ffee000003",
  }),
  pr131({
    id: "0190f8a2000071fb8c00c0ffee000001",
    status: "cancelled",
    run_number: 153,
    sha: "c2b1a0f9e8d7c6b5a4f3e2d1c0b9a8f7e6d5c4b3",
    duration_ms: 95_000,
    created_at: ago(7 * 60_000),
    replaced_by: "0190f8a2000071fb8c00c0ffee000002",
  }),
  pr131({
    id: ENV_GATE_RUN_ID,
    status: "suspended",
    run_number: 152,
    trigger_kind: "push",
    git_ref: "refs/heads/main",
    pr_number: null,
    origin_pr_base: null,
    origin_pr_head: null,
    trigger_title: "Deploy 7c1e2d4 to production",
    sha: "7c1e2d4f5a6b7c8d9e0f1a2b3c4d5e6f7a8b9c0d",
    created_at: ago(5 * 60_000),
    pipeline: "deploy",
    deploy: true,
    environment: "production",
    waiting_for: { step: "environment-approval", kind: "environment_approval" },
  }),
  pr131({
    id: RICH_RUN_ID,
    status: "suspended",
    run_number: 147,
    sha: "7c2e91d04b8a3f5e6d1c0b9a87654321fedcba98",
    created_at: ago(9 * 60_000),
    pipeline: "release",
    waiting_for: { step: "approve", kind: "manual" },
  }),
  pr131({
    id: MATRIX_RUN_ID,
    status: "failed",
    run_number: 33,
    git_ref: "refs/pull/2949/head",
    pr_number: 2949,
    origin_pr_base: "develop",
    origin_pr_head: "feature/cluster-module",
    actor: "thulasi",
    trigger_title: "Smoke-run the plan pipelines on the new cluster module",
    sha: "15f2297b9c0d1e2f3a4b5c6d7e8f9a0b1c2d3e4f",
    duration_ms: 11 * 60_000,
    created_at: ago(12 * 60_000),
    pipeline: "tofu-plan",
    failed_step: "plan[cluster=acme-production,phase=aws-post-cluster]",
    failed_steps_count: 2,
  }),
);
// Three of orders-api's failed Runs were stopped at a gate: a.kim rejected
// one (it reads Rejected and opens the REJECTED run), an agent acting for
// m.diaz rejected one, and nobody answered the third within 30 minutes.
const ordersRuns = strip("oxooxooxooooo");
const gateStops: [number, Partial<RunSummaryDto>][] = [
  [
    1,
    {
      id: REJECTED_RUN_ID,
      failed_gate: { step: "approve", outcome: "rejected", by: "a.kim", reason: "the change window is closed" },
    },
  ],
  [
    4,
    {
      failed_gate: {
        step: "approve",
        outcome: "rejected",
        by: "m.diaz",
        reason: "error budget spent this week",
        via: { token_kind: "oauth", token_id: "tok_90ff31", plugin_installation: "inst_8f3a91c2", plugin_name: "deploy-guard" },
      },
    },
  ],
  [
    7,
    {
      failed_gate: { step: "approve", outcome: "expired", reason: "not released within 1800s of its needs finishing" },
    },
  ],
];
for (const [i, o] of gateStops) Object.assign(ordersRuns.runs[i]!, { failed_step: "approve", ...o });
export const repoRuns: Record<string, ReturnType<typeof strip>> = {
  scarab: scarabRuns, // ~64% pass window near the older tail
  "orders-api": ordersRuns,
  "inventory-svc": strip("oxoxooxxooxoo"), // ~50%
  "edge-gateway": strip("ooooooooxoooo"), // ~93%
  // matches its last_run_at: null above — the empty-state repo (ponder scene)
  "scarab-infra": { runs: [] },
};
// A gentler pass mix so the shown percentages land ~64/64/50/93 like the
// original: recompute deterministically by fixed strings above (close enough).

// ── run manifests (`GET /v1/runs/{id}/manifest`) ───────────────────────────
// The Pipeline file each run was created from, as recorded at creation. The
// matrix run invokes the clone library; the retries run predates recording,
// and any other run answers the same way.
export const runManifests: Record<string, RunManifestDto> = {
  [RUN_ID]: {
    recorded: true,
    path: ".scarab/ci.yaml",
    sha: "3f9a1c2d9e8b7a6c5d4e3f2a1b0c9d8e4f5a6b7c",
    source: `name: ci
on:
  push: { branches: [main] }
  pull_request: {}
steps:
  - id: clone
    image: alpine/git:2.45.2
    command: [git, clone, --depth=1, "\${{ event.clone_url }}", /workspace/src]
  - id: build
    image: rust:1.97
    needs: [clone]
    command: [cargo, build, --release, --locked]
  - id: test
    image: rust:1.97
    needs: [build]
    command: [cargo, nextest, run, --workspace]
`,
    invoked: [],
  },
  [MATRIX_RUN_ID]: {
    recorded: true,
    path: ".scarab/tofu-plan.yaml",
    sha: "15f2297b9c0d1e2f3a4b5c6d7e8f9a0b1c2d3e4f",
    source: `name: tofu-plan
on:
  pull_request: { branches: [develop] }
steps:
  - id: checkout
    invoke: lib:scarab-ci::source::clone
    with: { depth: "1" }
  - id: plan
    image: ghcr.io/opentofu/opentofu:1.8.3
    needs: [checkout]
    matrix:
      cluster: [acme-shared-tools-eu-1, acme-production, acme-staging]
      phase: [aws-cluster, aws-post-cluster]
    retry: { attempts: 2 }
    command:
      - sh
      - -c
      - |
        cd live/\${{ matrix.cluster }}/\${{ matrix.phase }}
        tofu init -input=false
        tofu plan -input=false -out=/scarab/artifacts/plan.bin
`,
    invoked: [
      {
        kind: "library",
        name: "scarab-ci::source::clone",
        source: "github.com/scarab-ci/source//clone.yaml@ac8c661a4e0f3b2d9c7a5e1f0b6d4c2a8e9f7b13",
        content_hash: "9d4b1e7c3a2f8e6d5c4b3a2f1e0d9c8b7a6f5e4d3c2b1a0f9e8d7c6b5a4f3e2d",
        steps: ["checkout/git"],
      },
    ],
  },
  [RETRIES_RUN_ID]: { recorded: false, invoked: [] },
};

// ── run detail ──────────────────────────────────────────────────────────────
export const runStatus: RunStatusDto = {
  id: RUN_ID,
  status: "running",
  run_number: 142,
  pipeline: "ci",
  trigger_title: "Add exponential backoff to step retries",
  origin_pr_base: "main",
  origin_pr_head: "feature/step-backoff",
  params: {},
  // A live run is not on the retention clock at all (a non-terminal
  // run is never GC-eligible), so no expiry is promised and nothing is pinned.
  snapshot_retention: { retention_days: 14, expired: false, pinned: false },
  steps: [
    {
      id: "clone",
      status: "succeeded",
      attempts: 1,
      needs: [],
      attempt_list: [
        { id: "a1", started_at: ago(325000), finished_at: ago(298000), failed: false, outcome: "succeeded" },
      ],
    },
    {
      id: "build",
      status: "succeeded",
      attempts: 2,
      needs: ["clone"],
      attempt_list: [
        { id: "a1", started_at: ago(297000), finished_at: ago(260000), failed: true, failure: "step", outcome: "failed" },
        { id: "a2", started_at: ago(250000), finished_at: ago(190000), failed: false, outcome: "succeeded" },
      ],
    },
    {
      id: "test",
      status: "running",
      attempts: 1,
      needs: ["build"],
      attempt_list: [{ id: "a1", started_at: ago(190000), finished_at: null, failed: false, outcome: "running" }],
    },
  ],
};

// events (text/event-stream body) — trigger provenance + step timing.
export const sse = (run: string) => (at: number, kind: unknown) =>
  `data: ${JSON.stringify({ version: 1, run, at, kind })}\n\n`;
const ev = sse(RUN_ID);
export const eventsBody = [
  ev(ago(330000), {
    Raw: {
      trigger: {
        event: {
          kind: "pull_request",
          sha: "3f9a1c2d9e8b7a6c5d4e3f2a1b0c9d8e",
          repo: { owner: "acme", name: "scarab" },
          number: 128,
          fork: false,
        },
      },
      actor: "a.kim",
    },
  }),
  ev(ago(325000), { AttemptStarted: { step: "clone", attempt: "a1" } }),
  ev(ago(298000), { AttemptFinished: { step: "clone", attempt: "a1" } }),
  ev(ago(297000), { AttemptStarted: { step: "build", attempt: "a1" } }),
  ev(ago(260000), { AttemptFinished: { step: "build", attempt: "a1", failure: "step" } }),
  ev(ago(250000), { AttemptStarted: { step: "build", attempt: "a2" } }),
  ev(ago(190000), { AttemptFinished: { step: "build", attempt: "a2" } }),
  ev(ago(190000), { AttemptStarted: { step: "test", attempt: "a1" } }),
].join("");

// ── the GATES run ──────────────────────────────────────────────
//   bump        ✓ → live        external gate WAITING
//   bump-canary ✓ → live-canary external gate PASSED (with a reason)
//   bump-eu     ✓ → live-eu     external gate FAILED (released with passed:false)
//   smoke       needs live (not reached)
//   sign-off    manual gate two people approved
//   coverage    ✓ → approve-coverage manual gate APPROVED BY CONDITION
//   trivy       ✗ in the Check lane `security` → approve-vulns manual gate
//               WAITING: its condition read a result trivy did not publish
//   publish     needs both (not reached)
const externalGate = (id: string, needs: string, status: string, a1: number, outcome: string) => ({
  id,
  status,
  attempts: 1,
  needs: [needs],
  gate: "external",
  attempt_list: [
    {
      id: "a1",
      started_at: ago(a1),
      // A gate that still waits has not finished; a resolved one closed a minute in.
      finished_at: outcome === "running" ? null : ago(a1) + 60_000,
      failed: outcome === "failed",
      ...(outcome === "failed"
        ? { failure: "gate", failure_detail: "ImagePullBackOff: sha-a1b2c3d not found in registry" }
        : {}),
      outcome,
    },
  ],
});
const gatesBump = (id: string, at: number) => ({
  id,
  // The step that changes what is live — its pipeline marks it `deploy: true`.
  deploy: true,
  status: "succeeded",
  attempts: 1,
  needs: [],
  attempt_list: [{ id: "a1", started_at: ago(at), finished_at: ago(at) + 50_000, failed: false, outcome: "succeeded" }],
});
export const gatesRunStatus: RunStatusDto = {
  id: GATES_RUN_ID,
  status: "suspended",
  run_number: 58,
  pipeline: "deploy",
  trigger_title: "Deploy sha-a1b2c3d to production",
  origin_pr_base: null,
  params: {},
  snapshot_retention: { retention_days: 14, expired: false, pinned: false },
  check_lanes: [{ name: "security", verdict: "failed", failed: ["trivy"] }],
  steps: [
    gatesBump("bump", 5 * min),
    externalGate("live", "bump", "pending", 4 * min, "running"),
    gatesBump("bump-canary", 5 * min),
    {
      ...externalGate("live-canary", "bump-canary", "succeeded", 4 * min, "succeeded"),
      gate_resolution: {
        passed: true,
        reason: "sha-a1b2c3d live on edge-canary: Healthy · Synced",
        at: ago(3 * min),
        attempt: "a1",
      },
    },
    gatesBump("bump-eu", 5 * min),
    {
      ...externalGate("live-eu", "bump-eu", "failed", 4 * min, "failed"),
      gate_resolution: {
        passed: false,
        reason: "ImagePullBackOff: sha-a1b2c3d not found in registry",
        at: ago(2 * min),
        attempt: "a1",
      },
    },
    { id: "smoke", status: "pending", attempts: 0, needs: ["live"], attempt_list: [] },
    // A manual gate two people approved, one of them through a plugin: its
    // node and its Activity rows name them.
    {
      id: "sign-off",
      status: "succeeded",
      attempts: 1,
      needs: ["bump"],
      gate: "manual",
      attempt_list: [
        { id: "a1", started_at: ago(4 * min), finished_at: ago(3 * min + 30_000), failed: false, outcome: "succeeded" },
      ],
      gate_resolution: { passed: true, reason: "released", at: ago(3 * min + 30_000), attempt: "a1" },
    },
    gatesBump("coverage", 5 * min),
    // Its approve_when was true when it was reached: approved by condition.
    {
      id: "approve-coverage",
      status: "succeeded",
      attempts: 1,
      needs: ["coverage"],
      gate: "manual",
      approve_when: "outputs.coverage.percent >= 80",
      attempt_list: [
        { id: "a1", started_at: ago(4 * min + 9000), finished_at: ago(4 * min + 9000), failed: false, outcome: "succeeded" },
      ],
      gate_resolution: { passed: true, reason: "approved by its condition", at: ago(4 * min + 9000), attempt: "a1" },
      gate_condition: {
        approved: true,
        expression: "outputs.coverage.percent >= 80",
        values: { "outputs.coverage.percent": 91.2 },
      },
    },
    // Trivy found something and exited 1. It counts toward the Check lane
    // `security`, so that lane fails and the Run goes on; it published no
    // result, so the gate waits for a person.
    {
      id: "trivy",
      status: "failed",
      allowed_failure: true,
      check_lane: "security",
      attempts: 1,
      needs: [],
      attempt_list: [
        {
          id: "a1",
          started_at: ago(5 * min),
          finished_at: ago(4 * min + 9000),
          failed: true,
          failure: "step",
          exit_code: 1,
          outcome: "failed",
        },
      ],
    },
    {
      id: "approve-vulns",
      status: "pending",
      attempts: 1,
      needs: ["trivy"],
      gate: "manual",
      approve_when: "outputs.trivy.critical == 0",
      attempt_list: [{ id: "a1", started_at: ago(4 * min + 9000), finished_at: null, failed: false, outcome: "running" }],
      gate_condition: {
        approved: false,
        expression: "outputs.trivy.critical == 0",
        values: {},
        reason: "`outputs.trivy.critical` has no value",
      },
    },
    { id: "publish", status: "pending", attempts: 0, needs: ["approve-coverage", "approve-vulns"], attempt_list: [] },
    // A matrix need read whole: one leg plans a change, so the condition is
    // false, and the gate bar shows the list it read in its own box.
    ...["base", "app"].map((phase) => ({
      id: `migrate[phase=${phase}]`,
      status: "succeeded",
      attempts: 1,
      needs: [],
      attempt_list: [
        { id: "a1", started_at: ago(5 * min), finished_at: ago(4 * min + 20_000), failed: false, outcome: "succeeded" },
      ],
    })),
    {
      id: "approve-migrate",
      status: "pending",
      attempts: 1,
      needs: ["migrate[phase=base]", "migrate[phase=app]"],
      gate: "manual",
      approve_when: "outputs.migrate.all(i, i.status == 'succeeded' && i.results.changes == 0)",
      attempt_list: [{ id: "a1", started_at: ago(4 * min + 9000), finished_at: null, failed: false, outcome: "running" }],
      gate_condition: {
        approved: false,
        expression: "outputs.migrate.all(i, i.status == 'succeeded' && i.results.changes == 0)",
        values: {
          "outputs.migrate": [
            { matrix: { phase: "base" }, results: { changes: 0 }, status: "succeeded" },
            { matrix: { phase: "app" }, results: { changes: 4 }, status: "succeeded" },
          ],
        },
      },
    },
    // The plan found no change, so the gate's skip_when skipped it, and the
    // apply behind it with it.
    {
      id: "plan-infra",
      status: "succeeded",
      attempts: 1,
      needs: [],
      attempt_list: [
        { id: "a1", started_at: ago(5 * min), finished_at: ago(4 * min + 20_000), failed: false, outcome: "succeeded" },
      ],
    },
    {
      id: "approve-apply",
      status: "skipped",
      attempts: 0,
      needs: ["plan-infra"],
      gate: "manual",
      attempt_list: [],
      skip_when: "outputs['plan-infra'].changes == 0",
      skip_condition: {
        state: "skipped",
        expression: "outputs['plan-infra'].changes == 0",
        values: { "outputs['plan-infra'].changes": 0 },
      },
    },
    {
      id: "apply-infra",
      status: "skipped",
      deploy: true,
      attempts: 0,
      needs: ["approve-apply"],
      attempt_list: [],
      skipped_by_condition_need: "approve-apply",
    },
  ],
};
const gev = sse(GATES_RUN_ID);
export const gatesEventsBody = [
  gev(ago(5 * min + 5000), {
    Raw: {
      trigger: {
        event: {
          kind: "manual",
          actor: "a.kim",
          branch: "main",
          ref: "refs/heads/main",
          sha: "a1b2c3d4e5f60718293a4b5c6d7e8f90",
          repo: { owner: "acme", name: "edge-gateway" },
        },
      },
      actor: "a.kim",
    },
  }),
  ...["bump", "bump-canary", "bump-eu"].flatMap((s) => [
    gev(ago(5 * min), { AttemptStarted: { step: s, attempt: "a1" } }),
    gev(ago(4 * min + 10000), { AttemptFinished: { step: s, attempt: "a1" } }),
    gev(ago(4 * min + 9000), { StepTransitioned: { step: s, from: "Running", to: "Succeeded" } }),
  ]),
  ...["live", "live-canary", "live-eu"].map((s) =>
    gev(ago(4 * min), { AttemptStarted: { step: s, attempt: "a1" } }),
  ),
  gev(ago(5 * min), { AttemptStarted: { step: "coverage", attempt: "a1" } }),
  gev(ago(4 * min + 10000), { AttemptFinished: { step: "coverage", attempt: "a1" } }),
  gev(ago(4 * min + 9000), { StepTransitioned: { step: "coverage", from: "Running", to: "Succeeded" } }),
  gev(ago(4 * min + 9000), { AttemptStarted: { step: "approve-coverage", attempt: "a1" } }),
  gev(ago(4 * min + 9000), { AttemptFinished: { step: "approve-coverage", attempt: "a1" } }),
  gev(ago(4 * min + 9000), {
    GateResolved: {
      step: "approve-coverage",
      attempt: "a1",
      passed: true,
      reason: "approved by its condition",
      condition: { expression: "outputs.coverage.percent >= 80", values: { "outputs.coverage.percent": 91.2 } },
    },
  }),
  gev(ago(4 * min + 9000), { StepTransitioned: { step: "approve-coverage", from: "Pending", to: "Succeeded" } }),
  gev(ago(5 * min), { AttemptStarted: { step: "trivy", attempt: "a1" } }),
  gev(ago(4 * min + 9000), { AttemptFinished: { step: "trivy", attempt: "a1", failure: "step" } }),
  gev(ago(4 * min + 9000), { StepTransitioned: { step: "trivy", from: "Running", to: "Failed" } }),
  gev(ago(4 * min + 9000), { AttemptStarted: { step: "approve-vulns", attempt: "a1" } }),
  gev(ago(4 * min + 9000), {
    Raw: {
      event: "GateConditionNotApproved",
      step: "approve-vulns",
      condition: { expression: "outputs.trivy.critical == 0", values: {} },
      reason: "`outputs.trivy.critical` has no value",
    },
  }),
  gev(ago(5 * min), { AttemptStarted: { step: "plan-infra", attempt: "a1" } }),
  gev(ago(4 * min + 20_000), { AttemptFinished: { step: "plan-infra", attempt: "a1" } }),
  gev(ago(4 * min + 20_000), { StepTransitioned: { step: "plan-infra", from: "Running", to: "Succeeded" } }),
  gev(ago(4 * min + 20_000), {
    Raw: {
      event: "StepSkippedByCondition",
      step: "approve-apply",
      condition: {
        expression: "outputs['plan-infra'].changes == 0",
        values: { "outputs['plan-infra'].changes": 0 },
      },
    },
  }),
  gev(ago(4 * min + 20_000), { StepTransitioned: { step: "approve-apply", from: "Pending", to: "Skipped" } }),
  gev(ago(4 * min + 20_000), { StepTransitioned: { step: "apply-infra", from: "Pending", to: "Skipped" } }),
  gev(ago(4 * min), { AttemptStarted: { step: "sign-off", attempt: "a1" } }),
  gev(ago(3 * min + 40_000), { GateApproved: { step: "sign-off", by: "a.kim" } }),
  gev(ago(3 * min + 30_000), {
    GateApproved: {
      step: "sign-off",
      by: "m.diaz",
      via: { token_kind: "oauth", token_id: "tok_90ff31", plugin_installation: "inst_8f3a91c2" },
    },
  }),
  gev(ago(3 * min + 30_000), { GateReleased: { step: "sign-off" } }),
  gev(ago(3 * min + 30_000), { AttemptFinished: { step: "sign-off", attempt: "a1" } }),
  gev(ago(3 * min + 30_000), {
    GateResolved: { step: "sign-off", attempt: "a1", passed: true, reason: "released" },
  }),
  gev(ago(3 * min + 30_000), { StepTransitioned: { step: "sign-off", from: "Pending", to: "Succeeded" } }),
  gev(ago(3 * min), { AttemptFinished: { step: "live-canary", attempt: "a1" } }),
  gev(ago(3 * min), {
    GateResolved: {
      step: "live-canary",
      attempt: "a1",
      passed: true,
      reason: "sha-a1b2c3d live on edge-canary: Healthy · Synced",
    },
  }),
  gev(ago(2 * min), { AttemptFinished: { step: "live-eu", attempt: "a1", failure: "gate" } }),
  gev(ago(2 * min), {
    GateResolved: {
      step: "live-eu",
      attempt: "a1",
      passed: false,
      reason: "ImagePullBackOff: sha-a1b2c3d not found in registry",
    },
  }),
].join("");

// ── the REJECTED run ─────────────────────────────────────────────────────────
//   build ✓ → approve (manual gate, rejected by a.kim) → ship (skipped)
export const rejectedRunStatus: RunStatusDto = {
  id: REJECTED_RUN_ID,
  status: "failed",
  run_number: 119,
  pipeline: "ci",
  trigger_title: "Bump tokio to 1.41",
  origin_pr_base: null,
  params: {},
  snapshot_retention: { retention_days: 14, expired: false, pinned: false },
  rejection: { step: "approve", outcome: "rejected", by: "a.kim", reason: "the change window is closed" },
  steps: [
    {
      id: "build",
      status: "succeeded",
      attempts: 1,
      needs: [],
      privileged_placement: { profile: "shed", added: true, because: ["privileged"] },
      attempt_list: [
        { id: "a1", started_at: ago(32 * min), finished_at: ago(30 * min), failed: false, outcome: "succeeded" },
      ],
    },
    {
      id: "approve",
      status: "failed",
      attempts: 1,
      needs: ["build"],
      gate: "manual",
      attempt_list: [{ id: "a1", started_at: ago(30 * min), finished_at: ago(28 * min), failed: true, outcome: "failed" }],
      gate_resolution: { passed: false, reason: "the change window is closed", by: "a.kim", at: ago(28 * min), attempt: "a1" },
    },
    { id: "ship", status: "skipped", attempts: 0, needs: ["approve"], attempt_list: [] },
  ],
};
// The FILE run's status: one step that read the file.
export const fileRunStatus: RunStatusDto = {
  id: FILE_RUN_ID,
  status: "succeeded",
  run_number: 121,
  pipeline: "release-notes",
  trigger_title: "Notes for 0.8.1",
  origin_pr_base: null,
  params: {
    notes: {
      filename: "release.md",
      size: 1234,
      sha256: "3f0c6d2b9a8e7f1c4d5b6a7e8f9c0d1b2a3e4f5c6d7b8a9e0f1c2d3b4a5e6f7c",
    },
    version: "0.8.1",
  } as unknown as RunStatusDto["params"],
  snapshot_retention: { retention_days: 14, expired: false, pinned: false },
  steps: [
    {
      id: "publish",
      status: "succeeded",
      attempts: 1,
      needs: [],
      attempt_list: [
        { id: "a1", started_at: ago(12 * min), finished_at: ago(11 * min), failed: false, outcome: "succeeded" },
      ],
    },
  ],
};

const rjv = sse(REJECTED_RUN_ID);
export const rejectedEventsBody = [
  rjv(ago(32 * min + 5000), {
    Raw: {
      trigger: {
        event: {
          kind: "push",
          branch: "main",
          ref: "refs/heads/main",
          sha: "4f1c2a9e0d7b6a5f4e3d2c1b0a9f8e7d6c5b4a3f",
          repo: { owner: "acme", name: "orders-api" },
        },
      },
      actor: "m.diaz",
    },
  }),
  rjv(ago(32 * min), { AttemptStarted: { step: "build", attempt: "a1" } }),
  rjv(ago(30 * min), { AttemptFinished: { step: "build", attempt: "a1" } }),
  rjv(ago(30 * min), { StepTransitioned: { step: "build", from: "Running", to: "Succeeded" } }),
  rjv(ago(30 * min), { AttemptStarted: { step: "approve", attempt: "a1" } }),
  rjv(ago(28 * min), { AttemptFinished: { step: "approve", attempt: "a1", failure: "gate" } }),
  rjv(ago(28 * min), {
    GateResolved: { step: "approve", attempt: "a1", passed: false, reason: "the change window is closed", by: "a.kim" },
  }),
  rjv(ago(28 * min), { StepTransitioned: { step: "approve", from: "Pending", to: "Failed" } }),
  rjv(ago(28 * min), { StepTransitioned: { step: "ship", from: "Pending", to: "Skipped" } }),
  rjv(ago(28 * min), { RunTransitioned: { from: "Running", to: "Failed" } }),
].join("");

// ── the ENVIRONMENT GATE run ────────────────────────────────────────────────
//   build ✓ → qa (plain manual gate, waiting) → smoke
//         ✓ → environment-approval (added by production, waiting) → ship (deploy)
// Approving `qa` releases it. Approving `environment-approval` records the
// approval and answers that the wait timer releases it in five minutes.
const envGate = (id: string, approval: boolean, extra: Record<string, unknown> = {}) => ({
  id,
  status: "pending",
  attempts: 1,
  needs: ["build"],
  gate: "manual",
  ...(approval ? { environment_approval_gate: true, approvers_needed: true } : {}),
  attempt_list: [{ id: "a1", started_at: ago(3 * min), finished_at: null, failed: false, outcome: "running" }],
  ...extra,
});
/** What the build step was launched with, by name. */
const BUILD_GIVEN = {
  secrets: ["NPM_TOKEN"],
  cloud_identities: [{ name: "aws-app-secrets-read", id: "cit4g7e2t5s3a6c4c7o2u5n3t6", target: "web" }],
  forge_token: { repository: "acme/scarab", access: "read", minted: true },
};
export const envGateRunStatus: RunStatusDto = {
  id: ENV_GATE_RUN_ID,
  status: "suspended",
  run_number: 152,
  pipeline: "deploy",
  trigger_title: "Deploy 7c1e2d4 to production",
  origin_pr_base: null,
  params: {},
  snapshot_retention: { retention_days: 14, expired: false, pinned: false },
  environment: { name: "production", display_name: "Production" },
  steps: [
    {
      id: "build",
      status: "succeeded",
      attempts: 1,
      needs: [],
      attempt_list: [
        { id: "a1", started_at: ago(5 * min), finished_at: ago(3 * min + 10000), failed: false, outcome: "succeeded" },
      ],
      credentials: BUILD_GIVEN,
    },
    envGate("qa", false),
    { id: "smoke", status: "pending", attempts: 0, needs: ["qa"], attempt_list: [] },
    envGate("environment-approval", true, {
      origin: [{ kind: "environment", name: "production", content_hash: "" }],
    }),
    {
      id: "ship",
      status: "pending",
      attempts: 0,
      deploy: true,
      needs: ["build", "environment-approval"],
      attempt_list: [],
    },
  ],
};
const egv = sse(ENV_GATE_RUN_ID);
export const envGateEventsBody = [
  egv(ago(5 * min + 5000), {
    Raw: {
      trigger: {
        event: {
          kind: "manual",
          actor: "a.kim",
          branch: "main",
          ref: "refs/heads/main",
          sha: "7c1e2d4f5a6b7c8d9e0f1a2b3c4d5e6f7a8b9c0d",
          repo: { owner: "acme", name: "scarab" },
        },
      },
      actor: "a.kim",
    },
  }),
  egv(ago(5 * min), { AttemptStarted: { step: "build", attempt: "a1" } }),
  egv(ago(5 * min), { Raw: { event: "StepCredentials", v: 1, step: "build", attempt: "a1", ...BUILD_GIVEN } }),
  egv(ago(3 * min + 10000), { AttemptFinished: { step: "build", attempt: "a1" } }),
  egv(ago(3 * min + 9000), { StepTransitioned: { step: "build", from: "Running", to: "Succeeded" } }),
  ...["qa", "environment-approval"].map((g) =>
    egv(ago(3 * min), { AttemptStarted: { step: g, attempt: "a1" } }),
  ),
].join("");

// The secret matrix behind a repo's Secrets key list carries the
// repo-default column ("") and inheritance origins: GHCR_TOKEN comes from the
// org (the `org` tag), SENTRY_DSN is a repo key that overrides the org's and is
// inherited in both environments (so its expanded lines fold them away),
// DATABASE_URL is a repo default overridden in both environments, and
// SLACK_WEBHOOK_URL is production-only with qa unset on purpose. Its
// environment columns are the org Environments the project may deploy into:
// production and qa, as `projectEnvironments` lists them.
// ── /v1/repos/acme/scarab/schedules: three `on: cron:` schedules ───────────
// The nightly one's last slot started a Run (the scarab run fixture); the
// weekly audit's last slot was missed, so it is also a refused row in the runs
// list, as the server records it; the docs one was added since its last slot,
// so it has not fired yet.
const DAY = 24 * 60 * min;
/** The next UTC slot at `hour`:00, on `weekday` (0 = Sunday) when given. */
function nextUtc(hour: number, weekday?: number): number {
  const d = new Date(now);
  d.setUTCHours(hour, 0, 0, 0);
  while (d.getTime() <= now || (weekday != null && d.getUTCDay() !== weekday)) {
    d.setTime(d.getTime() + DAY);
  }
  return d.getTime();
}
const SCHEDULE_SHA = "c4e1a9b27d3f8e6a5b4c3d2e1f0a9b8c7d6e5f4a";
export const schedules: ScheduleDto[] = [
  {
    pipeline: ".scarab/nightly.yaml",
    schedule: "0 2 * * *",
    next_fire_at: nextUtc(2),
    source_sha: SCHEDULE_SHA,
    last_fire: { schedule: "0 2 * * *", slot_at: nextUtc(2) - DAY, outcome: "run", run_id: RUN_ID },
  },
  {
    pipeline: ".scarab/audit.yaml",
    schedule: "0 6 * * 1",
    next_fire_at: nextUtc(6, 1),
    source_sha: SCHEDULE_SHA,
    last_fire: { schedule: "0 6 * * 1", slot_at: nextUtc(6, 1) - 7 * DAY, outcome: "missed" },
  },
  {
    pipeline: ".scarab/docs.yaml",
    schedule: "0 4 * * 0",
    next_fire_at: nextUtc(4, 0),
    source_sha: SCHEDULE_SHA,
    last_fire: null,
  },
];
const missedSlotMessage =
  "the slot was skipped: the forge rate-limited Scarab, so the default branch could not be read in time";
export const scheduleRefused: RefusedRunDto[] = [
  {
    id: 3,
    pipeline: ".scarab/audit.yaml",
    trigger_kind: "cron",
    title: "0 6 * * 1",
    reason_kind: "schedule",
    message: missedSlotMessage,
    created_at: nextUtc(6, 1) - 7 * DAY + 2 * min,
    errors: [{ kind: "other", message: missedSlotMessage }],
  },
];

// ── File inputs ──────────────────────────────────────────────────────────
// The upload endpoint (`POST …/uploads`): the mock's fake XMLHttpRequest
// (index.ts) answers with this, in the server's words. `?upload=` in the
// page URL picks a scene: `busy` answers every other try with 429 and
// `Retry-After: 2` (another upload of the person's in progress), so the card
// waits and sends again; `full` is the 429 for too many files held (no
// `Retry-After`); `unavailable` the 503 of a server with no object storage;
// `drop` loses the connection halfway; `slow` holds the upload at a third
// of the file, to see it running.
export function uploadScene(): string {
  return new URLSearchParams(window.location.search).get("upload") ?? "ok";
}
let uploads = 0;
let busyTries = 0;
export function mockUpload(
  search: string,
  size: number,
): { status: number; body: string; headers?: Record<string, string> } {
  const scene = uploadScene();
  if (scene === "busy" && busyTries++ % 2 === 0) {
    return {
      status: 429,
      body: "you have 1 files in progress on this server; wait for one to finish",
      headers: { "retry-after": "2" },
    };
  }
  if (scene === "full") {
    return {
      status: 429,
      body:
        "you hold as many files no Run has taken as allowed (16 files, 67108864 bytes together); " +
        "they are deleted 24 hours after upload",
    };
  }
  if (scene === "unavailable") {
    return { status: 503, body: "this server has no object storage, so it cannot store a file" };
  }
  const q = new URLSearchParams(search);
  const max = Number(q.get("max_size") ?? Infinity);
  if (size > max) {
    return {
      status: 413,
      body: JSON.stringify({ code: "upload_too_large", message: `the file is larger than the ${max} bytes this input takes` }),
    };
  }
  uploads += 1;
  return {
    status: 201,
    body: JSON.stringify({
      id: `upl_mock${uploads}`,
      filename: q.get("filename") ?? "file",
      size,
      sha256: "9b1d0f3c2a4e6d8f0b1c3e5a7d9f2b4c6e8a0d2f4b6c8e0a2c4e6f8a0b2d4f6e",
      expires_at: now + 24 * 60 * min,
    }),
  };
}

/** One run of the `release-notes` pipeline, triggered by a push to main, with
 * a file input. */
function fileRun(id: string, number: number, title: string, file: Record<string, unknown>, opts: {
  status: "succeeded" | "failed";
  at: number;
  expired?: boolean;
}): RunStatusDto {
  const sha = "3f0c6d2b9a8e7f1c4d5b6a7e8f9c0d1b2a3e4f5c6d7b8a9e0f1c2d3b4a5e6f7c";
  const fromRun = file.from_run as { id: string; number: number } | undefined;
  return {
    id,
    status: opts.status,
    run_number: number,
    pipeline: "release-notes",
    trigger_title: title,
    origin_pr_base: null,
    params: {
      notes: { filename: "release.md", size: 1234, sha256: sha, ...(fromRun ? { from_run: fromRun.id } : {}) },
      version: "0.8.1",
    } as unknown as RunStatusDto["params"],
    file_params: [
      { name: "notes", filename: "release.md", size: 1234, sha256: sha, path: "notes/release.md", ...file },
    ],
    snapshot_retention: opts.expired
      ? { retention_days: 14, expired: true, pinned: false, expires_at: ago(2 * 24 * 60 * min) }
      : { retention_days: 14, expired: false, pinned: false, expires_at: now + 13 * 24 * 60 * min },
    steps: [
      {
        id: "publish",
        status: opts.status,
        attempts: 1,
        needs: [],
        attempt_list: [
          {
            id: "a1",
            started_at: opts.at,
            finished_at: opts.at + min,
            failed: opts.status === "failed",
            outcome: opts.status,
          },
        ],
      },
    ],
  } as RunStatusDto;
}

// The FILE run's file_params; the REUSED run took it over; the EXPIRED one
// is past its retention.
Object.assign(fileRunStatus, {
  file_params: [
    {
      name: "notes",
      filename: "release.md",
      size: 1234,
      sha256: "3f0c6d2b9a8e7f1c4d5b6a7e8f9c0d1b2a3e4f5c6d7b8a9e0f1c2d3b4a5e6f7c",
      path: "notes/release.md",
      uploader: "a.kim",
      uploaded_at: ago(12 * min),
    },
  ],
});
export const fileReusedRunStatus = fileRun(
  FILE_REUSED_RUN_ID,
  126,
  "Notes for 0.8.1, again",
  { uploader: "a.kim", uploaded_at: ago(12 * min), from_run: { id: FILE_RUN_ID, number: 121 } },
  { status: "succeeded", at: ago(4 * min) },
);
export const fileExpiredRunStatus = fileRun(
  FILE_EXPIRED_RUN_ID,
  98,
  "Notes for 0.7.0",
  { uploader: "j.lee", uploaded_at: ago(17 * 24 * 60 * min) },
  { status: "failed", at: ago(16 * 24 * 60 * min), expired: true },
);

/** A run of the `rotate-password` pipeline: the server lists its secrets in
 * `secret_params`, never in `params`. */
export const secretRunStatus = {
  ...fileRun(SECRET_RUN_ID, 131, "Rotate the billing password", {}, { status: "failed", at: ago(15 * 24 * 60 * min) }),
  pipeline: "rotate-password",
  params: { options: "{}" },
  file_params: undefined,
  secret_params: [
    { name: "client_cert", shown: "a file of 1704 bytes", expired: true },
    { name: "db_creds", shown: "4 lines, 96 characters", expired: true },
    { name: "new_password", shown: "28 characters, ends in a1b2", expired: true },
  ],
} as unknown as RunStatusDto;

/** The events of a file run: a push to main, so "New run with these
 * inputs" reads the form at main. */
export function fileRunEvents(id: string, at: number): string {
  const e = sse(id);
  return [
    e(at - 5000, {
      Raw: {
        trigger: {
          event: {
            kind: "push",
            branch: "main",
            ref: "refs/heads/main",
            sha: MOCK_PIPELINE_SHA,
            repo: { owner: "acme", name: "scarab" },
          },
        },
        actor: "a.kim",
      },
    }),
    e(at, { AttemptStarted: { step: "publish", attempt: "a1" } }),
    e(at + min, { AttemptFinished: { step: "publish", attempt: "a1" } }),
  ].join("");
}

/** The 409 for a step whose secret input was deleted. */
export function secretExpiredRefusal(): Response {
  return json({ code: "secret_expired", message: "the secret input has expired; start a new Run" }, { status: 409 });
}

/** The 409 the server answers a Rerun, a Retry, Ask anyway or the rerun
 * preview of a run whose file has expired. */
export function fileExpiredRefusal(): Response {
  return json({ code: "file_expired", message: "the file has expired; start a new Run" }, { status: 409 });
}
