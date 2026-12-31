import { describe, expect, test } from "bun:test";
import { existsSync } from "node:fs";
import path from "node:path";
import plugin from "./index.js";

const root = path.join(import.meta.dir, "../..");
const { EXTENSIONS, entitlementsOf, logAppGroup } = plugin;

describe("extension targets", () => {
  test("are the three bundle ids of the plan, each with its sources and Info.plist", () => {
    expect(EXTENSIONS.map(extension => extension.bundleId)).toEqual([
      "com.ferryx.mobile.notify",
      "com.ferryx.mobile.share",
      "com.ferryx.mobile.activity",
    ]);
    for (const { directory } of EXTENSIONS) expect(existsSync(path.join(root, "targets", directory, "Info.plist"))).toBe(true);
  });

  test("take the app group and their keychain group, and no push", () => {
    expect(EXTENSIONS.map(entitlementsOf)).toEqual(
      ["com.ferryx.mobile.push-seal", "com.ferryx.mobile", "com.ferryx.mobile"].map(group => ({
        "com.apple.security.application-groups": ["group.com.ferryx.mobile"],
        "keychain-access-groups": [`$(AppIdentifierPrefix)${group}`],
      })),
    );
  });
});

describe("plugin", () => {
  test("leaves the development app without entitlements or targets", () => {
    const config = plugin({ name: "x", slug: "x", ios: { bundleIdentifier: "com.ferryx.mobile.next" } });
    expect(Object.keys(config.mods.ios)).toEqual(["podfileProperties"]);
  });

  test("patches the app delegate once and fails when the launch method is gone", () => {
    const source = "  func application(\n    didFinishLaunchingWithOptions launchOptions: [K: Any]? = nil\n  ) -> Bool {\n  }\n";
    const patched = logAppGroup(source);
    expect(patched).toContain("ferryx-app-group");
    expect(logAppGroup(patched)).toBe(patched);
    expect(() => logAppGroup("class AppDelegate {}")).toThrow("didFinishLaunchingWithOptions");
  });
});
