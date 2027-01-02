import { expect, test } from "bun:test";
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { hostEnv, hostScript } from "./fleet.mjs";
import { balance, chunk, KEEPER_BIN_TARGETS, lastStarted, merge, parseList, parseRun, RELAY_BIN_TARGETS, runNames, runPool, shardOf, suiteMatchesOs, UNIT_SECONDS, unitsOf, unitTests, withIsolatedTemp } from "./shard.mjs";

const tests = Array.from({ length: 23 }, (_, i) => `m::t${i}`).sort();
const result = (index, over = {}) => {
  const mine = shardOf(tests, 4, index);
  return { index, shards: 4, commit: "c", listSha: "l", total: tests.length, machine: "x", tests: mine, passed: mine.length, ignored: 0, failed: [], complete: true, ...over };
};
const all = () => [0, 1, 2, 3].map(i => result(i));

test("shards cover every test once and chunks keep the order", () => {
  expect([0, 1, 2, 3].flatMap(i => shardOf(tests, 4, i)).sort()).toEqual(tests);
  const parts = chunk(tests, 20);
  expect(parts.length).toBeGreaterThan(1);
  expect(parts.flat()).toEqual(tests);
});

test("a split suite runs every test once, with its slowest parts on different machines", () => {
  const units = unitsOf(["a", "relay_two_node", "z"]);
  const names = Array.from({ length: 13 }, (_, i) => `relay_two_node::t${i}`).sort();
  const parts = units.filter(u => u.startsWith("relay_two_node/"));
  expect(parts.flatMap(u => unitTests(u, names)).sort()).toEqual(names);
  expect(unitTests("a", ["a::x"])).toEqual(["a::x"]);
  const slices = Array.from({ length: 8 }, (_, i) => balance(units, 8, i));
  expect(slices.flat().sort()).toEqual(units.toSorted());
  const heavy = parts.toSorted((a, b) => (UNIT_SECONDS[b] ?? 0) - (UNIT_SECONDS[a] ?? 0)).slice(0, 5);
  expect(heavy.length).toBe(5);
  for (const s of slices) expect(s.filter(u => heavy.includes(u)).length).toBeLessThan(2);
});

test("the list drops benchmarks and the GPU suite", () => {
  expect(parseList("b::two: test\r\na::one: test\nx: bench\nnative_terminal::renderer::g: test\n")).toEqual(["a::one", "b::two"]);
});

test("an isolated temp root leaves room for unix sockets below it on a hosted runner", async () => {
  const base = mkdtempSync(join(tmpdir(), "shard-temp-"));
  try {
    const root = await withIsolatedTemp({ TMPDIR: base }, async env => {
      expect(existsSync(env.FERRYX_RUNTIME_DIR)).toBe(true);
      return env.TMPDIR;
    });
    expect(existsSync(root)).toBe(false);
    // daemon_duplicate_prevention's control socket, which the suite's name in the root made too long.
    const socket = join("/Users/runner/work/_temp/fleet-tmp", root.slice(base.length), "fx-dup-XXXXXX/run/control.sock");
    expect(Buffer.byteLength(socket)).toBeLessThan(104);
  } finally {
    rmSync(base, { recursive: true, force: true });
  }
});

test("relay integration targets request the split ferryx-relay binary", () => {
  for (const name of ["relay_two_node", "relay_node_processes", "relay_mixed_versions", "relay_resume_matrix"]) {
    expect(RELAY_BIN_TARGETS.has(name)).toBe(true);
  }
  expect(RELAY_BIN_TARGETS.has("backend_hardening")).toBe(false);
  expect(KEEPER_BIN_TARGETS.has("daemon_crash_supervisor_real_keeper_acceptance")).toBe(true);
  expect(KEEPER_BIN_TARGETS.has("keeper_adopt_real_launchd")).toBe(true);
  expect(KEEPER_BIN_TARGETS.has("relay_two_node")).toBe(false);
});

test("a run is complete only when the summary accounts for every test", () => {
  const text = "noise\nfailures:\n\n---- a::b stdout ----\nboom\n\nfailures:\n    a::b\n\ntest result: FAILED. 2 passed; 1 failed; 1 ignored; 0 measured; 9 filtered out; finished in 1s\n";
  expect(parseRun(text, 4)).toEqual({ complete: true, passed: 2, ignored: 1, failed: ["a::b"] });
  expect(parseRun(text, 5).complete).toBe(false);
  expect(parseRun("test a::b ... ", 1).complete).toBe(false);
});

test("merge passes only a full, agreeing, green set", () => {
  expect(merge(all(), 4).problems).toEqual([]);
  expect(merge(all().slice(1), 4).problems).toContain("shard 0 has no result");
  expect(merge([...all(), result(2)], 4).problems).toContain("shard 2 was reported twice");
  expect(merge([...all().slice(1), result(0, { listSha: "other" })], 4).problems).toContain("machines disagree on listSha: l, other");
  expect(merge([...all().slice(1), result(0, { complete: false })], 4).problems.length).toBe(1);
  expect(merge([...all().slice(1), result(0, { failed: ["m::t0"] })], 4).problems.length).toBe(1);
});

test("a process that died is blamed on the test it was running", () => {
  expect(lastStarted("test a::one ... ok\ntest fake::x ... ok\ntest a::two ... half a line", ["a::one", "a::two", "a::three"])).toBe("a::two");
  expect(lastStarted("no output", ["a::one"])).toBeUndefined();
});

// A stand-in for a libtest binary run with one thread: each test takes 0.6 s, "silent" never ends.
// Elapsed time is what is under test here.
async function fakeRun(names) {
  const dir = mkdtempSync(join(tmpdir(), "fx-fleet-stuck-"));
  try {
    const bin = join(dir, "libtest");
    writeFileSync(bin, `#!/bin/sh
shift 2
for name in "$@"; do
  printf 'test %s ... ' "$name"
  [ "$name" = silent ] && exec sleep 30
  sleep 0.6
  echo ok
done
printf '\\ntest result: ok. %s passed; 0 failed; 0 ignored; 0 measured\\n' "$#"
`);
    chmodSync(bin, 0o755);
    return await runNames(bin, names, process.env, 2000);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

test.skipIf(process.platform === "win32")("tests that together outlast the limit are not stuck", async () => {
  const r = await fakeRun(["a", "b", "c", "d", "e"]);
  expect([r.passed, r.failed, r.complete]).toEqual([5, [], true]);
}, 30_000);

test.skipIf(process.platform === "win32")("a test that never ends is named and the others still run", async () => {
  const r = await fakeRun(["a", "silent", "b"]);
  expect([r.passed, r.failed, r.complete]).toEqual([2, ["silent"], true]);
}, 30_000);

function gitCmd(cwd, args) {
  const r = Bun.spawnSync(["git", "-C", cwd, ...args], { stdout: "pipe", stderr: "pipe" });
  if (r.exitCode !== 0) throw new Error(`git ${args.join(" ")} failed: ${r.stderr.toString()}`);
  return r.stdout.toString().trim();
}

function setupLocalMirrorFixture() {
  const root = mkdtempSync(join(tmpdir(), "fleet-host-test-"));
  const home = join(root, "home");
  const bin = join(root, "bin");
  const wtRoot = join(root, "ferryx-wt");
  const canonical = join(root, "ferryx");
  const upstream = join(root, "upstream-ghostty");
  const calls = join(root, "bun-calls.log");
  const checkedOut = join(root, "checked-out.txt");
  mkdirSync(home, { recursive: true });
  mkdirSync(bin, { recursive: true });
  mkdirSync(wtRoot, { recursive: true });
  mkdirSync(upstream, { recursive: true });
  mkdirSync(join(canonical, "src-tauri", "resources", "ffmpeg"), { recursive: true });
  mkdirSync(join(canonical, "scripts"), { recursive: true });

  gitCmd(upstream, ["init", "-q"]);
  writeFileSync(join(upstream, "build.zig"), "// ghostty\n");
  gitCmd(upstream, ["add", "-A"]);
  gitCmd(upstream, ["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "ghostty init"]);

  gitCmd(canonical, ["init", "-q"]);
  gitCmd(canonical, ["-c", "protocol.file.allow=always", "submodule", "add", "-q", `file://${upstream}`, "src-tauri/vendor/ghostty"]);
  writeFileSync(join(canonical, "scripts", "fetch-ffmpeg.mjs"), "// stub\n");
  writeFileSync(join(canonical, "src-tauri", "resources", "ffmpeg", "pin.json"), '{"v":1}\n');
  gitCmd(canonical, ["add", "-A"]);
  gitCmd(canonical, ["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "base"]);
  const sha = gitCmd(canonical, ["rev-parse", "HEAD"]);

  // Untracked in git, present in canonical clone (copied by hostScript when FFMPEG_DIR is unset).
  mkdirSync(join(canonical, "src-tauri", "resources", "ffmpeg", "sdk"), { recursive: true });
  writeFileSync(join(canonical, "src-tauri", "resources", "ffmpeg", "sdk", "marker"), "sdk\n");

  // Point the canonical clone's submodule URL to its own local checkout, matching omarchy.
  gitCmd(canonical, ["config", "submodule.src-tauri/vendor/ghostty.url", join(canonical, "src-tauri/vendor/ghostty")]);

  writeFileSync(
    join(bin, "bun"),
    `#!/usr/bin/env bash
echo "$*" >>"$BUN_CALLS"
if [ "$1" = "scripts/test-fleet/shard.mjs" ] && [ "$2" = "build" ]; then
  [ -f "src-tauri/vendor/ghostty/build.zig" ] && echo "OK_SUBMODULE" >"$CHECKED_OUT"
  [ -f "src-tauri/resources/ffmpeg/sdk/marker" ] && echo "OK_SDK" >>"$CHECKED_OUT"
fi
`,
  );
  chmodSync(join(bin, "bun"), 0o755);

  return { root, home, bin, wtRoot, canonical, upstream, sha, calls, checkedOut };
}

test("hostScript scopes protocol.file.allow to the git command without touching global config", () => {
  const s = hostScript({ sha: "abc1234", shards: 24, index: [0], slug: "test-slug" });
  expect(s).toContain("git -c protocol.file.allow=always");
  expect(s).not.toContain("git config --global");
});

test("hostScript checks out local-mirror submodules and SDK without changing global git config", () => {
  const f = setupLocalMirrorFixture();
  try {
    const slug = "fleet-test-ok";
    const s = hostScript({ sha: f.sha, shards: 24, index: [0], slug });
    const r = Bun.spawnSync(["bash", "-c", s], {
      env: {
        ...process.env,
        HOME: f.home,
        FERRYX_CANONICAL_ROOT: f.canonical,
        PATH: `${f.bin}:${process.env.PATH}`,
        BUN_CALLS: f.calls,
        CHECKED_OUT: f.checkedOut,
        FFMPEG_DIR: "",
      },
      stdout: "pipe",
      stderr: "pipe",
    });
    expect(r.exitCode).toBe(0);
    expect(readFileSync(f.checkedOut, "utf8").trim().split("\n")).toEqual(["OK_SUBMODULE", "OK_SDK"]);
    expect(readFileSync(f.calls, "utf8")).toContain("scripts/test-fleet/shard.mjs run --from fleet-out --shards 24 --index 0");
    expect(existsSync(join(f.wtRoot, slug))).toBe(false);
    expect(existsSync(join(f.home, ".gitconfig"))).toBe(false);
  } finally {
    rmSync(f.root, { recursive: true, force: true });
  }
});

test("hostScript runs every gate command and reports each one's status", () => {
  const f = setupLocalMirrorFixture();
  try {
    const jobs = [{ id: "bad", cmd: "false" }, { id: "good", cmd: "test -f src-tauri/vendor/ghostty/build.zig" }];
    const s = hostScript({ sha: f.sha, slug: "fleet-test-jobs", jobs });
    const r = Bun.spawnSync(["bash", "-c", s], {
      env: { ...process.env, HOME: f.home, FERRYX_CANONICAL_ROOT: f.canonical, PATH: `${f.bin}:${process.env.PATH}`, BUN_CALLS: f.calls, CHECKED_OUT: f.checkedOut, FFMPEG_DIR: "" },
      stdout: "pipe",
      stderr: "pipe",
    });
    const reported = [...r.stdout.toString().matchAll(/^FLEET_JOB (\S+) exit=(\d+)/gm)].map(m => [m[1], Number(m[2])]);
    expect(reported).toEqual([["bad", 1], ["good", 0]]);
    expect(r.exitCode).toBe(1);
    expect(existsSync(join(f.wtRoot, "fleet-test-jobs"))).toBe(false);
  } finally {
    rmSync(f.root, { recursive: true, force: true });
  }
});

test("hostScript fails fast with a clear message when a submodule source is missing", () => {
  const f = setupLocalMirrorFixture();
  try {
    const missing = join(f.root, "missing-ghostty");
    gitCmd(f.canonical, ["config", "submodule.src-tauri/vendor/ghostty.url", missing]);
    const slug = "fleet-test-missing";
    const s = hostScript({ sha: f.sha, shards: 24, index: [0], slug });
    const r = Bun.spawnSync(["bash", "-c", s], {
      env: {
        ...process.env,
        HOME: f.home,
        FERRYX_CANONICAL_ROOT: f.canonical,
        PATH: `${f.bin}:${process.env.PATH}`,
        BUN_CALLS: f.calls,
        CHECKED_OUT: f.checkedOut,
        FFMPEG_DIR: "",
      },
      stdout: "pipe",
      stderr: "pipe",
    });
    expect(r.exitCode).not.toBe(0);
    expect(r.stderr.toString()).toContain(`missing submodule source for src-tauri/vendor/ghostty at ${missing}`);
    expect(existsSync(f.calls)).toBe(false);
    expect(existsSync(join(f.wtRoot, slug))).toBe(false);
  } finally {
    rmSync(f.root, { recursive: true, force: true });
  }
});

test("hostScript falls back to .gitmodules URL when local mirror lacks the pinned commit", () => {
  const f = setupLocalMirrorFixture();
  try {
    writeFileSync(join(f.upstream, "build.zig"), "// ghostty v2\n");
    gitCmd(f.upstream, ["add", "-A"]);
    gitCmd(f.upstream, ["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "ghostty v2"]);
    const v2 = gitCmd(f.upstream, ["rev-parse", "HEAD"]);
    gitCmd(f.canonical, ["update-index", "--cacheinfo", `160000,${v2},src-tauri/vendor/ghostty`]);
    gitCmd(f.canonical, ["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "bump ghostty"]);
    const sha2 = gitCmd(f.canonical, ["rev-parse", "HEAD"]);

    const slug = "fleet-test-stale-mirror";
    const s = hostScript({ sha: sha2, shards: 24, index: [0], slug });
    const r = Bun.spawnSync(["bash", "-c", s], {
      env: {
        ...process.env,
        HOME: f.home,
        FERRYX_CANONICAL_ROOT: f.canonical,
        PATH: `${f.bin}:${process.env.PATH}`,
        BUN_CALLS: f.calls,
        CHECKED_OUT: f.checkedOut,
        FFMPEG_DIR: "",
      },
      stdout: "pipe",
      stderr: "pipe",
    });
    expect(r.exitCode).toBe(0);
    expect(readFileSync(f.checkedOut, "utf8")).toContain("OK_SUBMODULE");
    expect(existsSync(join(f.wtRoot, slug))).toBe(false);
  } finally {
    rmSync(f.root, { recursive: true, force: true });
  }
});

test("hostScript fails when git reports success but leaves the submodule empty", () => {
  const f = setupLocalMirrorFixture();
  try {
    gitCmd(f.canonical, ["config", "submodule.src-tauri/vendor/ghostty.update", "none"]);
    const s = hostScript({ sha: f.sha, shards: 24, index: [0], slug: "fleet-test-empty" });
    const r = Bun.spawnSync(["bash", "-c", s], {
      env: { ...process.env, HOME: f.home, FERRYX_CANONICAL_ROOT: f.canonical, PATH: `${f.bin}:${process.env.PATH}`, BUN_CALLS: f.calls, CHECKED_OUT: f.checkedOut, FFMPEG_DIR: "" },
      stdout: "pipe",
      stderr: "pipe",
    });
    expect(r.exitCode).not.toBe(0);
    expect(r.stderr.toString()).toContain("submodule src-tauri/vendor/ghostty was not checked out");
    expect(existsSync(f.calls)).toBe(false);
  } finally {
    rmSync(f.root, { recursive: true, force: true });
  }
});

test("hostScript checks out a submodule when the canonical clone's copy is shallow", () => {
  const f = setupLocalMirrorFixture();
  try {
    // What scripts/provision-linux-build-host.sh leaves: a --depth 1 submodule and a remote URL.
    const url = "https://fleet.invalid/ghostty.git";
    const sub = join(f.canonical, "src-tauri", "vendor", "ghostty");
    writeFileSync(join(f.upstream, "build.zig"), "// ghostty v2\n");
    gitCmd(f.upstream, ["add", "-A"]);
    gitCmd(f.upstream, ["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "ghostty v2"]);
    rmSync(sub, { recursive: true, force: true });
    gitCmd(f.canonical, ["clone", "-q", "--depth", "1", `file://${f.upstream}`, sub]);
    expect(gitCmd(sub, ["rev-parse", "--is-shallow-repository"])).toBe("true");
    gitCmd(f.canonical, ["config", "-f", ".gitmodules", "submodule.src-tauri/vendor/ghostty.url", url]);
    gitCmd(f.canonical, ["config", "submodule.src-tauri/vendor/ghostty.url", url]);
    gitCmd(f.canonical, ["add", ".gitmodules"]);
    gitCmd(f.canonical, ["update-index", "--cacheinfo", `160000,${gitCmd(sub, ["rev-parse", "HEAD"])},src-tauri/vendor/ghostty`]);
    gitCmd(f.canonical, ["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "remote submodule"]);

    const s = hostScript({ sha: gitCmd(f.canonical, ["rev-parse", "HEAD"]), shards: 24, index: [0], slug: "fleet-test-shallow" });
    const r = Bun.spawnSync(["bash", "-c", s], {
      env: {
        ...process.env,
        HOME: f.home,
        FERRYX_CANONICAL_ROOT: f.canonical,
        PATH: `${f.bin}:${process.env.PATH}`,
        BUN_CALLS: f.calls,
        CHECKED_OUT: f.checkedOut,
        FFMPEG_DIR: "",
        // Serves the remote URL from the fixture, for this process tree only.
        GIT_CONFIG_COUNT: "1",
        GIT_CONFIG_KEY_0: `url.file://${f.upstream}.insteadOf`,
        GIT_CONFIG_VALUE_0: url,
      },
      stdout: "pipe",
      stderr: "pipe",
    });
    expect(r.stderr.toString()).not.toContain("fleet: ");
    expect(r.exitCode).toBe(0);
    expect(readFileSync(f.checkedOut, "utf8")).toContain("OK_SUBMODULE");
  } finally {
    rmSync(f.root, { recursive: true, force: true });
  }
});

// Runs the real picker against a roster in a private HOME, with ssh answering the probe.
// hosts: name -> [roster floors, load, free RAM in GB]
function pick(hosts, env = {}) {
  const root = mkdtempSync(join(tmpdir(), "fleet-pick-test-"));
  try {
    mkdirSync(join(root, ".config", "ferryx"), { recursive: true });
    mkdirSync(join(root, "bin"));
    writeFileSync(join(root, ".config", "ferryx", "build-hosts"), Object.entries(hosts).map(([h, [floors, , , transport = "ssh-unix"]]) => `${h} ${transport} ${h} ${floors}\n`).join(""));
    const answers = Object.entries(hosts).map(([h, [, load, ram]]) => `*" ${h} "*) echo "8 ${load} ${ram} 500 0 -" ;;`).join("\n");
    writeFileSync(join(root, "bin", "ssh"), `#!/usr/bin/env bash\ncase " $* " in\n${answers}\nesac\n`);
    chmodSync(join(root, "bin", "ssh"), 0o755);
    const base = { ...process.env };
    for (const k of Object.keys(base)) if (/^(FERRYX_BUILD_|MIN_|MAX_LOAD)/.test(k)) delete base[k];
    const r = Bun.spawnSync(["bash", join(import.meta.dir, "../pick-build-host.sh")], {
      env: { ...base, ...env, HOME: root, PATH: `${join(root, "bin")}:${process.env.PATH}`, FERRYX_BUILD_LOCKDIR: join(root, "locks"), FERRYX_BUILD_OWNER_PID: String(process.pid) },
      stdout: "pipe",
      stderr: "pipe",
    });
    const host = r.stdout.toString().trim();
    return { code: r.exitCode, host, err: r.stderr.toString(), claim: host ? readFileSync(join(root, "locks", host), "utf8").trim() : "" };
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
}

test("a roster floor cannot lower the RAM a fleet host job needs", () => {
  const small = { a: ["3 4", 0, 12] };
  expect(pick(small).host).toBe("a");
  const refused = pick(small, hostEnv({}));
  expect(refused.code).toBe(3);
  expect(refused.err).toContain("freeRAM=12G/min=16G");
  expect(pick({ a: ["3 4", 0, 16] }, hostEnv({})).host).toBe("a");
  expect(pick({ a: ["3 24", 0, 20] }, hostEnv({})).code).toBe(3);
});

test("an explicit positive FERRYX_BUILD_RAM_FLOOR_GB overrides the fleet host default", () => {
  const small = { a: ["3 4", 0, 5] };
  expect(pick(small, hostEnv()).code).toBe(3);
  expect(pick(small, hostEnv({})).code).toBe(3);
  expect(pick(small, hostEnv({ FERRYX_BUILD_RAM_FLOOR_GB: "4" })).host).toBe("a");
  for (const ignored of ["0", "00", "", "   ", "bogus"]) {
    expect(pick(small, hostEnv({ FERRYX_BUILD_RAM_FLOOR_GB: ignored })).code).toBe(3);
  }
});

test("FERRYX_BUILD_RELAY_PROBE_TIMEOUT rejects leading zeros, non-positives, and overflow values", () => {
  const ok = { a: ["3 4", 0, 16] };
  expect(pick(ok, { FERRYX_BUILD_RELAY_PROBE_TIMEOUT: "45" }).host).toBe("a");
  for (const bad of ["0", "00", "000", "08", "09", "030", "3601", "99999999999999999999", "-1", "abc", "$(id)"]) {
    const r = pick(ok, { FERRYX_BUILD_RELAY_PROBE_TIMEOUT: bad });
    expect(r.code).toBe(2);
    expect(r.err).toContain("FERRYX_BUILD_RELAY_PROBE_TIMEOUT");
  }
});

test("a fleet host job never lands on a metered line", () => {
  for (const transport of ["instabox", "codespace"]) {
    const refused = pick({ a: ["", 0, 32, transport] }, hostEnv({}));
    expect(refused.code).toBe(3);
    expect(refused.err).toContain(`metered ${transport} line skipped`);
  }
});

test("a MIN_FREE_GB that is not a whole number still holds as the minimum", () => {
  const small = { a: ["", 0, 12] };
  for (const MIN_FREE_GB of ["32.5", "32G"]) {
    expect(pick(small, { MIN_FREE_GB }).code).toBe(3);
    expect(pick({ a: ["", 0, 20] }, hostEnv({ MIN_FREE_GB })).code).toBe(3);
  }
  expect(pick({ a: ["", 0, 40] }, { MIN_FREE_GB: "32.5" }).host).toBe("a");
  // As text, 9 is more than 32G and 128 is less.
  expect(pick({ a: ["", 0, 9] }, { MIN_FREE_GB: "32G" }).code).toBe(3);
  expect(pick({ a: ["", 0, 128] }, { MIN_FREE_GB: "32G" }).host).toBe("a");
  expect(pick({ a: ["", 0, 128] }, { MIN_DISK_GB: "60G" }).host).toBe("a");
  expect(pick({ a: ["", 0, 128] }, { MIN_DISK_GB: "1000G" }).code).toBe(3);
});

test("a named test host is the only candidate and is still claimed", () => {
  const two = { a: ["", 2, 32], b: ["", 0, 32] };
  expect(pick(two).host).toBe("b");
  const named = pick(two, { FERRYX_BUILD_ONLY_HOST: "a" });
  expect(named).toMatchObject({ code: 0, host: "a", claim: `pid ${process.pid}` });
  expect(pick({ ...two, a: ["", 8, 32] }, { FERRYX_BUILD_ONLY_HOST: "a" }).code).toBe(3);
  expect(pick(two, { FERRYX_BUILD_ONLY_HOST: "nowhere" }).code).toBe(2);
});

test("run refuses binaries of another revision or with another test list", async () => {
  const root = resolve(import.meta.dir, "../..");
  const head = Bun.spawn(["git", "rev-parse", "HEAD"], { cwd: root, stdout: "pipe" });
  const commit = (await new Response(head.stdout).text()).trim();
  const dir = mkdtempSync(join(tmpdir(), "shard-test-"));
  try {
    const exe = join(dir, "exe");
    writeFileSync(exe, '#!/bin/sh\necho "a::one: test"\n');
    chmodSync(exe, 0o755);
    // Bun prints the source around a throw, so the reported error line is matched, not any mention.
    for (const [built, message] of [[{ commit: "0".repeat(40) }, "error: the binaries were built from"], [{ commit, listSha: "other" }, "error: the binary lists other tests"]]) {
      writeFileSync(join(dir, "bins.json"), JSON.stringify({ exe, ...built }));
      const run = Bun.spawn(["bun", "scripts/test-fleet/shard.mjs", "run", "--from", dir, "--shards", "1", "--index", "0", "--out", join(dir, "out")], { cwd: root, stdout: "ignore", stderr: "pipe" });
      expect(await new Response(run.stderr).text()).toContain(message);
      expect(await run.exited).not.toBe(0);
    }
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("a binary that dies after or before its summary is never counted as passed", async () => {
  const root = resolve(import.meta.dir, "../..");
  const head = Bun.spawn(["git", "rev-parse", "HEAD"], { cwd: root, stdout: "pipe" });
  const commit = (await new Response(head.stdout).text()).trim();
  const listSha = new Bun.CryptoHasher("sha256").update("a::one").digest("hex");
  const dir = mkdtempSync(join(tmpdir(), "shard-test-"));
  try {
    const exe = join(dir, "exe");
    writeFileSync(join(dir, "bins.json"), JSON.stringify({ exe, commit, listSha }));
    const summary = "echo 'test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out'";
    for (const [end, status] of [["exit 3", "3"], ["kill -SEGV $$", "SIGSEGV"], ["exit 0", null]]) {
      writeFileSync(exe, `#!/bin/sh\nif [ "$1" = "--list" ]; then echo "a::one: test"; exit 0; fi\n${summary}\n${end}\n`);
      chmodSync(exe, 0o755);
      const run = Bun.spawn(["bun", "scripts/test-fleet/shard.mjs", "run", "--from", dir, "--shards", "1", "--index", "0", "--out", join(dir, "out")], { cwd: root, stdout: "pipe", stderr: "inherit" });
      const out = await new Response(run.stdout).text();
      expect([end, await run.exited]).toEqual([end, status ? 1 : 0]);
      expect(JSON.parse(readFileSync(join(dir, "out", "shard-0.json"), "utf8")).complete).toBe(!status);
      if (status) expect(out).toContain(`exited with ${status} without reporting a failed test`);
    }
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("runPool bounds concurrency and preserves input order", async () => {
  let active = 0, peak = 0;
  const out = await runPool([1, 2, 3, 4, 5, 6], 2, async n => {
    active++;
    peak = Math.max(peak, active);
    await Bun.sleep(15);
    active--;
    return n * 10;
  });
  expect(peak).toBe(2);
  expect(out).toEqual([10, 20, 30, 40, 50, 60]);
});

test.skipIf(process.platform === "win32")("shard run with concurrency > 1 runs shards concurrently in isolated temp dirs", async () => {
  const root = resolve(import.meta.dir, "../..");
  const head = Bun.spawn(["git", "rev-parse", "HEAD"], { cwd: root, stdout: "pipe" });
  const commit = (await new Response(head.stdout).text()).trim();
  const names = ["a::one", "a::two"];
  const listSha = new Bun.CryptoHasher("sha256").update(names.join("\n")).digest("hex");
  const dir = mkdtempSync(join(tmpdir(), "shard-conc-test-"));
  try {
    const exe = join(dir, "exe");
    const envLog = join(dir, "envs.log");
    writeFileSync(exe, `#!/bin/sh
if [ "$1" = "--list" ]; then
  printf 'a::one: test\\na::two: test\\n'
  exit 0
fi
printf '%s|%s\\n' "$TMPDIR" "$FERRYX_RUNTIME_DIR" >> '${envLog}'
sleep 0.4
echo 'test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out'
`);
    chmodSync(exe, 0o755);
    writeFileSync(join(dir, "bins.json"), JSON.stringify({ exe, commit, listSha }));
    const started = Date.now();
    const run = Bun.spawn(
      ["bun", "scripts/test-fleet/shard.mjs", "run", "--from", dir, "--shards", "2", "--index", "0,1", "--concurrency", "2", "--out", join(dir, "out")],
      { cwd: root, stdout: "pipe", stderr: "pipe" },
    );
    expect(await run.exited).toBe(0);
    const elapsed = Date.now() - started;
    expect(elapsed).toBeLessThan(2000);
    const envs = readFileSync(envLog, "utf8").trim().split("\n");
    expect(envs).toHaveLength(2);
    expect(new Set(envs).size).toBe(2);
    const s0 = JSON.parse(readFileSync(join(dir, "out", "shard-0.json"), "utf8"));
    const s1 = JSON.parse(readFileSync(join(dir, "out", "shard-1.json"), "utf8"));
    expect([s0.passed, s1.passed, s0.complete, s1.complete]).toEqual([1, 1, true, true]);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("suiteMatchesOs honours #[cfg(...)] attributes on mod declarations in integration.rs", () => {
  const integrationRs = `
pub(crate) mod support {
    #[allow(dead_code, unused_imports)]
    pub mod paired_daemon_fixture;
}
#[cfg(windows)]
mod q4_windows_paths;
#[cfg(all(
    feature = "native-terminal",
    target_os = "macos",
))]
mod keeper_adopt_real_launchd;
#[cfg(unix)]
mod paired_daemon_fixture;
mod portable_suite;
`;
  const plainSrc = () => "fn test_without_inner_cfg() {}\n";
  const innerWindowsSrc = () => "#[cfg(windows)]\nfn helper() {}\n";
  expect(suiteMatchesOs("q4_windows_paths", integrationRs, plainSrc, "win32")).toBe(true);
  expect(suiteMatchesOs("q4_windows_paths", integrationRs, plainSrc, "darwin")).toBe(false);
  expect(suiteMatchesOs("q4_windows_paths", integrationRs, plainSrc, "linux")).toBe(false);
  expect(suiteMatchesOs("keeper_adopt_real_launchd", integrationRs, plainSrc, "darwin")).toBe(true);
  expect(suiteMatchesOs("keeper_adopt_real_launchd", integrationRs, plainSrc, "win32")).toBe(false);
  // Top-level `#[cfg(unix)] mod paired_daemon_fixture;` must not match indented `support::paired_daemon_fixture`
  // and must exclude Windows even if the suite source mentions `#[cfg(windows)]`.
  expect(suiteMatchesOs("paired_daemon_fixture", integrationRs, innerWindowsSrc, "win32")).toBe(false);
  expect(suiteMatchesOs("paired_daemon_fixture", integrationRs, innerWindowsSrc, "linux")).toBe(true);
  expect(suiteMatchesOs("portable_suite", integrationRs, plainSrc, "linux")).toBe(true);
  expect(suiteMatchesOs("portable_suite", integrationRs, plainSrc, "win32")).toBe(false);
});
