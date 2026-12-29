import { describe, expect, it } from "vitest";
import type { CloudIdentity, CloudIdentityPlugin } from "./api/client";
import {
  beforeApprovalMark,
  beforeApprovalRuns,
  chosenEnvironment,
  everyBranchWarning,
  identityEnvironment,
  limitChoices,
  limitKey,
  mayChange,
  nameError,
  notUsedReason,
  onOrgPage,
  onlyProject,
  pickablePlugins,
  pluginStateLabel,
  pickedPlugin,
  settingError,
  sortIdentities,
  targetChangeNotes,
  targetNameError,
  targetNames,
} from "./cloud-identities";

describe("settings", () => {
  // The settings the plugins read gives for an AWS Roles Anywhere plugin.
  const profile = {
    name: "profile_arn",
    optional: false,
    pattern: "arn:aws:rolesanywhere:[a-z0-9-]+:[0-9]{12}:profile/[0-9a-f-]{36}",
  };
  const session = { name: "session_name", optional: true, pattern: "[A-Za-z0-9_=,.@-]{2,64}" };

  it("matches a value whole, as the server anchors the pattern", () => {
    expect(
      settingError(profile, "arn:aws:rolesanywhere:eu-west-1:123456789012:profile/0b1c2d3e-4f50-6172-8394-a5b6c7d8e9f0"),
    ).toBeNull();
    expect(settingError(profile, "x arn:aws:rolesanywhere:eu-west-1:123456789012:profile/0b1c2d3e-4f50-6172-8394-a5b6c7d8e9f0")).toMatch(
      /does not match/i,
    );
    expect(settingError(profile, "")).toBe("Required.");
    expect(settingError(session, "")).toBeNull();
  });

  it("leaves a pattern JavaScript cannot compile to the server", () => {
    expect(settingError({ name: "x", optional: false, pattern: "(?P<n>a)" }, "b")).toBeNull();
  });
});

describe("the library an identity is limited to", () => {
  const file = "github.com/acme/libs//image.yaml";
  const lib = (name: string, repository_id: number | null, commit = "1") => ({
    name,
    source: `${file}@${commit.repeat(40)}`,
    repository_id,
  });

  // Kills: an edit that loses the limit because the library is gone or its
  // name now belongs to another repository; a choice with no id, which the
  // server refuses.
  it("offers each installed file once per repository, and keeps the one held", () => {
    const held = { source: file, repository_id: 100 };
    const same = limitChoices([lib("image", 100), lib("image-old", 100, "2")], held);
    expect(same.map((c) => c.limit)).toEqual([held]);
    expect(same[0]!.key).toBe(limitKey(held));
    const taken = limitChoices([lib("image", 200)], held);
    expect(taken.map((c) => c.limit?.repository_id)).toEqual([200, 100]);
    expect(taken[1]!.label).toMatch(/not installed/);
    expect(limitChoices([], held).map((c) => c.limit)).toEqual([held]);
    expect(limitChoices([lib("image", null)], null)[0]!.limit).toBeNull();
    expect(limitKey(null)).toBe("");
  });
});

describe("an identity's targets", () => {
  // Kills: two targets of one name, of which the server keeps the last; a
  // name refused only once the dialog is sent.
  it("lists their names sorted, and takes each name once", () => {
    const two = { targets: { web: {}, data: {} } } as unknown as CloudIdentity;
    expect(targetNames(two)).toEqual(["data", "web"]);
    expect(targetNames({ targets: null })).toEqual([]);
    const drafts = ["data", " data ", "Data", ""].map((name) => ({ name, audience: "", settings: {} }));
    expect(drafts.map((_, i) => targetNameError(drafts, i))).toEqual([
      null,
      "Another target is named data.",
      nameError("Data"),
      null,
    ]);
    expect(nameError("Data")).not.toBeNull();
  });

  // Kills: a save that breaks every Pipeline of an identity and says nothing;
  // a warning on a save that breaks none.
  it("says before a save what it does to pipelines, and to runs under way", () => {
    const noted = (was: string[], now: string[]) => targetChangeNotes(true, was, now).join(" ");
    const underWay = (which: string) => `a step that names ${which} gets no credential if it has not started`;

    expect(noted([], ["data"])).toContain("refused until it names a target");
    expect(noted([], ["data"])).toContain(underWay("no target"));
    expect(noted(["data"], [])).toContain("refused until it names none");
    expect(noted(["data"], [])).toContain(underWay("a target"));
    expect(noted(["data", "ops", "web"], ["web"])).toContain("A Pipeline that names data or ops is refused.");
    expect(noted(["data", "ops", "web"], ["web"])).toContain(underWay("data or ops"));
    const added = noted(["data"], ["data", "web"]);
    expect(added).toContain("can use a target you add");
    expect(added).not.toContain("refused");

    expect(targetChangeNotes(true, ["data"], ["data"])).toEqual([]);
    expect(targetChangeNotes(true, [], [])).toEqual([]);
    expect(targetChangeNotes(false, [], ["data"])).toEqual([]);
  });
});

describe("the plugin a certificate identity names", () => {
  const plugin = (name: string, state: CloudIdentityPlugin["state"]): CloudIdentityPlugin => ({
    name,
    plugin: "aws-roles-anywhere",
    state,
    settings: [{ name: "role_arn", optional: false, pattern: "arn:aws:iam::[0-9]{12}:role/.+" }],
  });
  const installs = [
    plugin("aws", "serving"),
    plugin("aws-old", "killed"),
    plugin("aws-held", "held"),
    plugin("aws-new", "connection_not_passthrough"),
  ];

  // Kills: an edit whose plugins had not loaded, or failed to, or whose
  // plugin the org no longer has, sending `settings: {}` and wiping the
  // identity's settings.
  it("knows the settings only once the plugins have loaded and hold the plugin", () => {
    expect(pickedPlugin(undefined, "aws")).toEqual({ known: false, why: null });
    expect(pickedPlugin(installs, "")).toEqual({ known: false, why: null });
    const gone = pickedPlugin(installs, "gcp");
    expect(gone.known).toBe(false);
    expect(!gone.known && gone.why).toMatch(/not installed in the org/);
    const ok = pickedPlugin(installs, "aws");
    expect(ok.known && ok.plugin.settings.map((s) => s.name)).toEqual(["role_arn"]);
    expect(ok.known && ok.warning).toBeNull();
  });

  it("warns about a plugin that cannot serve now, and offers it only to the identity that names it", () => {
    const killed = pickedPlugin(installs, "aws-old");
    expect(killed.known && killed.warning).toMatch(/killed/);
    const held = pickedPlugin(installs, "aws-held");
    expect(held.known && held.warning).toMatch(/holds/);
    expect(pickablePlugins(installs, "").map((p) => p.name)).toEqual(["aws", "aws-new"]);
    expect(pickablePlugins(installs, "aws-old").map((p) => p.name)).toEqual(["aws", "aws-old", "aws-new"]);
  });

  // Kills: a form that offers a plugin with no passthrough binding as if it
  // served, while every Run that names it is refused.
  it("warns about a plugin whose exchange connection is not bound as passthrough", () => {
    const unbound = pickedPlugin(installs, "aws-new");
    expect(unbound.known && unbound.warning).toMatch(/not bound as passthrough/);
    expect(pluginStateLabel("connection_not_passthrough")).toBe("connection not bound as passthrough");
    expect(pluginStateLabel("serving")).toBe("");
  });

  // Kills: a plugin shown as serving after an upgrade that names another
  // host, while every Run that names it is refused.
  it("warns about a plugin whose connection must be bound again", () => {
    const moved = [...installs, plugin("aws-moved", "connection_host_changed")];
    const picked = pickedPlugin(moved, "aws-moved");
    expect(picked.known && picked.warning).toMatch(/changed since its exchange connection was bound.*binds it again/);
    expect(pluginStateLabel("connection_host_changed")).toBe("connection must be bound again");
    expect(pickablePlugins(moved, "").map((p) => p.name)).toEqual(["aws", "aws-new", "aws-moved"]);
  });

  // Kills: a killed plugin the server cannot read taken for one that declares
  // no settings, so an edit of its identity would send none.
  it("does not know the settings of a plugin the server cannot read, killed or not", () => {
    const reason = "plugin `aws-next` needs Scarab 0.27.0 or later; this server is 0.26.0";
    for (const state of ["unreadable", "killed"] as const) {
      const next = [...installs, { ...plugin("aws-next", state), settings: [], reason }];
      expect(pickedPlugin(next, "aws-next")).toEqual({
        known: false,
        why: "Plugin `aws-next` needs Scarab 0.27.0 or later; this server is 0.26.0. Its settings are unknown here.",
      });
      expect(pickablePlugins(next, "").map((p) => p.name)).not.toContain("aws-next");
    }
  });
});

describe("names and scopes", () => {
  it("takes the server's name rule", () => {
    expect(nameError("deploy-aws")).toBeNull();
    expect(nameError("")).toBeNull();
    expect(nameError("Deploy")).not.toBeNull();
    expect(nameError("-deploy")).not.toBeNull();
    expect(nameError("a".repeat(64))).not.toBeNull();
  });

  // Kills: an identity of a Project in an Environment it may no longer
  // deploy into hidden from both pages.
  it("keeps an identity of an ineligible Project on the Org page, marked as not used", () => {
    const at = (project: string | null, environment: string | null, project_eligible: boolean | null) =>
      ({ project, environment, project_eligible }) as CloudIdentity;
    expect(onOrgPage(at(null, null, null))).toBe(true);
    expect(onOrgPage(at(null, "production", null))).toBe(true);
    expect(onOrgPage(at("scarab", null, null))).toBe(false);
    expect(onOrgPage(at("scarab", "production", true))).toBe(false);
    expect(onOrgPage(at("scarab", "production", false))).toBe(true);
    expect(notUsedReason(at("scarab", "production", true))).toBeNull();
    expect(notUsedReason(at("scarab", "production", false))).toMatch(/^Not used: scarab may not deploy into production/);
  });

  it("names the Environment, and the one Project that can use it", () => {
    const at = (project: string | null, environment: string | null) =>
      ({ org: "acme", project, environment }) as CloudIdentity;
    expect(identityEnvironment(at(null, "production"))).toBe("production");
    expect(identityEnvironment(at(null, null))).toBe("Any, or none");
    expect(onlyProject(at("scarab", "production"))).toBe("only acme/scarab");
    expect(onlyProject(at(null, "production"))).toBeNull();
  });

  // Kills: an identity made for every Run while the Environments were still
  // loading, or had failed to.
  it("knows a new identity's Environment only once the list is read", () => {
    expect(chosenEnvironment({ state: "loading" }, "")).toBeNull();
    expect(chosenEnvironment({ state: "failed", why: "", retrying: true, retry: () => {} }, "")).toBeNull();
    expect(chosenEnvironment({ state: "ready", names: ["qa"] }, "qa")).toBe("qa");
    expect(chosenEnvironment({ state: "ready", names: [] }, "")).toBe("");
    expect(chosenEnvironment({ state: "fixed", name: "staging" }, "")).toBe("staging");
    expect(chosenEnvironment({ state: "org-admin" }, "")).toBe("");
  });

  // The dialog shows this and sends its `checked`; the suite renders no
  // component. Kills: the checkbox offered where the API refuses the mark, or
  // changeable in an edit; a mark sent after the Environment was taken back.
  it("offers the mark in an Environment only, and never to change", () => {
    const at = (environment: string | null) => beforeApprovalMark(undefined, environment, true);
    expect(at("production")).toEqual({ environment: "production", fixed: false, checked: true });
    expect(at("")).toBeNull();
    expect(at(null)).toBeNull();
    const held = (usable_before_approval: boolean) =>
      beforeApprovalMark({ environment: "production", usable_before_approval }, "", !usable_before_approval);
    expect(held(true)).toEqual({ environment: "production", fixed: true, checked: true });
    expect(held(false)).toEqual({ environment: "production", fixed: true, checked: false });
    expect(beforeApprovalMark({ environment: null, usable_before_approval: false }, "", true)).toBeNull();
  });

  // Kills: a form that marks an identity in an Environment open to every
  // branch and says nothing, or that takes one layer with no refs for all of
  // them; one that is silent when the refs cannot be read, or tells who edits
  // to do something first; one that does not say whose Runs get it.
  it("says which Runs an identity usable before approval is for, and warns about every branch", () => {
    expect(beforeApprovalRuns("acme", "infra", "production")).toBe("Runs of acme/infra in production");
    expect(beforeApprovalRuns("acme", undefined, "production")).toBe("Runs of every repository in production");
    const warned = (...layers: string[][]) => everyBranchWarning("production", layers, false) !== null;
    expect(everyBranchWarning("production", [[]], false)).toMatch(/^production allows every branch.* first\.$/);
    expect(everyBranchWarning("production", [[]], true)).not.toMatch(/first/);
    expect(everyBranchWarning("production", null, true)).toMatch(/^Could not read the allowed refs/);
    expect(warned([], [])).toBe(true);
    for (const every of ["refs/heads/*", "refs/heads/**", "refs/*", "**"]) {
      expect(warned(["refs/heads/main", every]), every).toBe(true);
      expect(warned([every], ["refs/heads/main"]), every).toBe(false);
    }
    for (const some of ["refs/heads/main", "refs/heads/release/*", "refs/tags/*"]) {
      expect(warned([], [some]), some).toBe(false);
    }
  });

  it("sorts by Environment, name and Project", () => {
    const at = (name: string, environment: string | null, project: string | null) =>
      ({ name, environment, project }) as CloudIdentity;
    const sorted = sortIdentities([
      at("b", "qa", "web"),
      at("b", "qa", null),
      at("a", "qa", "web"),
      at("z", null, null),
    ]);
    expect(sorted.map((i) => `${i.environment ?? ""}/${i.name}/${i.project ?? ""}`)).toEqual([
      "/z/",
      "qa/a/web",
      "qa/b/",
      "qa/b/web",
    ]);
  });

  it("leaves an identity in an Environment to an org admin", () => {
    expect(mayChange({ environment: null }, false)).toBe(true);
    expect(mayChange({ environment: "production" }, false)).toBe(false);
    expect(mayChange({ environment: "production" }, true)).toBe(true);
  });
});
