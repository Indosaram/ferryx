import { expect, test } from "bun:test";
import { existsSync, readdirSync, readFileSync } from "node:fs";
import path from "node:path";
import plugin from "./index.js";

const notify = path.join(import.meta.dirname, "../../targets/notify");

test("the released app wakes for silent pushes and names its keychain prefix", () => {
  const plist = plugin.addPush({ UIBackgroundModes: ["fetch", "remote-notification"], CFBundleName: "Ferryx" });
  expect(plist).toEqual({ CFBundleName: "Ferryx", FerryxAppIdentifierPrefix: "$(AppIdentifierPrefix)", UIBackgroundModes: ["fetch", "remote-notification"] });
  expect(plugin.addPush({}).UIBackgroundModes).toEqual(["remote-notification"]);
});

test("the development app, which has no push capability, stays as it is", () => {
  const config = { name: "Ferryx Next", slug: "ferryx", ios: { bundleIdentifier: "com.ferryx.mobile.next" } };
  expect(plugin(config)).toEqual({ name: "Ferryx Next", slug: "ferryx", ios: { bundleIdentifier: "com.ferryx.mobile.next" } });
});

test("the notify extension finds the same keychain group and every source it is made of", () => {
  expect(readFileSync(path.join(notify, "Info.plist"), "utf8")).toMatch(/<key>FerryxAppIdentifierPrefix<\/key>\s*<string>\$\(AppIdentifierPrefix\)<\/string>/);
  const sources = readdirSync(notify).filter((file) => file.endsWith(".swift"));
  expect(sources.sort()).toEqual(["NotificationService.swift", "NotifyMailHandler.swift", "PushStore.swift", "SealedPush.swift"]);
  // Two are links to files the app shares; a link that leads nowhere would only fail in Xcode.
  for (const file of sources) expect(existsSync(path.join(notify, file))).toBe(true);
});
