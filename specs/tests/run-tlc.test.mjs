import { afterAll, beforeAll, expect, spyOn, test } from "bun:test";
import { mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";

import {
  CACHE_DIR,
  ensureArtifact,
  parseJavaMajor,
  runTlc,
  TLA_ARTIFACTS,
} from "../../scripts/run-tlc.mjs";

const RUNNER_SCRIPT = resolve(import.meta.dir, "../../scripts/run-tlc.mjs");
let fixtureRoot;

beforeAll(() => {
  fixtureRoot = mkdtempSync(join(tmpdir(), "ferryx-tlc-gate-"));
});

afterAll(() => {
  if (fixtureRoot) rmSync(fixtureRoot, { recursive: true, force: true });
});

function writeSpec(name, tlaContent, cfgContent) {
  const dir = join(fixtureRoot, name);
  const { mkdirSync } = require("node:fs");
  mkdirSync(dir, { recursive: true });
  const tlaPath = join(dir, `${name}.tla`);
  const cfgPath = join(dir, `${name}.cfg`);
  writeFileSync(tlaPath, tlaContent);
  writeFileSync(cfgPath, cfgContent);
  return { dir, tlaPath, cfgPath };
}

test("parseJavaMajor handles Java 17+, 21, and legacy 1.8 strings", () => {
  expect(parseJavaMajor('openjdk version "17.0.18" 2026-01-20')).toBe(17);
  expect(parseJavaMajor('java version "21.0.2" 2024-01-16 LTS')).toBe(21);
  expect(parseJavaMajor('openjdk version "1.8.0_412"')).toBe(8);
  expect(parseJavaMajor("not a java version")).toBeNull();
});

test("valid minimal spec passes TLC", async () => {
  const { dir, tlaPath, cfgPath } = writeSpec(
    "ValidCounter",
    `---- MODULE ValidCounter ----
EXTENDS Naturals
VARIABLE n
Init == n = 0
Next == n' = IF n < 2 THEN n + 1 ELSE n
Spec == Init /\\ [][Next]_n
BoundOK == n \\in 0..2
====
`,
    `SPECIFICATION Spec
INVARIANT BoundOK
`,
  );

  const result = await runTlc({ tlaPath, configPath: cfgPath, cwd: dir });
  expect(result.exitCode).toBe(0);
  expect(result.stdout).toContain("Model checking completed. No error has been found.");
}, 30_000);

test("planted invariant violation exits non-zero with counterexample trace", async () => {
  const { dir, tlaPath, cfgPath } = writeSpec(
    "BrokenCounter",
    `---- MODULE BrokenCounter ----
EXTENDS Naturals
VARIABLE n
Init == n = 0
Next == n' = n + 1
Spec == Init /\\ [][Next]_n
NeverReachesTwo == n < 2
====
`,
    `SPECIFICATION Spec
INVARIANT NeverReachesTwo
`,
  );

  const result = await runTlc({ tlaPath, configPath: cfgPath, cwd: dir });
  expect(result.exitCode).not.toBe(0);
  const combined = `${result.stdout}\n${result.stderr}`;
  expect(combined).toContain("Invariant NeverReachesTwo is violated.");
  expect(combined).toMatch(/State\s+\d+:/);
  expect(combined).toContain("n = 2");
}, 30_000);

test("CommunityModules Json module is loadable and usable inside TLC", async () => {
  const tracePath = join(fixtureRoot, "smoke.ndjson");
  writeFileSync(
    tracePath,
    '{"event":"ping","step":1}\n{"event":"pong","step":2}\n',
  );
  const { dir, tlaPath, cfgPath } = writeSpec(
    "JsonSmoke",
    `---- MODULE JsonSmoke ----
EXTENDS Naturals, Sequences, Json
Trace == ndJsonDeserialize("${tracePath.replaceAll("\\", "\\\\")}")
VARIABLE idx
Init == idx = 1
Next == idx' = IF idx < Len(Trace) THEN idx + 1 ELSE idx
Spec == Init /\\ [][Next]_idx
JsonLoaded ==
  /\\ Len(Trace) = 2
  /\\ Trace[1].event = "ping"
  /\\ Trace[2].event = "pong"
  /\\ ToJson(idx) \\in {"1", "2"}
====
`,
    `SPECIFICATION Spec
INVARIANT JsonLoaded
`,
  );

  const result = await runTlc({ tlaPath, configPath: cfgPath, cwd: dir });
  expect(result.exitCode).toBe(0);
  expect(result.stdout).toContain("Model checking completed. No error has been found.");
}, 30_000);

test("corrupted cached jar is rejected when refetch is disabled and re-fetched when enabled", async () => {
  const badCache = join(fixtureRoot, "corrupted-cache");
  const { mkdirSync } = require("node:fs");
  mkdirSync(badCache, { recursive: true });
  const jarPath = join(badCache, TLA_ARTIFACTS.tla2tools.fileName);
  writeFileSync(jarPath, "corrupted-jar-bytes");

  await expect(
    ensureArtifact(TLA_ARTIFACTS.tla2tools, { cacheDir: badCache, allowRefetch: false }),
  ).rejects.toThrow("SHA-256 mismatch");

  // Re-fetch recovers using the verified real cached bytes from CACHE_DIR via stubbed fetch.
  const validBytes = readFileSync(join(CACHE_DIR, TLA_ARTIFACTS.tla2tools.fileName));
  const recovered = await ensureArtifact(TLA_ARTIFACTS.tla2tools, {
    cacheDir: badCache,
    allowRefetch: true,
    fetchImpl: async () => new Response(validBytes, { status: 200 }),
  });
  expect(recovered.status).toBe("downloaded");
  expect(recovered.sha256).toBe(TLA_ARTIFACTS.tla2tools.sha256);
});

test("a source without the pinned bytes is passed over, and only those bytes are accepted", async () => {
  const cacheDir = join(fixtureRoot, "sources-cache");
  const pinned = "pinned-jar-bytes";
  const artifact = {
    fileName: "tool.jar",
    urls: ["https://example.test/missing", "https://example.test/rebuilt", "https://example.test/pinned"],
    sha256: new Bun.CryptoHasher("sha256").update(pinned).digest("hex"),
  };
  const fetchImpl = async (url) => {
    if (url.endsWith("/missing")) return new Response("", { status: 404 });
    return new Response(url.endsWith("/pinned") ? pinned : "rebuilt-jar-bytes");
  };

  await expect(
    ensureArtifact({ ...artifact, urls: artifact.urls.slice(0, 2) }, { cacheDir, fetchImpl }),
  ).rejects.toThrow("SHA-256 mismatch");
  expect(readdirSync(cacheDir)).toEqual([]);

  const warn = spyOn(console, "warn").mockImplementation(() => {});
  let warnings;
  let fetched;
  try {
    fetched = await ensureArtifact(artifact, { cacheDir, fetchImpl });
    warnings = warn.mock.calls.flat().join("\n");
  } finally {
    warn.mockRestore();
  }
  for (const url of artifact.urls) expect(warnings).toContain(url);
  expect(fetched.status).toBe("downloaded");
  expect(readFileSync(fetched.path, "utf8")).toBe(pinned);
});

test("malformed inputs fail non-zero without misleading success output", async () => {
  // Missing spec via CLI
  const missingProc = Bun.spawnSync(["bun", RUNNER_SCRIPT, "--spec", "does-not-exist-spec"], {
    stdout: "pipe",
    stderr: "pipe",
  });
  expect(missingProc.exitCode).not.toBe(0);
  expect(missingProc.stderr.toString()).toContain("not found");

  // Malformed NDJSON via CLI
  const { tlaPath } = writeSpec(
    "TraceTarget",
    `---- MODULE TraceTarget ----
VARIABLE x
Init == x = 0
Next == UNCHANGED x
Spec == Init /\\ [][Next]_x
====
`,
    `SPECIFICATION Spec\n`,
  );
  const badNdjson = join(fixtureRoot, "bad.ndjson");
  writeFileSync(badNdjson, '{"step":1}\n{not valid json\n');
  const traceProc = Bun.spawnSync(["bun", RUNNER_SCRIPT, "--trace", tlaPath, badNdjson], {
    stdout: "pipe",
    stderr: "pipe",
  });
  expect(traceProc.exitCode).not.toBe(0);
  expect(traceProc.stderr.toString()).toContain("invalid JSON");

  // Syntax error in TLA+ module
  const brokenSyntax = writeSpec(
    "SyntaxErrorSpec",
    `---- MODULE SyntaxErrorSpec ----
Init == x = @@@
====
`,
    `INIT Init\n`,
  );
  const syntaxRes = await runTlc({
    tlaPath: brokenSyntax.tlaPath,
    configPath: brokenSyntax.cfgPath,
    cwd: brokenSyntax.dir,
  });
  expect(syntaxRes.exitCode).not.toBe(0);
}, 30_000);
