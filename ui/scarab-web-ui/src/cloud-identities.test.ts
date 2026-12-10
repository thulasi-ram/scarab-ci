import { describe, expect, it } from "vitest";
import { mayChange, nameError, pageScopes, settingError, settingRules } from "./cloud-identities";

describe("settingRules", () => {
  // The lines the server's install review shows for a step_credential
  // registration: settings, then exchange requests and environment variables.
  const lines = [
    'setting profile_arn matches "arn:aws:rolesanywhere:[a-z0-9-]+:[0-9]{12}:profile/[0-9a-f-]{36}"',
    'setting session_name (optional) matches "[A-Za-z0-9_=,.@-]{2,64}"',
    "exchange create-session: POST /sessions on connection rolesanywhere; body \"profileArn\" = setting profile_arn",
    "env AWS_CONTAINER_CREDENTIALS_FULL_URI = the credential server's address",
  ];

  it("reads each setting with its pattern and leaves the other lines out", () => {
    expect(settingRules(lines)).toEqual([
      {
        name: "profile_arn",
        optional: false,
        pattern: "arn:aws:rolesanywhere:[a-z0-9-]+:[0-9]{12}:profile/[0-9a-f-]{36}",
      },
      { name: "session_name", optional: true, pattern: "[A-Za-z0-9_=,.@-]{2,64}" },
    ]);
  });

  it("matches a value whole, as the server anchors the pattern", () => {
    const [profile, session] = settingRules(lines);
    expect(
      settingError(profile!, "arn:aws:rolesanywhere:eu-west-1:123456789012:profile/0b1c2d3e-4f50-6172-8394-a5b6c7d8e9f0"),
    ).toBeNull();
    expect(settingError(profile!, "x arn:aws:rolesanywhere:eu-west-1:123456789012:profile/0b1c2d3e-4f50-6172-8394-a5b6c7d8e9f0")).toMatch(
      /does not match/i,
    );
    expect(settingError(profile!, "")).toBe("Required.");
    expect(settingError(session!, "")).toBeNull();
  });

  it("leaves a pattern JavaScript cannot compile to the server", () => {
    expect(settingError({ name: "x", optional: false, pattern: "(?P<n>a)" }, "b")).toBeNull();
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

  it("asks the Org page for the whole org, a repository for each of its scopes", () => {
    expect(pageScopes(undefined, ["production"])).toEqual([{}]);
    expect(pageScopes("scarab", ["production", "qa"])).toEqual([
      { project: "scarab" },
      { project: "scarab", environment: "production" },
      { project: "scarab", environment: "qa" },
    ]);
  });

  it("leaves an identity in an Environment to an org admin", () => {
    expect(mayChange({ environment: null }, false)).toBe(true);
    expect(mayChange({ environment: "production" }, false)).toBe(false);
    expect(mayChange({ environment: "production" }, true)).toBe(true);
  });
});
