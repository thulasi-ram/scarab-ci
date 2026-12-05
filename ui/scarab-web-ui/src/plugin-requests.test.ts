import { describe, expect, it } from "vitest";
import contract from "./fixtures/plugin-requests.json";
import {
  toInstallBody,
  toLinkBody,
  toManifestFetchBody,
  toUpgradeBody,
  toUpgradeFetchBody,
  type InstallForm,
  type ReviewedUpgrade,
} from "./plugins";

// The server suite posts these same bodies (plugin/install/contract.rs) and
// checks the answer and whether a passkey is asked: a change to what the
// plugin pages send fails one side or the other.
describe("the plugin pages' request bodies", () => {
  it("the install dialog reads the manifest with the body the server is tested with", () => {
    const built = toManifestFetchBody(contract.install.fetch.form);
    expect(built.error).toBeUndefined();
    expect(built.body).toStrictEqual(contract.install.fetch.body);
  });

  for (const c of contract.upgrades) {
    it(`the upgrade dialog reads the ${c.name} manifest with the body the server is tested with`, () => {
      const built = toUpgradeFetchBody(c.fetch.form, contract.install.reviewed.source);
      expect(built.error).toBeUndefined();
      expect(built.body).toStrictEqual(c.fetch.body);
    });
  }

  it("the install dialog sends the body the server is tested with", () => {
    const c = contract.install;
    const built = toInstallBody(c.form as InstallForm, c.reviewed, { taken: [] });
    expect(built.error).toBeUndefined();
    expect(built.body).toStrictEqual(c.body);
  });

  for (const c of contract.upgrades) {
    it(`the upgrade dialog sends the ${c.name} body the server is tested with`, () => {
      const built = toUpgradeBody(c.image, c.reviewed as ReviewedUpgrade);
      expect(built.error).toBeUndefined();
      expect(built.body).toStrictEqual(c.body);
    });
  }

  for (const c of contract.links) {
    it(`a link slot's form sends the ${c.name} body the server is tested with`, () => {
      const built = toLinkBody(c.input);
      expect(built.error).toBeUndefined();
      expect(built.body).toStrictEqual(c.body);
    });
  }

  it("each reviewed hash names one of the fixture's manifests", () => {
    const hashes = contract.manifests.map((m) => m.manifest_sha256);
    expect(hashes).toContain(contract.install.reviewed.manifest_sha256);
    for (const c of contract.upgrades) expect(hashes).toContain(c.reviewed.manifest_sha256);
  });
});
