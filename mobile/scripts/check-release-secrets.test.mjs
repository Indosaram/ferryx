import { describe, expect, test } from "bun:test";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { scanArtifact, SECRET_PREFIX } from "./check-release-secrets.mjs";

describe("release client secret scan", () => {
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
