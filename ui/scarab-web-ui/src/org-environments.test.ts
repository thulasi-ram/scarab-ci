import { describe, it, expect } from "vitest";
import { decodeParam } from "./settings-nav";
import {
  blockerLines,
  cascadeDeleteLabel,
  confirmsName,
  isDeleteBlockers,
  durationText,
  idleTimerWarning,
  requiredApprovalsError,
  toBaselineBody,
  copiedSummary,
  displayNameError,
  duplicateChecklist,
  environmentLabel,
  environmentHref,
  environmentsHref,
  nameBeside,
  nameError,
  planDetails,
  planSave,
  runSave,
  DELETED_ELSEWHERE,
  shownName,
  toDuplicateBody,
  toEditForm,
  toPutBody,
  unmatchableRefsWarning,
  type DeleteBlockersLike,
  type DuplicateResultLike,
  type EditableEnvironmentLike,
  type EnvironmentWrite,
} from "./org-environments";

describe("toPutBody", () => {
  it("sends the display name and description trimmed", () => {
    expect(toPutBody({ displayName: " Production ", description: "  the one prod " })).toEqual({
      body: { display_name: "Production", description: "the one prod" },
    });
  });

  it("sends a blank display name as none, so the name shows", () => {
    expect(toPutBody({ displayName: "   ", description: "" }).body.display_name).toBeNull();
  });
});

describe("display name", () => {
  it("shows the display name with the name beside it, or the name alone", () => {
    const named = { name: "prod", display_name: "Production (EU)" };
    expect(shownName(named)).toBe("Production (EU)");
    expect(nameBeside(named)).toBe("prod");
    expect(environmentLabel(named)).toBe("Production (EU) · prod");
    for (const plain of [{ name: "prod" }, { name: "prod", display_name: null }, { name: "prod", display_name: " " }, { name: "prod", display_name: "prod" }]) {
      expect(shownName(plain)).toBe("prod");
      expect(nameBeside(plain)).toBeNull();
      expect(environmentLabel(plain)).toBe("prod");
    }
  });

  it("refuses control characters and more than 200 characters", () => {
    expect(displayNameError("")).toBeNull();
    expect(displayNameError("Production (EU)")).toBeNull();
    expect(displayNameError("x".repeat(200))).toBeNull();
    expect(displayNameError("x".repeat(201))).toBeTruthy();
    expect(displayNameError("bad\u0007")).toBeTruthy();
  });
});

describe("duplicate", () => {
  it("sends the new name, and the display name only when one is typed", () => {
    expect(toDuplicateBody("prod-eu", "", ["prod"])).toEqual({ body: { name: "prod-eu" } });
    expect(toDuplicateBody("prod-eu", " Production (EU) ", ["prod"])).toEqual({
      body: { name: "prod-eu", display_name: "Production (EU)" },
    });
  });

  it("refuses a taken or invalid name before sending", () => {
    expect(toDuplicateBody("prod", "", ["prod"]).error).toMatch(/already registered/);
    expect(toDuplicateBody("", "", []).error).toBeTruthy();
    expect(toDuplicateBody("..", "", []).error).toBeTruthy();
    expect(toDuplicateBody("x", "bad\u0007", []).error).toBeTruthy();
  });

  const result: DuplicateResultLike = {
    environment: { name: "prod-eu" },
    copied: {
      overlays: ["web"],
      privilege_grants: ["api"],
      secrets: [
        { project: "api", keys: ["DB_PASSWORD"] },
        { project: "web", keys: ["API_KEY", "DB_PASSWORD"] },
      ],
    },
    not_copied: {
      policies: [
        { id: "p1", name: "no-fridays", project: null, environments: ["prod"] },
        { id: "p2", name: "two-approvals", project: "web", environments: ["prod"] },
      ],
      projects_with_runs: ["checkout", "web"],
      old_environment_id: "enaaaaaaaaaaaaaaaaaaaaaaaa",
      new_environment_id: "enbbbbbbbbbbbbbbbbbbbbbbbb",
      notes: ["Run history, approvals included, and the Cache stay with prod, which is not changed and stays until an admin deletes it."],
    },
  };

  it("summarises what was copied, never a value", () => {
    expect(copiedSummary(result)).toEqual([
      "baseline rules and the projects that may use it",
      "1 project overlay",
      "1 privilege grant",
      "3 secrets with their values (api, web)",
    ]);
  });

  it("lists what was not copied: pipelines, policies, trust policies, then notes", () => {
    const list = duplicateChecklist("prod", result);
    expect(list.map((i) => i.title)).toEqual([
      "Change the pipelines",
      "Review the policies",
      "Update cloud trust policies",
      "Note",
    ]);
    expect(list[0]!.items).toEqual(["checkout", "web"]);
    expect(list[1]!.items).toEqual(["no-fridays", "web / two-approvals"]);
    expect(list[2]!.detail).toContain("enbbbbbbbbbbbbbbbbbbbbbbbb");
  });

  it("leaves out empty items but always asks about cloud trust policies", () => {
    const bare = {
      ...result,
      not_copied: { ...result.not_copied, policies: [], projects_with_runs: [], notes: [] },
    };
    expect(duplicateChecklist("prod", bare).map((i) => i.title)).toEqual(["Update cloud trust policies"]);
  });
});

describe("nameError", () => {
  it("admits any name a pipeline can deploy to and refuses only empty, dot segments and control characters", () => {
    for (const n of ["prod", "Prod-EU", "prod.eu-west-1", "staging_2", "Production EU", "prod/eu", " prod", "...", "x".repeat(500)]) {
      expect(nameError(n), n).toBeNull();
    }
    for (const n of ["", ".", "..", "prod\t", "prod\n", "prod\u0000", "prod\u007f"]) expect(nameError(n), JSON.stringify(n)).toBeTruthy();
  });
});

describe("environment pages", () => {
  it("put the name in one encoded segment before a static manage segment", () => {
    expect(environmentsHref("acme")).toBe("/orgs/acme/settings/environments");
    expect(environmentHref("acme", "prod")).toBe("/orgs/acme/settings/environments/prod/manage");
    // A name with `/` or a space stays one segment: six, whatever the name
    // holds, including names that look like the page's own segments.
    const page = environmentHref("acme", "prod/eu west");
    expect(page).toBe("/orgs/acme/settings/environments/prod%2Feu%20west/manage");
    for (const n of ["prod/eu west", "edit", "manage"]) {
      const parts = environmentHref("acme", n).split("/").filter(Boolean);
      expect(parts, n).toHaveLength(6);
      expect(parts[5], n).toBe("manage");
    }
  });

  it("read back the exact name from the route param", () => {
    for (const n of ["prod", "prod/eu west", "100%", "Prod-EU", "edit", "manage"]) {
      const seg = environmentHref("acme", n).split("/").at(-2)!;
      expect(decodeParam(seg)).toBe(n);
    }
    // A malformed escape is taken as typed rather than throwing.
    expect(decodeParam("bad%zz")).toBe("bad%zz");
  });
});

describe("confirmsName", () => {
  it("accepts only the exact name", () => {
    expect(confirmsName("prod", "prod")).toBe(true);
    expect(confirmsName("Prod", "prod")).toBe(false);
    expect(confirmsName("prod ", "prod")).toBe(false);
    expect(confirmsName("", "prod")).toBe(false);
    expect(confirmsName("", "")).toBe(false);
  });
});

describe("planDetails", () => {
  const stored = { name: "prod", description: "the one prod" };
  const form = { displayName: "", description: "the one prod" };

  it("sends nothing when nothing, or spacing alone, changed", () => {
    expect(planDetails(stored, form)).toEqual({ writes: [] });
    expect(planDetails(stored, { ...form, description: "  the one prod " })).toEqual({ writes: [] });
    const spaced = { ...stored, description: "  the one prod \n" };
    expect(planDetails(spaced, { ...form, description: spaced.description })).toEqual({ writes: [] });
  });

  it("sends both fields, trimmed, when one changed", () => {
    expect(planDetails(stored, { ...form, displayName: " Production " }).writes).toEqual([
      { part: "details", body: { display_name: "Production", description: "the one prod" } },
    ]);
    expect(planDetails({ ...stored, display_name: "Production" }, { ...form, displayName: " " }).writes).toEqual([
      { part: "details", body: { display_name: null, description: "the one prod" } },
    ]);
  });

  it("sends nothing when the display name has a control character", () => {
    expect(planDetails(stored, { ...form, displayName: "bad\u0007" }).error).toMatch(/control characters/);
  });
});

describe("planSave", () => {
  const stored: EditableEnvironmentLike = {
    name: "prod",
    description: "the one prod",
    protection: {
      approvers: ["a.kim", "j.lee"],
      allowed_refs: ["refs/heads/main"],
      wait_timer_s: 0,
      require_reason: true,
    },
    eligibility: { all_projects: false, projects: ["payments", "team-a-*"] },
  };

  it("sends nothing when nothing changed", () => {
    expect(planSave(stored, toEditForm(stored))).toEqual({ writes: [] });
  });

  it("sends nothing when only spacing changed", () => {
    const form = toEditForm(stored);
    form.baseline.approvers = "a.kim,j.lee , ";
    form.patterns = " payments ,team-a-*\n";
    expect(planSave(stored, form)).toEqual({ writes: [] });
  });

  it("sends only the part that changed", () => {
    const form = toEditForm(stored);
    form.baseline.waitTimerS = "30";
    expect(planSave(stored, form)).toEqual({
      writes: [
        {
          part: "baseline",
          body: {
            approvers: ["a.kim", "j.lee"],
            allowed_refs: ["refs/heads/main"],
            wait_timer_s: 30,
            require_reason: true,
            approval_gate: {
              missing_gate_mode: "add",
              added_gate_expiry_s: null,
              required_approvals: null,
              max_approval_age_s: 86400,
              replace_waiting_runs: "allow",
              self_approval: "allow",
              unknown_starter: "two_approvals",
            },
          },
        },
      ],
    });
  });

  it("sends every changed part in order: baseline, eligibility", () => {
    const form = toEditForm(stored);
    form.allProjects = true;
    form.baseline.requireReason = false;
    expect(planSave(stored, form).writes?.map((w) => w.part)).toEqual(["baseline", "eligibility"]);
  });

  it("treats a changed pattern list as an eligibility change", () => {
    const form = toEditForm(stored);
    form.patterns = "payments";
    expect(planSave(stored, form).writes).toEqual([
      { part: "eligibility", body: { all_projects: false, projects: ["payments"] } },
    ]);
  });

  it("ignores the hidden pattern list while all projects stay eligible", () => {
    const open = { ...stored, eligibility: { all_projects: true, projects: [] } };
    const form = toEditForm(open);
    form.patterns = "payments";
    expect(planSave(open, form)).toEqual({ writes: [] });
  });

  it("sends nothing when the baseline does not parse", () => {
    const form = toEditForm(stored);
    form.allProjects = true;
    form.baseline.waitTimerS = "1.5";
    const plan = planSave(stored, form);
    expect(plan.writes).toBeUndefined();
    expect(plan.error).toMatch(/wait must be/);
  });
});

describe("planSave: approval gate settings", () => {
  const stored: EditableEnvironmentLike = {
    name: "prod",
    description: "",
    protection: {
      approvers: ["a.kim", "j.lee"],
      allowed_refs: [],
      wait_timer_s: 0,
      require_reason: false,
      approval_gate: {
        missing_gate_mode: "add",
        added_gate_expiry_s: 3600,
        required_approvals: 1,
        max_approval_age_s: 86400,
        replace_waiting_runs: "refuse",
        self_approval: "refuse",
        unknown_starter: "usual_approvals",
      },
    },
    eligibility: { all_projects: true, projects: [] },
  };

  it("reads the stored settings into the form and sends nothing unchanged", () => {
    const form = toEditForm(stored);
    expect(form.gate).toEqual({
      missingGateMode: "add",
      addedGateExpiryS: "3600",
      requiredApprovals: "1",
      maxApprovalAgeS: "86400",
      replaceWaitingRuns: "refuse",
      selfApproval: "refuse",
      unknownStarter: "usual_approvals",
    });
    expect(planSave(stored, form)).toEqual({ writes: [] });
  });

  it("treats a baseline with no settings as the defaults", () => {
    const bare = { ...stored, protection: { ...stored.protection, approval_gate: null } };
    const form = toEditForm(bare);
    expect(form.gate).toEqual({
      missingGateMode: "add",
      addedGateExpiryS: "",
      requiredApprovals: "",
      maxApprovalAgeS: "86400",
      replaceWaitingRuns: "allow",
      selfApproval: "allow",
      unknownStarter: "two_approvals",
    });
    expect(planSave(bare, form)).toEqual({ writes: [] });
  });

  it("sends the whole baseline, every setting included, when one setting changes", () => {
    const form = toEditForm(stored);
    form.gate.missingGateMode = "refuse";
    form.gate.requiredApprovals = "";
    expect(planSave(stored, form).writes).toEqual([
      {
        part: "baseline",
        body: {
          approvers: ["a.kim", "j.lee"],
          allowed_refs: [],
          wait_timer_s: 0,
          require_reason: false,
          approval_gate: {
            missing_gate_mode: "refuse",
            added_gate_expiry_s: 3600,
            required_approvals: null,
            max_approval_age_s: 86400,
            // A stored `refuse` is sent back: the PUT replaces the baseline.
            replace_waiting_runs: "refuse",
            self_approval: "refuse",
            unknown_starter: "usual_approvals",
          },
        },
      },
    ]);
  });

  it("refuses a required count above the number of approvers", () => {
    const form = toEditForm(stored);
    form.gate.requiredApprovals = "3";
    expect(planSave(stored, form).error).toMatch(/from 1 to 2/);
  });

  it("refuses a required count with no approvers", () => {
    const form = toEditForm(stored);
    form.baseline.approvers = "";
    expect(planSave(stored, form).error).toMatch(/Add approvers first/);
  });

  it("does not resend a timer the form cannot edit, and sends 0 with the baseline", () => {
    // An Environment saved before the timer needed approvers.
    const timerOnly: EditableEnvironmentLike = {
      ...stored,
      protection: { approvers: [], allowed_refs: [], wait_timer_s: 300, require_reason: false },
    };
    const form = toEditForm(timerOnly);
    expect(planSave(timerOnly, form)).toEqual({ writes: [] });
    form.baseline.requireReason = true;
    const w = planSave(timerOnly, form).writes?.[0];
    expect(w?.part).toBe("baseline");
    expect(w?.body).toMatchObject({ wait_timer_s: 0, require_reason: true });
  });
});

describe("toBaselineBody", () => {
  const rules = { approvers: "a.kim", allowedRefs: "", waitTimerS: "60", requireReason: false };
  const gate = {
    missingGateMode: "add" as const,
    addedGateExpiryS: "",
    requiredApprovals: "",
    maxApprovalAgeS: "",
    replaceWaitingRuns: "allow" as const,
    selfApproval: "allow" as const,
    unknownStarter: "two_approvals" as const,
  };

  it("takes blank as the default: no expiry, every approver, 24 hours", () => {
    expect(toBaselineBody(rules, gate).body).toMatchObject({
      wait_timer_s: 60,
      approval_gate: { added_gate_expiry_s: null, required_approvals: null, max_approval_age_s: 86400 },
    });
  });

  it("refuses an expiry or maximum age that is not a whole number above 0", () => {
    expect(toBaselineBody(rules, { ...gate, addedGateExpiryS: "0" }).error).toMatch(/expiry/);
    expect(toBaselineBody(rules, { ...gate, maxApprovalAgeS: "1.5" }).error).toMatch(/an approval is valid/);
    expect(toBaselineBody(rules, { ...gate, addedGateExpiryS: "1e2" }).error).toMatch(/expiry/);
  });
});

describe("requiredApprovalsError", () => {
  it("accepts blank and 1 to the number of approvers", () => {
    expect(requiredApprovalsError("", [])).toBeNull();
    expect(requiredApprovalsError("2", ["a.kim", "j.lee"])).toBeNull();
    expect(requiredApprovalsError("0", ["a.kim", "j.lee"])).toMatch(/from 1 to 2/);
    expect(requiredApprovalsError("3", ["a.kim", "j.lee"])).toMatch(/from 1 to 2/);
    expect(requiredApprovalsError("1", [])).toMatch(/Add approvers first/);
    // One entry that is a group can stand for many people.
    const group = `~g_${"0".repeat(32)}`;
    expect(requiredApprovalsError("3", [group])).toBeNull();
    expect(requiredApprovalsError("501", [group])).toMatch(/from 1 to 500/);
  });
});

describe("idleTimerWarning", () => {
  it("warns only for a timer with no approvers", () => {
    expect(idleTimerWarning({ approvers: [], wait_timer_s: 300 })).toMatch(
      /wait of 5 minutes does nothing without an approver/,
    );
    expect(idleTimerWarning({ approvers: ["a.kim"], wait_timer_s: 300 })).toBeNull();
    expect(idleTimerWarning({ approvers: [], wait_timer_s: 0 })).toBeNull();
  });
});

describe("durationText", () => {
  it("names at most two units", () => {
    expect(durationText(86400)).toBe("1 day");
    expect(durationText(5400)).toBe("1 hour 30 minutes");
    expect(durationText(45)).toBe("45 seconds");
    expect(durationText(90061)).toBe("1 day 1 hour");
  });
});

describe("runSave", () => {
  const writes: EnvironmentWrite[] = [
    { part: "details", body: { display_name: null, description: "prod, EU" } },
    { part: "eligibility", body: { all_projects: true, projects: [] } },
  ];

  // Another admin deleted the Environment after this page loaded. The
  // details write is a create-or-replace, so sending it would bring the
  // Environment back with the default baseline and undo the delete.
  it("sends nothing and says so when the environment was deleted since the page loaded", async () => {
    const sent: EnvironmentWrite[] = [];
    const problem = await runSave(writes, {
      etag: '"t0"',
      stillThere: async () => false,
      send: async (w) => {
        sent.push(w);
        return null;
      },
    });
    expect(problem).toBe(DELETED_ELSEWHERE);
    expect(sent).toEqual([]);
  });

  it("sends every write in order when the environment is still there", async () => {
    const sent: string[] = [];
    const problem = await runSave(writes, {
      etag: '"t0"',
      stillThere: async () => true,
      send: async (w) => {
        sent.push(w.part);
        return null;
      },
    });
    expect(problem).toBeNull();
    expect(sent).toEqual(["details", "eligibility"]);
  });

  // Each write changes the Environment's tag: the first carries the tag the
  // form was read with, each later one the tag the write before it answered.
  it("sends each write with the tag the one before it answered", async () => {
    const sent: (string | null)[] = [];
    await runSave(writes, {
      etag: '"read"',
      stillThere: async () => true,
      send: async (w, etag) => {
        sent.push(etag);
        return `"after-${w.part}"`;
      },
    });
    expect(sent).toEqual(['"read"', '"after-details"']);
  });

  it("stops at the first failed write and names what saved", async () => {
    const problem = await runSave(writes, {
      etag: '"t0"',
      stillThere: async () => true,
      send: async (w) => {
        if (w.part === "eligibility") throw new Error("pattern list is empty");
        return null;
      },
    });
    expect(problem).toBe(
      "Could not save the projects: pattern list is empty. The display name and description saved.",
    );
  });

  // A Save that stops after a part saved changed the tag. The retry starts
  // from the tag that part answered, not the one the form was read with, or
  // the server refuses it as a form read before a change.
  it("reports each answered tag, so a retry after a part saved is not refused", async () => {
    const tags: (string | null)[] = [];
    await runSave(writes, {
      etag: '"read"',
      stillThere: async () => true,
      send: async (w) => {
        if (w.part === "eligibility") throw new Error("pattern list is empty");
        return '"after-details"';
      },
      saved: (etag) => tags.push(etag),
    });
    expect(tags).toEqual(['"after-details"']);
  });

  it("sends nothing when the check itself fails", async () => {
    const sent: EnvironmentWrite[] = [];
    const problem = await runSave(writes, {
      etag: '"t0"',
      stillThere: async () => {
        throw new Error("network down");
      },
      send: async (w) => {
        sent.push(w);
        return null;
      },
    });
    expect(problem).toBe("Could not check the environment before saving: network down.");
    expect(sent).toEqual([]);
  });
});

describe("delete blockers", () => {
  const blockers: DeleteBlockersLike = {
    code: "environment_in_use",
    overlay_count: 1,
    privilege_grant_count: 2,
    secret_count: 3,
    overlays: ["web"],
    privilege_grants: ["api", "web"],
    secrets: [
      { project: "api", keys: ["DB_PASSWORD"] },
      { project: "web", keys: ["API_KEY", "DB_PASSWORD"] },
    ],
  };

  it("recognises the 409 body and nothing else", () => {
    expect(isDeleteBlockers(blockers)).toBe(true);
    expect(isDeleteBlockers("environment `prod` is being changed; try again")).toBe(false);
    expect(isDeleteBlockers({ code: "step_up_required", message: "confirm" })).toBe(false);
  });

  it("names every kind and count on the confirming button", () => {
    expect(cascadeDeleteLabel(blockers)).toBe(
      "Delete the environment and its 1 overlay, 2 grants and 3 secrets",
    );
  });

  it("leaves out kinds with none", () => {
    expect(
      cascadeDeleteLabel({ ...blockers, overlay_count: 0, privilege_grant_count: 0, secret_count: 1 }),
    ).toBe("Delete the environment and its 1 secret");
    expect(
      cascadeDeleteLabel({ ...blockers, overlay_count: 0, privilege_grant_count: 0, secret_count: 0 }),
    ).toBe("Delete environment");
  });

  it("lists the projects and secret names", () => {
    expect(blockerLines(blockers)).toEqual([
      "Overlays of web",
      "Privilege grants of api and web",
      "Secrets of api: DB_PASSWORD",
      "Secrets of web: API_KEY, DB_PASSWORD",
    ]);
  });

  it("counts and names the cloud identities, the org's first", () => {
    const withIdentities = {
      ...blockers,
      overlay_count: 0,
      privilege_grant_count: 0,
      secret_count: 0,
      overlays: [],
      privilege_grants: [],
      secrets: [],
      cloud_identity_count: 3,
      cloud_identities: [
        { name: "deploy-api", project: "api" },
        { name: "deploy-aws", project: null },
        { name: "vault-read", project: "api" },
      ],
    };
    expect(cascadeDeleteLabel(withIdentities)).toBe("Delete the environment and its 3 cloud identities");
    expect(blockerLines(withIdentities)).toEqual([
      "The org's cloud identities: deploy-aws",
      "Cloud identities of api: deploy-api, vault-read",
    ]);
  });
});

describe("unmatchableRefsWarning", () => {
  it("is null for full refs, globs over them and blank", () => {
    expect(unmatchableRefsWarning("")).toBeNull();
    expect(unmatchableRefsWarning("refs/heads/main, refs/tags/*, *, refs/*, r*, *main")).toBeNull();
  });

  it("names a short ref with the full ref it likely means", () => {
    expect(unmatchableRefsWarning("refs/heads/main, main")).toBe(
      "This ref matches no run: main (did you mean refs/heads/main?). Refs are matched whole, so use full refs.",
    );
    expect(unmatchableRefsWarning("heads/*, tags/v1")).toBe(
      "These refs match no run: heads/* (did you mean refs/heads/*?), tags/v1 (did you mean refs/tags/v1?). Refs are matched whole, so use full refs.",
    );
  });
});
