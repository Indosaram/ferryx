import assert from "node:assert/strict";
import { existsSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";

import { pruneOthers, sha256, verifyBunArchive } from "./lib/pinned-archive.mjs";

test("bun zip: must match both the pin and the release SHASUMS256.txt", () => {
  const triple = "x86_64-unknown-linux-gnu";
  const archive = Buffer.from("bun zip");
  const digest = sha256(archive);
  const pin = { bun: { tag: "bun-v1.5.0", assets: { [triple]: { name: "bun-linux-x64.zip", sha256: digest } } } };
  const good = `${digest}  bun-linux-x64.zip\n`;
  assert.deepEqual(verifyBunArchive({ archive, shasums: good, pin, triple }), { sha256: digest });
  assert.throws(
    () => verifyBunArchive({ archive: Buffer.from("other"), shasums: good, pin, triple }),
    /does not match the pinned/,
  );
  assert.throws(
    () => verifyBunArchive({ archive, shasums: `${"1".repeat(64)}  bun-linux-x64.zip\n`, pin, triple }),
    /SHASUMS256.txt lists/,
  );
  assert.throws(() => verifyBunArchive({ archive, shasums: "", pin, triple }), /missing from/);
});

test("pruneOthers keeps the requested triples and dotfiles", () => {
  const dir = mkdtempSync(join(tmpdir(), "pinned-archive-prune-"));
  try {
    for (const name of ["aarch64-apple-darwin", "x86_64-unknown-linux-gnu"]) mkdirSync(join(dir, name));
    writeFileSync(join(dir, ".gitkeep"), "");
    assert.deepEqual(pruneOthers(dir, ["x86_64-unknown-linux-gnu"]), ["aarch64-apple-darwin"]);
    assert.ok(existsSync(join(dir, ".gitkeep")));
    assert.ok(existsSync(join(dir, "x86_64-unknown-linux-gnu")));
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});
