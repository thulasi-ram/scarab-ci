// The RICH, MATRIX and RETRIES runs (the Playwright walkthrough fixtures):
// their status, events, artifacts, results and services, and the log streams.
import { mockStepId } from "./step-keys";
import { type ArtifactDto, type RunStatusDto, type ServiceStatusDto, ago, min } from "./base";
import { MATRIX_RUN_ID, RETRIES_RUN_ID, RICH_RUN_ID, sse } from "./runs";

// ── the RICH run (Playwright walkthrough fixture) ───────────────────────────
// One run exercising every multi-take surface at once. Timeline:
//
//   version 1 (original run): clone@a1 ok → build@a1 ok → test@a1 in flight
//   ── a.kim reruns build (cascade: test, approve) at T-15m ─────────────────
//   version 2 (latest):       build@a2 failed → build@a3 ok (auto-retry)
//                             → test@a2 ok → approve gate waiting (manual)
//
// Evidence baked in: test@a1 is SUPERSEDED (in flight at the boundary, re-armed
// by the rerun); build@a1 is SHADOWED (an earlier success no longer of record);
// the latest take's build window is [a2, a3] → the attempts dropdown shows a
// failed try followed by a succeeding one; `postgres` is a SHARED service
// (peer node in the DAG services lane, dotted `uses` edge to test); `redis` is
// test's docked SIDECAR chip; the run is suspended on the manual `approve`
// gate; `build@a3` published one artifact of record.
export const richRunStatus: RunStatusDto = {
  id: RICH_RUN_ID,
  status: "suspended",
  run_number: 147,
  pipeline: "release",
  trigger_title: "Wire shared postgres into the integration suite",
  origin_pr_base: null,
  // The generated schema types params opaquely; the values are plain JSON.
  // `channel: edge` is an option the pipeline has since removed, so a new run
  // with these inputs starts `channel` from its default.
  params: { version: "0.8.1", channel: "edge", parallelism: 8, sign_images: true, dry_run: false } as unknown as RunStatusDto["params"],
  // Suspended on a gate, so likewise never GC-eligible regardless of age
  // — but PINNED, to render the "keep this run's snapshots" state.
  snapshot_retention: {
    retention_days: 14,
    expired: false,
    pinned: true,
    pinned_by: "priya",
    pinned_at: ago(120000),
  },
  steps: [
    {
      id: "clone",
      status: "succeeded",
      attempts: 1,
      needs: [],
      attempt_list: [
        { id: "a1", started_at: ago(25 * min), finished_at: ago(24 * min + 45000), failed: false, outcome: "succeeded" },
      ],
    },
    {
      id: "build",
      status: "succeeded",
      attempts: 3,
      needs: ["clone"],
      attempt_list: [
        { id: "a1", started_at: ago(24 * min + 30000), finished_at: ago(23 * min + 20000), failed: false, outcome: "succeeded" },
        {
          id: "a2",
          started_at: ago(14 * min + 55000),
          finished_at: ago(13 * min + 50000),
          failed: true,
          failure: "step",
          outcome: "failed",
        },
        { id: "a3", started_at: ago(13 * min + 40000), finished_at: ago(12 * min + 30000), failed: false, outcome: "succeeded" },
      ],
    },
    {
      id: "test",
      status: "succeeded",
      attempts: 2,
      needs: ["build"],
      services: [{ index: 0, image: "redis:7.4", ports: [6379] }],
      uses: ["postgres"],
      attempt_list: [
        { id: "a1", started_at: ago(23 * min + 15000), finished_at: ago(15 * min), failed: false, outcome: "superseded" },
        { id: "a2", started_at: ago(12 * min + 25000), finished_at: ago(10 * min), failed: false, outcome: "succeeded" },
      ],
    },
    {
      id: "approve",
      status: "waiting",
      attempts: 0,
      needs: ["test"],
      gate: "manual",
      attempt_list: [],
    },
  ],
};

const rev = sse(RICH_RUN_ID);
export const richEventsBody = [
  rev(ago(25 * min + 5000), {
    Raw: {
      trigger: {
        event: {
          kind: "pull_request",
          actor: "a.kim",
          branch: "main",
          ref: "refs/heads/feature/shared-postgres",
          sha: "7c2e91d04b8a3f5e6d1c0b9a87654321",
          repo: { owner: "acme", name: "scarab" },
          pr: 131,
        },
      },
    },
  }),
  // ── version 1 (original run) ──
  rev(ago(25 * min), { AttemptStarted: { step: "clone", attempt: "a1" } }),
  rev(ago(24 * min + 45000), { AttemptFinished: { step: "clone", attempt: "a1" } }),
  rev(ago(24 * min + 44000), { StepTransitioned: { step: "clone", from: "Running", to: "Succeeded" } }),
  rev(ago(24 * min + 30000), { AttemptStarted: { step: "build", attempt: "a1" } }),
  rev(ago(23 * min + 20000), { AttemptFinished: { step: "build", attempt: "a1" } }),
  rev(ago(23 * min + 19000), { StepTransitioned: { step: "build", from: "Running", to: "Succeeded" } }),
  rev(ago(23 * min + 15000), { AttemptStarted: { step: "test", attempt: "a1" } }),
  // ── the boundary: a human reran build; test (in flight) + approve cascade ──
  rev(ago(15 * min), {
    RunRerunRequested: { target: "build", invalidated: ["test", "approve"], by: "a.kim" },
  }),
  // ── version 2 (latest) ──
  rev(ago(14 * min + 55000), { AttemptStarted: { step: "build", attempt: "a2" } }),
  rev(ago(13 * min + 50000), { AttemptFinished: { step: "build", attempt: "a2", failure: "step" } }),
  rev(ago(13 * min + 49000), { StepTransitioned: { step: "build", from: "Running", to: "Ready" } }),
  rev(ago(13 * min + 40000), { AttemptStarted: { step: "build", attempt: "a3" } }),
  rev(ago(12 * min + 30000), { AttemptFinished: { step: "build", attempt: "a3" } }),
  rev(ago(12 * min + 29000), { StepTransitioned: { step: "build", from: "Running", to: "Succeeded" } }),
  rev(ago(12 * min + 25000), { AttemptStarted: { step: "test", attempt: "a2" } }),
  rev(ago(10 * min), { AttemptFinished: { step: "test", attempt: "a2" } }),
  rev(ago(10 * min - 1000), { StepTransitioned: { step: "test", from: "Running", to: "Succeeded" } }),
].join("");

// A status as the server's events carry it: the engine's names, `Succeeded`
// for the DTOs' `succeeded`.
const wireStatus = (s: string): string => s.replace(/(^|_)([a-z])/g, (_m, _u, c: string) => c.toUpperCase());

// ── the MATRIX run (summary line, matrix labels, retries) ───────────────────
// checkout `checkout/git` (the clone library's Step), then `plan` over
// cluster × phase. treebo-production ×
// aws-cluster failed twice (the engine retried it), and its second try waited
// about a minute for a node first; treebo-production × aws-post-cluster
// failed once. The other four cells passed and published a plan each.
const MX_CELLS: [string, string, "ok" | "fail" | "fail2"][] = [
  ["superhero-tools-common", "aws-cluster", "ok"],
  ["superhero-tools-common", "aws-post-cluster", "ok"],
  ["treebo-production", "aws-cluster", "fail2"],
  ["treebo-production", "aws-post-cluster", "fail"],
  ["treebo-staging", "aws-cluster", "ok"],
  ["treebo-staging", "aws-post-cluster", "ok"],
];
const mxId = (cluster: string, phase: string) => `plan[cluster=${cluster},phase=${phase}]`;
const MX_T0 = 12 * min; // the run started 12 minutes ago
const MX_PLAN_AT = MX_T0 - 61_000; // the plan cells start when checkout/git finishes
const MX_TTL_CAPPED = {
  kind: "oidc_token",
  cause: "capped",
  reason:
    "the step's `timeout:` is 7200 s, and its OIDC token lives at most 3600 s, this server's limit; a call made with it after that is refused",
};
export const matrixRunStatus: RunStatusDto = {
  id: MATRIX_RUN_ID,
  status: "failed",
  run_number: 33,
  pipeline: "tofu-plan",
  trigger_title: "Smoke-run the plan pipelines on the new cluster module",
  origin_pr_base: "develop",
  origin_pr_head: "feature/cluster-module",
  params: {},
  snapshot_retention: { retention_days: 14, expired: false, pinned: false },
  steps: [
    {
      id: "checkout/git",
      status: "succeeded",
      attempts: 1,
      needs: [],
      origin: [
        {
          kind: "library",
          name: "scarab-ci::source::clone",
          source: "github.com/scarab-ci/source//clone.yaml@ac8c661a4e0f3b2d9c7a5e1f0b6d4c2a8e9f7b13",
          content_hash: "9d4b1e7c3a2f8e6d5c4b3a2f1e0d9c8b7a6f5e4d3c2b1a0f9e8d7c6b5a4f3e2d",
        },
      ],
      attempt_list: [
        { id: "a1", started_at: ago(MX_T0), finished_at: ago(MX_PLAN_AT), failed: false, outcome: "succeeded" },
      ],
    },
    ...MX_CELLS.map(([cluster, phase, how], i) => {
      const start = MX_PLAN_AT - 2000;
      const took = 150_000 + i * 6_000;
      const attempt_list =
        how === "ok"
          ? [{ id: "a1", started_at: ago(start), finished_at: ago(start - took), failed: false, outcome: "succeeded" }]
          : how === "fail"
            ? [
                {
                  id: "a1",
                  started_at: ago(start),
                  finished_at: ago(start - 121_000),
                  failed: true,
                  failure: "step",
                  failure_detail: "tofu plan exited 1: Error acquiring the state lock",
                  outcome: "failed",
                },
              ]
            : [
                {
                  id: "a1",
                  started_at: ago(start),
                  finished_at: ago(start - 48_000),
                  failed: true,
                  failure: "step",
                  failure_detail: "tofu init exited 1: registry.terraform.io timed out",
                  outcome: "failed",
                },
                {
                  id: "a2",
                  started_at: ago(start - 60_000),
                  finished_at: ago(start - 60_000 - 126_000),
                  failed: true,
                  failure: "step",
                  failure_detail: "tofu plan exited 1: Error acquiring the state lock",
                  outcome: "failed",
                },
              ];
      return {
        id: mxId(cluster, phase),
        status: how === "ok" ? "succeeded" : "failed",
        attempts: attempt_list.length,
        needs: ["checkout/git"],
        attempt_list,
        withheld: [MX_TTL_CAPPED],
      };
    }),
  ],
  // Each plan cell's `timeout:` outlives the server's OIDC token limit: the
  // Run page's notice for what steps got less than the pipeline declares.
  withheld: [{ kind: "oidc_token", cause: "capped", steps: MX_CELLS.map(([c, p]) => mxId(c, p)) }],
};
const mxv = sse(MATRIX_RUN_ID);
export const matrixEventsBody = (() => {
  const out: string[] = [
    mxv(ago(MX_T0 + 3000), {
      Raw: {
        trigger: {
          event: {
            kind: "pull_request",
            actor: "thulasi",
            branch: "feature/cluster-module",
            sha: "15f2297b9c0d1e2f3a4b5c6d7e8f9a0b",
            repo: { owner: "acme", name: "scarab" },
            pr: 2949,
          },
        },
      },
    }),
    mxv(ago(MX_T0), { AttemptStarted: { step: "checkout/git", attempt: "a1" } }),
    mxv(ago(MX_PLAN_AT), { AttemptFinished: { step: "checkout/git", attempt: "a1" } }),
    mxv(ago(MX_PLAN_AT - 500), { StepTransitioned: { step: "checkout/git", from: "Running", to: "Succeeded" } }),
  ];
  const timed: [number, string][] = [];
  for (const s of matrixRunStatus.steps.slice(1)) {
    for (const a of s.attempt_list ?? []) {
      timed.push([a.started_at, mxv(a.started_at, { AttemptStarted: { step: s.id, attempt: a.id } })]);
      if (a.id === "a2") {
        // The retry waited about a minute for a node before it started.
        timed.push([
          a.started_at + 62_000,
          mxv(a.started_at + 62_000, {
            StepInfraCondition: {
              step: s.id,
              attempt: a.id,
              reason: "Unschedulable",
              message: "0/14 nodes are available: 12 node(s) had untolerated taints, 2 node(s) didn't match the node selector",
              held_ms: 62_000,
              observations: 4,
            },
          }),
        ]);
      }
      const fin = a.finished_at!;
      timed.push([
        fin,
        mxv(fin, { AttemptFinished: { step: s.id, attempt: a.id, ...(a.failed ? { failure: a.failure } : {}) } }),
      ]);
    }
    timed.push([
      s.attempt_list![s.attempt_list!.length - 1]!.finished_at! + 500,
      mxv(s.attempt_list![s.attempt_list!.length - 1]!.finished_at! + 500, {
        StepTransitioned: { step: s.id, from: "Running", to: wireStatus(s.status) },
      }),
    ]);
  }
  timed.sort((a, b) => a[0] - b[0]);
  const end = Math.max(...timed.map(([at]) => at));
  out.push(...timed.map(([, line]) => line));
  out.push(mxv(end + 1000, { RunTransitioned: { from: "Running", to: "Failed" } }));
  return out.join("");
})();
export const matrixArtifacts: ArtifactDto[] = MX_CELLS.filter(([, , how]) => how === "ok").map(([cluster, phase], i) => ({
  name: `plan-${cluster}-${phase}.txt`,
  step: mxId(cluster, phase),
  attempt: "a1",
  of_record: true,
  succeeded: true,
  size: 22_000 + i * 13_000,
  content_type: "text/plain",
}));

// ── the RETRIES run (try tabs, Activity filter, earlier artifact copies) ────
// Times are minutes:seconds before now. `unit` failed, timed out after waiting
// for a node, then passed when a.kim retried it. `e2e` failed five times (two
// tries waited for a node first) and passed on its sixth. Both
// `deploy-preview` cells are waiting for a node right now.
const ms = (m: number, sec = 0) => (m * 60 + sec) * 1000;
type MockTry = {
  id: string;
  start: number;
  end: number | null;
  failure?: string;
  detail?: string;
  /** A Pod condition before the try started: [onset, close] (close null = still active). */
  wait?: [number, number | null];
};
const RT_TRIES: Record<string, MockTry[]> = {
  git: [{ id: "a1", start: ms(20), end: ms(19, 20) }],
  unit: [
    { id: "a1", start: ms(19, 10), end: ms(17, 10), failure: "step", detail: "cargo test exited 101: 2 tests failed" },
    { id: "a2", start: ms(17), end: ms(13, 50), failure: "timeout", detail: "no output for 2m", wait: [ms(16, 59), ms(15, 50)] },
    { id: "a3", start: ms(12, 55), end: ms(10, 40) },
  ],
  e2e: [
    { id: "a1", start: ms(19, 10), end: ms(18), failure: "step", detail: "playwright: 3 specs failed" },
    { id: "a2", start: ms(17, 50), end: ms(16), failure: "lost", detail: "the node was drained", wait: [ms(17, 49), ms(17, 10)] },
    { id: "a3", start: ms(15, 50), end: ms(14), failure: "timeout", detail: "no output for 2m", wait: [ms(15, 49), ms(15, 19)] },
    { id: "a4", start: ms(13, 50), end: ms(12), failure: "step", detail: "playwright: 1 spec failed" },
    { id: "a5", start: ms(11, 50), end: ms(10), failure: "step", detail: "playwright: 1 spec failed" },
    { id: "a6", start: ms(9, 50), end: ms(7) },
  ],
  "deploy-preview[region=eu]": [{ id: "a1", start: ms(6, 50), end: null, wait: [ms(6, 45), null] }],
  "deploy-preview[region=us]": [{ id: "a1", start: ms(6, 50), end: null, wait: [ms(6, 45), null] }],
};
/** A log stream of run #34 for a try whose Pod still waits for a node: such a
 * Pod has printed nothing, so the mock streams no lines for it. */
function unscheduledTry(url: string): boolean {
  let u: URL;
  try {
    u = new URL(url, window.location.origin);
  } catch {
    return false;
  }
  const m = u.pathname.match(/^\/v1\/runs\/([^/]+)\/steps\/([^/]+)\/logs$/);
  if (!m || m[1] !== RETRIES_RUN_ID) return false;
  const tries = RT_TRIES[mockStepId(m[2]!)] ?? [];
  const attempt = u.searchParams.get("attempt");
  const t = tries.find((x) => x.id === attempt) ?? tries[tries.length - 1];
  return !!t?.wait && t.wait[1] === null;
}
const RT_NEEDS: Record<string, string[]> = {
  git: [],
  unit: ["git"],
  e2e: ["git"],
  "deploy-preview[region=eu]": ["unit", "e2e"],
  "deploy-preview[region=us]": ["unit", "e2e"],
};
export const retriesRunStatus: RunStatusDto = {
  id: RETRIES_RUN_ID,
  status: "running",
  run_number: 34,
  pipeline: "ci",
  trigger_title: "Retry the flaky checkout tests",
  origin_pr_base: "main",
  origin_pr_head: "fix/flaky-checkout",
  params: {},
  snapshot_retention: { retention_days: 14, expired: false, pinned: false },
  steps: Object.entries(RT_TRIES).map(([id, tries]) => {
    const last = tries[tries.length - 1]!;
    return {
      id,
      status: last.end === null ? "running" : last.failure ? "failed" : "succeeded",
      attempts: tries.length,
      needs: RT_NEEDS[id] ?? [],
      attempt_list: tries.map((t) => ({
        id: t.id,
        started_at: ago(t.start),
        finished_at: t.end === null ? null : ago(t.end),
        failed: !!t.failure,
        ...(t.failure ? { failure: t.failure, failure_detail: t.detail } : {}),
        outcome: t.end === null ? "running" : t.failure ? "failed" : "succeeded",
      })),
    };
  }),
};
const rtv = sse(RETRIES_RUN_ID);
export const retriesEventsBody = (() => {
  const timed: [number, unknown][] = [
    [
      ms(20, 3),
      {
        Raw: {
          trigger: {
            event: {
              kind: "pull_request",
              actor: "a.kim",
              branch: "fix/flaky-checkout",
              sha: "9e1c4a7b2d3f5e6a7b8c9d0e1f2a3b4c",
              repo: { owner: "acme", name: "scarab" },
              pr: 162,
            },
          },
        },
      },
    ],
    [ms(20, 2), { RunTransitioned: { from: "Pending", to: "Running" } }],
    // a.kim retried `unit` after its second try timed out.
    [ms(13), { StepRetryRequested: { target: "unit", invalidated: [], by: "a.kim" } }],
  ];
  const message = "0/9 nodes are available: 9 Insufficient cpu";
  for (const [step, tries] of Object.entries(RT_TRIES)) {
    for (const t of tries) {
      timed.push([t.start, { AttemptStarted: { step, attempt: t.id } }]);
      if (t.wait) {
        const [onset, close] = t.wait;
        timed.push([onset, { StepInfraCondition: { step, attempt: t.id, reason: "Unschedulable", message } }]);
        if (close !== null)
          timed.push([
            close,
            {
              StepInfraCondition: {
                step,
                attempt: t.id,
                reason: "Unschedulable",
                message,
                held_ms: onset - close,
                observations: 3,
              },
            },
          ]);
      }
      if (t.end !== null)
        timed.push([t.end, { AttemptFinished: { step, attempt: t.id, ...(t.failure ? { failure: t.failure } : {}) } }]);
    }
    const last = tries[tries.length - 1]!;
    if (last.end !== null)
      timed.push([
        last.end - 500,
        { StepTransitioned: { step, from: "Running", to: last.failure ? "Failed" : "Succeeded" } },
      ]);
  }
  // Oldest first: a larger "before now" is earlier.
  timed.sort((a, b) => b[0] - a[0]);
  return timed.map(([before, kind]) => rtv(ago(before), kind)).join("");
})();
const rtArtifact = (name: string, step: string, attempt: string, of_record: boolean, size: number, content_type: string) => ({
  name,
  step,
  attempt,
  of_record,
  succeeded: !RT_TRIES[step]!.find((t) => t.id === attempt)!.failure,
  size,
  content_type,
});
export const retriesArtifacts: ArtifactDto[] = [
  rtArtifact("junit.xml", "unit", "a1", false, 18_400, "application/xml"),
  rtArtifact("junit.xml", "unit", "a3", true, 18_900, "application/xml"),
  rtArtifact("coverage.txt", "unit", "a3", true, 4_100, "text/plain"),
  rtArtifact("report.html", "e2e", "a1", false, 310_000, "text/html"),
  rtArtifact("report.html", "e2e", "a4", false, 305_000, "text/html"),
  rtArtifact("report.html", "e2e", "a6", true, 298_000, "text/html"),
  // Only a failed try wrote the trace: nothing is of record for it.
  rtArtifact("trace.zip", "e2e", "a5", false, 2_400_000, "application/zip"),
];

export const richArtifacts: ArtifactDto[] = [
  {
    name: "scarab-dist.tar.gz",
    step: "build",
    attempt: "a3",
    of_record: true,
    succeeded: true,
    size: 4718592,
    content_type: "application/gzip",
  },
];

export const richServices: ServiceStatusDto[] = [
  { name: "postgres", status: "ready", take: 2, created_at: ago(14 * min + 58000) },
];

const serviceLogLines = [
  "PostgreSQL init process complete; ready for start up.",
  "LOG:  starting PostgreSQL 16.3 on x86_64-pc-linux-musl",
  "LOG:  listening on IPv4 address \"0.0.0.0\", port 5432",
  "LOG:  database system is ready to accept connections",
];

// `image` is what the build library writes from `buildctl --metadata-file`
// (plus `digest` and `layout`): a nested object that dwarfs the scalars.
export const testResults = [
  { name: "tests_passed", type_name: "number", value: 214 },
  { name: "coverage", type_name: "string", value: "92.4%" },
  {
    name: "image",
    type_name: "object",
    value: {
      "containerimage.config.digest": "sha256:4f1c8e0d2b7a9c63e5f04d1b8a2c7e9f0d3b6a5c4e8f1a2b3c4d5e6f7a8b9c0d",
      "containerimage.descriptor": {
        mediaType: "application/vnd.oci.image.manifest.v1+json",
        digest: "sha256:9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08",
        size: 1610,
        annotations: {
          "org.opencontainers.image.created": "2026-11-26T04:12:09Z",
          "org.opencontainers.image.revision": "7c2e91d04b8a3f5e6d1c0b9a87654321",
          "org.opencontainers.image.source": "https://github.com/acme/scarab",
        },
        platform: { architecture: "amd64", os: "linux" },
      },
      "containerimage.digest": "sha256:9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08",
      "image.name": "registry.acme.example/scarab/server:sha-7c2e91d",
      digest: "sha256:9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08",
      layout: "/workspace/.scarab-build/5d41402abc4b2a76b9719d911017c592/oci",
    },
  },
];
export const testConsumed = { attempt: "a1", consumed: { build: "a2" } };

const testLogLines = [
  "$ cargo test --workspace --locked",
  "   Compiling scarab-core v0.4.0",
  "   Compiling scarab-engine v0.4.0",
  "   Compiling scarab-server v0.4.0",
  "    Finished test [unoptimized + debuginfo] target(s) in 48.21s",
  "     Running unittests src/lib.rs (target/debug/deps/scarab_engine-9f2c1a)",
  "running 214 tests",
  "test executor::retry::backoff_is_exponential ... ok",
  "test executor::retry::gives_up_after_max_attempts ... ok",
  "test engine::admission::env_gate_blocks_unapproved_ref ... ok",
  "test engine::dag::topological_order_is_stable ... ok",
  "test store::cas::roundtrips_content_addressed_blob ... ok",
  "test store::cas::dedups_identical_blobs ... ok",
  "test log::pipeline::appends_are_ordered_per_fence ... ok",
];

// ── log streams ─────────────────────────────────────────────────────────────
// The mock serves a log as the server does: stored chunks of raw output, each
// `data` event carrying an id `<attempt>:<next chunk>` to resume after, the
// end of the log from the chunk that holds the `?tail=`-th byte from the end
// with a `truncated` event first, and the whole log at
// `…/logs/raw` (a step try's or a shared service's). A part of a log can be
// the server's note about it instead of output: a `marker` event with an id
// like a chunk's, and a `[scarab] <text>` line in the raw log.

/** One stored part of a mock log: raw output, or the server's note. */
type MockLogPart = string | { marker: { kind: string; reason?: string; text: string } };

/** The rich run's `test` step: its log source restarted part way through, so
 * a note sits between the two parts of its log. */
function restartedTestLog(): MockLogPart[] {
  return [
    testLogLines.slice(0, 7).join("\n") + "\n",
    {
      marker: {
        kind: "source_restarted",
        text: "the log source restarted; lines before this point may be missing or repeat",
      },
    },
    testLogLines.slice(7).join("\n") + "\n",
  ];
}

/** The matrix cell whose `tofu plan` printed a large log (about 5.5 MiB): the
 * pane shows its last 2 MiB and offers Load full log and Download. */
const BIG_LOG_STEP = mxId("treebo-staging", "aws-cluster");
let bigLogChunks: string[] | null = null;
/** The large log's chunks, built on first use: 13,000 planned resources,
 * 200 to a chunk. */
function bigLog(): string[] {
  if (bigLogChunks) return bigLogChunks;
  const header = "$ tofu plan -input=false -out=plan.tfplan\nOpenTofu will perform the following actions:\n\n";
  const out: string[] = [];
  const total = 13_000;
  let chunk = header;
  for (let i = 0; i < total; i++) {
    const az = ["a", "b", "c"][i % 3];
    chunk +=
      `  # module.cluster.aws_security_group_rule.node_ingress[${i}] will be created\n` +
      `  + resource "aws_security_group_rule" "node_ingress" {\n` +
      `      + cidr_blocks              = ["10.${(i >> 8) & 255}.${i & 255}.0/24"]\n` +
      `      + from_port                = ${30000 + (i % 2768)}\n` +
      `      + id                       = (known after apply)\n` +
      `      + protocol                 = "tcp"\n` +
      `      + security_group_id        = "sg-0${(i * 2654435761 >>> 0).toString(16).padStart(8, "0")}"\n` +
      `      + description              = "node port ${i} (eu-west-1${az})"\n` +
      `    }\n\n`;
    if ((i + 1) % 200 === 0) {
      out.push(chunk);
      chunk = "";
    }
  }
  out.push(chunk + `Plan: ${total} to add, 0 to change, 0 to destroy.\n`);
  bigLogChunks = out;
  return out;
}

/** The rich run's shared `postgres` service logged about 2.5 MiB: the service
 * pane shows its last 2 MiB and offers Load full log and Download. */
let bigServiceLogChunks: string[] | null = null;
/** The large service log's chunks, built on first use: the start-up lines,
 * 30,000 statement lines, 500 to a chunk, then the ready lines again. */
function bigServiceLog(): string[] {
  if (bigServiceLogChunks) return bigServiceLogChunks;
  const out: string[] = [serviceLogLines.join("\n") + "\n"];
  const total = 30_000;
  let chunk = "";
  for (let i = 0; i < total; i++) {
    chunk +=
      `LOG:  duration: ${(i % 97) + 0.125} ms  statement: ` +
      `SELECT id, status FROM integration_runs WHERE shard = ${i % 64}\n`;
    if ((i + 1) % 500 === 0) {
      out.push(chunk);
      chunk = "";
    }
  }
  out.push(chunk + "LOG:  checkpoint complete: wrote 412 buffers\n");
  bigServiceLogChunks = out;
  return out;
}

/** The stored parts of the log a step or service stream reads, or null when
 * it has none (a Pod that never started printed nothing). */
export function mockLogChunks(url: string): MockLogPart[] | null {
  let u: URL;
  try {
    u = new URL(url, window.location.origin);
  } catch {
    return null;
  }
  const path = u.pathname.replace(/\/raw$/, "");
  const step = path.match(/^\/v1\/runs\/([^/]+)\/steps\/([^/]+)\/logs$/);
  if (step) {
    if (unscheduledTry(url)) return null;
    if (step[1] === MATRIX_RUN_ID && mockStepId(step[2]!) === BIG_LOG_STEP) return bigLog();
    if (step[1] === RICH_RUN_ID && mockStepId(step[2]!) === "test" && !u.searchParams.has("sidecar")) {
      return restartedTestLog();
    }
    return [testLogLines.join("\n") + "\n"];
  }
  const service = path.match(/^\/v1\/runs\/([^/]+)\/services\/([^/]+)\/logs$/);
  if (service) {
    if (service[1] === RICH_RUN_ID && decodeURIComponent(service[2]!) === "postgres") return bigServiceLog();
    return [serviceLogLines.join("\n") + "\n"];
  }
  return null;
}

/** The events a log stream sends for `url`: where `?from=` or `?tail=` says
 * to start, a `truncated` event when the tail skipped chunks, then one `data`
 * event per chunk, or a `marker` event for a note. */
export function mockLogEvents(url: string): { type: string; data: string; id?: string }[] {
  const chunks = mockLogChunks(url);
  if (!chunks) return [];
  const u = new URL(url, window.location.origin);
  const attempt = u.searchParams.get("attempt") ?? "a1";
  const from = u.searchParams.get("from");
  const tail = u.searchParams.get("tail");
  const out: { type: string; data: string; id?: string }[] = [];
  let start = 0;
  if (from) {
    start = Number(from.split(":")[1] ?? 0) || 0;
  } else if (tail) {
    const sizes = chunks.map((c) => (typeof c === "string" ? new TextEncoder().encode(c).length : 0));
    const total = sizes.reduce((a, b) => a + b, 0);
    // Start at the chunk that holds the `tail`-th byte from the end.
    let rest = total;
    while (start < chunks.length - 1 && rest - sizes[start]! >= Number(tail)) rest -= sizes[start++]!;
    if (start > 0) {
      out.push({ type: "truncated", data: JSON.stringify({ skipped_bytes: total - rest, total_bytes: total }) });
    }
  }
  for (let i = start; i < chunks.length; i++) {
    const c = chunks[i]!;
    const id = `${attempt}:${i + 1}`;
    out.push(
      typeof c === "string" ? { type: "message", data: c, id } : { type: "marker", data: JSON.stringify(c.marker), id },
    );
  }
  return out;
}
