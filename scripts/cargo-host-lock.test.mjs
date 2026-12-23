import { afterEach, beforeEach, test } from "node:test";
import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { once } from "node:events";
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, symlinkSync, unlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createInterface } from "node:readline";
import { fileURLToPath } from "node:url";

const SOURCE = fileURLToPath(new URL("./lib/cargo-host-lock.pl", import.meta.url));
const skip = process.platform === "win32";
let home, cargo, lock, repo, other, children;

beforeEach(() => {
  if (skip) return;
  home = realpathSync(mkdtempSync(join(tmpdir(), "ferryx-build-lock-")));
  children = [];
  cargo = join(home, ".cargo/bin/cargo");
  lock = join(home, ".local/bin/ferryx-build-lock");
  repo = join(home, "ferryx");
  other = join(home, "other");
  for (const dir of [join(home, ".cargo/bin"), join(repo, "src-tauri"), join(repo, "crates/ferryx-rd"), other]) {
    mkdirSync(dir, { recursive: true });
  }
  // Stands in for rustup: says what it was asked to run and, for "test", stays until stdin closes.
  const rustup = join(home, ".cargo/bin/rustup");
  writeFileSync(rustup, '#!/bin/sh\necho "RAN $$ $*"\ncase " $* " in *" test "*) read -r _;; *" nested "*) exec "$HOME/.cargo/bin/cargo" build;; esac\nexit 7\n');
  chmodSync(rustup, 0o755);
  symlinkSync("rustup", cargo);
  const installed = spawnSync("perl", [SOURCE, "install"], { env: env(), encoding: "utf8" });
  assert.equal(installed.status, 0, installed.stderr);
});

afterEach(() => {
  if (skip) return;
  for (const child of children) child.kill("SIGKILL");
  rmSync(home, { recursive: true, force: true });
});

const env = (wait = "0") => ({ ...process.env, HOME: home, FERRYX_BUILD_LOCK_WAIT: wait });
const run = (args, cwd = repo) => spawnSync(cargo, args, { cwd, env: env(), encoding: "utf8", input: "" });
const status = () => spawnSync(lock, ["status"], { env: env(), encoding: "utf8" }).stdout;

/** A running fake build; resolves once it has printed its first line. */
async function build(wait) {
  const child = spawn(cargo, ["test"], { cwd: repo, env: env(wait) });
  children.push(child);
  const [line] = await once(createInterface({ input: child.stdout }), "line", { signal: AbortSignal.timeout(20_000) });
  return { child, line };
}

test("a second build of any Ferryx checkout is refused while one runs, and the owner is the cargo process", { skip }, async () => {
  const { child, line } = await build();
  assert.equal(line, `RAN ${child.pid} test`, "the lock execs cargo, keeping its pid");
  assert.match(status(), new RegExp(`^${child.pid} `));
  for (const args of [["build"], ["+1.100.1", "check"], ["tauri", "build"], ["--config", "a=1", "clippy"]]) {
    const refused = run(args);
    assert.equal(refused.status, 75, args.join(" "));
    assert.equal(refused.stdout, "");
    assert.match(refused.stderr, new RegExp(`pid ${child.pid}: `));
  }
  assert.equal(run(["build", "--manifest-path", join(repo, "src-tauri/Cargo.toml")], other).status, 75);
  child.stdin.end();
  assert.deepEqual(await once(child, "exit"), [7, null], "cargo's own exit code comes back");
  assert.equal(status(), "free\n");
  assert.equal(run(["build"]).status, 7);
});

test("commands that compile nothing and other projects never wait", { skip }, async () => {
  await build();
  for (const args of [[], ["--version"], ["fmt", "--all"], ["metadata"], ["tauri", "--version"], ["build", "--help"]]) {
    assert.equal(run(args).status, 7, args.join(" "));
  }
  assert.equal(run(["build"], other).status, 7);
});

test("a killed build leaves nothing to clean up, and a reused pid is not its owner", { skip }, async () => {
  const { child } = await build();
  child.kill("SIGKILL");
  await once(child, "exit");
  assert.equal(run(["build"]).status, 7);
  writeFileSync(join(home, ".cache/ferryx-build-lock/owner"), `${process.pid} Thu Jan  1 00:00:00 1970\n`);
  assert.equal(run(["build"]).status, 7);
});

test("a waiting build starts once the running one ends", { skip }, async () => {
  const { child } = await build();
  const waiter = spawn(cargo, ["build"], { cwd: repo, env: env("60") });
  children.push(waiter);
  const [notice] = await once(createInterface({ input: waiter.stderr }), "line", { signal: AbortSignal.timeout(20_000) });
  assert.match(notice, /waiting for another Ferryx build/);
  const exit = once(waiter, "exit", { signal: AbortSignal.timeout(20_000) });
  child.stdin.end();
  assert.deepEqual(await exit, [7, null]);
});

test("a shell that holds the lock keeps it between its cargo calls, and cargo inside cargo passes", { skip }, async () => {
  const script = `"${lock}" hold $$ && "${cargo}" build; "${cargo}" nested; echo HELD; read -r _`;
  const holder = spawn("bash", ["-c", script], { cwd: repo, env: env() });
  children.push(holder);
  const lines = [];
  for await (const line of createInterface({ input: holder.stdout })) {
    lines.push(line.replace(/ \d+/, ""));
    if (line === "HELD") break;
  }
  assert.deepEqual(lines, ["RAN build", "RAN nested", "RAN build", "HELD"]);
  assert.equal(run(["build"]).status, 75);
});

test("install puts the lock back after rustup relinks cargo, and leaves a foreign cargo alone", { skip }, () => {
  const install = () => spawnSync("perl", [SOURCE, "install"], { env: env(), encoding: "utf8" });
  unlinkSync(cargo);
  symlinkSync("rustup", cargo);
  assert.equal(install().status, 0);
  assert.equal(install().status, 0, "installing twice is fine");
  assert.equal(realpathSync(cargo), lock);
  unlinkSync(cargo);
  writeFileSync(cargo, "mine");
  assert.equal(install().status, 75);
  assert.equal(readFileSync(cargo, "utf8"), "mine");
  assert.ok(existsSync(lock));
});
