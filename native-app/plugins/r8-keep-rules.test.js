import { describe, expect, test } from "bun:test";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

import config from "../app.config.ts";
import withR8KeepRules, { applyR8KeepRules, R8_KEEP_RULES } from "./r8-keep-rules.ts";

describe("r8-keep-rules plugin", () => {
  test("is registered in app.config.ts", () => {
    expect(config().plugins).toContain("./plugins/r8-keep-rules");
  });

  test("appends all reflection constructor keep rules idempotently", () => {
    const initial = "# existing\n-keep class com.example.Foo\n";
    const once = applyR8KeepRules(initial);
    expect(once).toContain("-keep class * extends androidx.room.RoomDatabase { <init>(); }");
    expect(once).toContain("-keep class * implements androidx.startup.Initializer { <init>(); }");
    expect(once).toContain("-keep class * extends androidx.work.ListenableWorker { <init>(...); }");
    expect(once).toContain("-keep class * implements com.google.firebase.components.ComponentRegistrar { <init>(); }");
    expect(applyR8KeepRules(once)).toBe(once);
  });

  test("writes keep rules into android/app/proguard-rules.pro", async () => {
    const root = mkdtempSync(join(tmpdir(), "r8-keep-rules-"));
    try {
      const appDir = join(root, "app");
      mkdirSync(appDir, { recursive: true });
      const proguardFile = join(appDir, "proguard-rules.pro");
      writeFileSync(proguardFile, "# default\n", "utf8");

      const modded = withR8KeepRules({ name: "Ferryx", slug: "ferryx" });
      await modded.mods.android.dangerous({
        name: "Ferryx",
        slug: "ferryx",
        modRequest: { platformProjectRoot: root },
        modResults: undefined,
      });

      const written = readFileSync(proguardFile, "utf8");
      expect(written).toBe(`# default\n\n${R8_KEEP_RULES}\n`);
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  });
});
