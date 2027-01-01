// The mock's request router: a path and method in, a fixture Response out.
import { libraryRoute, libraryRunSummaries } from "./libraries";
import { policyRoute } from "./policies";
import { failedGatesRoute, waitingGatesRoute } from "./gates";
import { mockStepId, withStepKeys } from "./step-keys";
import { type OrgEnvironmentDto, json, min, now } from "./base";
import {
  ENV_GATE_RUN_ID,
  FILE_RUN_ID,
  FILE_REUSED_RUN_ID,
  FILE_EXPIRED_RUN_ID,
  fileExpiredRefusal,
  fileExpiredRunStatus,
  fileReusedRunStatus,
  fileRunEvents,
  fileRunStatus,
  GATES_RUN_ID,
  REJECTED_RUN_ID,
  rejectedEventsBody,
  rejectedRunStatus,
  MATRIX_RUN_ID,
  MOCK_PIPELINE_SHA,
  MOCK_REFS,
  RETRIES_RUN_ID,
  RICH_RUN_ID,
  RUN_ID,
  envGateEventsBody,
  envGateRunStatus,
  eventsBody,
  gatesEventsBody,
  gatesRunStatus,
  mockCatalog,
  mockDispatch,
  mockInputs,
  mockSecretSteps,
  SECRET_RUN_ID,
  secretExpiredRefusal,
  secretRunStatus,
  mockMovedSha,
  projects,
  repoRuns,
  runManifests,
  runStatus,
  runs,
  scheduleRefused,
  schedules,
  strip,
  withSecretsWithheld,
} from "./runs";
import {
  matrixArtifacts,
  matrixEventsBody,
  matrixRunStatus,
  mockLogChunks,
  retriesArtifacts,
  retriesEventsBody,
  retriesRunStatus,
  richArtifacts,
  richEventsBody,
  richRunStatus,
  richServices,
  testConsumed,
  testResults,
} from "./rich-runs";
import {
  apiTokens,
  authProviders,
  bindings,
  me,
  meSecurity,
  mintMockToken,
  mockEndSessions,
  mockForkRunApproval,
  mockGrant,
  mockLeakChecks,
  mockResync,
  orgEventsPage,
  orgMembers,
  orgSecuritySummary,
  orgVisitors,
  principals,
  securityEvents,
  sortMockTokens,
  shellRoute,
  stepUpRequest,
} from "./identity";
import {
  assignRefusal,
  connectionPreflight,
  connections,
  orgRepos,
  orgReposPage,
  bulkMovesRoute,
  checkMoveRoute,
  repairsRoute,
  setRepoEnabled,
  withCounts,
} from "./connections";
import {
  deleteBlockers,
  confirmApprover,
  environmentProjects,
  grants,
  maintainersRoute,
  orgEnvironments,
  overlays,
  projectEnvironments,
  servedEnvironment,
} from "./environments";
import { groupsRoute } from "./people/groups";
import { serviceAccountsRoute } from "./people/service-accounts";
import {
  ARGOCD_SOURCE_PATH,
  brokerJournal,
  fetchedArgocdManifest,
  fetchedPluginUpgrade,
  connectionList,
  pluginAddressRoute,
  pluginConnection,
  pluginConnectionRoute,
  pluginConnections,
  pluginLink,
  pluginLinks,
  pluginInstallation,
  plugins,
} from "./plugins";
import {
  adminOnlyRead,
  cloudIdentityRoute,
  identitiesIn,
  forgetOrphanedSecret,
  mockSecretMatch,
  orgSecretMatrix,
  orphanedSecretsList,
  orgSecretNames,
  orgSecretScopes,
  secretMatrix,
  secretNames,
} from "./secrets";

// A mock Environment id of the server's shape (`en` + 24 of `a-z2-7`),
// spelled from the name so a page load shows the same one each time.
function mockEnvironmentId(name: string): string {
  const letters = name.toLowerCase().replace(/[^a-z2-7]/g, "a");
  return `en${letters.padEnd(24, "a").slice(0, 24)}`;
}

// ── router ────────────────────────────────────────────────────────────────
// `method` matters where one path serves several verbs — minting a token POSTs
// to the path the list GETs; an org Environment is GET/PUT/DELETE on one path —
// so it is threaded through rather than having a route guess from the body.
// `key` is the request's `Idempotency-Key`.
export function route(pathname: string, search: string, method: string, body = "", key = ""): Response | null {
  const p = pathname;
  if (p === "/v1/me") return json(me);
  const shell = shellRoute(p, method);
  if (shell) return shell;
  const identityAnswer = cloudIdentityRoute(p, search, method, body);
  if (identityAnswer) return identityAnswer;
  // A try's or a shared service's whole log as a file.
  if (/^\/v1\/runs\/[^/]+\/(steps|services)\/[^/]+\/logs\/raw$/.test(p)) {
    const chunks = mockLogChunks(p + search);
    const raw = (chunks ?? []).map((c) => (typeof c === "string" ? c : `[scarab] ${c.marker.text}\n`)).join("");
    return new Response(raw, {
      status: 200,
      headers: {
        "content-type": "text/plain; charset=utf-8",
        "content-disposition": 'attachment; filename="log.txt"',
      },
    });
  }
  if (p === "/v1/about") {
    return json({
      version: "0.3.2",
      commit: "720f3eec4b1d9a6e2c5f8b7a0d3e6f9a1b4c7d0e",
      started_at: Date.now() - 3 * 3600_000,
      role: "converged",
      executor: "k8s",
      login: true,
      github_app: true,
      plugins: true,
      idempotent_starts: true,
    });
  }
  // Ahead of the library routes, which answer every other repo's refused
  // runs with an empty list.
  if (p === "/v1/repos/acme/scarab/refused-runs") return json({ refused: scheduleRefused });
  const lib = libraryRoute(p, method, json, body, search);
  if (lib) return lib;
  const pol = policyRoute(p, search, method, body, json);
  if (pol) return pol;
  if (p === "/v1/me/security") return json(meSecurity);
  // No connected apps in the fixture: the page shows its empty state.
  if (p === "/v1/me/connected-apps") return json([]);
  if (p === "/v1/me/security/events") {
    return json({ events: securityEvents.filter((e) => e.subject === "a.kim") });
  }
  if (/^\/v1\/orgs\/[^/]+\/security\/summary$/.test(p)) return json(orgSecuritySummary);
  if (/^\/v1\/orgs\/[^/]+\/security\/leak-checks$/.test(p)) return mockLeakChecks(method, body);
  if (/^\/v1\/orgs\/[^/]+\/security\/fork-run-approval$/.test(p)) return mockForkRunApproval(method, body);
  if (/^\/v1\/orgs\/[^/]+\/security\/events$/.test(p)) return orgEventsPage(search);
  if (p === "/v1/me/sessions/others" && method === "DELETE") return json(mockEndSessions(me.id));
  // The mock ends another person's sessions with no step-up.
  const endOf = method === "DELETE" ? p.match(/^\/v1\/principals\/([^/]+)\/sessions$/) : null;
  if (endOf) return json(mockEndSessions(decodeURIComponent(endOf[1]!)));
  // An owner resets a member's passkeys. The mock lets it through with no
  // step-up; an admin left with none joins the summary's list.
  const reset = method === "POST" ? p.match(/^\/v1\/orgs\/[^/]+\/members\/([^/]+)\/passkeys\/reset$/) : null;
  if (reset) {
    const id = decodeURIComponent(reset[1]!);
    const handle = bindings.find((b) => b.id === id)?.handle ?? id;
    const without = orgSecuritySummary.admins_without_passkey;
    const had = !without.includes(handle);
    const admin = bindings.some((b) => b.id === id && b.project === "" && (b.role === "admin" || b.role === "owner"));
    if (had && admin) without.push(handle);
    return json({ subject: id, handle, removed: had ? 2 : 0, windows_revoked: had ? 1 : 0 });
  }
  const membersOf = method === "GET" ? p.match(/^\/v1\/orgs\/([^/]+)\/members$/) : null;
  if (membersOf) return json(orgMembers(decodeURIComponent(membersOf[1]!)));
  const visitorsOf = method === "GET" ? p.match(/^\/v1\/orgs\/([^/]+)\/visitors$/) : null;
  if (visitorsOf) return json(orgVisitors(decodeURIComponent(visitorsOf[1]!)));
  // One member by id: who they are and their roles in the org.
  const member = method === "GET" ? p.match(/^\/v1\/orgs\/[^/]+\/members\/([^/]+)$/) : null;
  if (member) {
    const id = decodeURIComponent(member[1]!);
    const held = bindings.filter((b) => b.id === id);
    const who = principals.find((x) => x.id === id) ?? held[0];
    if (!who) return new Response("not found", { status: 404 });
    return json({
      id,
      handle: who.handle,
      display_name: who.display_name ?? null,
      claimed: who.claimed ?? true,
      bindings: held,
    });
  }
  if (p === "/v1/step-up/requests/req-demo-1") return json(stepUpRequest);
  // Removing a passkey is always-ask: answer with the refusal so the step-up
  // dialog can be eyeballed (Cancel returns the 403 to the page).
  if (/^\/v1\/me\/passkeys\/[^/]+$/.test(p) && method === "DELETE") {
    return json(
      {
        code: "step_up_required",
        message: "This needs a step-up confirmation: confirm with your passkey.",
        mode: "action",
        op: "passkey.remove",
        summary: { operation: "Remove a passkey", target: p.split("/").pop(), changes: [] },
        challenge: {
          id: "mock-challenge",
          public_key: { challenge: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA", rpId: "localhost", allowCredentials: [], userVerification: "required" },
          expires_at: Date.now() + 2 * min,
        },
      },
      { status: 403 },
    );
  }
  if (p === "/v1/auth/providers") return json(authProviders);
  // Linking: no provider to bounce through, so "authorize" straight back to
  // the Account page with the outcome a real callback would carry.
  if (p === "/v1/me/identities/link") {
    return json({ authorize_url: "/settings/profile?identity_linked=forgejo" });
  }
  if (/^\/v1\/me\/identities\/[^/]+$/.test(p)) return new Response(null, { status: 204 });
  if (/^\/v1\/orgs\/[^/]+\/bindings$/.test(p)) {
    if (method === "GET") return json(bindings);
    if (method === "PUT") mockGrant(JSON.parse(body || "{}"));
    if (method === "DELETE") {
      const q = new URLSearchParams(search);
      const who = q.get("subject");
      const i = bindings.findIndex(
        (b) => (b.id === who || b.handle === who) && b.project === (q.get("project") ?? ""),
      );
      if (i >= 0) bindings.splice(i, 1);
    }
    return new Response(null, { status: 204 });
  }
  if (/^\/v1\/orgs\/[^/]+\/principals$/.test(p)) {
    const q = (new URLSearchParams(search).get("q") ?? "").toLowerCase();
    return json(
      principals.filter(
        (x) =>
          x.handle.toLowerCase().startsWith(q) ||
          (x.display_name ?? "").toLowerCase().includes(q) ||
          x.identities.some((i) => i.handle.toLowerCase().startsWith(q)),
      ),
    );
  }
  const serviceAccounts = serviceAccountsRoute(method, p, search, body);
  if (serviceAccounts) return serviceAccounts;
  const groups = groupsRoute(method, p, body, orgEnvironments, overlays);
  if (groups) return groups;
  const imported = p.match(/^\/v1\/repos\/[^/]+\/([^/]+)\/bindings\/import$/);
  if (imported) return json(mockResync(decodeURIComponent(imported[1]!)));
  if (p === "/v1/repos") return json(projects);
  // The dashboard's gate lists (`?gates=` picks their state; see gates.ts).
  if (p === "/v1/gates/waiting") return waitingGatesRoute();
  if (p === "/v1/gates/failed") return failedGatesRoute(search);
  if (p === "/v1/runs") {
    const org = new URLSearchParams(search).get("org");
    return json({ runs: org ? runs.filter((r) => r.org === org) : runs });
  }

  let m: RegExpMatchArray | null;

  // /v1/repos/{org}/{repo}/runs
  if ((m = p.match(/^\/v1\/repos\/[^/]+\/([^/]+)\/runs$/))) {
    const { runs } = repoRuns[m[1]] ?? strip("ooooooooooooo");
    // The orders-api list leads with the library Runs.
    if (m[1] === "orders-api" && !runs.some((r) => r.id === libraryRunSummaries[0]!.id)) {
      runs.unshift(...(libraryRunSummaries as typeof runs));
    }
    // `?environment=` and `?deploy=` filter before `limit`, as the server
    // does; an empty environment is a 400.
    const q = new URLSearchParams(search);
    const env = q.get("environment");
    if (env === "") {
      return new Response("`environment` must name an Environment", { status: 400 });
    }
    const deploy = q.get("deploy");
    const matching = runs.filter(
      (r) =>
        (env == null || r.environment === env) &&
        (deploy == null || r.deploy === (deploy === "true")),
    );
    const limit = Number(q.get("limit") ?? 50);
    return json({ runs: matching.slice(0, limit) });
  }
  // /v1/repos/{org}/{repo}/environments
  if ((m = p.match(/^\/v1\/repos\/[^/]+\/([^/]+)\/environments$/))) {
    return json(projectEnvironments(decodeURIComponent(m[1]!)));
  }
  // The retired per-repo writes: 410, as the server answers.
  if (/^\/v1\/repos\/[^/]+\/[^/]+\/environments\/[^/]+$/.test(p) && method !== "GET") {
    return new Response("per-repo environments were replaced by org-level Environments", {
      status: 410,
    });
  }
  // /v1/repos/{org}/{repo}/secrets/matrix
  if ((m = p.match(/^\/v1\/repos\/([^/]+)\/[^/]+\/secrets\/matrix$/))) {
    return adminOnlyRead(decodeURIComponent(m[1]!)) ?? json(secretMatrix);
  }
  // /v1/repos/{org}/{repo}/schedules
  if ((m = p.match(/^\/v1\/repos\/[^/]+\/([^/]+)\/schedules$/))) {
    return json({ schedules: m[1] === "scarab" ? schedules : [] });
  }
  // /v1/repos/{org}/{repo}/refs  (ref picker — not on the shot screens).
  // `q` filters by name, as the server does. The RETRIES run's branch
  // `fix/flaky-checkout` is not here: it was deleted after its Run.
  if (/^\/v1\/repos\/[^/]+\/[^/]+\/refs$/.test(p)) {
    const q = (new URLSearchParams(search).get("q") ?? "").toLowerCase();
    return json({
      refs: MOCK_REFS.filter((r) => r.name.toLowerCase().includes(q)),
      default_branch: "main",
    });
  }
  // The Run pipeline launcher: the catalog at a ref, one pipeline's typed
  // inputs, and a dispatch that opens the rich run.
  if (/^\/v1\/repos\/[^/]+\/[^/]+\/pipelines$/.test(p)) {
    return json({ sha: MOCK_PIPELINE_SHA, pipelines: mockCatalog });
  }
  if ((m = p.match(/^\/v1\/repos\/[^/]+\/[^/]+\/pipelines\/([^/]+)\/interface$/))) {
    const name = decodeURIComponent(m[1]!);
    // A ref the forge does not know (a deleted branch) fails as GitHub's
    // commits API answers it, wrapped as the server wraps it.
    // A branch or tag may be named in full, as the Run dialog reads it again.
    const ref = (new URLSearchParams(search).get("ref") ?? "").replace(/^refs\/(heads|tags)\//, "");
    if (ref && !/^[0-9a-f]{7,40}$/.test(ref) && ref !== "HEAD" && !MOCK_REFS.some((r) => r.name === ref)) {
      return new Response(
        `pipeline failed to compile: forge api error: 422 Unprocessable Entity: {"message":"No commit found for SHA: ${ref}","status":"422"}`,
        { status: 400 },
      );
    }
    // Named by its bare name or, as "New run with these inputs" names it, by
    // its file's path, as the server reads it.
    const bare = name.replace(/^\.scarab\//, "").replace(/\.ya?ml$/, "");
    const entry = mockCatalog.find((c) => c.name === name || c.name === bare);
    if (!entry || entry.error) return new Response(`no pipeline "${name}"`, { status: 404 });
    const sha = (!/^[0-9a-f]{7,40}$/.test(ref) && mockMovedSha()) || MOCK_PIPELINE_SHA;
    return json({ sha, manual: entry.manual, api: entry.api, inputs: mockInputs[entry.name] ?? [], secret_steps: mockSecretSteps[entry.name] });
  }
  if (/^\/v1\/repos\/[^/]+\/[^/]+\/dispatch$/.test(p) && method === "POST") {
    return mockDispatch(body, key);
  }

  // API tokens (git-bug a4cb94f): your own under /v1/me/tokens, every token in
  // the org under /v1/orgs/{org}/tokens. A mint returns an obviously-fake
  // plaintext so the one-time reveal can be exercised (and screenshotted), and
  // joins the list for the rest of the page's life, so a token minted under
  // Account settings shows in the org's list.
  if (p === "/v1/me/tokens") {
    if (method === "POST") return mintMockToken(body, key);
    return json(apiTokens.filter((t) => t.owner_subject === me.subject));
  }
  if ((m = p.match(/^\/v1\/orgs\/([^/]+)\/tokens$/))) {
    const org = decodeURIComponent(m[1]!);
    if (method === "POST") return mintMockToken(body, key, org);
    const sort = new URLSearchParams(search).get("sort") ?? "last_used";
    return json(sortMockTokens(apiTokens.filter((t) => t.org === org), sort));
  }
  // Revoke answers 404, as the server does, for an id that is not a live token
  // of yours (personal route) or of the org (org route).
  if (method === "DELETE" && (m = p.match(/^\/v1\/(?:me|orgs\/([^/]+))\/tokens\/([^/]+)$/))) {
    const org = m[1] === undefined ? null : decodeURIComponent(m[1]);
    const id = decodeURIComponent(m[2]!);
    const t = apiTokens.find(
      (x) => x.id === id && (org === null ? x.owner_subject === me.subject : x.org === org),
    );
    if (!t || t.revoked_at != null) return new Response("not found", { status: 404 });
    t.revoked_at = Date.now();
    return new Response(null, { status: 204 });
  }

  // Org-level Environments: list, one, and echoing writes.
  if (/^\/v1\/orgs\/[^/]+\/environments$/.test(p)) return json(orgEnvironments.map(servedEnvironment));
  // Duplicate: the copy is kept for this page load, so "Open" lands on it.
  if ((m = p.match(/^\/v1\/orgs\/([^/]+)\/environments\/([^/]+)\/duplicate$/)) && method === "POST") {
    const old = decodeURIComponent(m[2]!);
    const source = orgEnvironments.find((e) => e.name === old);
    if (!source) return new Response("not found", { status: 404 });
    const req = JSON.parse(body || "{}") as { name?: string; display_name?: string };
    const name = req.name ?? "";
    if (orgEnvironments.some((e) => e.name === name)) {
      return new Response(`org \`acme\` already has an environment \`${name}\``, { status: 409 });
    }
    const copy: OrgEnvironmentDto = {
      ...source,
      // A copy is a new Environment, with its own id.
      id: mockEnvironmentId(name),
      name,
      display_name: req.display_name?.trim() || `${source.display_name || source.name} (copy)`,
      created_at: now,
      updated_at: now,
      updated_by: "a.kim",
    };
    orgEnvironments.push(copy);
    overlays[name] = { ...(overlays[old] ?? {}) };
    grants[name] = { ...(grants[old] ?? {}) };
    return json(
      {
        environment: servedEnvironment(copy),
        copied: {
          overlays: Object.keys(overlays[old] ?? {}).sort(),
          privilege_grants: Object.keys(grants[old] ?? {}).sort(),
          secrets: [{ project: "scarab", keys: ["DATABASE_URL", "DEPLOY_TOKEN"] }],
        },
        not_copied: {
          policies: [
            { id: "pol-1", name: "no-friday-deploys", project: null, environments: [old] },
          ],
          projects_with_runs: ["scarab", "web-app"],
          old_environment_id: source.id,
          new_environment_id: copy.id,
          notes: [
            `Run history, approvals included, and the Cache stay with ${old}, which is not changed and stays until an admin deletes it.`,
          ],
        },
      },
      { status: 201 },
    );
  }
  if ((m = p.match(/^\/v1\/orgs\/([^/]+)\/environments\/([^/]+)$/))) {
    const name = decodeURIComponent(m[2]!);
    const found = orgEnvironments.find((e) => e.name === name);
    if (method === "DELETE") {
      if (!found) return new Response("not found", { status: 404 });
      // production is held by scarab's overlay, grant and secrets: a plain
      // delete is refused with the list, `?cascade=true` deletes them too.
      // Nothing is deleted here either way.
      const blockers = deleteBlockers(name, identitiesIn(name));
      if (blockers && !new URLSearchParams(search).has("cascade")) return json(blockers, { status: 409 });
      return new Response(null, { status: 204 });
    }
    if (method === "PUT") {
      // Both a change and a new one are kept for the life of the page, so the
      // manage page shows them.
      const req = JSON.parse(body || "{}") as { display_name?: string | null; description?: string };
      const written = { display_name: req.display_name ?? null, description: req.description ?? "" };
      if (found) return json(servedEnvironment(Object.assign(found, written, { updated_at: now })));
      const created = {
        id: mockEnvironmentId(name),
        org: decodeURIComponent(m[1]!),
        name,
        ...written,
        // A new Environment: permissive baseline, no eligible project.
        protection: {
          approvers: [],
          allowed_refs: [],
          wait_timer_s: 0,
          require_reason: false,
        },
        eligibility: { all_projects: false, projects: [] },
        created_at: now,
        updated_at: now,
        updated_by: "a.kim",
      };
      orgEnvironments.push(created as (typeof orgEnvironments)[number]);
      return json(servedEnvironment(created));
    }
    return found ? json(servedEnvironment(found)) : new Response("not found", { status: 404 });
  }
  if ((m = p.match(/^\/v1\/orgs\/[^/]+\/environments\/([^/]+)\/approvers\/confirm$/)) && method === "POST") {
    const env = orgEnvironments.find((e) => e.name === decodeURIComponent(m![1]!));
    const { name } = JSON.parse(body || "{}") as { name?: string };
    if (!env || !confirmApprover(env, name ?? "")) return new Response("not found", { status: 404 });
    return json(servedEnvironment(env));
  }
  if ((m = p.match(/^\/v1\/orgs\/[^/]+\/environments\/([^/]+)\/maintainers(?:\/([^/]+))?$/))) {
    return maintainersRoute(decodeURIComponent(m[1]!), m[2] && decodeURIComponent(m[2]), method, body);
  }
  // Governance: baseline, eligibility, projects, overlays,
  // grants. The baseline and eligibility are kept for the page load; overlay
  // and grant writes echo what is stored.
  if ((m = p.match(/^\/v1\/orgs\/[^/]+\/environments\/([^/]+)\/(protection|eligibility|projects)$/))) {
    const env = orgEnvironments.find((e) => e.name === decodeURIComponent(m![1]!));
    if (!env) return new Response("not found", { status: 404 });
    if (m[2] === "projects") return json(environmentProjects(env));
    if (m[2] === "protection") {
      if (method !== "PUT") return json(env.protection);
      // The baseline PUT replaces it whole: keep it for the page load, so
      // the page after a Save shows what was sent.
      const req = JSON.parse(body || "{}") as Record<string, unknown>;
      const num = (k: string) => (typeof req[k] === "number" ? (req[k] as number) : null);
      const gate = (req.approval_gate ?? {}) as Record<string, unknown>;
      const gateNum = (k: string) => (typeof gate[k] === "number" ? (gate[k] as number) : null);
      env.protection = {
        approvers: (req.approvers as string[] | undefined) ?? [],
        allowed_refs: (req.allowed_refs as string[] | undefined) ?? [],
        wait_timer_s: num("wait_timer_s") ?? 0,
        require_reason: req.require_reason === true,
        approval_gate: {
          missing_gate_mode: gate.missing_gate_mode === "refuse" ? "refuse" : "add",
          added_gate_expiry_s: gateNum("added_gate_expiry_s"),
          required_approvals: gateNum("required_approvals"),
          max_approval_age_s: gateNum("max_approval_age_s") ?? 86400,
          replace_waiting_runs: gate.replace_waiting_runs === "refuse" ? "refuse" : "allow",
        },
      };
      env.updated_at = now;
      return json(servedEnvironment(env));
    }
    if (method === "PUT") {
      const req = JSON.parse(body || "{}") as { all_projects?: boolean; projects?: string[] };
      env.eligibility = { all_projects: req.all_projects === true, projects: req.projects ?? [] };
      env.updated_at = now;
    }
    return json(env.eligibility);
  }
  if (
    (m = p.match(
      /^\/v1\/orgs\/[^/]+\/environments\/([^/]+)\/projects\/([^/]+)\/(overlay|privilege-grant)$/,
    ))
  ) {
    const [env, project] = [decodeURIComponent(m[1]!), decodeURIComponent(m[2]!)];
    const stored = (m[3] === "overlay" ? overlays : grants)[env]?.[project];
    if (method === "DELETE") return new Response(null, { status: stored ? 204 : 404 });
    if (method === "PUT") {
      return json(
        stored ??
          (m[3] === "overlay"
            ? {
                approvers: [],
                allowed_refs: [],
                wait_timer_s: 0,
                require_reason: false,
              }
            : { privileged_images: [], permit_k8s_overlay: false }),
      );
    }
    return stored ? json(stored) : new Response("not found", { status: 404 });
  }

  // Plugins: manifest review, installations, kill/enable, uninstall.
  const address = pluginAddressRoute(p, method, body);
  if (address) return address;
  if (/^\/v1\/orgs\/[^/]+\/plugin-fetch$/.test(p) && method === "POST") {
    // Any source reads as the Argo CD manifest.
    const req = JSON.parse(body || "{}") as { source?: string };
    return json(fetchedArgocdManifest(req.source ?? ""));
  }
  if (/^\/v1\/orgs\/[^/]+\/plugins$/.test(p)) {
    if (method === "POST") {
      // A fresh, still-pending install of what was sent, kept until the page
      // reloads, so its manage page opens.
      const req = JSON.parse(body || "{}") as {
        name?: string;
        image?: string;
        manifest_sha256?: string;
        config?: Record<string, string>;
        storage?: { claim: string; mount_path?: string | null } | null;
      };
      const name = req.name || "argocd-dev";
      const made = pluginInstallation(name, "0a1b2c3d4e5f", {
        id: "1d2e3f4a5b",
        ...(req.image ? { image: req.image } : {}),
        ...(req.manifest_sha256 ? { manifest_sha256: req.manifest_sha256 } : {}),
        config: req.config ?? {},
        storage: req.storage
          ? {
              claim: req.storage.claim,
              mount_path: req.storage.mount_path || "/data",
              owner_annotation: "scarab.io/plugin-installation",
              owner_annotation_value: `acme/${name}`,
            }
          : null,
        state: "enabled",
        runtime_status: "pending",
        runtime_message: "",
        probe_passed_at: null,
        approved_at: now,
      });
      plugins.push(made);
      return json(made, { status: 201 });
    }
    return json(plugins);
  }
  if ((m = p.match(/^\/v1\/orgs\/[^/]+\/plugins\/([^/]+)\/upgrade(-fetch)?$/)) && method === "POST") {
    const found = plugins.find((x) => x.name === decodeURIComponent(m![1]!));
    if (!found) return new Response("no such installation", { status: 404 });
    if (m[2]) {
      const req = JSON.parse(body || "{}") as {
        source?: string;
        commit?: string;
        connection?: string;
        image?: string;
      };
      if (!req.source && !found.source) {
        return new Response("this installation has no recorded source; give the full source", { status: 400 });
      }
      const source = req.source ?? `${(found.source ?? ARGOCD_SOURCE_PATH).replace(/@[0-9a-f]+$/, "")}@${req.commit}`;
      return json(
        fetchedPluginUpgrade(found, source, req.connection ?? found.source_connection ?? null, req.image ?? null),
      );
    }
    const req = JSON.parse(body || "{}") as { image: string; source: string; manifest_sha256: string };
    const read = fetchedPluginUpgrade(found, req.source, null, req.image);
    Object.assign(found, {
      image: req.image,
      source: req.source,
      manifest: read.manifest,
      manifest_sha256: req.manifest_sha256,
      approved_by: "a.kim",
      approved_at: now,
      runtime_status: "pending",
      runtime_message: "",
      probe_passed_at: null,
    });
    return json(found);
  }
  if ((m = p.match(/^\/v1\/orgs\/[^/]+\/plugins\/([^/]+)\/storage$/))) {
    const found = plugins.find((x) => x.name === decodeURIComponent(m![1]!));
    if (!found) return new Response("no such installation", { status: 404 });
    if (method === "DELETE") return json({ ...found, storage: null });
    // The body is not visible here; echo the default claim as mounted.
    return json({
      ...found,
      storage: {
        claim: `${found.name}-state`,
        mount_path: "/data",
        owner_annotation: "scarab.io/plugin-installation",
        owner_annotation_value: `${found.org}/${found.name}`,
      },
    });
  }
  if ((m = p.match(/^\/v1\/orgs\/[^/]+\/plugins\/([^/]+)\/broker-journal$/))) {
    const found = plugins.find((x) => x.name === decodeURIComponent(m![1]!));
    if (!found) return new Response("no such installation", { status: 404 });
    const q = new URLSearchParams(search);
    const limit = Math.min(Math.max(Number(q.get("limit") ?? 100) || 100, 1), 500);
    const before = q.get("before");
    const phase = q.get("phase");
    const denied = q.get("denied") === "true";
    const slot = q.get("slot");
    const connection = q.get("connection");
    const matching = (brokerJournal[found.name] ?? []).filter(
      (e) =>
        (before == null || e.id < Number(before)) &&
        (!phase || e.phase === phase) &&
        (!denied || e.denied_reason != null) &&
        (!slot || e.slot === slot) &&
        (!connection || (e.connection || "default") === connection),
    );
    const entries = matching.slice(0, limit);
    return json({
      entries,
      next_before: matching.length > limit ? entries[entries.length - 1]!.id : null,
    });
  }
  const connectionAnswer = pluginConnectionRoute(p, method, body);
  if (connectionAnswer) return connectionAnswer;
  if ((m = p.match(/^\/v1\/orgs\/[^/]+\/plugins\/([^/]+)\/connections(?:\/([^/]+))?$/))) {
    const found = plugins.find((x) => x.name === decodeURIComponent(m![1]!));
    if (!found) return new Response("no such installation", { status: 404 });
    const list = pluginConnections[found.name] ?? [];
    if (!m[2]) return connectionList(found.name);
    const slot = decodeURIComponent(m[2]);
    if (method === "DELETE") return new Response(null, { status: 204 });
    // The body is not visible here; echo the slot as bound.
    return json(list.find((c) => c.slot === slot) ?? pluginConnection(slot, {}));
  }
  if ((m = p.match(/^\/v1\/orgs\/[^/]+\/plugins\/([^/]+)\/links(?:\/([^/]+))?$/))) {
    const found = plugins.find((x) => x.name === decodeURIComponent(m![1]!));
    if (!found) return new Response("no such installation", { status: 404 });
    const list = pluginLinks[found.name] ?? [];
    if (!m[2]) return json(list);
    const slot = decodeURIComponent(m[2]);
    if (!list.some((l) => l.slot === slot)) {
      return new Response(`plugin installation \`${found.name}\` declares no link slot \`${slot}\``, { status: 404 });
    }
    // Bindings are kept in memory, so the list shows a save or a clear
    // until the page reloads.
    const i = list.findIndex((l) => l.slot === slot);
    if (method === "DELETE") {
      const removed = list[i]!.binding;
      if (!removed) {
        return json(
          {
            code: "link_not_set",
            message: `plugin installation \`${found.name}\` has no base URL set for link slot \`${slot}\``,
          },
          { status: 404 },
        );
      }
      // A clear keeps the last base URL, as on the server.
      list[i] = pluginLink(slot, null, removed.base_url);
      return new Response(null, { status: 204 });
    }
    const req = JSON.parse(body || "{}") as { base_url?: string };
    // As the server stores a base URL: the scheme and host in lowercase, an
    // IDN host in punycode, no default port, no trailing `/`.
    const stored = (raw: string) => {
      try {
        return new URL(raw.trim()).href.replace(/\/+$/, "");
      } catch {
        return null;
      }
    };
    const base = stored(req.base_url ?? "");
    if (!base) return new Response("base_url must be an http or https URL", { status: 400 });
    // A save to host `lost-a-race.example` loses a race: another admin set
    // the slot between the server's read and its write. The slot keeps
    // their base URL, and the answer is the server's 409. Answered before
    // the passkey the server would ask first, which the mock cannot take.
    if (new URL(base).hostname === "lost-a-race.example") {
      list[i] = pluginLink(slot, "https://argocd.other-admin.example");
      return new Response(
        `the \`${slot}\` link of plugin installation \`${found.name}\` was set, changed or cleared ` +
          "by someone else after this request read it; nothing was saved. Read the links again before you save",
        { status: 409 },
      );
    }
    const bound = list[i]!.binding?.base_url;
    const was = bound ?? list[i]!.last_base_url;
    // As on the server: a base URL other than the one the slot has, or had
    // last before a clear, needs a passkey every time. Answer with the
    // refusal so the step-up dialog can be eyeballed (Cancel returns the 403
    // to the page). A slot's first base URL asks too; the same URL needs
    // none.
    if (!was || stored(was) !== base) {
      const lines = (key: string, url: string) => {
        const u = new URL(url);
        return [`${key} = ${u.href}`, `${key} host = ${u.hostname}`];
      };
      return json(
        {
          code: "step_up_required",
          message: "This needs a step-up confirmation: confirm with your passkey.",
          mode: "action",
          op: "plugin_link.put",
          summary: {
            operation: "Set a plugin link",
            target: `acme/${found.name}/${slot}`,
            changes: [
              ...lines("base_url", base),
              ...(was ? lines(bound ? "was" : "was (cleared)", was) : []),
            ],
          },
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
    list[i] = pluginLink(slot, base);
    return json(list[i]);
  }
  if ((m = p.match(/^\/v1\/orgs\/[^/]+\/plugin-installations\/([^/]+)$/))) {
    const found = plugins.find((x) => x.id === decodeURIComponent(m![1]!));
    return found ? json(found) : new Response("no such installation", { status: 404 });
  }
  if ((m = p.match(/^\/v1\/orgs\/[^/]+\/plugins\/([^/]+)(?:\/(kill|enable))?$/))) {
    const found = plugins.find((x) => x.name === decodeURIComponent(m![1]!));
    if (!found) return new Response("no such installation", { status: 404 });
    // Kill and enable flip `state` only, as the server does: the runtime
    // (slice d2) reports what it observes, later.
    if (m[2] === "kill") {
      return json({ ...found, state: "killed", killed_by: "a.kim", killed_at: now });
    }
    if (m[2] === "enable") {
      return json({ ...found, state: "enabled", killed_by: null, killed_at: null });
    }
    if (method === "DELETE") {
      return json({ name: found.name });
    }
    return json(found);
  }
  if (p === "/v1/connections") {
    if (method === "POST") {
      // The new connection serves the org named in the body; a new org's
      // first connection makes the caller (a global admin) its admin, as
      // `/v1/me` reports on the next ask.
      const req = JSON.parse(body || "{}") as { org?: string; base_url?: string };
      const org = req.org ?? "acme";
      const id = "forgejo-5be0d4a1";
      connections.push({
        id,
        org,
        kind: "forgejo",
        base_url: req.base_url ?? "https://git.example.dev",
        web_url: req.base_url ?? "https://git.example.dev",
        credential_ref: `${id}-credential`,
        credential_present: true,
        last_delivery_at: null,
        enabled_repos: 0,
        supports_resync: true,
        supports_preflight: false,
        managed_by_config: false,
      });
      if (!me.admin_orgs.includes(org)) me.admin_orgs = [...me.admin_orgs, org].sort();
      if (!me.token_mint_orgs.includes(org)) me.token_mint_orgs = [...me.token_mint_orgs, org].sort();
      return json({ id, credential_ref: `${id}-credential` }, { status: 201 });
    }
    // `?org=` lists one org's connections; without it, every org plus the
    // unassigned ones (the fixture caller is a global admin).
    const org = new URLSearchParams(search).get("org");
    return json(withCounts(org ? connections.filter((c) => c.org === org) : connections));
  }
  if (method === "PUT" && (m = p.match(/^\/v1\/connections\/([^/]+)\/org$/))) {
    const org = (JSON.parse(body || "{}") as { org?: string }).org ?? "";
    const found = connections.find((c) => c.id === m![1]);
    if (!found) return new Response("not found", { status: 404 });
    const refused = assignRefusal(found, org);
    if (refused) {
      return new Response(`connection \`${found.id}\` cannot serve org \`${org}\`: ${refused}`, {
        status: 409,
      });
    }
    found.org = org;
    if (!me.admin_orgs.includes(org)) me.admin_orgs = [...me.admin_orgs, org].sort();
    if (!me.token_mint_orgs.includes(org)) me.token_mint_orgs = [...me.token_mint_orgs, org].sort();
    return json({ id: found.id, org });
  }
  if (method === "POST" && /^\/v1\/connections\/[^/]+\/resync$/.test(p)) {
    return json({
      available: orgRepos.filter((r) => !r.enabled).slice(0, 3).map((r) => `${r.owner}/${r.name}`),
      moved: [],
      confirmed: 3,
      skipped: ["globex/shared-ci"],
    });
  }
  if ((m = p.match(/^\/v1\/orgs\/([^/]+)\/repos$/))) return orgReposPage(decodeURIComponent(m[1]!), search);
  if (method === "POST" && (m = p.match(/^\/v1\/connections\/[^/]+\/repos$/))) {
    const req = JSON.parse(body || "{}") as { owner?: string; name?: string };
    const r = setRepoEnabled(req.owner ?? "", req.name ?? "", true);
    if (!r) return new Response("not reachable through this connection", { status: 400 });
    return json({
      org: r.owner,
      project: r.name,
      webhook_registered: true,
      webhook: "registered",
      webhook_error: null,
      schedules_error: null,
    });
  }
  if (method === "POST" && (m = p.match(/^\/v1\/connections\/[^/]+\/repos\/([^/]+)\/([^/]+)\/webhook$/))) {
    const [owner, name] = [decodeURIComponent(m[1]!), decodeURIComponent(m[2]!)];
    return json({
      org: owner,
      project: name,
      webhook_registered: true,
      webhook: "registered",
      webhook_error: null,
      schedules_error: null,
    });
  }
  if (method === "DELETE" && (m = p.match(/^\/v1\/connections\/[^/]+\/repos\/([^/]+)\/([^/]+)$/))) {
    setRepoEnabled(decodeURIComponent(m[1]!), decodeURIComponent(m[2]!), false);
    return new Response(null, { status: 204 });
  }
  if (/^\/v1\/connections\/[^/]+\/preflight$/.test(p)) return json(connectionPreflight);
  // The org's registered GitHub Apps: one, with an installation on an
  // account known only by its login. Find installations holds it back until
  // it is confirmed by id, as the server does.
  const mockApp = {
    app_id: 4321,
    name: "Acme CI",
    slug: "acme-ci",
    org: "acme",
    owner_login: "acme",
    html_url: "https://github.com/apps/acme-ci",
    install_url: "https://github.com/apps/acme-ci/installations/new",
    registered_at: now - 3 * 86_400_000,
    registered_by: "carl",
    shadowed: false,
    webhook_confirmed: true,
    connections: [],
  };
  if ((m = p.match(/^\/v1\/orgs\/([^/]+)\/github-apps$/)) && method === "GET") {
    return json({
      apps: [mockApp],
      webhook_url: "https://scarab.example.com/webhooks/github",
      server_app: true,
    });
  }
  if (method === "POST" && /^\/v1\/orgs\/[^/]+\/github-apps\/\d+\/sync$/.test(p)) {
    const confirmed = new URLSearchParams(search).get("confirm") === "9001";
    return json({
      app: mockApp,
      installations: [
        confirmed
          ? { installation_id: 9001, account_login: "acme", account_id: 7, outcome: "registered", connection: "github-install-9001" }
          : { installation_id: 9001, account_login: "acme", account_id: 7, outcome: "needs_confirmation", connection: "", reason: "known to be the org's only by its login" },
      ],
    });
  }
  if (p === "/v1/forges/github/app") {
    return json({
      app_mode: true,
      install_url: "https://github.com/apps/scarab-ci/installations/new",
      unavailable_reason: null,
    });
  }
  // Secret names are scope-addressed: no `repo=` is the org scope.
  // The org scope's names change with a save or a delete, for the life of
  // the page.
  // The org's list: its own values by scope.
  if ((m = p.match(/^\/v1\/orgs\/([^/]+)\/secrets\/match$/)) && method === "POST") {
    return mockSecretMatch(decodeURIComponent(m[1]!), body);
  }
  if (/^\/v1\/orgs\/[^/]+\/secrets\/matrix$/.test(p)) return json(orgSecretMatrix());
  if (/^\/v1\/orgs\/[^/]+\/secrets\/orphaned$/.test(p)) return json(orphanedSecretsList());
  const bulk = bulkMovesRoute(p, method, body);
  if (bulk) return bulk;
  const moved = checkMoveRoute(p, method, body);
  if (moved) return moved;
  const repairs = repairsRoute(p, method);
  if (repairs) return repairs;
  if (p === "/v1/secrets") {
    const q = new URLSearchParams(search);
    const scoped = q.has("repo");
    if (method === "POST") {
      const req = JSON.parse(body || "{}") as { name?: string; repo?: string; environment?: string };
      if (req.name && !req.repo) {
        if (!req.environment && !orgSecretNames.names.includes(req.name)) orgSecretNames.names.push(req.name);
        const scopes = orgSecretScopes.get(req.name) ?? new Set<string>();
        scopes.add(req.environment ?? "");
        orgSecretScopes.set(req.name, scopes);
      }
      return new Response(null, { status: 204 });
    }
    if (!scoped && method === "DELETE") {
      const name = q.get("name") ?? "";
      const environment = q.get("environment") ?? "";
      if (!environment) orgSecretNames.names = orgSecretNames.names.filter((n) => n !== name);
      orgSecretScopes.get(name)?.delete(environment);
      forgetOrphanedSecret(name, environment, null);
      return new Response(null, { status: 204 });
    }
    if (method === "DELETE") {
      forgetOrphanedSecret(q.get("name") ?? "", q.get("environment") ?? "", q.get("repo"));
      return new Response(null, { status: 204 });
    }
    return json(scoped ? secretNames : orgSecretNames);
  }

  // run-scoped
  if ((m = p.match(/^\/v1\/runs\/([^/]+)\/manifest$/))) {
    return json(runManifests[m[1]!] ?? { recorded: false, invoked: [] });
  }
  if (p === `/v1/runs/${RUN_ID}`) return json(withStepKeys(runStatus));
  if (p === `/v1/runs/${RUN_ID}/events`)
    return new Response(eventsBody, {
      status: 200,
      headers: { "content-type": "text/event-stream" },
    });
  if (p === `/v1/runs/${RUN_ID}/artifacts`) return json([]);
  if (p === `/v1/runs/${RUN_ID}/services`) return json([]);

  // the GATES run (external gates: waiting, passed, failed)
  if (p === `/v1/runs/${GATES_RUN_ID}`) return json(withStepKeys(gatesRunStatus));
  if (p === `/v1/runs/${GATES_RUN_ID}/events`)
    return new Response(gatesEventsBody, {
      status: 200,
      headers: { "content-type": "text/event-stream" },
    });
  if (p === `/v1/runs/${GATES_RUN_ID}/artifacts`) return json([]);
  if (p === `/v1/runs/${GATES_RUN_ID}/services`) return json([]);
  // the REJECTED run (a.kim rejected its only failed step, a gate)
  if (p === `/v1/runs/${REJECTED_RUN_ID}`) return json(withStepKeys(rejectedRunStatus));
  if (p === `/v1/runs/${REJECTED_RUN_ID}/events`)
    return new Response(rejectedEventsBody, {
      status: 200,
      headers: { "content-type": "text/event-stream" },
    });
  if (p === `/v1/runs/${REJECTED_RUN_ID}/artifacts`) return json([]);
  if (p === `/v1/runs/${REJECTED_RUN_ID}/services`) return json([]);
  // the FILE run (started with a file input; in no run list)
  // and the runs that reused its file and whose file expired. A run whose
  // file expired cannot be rerun.
  for (const [id, run] of [
    [FILE_RUN_ID, fileRunStatus],
    [FILE_REUSED_RUN_ID, fileReusedRunStatus],
    [FILE_EXPIRED_RUN_ID, fileExpiredRunStatus],
    [SECRET_RUN_ID, secretRunStatus],
  ] as const) {
    if (p === `/v1/runs/${id}`) return json(withStepKeys(run));
    if (p === `/v1/runs/${id}/events`) {
      const at = run.steps[0]?.attempt_list?.[0]?.started_at ?? now;
      return new Response(fileRunEvents(id, at), { status: 200, headers: { "content-type": "text/event-stream" } });
    }
    if (p === `/v1/runs/${id}/artifacts`) return json([]);
    if (p === `/v1/runs/${id}/services`) return json([]);
  }
  if (/\/(steps\/[^/]+\/(rerun|retry|rerun-plan)|gates\/[^/]+\/ask-anyway)$/.test(p)) {
    if (p.startsWith(`/v1/runs/${FILE_EXPIRED_RUN_ID}/`)) return fileExpiredRefusal();
    if (p.startsWith(`/v1/runs/${SECRET_RUN_ID}/`)) return secretExpiredRefusal();
  }
  // the ENVIRONMENT GATE run
  if (p === `/v1/runs/${ENV_GATE_RUN_ID}`) return json(withStepKeys(withSecretsWithheld(envGateRunStatus)));
  if (p === `/v1/runs/${ENV_GATE_RUN_ID}/events`)
    return new Response(envGateEventsBody, {
      status: 200,
      headers: { "content-type": "text/event-stream" },
    });
  if (p === `/v1/runs/${ENV_GATE_RUN_ID}/artifacts`) return json([]);
  if (p === `/v1/runs/${ENV_GATE_RUN_ID}/services`) return json([]);
  if (method === "POST" && (m = p.match(/^\/v1\/runs\/([^/]+)\/gates\/([^/]+)\/approve$/))) {
    const step = envGateRunStatus.steps.find((s) => s.id === mockStepId(m![2]!));
    if (m[1] !== ENV_GATE_RUN_ID || !step) return json({ released: true }, { status: 202 });
    if (!step.environment_approval_gate) {
      // A plain gate: the first approval by anyone with write releases it.
      step.status = "succeeded";
      return json({ released: true, approvals: ["a.kim"] }, { status: 202 });
    }
    // The approvals are in; the wait timer releases the gate later.
    step.approval_release_at = Date.now() + 5 * min;
    return json(
      { released: false, approvals: ["a.kim"], releases_at: step.approval_release_at },
      { status: 202 },
    );
  }
  // Ask anyway on the gate its skip_when skipped: it opens a wait, and the
  // apply behind it comes back.
  if (method === "POST" && (m = p.match(/^\/v1\/runs\/([^/]+)\/gates\/([^/]+)\/ask-anyway$/))) {
    const gate = mockStepId(m[2]!);
    const run = m[1] === GATES_RUN_ID ? gatesRunStatus : null;
    const step = run?.steps.find((s) => s.id === gate);
    if (step && step.gate !== "manual") {
      return json({ error: `${gate} is not a manual gate; only a manual gate can ask a person` }, { status: 409 });
    }
    if (!run || !step || step.skip_condition?.state !== "skipped") {
      return json({ error: `${gate} is not skipped by its skip_when` }, { status: 409 });
    }
    step.status = "pending";
    step.attempts = 1;
    step.attempt_list = [{ id: "a1", started_at: Date.now(), finished_at: null, failed: false, outcome: "running" }];
    step.skip_condition = { state: "asked_anyway", expression: step.skip_condition.expression, values: {}, by: "a.kim" };
    for (const s of run.steps) {
      if (s.skipped_by_condition_need === gate) {
        s.status = "pending";
        s.skipped_by_condition_need = null;
      }
    }
    const behind = run.steps.filter((s) => s.needs?.includes(gate)).map((s) => s.id);
    return json(
      {
        target: gate,
        invalidated: [gate, ...behind].sort(),
        widened: [],
        starts_from: [gate],
        expired_inputs: [],
        steps: [
          { step: gate, reason: "target", is_gate: true },
          ...behind.map((s) => ({ step: s, reason: "cascade", because_of: gate, is_gate: false })),
        ],
      },
      { status: 202 },
    );
  }
  // Reject a gate: the fixture is static, so it only answers.
  if (method === "POST" && /^\/v1\/runs\/[^/]+\/gates\/[^/]+\/reject$/.test(p)) {
    return json({ rejected: true }, { status: 202 });
  }

  // the MATRIX run
  if (p === `/v1/runs/${MATRIX_RUN_ID}`) return json(withStepKeys(matrixRunStatus));
  if (p === `/v1/runs/${MATRIX_RUN_ID}/events`)
    return new Response(matrixEventsBody, {
      status: 200,
      headers: { "content-type": "text/event-stream" },
    });
  if (p === `/v1/runs/${MATRIX_RUN_ID}/artifacts`) return json(matrixArtifacts);
  if (p === `/v1/runs/${MATRIX_RUN_ID}/services`) return json([]);

  // the RETRIES run
  if (p === `/v1/runs/${RETRIES_RUN_ID}`) return json(withStepKeys(retriesRunStatus));
  // Cancelling it ends it, for the rest of this page load.
  if (method === "POST" && p === `/v1/runs/${RETRIES_RUN_ID}/cancel`) {
    retriesRunStatus.status = "cancelled";
    return json({}, { status: 202 });
  }
  if (p === `/v1/runs/${RETRIES_RUN_ID}/events`)
    return new Response(retriesEventsBody, {
      status: 200,
      headers: { "content-type": "text/event-stream" },
    });
  if (p === `/v1/runs/${RETRIES_RUN_ID}/artifacts`) return json(retriesArtifacts);
  if (p === `/v1/runs/${RETRIES_RUN_ID}/services`) return json([]);

  // the RICH run (Playwright walkthrough fixture)
  if (p === `/v1/runs/${RICH_RUN_ID}`) return json(withStepKeys(richRunStatus));
  if (p === `/v1/runs/${RICH_RUN_ID}/events`)
    return new Response(richEventsBody, {
      status: 200,
      headers: { "content-type": "text/event-stream" },
    });
  if (p === `/v1/runs/${RICH_RUN_ID}/artifacts`) return json(richArtifacts);
  if (p === `/v1/runs/${RICH_RUN_ID}/services`) return json(richServices);
  // The rerun PREVIEW (git-bug 4afaa3e). RunDetail fetches this
  // per selection for LIVE runs too now, and the confirm dialog renders it —
  // so the mock answers with a small realistic cascade over the acme fixture's
  // chain (clone → build → test → approve[gate]) rather than understating the
  // scope as just the target. An off-chain target degrades to itself.
  if ((m = p.match(/^\/v1\/runs\/[^/]+\/steps\/([^/]+)\/rerun-plan$/))) {
    const target = mockStepId(m[1]!);
    const chain = ["clone", "build", "test", "approve"];
    const from = chain.indexOf(target);
    const members = from >= 0 ? chain.slice(from) : [target];
    return json({
      target,
      invalidated: [...members].sort(),
      widened: [],
      starts_from: [target],
      expired_inputs: [],
      steps: members.map((step, i) => ({
        step,
        reason: i === 0 ? "target" : "cascade",
        ...(i > 0 ? { because_of: members[i - 1] } : {}),
        is_gate: step === "approve",
      })),
    });
  }
  if (/\/steps\/[^/]+\/results$/.test(p)) return json(testResults);
  if (/\/steps\/[^/]+\/consumed$/.test(p)) return json(testConsumed);
  // The RETRIES run kept its workspace snapshots: one file to open.
  if (p.startsWith(`/v1/runs/${RETRIES_RUN_ID}/steps/`) && p.endsWith("/workspace/file"))
    return new Response("12 passed, 0 failed\n", { status: 200, headers: { "content-type": "text/plain" } });
  if (p.startsWith(`/v1/runs/${RETRIES_RUN_ID}/steps/`) && p.endsWith("/workspace"))
    return json({ available: true, path: "", entries: [{ name: "summary.txt", kind: "file" }] });
  if (/\/steps\/[^/]+\/workspace$/.test(p))
    return json({ available: false, path: "", entries: [] });

  // any other /v1 → benign empty 200 so nothing errors mid-capture
  if (p.startsWith("/v1/")) return json({});
  return null;
}
