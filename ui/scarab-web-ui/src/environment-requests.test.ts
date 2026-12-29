// The requests the manage page's Save, its name and description dialog, the overlay dialog and its Remove
// rules, the privilege grant form and the New secret dialog send: built by the same functions the pages use and sent through the
// real API client, with only `fetch` replaced. The server suite posts the same
// requests (environments/edit_contract.rs): a change to what the UI sends
// fails one side or the other (git-bug a58dadf, flow audit B15).
import { beforeEach, describe, expect, it, vi } from "vitest";

// The client keeps the `fetch` and `Request` it finds when it is created, so
// they are replaced before it loads. Node's `Request` refuses a path alone.
const net = vi.hoisted(() => {
  const state = {
    seen: [] as { method: string; path: string; body: unknown; headers: Record<string, string> }[],
    /** The ETag each answer carries. */
    etag: '"after"',
  };
  (globalThis as { document?: unknown }).document = { cookie: "" };
  const Base = globalThis.Request;
  const absolute = (input: RequestInfo | URL) =>
    typeof input === "string" && input.startsWith("/") ? `http://scarab.test${input}` : input;
  globalThis.Request = class extends Base {
    constructor(input: RequestInfo | URL, init?: RequestInit) {
      super(absolute(input), init);
    }
  } as typeof Request;
  globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
    const req = new Request(input as RequestInfo, init);
    const text = await req.clone().text();
    state.seen.push({
      method: req.method,
      path: decodeURIComponent(new URL(req.url).pathname),
      body: text ? JSON.parse(text) : undefined,
      headers: Object.fromEntries([...req.headers].map(([k, v]) => [k.toLowerCase(), v])),
    });
    return new Response("{}", { status: 200, headers: { etag: state.etag } });
  }) as typeof fetch;
  return state;
});

import {
  deleteEnvironmentOverlay,
  putEnvironmentOverlay,
  putEnvironmentProtection,
  putPrivilegeGrant,
  putSecret,
  sendEnvironmentWrite,
  updateCloudIdentity,
} from "./api/client";
import { toGrantBody, toProtectionBody, type ImageGrantRow, type RulesForm } from "./environment-overlays";
import {
  planDetails,
  planSave,
  runSave,
  toEditForm,
  type EditableEnvironmentLike,
  type OrgEnvironmentForm,
} from "./org-environments";
import contract from "./fixtures/environment-requests.json";

/** The tag the form was read with. */
const READ = '"read"';

type Case = (typeof contract.cases)[number];

/** The request `c` makes, as the fixture names its content type and
 *  precondition. */
const expected = (c: Case) => {
  const headers: Record<string, string> = {};
  if (c.request.content_type) headers["content-type"] = c.request.content_type;
  if (c.request.precondition === "if_match") headers["if-match"] = READ;
  if (c.request.precondition === "if_none_match") headers["if-none-match"] = "*";
  return { method: c.request.method, path: c.request.path, body: c.request.body, headers };
};

/** What the UI sent, its content type and precondition headers only. */
const sent = () =>
  net.seen.map((r) => ({
    method: r.method,
    path: r.path,
    body: r.body,
    headers: Object.fromEntries(
      Object.entries(r.headers).filter(([k]) => ["content-type", "if-match", "if-none-match"].includes(k)),
    ),
  }));

beforeEach(() => {
  net.seen.length = 0;
  net.etag = '"after"';
});

const stored = contract.stored as unknown as EditableEnvironmentLike;

describe("the UI's secret and Environment requests", () => {
  for (const c of contract.cases) {
    it(`${c.name} sends the request the server is tested with`, async () => {
      if ("edit" in c) {
        // The manage page: the form for what is stored, edited, then Saved.
        const form = toEditForm(stored);
        const edit = c.edit as Partial<typeof form> & { baseline?: Partial<RulesForm> };
        const edited = { ...form, ...edit, baseline: { ...form.baseline, ...edit.baseline } };
        // The name and description have a dialog of their own.
        const names = { displayName: stored.display_name ?? "", description: stored.description };
        const plan =
          c.name === "details"
            ? planDetails(stored, { ...names, ...(c.edit as Partial<OrgEnvironmentForm>) })
            : planSave(stored, edited);
        expect(plan.error).toBeUndefined();
        const refusal = await runSave(plan.writes!, {
          etag: READ,
          stillThere: async () => true,
          send: (w, etag) => sendEnvironmentWrite(contract.org, stored.name, w, etag),
        });
        expect(refusal).toBeNull();
      } else if ("overlay_form" in c) {
        // The overlay dialog for a project with no overlay yet.
        const built = toProtectionBody(c.overlay_form as RulesForm);
        expect(built.error).toBeUndefined();
        await putEnvironmentOverlay(contract.org, stored.name, contract.project, built.body!, null);
      } else if ("grant_form" in c) {
        // The grant form: loaded for a project with a grant (`seed`), its
        // tag sent back; else a project with none, created only.
        const form = c.grant_form as { rows: ImageGrantRow[]; permit_k8s_overlay: boolean };
        const built = toGrantBody(form.rows, form.permit_k8s_overlay);
        expect(built.error).toBeUndefined();
        await putPrivilegeGrant(contract.org, stored.name, contract.project, built.body!, "seed" in c ? READ : null);
      } else if ("remove_overlay" in c) {
        // Remove rules, with the tag of the overlay the list showed.
        await deleteEnvironmentOverlay(contract.org, stored.name, contract.project, READ);
      } else if ("secret" in c) {
        await putSecret({ org: contract.org, ...c.secret });
      } else {
        throw new Error(`no way to build case ${(c as Case).name}`);
      }
      expect(sent()).toStrictEqual([expected(c)]);
    });
  }
});

// An overlay listed without its tag (a list from an older server): the
// dialog sends no precondition, as the server took before tags.
it("sends no precondition for an overlay whose tag is not known", async () => {
  const body = toProtectionBody({ approvers: "carol", allowedRefs: "", waitTimerS: "", requireReason: false }).body!;
  await putEnvironmentOverlay(contract.org, "prod", contract.project, body, undefined);
  expect(sent()[0]!.headers).toStrictEqual({ "content-type": "application/json" });
});

// A proxy that compresses the answer (Cloudflare in front of the dogfood
// stack) marks its ETag weak. The server matches `If-Match` strongly, so a
// weak tag sent back would refuse every Save; the tag is a hash of the record,
// so the client sends the strong form.
it("sends back the strong form of a tag a proxy marked weak", async () => {
  net.etag = 'W/"after"';
  const body = toProtectionBody({ approvers: "amy", allowedRefs: "", waitTimerS: "", requireReason: false }).body!;
  const stored = await putEnvironmentProtection(contract.org, "prod", body as never, READ);
  expect(stored.etag).toBe('"after"');
});

// Kills: a Save of a cloud identity that writes over what someone else changed
// since the dialog opened, because the server was not told what it was read as.
it("sends the tag a cloud identity was read with", async () => {
  await updateCloudIdentity("acme", { id: "ci1", etag: READ }, { form: "token", audience: "sts.example" }, null);
  expect(sent()).toEqual([
    {
      method: "PUT",
      path: "/v1/orgs/acme/cloud-identities/ci1",
      body: { audience: "sts.example", targets: null, only_library: null },
      headers: { "content-type": "application/json", "if-match": READ },
    },
  ]);
});
