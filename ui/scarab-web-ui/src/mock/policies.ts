// Policy fixtures for mock mode (`just ui mock`): the org's CEL Policies (one
// in audit mode, two enforced, one deleted) and a library list, their
// version histories, a decision log, the checkpoint schemas, and a Run whose
// deploy Step a Policy refused at launch:
//
//   /orgs/acme/settings/policies                the list, with 7-day counts
//   /orgs/acme/settings/policies/pol-1          the editor (pol-1?tab=history: the history)
//   /orgs/acme/settings/policies/new            a new policy
//   /acme/orders-api/runs/<POLICY_RUN_ID>       the Run page's Policies strip
//
// The checkpoint schemas are the server's own `GET /v1/policy-checkpoints`
// answer, captured once. The mock does not evaluate CEL: its checker finds
// unknown fields and unguarded optional ones by pattern, and "Try it" marks
// the newest decisions at the draft's checkpoint as changed. A Policy saved
// from YAML keeps its text (release-from-main was), and an import is planned
// by name against these Policies, with the file cut and each document's text
// compared by the rules the server uses (`splitDocuments`, `sameStoredText`).
// Writes are kept for the page load.
import checkpoints from "../fixtures/policy-checkpoints.json";
import type { components } from "../api/schema";
import { me } from "./identity";
import { canonicalJson, sameStoredText, splitDocuments } from "../policy-yaml";

const now = Date.now();
const min = 60_000;
const day = 86_400_000;
const ago = (ms: number) => now - ms;

export const POLICY_RUN_ID = "0190f8a2000071fb8c00b01c7e0a5e11";

type Body = Record<string, unknown> & {
  name: string;
  checkpoint: string;
  mode?: string;
  match?: Record<string, string[]>;
  rules?: { when: string; effect: unknown; message: string }[];
  setting?: Record<string, Record<string, string[]>>;
};

type MockPolicy = {
  id: string;
  level: string;
  org: string;
  project?: string;
  name: string;
  version: number;
  policy: Body;
  content_hash: string;
  created_at: number;
  updated_at: number;
  deleted: boolean;
  yaml?: string;
  managed_by_chart?: { changed_at: number };
};

type MockVersion = {
  version: number;
  policy: Body;
  content_hash: string;
  author: string;
  reason: string;
  step_up_ref: string | null;
  deleted: boolean;
  at: number;
  yaml?: string;
};

const EMPTY_MATCH: Record<string, string[]> = { projects: [], except_projects: [], environments: [], trigger_kinds: [] };

const cel = (
  name: string,
  checkpoint: string,
  mode: string,
  when: string,
  message: string,
  match: Record<string, string[]> = {},
): Body => ({
  name,
  checkpoint,
  match: { ...EMPTY_MATCH, ...match },
  mode,
  rules: [{ when, effect: "deny", message }],
});

const FORK_DEPLOYS = "trigger.fork && pipeline.deploy";
const FORK_MESSAGE = "A pull request from a fork may not deploy to production.";
const LATEST = "step.image.endsWith(':latest')";
const LATEST_MESSAGE = "Pin the image by tag or digest, not :latest.";

/** Each Policy's versions, oldest first; the Policy is its last. */
const history: Record<string, MockVersion[]> = {
  "pol-1": [
    version(1, cel("no-fork-deploys", "run.create", "audit", FORK_DEPLOYS, FORK_MESSAGE), 30, "first draft"),
    version(
      2,
      cel("no-fork-deploys", "run.create", "audit", FORK_DEPLOYS, FORK_MESSAGE, { environments: ["production"] }),
      12,
      "production only",
    ),
    version(
      3,
      cel("no-fork-deploys", "run.create", "enforce", FORK_DEPLOYS, FORK_MESSAGE, { environments: ["production"] }),
      2,
      "no would-denies in a week of audit",
    ),
  ],
  "pol-2": [
    {
      ...version(
        1,
        cel(
          "release-from-main",
          "run.create",
          "audit",
          "pipeline.deploy && has(trigger.ref) && trigger.ref != 'refs/heads/main'",
          "Deploy from main.",
          { projects: ["orders-*", "inventory-*"], except_projects: ["inventory-legacy"] },
        ),
        5,
        "see who deploys from branches",
      ),
      yaml: [
        "# Deploys come from main. In audit mode until the release team has looked",
        "# at who deploys from a branch.",
        "kind: policy",
        "name: release-from-main",
        "checkpoint: run.create",
        "mode: audit",
        "match:",
        '  projects: ["orders-*", "inventory-*"]',
        '  except_projects: ["inventory-legacy"]  # retired, deploys from a branch',
        "rules:",
        "  - when: pipeline.deploy && has(trigger.ref) && trigger.ref != 'refs/heads/main'",
        "    effect: deny",
        '    message: "Deploy from main."',
        "",
      ].join("\n"),
    },
  ],
  "pol-3": [
    version(
      1,
      {
        name: "approved-libraries",
        checkpoint: "run.create",
        match: EMPTY_MATCH,
        mode: "enforce",
        setting: { libraries_allowed: { sources: ["github.com/thulasi-ram/*", "github.com/acme/*"] } },
      },
      20,
      "",
    ),
  ],
  "pol-4": [
    version(1, cel("old-rule", "run.create", "enforce", "false", "never"), 40, ""),
    { ...version(2, cel("old-rule", "run.create", "enforce", "false", "never"), 35, "unused"), deleted: true, step_up_ref: "conf-1" },
  ],
  "pol-5": [
    version(1, cel("no-latest-images", "step.admit", "audit", "step.image.endsWith('latest')", LATEST_MESSAGE), 9, ""),
    { ...version(2, cel("no-latest-images", "step.admit", "enforce", LATEST, LATEST_MESSAGE), 3, "tag suffix only"), step_up_ref: null },
  ],
  // The Helm chart owns this one: its page is read-only.
  "pol-6": [
    {
      ...version(1, cel("no-deploys-from-forks", "run.create", "enforce", "pipeline.deploy && trigger.fork", "No deploys from a fork."), 2, ""),
      author: "server:chart",
    },
  ],
};

function version(v: number, policy: Body, daysAgo: number, reason: string): MockVersion {
  return {
    version: v,
    policy,
    content_hash: `9f2c${v}`.padEnd(64, "0"),
    author: "a.kim",
    reason,
    step_up_ref: null,
    deleted: false,
    at: ago(daysAgo * day),
  };
}

const policies: MockPolicy[] = Object.entries(history).map(([id, vs]) => {
  const last = vs[vs.length - 1]!;
  return {
    id,
    level: "org",
    org: "acme",
    name: last.policy.name,
    version: last.version,
    policy: last.policy,
    content_hash: last.content_hash,
    created_at: vs[0]!.at,
    updated_at: last.at,
    ...(last.author === "server:chart" ? { managed_by_chart: { changed_at: last.at } } : {}),
    deleted: last.deleted,
    ...(last.yaml ? { yaml: last.yaml } : {}),
  };
});

// ── Decisions ────────────────────────────────────────────────────────────────

type Outcome = "not_matched" | "passed" | "denied" | "would_deny";

const result = (policyId: string, kind: Outcome, message = "") => {
  const p = policies.find((x) => x.id === policyId)!;
  return {
    policy_id: policyId,
    version: p.version,
    name: p.name,
    level: "org",
    mode: p.policy.mode ?? "enforce",
    outcome: kind === "denied" || kind === "would_deny" ? { kind, messages: [message] } : { kind },
  };
};

const runCreateInput = (project: string, ref: string, fork: boolean) => ({
  org: { name: "acme" },
  project: { name: project },
  trigger: { kind: fork ? "pull_request" : "push", ref, sha: "4e1d2c3b", fork, actor: "a.kim", principal: "a.kim" },
  pipeline: { name: "deploy", environment: "production", deploy: true },
  steps: [
    { id: "build", image: "ghcr.io/acme/builder:1.4", deploy: false, secrets: [], origin: [], upstream_gates: [] },
    { id: "deploy", image: "ghcr.io/acme/deployer:latest", deploy: true, secrets: ["KUBECONFIG"], origin: [], upstream_gates: [] },
  ],
  gates: [],
  time: new Date(ago(40 * min)).toISOString(),
});

const stepAdmitInput = (step: string, image: string, at: number) => ({
  org: { name: "acme" },
  project: { name: "orders-api" },
  step: { id: step, image, deploy: step === "deploy", secrets: step === "deploy" ? ["KUBECONFIG"] : [], uses_environment_authority: step === "deploy", origin: [] },
  attempt: 1,
  run: { id: POLICY_RUN_ID, ref: "refs/heads/release-2", environment: "production" },
  environment: { has_approvers: false, ref_allowed: true, max_approval_age_s: 86400 },
  approvals: [],
  time: new Date(at).toISOString(),
});

type Result = ReturnType<typeof result>;

const decision = (
  id: string,
  at: number,
  checkpoint: string,
  project: string,
  runId: string | null,
  results: Result[],
  input: unknown,
  step?: string,
) => {
  const messages = results.flatMap((r) =>
    r.outcome.kind === "denied" ? ((r.outcome as { messages?: string[] }).messages ?? []) : [],
  );
  return {
    id,
    org: "acme",
    project,
    run_id: runId,
    step_id: step ?? null,
    attempt: step ? 1 : null,
    at,
    decision: {
      checkpoint,
      schema_version: 1,
      input,
      policy_set_digest: "ab12".padEnd(64, "0"),
      results,
      outcome: messages.length > 0 ? { kind: "deny", messages } : { kind: "allow" },
    },
  };
};

/** The org log, newest first. */
const decisions = [
  decision("dec-7", ago(35 * min), "step.admit", "orders-api", POLICY_RUN_ID,
    [result("pol-5", "denied", LATEST_MESSAGE)], stepAdmitInput("deploy", "ghcr.io/acme/deployer:latest", ago(35 * min)), "deploy"),
  decision("dec-6", ago(39 * min), "step.admit", "orders-api", POLICY_RUN_ID,
    [result("pol-5", "passed")], stepAdmitInput("build", "ghcr.io/acme/builder:1.4", ago(39 * min)), "build"),
  decision("dec-5", ago(40 * min), "run.create", "orders-api", POLICY_RUN_ID,
    [result("pol-1", "passed"), result("pol-2", "would_deny", "Deploy from main."), result("pol-3", "passed")],
    runCreateInput("orders-api", "refs/heads/release-2", false)),
  decision("dec-4", ago(2 * 60 * min), "run.create", "scarab", null,
    [result("pol-1", "denied", FORK_MESSAGE), result("pol-2", "not_matched"), result("pol-3", "passed")],
    runCreateInput("scarab", "refs/pull/131/head", true)),
  decision("dec-3", ago(26 * 60 * min), "run.create", "inventory-svc", "0190f8a2000071fb8c00000000000d03",
    [result("pol-1", "passed"), result("pol-2", "would_deny", "Deploy from main."), result("pol-3", "passed")],
    runCreateInput("inventory-svc", "refs/heads/hotfix", false)),
  decision("dec-2", ago(50 * 60 * min), "run.create", "scarab", "0190f8a2000071fb8c00000000000d02",
    [result("pol-1", "passed"), result("pol-2", "not_matched"), result("pol-3", "passed")],
    runCreateInput("scarab", "refs/heads/main", false)),
  decision("dec-1", ago(9 * day), "run.create", "orders-api", "0190f8a2000071fb8c00000000000d01",
    [result("pol-1", "passed"), result("pol-2", "would_deny", "Deploy from main."), result("pol-3", "passed")],
    null),
];

// ── The Run a Policy refused a Step of ───────────────────────────────────────

const policyRunStatus = {
  id: POLICY_RUN_ID,
  status: "failed",
  run_number: 88,
  pipeline: "deploy",
  trigger_title: "Deploy release-2 to production",
  origin_pr_base: null,
  params: {},
  snapshot_retention: { retention_days: 14, expired: false, pinned: false },
  steps: [
    {
      id: "build",
      status: "succeeded",
      attempts: 1,
      needs: [],
      attempt_list: [{ id: "a1", started_at: ago(39 * min), failed: false, outcome: "succeeded" }],
    },
    {
      id: "deploy",
      status: "failed",
      attempts: 1,
      deploy: true,
      needs: ["build"],
      attempt_list: [
        {
          id: "a1",
          started_at: ago(35 * min),
          failed: true,
          failure: "step",
          failure_detail: `policy \`no-latest-images\`: ${LATEST_MESSAGE}`,
          outcome: "failed",
        },
      ],
    },
  ],
};

const sse = (at: number, kind: unknown) =>
  `data: ${JSON.stringify({ version: 1, run: POLICY_RUN_ID, at, kind })}\n\n`;
const policyRunEvents = [
  sse(ago(40 * min), {
    Raw: {
      trigger: {
        event: {
          kind: "push",
          branch: "release-2",
          ref: "refs/heads/release-2",
          sha: "4e1d2c3b5a69788796a5b4c3d2e1f0a9",
          repo: { owner: "acme", name: "orders-api" },
        },
      },
      actor: "a.kim",
    },
  }),
  sse(ago(39 * min), { AttemptStarted: { step: "build", attempt: "a1" } }),
  sse(ago(36 * min), { AttemptFinished: { step: "build", attempt: "a1" } }),
  sse(ago(36 * min), { StepTransitioned: { step: "build", from: "Running", to: "Succeeded" } }),
  sse(ago(35 * min), { AttemptStarted: { step: "deploy", attempt: "a1" } }),
  sse(ago(35 * min), { AttemptFinished: { step: "deploy", attempt: "a1", failure: "step" } }),
  sse(ago(35 * min), { StepTransitioned: { step: "deploy", from: "Running", to: "Failed" } }),
].join("");

// ── The mock checker ─────────────────────────────────────────────────────────

type Schema = {
  variables: { name: string; ty: { kind: string; of?: unknown }; optional: boolean }[];
  structs: Record<string, { fields: { name: string; ty: { kind: string; of?: unknown }; optional: boolean }[] }>;
};
const schemaOf = (c: string) => checkpoints.find((x) => x.checkpoint === c)?.schema as unknown as Schema | undefined;

type Diag = { severity: string; at: string; line: number; column: number; expr: string; message: string };
const diag = (severity: string, at: string, message: string, line = 0, column = 0, expr = ""): Diag => ({
  severity,
  at,
  line,
  column,
  expr,
  message,
});

/** The 1-based line and column of `index` in `text`. */
function position(text: string, index: number): [number, number] {
  const before = text.slice(0, index).split("\n");
  return [before.length, before[before.length - 1]!.length + 1];
}

function check(body: Body | null): unknown {
  if (!body || typeof body.name !== "string" || typeof body.checkpoint !== "string") {
    return {
      ok: false,
      policy: null,
      diagnostics: [diag("error", "", "invalid Policy: missing field `name` or `checkpoint`")],
      rules: [],
    };
  }
  const out: Diag[] = [];
  const reads: { index: number; predicate: string; reads: string[] }[] = [];
  if (!/^[A-Za-z0-9._-]{1,100}$/.test(body.name)) {
    out.push(diag("error", "name", `\`${body.name}\`: a Policy name is 1 to 100 letters, digits, \`-\`, \`_\` or \`.\``));
  }
  const schema = schemaOf(body.checkpoint);
  if (!schema) out.push(diag("error", "checkpoint", `checkpoint \`${body.checkpoint}\` is not yet supported`));
  if (body.checkpoint !== "run.create" && (body.match?.trigger_kinds ?? []).length > 0) {
    out.push(diag("error", "match.trigger_kinds", `\`trigger_kinds\` is matched at \`run.create\` only, not at \`${body.checkpoint}\``));
  }
  const rules = body.rules ?? [];
  if (!body.setting && rules.length === 0) out.push(diag("error", "rules", "a Policy needs at least one rule"));
  const warnings: Diag[] = [];
  rules.forEach((r, i) => {
    const at = `rules[${i}]`;
    if (!r.message?.trim()) out.push(diag("error", `${at}.message`, "a message cannot be empty"));
    if (!r.when?.trim()) {
      out.push(diag("error", `${at}.when`, "does not parse: the condition is empty", 1, 1));
      return;
    }
    if (!schema) return;
    let failed = false;
    const seen = new Set<string>();
    for (const m of r.when.matchAll(/\b([a-z_]+)\.([A-Za-z_]+)/g)) {
      const v = schema.variables.find((x) => x.name === m[1]);
      if (!v) continue;
      seen.add(v.name);
      if (v.ty.kind !== "struct") continue;
      const field = schema.structs[v.ty.of as string]?.fields.find((f) => f.name === m[2]);
      const [line, column] = position(r.when, m.index!);
      if (!field) {
        out.push(diag("error", `${at}.when`, `\`${v.ty.of}\` has no field \`${m[2]}\``, line, column, m[0]));
        failed = true;
        continue;
      }
      seen.add(`${m[1]}.${m[2]}`);
      if (field.optional && !r.when.includes(`has(${m[0]})`)) {
        warnings.push(
          diag("warning", `${at}.when`, `\`${m[0]}\` may be absent; test it with \`has(${m[0]})\` first, or a Run without it is denied`, line, column, m[0]),
        );
      }
    }
    if (!failed) reads.push({ index: i, predicate: "cel", reads: [...seen].sort() });
  });
  if (body.setting) reads.push({ index: 0, predicate: "typed", reads: [] });
  const errors = out.filter((d) => d.severity === "error");
  return { ok: errors.length === 0, policy: normalize(body), diagnostics: [...errors, ...warnings], rules: reads };
}

/** A body as the server returns one: every `match` list, and `mode`, which
 *  is `enforce` when the author left it out. */
function normalize(body: Body): Body {
  const { kind: _kind, ...rest } = body as Body & { kind?: unknown };
  return { ...rest, match: { ...EMPTY_MATCH, ...(body.match ?? {}) }, mode: body.mode ?? "enforce" };
}

/** `line` without a trailing `# comment` outside quotes. */
function stripComment(line: string): string {
  let quote: string | null = null;
  for (let i = 0; i < line.length; i++) {
    const c = line[i]!;
    if (quote) {
      if (c === quote) quote = null;
    } else if (c === "'" || c === '"') {
      quote = c;
    } else if (c === "#" && (i === 0 || /\s/.test(line[i - 1]!))) {
      return line.slice(0, i).trimEnd();
    }
  }
  return line;
}

/** The body a create or update names, `yaml` as the text kept with it, or a
 *  refusal. */
function authored(b: Record<string, unknown>): { body: Body; yaml?: string } | Response {
  if (typeof b.yaml === "string") {
    // A leading byte order mark is dropped from what is stored, as the
    // server drops it.
    const text = b.yaml.replace(/^\uFEFF/, "");
    const parsed = readYaml(text);
    if (!parsed) return new Response("the YAML does not parse", { status: 400 });
    return { body: normalize(parsed), yaml: text };
  }
  if (b.policy && typeof b.policy === "object") return { body: normalize(b.policy as Body) };
  return new Response("name exactly one of `policy` and `yaml`", { status: 400 });
}

/** The live Policy a planned document has the name of: its kind (`rules`
 *  or its setting's name) and a list's entries, as the server describes
 *  it. */
function existingOf(id: string, version: number, body: Body) {
  const setting = (body as { setting?: Record<string, { sources?: string[]; installations?: string[] }> }).setting;
  const kind = setting ? Object.keys(setting)[0]! : "rules";
  const list = setting ? Object.values(setting)[0] : undefined;
  return {
    id,
    version,
    mode: body.mode ?? "enforce",
    kind,
    ...(list ? { entries: list.sources ?? list.installations ?? [] } : {}),
  };
}

/** The import plan: the file cut into its documents as the server cuts it,
 *  each document read, checked, and matched by name against the org's live
 *  Policies. */
function importPlan(file: string): unknown {
  const rows = splitDocuments(file)
    .map((d, index) => {
      const text = d.text;
      const parsed = readYaml(text);
      const checked = parsed
        ? (check(parsed) as { ok: boolean; policy: Body | null; diagnostics: Diag[] })
        : { ok: false, policy: null, diagnostics: [diag("error", "", "the YAML does not parse")] };
      const body = checked.policy;
      const live = body ? policies.find((x) => !x.project && !x.deleted && x.name === body.name) : undefined;
      const status = !checked.ok
        ? "error"
        : !live
          ? "new"
          : canonicalJson(live.policy) === canonicalJson(body) && sameStoredText(live.yaml, text)
            ? "unchanged"
            : "changed";
      return {
        index,
        line: d.line,
        status,
        ...(body ? { name: body.name, mode: body.mode, policy: body } : {}),
        diagnostics: checked.diagnostics,
        ...(live ? { existing: existingOf(live.id, live.version, live.policy) } : {}),
        yaml: text,
      };
    });
  // Two documents with one name are both errors.
  for (const r of rows) {
    if (r.name && rows.filter((x) => x.name === r.name).length > 1) {
      r.status = "error";
      r.diagnostics = [diag("error", "name", `another document in the file is named \`${r.name}\``), ...r.diagnostics];
    }
  }
  return { documents: rows };
}

/** A `kind: policy` YAML file of the shape the editor's Copy YAML writes:
 *  `key: value` lines, `match:` and `setting:` maps of flow lists, and
 *  `rules:` items with a `|-` block or a quoted condition. JSON is read
 *  too. Anything else is not a Policy here. */
function readYaml(text: string): Body | null {
  try {
    return JSON.parse(text) as Body;
  } catch {
    /* YAML below */
  }
  const value = (v: string): unknown => {
    const t = v.trim();
    try {
      return JSON.parse(t);
    } catch {
      return t.replace(/^'(.*)'$/, "$1");
    }
  };
  const out: Record<string, unknown> = {};
  const lines = text.split("\n");
  let section: "match" | "rules" | "setting" | null = null;
  let settingKind = "";
  for (let i = 0; i < lines.length; i++) {
    const line = stripComment(lines[i]!);
    if (line.trim() === "" || line.trim().startsWith("#")) continue;
    const top = /^([a-z_]+):\s*(.*)$/.exec(line);
    if (top) {
      section = null;
      if (top[2] === "") {
        section = top[1] as "match" | "rules" | "setting";
        if (section === "rules") out.rules = [];
        else out[top[1]!] = {};
      } else if (top[1] !== "kind") {
        out[top[1]!] = value(top[2]!);
      }
      continue;
    }
    if (section === "rules") {
      const item = /^\s*(-\s+)?([a-z_]+):\s*(.*)$/.exec(line);
      if (!item) return null;
      const rules = out.rules as Record<string, unknown>[];
      if (item[1]) rules.push({});
      const rule = rules[rules.length - 1];
      if (!rule) return null;
      if (item[3] === "|-" || item[3] === "|") {
        const block: string[] = [];
        const indent = (lines[i + 1] ?? "").length - (lines[i + 1] ?? "").trimStart().length;
        while (i + 1 < lines.length && (lines[i + 1]!.trim() === "" || lines[i + 1]!.length - lines[i + 1]!.trimStart().length >= indent)) {
          block.push(lines[++i]!.slice(indent));
        }
        rule[item[2]!] = block.join("\n").replace(/\n+$/, "");
      } else {
        rule[item[2]!] = value(item[3]!);
      }
      continue;
    }
    const nested = /^(\s+)([a-z_]+):\s*(.*)$/.exec(line);
    if (!nested) return null;
    if (section === "match") (out.match as Record<string, unknown>)[nested[2]!] = value(nested[3]!);
    else if (section === "setting") {
      if (nested[3] === "") {
        settingKind = nested[2]!;
        (out.setting as Record<string, unknown>)[settingKind] = {};
      } else {
        ((out.setting as Record<string, Record<string, unknown>>)[settingKind] ??= {})[nested[2]!] = value(nested[3]!);
      }
    } else return null;
  }
  return out as Body;
}

// ── Routes ───────────────────────────────────────────────────────────────────

const verdict = (r: { mode: string; outcome: { kind: string } } | undefined) =>
  !r ? "allow" : r.outcome.kind === "denied" ? "deny" : r.outcome.kind === "would_deny" ? "would_deny" : "allow";

function counts(since: number) {
  const by = new Map<string, { policy_id: string; matched: number; denied: number; would_deny: number }>();
  for (const d of decisions) {
    if (d.at < since) continue;
    for (const r of d.decision.results) {
      if (r.outcome.kind === "not_matched") continue;
      const c = by.get(r.policy_id) ?? { policy_id: r.policy_id, matched: 0, denied: 0, would_deny: 0 };
      c.matched += 1;
      if (r.outcome.kind === "denied") c.denied += 1;
      if (r.outcome.kind === "would_deny") c.would_deny += 1;
      by.set(r.policy_id, c);
    }
  }
  return [...by.values()].sort((a, b) => (a.policy_id < b.policy_id ? -1 : 1));
}

let nextId = 6;

function save(p: MockPolicy, body: Body, yaml: string | undefined, reason: string, deleted = false) {
  const enforced = p.policy.mode === "enforce";
  p.version += 1;
  p.policy = body;
  p.name = body.name;
  p.updated_at = Date.now();
  p.deleted = deleted;
  if (yaml === undefined) delete p.yaml;
  else p.yaml = yaml;
  (history[p.id] ??= []).push({
    ...version(p.version, body, 0, reason),
    at: Date.now(),
    deleted,
    step_up_ref: enforced ? `conf-${p.version}` : null,
    ...(yaml === undefined ? {} : { yaml }),
  });
}

/** The policy routes, or null to fall through. */
export function policyRoute(
  p: string,
  search: string,
  method: string,
  body: string,
  json: (body: unknown, init?: ResponseInit) => Response,
): Response | null {
  const q = new URLSearchParams(search);
  const read = (): Record<string, unknown> => {
    try {
      return JSON.parse(body) as Record<string, unknown>;
    } catch {
      return {};
    }
  };
  let m: RegExpMatchArray | null;

  if (p === "/v1/policy-checkpoints") return json(checkpoints);

  if (p === `/v1/runs/${POLICY_RUN_ID}`) return json(policyRunStatus);
  if (p === `/v1/runs/${POLICY_RUN_ID}/events`) {
    return new Response(policyRunEvents, { status: 200, headers: { "content-type": "text/event-stream" } });
  }
  if (p === `/v1/runs/${POLICY_RUN_ID}/artifacts` || p === `/v1/runs/${POLICY_RUN_ID}/services`) return json([]);
  if ((m = p.match(/^\/v1\/runs\/([^/]+)\/policy-decisions$/))) {
    const run = decodeURIComponent(m[1]!);
    return json(decisions.filter((d) => d.run_id === run).sort((a, b) => a.at - b.at));
  }

  if (/^\/v1\/orgs\/[^/]+\/policy-decisions\/counts$/.test(p)) {
    const since = Number(q.get("since") ?? 0);
    return json({ since, policies: counts(since) });
  }
  if (/^\/v1\/orgs\/[^/]+\/policy-decisions$/.test(p)) {
    const limit = Number(q.get("limit") ?? 200);
    const checkpoint = q.get("checkpoint");
    const policyId = q.get("policy_id");
    const since = q.get("since");
    const page = decisions
      .filter((d) => !checkpoint || d.decision.checkpoint === checkpoint)
      .filter((d) => !policyId || d.decision.results.some((r) => r.policy_id === policyId))
      .filter((d) => !since || d.at >= Number(since))
      .slice(0, limit);
    return json({ decisions: page, next: null });
  }

  if (/^\/v1\/orgs\/[^/]+\/policies\/import\/plan$/.test(p) && method === "POST") {
    const b = read();
    const file = typeof b.yaml === "string" ? b.yaml : "";
    // As the server: a line break YAML reads and an editor does not refuses
    // the whole file.
    if (/[\u2028\u2029\u0085]|\r(?!\n)/.test(file)) {
      return new Response("`yaml`: the YAML holds a line break most editors do not show as one", { status: 400 });
    }
    return json(importPlan(file));
  }
  if (/^\/v1\/orgs\/[^/]+\/policies\/check$/.test(p) && method === "POST") {
    const b = read();
    if (typeof b.yaml === "string") {
      const parsed = readYaml(b.yaml);
      return json(
        parsed
          ? check(parsed)
          : { ok: false, policy: null, diagnostics: [diag("error", "", "the YAML does not parse")], rules: [] },
      );
    }
    return json(check(b.policy as Body));
  }
  if (/^\/v1\/orgs\/[^/]+\/policy-test\/replay$/.test(p) && method === "POST") {
    const b = read();
    const draft = b.policy as Body;
    const id = b.policy_id as string | undefined;
    const after = draft.mode === "audit" ? "would_deny" : "deny";
    const at = decisions.filter((d) => d.decision.checkpoint === draft.checkpoint);
    const changed = at
      .filter((d) => d.decision.input !== null)
      .filter((d) => verdict(d.decision.results.find((r) => r.policy_id === id)) !== after)
      .slice(0, 2)
      .map((d) => ({
        decision_id: d.id,
        run_id: d.run_id,
        project: d.project,
        step_id: d.step_id,
        attempt: d.attempt,
        at: d.at,
        before: verdict(d.decision.results.find((r) => r.policy_id === id)),
        after,
        messages: (draft.rules ?? []).map((r) => r.message),
      }));
    return json({
      checkpoint: draft.checkpoint,
      read: at.length,
      evaluated: at.filter((d) => d.decision.input !== null).length,
      skipped: at.filter((d) => d.decision.input === null).length,
      changed,
    });
  }

  // Project typed settings: none until one is added on the page.
  if ((m = p.match(/^\/v1\/orgs\/([^/]+)\/projects\/([^/]+)\/policies(?:\/([^/]+))?$/))) {
    const project = decodeURIComponent(m[2]!);
    const id = m[3] && decodeURIComponent(m[3]);
    return crud(json, method, read, id, project);
  }
  if ((m = p.match(/^\/v1\/orgs\/[^/]+\/policies\/([^/]+)\/versions$/))) {
    const vs = history[decodeURIComponent(m[1]!)];
    return vs ? json(vs) : new Response("not found", { status: 404 });
  }
  if ((m = p.match(/^\/v1\/orgs\/[^/]+\/policies(?:\/([^/]+))?$/))) {
    return crud(json, method, read, m[1] && decodeURIComponent(m[1]), undefined, q);
  }
  return null;
}

function crud(
  json: (body: unknown, init?: ResponseInit) => Response,
  method: string,
  read: () => Record<string, unknown>,
  id: string | undefined,
  project: string | undefined,
  q?: URLSearchParams,
): Response {
  const here = (x: MockPolicy) => x.project === project;
  if (!id) {
    if (method === "POST") {
      const a = authored(read());
      if (a instanceof Response) return a;
      const policy = a.body;
      const checked = check(policy) as { ok: boolean; diagnostics: Diag[] };
      if (!checked.ok) {
        return new Response(
          `the Policy does not compile:\n${checked.diagnostics.map((d) => `- ${d.at}: ${d.message}`).join("\n")}`,
          { status: 400 },
        );
      }
      if (policies.some((x) => here(x) && !x.deleted && x.name === policy.name)) {
        return new Response(`a policy named \`${policy.name}\` already exists here`, { status: 409 });
      }
      const created: MockPolicy = {
        id: `pol-${nextId++}`,
        level: project ? "project" : "org",
        org: "acme",
        ...(project ? { project } : {}),
        name: policy.name,
        version: 1,
        policy,
        content_hash: "9f2c".padEnd(64, "0"),
        created_at: Date.now(),
        updated_at: Date.now(),
        deleted: false,
        ...(a.yaml === undefined ? {} : { yaml: a.yaml }),
      };
      policies.push(created);
      history[created.id] = [
        { ...version(1, policy, 0, String(read().reason ?? "")), at: Date.now(), ...(a.yaml === undefined ? {} : { yaml: a.yaml }) },
      ];
      return json(created, { status: 201 });
    }
    return json(policies.filter((x) => here(x) && !x.deleted).sort((a, b) => (a.name < b.name ? -1 : 1)));
  }
  const p = policies.find((x) => x.id === id && here(x));
  if (!p) return new Response("not found", { status: 404 });
  if (method === "PUT") {
    const b = read();
    if (b.expected_version !== p.version) {
      return new Response(`the policy is at version ${p.version}, not ${String(b.expected_version)}`, { status: 409 });
    }
    const a = authored(b);
    if (a instanceof Response) return a;
    if (canonicalJson(a.body) === canonicalJson(p.policy) && a.yaml === p.yaml) {
      return new Response("nothing changed: the Policy and its YAML are the stored ones", { status: 409 });
    }
    save(p, a.body, a.yaml, String(b.reason ?? ""));
    return json(p);
  }
  if (method === "DELETE") {
    save(p, p.policy, p.yaml, q?.get("reason") ?? "", true);
    return json(p);
  }
  return json(p);
}

// ── Repository differences ──────────────────────────────────────────────
// A row of each kind for acme's repositories, one repository that is not
// enabled and left settings, and the CSV. `?differences=none|error|failed-part|refused`
// picks another state.
type DifferenceRow = components["schemas"]["DifferenceDto"];
type Answer = components["schemas"]["RepositoryDifferencesDto"];

let differencesScene = "";
export function setDifferencesScene(name: string | null) {
  differencesScene = name ?? "";
}

const differs = (
  repository: string,
  kind: string,
  name: string,
  verdict: string,
  [org, here, explanation]: [string, string, string],
  more: Partial<DifferenceRow> = {},
): DifferenceRow => ({
  repository,
  repository_state: "enabled",
  kind,
  name,
  verdict,
  org,
  here,
  explanation,
  changed_at: ago(12 * day),
  changed_by: "j.lee",
  ...more,
});

const DIFFERENCES: DifferenceRow[] = [
  differs("infra", "privilege_grant", "production", "weaker", [
    "Privileged containers: none",
    "Privileged containers: 1 image",
    "An org admin gave this to the repository alone.",
  ], { environment: "production", changed_by: "a.kim", changed_at: ago(93 * day) }),
  differs("infra", "cloud_identity", "aws-plan", "weaker", [
    "The org's for production, after approval",
    "Its own for production, before approval",
    "The repository's Steps get its identity before anyone approves the Run.",
  ], { environment: "production", id: "id-aws-plan", changed_by: "a.kim" }),
  differs("payments-api", "policy_exception", "no-latest-tags", "weaker", [
    "1 rule",
    "Excepted",
    "The Policy does not apply to this repository.",
  ], { id: "pol-latest", changed_by: "a.kim" }),
  differs("payments-api", "secret", "STRIPE_API_KEY", "different", [
    "The org's for production",
    "Its own for production",
    "Runs of this repository get its value. Values are never shown, so how they differ is not known.",
  ], { environment: "production" }),
  differs("scarab", "secret", "SENTRY_DSN", "different", [
    "The org's default",
    "Its own default",
    "Runs of this repository get its value. Values are never shown, so how they differ is not known.",
  ], { changed_at: undefined, changed_by: undefined }),
  differs("scarab", "environment_rules", "production", "stricter", [
    "Approvers: 1 of release-managers, m.diaz",
    "Also required: j.lee. Wait: 5 min",
    "A repository adds to the org's rules and cannot remove any.",
  ], { environment: "production" }),
  differs("payments-api", "policy", "payments-libraries", "stricter", [
    "The org's Policies",
    "Also: Libraries allowed: github.com/acme/scarab-libs/*",
    "A Run has to pass the org's Policies and this one.",
  ], { id: "pol-libs" }),
  differs("mobile-app", "secret", "APP_STORE_KEY", "own", [
    "Nothing",
    "Its own default",
    "It replaces nothing of the org's.",
  ], { repository_state: "left" }),
  differs("mobile-app", "privilege_grant", "production", "weaker", [
    "Privileged containers: none",
    "Privileged containers: 1 image",
    "An org admin gave this to the repository alone.",
  ], { repository_state: "left", environment: "production", changed_by: "a.kim" }),
];

const ADMIN_KINDS = ["secret", "cloud_identity"];
const REPOSITORIES = 4;

/** `GET /v1/orgs/{org}/repository-differences`; `null` for any other path. */
export function repositoryDifferencesRoute(path: string, search: string): Response | null {
  const org = path.match(/^\/v1\/orgs\/([^/]+)\/repository-differences$/)?.[1];
  if (org === undefined) return null;
  if (differencesScene === "error") return new Response("the database did not answer", { status: 503 });
  if (differencesScene === "refused") return new Response("you need the Read capability here", { status: 403 });
  const q = new URLSearchParams(search);
  const admin = me.admin_orgs.includes(org);
  const rows = (differencesScene === "none" || org !== "acme" ? [] : DIFFERENCES).filter((r) => admin || !ADMIN_KINDS.includes(r.kind));
  if (q.get("format") === "csv") return differencesCsv(org, rows);
  const left = rows.filter((r) => r.repository_state === "left");
  const here = rows.filter((r) => r.repository_state !== "left");
  const count = (verdict: string) => here.filter((r) => r.verdict === verdict).length;
  const by_kind: Record<string, number> = {};
  for (const r of here) by_kind[r.kind] = (by_kind[r.kind] ?? 0) + 1;
  const repositories = [...new Set(here.map((r) => r.repository))].sort();
  const counts = q.get("limit") === "0";
  const leftBy = new Map<string, number>();
  for (const r of left) leftBy.set(r.repository, (leftBy.get(r.repository) ?? 0) + 1);
  const asked = (r: DifferenceRow) => ["verdict", "kind", "repository"].every((f) => !q.get(f) || q.get(f) === r[f as keyof DifferenceRow]);
  const answer: Answer = {
    read_at: Date.now(),
    summary: {
      repositories: REPOSITORIES,
      differing: repositories.length,
      weaker: count("weaker"),
      different: count("different"),
      stricter: count("stricter"),
      own: 0,
      by_kind,
    },
    repositories: counts ? [] : repositories,
    secrets: !admin ? "admin_only" : differencesScene === "failed-part" ? "failed" : "read",
    cloud_identities: admin ? "read" : "admin_only",
    rows: counts ? [] : (q.get("state") === "left" ? left : here).filter(asked),
    left: [...leftBy].map(([repository, settings]) => ({ repository, settings })),
    left_total: leftBy.size,
    elsewhere: { roles: 14, tokens: 5, service_account_roles: 1 },
  };
  return new Response(JSON.stringify(answer), { headers: { "content-type": "application/json" } });
}

function differencesCsv(org: string, rows: DifferenceRow[]): Response {
  const lines = [
    '"kind","name","repository"',
    ...rows.map((r) => `"${r.kind}","${r.name}","${r.repository}"`),
    `"end_of_differences","${rows.length}",""`,
    "",
  ];
  return new Response(lines.join("\r\n"), {
    headers: {
      "content-type": "text/csv; charset=utf-8",
      "content-disposition": `attachment; filename="scarab-differences-${org}-2026-07-01.csv"`,
    },
  });
}
