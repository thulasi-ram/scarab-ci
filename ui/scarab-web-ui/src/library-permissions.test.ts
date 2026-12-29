import { describe, expect, it } from "vitest";
import type { CloudIdentity, LibraryPermission, LibraryPermissions, TrustGrant } from "./api/client";
import {
  identityNames,
  identityTargets,
  installGives,
  openReview,
  plainRows,
  usableBeforeApprovalIn,
  identityUse,
  type Review,
} from "./library-permissions";

const FILE = "github.com/acme/libs//image.yaml";

const entry = (key: string, o: Partial<LibraryPermission> = {}): LibraryPermission => {
  const [kind, name] = key.split(":");
  return {
    key,
    kind: kind as LibraryPermission["kind"],
    name: name ?? null,
    reason: "Why",
    optional: false,
    steps: ["push"],
    builds_dockerfile: false,
    change: null,
    changed_because: [],
    held: false,
    identity: null,
    ...o,
  };
};
const list = (entries: LibraryPermission[], o: Partial<LibraryPermissions> = {}): LibraryPermissions => ({
  declared: true,
  entries,
  gone: [],
  inner: [],
  also_installed_as: [],
  installed_from_another_repository: [],
  ...o,
});
const isNew = { change: "new" as const };
const gives = (p: LibraryPermissions, carried: TrustGrant[], upgrade: boolean, r: Partial<Review> = {}) =>
  installGives(p, carried, { ...openReview(p, upgrade), ...r }, upgrade);

describe("what an install sends for each row", () => {
  // Kills: an identity left out of the body when none is chosen, which the
  // server refuses; an entry given by its own name.
  it("a first install accepts the list, gives what is required or ticked, and names every identity", () => {
    const p = list([
      entry("secret:npm_token", isNew),
      entry("build_sandbox", isNew),
      entry("registry_credential", { ...isNew, optional: true }),
      entry("cloud_identity:registry", isNew),
    ]);
    const accept = ["secret:npm_token", "build_sandbox", "registry_credential", "cloud_identity:registry"];
    expect(gives(p, [], false).body).toEqual({
      carry_grants: [],
      allow: ["build_sandbox", "registry_credential"],
      cloud_identities: { registry: null },
      shown_cloud_identities: {},
      accept,
    });
    expect(gives(p, [], false, { given: new Set(), chosen: { registry: " ecr-push " } }).body).toEqual({
      carry_grants: [],
      allow: ["build_sandbox"],
      cloud_identities: { registry: "ecr-push" },
      shown_cloud_identities: {},
      accept,
    });
  });

  it("a reinstall fills in what the source holds, and asks for a tick only for what is not on the list", () => {
    const p = list([
      entry("build_sandbox", { ...isNew, held: true }),
      entry("cloud_identity:registry", { ...isNew, held: true, identity: "ecr-push" }),
    ]);
    expect(gives(p, ["build_sandbox"], false).body).toMatchObject({
      carry_grants: ["build_sandbox"],
      allow: [],
      cloud_identities: { registry: "ecr-push" },
      shown_cloud_identities: { registry: "ecr-push" },
    });
    const carried: TrustGrant[] = ["build_sandbox", "forge_credentials"];
    expect(gives(p, carried, false).left).toBe(1);
    expect(gives(p, carried, false, { carried: new Set(["forge_credentials"]) }).body?.carry_grants).toEqual(carried);
  });

  // Kills: an upgrade that accepts a new secret, or keeps an identity for a
  // changed entry, with no tick.
  it("an upgrade waits for a tick on each new or changed entry it would give", () => {
    const p = list([
      entry("secret:npm_token", isNew),
      entry("build_sandbox", { held: true, change: "changed", changed_because: ["The build step's image is another one."] }),
      entry("registry_credential", { ...isNew, optional: true }),
      entry("cloud_identity:registry", { held: true, identity: "ecr-push", change: "changed" }),
      entry("cloud_identity:cache", { ...isNew, optional: true }),
      entry("forge_credentials", { held: true }),
    ]);
    const carried: TrustGrant[] = ["build_sandbox", "forge_credentials"];
    expect(gives(p, carried, true).left).toBe(3);
    const accepted = new Set(["secret:npm_token", "build_sandbox", "cloud_identity:registry"]);
    expect(gives(p, carried, true, { accepted }).body).toEqual({
      carry_grants: carried,
      // Offered, and left out until it is ticked.
      allow: [],
      cloud_identities: { registry: "ecr-push", cache: null },
      shown_cloud_identities: { registry: "ecr-push" },
      accept: [
        "secret:npm_token",
        "build_sandbox",
        "registry_credential",
        "cloud_identity:registry",
        "cloud_identity:cache",
      ],
    });
    // Another identity picked here was picked for this version.
    const other = { chosen: { registry: "ecr-push-2", cache: "" } };
    expect(gives(p, carried, true, other).left).toBe(2);
  });

  // Kills: a grant an admin stopped that the next upgrade gives back unseen.
  it("an upgrade asks for a tick on a required grant the source does not hold", () => {
    const p = list([entry("build_sandbox"), entry("registry_credential", { optional: true })]);
    expect(gives(p, [], true).left).toBe(1);
    expect(gives(p, [], true, { accepted: new Set(["build_sandbox"]) }).body).toMatchObject({
      allow: ["build_sandbox"],
      accept: [],
    });
  });

  it("a library with no list gives nothing, and ticks what its source holds as before", () => {
    const p = list([entry("forge_credentials", { change: "changed" }), entry("secret:npm_token", isNew)], {
      declared: false,
    });
    expect(gives(p, ["registry_credential"], true).left).toBe(2);
    expect(
      gives(p, ["registry_credential"], true, {
        accepted: new Set(["secret:npm_token"]),
        carried: new Set(["registry_credential"]),
      }).body,
    ).toEqual({
      carry_grants: ["registry_credential"],
      allow: [],
      cloud_identities: {},
      shown_cloud_identities: {},
      accept: ["forge_credentials", "secret:npm_token"],
    });
  });
});

describe("the rows", () => {
  it("shows new and changed ones first, and no cloud identity", () => {
    const p = list([
      entry("build_sandbox"),
      entry("cloud_identity:registry", isNew),
      entry("secret:npm_token", isNew),
    ]);
    expect(plainRows(p).map((e) => e.key)).toEqual(["secret:npm_token", "build_sandbox"]);
  });

  it("names each identity once, with everywhere it is defined, and who else can use it", () => {
    const at = (name: string, project?: string, environment?: string) =>
      ({ name, project, environment }) as CloudIdentity;
    const all = [
      at("ecr-push", "web"),
      at("ecr-push", "api"),
      at("deploy", undefined, "production"),
      at("cache"),
      at("ecr-push", "web", "production"),
    ];
    expect(identityNames(all)).toEqual([
      { name: "cache", where: "the org" },
      { name: "deploy", where: "Environment production" },
      { name: "ecr-push", where: "Projects api, web" },
    ]);
    const library = { source: `${FILE}@${"1".repeat(40)}`, repository_id: 100 };
    expect(identityUse("ecr-push", all, library)).toEqual({ others: "Any Pipeline in Projects api, web" });
    expect(identityUse("nope", all, library)).toBe("undefined");
  });

  // Kills: the targets of one scope shown as if every Run had them.
  it("lists the targets of an identity, with the scope of each list", () => {
    const at = (targets: Record<string, unknown> | null, environment?: string, name = "ecr-push") =>
      ({ name, environment, targets }) as CloudIdentity;
    const all = [at({ web: {}, data: {} }), at({ web: {} }, "staging"), at({ x: {} }, undefined, "deploy"), at(null, "dev")];
    expect(identityTargets("ecr-push", all)).toBe("data, web; web (Environment staging)");
    expect(identityTargets("ecr-push", [at(null)])).toBeNull();
  });

  // Kills: an identity accepted for a library with nothing that says its steps
  // get it before anyone approves.
  it("says where the identity is usable before approval", () => {
    const at = (environment: string, project: string | null, usable_before_approval: boolean) =>
      ({ name: "aws-plan", environment, project, usable_before_approval }) as CloudIdentity;
    const all = [at("staging", null, true), at("production", "infra", true), at("production", null, false)];
    expect(usableBeforeApprovalIn("aws-plan", all)).toBe(
      "Environment production (Project infra), Environment staging",
    );
    expect(usableBeforeApprovalIn("aws-plan", [all[2]!])).toBeNull();
  });

  // Kills: a limit matched by the file alone, which says a library in another
  // repository of the same name can have the identity.
  it("says when an identity is limited to this library, or to another", () => {
    const limited = (repository_id: number, project?: string) =>
      ({ name: "ecr-push", project, only_library: { source: FILE, repository_id } }) as CloudIdentity;
    const library = { source: `${FILE}@${"1".repeat(40)}`, repository_id: 100 };
    const use = (...all: CloudIdentity[]) => identityUse("ecr-push", all, library);
    expect(use(limited(100))).toBe("only");
    expect(use(limited(200))).toBe("other");
    expect(use(limited(100), limited(200, "web"))).toBe("some_other");
    expect(use(limited(100), { name: "ecr-push", project: "web" } as CloudIdentity)).toEqual({
      others: "Any Pipeline in Project web",
    });
  });
});
