import assert from "node:assert/strict";
import test from "node:test";
import { spawn, spawnSync } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, rmSync, utimesSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const PRUNE = join(dirname(fileURLToPath(import.meta.url)), "lib/prune-shared-target.sh");
const hasFlock = spawnSync("sh", ["-c", "command -v flock"]).status === 0;
const OLD = new Date(Date.now() - 72 * 3600 * 1000);

function target(t) {
  const root = mkdtempSync(join(tmpdir(), "fx-prune-"));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const profile = join(root, "debug");
  const dir = (rel, old) => {
    const path = join(profile, rel);
    mkdirSync(path, { recursive: true });
    writeFileSync(join(path, "artifact"), "x");
    if (old) utimesSync(path, OLD, OLD);
    return path;
  };
  const paths = {
    oldHash: dir("build/ferryx/0123456789abcdef", true),
    freshHash: dir("build/ferryx/fedcba9876543210", false),
    legacyOut: dir("build/ring-0123456789abcdef/out", true),
    oldIncremental: dir("incremental/ferryx_lib-1abc", true),
    freshIncremental: dir("incremental/ferryx_lib-2def", false),
  };
  const depsDir = join(profile, "deps");
  mkdirSync(depsDir, { recursive: true });
  paths.oldDep = join(depsDir, "ferryx_lib-0123456789abcdef");
  paths.freshDep = join(depsDir, "ferryx_lib-fedcba9876543210");
  writeFileSync(paths.oldDep, "old");
  utimesSync(paths.oldDep, OLD, OLD);
  writeFileSync(paths.freshDep, "fresh");
  writeFileSync(join(profile, ".cargo-lock"), "");
  const bin = join(root, "bin");
  mkdirSync(bin);
  const run = ({ cargoRunning = false } = {}) => {
    writeFileSync(join(bin, "pgrep"), `#!/bin/sh\nexit ${cargoRunning ? 0 : 1}\n`, { mode: 0o755 });
    return spawnSync("sh", [PRUNE], {
      env: { ...process.env, PATH: `${bin}:${process.env.PATH}`, FERRYX_SHARED_TARGET: root },
      encoding: "utf8",
    });
  };
  return { lock: join(profile, ".cargo-lock"), paths, run };
}

test("prunes old hash directories and incremental sessions, nothing else", { skip: !hasFlock && "no flock" }, t => {
  const { paths, run } = target(t);
  const r = run();
  assert.equal(r.status, 0, r.stderr);
  assert.equal(existsSync(paths.oldHash), false);
  assert.equal(existsSync(paths.oldIncremental), false);
  assert.equal(existsSync(paths.oldDep), false);
  assert.equal(existsSync(paths.freshHash), true);
  assert.equal(existsSync(paths.freshIncremental), true);
  assert.equal(existsSync(paths.freshDep), true);
  assert.equal(existsSync(paths.legacyOut), true, "an older layout's build-script output is never matched");
});

test("leaves a profile alone while a build holds its cargo lock", { skip: !hasFlock && "no flock" }, async t => {
  const { lock, paths, run } = target(t);
  const holder = spawn("flock", [lock, "sh", "-c", "echo held; read _"], { stdio: ["pipe", "pipe", "inherit"] });
  t.after(() => holder.kill());
  await new Promise(resolve => holder.stdout.once("data", resolve));
  const r = run();
  holder.stdin.end();
  assert.equal(r.status, 0, r.stderr);
  assert.match(r.stderr, /is in use; not pruned/);
  assert.equal(existsSync(paths.oldHash), true);
  assert.equal(existsSync(paths.oldIncremental), true);
});

// cargo drops the lock while `cargo test` runs its test binaries, so a free lock is not proof.
test("leaves the target alone while any cargo process runs", { skip: !hasFlock && "no flock" }, t => {
  const { paths, run } = target(t);
  const r = run({ cargoRunning: true });
  assert.equal(r.status, 0, r.stderr);
  assert.match(r.stderr, /cargo is running on this host/);
  assert.equal(existsSync(paths.oldHash), true);
  assert.equal(existsSync(paths.oldIncremental), true);
});
