import { describe, expect, it } from "vitest";
import {
  endpointsShown,
  endpointsWithoutAddress,
  freeAddresses,
  labelError,
  longAddress,
  peopleAuthorizeAgain,
  type AddressFields,
  type EndpointOwner,
} from "./plugin-addresses";

const address = (o: Partial<AddressFields>): AddressFields => ({
  label: "mcp",
  installation_id: "i1",
  installation_name: "mcp",
  endpoint_path: "mcp",
  version: 1,
  people: 0,
  ...o,
});
const plugin = (id: string, endpoints: string[]): EndpointOwner => ({ id, name: `${id}-name`, plugin: "mcp", manifest: { endpoints } });

describe("which endpoints and addresses the pages offer", () => {
  it("a free address can point at every endpoint that no address in use has", () => {
    const addresses = [address({}), address({ label: "old", installation_id: "i2", ended_at: 5 })];
    expect(freeAddresses(addresses).map((a) => a.label)).toEqual(["old"]);
    const choices = endpointsWithoutAddress([plugin("i1", ["mcp", "hooks"]), plugin("i2", ["mcp"]), plugin("i3", [])], addresses);
    expect(choices.map((c) => `${c.installation_id}/${c.endpoint_path}`)).toEqual(["i1/hooks", "i2/mcp"]);
  });

  it("an address whose endpoint an upgrade dropped stays on the plugin's page while it is in use", () => {
    const dropped = address({ endpoint_path: "v1" });
    expect(endpointsShown(plugin("i1", ["v2"]), [dropped])).toEqual([
      { path: "v2", registered: true },
      { path: "v1", registered: false },
    ]);
    expect(endpointsShown(plugin("i1", ["v2"]), [{ ...dropped, ended_at: 9 }])).toHaveLength(1);
  });
});

describe("a new address", () => {
  it("takes the labels the server takes, and none the org has", () => {
    for (const ok of ["mcp", "a", "m-2", "a".repeat(63)]) expect(labelError(ok, [])).toBeNull();
    for (const bad of ["", "MCP", "-mcp", "mcp-", "m_cp", "m/cp", "a".repeat(64)]) expect(labelError(bad, [])).not.toBeNull();
    expect(labelError("mcp", [address({ ended_at: 5 })])).toContain("already");
  });

  it("stands beside the endpoint's long address, on a server under a path too", () => {
    const at = { installation_id: "0a1b", endpoint_path: "mcp" };
    expect(longAddress("https://ci.example/scarab/v1/plugins/acme/", "acme", at)).toBe(
      "https://ci.example/scarab/v1/orgs/acme/plugin-installations/0a1b/endpoints/mcp",
    );
  });
});

it("says how many people a move disconnects", () => {
  expect(peopleAuthorizeAgain(address({ people: 1 }))).toMatch(/^1 person has to authorize again/);
  expect(peopleAuthorizeAgain(address({ people: 12 }))).toMatch(/^12 people have to authorize again/);
  expect(peopleAuthorizeAgain(address({}))).toBe("Nobody was connected through it.");
});
