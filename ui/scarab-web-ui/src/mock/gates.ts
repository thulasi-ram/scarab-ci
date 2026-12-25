// The dashboard's gate lists: `GET /v1/gates/waiting` and
// `GET /v1/gates/failed`. Five Runs wait on the viewer's approval (one on two
// gates; the server lists only the gates the viewer may approve), and nine gates failed
// in the window: two expired, and seven rejected, by people and by agents
// through a plugin, a plugin since removed, an app and an API token.
//
// `?gates=` picks another state for the inbox: `empty` (all clear),
// `waiting` (nothing failed), `failed` (nothing waiting), `error` (both
// lists fail), `error-failed` (the failed list fails), `live` (a gate
// starts waiting 12s after load, and an agent rejects one 24s after load),
// `cut` (more gates wait than the server reads in one request) and `few`
// (two Runs wait, so the docs' screenshot has room for the whole dashboard).
import type { components } from "../api/schema";
import type { GateFailure, GateFailuresPage } from "../api/runs";
import { ENV_GATE_RUN_ID, GATES_RUN_ID, RICH_RUN_ID } from "./runs";
import { mockStepKey } from "./step-keys";
import { ago, json, min, now } from "./base";

type GateWaitDto = components["schemas"]["GateWaitDto"];
type GateWaitsPage = components["schemas"]["GateWaitsPage"] & { truncated?: boolean };
type GateRunDto = components["schemas"]["GateRunDto"];

const hour = 60 * min;
const day = 24 * hour;

export type GateScene = "default" | "empty" | "waiting" | "failed" | "error" | "error-failed" | "live" | "cut" | "few";
const SCENES: readonly GateScene[] = ["default", "empty", "waiting", "failed", "error", "error-failed", "live", "cut", "few"];
let scene: GateScene = "default";

/** Pick the inbox's state from `?gates=`; anything else keeps the default. */
export function setGateScene(name: string | null): void {
  scene = SCENES.find((s) => s === name) ?? "default";
}

// The Runs. The first three have run pages in the mock.
const envRun: GateRunDto = {
  run_id: ENV_GATE_RUN_ID,
  run_number: 152,
  org: "acme",
  project: "scarab",
  pipeline: "deploy",
  run_title: "Deploy 7c1e2d4 to production",
  environment: "production",
};
const richRun: GateRunDto = {
  run_id: RICH_RUN_ID,
  run_number: 147,
  org: "acme",
  project: "scarab",
  pipeline: "release",
  run_title: "Wire shared postgres into the integration suite",
};
const gatesRun: GateRunDto = {
  run_id: GATES_RUN_ID,
  run_number: 88,
  org: "acme",
  project: "edge-gateway",
  pipeline: "deploy",
  run_title: "Raise the rate limit for the partner API",
  environment: "production",
};
const forkRun: GateRunDto = {
  run_id: "01984f22bb334d8e9a1122cd44ef6600",
  run_number: 1093,
  org: "acme",
  project: "orders-api",
  pipeline: "ci",
  run_title: "Fix the checkout button focus ring",
};
const billingRun: GateRunDto = {
  run_id: "01984f10a1b24c7e8f0012ab34cd56ef",
  run_number: 57,
  org: "acme",
  project: "billing",
  pipeline: "deploy",
  run_title: "Retry failed invoices with backoff",
  environment: "production",
};
const inventoryRun: GateRunDto = {
  run_id: "01984f40dd556fa0bc3344ef66018822",
  run_number: 640,
  org: "acme",
  project: "inventory-svc",
  pipeline: "migrate",
  run_title: "Add settlement_batches.window_end",
  environment: "production",
};

const wait = (run: GateRunDto, step: string, o: Partial<GateWaitDto> & Pick<GateWaitDto, "kind" | "reached_at">): GateWaitDto => ({
  ...run,
  step,
  key: mockStepKey(step),
  attempt: "a1",
  approvals: { given: 0, needed: 1 },
  ...o,
});

const WAITING: GateWaitDto[] = [
  wait(envRun, "environment-approval", {
    kind: "environment_approval",
    reached_at: ago(3 * min),
    approvals: { given: 1, needed: 2 },
  }),
  wait(envRun, "qa", { kind: "manual", reached_at: ago(3 * min) }),
  wait(richRun, "approve", { kind: "manual", reached_at: ago(9 * min) }),
  // Waiting again after a rejection and a rerun: the wait's second Attempt.
  wait(forkRun, "approve-fork", {
    kind: "fork_approval",
    attempt: "a2",
    reached_at: ago(2 * hour),
    fork_author: "octo-contrib",
  }),
  wait(billingRun, "approve-prod", {
    kind: "environment_approval",
    attempt: "a2",
    reached_at: ago(4 * hour),
    approvals: { given: 1, needed: 3 },
  }),
  wait(inventoryRun, "approve-migration", {
    kind: "environment_approval",
    reached_at: ago(20 * hour),
    approvals: { given: 0, needed: 2 },
  }),
];

const LIVE_WAIT = wait(
  {
    run_id: "0190f8a2000071fb8c00ab1e0000a001",
    run_number: 2301,
    org: "acme",
    project: "edge-gateway",
    pipeline: "deploy",
    run_title: "Rotate the TLS certificates",
    environment: "production",
  },
  "approve-prod",
  { kind: "environment_approval", reached_at: now + 12_000, approvals: { given: 0, needed: 2 } },
);

const reject = (
  run: GateRunDto,
  step: string,
  o: Partial<GateFailure> & Pick<GateFailure, "kind" | "failed_at" | "by">,
): GateFailure => ({ ...run, step, key: mockStepKey(step), attempt: "a1", outcome: "rejected", ...o });
const expire = (run: GateRunDto, step: string, o: Pick<GateFailure, "kind" | "failed_at"> & Partial<GateFailure>): GateFailure => ({
  ...run,
  step,
  key: mockStepKey(step),
  attempt: "a1",
  outcome: "expired",
  reason: "not released within 86400s of its needs finishing",
  ...o,
});

// Runs only the failed list names.
const searchRun: GateRunDto = {
  run_id: "0190f8a2000071fb8c00ab1e0000b002",
  run_number: 731,
  org: "acme",
  project: "inventory-svc",
  pipeline: "reindex",
  run_title: "Reindex products after the schema change",
};
const docsRun: GateRunDto = {
  run_id: "0190f8a2000071fb8c00ab1e0000b003",
  run_number: 19,
  org: "acme",
  project: "scarab",
  pipeline: "docs",
  run_title: "Publish the 0.9 docs",
};
const authRun: GateRunDto = {
  run_id: "0190f8a2000071fb8c00ab1e0000b004",
  run_number: 281,
  org: "acme",
  project: "orders-api",
  pipeline: "deploy",
  run_title: "Rotate the session signing key",
  environment: "production",
};

const FAILED: GateFailure[] = [
  reject(gatesRun, "ship", {
    kind: "manual",
    failed_at: ago(3 * hour),
    by: "j.lee",
    via: {
      token_kind: "oauth",
      token_id: "tok_7d02b1",
      oauth_client: "change-window",
      plugin_installation: "inst_3c9e41d0",
      plugin_name: "change-window",
    },
    reason: "Outside the release window (Tue to Thu, 09:00 to 16:00 UTC). Try again Tuesday.",
  }),
  reject(billingRun, "approve-prod", {
    kind: "environment_approval",
    failed_at: ago(5 * hour),
    by: "m.diaz",
    via: { token_kind: "oauth", token_id: "tok_51aa09", oauth_client: "release-cli" },
    reason: "Freeze is on until the incident closes.",
  }),
  expire(searchRun, "approve", { kind: "manual", failed_at: ago(8 * hour) }),
  reject(docsRun, "publish-ok", {
    kind: "manual",
    failed_at: ago(day + 2 * hour),
    by: "a.kim",
    reason: "The plan deletes the NAT gateway in eu-west-1. That needs its own change.",
  }),
  reject(forkRun, "approve-fork", {
    kind: "fork_approval",
    failed_at: ago(30 * hour),
    by: "j.lee",
    via: { token_kind: "issued", token_id: "tok_4c19e2", token_name: "triage-bot" },
    reason: "The workflow change adds a curl to an outside host.",
  }),
  reject(inventoryRun, "sbom-check", {
    kind: "plugin",
    failed_at: ago(2 * day),
    by: "t.nguyen",
    via: { token_kind: "oauth", token_id: "tok_90ff31", plugin_installation: "inst_8f3a91c2", plugin_name: null },
    reason: "Two packages with a GPL-3.0 licence.",
  }),
  reject(authRun, "approve-prod", {
    kind: "environment_approval",
    failed_at: ago(3 * day),
    by: "m.diaz",
    reason:
      "Rejected because the canary for eu-west-1 reported p99 latency of 1840 ms against a 900 ms budget over 30 minutes, and the error rate on /v2/ledger/settlements rose from 0.02% to 0.41%. The rollback plan in the change ticket is missing the database step. Run it again after the settlement batch-size fix lands.",
  }),
  expire(inventoryRun, "approve-backfill", {
    kind: "environment_approval",
    failed_at: ago(4 * day),
    reason: "not released within 172800s of its needs finishing",
  }),
  reject(gatesRun, "approve", {
    kind: "manual",
    failed_at: ago(5 * day),
    by: "a.kim",
    reason: "Wrong target branch.",
  }),
];

const LIVE_REJECT = reject(authRun, "approve-prod", {
  kind: "environment_approval",
  failed_at: now + 24_000,
  attempt: "a2",
  by: "m.diaz",
  via: {
    token_kind: "oauth",
    token_id: "tok_e01c77",
    plugin_installation: "inst_d7e2f018",
    plugin_name: "deploy-guard",
  },
  reason: "Error budget for billing is spent: 99.2% against a 99.5% target this week.",
});

const unavailable = () => new Response("unavailable", { status: 503, statusText: "Service Unavailable" });

/** `GET /v1/gates/waiting`. */
export function waitingGatesRoute(): Response {
  if (scene === "error") return unavailable();
  let gates = scene === "empty" || scene === "failed" ? [] : WAITING;
  if (scene === "few") gates = gates.filter((g) => [envRun.run_id, forkRun.run_id].includes(g.run_id));
  if (scene === "live" && Date.now() >= LIVE_WAIT.reached_at) gates = [LIVE_WAIT, ...gates];
  // The server reads at most 1000 open waits per request.
  const page: GateWaitsPage =
    scene === "cut" ? { gates, total: 1000, truncated: true } : { gates, total: gates.length };
  return json(page);
}

/** `GET /v1/gates/failed?since=`: the window's rows, newest first, with its
 *  totals computed as the server does. */
export function failedGatesRoute(search: string): Response {
  if (scene === "error" || scene === "error-failed") return unavailable();
  const since = Number(new URLSearchParams(search).get("since") ?? Date.now() - 7 * day);
  let rows = scene === "empty" || scene === "waiting" ? [] : FAILED;
  if (scene === "live" && Date.now() >= LIVE_REJECT.failed_at) rows = [LIVE_REJECT, ...rows];
  const gates = rows.filter((r) => r.failed_at >= since && r.failed_at <= Date.now());
  const agents = gates.filter((r) => r.via);
  const page: GateFailuresPage = {
    gates,
    since,
    total: gates.length,
    expired_total: gates.filter((r) => r.outcome === "expired").length,
    agent_total: agents.length,
    latest_agent: agents[0] ?? null,
  };
  return json(page);
}
