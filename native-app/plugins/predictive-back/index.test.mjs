import { expect, test } from "bun:test";
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import plugin from "./index.js";

const { useFlag, writeFlag } = plugin;

test("predictive back is on from Android 16 only, where React Native handles the back button", () => {
  const manifest = useFlag({ manifest: { application: [{ $: { "android:name": ".MainApplication", "android:enableOnBackInvokedCallback": "true" } }] } });
  expect(manifest.manifest.application[0].$["android:enableOnBackInvokedCallback"]).toBe("@bool/ferryx_predictive_back");

  const resources = mkdtempSync(path.join(tmpdir(), "predictive-back-"));
  writeFlag(resources);
  const value = folder => readFileSync(path.join(resources, folder, "ferryx_predictive_back.xml"), "utf8").match(/>(true|false)</)[1];
  expect([value("values"), value("values-v36")]).toEqual(["false", "true"]);
  rmSync(resources, { recursive: true });
});

test("an app without predictive back is left alone", () => {
  expect(plugin({ name: "x", slug: "x", android: {} }).mods).toBeUndefined();
});
