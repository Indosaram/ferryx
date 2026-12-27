import { afterEach, expect, test } from "bun:test";
import { spawn } from "node:child_process";
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, utimesSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

const SCRIPTS = import.meta.dir;
const JANITOR = join(SCRIPTS, "ferryx-disk-janitor.sh");

const tempDirs = [];
afterEach(() => {
  while (tempDirs.length) {
    const dir = tempDirs.pop();
    try {
      // Restore permissions on any chmod 000 fake /proc fixtures so cleanup succeeds.
      Bun.spawnSync(["chmod", "-R", "u+rwx", dir]);
    } catch {}
    rmSync(dir, { recursive: true, force: true });
  }
});

function mkTmp(prefix) {
  const dir = mkdtempSync(join(tmpdir(), prefix));
  tempDirs.push(dir);
  return dir;
}

function makeOld(path, daysAgo = 5) {
  const t = new Date(Date.now() - daysAgo * 24 * 60 * 60 * 1000);
  utimesSync(path, t, t);
}

function setupJanitorEnv(name) {
  const root = mkTmp(`fx-janitor-${name}-`);
  const canonical = join(root, "canonical");
  const wtRoot = join(root, "ferryx-wt");
  const procDir = join(root, "proc");
  const stateDir = join(root, "state");
  const runtimeDir = join(root, "runtime");
  mkdirSync(canonical, { recursive: true });
  mkdirSync(wtRoot, { recursive: true });
  mkdirSync(procDir, { recursive: true });
  mkdirSync(stateDir, { recursive: true });
  mkdirSync(runtimeDir, { recursive: true });
  return { root, canonical, wtRoot, procDir, stateDir, runtimeDir };
}

function makeFakeProc(procDir, pid, opts = {}) {
  const p = join(procDir, String(pid));
  mkdirSync(join(p, "fd"), { recursive: true });
  const uid = opts.uid ?? process.getuid();
  writeFileSync(join(p, "stat"), `${pid} (${opts.comm ?? "cargo"}) S 1 1 1 0 -1 0 0 0 0 0 0 0 0 20 0 1 0 1 0 0\n`);
  writeFileSync(join(p, "status"), `Name:\t${opts.comm ?? "cargo"}\nUid:\t${uid}\t${uid}\t${uid}\t${uid}\n`);
  writeFileSync(join(p, "comm"), `${opts.comm ?? "cargo"}\n`);
  writeFileSync(join(p, "cmdline"), (opts.cmdline ?? [opts.comm ?? "cargo"]).join("\0") + "\0");
  writeFileSync(join(p, "environ"), (opts.environ ?? []).join("\0") + "\0");
  if (opts.cwd) symlinkSync(opts.cwd, join(p, "cwd"));
  if (opts.exe) symlinkSync(opts.exe, join(p, "exe"));
  if (opts.fd3) symlinkSync(opts.fd3, join(p, "fd", "3"));
  return p;
}

function runJanitor(env, extraEnv = {}) {
  return new Promise(resolve => {
    const child = spawn("bash", [JANITOR], {
      env: {
        ...process.env,
        LC_ALL: "C",
        FERRYX_CANONICAL_ROOT: env.canonical,
        FERRYX_WORKTREE_ROOT: env.wtRoot,
        FERRYX_JANITOR_PROC_DIR: env.procDir,
        FERRYX_JANITOR_LSOF: "0",
        XDG_STATE_HOME: env.stateDir,
        XDG_RUNTIME_DIR: env.runtimeDir,
        ...extraEnv,
      },
    });
    let out = "";
    let err = "";
    child.stdout.on("data", d => (out += d));
    child.stderr.on("data", d => (err += d));
    child.on("close", code => resolve({ code, out, err }));
  });
}

test("in-use non-slot target is kept while idle non-slot target beside it is removed", async () => {
  const env = setupJanitorEnv("busy-vs-idle");
  const busyTarget = join(env.wtRoot, ".target-busy");
  const idleTarget = join(env.wtRoot, ".target-idle");
  const busyBin = join(busyTarget, "debug", "deps", "unit_test-123");
  const idleFile = join(idleTarget, "debug", "artifact");

  mkdirSync(join(busyTarget, "debug", "deps"), { recursive: true });
  mkdirSync(join(idleTarget, "debug"), { recursive: true });
  writeFileSync(busyBin, "bin");
  writeFileSync(idleFile, "old");

  makeOld(busyBin);
  makeOld(join(busyTarget, "debug", "deps"));
  makeOld(join(busyTarget, "debug"));
  makeOld(busyTarget);

  makeOld(idleFile);
  makeOld(join(idleTarget, "debug"));
  makeOld(idleTarget);

  // Simulate cargo having dropped .cargo-lock while the test binary executes (open exe, no lock).
  writeFileSync(join(busyTarget, "debug", ".cargo-lock"), "");
  makeOld(join(busyTarget, "debug", ".cargo-lock"));
  makeFakeProc(env.procDir, 41001, {
    comm: "unit_test-123",
    cmdline: [busyBin],
    exe: busyBin,
  });

  const r = await runJanitor(env);
  expect(r.code).toBe(0);
  expect(existsSync(busyTarget)).toBe(true);
  expect(existsSync(idleTarget)).toBe(false);
});

test("per-target busy skips in-use slot target while still cleaning sibling slot target", async () => {
  const env = setupJanitorEnv("per-target");
  const slot1 = join(env.wtRoot, ".target-slot-1");
  const slot2 = join(env.wtRoot, ".target-slot-2");
  const inc1 = join(slot1, "debug", "incremental", "old-1");
  const inc2 = join(slot2, "debug", "incremental", "old-2");
  mkdirSync(inc1, { recursive: true });
  mkdirSync(inc2, { recursive: true });
  const f1 = join(inc1, "a.bin");
  const f2 = join(inc2, "b.bin");
  writeFileSync(f1, "1");
  writeFileSync(f2, "2");
  makeOld(f1, 2);
  makeOld(inc1, 2);
  makeOld(f2, 2);
  makeOld(inc2, 2);

  // Process using slot1 via CARGO_TARGET_DIR in environ; slot2 is idle.
  makeFakeProc(env.procDir, 41002, {
    comm: "cargo",
    cmdline: ["cargo", "test"],
    environ: [`CARGO_TARGET_DIR=${slot1}`],
  });

  const r = await runJanitor(env, { DRY_RUN: "1" });
  expect(r.code).toBe(0);
  expect(r.out).toContain("keep (busy:environ(pid=41002,comm=cargo))");
  expect(r.out).toContain("would prune [");
  expect(r.out).toContain("count=1 bytes=");
  expect(existsSync(inc1)).toBe(true);
  expect(existsSync(inc2)).toBe(true);

  const rReal = await runJanitor(env);
  expect(rReal.code).toBe(0);
  expect(existsSync(inc1)).toBe(true);
  expect(existsSync(inc2)).toBe(false);
});

test("recently written target and non-.target directories are never removed", async () => {
  const env = setupJanitorEnv("recent-and-nontarget");
  const recentTarget = join(env.wtRoot, ".target-recent");
  const staleNonTarget = join(env.wtRoot, "keep-worktree");
  mkdirSync(join(recentTarget, "debug"), { recursive: true });
  mkdirSync(staleNonTarget, { recursive: true });
  const recentFile = join(recentTarget, "debug", "fresh");
  const oldKeep = join(staleNonTarget, "README.txt");
  writeFileSync(recentFile, "fresh");
  writeFileSync(oldKeep, "keep");
  makeOld(oldKeep, 10);
  makeOld(staleNonTarget, 10);

  const r = await runJanitor(env);
  expect(r.code).toBe(0);
  expect(existsSync(recentTarget)).toBe(true);
  expect(existsSync(staleNonTarget)).toBe(true);
});

test("unreadable /proc entry and foreign-user process count as unknown and keep target", async () => {
  const env = setupJanitorEnv("unknown-proc");
  const targetA = join(env.wtRoot, ".target-unreadable");
  mkdirSync(targetA, { recursive: true });
  const fA = join(targetA, "stale");
  writeFileSync(fA, "old");
  makeOld(fA);
  makeOld(targetA);

  // 1) Own-uid non-dumpable non-build process (e.g. systemd --user) with unreadable cwd/environ/fd
  //    must NOT block cleanup; own-uid unreadable build tool (rustc) MUST keep the target.
  const pOwnSystemd = makeFakeProc(env.procDir, 41002, {
    comm: "systemd",
    cmdline: ["/usr/lib/systemd/systemd", "--user"],
  });
  chmodSync(join(pOwnSystemd, "fd"), 0o000);
  chmodSync(join(pOwnSystemd, "environ"), 0o000);

  const pOwnRustc = makeFakeProc(env.procDir, 41003, {
    comm: "rustc",
    cmdline: ["rustc", "--edition", "2021"],
  });
  chmodSync(join(pOwnRustc, "fd"), 0o000);
  const r1 = await runJanitor(env);
  expect(r1.code).toBe(0);
  expect(existsSync(targetA)).toBe(true);

  // Removing own-uid rustc leaves only own-uid unreadable systemd -> targetA is cleaned.
  chmodSync(join(pOwnRustc, "fd"), 0o755);
  rmSync(pOwnRustc, { recursive: true, force: true });
  const r1Clean = await runJanitor(env);
  expect(r1Clean.code).toBe(0);
  expect(existsSync(targetA)).toBe(false);

  // 2) Foreign-user build tool whose fd/ is unreadable keeps targetB,
  //    while own-uid unreadable systemd + foreign-user unreadable systemd do not block cleanup.
  const targetB = join(env.wtRoot, ".target-foreign");
  mkdirSync(targetB, { recursive: true });
  const fB = join(targetB, "stale");
  writeFileSync(fB, "old");
  makeOld(fB);
  makeOld(targetB);

  const pDaemon = makeFakeProc(env.procDir, 41004, {
    uid: 0,
    comm: "systemd",
    cmdline: ["/usr/lib/systemd/systemd", "--user"],
  });
  chmodSync(join(pDaemon, "fd"), 0o000);
  const pForeignCargo = makeFakeProc(env.procDir, 41005, {
    uid: 9999,
    comm: "cargo",
    cmdline: ["cargo", "test"],
  });
  chmodSync(join(pForeignCargo, "fd"), 0o000);
  const r2 = await runJanitor(env);
  expect(r2.code).toBe(0);
  expect(existsSync(targetB)).toBe(true);

  // Removing foreign cargo leaves only own-uid + foreign systemd -> targetB is now cleaned.
  chmodSync(join(pForeignCargo, "fd"), 0o755);
  rmSync(pForeignCargo, { recursive: true, force: true });
  const r3 = await runJanitor(env);
  expect(r3.code).toBe(0);
  expect(existsSync(targetB)).toBe(false);

  chmodSync(join(pOwnSystemd, "fd"), 0o755);
  chmodSync(join(pOwnSystemd, "environ"), 0o644);
  chmodSync(join(pDaemon, "fd"), 0o755);
});

test("sccache server environ does not hold target busy, while cmdline arg 'sccache' on another tool still checks environ; ferryx-build-runs excluded", async () => {
  const env = setupJanitorEnv("sccache-and-tmp");
  const tmpDir = join(env.root, "tmp");
  mkdirSync(tmpDir, { recursive: true });

  const sccSlot = join(env.wtRoot, ".target-sccache-free");
  const otherSlot = join(env.wtRoot, ".target-arg-kept");
  for (const t of [sccSlot, otherSlot]) {
    mkdirSync(join(t, "debug", "deps"), { recursive: true });
    const f = join(t, "debug", "deps", "old-1.rlib");
    writeFileSync(f, "data");
    makeOld(f, 5);
    makeOld(join(t, "debug", "deps"), 5);
    makeOld(join(t, "debug"), 5);
    makeOld(t, 5);
  }

  // Real sccache server (exe=/usr/bin/sccache, comm=sccache) with CARGO_TARGET_DIR in environ -> NOT busy.
  const sccExe = join(env.root, "sccache");
  writeFileSync(sccExe, "");
  makeFakeProc(env.procDir, 41010, {
    comm: "sccache",
    cmdline: [sccExe, "--start-server"],
    exe: sccExe,
    environ: [`CARGO_TARGET_DIR=${sccSlot}`],
  });

  // Non-sccache process mentioning 'sccache' in cmdline arg with CARGO_TARGET_DIR in environ -> MUST stay busy.
  const cargoExe = join(env.root, "cargo");
  writeFileSync(cargoExe, "");
  makeFakeProc(env.procDir, 41011, {
    comm: "cargo",
    cmdline: [cargoExe, "test", "sccache_wrapper"],
    exe: cargoExe,
    environ: [`CARGO_TARGET_DIR=${otherSlot}`],
  });

  // /tmp exclusions: ferryx-build-runs must survive while old ferryx-stale-dir is removed.
  const buildRuns = join(tmpDir, "ferryx-build-runs");
  const staleTmp = join(tmpDir, "ferryx-stale-scratch");
  mkdirSync(buildRuns, { recursive: true });
  mkdirSync(staleTmp, { recursive: true });
  makeOld(buildRuns, 10);
  makeOld(staleTmp, 10);

  // Non-build daemon mentioning a different $TMP_DIR entry (e.g. sddm-helper -auth /tmp/xauth_xyz)
  // with unreadable fd/ must not block cleaning stale /tmp entries.
  const pSddm = makeFakeProc(env.procDir, 41010, {
    uid: 0,
    comm: "sddm-helper",
    cmdline: ["/usr/libexec/sddm-helper", "--auth", join(tmpDir, "xauth_xyz")],
  });
  chmodSync(join(pSddm, "fd"), 0o000);

  const r = await runJanitor(env, { FERRYX_JANITOR_TMP_DIR: tmpDir });
  expect(r.code).toBe(0);
  expect(existsSync(sccSlot)).toBe(false);
  expect(existsSync(otherSlot)).toBe(true);
  expect(existsSync(buildRuns)).toBe(true);
  expect(existsSync(staleTmp)).toBe(false);
  expect(readFileSync(join(env.stateDir, "ferryx-janitor.log"), "utf8")).toContain("removed [tmp]: count=1 ");
  chmodSync(join(pSddm, "fd"), 0o755);
});

test("install-disk-janitor sets XDG_RUNTIME_DIR, warns when Linger is off, verifies is-active, and build-remote setup treats failures as warning", async () => {
  const root = join(tmpdir(), `fx-inst-janitor-${process.pid}-${Date.now()}-${Math.random().toString(16).slice(2)}`);
  const home = join(root, "home");
  const binDir = join(root, "bin");
  const runtimeRoot = join(root, "run-user");
  const uid = String(process.getuid());
  mkdirSync(join(runtimeRoot, uid), { recursive: true });
  mkdirSync(home, { recursive: true });
  mkdirSync(binDir, { recursive: true });
  const ctlLog = join(root, "systemctl.log");
  const fakeJanitor = join(root, "ferryx-disk-janitor.sh");
  writeFileSync(fakeJanitor, "#!/usr/bin/env sh\nexit 0\n");

  writeFileSync(
    join(binDir, "systemctl"),
    `#!/usr/bin/env sh
echo "$* XDG=$XDG_RUNTIME_DIR" >> "${ctlLog}"
case "$*" in
  *"show-environment"*)
    [ -n "$XDG_RUNTIME_DIR" ] || { echo "Failed to connect to bus" >&2; exit 1; }
    exit 0 ;;
  *"is-enabled"*) exit 1 ;;
  *"daemon-reload"*) exit 0 ;;
  *"enable --now"*) exit 0 ;;
  *"is-active"*)
    [ "\${STUB_ACTIVE:-1}" = "1" ] && exit 0
    exit 3 ;;
esac
exit 0
`,
    { mode: 0o755 },
  );
  writeFileSync(
    join(binDir, "loginctl"),
    `#!/usr/bin/env sh
echo "Linger=\${STUB_LINGER:-yes}"
`,
    { mode: 0o755 },
  );

  const installer = join(import.meta.dir, "lib", "install-disk-janitor.sh");
  const runInstaller = async (extraEnv = {}) => {
    const proc = Bun.spawn(["sh", installer, fakeJanitor, join(home, "code/ferryx"), join(home, "code/ferryx-wt"), join(home, "code/ferryx-wt/.target")], {
      env: {
        ...process.env,
        HOME: home,
        XDG_RUNTIME_DIR: "",
        FERRYX_SYSTEMD_RUNTIME_ROOT: runtimeRoot,
        PATH: `${binDir}:${process.env.PATH}`,
        ...extraEnv,
      },
      stdout: "pipe",
      stderr: "pipe",
    });
    const [stdout, stderr, code] = await Promise.all([
      new Response(proc.stdout).text(),
      new Response(proc.stderr).text(),
      proc.exited,
    ]);
    return { code, stdout, stderr };
  };

  // 1) Empty XDG_RUNTIME_DIR is auto-filled; Linger=no warns; is-active succeeds.
  const r1 = await runInstaller({ STUB_LINGER: "no", STUB_ACTIVE: "1" });
  expect(r1.code).toBe(0);
  expect(r1.stderr).toContain("stops at logout");
  const calls = readFileSync(ctlLog, "utf8");
  expect(calls).toContain(`show-environment XDG=${join(runtimeRoot, uid)}`);
  expect(calls).toContain("enable --now ferryx-disk-janitor.timer");
  expect(calls).toContain("is-active ferryx-disk-janitor.timer");

  // 2) Inactive timer causes non-zero exit with clear message.
  const r2 = await runInstaller({ STUB_LINGER: "yes", STUB_ACTIVE: "0" });
  expect(r2.code).not.toBe(0);
  expect(r2.stderr).toContain("ferryx-disk-janitor.timer is not active");

  // 3) ensure-host pattern (used by build-remote.sh) warns and continues when installer fails.
  const ensureHost = readFileSync(join(import.meta.dir, "sccache", "ensure-host.sh"), "utf8");
  expect(ensureHost).toContain("warning: disk janitor installer failed; continuing build");

  rmSync(root, { recursive: true, force: true });
});

test("persistent targets keep 2 incremental variants per crate, 1 below 30 GB free", async () => {
  for (const [freeGb, kept] of [[500, [true, true, false]], [29, [true, false, false]]]) {
    const env = setupJanitorEnv(`variants-${freeGb}`);
    const profile = join(env.wtRoot, ".target-slot-1", "release");
    const paths = ["my-cli_tool-3aaa", "my-cli_tool-3bbb", "my-cli_tool-3ccc"].map((name, i) => {
      const path = join(profile, "incremental", name);
      mkdirSync(path, { recursive: true });
      const at = new Date(Date.now() - (i + 1) * 60_000);
      utimesSync(path, at, at);
      return path;
    });
    writeFileSync(join(profile, ".cargo-lock"), "");
    const bin = join(env.root, "bin");
    mkdirSync(bin);
    writeFileSync(join(bin, "df"), `#!/bin/sh\necho header\necho fs 0 0 ${freeGb * 1048576} 0% /\n`);
    chmodSync(join(bin, "df"), 0o755);
    // Real lsof: the janitor's own lock descriptor must not count as a user of the target.
    const r = await runJanitor(env, { PATH: `${bin}:${process.env.PATH}`, FERRYX_JANITOR_LSOF: "1" });
    expect(r.code).toBe(0);
    expect(paths.map(existsSync)).toEqual(kept);
  }
});

test("a target in use stays when reached through a symlinked root or named relatively", async () => {
  const env = setupJanitorEnv("canon");
  const target = join(env.wtRoot, ".target-mine");
  const slot = join(env.wtRoot, ".target-slot-1");
  const dep = join(slot, "debug", "deps", "libfoo-abc.rlib");
  mkdirSync(join(target, "debug"), { recursive: true });
  mkdirSync(join(slot, "debug", "deps"), { recursive: true });
  mkdirSync(join(env.wtRoot, "wt1"));
  writeFileSync(dep, "x");
  makeOld(dep);
  makeOld(join(target, "debug"));
  makeOld(target);
  const link = join(env.root, "link");
  symlinkSync(env.wtRoot, link);
  // The test binary of the slot, and a cargo whose target is relative to its cwd.
  makeFakeProc(env.procDir, 41010, { comm: "foo-abc", exe: join(slot, "debug", "deps", "foo-abc") });
  makeFakeProc(env.procDir, 41011, { cwd: join(env.wtRoot, "wt1"), environ: ["CARGO_TARGET_DIR=../.target-mine"] });

  const r = await runJanitor({ ...env, wtRoot: link });
  expect(r.code).toBe(0);
  expect(existsSync(dep)).toBe(true);
  expect(existsSync(target)).toBe(true);
});

test("a fingerprint that cannot be removed keeps its build unit, and the error is logged", async () => {
  const env = setupJanitorEnv("partial-rm");
  const profile = join(env.wtRoot, ".target-slot-1", "debug");
  const units = ["0000000000000001", "0000000000000002", "0000000000000003"].map((hash, i) => {
    const unit = join(profile, "build", `pkg-${hash}`);
    mkdirSync(unit, { recursive: true });
    mkdirSync(join(profile, ".fingerprint", `pkg-${hash}`), { recursive: true });
    makeOld(unit, 10 - i);
    return unit;
  });
  const bin = join(env.root, "bin");
  mkdirSync(bin);
  writeFileSync(join(bin, "rm"), '#!/bin/sh\ncase "$*" in *.fingerprint*) echo "rm: denied" >&2; exit 1;; esac\nexec /bin/rm "$@"\n');
  chmodSync(join(bin, "rm"), 0o755);
  const r = await runJanitor(env, { PATH: `${bin}:${process.env.PATH}`, DRY_RUN: "0" });
  expect(r.code).toBe(0);
  expect(units.map(existsSync)).toEqual([true, true, true]);
  expect(readFileSync(join(env.stateDir, "ferryx-janitor.log"), "utf8")).toContain("rm failed, nothing else pruned");
});

test("the dev and pre-rename daemon socket directories in /tmp are never candidates", async () => {
  const env = setupJanitorEnv("sockets");
  const tmp = join(env.root, "tmp");
  const uid = process.getuid();
  const dirs = [`ferryx-${uid}-dev`, `rorca-${uid}`, `rorca-${uid}-dev`].map(name => {
    const dir = join(tmp, name);
    mkdirSync(dir, { recursive: true });
    makeOld(dir, 30);
    return dir;
  });
  const r = await runJanitor(env, { FERRYX_JANITOR_TMP_DIR: tmp, DRY_RUN: "0" });
  expect(r.code).toBe(0);
  expect(dirs.map(existsSync)).toEqual([true, true, true]);
});

test("an idle clean worktree with a checked-out submodule is removed, one with local files is kept", async () => {
  const env = setupJanitorEnv("submodule-wt");
  const git = (cwd, ...args) => {
    const r = Bun.spawnSync(["git", "-C", cwd, "-c", "user.name=t", "-c", "user.email=t@t", "-c", "protocol.file.allow=always", ...args]);
    if (r.exitCode !== 0) throw new Error(`git ${args.join(" ")}: ${r.stderr}`);
  };
  const module = join(env.root, "module");
  const origin = join(env.root, "origin.git");
  mkdirSync(module);
  git(module, "init", "-q");
  writeFileSync(join(module, "file"), "one");
  git(module, "add", "file");
  git(module, "commit", "-qm", "module");
  git(env.root, "init", "-q", "--bare", origin);
  git(env.canonical, "init", "-q", "-b", "main");
  git(env.canonical, "submodule", "add", "-q", module, "vendor/module");
  git(env.canonical, "commit", "-qm", "canonical");
  git(env.canonical, "remote", "add", "origin", origin);
  git(env.canonical, "push", "-q", "origin", "main");
  const [clean, untracked, inModule] = ["clean", "untracked", "in-module"].map(name => {
    const wt = join(env.wtRoot, name);
    git(env.canonical, "worktree", "add", "-q", "--detach", wt);
    git(wt, "submodule", "update", "-q", "--init");
    return wt;
  });
  writeFileSync(join(untracked, "notes"), "mine");
  writeFileSync(join(inModule, "vendor/module/notes"), "mine");

  const r = await runJanitor(env, { FERRYX_JANITOR_WORKTREE_MIN: "0", FERRYX_JANITOR_TMP_DIR: join(env.root, "tmp"), DRY_RUN: "0" });
  expect(r.code).toBe(0);
  expect([clean, untracked, inModule].map(wt => existsSync(wt))).toEqual([false, true, true]);
});

test("LRU budget pass evicts oldest recent build/<pkg>/<hash> units while keeping newest units and legacy build-script dirs", async () => {
  const env = setupJanitorEnv("lru-budget");
  const profile = join(env.wtRoot, ".target-slot-1", "debug");
  const payload = "x".repeat(256 * 1024); // ~256 KB per unit
  const hashes = ["0000000000000001", "0000000000000002", "0000000000000003", "0000000000000004"];
  const dirs = hashes.map((h, i) => {
    const dir = join(profile, "build", "ferryx", h);
    mkdirSync(join(dir, "out"), { recursive: true });
    writeFileSync(join(dir, "out", "blob"), payload);
    // All recent (< 1 hour old), so age-based 72h pruning skips them.
    const at = new Date(Date.now() - (hashes.length - i) * 60_000);
    utimesSync(join(dir, "out", "blob"), at, at);
    utimesSync(dir, at, at);
    return dir;
  });
  const legacyDir = join(profile, "build", "ring-aaaaaaaaaaaaaaaa");
  mkdirSync(join(legacyDir, "out"), { recursive: true });
  writeFileSync(join(legacyDir, "out", "legacy"), payload);
  writeFileSync(join(profile, ".cargo-lock"), "");

  // 4 build-dir units + 1 legacy unit = ~1320 KB total. Capping at 850 KB needs ~470 KB
  // reclaimed (~2 units), so the oldest two recent build-dir units are evicted and newest two stay.
  const r = await runJanitor(env, {
    FERRYX_JANITOR_TARGET_MAX_KB: "850",
    FERRYX_JANITOR_LOW_DISK_KB: "0",
    DRY_RUN: "0",
  });
  expect(r.code).toBe(0);
  expect(dirs.map(existsSync)).toEqual([false, false, true, true]);
  expect(existsSync(legacyDir)).toBe(true);
  expect(readFileSync(join(env.stateDir, "ferryx-janitor.log"), "utf8")).toContain("pruned-lru [");
});

test("stale fx-tmp scratch is pruned while fx-sccache-* state is preserved", async () => {
  const env = setupJanitorEnv("fx-tmp");
  const fxTmp = join(env.root, "fx-tmp");
  const oldScratch = join(fxTmp, "old-run-dir");
  const freshScratch = join(fxTmp, "fresh-run-dir");
  const sccState = join(fxTmp, "fx-sccache-s3-probe-1000");
  mkdirSync(oldScratch, { recursive: true });
  mkdirSync(freshScratch, { recursive: true });
  writeFileSync(join(oldScratch, "f"), "old");
  writeFileSync(join(freshScratch, "f"), "fresh");
  writeFileSync(sccState, "ok");
  makeOld(join(oldScratch, "f"), 5);
  makeOld(oldScratch, 5);
  makeOld(sccState, 10);

  const r = await runJanitor(env, {
    FERRYX_JANITOR_TMP_DIR: join(env.root, "tmp"),
    FERRYX_JANITOR_FX_TMP_DIR: fxTmp,
    DRY_RUN: "0",
  });
  expect(r.code).toBe(0);
  expect(existsSync(oldScratch)).toBe(false);
  expect(existsSync(freshScratch)).toBe(true);
  expect(existsSync(sccState)).toBe(true);
  expect(readFileSync(join(env.stateDir, "ferryx-janitor.log"), "utf8")).toContain("removed [fx-tmp]: count=1 ");
});

test("install-disk-janitor falls back to a single detached background loop when systemd user bus is unavailable", async () => {
  const root = mkTmp("fx-inst-fallback-");
  const home = join(root, "home");
  const binDir = join(root, "bin");
  const stateDir = join(root, "state");
  const runtimeDir = join(root, "runtime");
  mkdirSync(home, { recursive: true });
  mkdirSync(binDir, { recursive: true });
  mkdirSync(stateDir, { recursive: true });
  mkdirSync(runtimeDir, { recursive: true });

  const fakeJanitor = join(root, "ferryx-disk-janitor.sh");
  writeFileSync(fakeJanitor, "#!/usr/bin/env sh\nexit 0\n");
  // Stub systemctl that fails show-environment (Docker container without systemd user bus).
  writeFileSync(join(binDir, "systemctl"), '#!/usr/bin/env sh\necho "Failed to connect to bus" >&2\nexit 1\n', { mode: 0o755 });

  const installer = join(import.meta.dir, "lib", "install-disk-janitor.sh");
  const pidFile = join(stateDir, "ferryx-disk-janitor-loop.pid");
  const runInstaller = async () => {
    const proc = Bun.spawn(
      ["sh", installer, fakeJanitor, join(home, "code/ferryx"), join(home, "code/ferryx-wt"), join(home, "code/ferryx-wt/.target")],
      {
        env: {
          ...process.env,
          HOME: home,
          XDG_STATE_HOME: stateDir,
          XDG_RUNTIME_DIR: runtimeDir,
          CARGO_TARGET_DIR: join(home, "code/ferryx-wt/.target-slot-1"),
          FERRYX_JANITOR_INTERVAL_SECS: "60",
          PATH: `${binDir}:${process.env.PATH}`,
        },
        stdout: "pipe",
        stderr: "pipe",
      },
    );
    const [stdout, stderr, code] = await Promise.all([
      new Response(proc.stdout).text(),
      new Response(proc.stderr).text(),
      proc.exited,
    ]);
    return { code, stdout, stderr };
  };

  let loopPid = 0;
  try {
    const r1 = await runInstaller();
    expect(r1.code).toBe(0);
    expect(r1.stderr).toContain("started background janitor loop");
    expect(existsSync(pidFile)).toBe(true);
    loopPid = Number(readFileSync(pidFile, "utf8").trim());
    expect(loopPid).toBeGreaterThan(0);

    // Second run with unchanged scripts keeps the exact same loop running (idempotent).
    const r2 = await runInstaller();
    expect(r2.code).toBe(0);
    expect(r2.stderr).toContain(`background janitor loop already running (pid ${loopPid})`);
    expect(Number(readFileSync(pidFile, "utf8").trim())).toBe(loopPid);

    // On Linux, verify the loop's /proc/<pid>/environ does NOT carry CARGO_TARGET_DIR.
    const envPath = `/proc/${loopPid}/environ`;
    if (existsSync(envPath)) {
      const envText = readFileSync(envPath, "utf8");
      expect(envText).not.toContain("CARGO_TARGET_DIR=");
      expect(envText).not.toContain(".target-slot-1");
    }
  } finally {
    if (loopPid > 0) {
      try {
        process.kill(loopPid, "SIGTERM");
      } catch {}
    }
  }
});
