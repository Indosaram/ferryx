import { describe, expect, test } from "bun:test";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { execFileSync } from "node:child_process";
import { scanArtifact, scanBuildOutputs, SECRET_PREFIX } from "./check-release-secrets.mjs";

describe("release client secret scan", () => {
  test("scans every APK and AAB under the build outputs", () => {
    const root = mkdtempSync(path.join(tmpdir(), "ferryx-scan-test-"));
    try {
      const outputs = path.join(root, "outputs");
      mkdirSync(path.join(outputs, "apk"), { recursive: true });
      mkdirSync(path.join(outputs, "bundle"), { recursive: true });
      writeFileSync(path.join(root, "classes.dex"), `${SECRET_PREFIX}x`);
      const apk = path.join(outputs, "apk", "app.apk");
      const aab = path.join(outputs, "bundle", "app.aab");
      for (const artifact of [apk, aab]) execFileSync("zip", ["-q", artifact, "classes.dex"], { cwd: root });
      expect(scanBuildOutputs(outputs).map(({ hits }) => hits)).toEqual([["classes.dex"], ["classes.dex"]]);
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  });

  test("finds a secret in a nested binary and passes a clean tree", () => {
    const root = mkdtempSync(path.join(tmpdir(), "ferryx-scan-test-"));
    try {
      mkdirSync(path.join(root, "lib"));
      const library = path.join(root, "lib", "app.so");
      writeFileSync(library, Buffer.from([0, 1, 2]));
      expect(scanArtifact(root)).toEqual([]);
      writeFileSync(library, Buffer.concat([Buffer.from([0]), Buffer.from(`${SECRET_PREFIX}x`)]));
      expect(scanArtifact(root)).toEqual([library]);
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  });
});
