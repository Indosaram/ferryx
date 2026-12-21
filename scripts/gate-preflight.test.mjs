import { afterEach, expect, test } from "bun:test";
import { spawn } from "node:child_process";
import { chmodSync, copyFileSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

const SCRIPTS = import.meta.dir;
const PREFLIGHT_LIB = join(SCRIPTS, "lib", "gate-preflight.sh");
const SPLIT_LIB = join(SCRIPTS, "lib", "split-crates.sh");
const BUILD_REMOTE = join(SCRIPTS, "build-remote.sh");
const CLAIMS_LIB = join(SCRIPTS, "lib", "build-host-claims.sh");

const tempDirs = [];
afterEach(() => {
  while (tempDirs.length) rmSync(tempDirs.pop(), { recursive: true, force: true });
});

function mkTmp(prefix) {
  const dir = mkdtempSync(join(tmpdir(), prefix));
  tempDirs.push(dir);
  return dir;
}

function runBash(script, cwd, extraEnv = {}) {
  return new Promise(resolve => {
    const child = spawn("bash", ["-c", script], {
      cwd,
      env: { ...process.env, LC_ALL: "C", ...extraEnv },
    });
    let out = "";
    let err = "";
    child.stdout.on("data", d => (out += d));
    child.stderr.on("data", d => (err += d));
    child.on("close", code => resolve({ code, out, err }));
  });
}

function git(cwd, args) {
  const res = Bun.spawnSync(["git", "-C", cwd, ...args], { stdout: "pipe", stderr: "pipe" });
  if (res.exitCode !== 0) {
    throw new Error(`git ${args.join(" ")} failed: ${res.stderr.toString()}`);
  }
  return res.stdout.toString().trim();
}

function makeFixtureRepo(tName) {
  const root = mkTmp(`fx-preflight-${tName}-`);
  const repo = join(root, "repo");
  const bin = join(root, "bin");
  const log = join(root, "cargo.calls");
  mkdirSync(join(repo, "src-tauri", "src"), { recursive: true });
  mkdirSync(join(repo, "crates", "split-a", "src"), { recursive: true });
  mkdirSync(bin, { recursive: true });

  writeFileSync(join(repo, "src-tauri", "Cargo.toml"), '[package]\nname = "app"\nversion = "0.1.0"\n');
  writeFileSync(join(repo, "src-tauri", "src", "lib.rs"), "pub fn ok() {}\n");
  writeFileSync(join(repo, "crates", "split-a", "Cargo.toml"), '[package]\nname = "split-a"\nversion = "0.1.0"\n');
  writeFileSync(join(repo, "crates", "split-a", "src", "lib.rs"), "pub fn split_ok() {}\n");

  git(repo, ["init", "-q", "-b", "main"]);
  git(repo, ["config", "user.name", "test"]);
  git(repo, ["config", "user.email", "test@example.com"]);
  git(repo, ["add", "."]);
  git(repo, ["commit", "-q", "-m", "init"]);
  git(repo, ["update-ref", "refs/remotes/origin/main", "HEAD"]);

  // Fake cargo that records every invocation and simulates fmt / check / test outcomes via env.
  writeFileSync(
    join(bin, "cargo"),
    `#!/usr/bin/env bash
printf '%s\\n' "$*" >> "$CARGO_CALL_LOG"
sub="$1"
if [[ "$sub" == +* ]]; then shift; sub="$1"; fi
case "$sub" in
  fmt)
    if [ "\${FAKE_FMT_FAIL:-0}" = "1" ]; then
      if [ -n "\${FAKE_FMT_DIFF_HEADER:-}" ]; then
        echo "$FAKE_FMT_DIFF_HEADER"
        echo "-fn bad(){}"
        echo "+fn bad() {}"
      elif [ -n "\${FAKE_FMT_DIFF_FILE:-}" ]; then
        echo "Diff in $FAKE_FMT_DIFF_FILE:123:"
        echo "-fn bad(){}"
        echo "+fn bad() {}"
      else
        echo "Diff in src-tauri/src/lib.rs:1:"
      fi
      exit 1
    fi
    exit 0 ;;
  check)
    if [ "\${FAKE_CHECK_FAIL:-0}" = "1" ]; then
      echo "error[E0308]: mismatched types" >&2
      exit 101
    fi
    exit 0 ;;
  test|clippy|nextest)
    if [ -n "\${FAKE_FAIL_MANIFEST:-}" ]; then
      case "$*" in
        *"$FAKE_FAIL_MANIFEST"*) exit "\${FAKE_TEST_EXIT:-1}" ;;
      esac
    elif [ "\${FAKE_TEST_EXIT:-0}" != "0" ]; then
      exit "$FAKE_TEST_EXIT"
    fi
    echo "test result: ok."
    exit 0 ;;
esac
exit 0
`,
  );
  chmodSync(join(bin, "cargo"), 0o755);

  return { root, repo, bin, log };
}

test("preflight stops before check and test on rustfmt failure with exit 10", async () => {
  const { repo, bin, log } = makeFixtureRepo("fmt-fail");
  writeFileSync(join(repo, "src-tauri", "src", "lib.rs"), "pub fn changed() {}\n");
  const r = await runBash(
    `. '${SPLIT_LIB}' && . '${PREFLIGHT_LIB}' && fx_preflight_install_shim && cargo test --manifest-path src-tauri/Cargo.toml --lib -- foo`,
    repo,
    {
      PATH: `${bin}:${process.env.PATH}`,
      CARGO_CALL_LOG: log,
      FAKE_FMT_FAIL: "1",
      FAKE_FMT_DIFF_FILE: join(repo, "src-tauri", "src", "lib.rs"),
    },
  );
  expect(r.code).toBe(10);
  expect(r.err).toContain("rustfmt failed (exit 10)");
  const calls = readFileSync(log, "utf8").trim().split("\n");
  expect(calls.some(c => c.startsWith("fmt "))).toBe(true);
  expect(calls.some(c => c.startsWith("test "))).toBe(false);

  // Unresolvable diff path must also fail (never treated as ignorable unchanged file).
  writeFileSync(log, "");
  const rUnresolved = await runBash(
    `. '${SPLIT_LIB}' && . '${PREFLIGHT_LIB}' && fx_preflight_install_shim && cargo test --manifest-path src-tauri/Cargo.toml --lib`,
    repo,
    {
      PATH: `${bin}:${process.env.PATH}`,
      CARGO_CALL_LOG: log,
      FAKE_FMT_FAIL: "1",
      FAKE_FMT_DIFF_HEADER: "Diff in /nonexistent/path/lib.rs:42:",
    },
  );
  expect(rUnresolved.code).toBe(10);
});

test("preflight ignores pre-existing rustfmt diff on files unchanged vs origin/main", async () => {
  const { repo, bin, log } = makeFixtureRepo("fmt-unchanged");
  const r = await runBash(
    `. '${SPLIT_LIB}' && . '${PREFLIGHT_LIB}' && fx_preflight_install_shim && cargo test --manifest-path src-tauri/Cargo.toml --lib`,
    repo,
    {
      PATH: `${bin}:${process.env.PATH}`,
      CARGO_CALL_LOG: log,
      FAKE_FMT_FAIL: "1",
      FAKE_FMT_DIFF_FILE: join(repo, "src-tauri", "src", "lib.rs"),
    },
  );
  expect(r.code).toBe(0);
  expect(r.err).toContain("ignoring pre-existing rustfmt diff on unchanged files");
  const calls = readFileSync(log, "utf8").trim().split("\n");
  expect(calls.some(c => c.startsWith("test "))).toBe(true);
});

test("preflight stops before test on cargo check failure with exit 11 and forwards package/features", async () => {
  const { repo, bin, log } = makeFixtureRepo("check-fail");
  const r = await runBash(
    `. '${SPLIT_LIB}' && . '${PREFLIGHT_LIB}' && fx_preflight_install_shim && cargo test --manifest-path src-tauri/Cargo.toml --features server --lib -- my_test`,
    repo,
    {
      PATH: `${bin}:${process.env.PATH}`,
      CARGO_CALL_LOG: log,
      FAKE_CHECK_FAIL: "1",
    },
  );
  expect(r.code).toBe(11);
  expect(r.err).toContain("cargo check failed (exit 11");
  const calls = readFileSync(log, "utf8").trim().split("\n");
  expect(calls).toHaveLength(2);
  expect(calls[0]).toStartWith("fmt ");
  expect(calls[1]).toContain("check --manifest-path src-tauri/Cargo.toml --features server --profile test --lib");
  expect(calls.some(c => c.startsWith("test "))).toBe(false);
});

test("preflight runs fmt, check, and test when clean and propagates test exit code", async () => {
  const { repo, bin, log } = makeFixtureRepo("test-exit");
  const r = await runBash(
    `. '${SPLIT_LIB}' && . '${PREFLIGHT_LIB}' && fx_preflight_install_shim && cargo test --manifest-path src-tauri/Cargo.toml --lib`,
    repo,
    {
      PATH: `${bin}:${process.env.PATH}`,
      CARGO_CALL_LOG: log,
      FAKE_TEST_EXIT: "42",
    },
  );
  expect(r.code).toBe(42);
  const calls = readFileSync(log, "utf8").trim().split("\n");
  expect(calls.map(c => c.split(" ")[0])).toEqual(["fmt", "check", "test"]);
});

test("preflight opt-out (FERRYX_NO_PREFLIGHT=1 and build-remote --no-preflight) runs raw command", async () => {
  const { root, repo, bin, log } = makeFixtureRepo("opt-out");
  const r1 = await runBash(
    `. '${SPLIT_LIB}' && . '${PREFLIGHT_LIB}' && fx_preflight_install_shim && cargo test --manifest-path src-tauri/Cargo.toml --lib`,
    repo,
    {
      PATH: `${bin}:${process.env.PATH}`,
      CARGO_CALL_LOG: log,
      FERRYX_NO_PREFLIGHT: "1",
      FAKE_FMT_FAIL: "1",
      FAKE_CHECK_FAIL: "1",
    },
  );
  expect(r1.code).toBe(0);
  expect(readFileSync(log, "utf8").trim().split("\n")).toEqual([
    "test --manifest-path src-tauri/Cargo.toml --lib",
  ]);

  // Verify build-remote --no-preflight wires through without running preflight.
  const scriptsDir = join(root, "scripts");
  const lockDir = join(root, "locks");
  mkdirSync(join(scriptsDir, "lib"), { recursive: true });
  mkdirSync(join(scriptsDir, "sccache"), { recursive: true });
  mkdirSync(lockDir, { recursive: true });
  copyFileSync(BUILD_REMOTE, join(scriptsDir, "build-remote.sh"));
  copyFileSync(CLAIMS_LIB, join(scriptsDir, "lib", "build-host-claims.sh"));
  copyFileSync(PREFLIGHT_LIB, join(scriptsDir, "lib", "gate-preflight.sh"));
  copyFileSync(SPLIT_LIB, join(scriptsDir, "lib", "split-crates.sh"));
  writeFileSync(join(scriptsDir, "lib", "prune-shared-target.sh"), "");
  for (const f of ["install-host.sh", "sccache-wrap", "s3.toml"]) writeFileSync(join(scriptsDir, "sccache", f), "");
  writeFileSync(join(scriptsDir, "sccache", "ensure-host.sh"), "echo __FERRYX_SCCACHE_READY__\n");
  writeFileSync(join(scriptsDir, "sccache", "build-env.sh"), 'fx_scc_report() { exit "$1"; }\n');
  writeFileSync(
    join(scriptsDir, "pick-build-host.sh"),
    `#!/usr/bin/env bash
. "${join(scriptsDir, "lib", "build-host-claims.sh")}"
fx_claim_acquire stubhost "pid $FERRYX_BUILD_OWNER_PID" || exit 3
echo stubhost
`,
  );
  chmodSync(join(scriptsDir, "build-remote.sh"), 0o755);
  chmodSync(join(scriptsDir, "pick-build-host.sh"), 0o755);
  const roster = join(root, "roster");
  writeFileSync(roster, "stubhost ssh-unix stub-target\n");
  writeFileSync(
    join(bin, "ssh"),
    `#!/usr/bin/env bash
if [ "\${*: -1}" = "sh -s" ]; then cat >/dev/null; echo __FERRYX_SCCACHE_READY__; exit 0; fi
bash -l -s
`,
  );
  chmodSync(join(bin, "ssh"), 0o755);

  const log2 = join(root, "cargo2.calls");
  const r2 = await runBash(
    `"${join(scriptsDir, "build-remote.sh")}" --no-preflight optout -- cargo test --manifest-path "${join(repo, "src-tauri/Cargo.toml")}" --lib`,
    repo,
    {
      PATH: `${bin}:${process.env.PATH}`,
      FERRYX_BUILD_LOCKDIR: lockDir,
      FERRYX_BUILD_HOSTS_FILE: roster,
      FERRYX_BUILD_CLAIM_GRACE: "0",
      CARGO_CALL_LOG: log2,
      FAKE_FMT_FAIL: "1",
      FAKE_CHECK_FAIL: "1",
    },
  );
  expect(r2.code).toBe(0);
  expect(readFileSync(log2, "utf8").trim().split("\n")).toEqual([
    `test --manifest-path ${join(repo, "src-tauri/Cargo.toml")} --lib`,
  ]);
});

