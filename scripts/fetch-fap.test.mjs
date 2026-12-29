import assert from "node:assert/strict";
import { mkdtempSync, readdirSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";

import { bumpedPin, parseArgs as parseBumpArgs } from "./bump-fap.mjs";
import { fetchTriple, readPin, resolveTargets } from "./fetch-fap.mjs";
import { sha256 } from "./lib/pinned-archive.mjs";

test("the pin ships bun 1.5.0 or newer for the macOS and Linux releases and nothing for Windows", () => {
  const pin = readPin();
  const [major, minor] = pin.bun.tag.replace("bun-v", "").split(".").map(Number);
  assert.ok(major > 1 || (major === 1 && minor >= 5), pin.bun.tag);
  assert.deepEqual(
    resolveTargets(["aarch64-apple-darwin", "x86_64-unknown-linux-gnu", "x86_64-pc-windows-msvc"], pin, () => {}),
    ["aarch64-apple-darwin", "x86_64-unknown-linux-gnu"],
  );
  assert.throws(() => resolveTargets(["x86_64-apple-darwin"], pin), /no pinned bun asset/);
});

test("an archive that does not match the pinned sha256 installs nothing", async () => {
  const dest = mkdtempSync(join(tmpdir(), "ferryx-fap-"));
  try {
    await assert.rejects(
      fetchTriple({ dest, triple: "aarch64-apple-darwin", pin: readPin(), download: async () => Buffer.from("tampered") }),
      /does not match the pinned/,
    );
    assert.deepEqual(readdirSync(dest), []);
  } finally {
    rmSync(dest, { recursive: true, force: true });
  }
});

test("bumping the fap commit records the downloaded archive's sha256 and keeps bun", async () => {
  const pin = readPin();
  const commit = "a".repeat(40);
  const next = await bumpedPin({ pin, fapCommit: commit, download: async () => Buffer.from("source") });
  assert.deepEqual(next.fapDrivers, { ...pin.fapDrivers, commit, sha256: sha256(Buffer.from("source")) });
  assert.deepEqual(next.bun, pin.bun);
  assert.throws(() => parseBumpArgs(["--bun-tag", "bun-v1.4.4"]), /1\.5\.0 or newer/);
});
