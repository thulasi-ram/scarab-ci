// Runs: the lists, one run's detail and its Inspector outputs, the
// Run-Pipeline flow, and the actions a person takes on a run (rerun, retry,
// cancel, gates).
import type { components } from "./schema";
import { asRunFileParams, asRunSecretParams, priorParamsAsWritten, type ParamSpec, type PrefillFrom, type RunFileParam, type RunSecretParam, type SecretStep } from "../params";
import { RUN_CHANGED } from "../rerun-confirm";
import { api, csrfToken, errorText, RefusedError, rememberStepKeys, setUnauthenticated, stepPath, stepSegment } from "./http";

// `check_lanes` and `check_lane` are written out here: schema.ts gets them the
// next time it is generated from the server's openapi.json.
/** A Check lane of a Run beside the default one (whose verdict is the Run's
 * status): its own verdict, the forge status `scarab/<pipeline>/<name>`. */
export type CheckLane = {
  name: string;
  /** `pending` until each of its steps finished. */
  verdict: "pending" | "succeeded" | "failed" | "cancelled";
  /** The lane's steps that failed it. */
  failed?: string[];
  /** The lane's steps that did not run because a step before them failed the
   * Run; they fail the lane too. */
  not_run?: string[];
};
export type RunStatus = Omit<components["schemas"]["RunStatusResponse"], "steps"> & {
  steps: StepStatus[];
  check_lanes?: CheckLane[];
};
export type CreateRunRequest = components["schemas"]["CreateRunRequest"];
export type RunSummary = components["schemas"]["RunSummaryDto"];
export type CatalogEntry = components["schemas"]["CatalogEntry"];
export type DispatchKind = components["schemas"]["DispatchKind"];
export type Artifact = components["schemas"]["ArtifactDto"];
export type StepResult = components["schemas"]["StepResultDto"];
export type WorkspaceListing = components["schemas"]["WorkspaceListing"];
export type WorkspaceEntry = components["schemas"]["WorkspaceEntryDto"];
/** One attempt at a step — the rerun/retry unit. */
export type Attempt = components["schemas"]["AttemptDto"];
/** One step's status projection in a run's DAG. */
export type StepStatus = components["schemas"]["StepStatusDto"] & {
  /** The Check lane the step counts toward; absent for the default lane. */
  check_lane?: string | null;
};
/** A run-scoped shared service instance — not a DAG node. */
export type Service = components["schemas"]["ServiceStatusDto"];
/** The cold tier's Workspace-Snapshot retention promise + any pin. */
export type RetentionInfo = components["schemas"]["SnapshotRetentionDto"];
/** A rerun preview: the resolved scope, and any widening over expired inputs. */
export type RerunPlan = components["schemas"]["RerunPlanResponse"];

/** Record the keys of the waiting gates of `runs`. */
function rememberGateKeys(runs: readonly RunSummary[]): void {
  for (const r of runs) {
    rememberStepKeys(
      r.id,
      (r.waiting_gates ?? []).map((g) => ({ id: g.step, key: g.key })),
    );
  }
}

/** List recent runs, newest first (dogfoods `GET /v1/runs`). */
export async function listRuns(limit = 50, org?: string): Promise<RunSummary[]> {
  const { data, error } = await api.GET("/v1/runs", {
    params: { query: org ? { limit, org } : { limit } },
  });
  if (error || !data) {
    throw new Error("failed to list runs");
  }
  rememberGateKeys(data.runs);
  return data.runs;
}

/** The gates waiting on the caller's approval (`GET /v1/gates/waiting`). */
export type GateWaitsPage = components["schemas"]["GateWaitsPage"];
export type GateWait = components["schemas"]["GateWaitDto"];
/** The gates that failed since a time (`GET /v1/gates/failed`): rejected by
 *  a person or expired. */
export type GateFailuresPage = components["schemas"]["GateFailuresPage"];
export type GateFailure = components["schemas"]["GateFailureDto"];

/** Why a list request failed: its status line. */
function statusLine(response: Response): string {
  return `${response.status} ${response.statusText}`.trim();
}

/** The gates waiting on the caller's approval in the Runs the caller may
 *  read, newest wait first: one page of at most `limit`, and the whole
 *  list's `total`. */
export async function listWaitingGates(limit = 200): Promise<GateWaitsPage> {
  const { data, error, response } = await api.GET("/v1/gates/waiting", { params: { query: { limit } } });
  if (error !== undefined || !data) throw new Error(statusLine(response));
  for (const g of data.gates) rememberStepKeys(g.run_id, [{ id: g.step, key: g.key }]);
  return data;
}

/** The gates that failed (rejected or expired) at or after `since` (Unix
 *  ms), newest first, with the window's totals. */
export async function listFailedGates(since: number, limit = 200): Promise<GateFailuresPage> {
  const { data, error, response } = await api.GET("/v1/gates/failed", {
    params: { query: { since: Math.floor(since), limit } },
  });
  if (error !== undefined || !data) throw new Error(statusLine(response));
  for (const g of data.gates) rememberStepKeys(g.run_id, [{ id: g.step, key: g.key }]);
  return data;
}

/** One repo's most recent runs (`GET /v1/repos/{org}/{repo}/runs`) — the source
 * for a repo card's pass/fail chart and the Runs tab. Newest first. `filter`
 * narrows by Environment and by the deploy marker on the server, before
 * `limit`; build it with `runListFilter` (runs-filter.ts). */
export async function listRepoRuns(
  org: string,
  repo: string,
  limit = 20,
  filter: { environment?: string; deploy?: boolean } = {},
): Promise<RunSummary[]> {
  const { data, error, response } = await api.GET("/v1/repos/{org}/{repo}/runs", {
    params: { path: { org, repo }, query: { limit, ...filter } },
  });
  if (error || !data) {
    throw new RefusedError(`failed to list runs for ${org}/${repo}`, response.status);
  }
  rememberGateKeys(data.runs);
  return data.runs;
}

/** List a run's artifacts of record (`GET /v1/runs/{id}/artifacts`). */
export async function listArtifacts(id: string): Promise<Artifact[]> {
  const { data, error } = await api.GET("/v1/runs/{id}/artifacts", {
    params: { path: { id } },
  });
  if (error || !data) {
    throw new Error(`failed to list artifacts for ${id}`);
  }
  return data;
}

/** Browser URL for one artifact's bytes (`GET /v1/runs/{id}/artifacts/{name}`,
 * streamed through the server — usable directly as an `<a href>` download).
 * Bare name = the of-record resolution (latest SUCCESSFUL version);
 * `version` pins the exact `(step, attempt)` version — how a shadowed or
 * failed-attempt file stays reachable. */
export function artifactUrl(
  id: string,
  name: string,
  version?: { step: string; attempt: string },
): string {
  const base = `/v1/runs/${encodeURIComponent(id)}/artifacts/${encodeURIComponent(name)}`;
  return version
    ? `${base}?step=${encodeURIComponent(version.step)}&attempt=${encodeURIComponent(version.attempt)}`
    : base;
}

// --- Run detail Inspector: a step's browseable outputs. Results are the typed
// values a step published; the workspace is its output snapshot,
// walked read-only from the content-addressed store. ---

/** A step's named results (`GET …/steps/{step}/results`). Empty if it emitted
 * none. The Results tab, and the source the Outputs view derives from. With
 * `attempt`, that attempt's immutable evidence instead of the latest. */
export async function getStepResults(
  id: string,
  step: string,
  attempt?: string,
): Promise<StepResult[]> {
  const { data, error } = await api.GET("/v1/runs/{id}/steps/{step}/results", {
    params: { path: { id, step: stepSegment(id, step) }, query: attempt ? { attempt } : {} },
  });
  if (error || !data) {
    throw new Error(`failed to load results for ${step}`);
  }
  return data;
}

/** What an attempt consumed (`GET …/steps/{step}/consumed`): the map
 * `upstream step → attempt id` stamped at its launch. Bare = the attempt behind
 * the step's current evidence. Empty map when nothing was recorded. */
export async function getConsumed(
  id: string,
  step: string,
  attempt?: string,
): Promise<{ attempt: string; consumed: Record<string, string> }> {
  const { data, error } = await api.GET("/v1/runs/{id}/steps/{step}/consumed", {
    params: { path: { id, step: stepSegment(id, step) }, query: attempt ? { attempt } : {} },
  });
  if (error || !data) {
    throw new Error(`failed to load consumption for ${step}`);
  }
  return data as { attempt: string; consumed: Record<string, string> };
}

/** List a directory in a step's output workspace snapshot
 * (`GET …/steps/{step}/workspace?path=`). `available:false` when the step
 * produced no snapshot (still running, a gate, or a non-snapshotting backend). */
export async function listWorkspace(
  id: string,
  step: string,
  path = "",
  attempt?: string,
): Promise<WorkspaceListing> {
  const { data, error } = await api.GET("/v1/runs/{id}/steps/{step}/workspace", {
    params: { path: { id, step: stepSegment(id, step) }, query: attempt ? { path, attempt } : { path } },
  });
  if (error || !data) {
    throw new Error(`failed to browse workspace for ${step}`);
  }
  return data;
}

/** Browser URL for one workspace file's bytes (`GET …/steps/{step}/workspace/file?path=`,
 * streamed through the server — usable directly as an `<a href>`). With
 * `attempt`, reads that attempt's immutable snapshot. */
export function workspaceFileUrl(
  id: string,
  step: string,
  path: string,
  attempt?: string,
): string {
  const base =
    `${stepPath(id, step)}/workspace/file?path=${encodeURIComponent(path)}`;
  return attempt ? `${base}&attempt=${encodeURIComponent(attempt)}` : base;
}

/** The text of the answer each run read by [`getRun`] was parsed from, for
 * [`relaunchParams`]. */
const answerText = new WeakMap<RunStatus, string>();

/** Fetch a run's status + steps (dogfoods `GET /v1/runs/{id}`). */
export async function getRun(id: string): Promise<RunStatus> {
  const { data: text, error, response } = await api.GET("/v1/runs/{id}", {
    params: { path: { id } },
    parseAs: "text",
  });
  if (error || !text) {
    throw new RefusedError(`failed to load run ${id}`, response.status);
  }
  const data = JSON.parse(text) as RunStatus;
  answerText.set(data, text);
  rememberStepKeys(id, data.steps);
  return data;
}

/** Create a run from an inline pipeline (dogfoods `POST /v1/runs`). */
export async function createRun(req: CreateRunRequest): Promise<string> {
  const { data, error } = await api.POST("/v1/runs", { body: req });
  if (error || !data) {
    throw new Error("failed to create run");
  }
  return data.id;
}

/** A prior run's frozen launch parameters, `name → value` — used
 * to pre-fill a re-run. The generated schema types this opaquely; the values
 * are plain JSON scalars. Empty when the run took none. */
export function runParams(run: RunStatus): Record<string, unknown> {
  return (run.params ?? {}) as Record<string, unknown>;
}

/** A run's file inputs (`file_params` of `GET /v1/runs/{id}`), checked
 * entry by entry (`asRunFileParams`), so one bad entry never breaks the Run
 * page: empty for a run with none, or from a server that does not list
 * them. */
export function runFileParams(run: RunStatus): RunFileParam[] {
  return asRunFileParams(run.file_params);
}

/** The secrets a run was started with (`secret_params`), without their
 * values, checked as `runFileParams` is. */
export function runSecretParams(run: RunStatus): RunSecretParam[] {
  return asRunSecretParams((run as { secret_params?: unknown }).secret_params);
}

/** Where "New run with these inputs" on `run`'s page takes its files from:
 * `run` itself, and whether its retention has passed. */
export function filePrefill(run: RunStatus): PrefillFrom {
  const r = run.snapshot_retention;
  return {
    run: run.id,
    number: run.run_number ?? undefined,
    files: runFileParams(run),
    expired: !!r?.expired,
    expiresAt: r?.expires_at ?? undefined,
    retentionDays: r?.retention_days ?? undefined,
  };
}

/** A run's launch parameters for "New run with these inputs": as
 * [`runParams`], each number as the text the server wrote, so a large
 * integer keeps its digits and `1.0` stays a float. */
export function relaunchParams(run: RunStatus): Record<string, unknown> {
  const text = answerText.get(run);
  return text === undefined ? runParams(run) : priorParamsAsWritten(text);
}

// --- Run-Pipeline flow: repo → ref → catalog → pipeline →
// typed params → dispatch. One ref threads through; describe/catalog resolve it
// to a SHA the dispatch pins to. The UI eats the same endpoints the CLI does
// (invariant #5) — no client-side CEL, static validation only. ---

export type PipelineCatalog = { sha: string; pipelines: CatalogEntry[] };
export type PipelineInterface = {
  sha: string;
  manual: boolean;
  api: boolean;
  inputs: ParamSpec[];
  /** The steps each secret input goes to, by input name. */
  secret_steps?: Record<string, SecretStep[]>;
  /** The steps and gates a run started now would have. */
  steps: PlannedStep[];
  environment?: components["schemas"]["PipelineEnvironmentDto"] | null;
  /** Why the Environment would refuse a run started now from this ref. */
  refused?: string | null;
};
export type PlannedStep = components["schemas"]["PipelineStepDto"];
export type PipelineRecentRuns = components["schemas"]["PipelineRecentRunsResponse"];
/** Dispatch outcome: the new run id, or the server's fail-closed 4xx message
 * (parsed onto the offending field by the caller); no run is created on a
 * refusal. `unreached` when no answer came, or a gateway's 5xx (no text, or an
 * HTML page): a run may or may not exist. */
export type DispatchResult =
  | { ok: true; id: string }
  | { ok: false; status: number; message: string; code?: string; unreached?: true };

/** How a dispatch is sent, so that it can be sent again after a lost answer. */
export type DispatchStart = {
  /** The request's `Idempotency-Key`: the same for the same request
   * (`requestKeys` in request-keys.ts). */
  key: string;
  /** `GET /v1/about` said that the server starts one run for a key. A server
   * from before the keys ignores it, and starts a second run. */
  oneRun: boolean;
};

/** The `code` of the 409 a dispatch answers while the run an earlier request
 * with the same key asked for is still being created. */
const DISPATCH_IN_PROGRESS = "idempotency_key_in_progress";

/** The `code` of the 409 a dispatch answers when its ref moved since the form
 * was read: the dialog offers to read the form again for it alone. */
export const DISPATCH_REF_MOVED = "dispatch_ref_moved";

/** One branch or tag from the ref picker (`GET …/refs`). */
export type ForgeRef = components["schemas"]["RefDto"];

/** The repo's branches + tags for the ref picker (`GET …/refs?q=`), optionally
 * narrowed by a case-insensitive name substring. Branches sort before tags,
 * each group name-ascending, server-side, plus the repo's default branch when
 * the forge names it. Throws the server's text on error: the launcher then
 * takes a typed ref as it is and says the list could not be read, and the
 * Run dialog says it could not check that a branch still exists. */
export async function listRefs(
  org: string,
  repo: string,
  q?: string,
): Promise<{ refs: ForgeRef[]; defaultBranch: string | null }> {
  const { data, error, response } = await api.GET("/v1/repos/{org}/{repo}/refs", {
    params: { path: { org, repo }, query: q ? { q } : {} },
  });
  if (error !== undefined || !data) throw refusal(error, response, "list branches and tags");
  return { refs: data.refs, defaultBranch: data.default_branch ?? null };
}

/** The manually-dispatchable catalog at a ref (`GET …/pipelines?ref=`).
 * Throws the server's text on error. */
export async function listPipelines(
  org: string,
  repo: string,
  ref: string,
): Promise<PipelineCatalog> {
  const { data, error, response } = await api.GET("/v1/repos/{org}/{repo}/pipelines", {
    params: { path: { org, repo }, query: { ref } },
  });
  // The server's text says why, such as a name that is both a branch and a
  // tag and must be named in full.
  if (error !== undefined || !data) throw refusal(error, response, "list pipelines");
  return data as PipelineCatalog;
}

/** The most pages of them that are read: thousands of pipelines. */
const RECENT_PAGES = 10;

/** Each pipeline's recent runs, and the pipelines and refs the viewer used
 * last (`GET …/pipelines/recent-runs`). Null when they cannot be read: the Run
 * pipeline page works without them. */
export async function recentPipelineRuns(org: string, repo: string): Promise<PipelineRecentRuns | null> {
  try {
    let all: PipelineRecentRuns | null = null;
    let after: string | undefined;
    for (let page = 0; page < RECENT_PAGES; page++) {
      const { data } = await api.GET("/v1/repos/{org}/{repo}/pipelines/recent-runs", {
        params: { path: { org, repo }, query: { after } },
      });
      // A later page that cannot be read leaves the others, and `more`.
      if (!data) return all;
      const before: PipelineRecentRuns["pipelines"] = all ? (all as PipelineRecentRuns).pipelines : [];
      all = { ...data, pipelines: [...before, ...data.pipelines] };
      after = data.pipelines.at(-1)?.pipeline;
      if (!data.more || !after) break;
    }
    return all;
  } catch {
    return null;
  }
}

/** The compiled, typed parameter schema for one pipeline at a ref
 * (`GET …/pipelines/{name}/interface?ref=`). `inputs` is served opaquely, so we
 * assert it to the hand-authored `ParamSpec` shape. */
export async function pipelineInterface(
  org: string,
  repo: string,
  name: string,
  ref: string,
): Promise<PipelineInterface> {
  const { data, error, response } = await api.GET(
    "/v1/repos/{org}/{repo}/pipelines/{name}/interface",
    { params: { path: { org, repo, name }, query: { ref } } },
  );
  if (response.status === 400 && error && typeof error === "object" && "errors" in error) {
    throw new PipelineCompileError(error as unknown as CompileFailure);
  }
  if (error || !data) {
    throw new Error(
      response.status === 400
        ? `pipeline failed to compile: ${errorText(error)}`
        : response.status === 404
          ? `no pipeline "${name}" at ${ref}`
          : "failed to load pipeline interface",
    );
  }
  // `inputs` is served opaquely (`Record<string, never>[]`); reinterpret it as
  // the hand-authored ParamSpec shape via `unknown`.
  return data as unknown as PipelineInterface;
}

/** Dispatch a named pipeline at a ref (`POST …/dispatch`). Returns a result
 * union rather than throwing, so a fail-closed 4xx maps onto the form. The run
 * an earlier request with the same key started is a success too, with its id. */
export async function dispatchRun(
  org: string,
  repo: string,
  body: {
    ref: string;
    /** The commit the form was read at: the server refuses with 409 when
     * `ref` has moved since. */
    sha?: string;
    pipeline: string;
    params: Record<string, unknown>;
    kind?: DispatchKind;
    /** Optional operator reason — stamped as the run Headline. */
    reason?: string;
  },
  start: DispatchStart,
): Promise<DispatchResult> {
  const next = start.oneRun
    ? "Press Run again without changing the form: the same request is sent again, and it cannot start a second run."
    : "Check the repository's runs before you run it again.";
  let sent;
  try {
    sent = await api.POST("/v1/repos/{org}/{repo}/dispatch", {
      params: { path: { org, repo } },
      // The generated body types `params` opaquely (`Record<string, never>`); our
      // typed map is the intended JSON payload.
      body: body as never,
      headers: { "Idempotency-Key": start.key },
    });
  } catch (e) {
    // No answer: the request may have reached the server before the
    // connection failed, so a run may exist.
    const why = e instanceof Error && e.message ? ` (${e.message})` : "";
    return {
      ok: false,
      status: 0,
      unreached: true,
      message:
        `Could not reach the server${why}, so the run may or may not have started. ${next}`,
    };
  }
  const { data, error, response } = sent;
  if (data) return { ok: true, id: data.id };
  const code = (error as { code?: unknown } | undefined)?.code;
  const text = errorText(error);
  const page = response.headers.get("content-type")?.startsWith("text/html");
  if ((!text || page) && response.status >= 500) {
    // No text, or a page of its own, from a gateway in front of the server
    // (502, 504): it may have passed the request on before it failed, so a run
    // may exist.
    return {
      ok: false,
      status: response.status,
      unreached: true,
      message:
        `Could not start the run (${response.status}), and the answer does not say whether it started. ${next}`,
    };
  }
  if (code === DISPATCH_IN_PROGRESS) {
    return {
      ok: false,
      status: response.status,
      code,
      message: "The server is still creating this run. Press Run again in a few seconds to open it.",
    };
  }
  return {
    ok: false,
    status: response.status,
    message: text || `Could not start the run (${response.status}).`,
    ...(typeof code === "string" ? { code } : {}),
  };
}

export type CompileError = components["schemas"]["CompileErrorDto"];
export type CompileFailure = components["schemas"]["CompileErrorResponse"];

/** Thrown by [`pipelineInterface`] when the Pipeline does not compile: the
 *  server's errors, each with its fields. */
export class PipelineCompileError extends Error {
  constructor(readonly failure: CompileFailure) {
    super(`pipeline failed to compile: ${failure.message}`);
  }
}

export type RefusedRun = components["schemas"]["RefusedRunDto"];

/** A Project's triggers that did not become a Run (`GET …/refused-runs`). */
export async function listRefusedRuns(org: string, repo: string, limit = 50): Promise<RefusedRun[]> {
  const { data, error } = await api.GET("/v1/repos/{org}/{repo}/refused-runs", {
    params: { path: { org, repo }, query: { limit } },
  });
  if (error || !data) throw new Error(`failed to list refused runs for ${org}/${repo}`);
  return data.refused;
}

export type Schedule = components["schemas"]["ScheduleDto"];

/** A Project's `on: cron:` schedules, each with its next slot and its
 *  Pipeline's last fire (`GET …/schedules`). */
export async function listSchedules(org: string, repo: string): Promise<Schedule[]> {
  const { data, error } = await api.GET("/v1/repos/{org}/{repo}/schedules", {
    params: { path: { org, repo } },
  });
  if (error || !data) throw new Error(`failed to list schedules for ${org}/${repo}`);
  return data.schedules;
}

export type StepOrigin = components["schemas"]["StepOriginDto"];

/** Where a Step comes from (`GET /v1/runs/{id}/steps/{step}/origin`). */
export async function stepOrigin(run: string, step: string): Promise<StepOrigin> {
  const { data, error, response } = await api.GET("/v1/runs/{id}/steps/{step}/origin", {
    params: { path: { id: run, step: stepSegment(run, step) } },
  });
  if (error || !data) throw new Error(errorText(error) || `could not load where ${step} comes from (${response.status})`);
  return data;
}

export type RunManifest = components["schemas"]["RunManifestDto"];

/** The Pipeline file a Run was created from, as recorded at creation, and the
 * libraries its Steps were inlined from (`GET /v1/runs/{id}/manifest`).
 * `recorded` is false for an inline Run and for a Run created before the file
 * was recorded. */
export async function runManifest(run: string): Promise<RunManifest> {
  const { data, error, response } = await api.GET("/v1/runs/{id}/manifest", {
    params: { path: { id: run } },
  });
  if (error || !data) throw new Error(errorText(error) || `could not load the run's pipeline file (${response.status})`);
  return data;
}

/** A refused run action: the server's text, and the `code` of its JSON
 * answer when it sent one (`file_expired`: a Rerun or Retry of a run whose
 * file has expired), or `RUN_CHANGED`. */
export class RunActionError extends Error {
  readonly code: string | undefined;
  constructor(message: string, code?: string) {
    super(message);
    this.code = code;
  }
}

/** The `code` of a JSON error answer, if it has one. */
function codeOf(error: unknown): string | undefined {
  const code = error && typeof error === "object" ? (error as { code?: unknown }).code : undefined;
  return typeof code === "string" ? code : undefined;
}

/** The server's text for a refused run action, or what failed and the
 * status when it sent none. */
function refusal(error: unknown, response: Response, what: string): RunActionError {
  const code = response.status === 412 ? RUN_CHANGED : codeOf(error);
  return new RunActionError(errorText(error) || `Could not ${what} (${response.status}).`, code);
}

/** Rerun a step and its transitive descendants (`POST …/steps/{step}/rerun`).
 * The 202 body is the EXECUTED plan (git-bug 4afaa3e) — what actually re-armed,
 * so a widening between preview and confirm can be disclosed after the fact.
 * `tag` is the run's `rerun_etag` as read: the server refuses the request
 * (412, `RUN_CHANGED`) when the run was changed since, so the same request
 * sent again after a lost answer never reruns twice.
 * `null` if the server answered without a readable plan body (older server, or
 * the mock's catch-all) — the caller treats that as "nothing to compare". */
export async function rerunStep(id: string, step: string, tag?: string): Promise<RerunPlan | null> {
  const { data, error, response } = await api.POST("/v1/runs/{id}/steps/{step}/rerun", {
    params: { path: { id, step: stepSegment(id, step) }, header: { "If-Match": tag } },
  });
  if (error !== undefined || !response.ok) throw refusal(error, response, `rerun ${step}`);
  return data && Array.isArray(data.invalidated) ? data : null;
}

/** Retry a FAILED step — another attempt in the CURRENT
 * Take, no fork. 409 if the step is not failed (rerun it instead). Returns the
 * EXECUTED plan, and takes the run's tag, like `rerunStep`. */
export async function retryStep(id: string, step: string, tag?: string): Promise<RerunPlan | null> {
  const { data, error, response } = await api.POST("/v1/runs/{id}/steps/{step}/retry", {
    params: { path: { id, step: stepSegment(id, step) }, header: { "If-Match": tag } },
  });
  if (error !== undefined || !response.ok) throw refusal(error, response, `retry ${step}`);
  return data && Array.isArray(data.invalidated) ? data : null;
}

/** Ask anyway on a gate its `skip_when` skipped
 * (`POST …/gates/{step}/ask-anyway`): re-arm it without the condition, so a
 * person decides, and the Steps after it come back. A Rerun of the gate; 409
 * when the gate is not skipped by its condition now. Returns the EXECUTED
 * plan, and takes the run's tag, like `rerunStep`. */
export async function askAnyway(id: string, step: string, tag?: string): Promise<RerunPlan | null> {
  const { data, error, response } = await api.POST("/v1/runs/{id}/gates/{step}/ask-anyway", {
    params: { path: { id, step: stepSegment(id, step) }, header: { "If-Match": tag } },
  });
  if (error !== undefined || !response.ok) throw refusal(error, response, `ask anyway on ${step}`);
  return data && Array.isArray(data.invalidated) ? data : null;
}

/** Preview a rerun (`GET …/steps/{step}/rerun-plan`): what it would
 * actually execute, and whether expired workspace snapshots widen the scope
 * upstream. Read BEFORE the rerun, so a widened rerun is never a surprise. */
export async function fetchRerunPlan(id: string, step: string): Promise<RerunPlan> {
  const { data, error } = await api.GET("/v1/runs/{id}/steps/{step}/rerun-plan", {
    params: { path: { id, step: stepSegment(id, step) } },
  });
  if (error || !data) throw new RunActionError(`failed to plan rerun of ${step}`, codeOf(error));
  return data;
}

/** Pin this run's Workspace Snapshots (`POST …/snapshots-pin`):
 * keep them past the retention window for an investigation. Returns the run's
 * updated retention state. */
export async function pinSnapshots(id: string): Promise<RetentionInfo> {
  const { data, error } = await api.POST("/v1/runs/{id}/snapshots-pin", {
    params: { path: { id } },
  });
  if (error || !data) throw new Error(`failed to pin snapshots of run ${id}`);
  return data;
}

/** Release the pin (`DELETE …/snapshots-pin`) — back to the ordinary window. */
export async function unpinSnapshots(id: string): Promise<RetentionInfo> {
  const { data, error } = await api.DELETE("/v1/runs/{id}/snapshots-pin", {
    params: { path: { id } },
  });
  if (error || !data) throw new Error(`failed to unpin snapshots of run ${id}`);
  return data;
}

export type FileDeletion = components["schemas"]["FileDeletionDto"];
export type FileDeletionPreview = components["schemas"]["FileDeletionPreviewDto"];
export type FileDeletionRequest = components["schemas"]["FileDeletionRequest"];

/** The requests to delete files of a run before their retention ends, the latest first. */
export async function listFileDeletions(id: string): Promise<FileDeletion[]> {
  const { data, error, response } = await api.GET("/v1/runs/{id}/file-deletions", { params: { path: { id } } });
  if (error !== undefined || !data) throw refusal(error, response, "read the deleted files");
  return data;
}

/** What deleting the files of a run would leave, and what stands against it. */
export async function previewFileDeletion(id: string): Promise<FileDeletionPreview> {
  const { data, error, response } = await api.GET("/v1/runs/{id}/file-deletions/preview", {
    params: { path: { id } },
  });
  if (error !== undefined || !data) throw refusal(error, response, "read what would be deleted");
  return data;
}

/** Delete files of a run. Asks for a passkey on the way. */
export async function deleteRunFiles(id: string, body: FileDeletionRequest): Promise<FileDeletion> {
  const { data, error, response } = await api.POST("/v1/runs/{id}/file-deletions", {
    params: { path: { id } },
    body,
  });
  if (error !== undefined || !data) throw refusal(error, response, "delete the files");
  return data;
}

/** Cancel a run — steps settle Cancelled, Pods tear down (`POST …/cancel`). */
export async function cancelRun(id: string): Promise<void> {
  const { error, response } = await api.POST("/v1/runs/{id}/cancel", {
    params: { path: { id } },
  });
  if (error !== undefined || !response.ok) throw refusal(error, response, "cancel the run");
}

/** The approvals recorded on a manual gate, and whether they released it.
 * `approvals` is absent when the gate had already released. */
export type GateApproval = components["schemas"]["GateApprovalDto"];

/** Approve wait `attempt` of a `manual` gate (its open wait, `openWait`).
 * Append-only and idempotent: the principal's approval is RECORDED, and the
 * gate releases only once the accumulated approvers satisfy the target
 * environment's protection rules — a plain gate releases on the first
 * approval. So `released: false` is a normal outcome, not an error: it means
 * "counted, quorum not met", or, with `releases_at`, "approvals in, the wait
 * timer still runs".
 * 404 when the step is not a gate; 409 once it is no longer awaiting a decision
 * (a released or terminal gate cannot be reopened), or when `attempt` is no
 * longer its open wait (a Rerun or a retry opened another). `timer`/`external`
 * gates are NOT approvable — they release by other means. */
export async function approveGate(id: string, step: string, attempt: string): Promise<GateApproval> {
  const { data, error, response } = await api.POST("/v1/runs/{id}/gates/{step}/approve", {
    params: { path: { id, step: stepSegment(id, step) } },
    body: { attempt },
  });
  // A refusal can say the approval was recorded and the gate holds ("approval
  // recorded, but the gate does not release: …"): the text is shown as sent.
  if (error !== undefined || !data) throw refusal(error, response, `approve ${step}`);
  return data;
}

/** Reject wait `attempt` of a waiting gate — fail it with a reason
 * (`POST …/gates/{step}/reject`). Any gate kind (`manual`/`timer`/`external`/
 * `plugin`) that is pending and reached. The gate's Attempt fails with the
 * reason and who rejected it, its dependents are skipped, and the run ends
 * `failed`. The server's own words come back on failure: 400 for a
 * missing/over-long reason, 409 for a gate that is not rejectable, not
 * pending, not reached yet, or no longer waiting on `attempt`. */
export async function rejectGate(id: string, step: string, attempt: string, reason: string): Promise<void> {
  const { error, response } = await api.POST("/v1/runs/{id}/gates/{step}/reject", {
    params: { path: { id, step: stepSegment(id, step) } },
    body: { attempt, reason },
  });
  if (error !== undefined || !response.ok) {
    throw refusal(error, response, `reject ${step}`);
  }
}

/** An Upload the server holds (`POST …/uploads`, 201): what the dispatch
 * names, and the file as the server stored it. */
export type Uploaded = { id: string; filename: string; size: number; sha256: string; expires_at?: number };

/** How an upload ended: the Upload, or why not. `network` when no answer
 * came (the connection was lost), `aborted` when the caller stopped it;
 * otherwise the status, the server's text, its JSON `code` when it sent
 * one (`upload_too_large`, `upload_timed_out`), and its `Retry-After` header
 * when it named a wait (a 429 or 503 while it is busy with other files). */
export type UploadOutcome =
  | { ok: true; upload: Uploaded }
  | {
      ok: false;
      status: number;
      message: string;
      code?: string;
      retryAfter?: string;
      network?: boolean;
      aborted?: boolean;
    };

/** Upload a file for a run's file input (`POST /v1/repos/{org}/{repo}/uploads`)
 * with `XMLHttpRequest`, which reports the bytes sent as they go. The body is
 * the file's bytes; the session cookie goes with it, and the CSRF token in
 * `x-csrf-token`, as every other request sends it. `maxSize` is the input's
 * limit, so the server refuses a larger file before storing it. Aborting
 * `signal` stops the upload. Never throws. */
export function uploadFile(
  org: string,
  repo: string,
  file: Blob,
  opts: { filename: string; maxSize?: number; onProgress?: (sent: number) => void; signal?: AbortSignal },
): Promise<UploadOutcome> {
  const query = `filename=${encodeURIComponent(opts.filename)}${
    opts.maxSize !== undefined ? `&max_size=${opts.maxSize}` : ""
  }`;
  const url = `/v1/repos/${encodeURIComponent(org)}/${encodeURIComponent(repo)}/uploads?${query}`;
  return new Promise((resolve) => {
    const xhr = new XMLHttpRequest();
    const stop = () => xhr.abort();
    opts.signal?.addEventListener("abort", stop);
    const done = (o: UploadOutcome) => {
      opts.signal?.removeEventListener("abort", stop);
      resolve(o);
    };
    xhr.open("POST", url);
    xhr.withCredentials = true;
    xhr.setRequestHeader("content-type", "application/octet-stream");
    const csrf = csrfToken();
    if (csrf) xhr.setRequestHeader("x-csrf-token", csrf);
    xhr.upload.onprogress = (e: ProgressEvent) => opts.onProgress?.(e.loaded);
    xhr.onload = () => {
      const text = typeof xhr.responseText === "string" ? xhr.responseText : "";
      let body: unknown = null;
      try {
        body = JSON.parse(text);
      } catch {
        /* a plain-text answer */
      }
      if (xhr.status === 201 || xhr.status === 200) {
        const u = body as Partial<Uploaded> | null;
        if (u && typeof u.id === "string" && typeof u.size === "number" && typeof u.sha256 === "string") {
          done({ ok: true, upload: { ...u, filename: u.filename ?? opts.filename } as Uploaded });
          return;
        }
      }
      if (xhr.status === 401) setUnauthenticated(true);
      const retryAfter = xhr.getResponseHeader("retry-after");
      done({
        ok: false,
        status: xhr.status,
        message: (body !== null ? errorText(body) : text).trim() || `The upload failed (${xhr.status}).`,
        code: codeOf(body),
        ...(retryAfter !== null ? { retryAfter } : {}),
      });
    };
    xhr.onerror = () => done({ ok: false, status: 0, message: "", network: true });
    xhr.onabort = () => done({ ok: false, status: 0, message: "", aborted: true });
    if (opts.signal?.aborted) {
      done({ ok: false, status: 0, message: "", aborted: true });
      return;
    }
    xhr.send(file);
  });
}

/** Whether a run status is terminal (no further updates will stream). A
 * dead-lettered run is terminal too: the engine gave up on it, so the page
 * stops polling, drops the Live mark and offers no Cancel. */
export function isTerminal(status: string): boolean {
  return (
    status === "succeeded" ||
    status === "failed" ||
    status === "cancelled" ||
    status === "dead_lettered"
  );
}
