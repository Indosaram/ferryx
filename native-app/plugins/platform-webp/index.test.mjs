import { expect, test } from "bun:test";
import plugin from "./index.js";

test("the build leaves Fresco's WebP decoder out", async () => {
  const config = plugin({ name: "x", slug: "x", android: {} });
  const modResults = [{ type: "property", key: "expo.webp.enabled", value: "true" }];
  const result = await config.mods.android.gradleProperties({ ...config, modResults, modRequest: {} });
  expect(result.modResults).toEqual([{ type: "property", key: "expo.webp.enabled", value: "false" }]);
});
