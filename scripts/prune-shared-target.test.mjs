import assert from "node:assert/strict";
import test from "node:test";
import { spawn, spawnSync } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, utimesSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const PRUNE = join(dirname(fileURLToPath(import.meta.url)), "lib/prune-shared-target.sh");
const hasFlock = spawnSync("sh", ["-c", "command -v flock"]).status === 0;
const linuxOnly = { skip: !(hasFlock && existsSync("/proc/self")) && "needs flock and /proc" };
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
  const run = ({ freeGb = 500, env = { FERRYX_SHARED_TARGET: root }, wrap = [] } = {}) => {
    writeFileSync(join(bin, "df"), `#!/bin/sh\necho header\necho fs 0 0 ${freeGb * 1048576} 0% /\n`, { mode: 0o755 });
    const base = { ...process.env };
    delete base.FERRYX_SHARED_TARGET;
    delete base.CARGO_TARGET_DIR;
    const [command, ...args] = [...wrap, "sh", PRUNE];
    return spawnSync(command, args, {
      env: { ...base, PATH: `${bin}:${process.env.PATH}`, ...env },
      encoding: "utf8",
    });
  };
  // Recent incremental variants, listed newest first.
  const variants = (...names) => names.map((name, i) => {
    const path = dir(`incremental/${name}`);
    const at = new Date(Date.now() - (i + 1) * 60_000);
    utimesSync(path, at, at);
    return path;
  });
  return { root, bin, lock: join(profile, ".cargo-lock"), paths, run, variants };
}

test("prunes old hash directories and incremental sessions, nothing else", linuxOnly, t => {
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

// The holder is the script's own ancestor, so only the lock can stop it.
test("leaves a profile alone while its cargo lock is held", linuxOnly, t => {
  const { lock, paths, run } = target(t);
  const r = run({ wrap: ["flock", lock] });
  assert.equal(r.status, 0, r.stderr);
  assert.match(r.stderr, /is in use; not pruned/);
  assert.equal(existsSync(paths.oldHash), true);
  assert.equal(existsSync(paths.oldIncremental), true);
});

// cargo drops the lock while `cargo test` runs its test binaries, so a free lock is not proof.
for (const [how, options] of [
  ["CARGO_TARGET_DIR", root => ({ env: { ...process.env, CARGO_TARGET_DIR: root } })],
  ["cwd", root => ({ cwd: join(root, "debug") })],
]) {
  test(`leaves a target alone while another process uses it through its ${how}`, linuxOnly, async t => {
    const { root, paths, run } = target(t);
    const user = spawn("sh", ["-c", "echo up; read _"], { ...options(root), stdio: ["pipe", "pipe", "inherit"] });
    t.after(() => user.kill());
    await new Promise(resolve => user.stdout.once("data", resolve));
    const r = run();
    user.stdin.end();
    assert.equal(r.status, 0, r.stderr);
    assert.ok(r.stderr.includes(`is used by pid ${user.pid}; not pruned`), r.stderr);
    assert.equal(existsSync(paths.oldHash), true);
    assert.equal(existsSync(paths.oldIncremental), true);
  });
}

test("keeps the newest two variants of each crate however recent they are", linuxOnly, t => {
  const { run, variants } = target(t);
  const lib = variants("ferryx_rd-3aaa", "ferryx_rd-3bbb", "ferryx_rd-3ccc", "ferryx_rd-3ddd");
  const dashed = variants("my-cli_tool-1a", "my-cli_tool-1b", "my-cli_tool-1c");
  const other = variants("my-cli-9z");
  const r = run({ freeGb: 30 });
  assert.equal(r.status, 0, r.stderr);
  assert.deepEqual(lib.map(existsSync), [true, true, false, false]);
  assert.deepEqual(dashed.map(existsSync), [true, true, false]);
  assert.deepEqual(other.map(existsSync), [true]);
});

test("keeps only the newest variant below 30 GB free", linuxOnly, t => {
  const { run, variants } = target(t);
  const lib = variants("ferryx_hub-3aaa", "ferryx_hub-3bbb", "ferryx_hub-3ccc");
  const r = run({ freeGb: 29 });
  assert.equal(r.status, 0, r.stderr);
  assert.deepEqual(lib.map(existsSync), [true, false, false]);
});

test("prunes the run's CARGO_TARGET_DIR", linuxOnly, t => {
  const { root, paths, run } = target(t);
  const r = run({ env: { CARGO_TARGET_DIR: root } });
  assert.equal(r.status, 0, r.stderr);
  assert.equal(existsSync(paths.oldIncremental), false);
});

test("does nothing on a host without flock", t => {
  const { root, bin, paths, run } = target(t);
  for (const tool of ["sh", "find", "awk", "ls", "tr", "xargs", "rm", "cat", "readlink"]) {
    const found = spawnSync("sh", ["-c", `command -v ${tool}`], { encoding: "utf8" }).stdout.trim();
    symlinkSync(found, join(bin, tool));
  }
  const r = run({ env: { PATH: bin, FERRYX_SHARED_TARGET: root } });
  assert.equal(r.status, 0, r.stderr);
  assert.equal(existsSync(paths.oldIncremental), true);
  assert.equal(existsSync(paths.oldHash), true);
});

test("the janitor carries the same variant rule", () => {
  const block = path => readFileSync(path, "utf8").match(/^# fx-variants:[\s\S]*?^# fx-variants end$/m)[0];
  assert.equal(block(join(dirname(PRUNE), "../ferryx-disk-janitor.sh")), block(PRUNE));
});

test("leaves a target alone while a process names it relative to its cwd", linuxOnly, async t => {
  const { root, paths, run } = target(t);
  const user = spawn("sh", ["-c", "echo up; read _"], {
    cwd: join(root, "bin"),
    env: { ...process.env, CARGO_TARGET_DIR: ".." },
    stdio: ["pipe", "pipe", "inherit"],
  });
  t.after(() => user.kill());
  await new Promise(resolve => user.stdout.once("data", resolve));
  const r = run();
  user.stdin.end();
  assert.match(r.stderr, /is used by pid/);
  assert.equal(existsSync(paths.oldIncremental), true);
});

test("does not count build scripts of different packages as variants of one crate", linuxOnly, t => {
  const { run, variants } = target(t);
  const scripts = variants("build_script_build-1a", "build_script_build-1b", "build_script_build-1c");
  const r = run({ freeGb: 29 });
  assert.equal(r.status, 0, r.stderr);
  assert.deepEqual(scripts.map(existsSync), [true, true, true]);
});

test("LRU budget pass evicts oldest recent build/<pkg>/<hash> units when target exceeds cap", linuxOnly, t => {
  const { root, run } = target(t);
  const profile = join(root, "debug");
  const payload = "x".repeat(256 * 1024);
  const hashes = ["0000000000000011", "0000000000000022", "0000000000000033", "0000000000000044"];
  const dirs = hashes.map((h, i) => {
    const dir = join(profile, "build", "ferryx_hub", h);
    mkdirSync(dir, { recursive: true });
    writeFileSync(join(dir, "blob"), payload);
    const at = new Date(Date.now() - (hashes.length - i) * 60_000);
    utimesSync(join(dir, "blob"), at, at);
    utimesSync(dir, at, at);
    return dir;
  });
  const r = run({
    freeGb: 500,
    env: {
      FERRYX_SHARED_TARGET: root,
      FERRYX_TARGET_MAX_KB: "600",
      FERRYX_TARGET_LOW_DISK_KB: "0",
    },
  });
  assert.equal(r.status, 0, r.stderr);
  assert.deepEqual(dirs.map(existsSync), [false, false, true, true]);
});
