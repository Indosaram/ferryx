import { afterEach, expect, test } from "bun:test";
import { spawn } from "node:child_process";
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, watch, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

// A gate runs this suite with the wrapper's own variables and exported function set.
for (const key of Object.keys(process.env)) {
  if (/^(FERRYX_(NO_PREFLIGHT|PREFLIGHT|CHECKOUT|SCCACHE|BATCH|SPLIT)|BASH_FUNC_cargo)/.test(key)) delete process.env[key];
}

const SCRIPTS = import.meta.dir;
const FARM_TEST = join(SCRIPTS, "farm-test.sh");

const tempDirs = [];
const activeChildGroups = new Set();
afterEach(() => {
  for (const pid of activeChildGroups) {
    try {
      process.kill(-pid, "SIGKILL");
    } catch {}
  }
  activeChildGroups.clear();
  while (tempDirs.length) rmSync(tempDirs.pop(), { recursive: true, force: true });
});

function cleanChildEnv(extra) {
  const env = { ...process.env, ...extra };
  delete env.CARGO_TARGET_DIR;
  delete env.CARGO_BUILD_TARGET_DIR;
  delete env.FERRYX_SHARED_TARGET;
  return env;
}

function mkTmp(prefix) {
  const dir = mkdtempSync(join(tmpdir(), prefix));
  tempDirs.push(dir);
  return dir;
}

function git(cwd, args) {
  const res = Bun.spawnSync(["git", "-C", cwd, ...args], { stdout: "pipe", stderr: "pipe" });
  if (res.exitCode !== 0) {
    throw new Error(`git ${args.join(" ")} failed: ${res.stderr.toString()}`);
  }
  return res.stdout.toString().trim();
}

function setupBatchGitFixture(name) {
  const root = mkTmp(`fx-batch-${name}-`);
  const origin = join(root, "origin.git");
  const repo = join(root, "repo");
  const wtRoot = join(root, "wt");
  const logDir = join(root, "logs");
  const bin = join(root, "bin");
  const callsLog = join(root, "gh.calls");

  mkdirSync(wtRoot, { recursive: true });
  mkdirSync(logDir, { recursive: true });
  mkdirSync(bin, { recursive: true });

  Bun.spawnSync(["git", "init", "--bare", "-q", "-b", "main", origin]);
  git(root, ["clone", "-q", origin, repo]);
  git(repo, ["config", "user.name", "test"]);
  git(repo, ["config", "user.email", "test@example.com"]);
  writeFileSync(join(repo, "shared.txt"), "base\n");
  git(repo, ["add", "shared.txt"]);
  git(repo, ["commit", "-q", "-m", "base"]);
  git(repo, ["push", "-q", "origin", "main"]);
  const mainSha = git(repo, ["rev-parse", "HEAD"]);

  // Compatible branch A
  git(repo, ["checkout", "-q", "-b", "feat/a", mainSha]);
  writeFileSync(join(repo, "a.txt"), "from a\n");
  git(repo, ["add", "a.txt"]);
  git(repo, ["commit", "-q", "-m", "feat a"]);
  git(repo, ["push", "-q", "origin", "feat/a"]);

  // Compatible branch B
  git(repo, ["checkout", "-q", "-b", "feat/b", mainSha]);
  writeFileSync(join(repo, "b.txt"), "from b\n");
  git(repo, ["add", "b.txt"]);
  git(repo, ["commit", "-q", "-m", "feat b"]);
  git(repo, ["push", "-q", "origin", "feat/b"]);

  // Conflicting branch C (edits shared.txt)
  git(repo, ["checkout", "-q", "-b", "feat/conflict", mainSha]);
  writeFileSync(join(repo, "shared.txt"), "conflict C\n");
  git(repo, ["add", "shared.txt"]);
  git(repo, ["commit", "-q", "-m", "conflict c"]);
  git(repo, ["push", "-q", "origin", "feat/conflict"]);

  // Conflicting branch D (also edits shared.txt differently)
  git(repo, ["checkout", "-q", "-b", "feat/conflict2", mainSha]);
  writeFileSync(join(repo, "shared.txt"), "conflict D\n");
  git(repo, ["add", "shared.txt"]);
  git(repo, ["commit", "-q", "-m", "conflict d"]);
  git(repo, ["push", "-q", "origin", "feat/conflict2"]);

  git(repo, ["checkout", "-q", "main"]);

  // Stub gh CLI that inspects git origin refs at dispatch time and tracks calls.
  writeFileSync(
    join(bin, "gh"),
    `#!/usr/bin/env bash
set -eu
sub="$1 $2"
shift 2
case "$sub" in
  "workflow run")
    ref="" cmd="" tag=""
    while [ $# -gt 0 ]; do
      case "$1" in
        -f)
          kv="$2"
          case "$kv" in
            ref=*) ref="\${kv#ref=}" ;;
            cmd=*) cmd="\${kv#cmd=}" ;;
            tag=*) tag="\${kv#tag=}" ;;
          esac
          shift 2 ;;
        *) shift ;;
      esac
    done
    # Capture remote ci/* refs visible on origin at the instant dispatch happens.
    ci_seen=$(git -C "$TEST_ORIGIN" for-each-ref --format='%(refname:short)' refs/heads/ci/ | tr '\n' ',')
    printf 'dispatch ref=%s tag=%s cmd=%s ci_seen=%s\\n' "$ref" "$tag" "$cmd" "$ci_seen" >> "$GH_CALLS_LOG"
    echo "$tag" > "$GH_STATE_DIR/last_tag"
    echo "$ref" > "$GH_STATE_DIR/last_ref"
    ;;
  "run list")
    tag=$(cat "$GH_STATE_DIR/last_tag")
    echo "1001"
    ;;
  "run view")
    # Handle --json status / --json conclusion / --log / --json jobs
    ref=$(cat "$GH_STATE_DIR/last_ref")
    if [ -n "\${GH_SIGNAL_READY:-}" ] && [ ! -e "$GH_SIGNAL_READY" ]; then
      : > "$GH_SIGNAL_READY"
      tail -f /dev/null
    fi
    conclusion="success"
    # A ci ref of one merged input fails when that input is listed.
    if [[ "$ref" == ci/* ]]; then
      echo "$ref" >"$GH_STATE_DIR/dispatched"
      subjects=$(git -C "$TEST_ORIGIN" log --format=%s "$ref" 2>/dev/null)
      if [ "$(grep -c '^ci(batch): merge ' <<<"$subjects")" = 1 ]; then
        ref=$(sed -n 's/^ci(batch): merge //p' <<<"$subjects")
      fi
    fi
    if [ -n "\${GH_FAIL_REFS:-}" ]; then
      case ",$GH_FAIL_REFS," in
        *",$ref,"*) conclusion="failure" ;;
      esac
    fi
    if [ "\${GH_FAIL_CI:-0}" = "1" ] && [[ "$ref" == ci/* ]]; then
      conclusion="failure"
    fi
    for a in "$@"; do
      case "$a" in
        .status) echo "completed"; exit 0 ;;
        .conclusion) echo "$conclusion"; exit 0 ;;
        --log)
          if [ "$conclusion" = "success" ]; then
            echo "== farm-test cmd_seconds=1 exit=0"
          else
            echo "== farm-test cmd_seconds=1 exit=1"
          fi
          exit 0 ;;
      esac
    done
    if [[ "$*" == *"jobs"* ]]; then
      echo "WALL: 2026-12-22T00:00:00Z -> 2026-12-22T00:00:01Z"
    fi
    ;;
esac
`,
  );
  chmodSync(join(bin, "gh"), 0o755);

  const stateDir = join(root, "gh-state");
  mkdirSync(stateDir, { recursive: true });
  return { root, origin, repo, wtRoot, logDir, bin, callsLog, stateDir, mainSha };
}

function runFarmTest(repo, args, env) {
  return new Promise(resolve => {
    const child = spawn("bash", [FARM_TEST, ...args], {
      cwd: repo,
      env: { ...process.env, LC_ALL: "C", ...env },
    });
    let out = "";
    let err = "";
    child.stdout.on("data", d => (out += d));
    child.stderr.on("data", d => (err += d));
    child.on("close", code => resolve({ code, out, err }));
  });
}

test("batch gate merges compatible refs onto origin/main, pushes ci/* ref, runs once, and cleans up", async () => {
  const f = setupBatchGitFixture("pass");
  const r = await runFarmTest(
    f.repo,
    ["--ref", "feat/a", "--ref", "feat/b", "--logdir", f.logDir, "--", "cargo test --lib"],
    {
      PATH: `${f.bin}:${process.env.PATH}`,
      TEST_ORIGIN: f.origin,
      GH_CALLS_LOG: f.callsLog,
      GH_STATE_DIR: f.stateDir,
      FERRYX_BATCH_WT_ROOT: f.wtRoot,
      FERRYX_FARM_POLL_INTERVAL: "0",
    },
  );
  expect(r.code).toBe(0);
  expect(r.out).toContain("batch-gate: PASS");

  const calls = readFileSync(f.callsLog, "utf8").trim().split("\n");
  expect(calls).toHaveLength(1);
  expect(calls[0]).toContain("ref=ci/batch-");
  expect(calls[0]).toContain("ci_seen=ci/batch-");

  // Temporary ci/* ref and throwaway worktree must be cleaned up, and main untouched.
  expect(git(f.origin, ["for-each-ref", "--format=%(refname:short)", "refs/heads/ci/"])).toBe("");
  expect(git(f.repo, ["rev-parse", "main"])).toBe(f.mainSha);
  expect(git(f.repo, ["worktree", "list", "--porcelain"])).not.toContain("/batch-");
});

test("batch gate merges onto origin's current main, not the copy this clone last fetched", async () => {
  const f = setupBatchGitFixture("stale-base");
  const other = join(f.root, "other");
  git(f.root, ["clone", "-q", f.origin, other]);
  git(other, ["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "newer main"]);
  git(other, ["push", "-q", "origin", "main"]);
  const newer = git(other, ["rev-parse", "HEAD"]);
  const resolve = (ref, env = {}) => {
    const r = Bun.spawnSync(["bash", "-c", `. '${join(SCRIPTS, "lib", "batch-gate.sh")}'; fx_batch_resolve_ref '${f.repo}' '${ref}'`], { env: { ...process.env, ...env } });
    return { sha: r.stdout.toString().trim(), err: r.stderr.toString() };
  };
  expect(resolve("origin/main", { FERRYX_BATCH_FETCH: "0" }).sha).toBe(f.mainSha);

  const r = await runFarmTest(
    f.repo,
    ["--ref", "feat/a", "--ref", "feat/b", "--logdir", f.logDir, "--", "cargo test --lib"],
    {
      PATH: `${f.bin}:${process.env.PATH}`,
      TEST_ORIGIN: f.origin,
      GH_CALLS_LOG: f.callsLog,
      GH_STATE_DIR: f.stateDir,
      FERRYX_BATCH_WT_ROOT: f.wtRoot,
      FERRYX_FARM_POLL_INTERVAL: "0",
    },
  );
  expect(r.code).toBe(0);
  expect(r.out).toContain(newer);
  // An attribution rerun keeps to the commit the batch tested.
  expect(resolve("origin/main", { FERRYX_BATCH_PINNED_REFS: `feat/a=${newer} origin/main=${f.mainSha}` }).sha).toBe(f.mainSha);

  git(f.repo, ["remote", "set-url", "origin", join(f.root, "gone.git")]);
  const offline = resolve("origin/main");
  expect(offline.sha).toBe(newer);
  expect(offline.err).toContain("origin/main");
});

test("batch gate conflict names the conflicting ref and files and exits 12 without pushing or updating main", async () => {
  const f = setupBatchGitFixture("conflict");
  const r = await runFarmTest(
    f.repo,
    ["--refs", "feat/conflict,feat/conflict2", "--logdir", f.logDir, "--", "cargo test --lib"],
    {
      PATH: `${f.bin}:${process.env.PATH}`,
      TEST_ORIGIN: f.origin,
      GH_CALLS_LOG: f.callsLog,
      GH_STATE_DIR: f.stateDir,
      FERRYX_BATCH_WT_ROOT: f.wtRoot,
    },
  );
  expect(r.code).toBe(12);
  expect(r.err).toContain("feat/conflict2");
  expect(r.err).toContain("shared.txt");
  expect(existsSync(f.callsLog)).toBe(false);
  expect(git(f.origin, ["for-each-ref", "--format=%(refname:short)", "refs/heads/ci/"])).toBe("");
  expect(git(f.repo, ["rev-parse", "main"])).toBe(f.mainSha);
  expect(git(f.repo, ["worktree", "list", "--porcelain"])).not.toContain("/batch-");
});

test("batch gate failure reports tested revision without guessing culprit, and --attribute reruns per ref", async () => {
  const f = setupBatchGitFixture("fail-attr");
  const rNoAttr = await runFarmTest(
    f.repo,
    ["--ref", "feat/a", "--ref", "feat/b", "--logdir", f.logDir, "--", "cargo test --lib"],
    {
      PATH: `${f.bin}:${process.env.PATH}`,
      TEST_ORIGIN: f.origin,
      GH_CALLS_LOG: f.callsLog,
      GH_STATE_DIR: f.stateDir,
      FERRYX_BATCH_WT_ROOT: f.wtRoot,
      FERRYX_FARM_POLL_INTERVAL: "0",
      GH_FAIL_CI: "1",
    },
  );
  expect(rNoAttr.code).toBe(1);
  expect(rNoAttr.err).toMatch(/batch-gate: FAILED \(exit 1\) testing merged revision [0-9a-f]{40}/);
  expect(rNoAttr.err).toContain("culprit not guessed");
  expect(readFileSync(f.callsLog, "utf8").trim().split("\n")).toHaveLength(1);
  expect(git(f.origin, ["for-each-ref", "--format=%(refname:short)", "refs/heads/ci/"])).toBe("");

  writeFileSync(f.callsLog, "");
  const rAttr = await runFarmTest(
    f.repo,
    ["--ref", "feat/a", "--ref", "feat/b", "--attribute", "--logdir", f.logDir, "--", "cargo test --lib -- specific"],
    {
      PATH: `${f.bin}:${process.env.PATH}`,
      TEST_ORIGIN: f.origin,
      GH_CALLS_LOG: f.callsLog,
      GH_STATE_DIR: f.stateDir,
      FERRYX_BATCH_WT_ROOT: f.wtRoot,
      FERRYX_FARM_POLL_INTERVAL: "0",
      GH_FAIL_CI: "1",
      GH_FAIL_REFS: "feat/b",
    },
  );
  expect(rAttr.code).toBe(1);
  expect(rAttr.err).toContain("PASS  feat/a");
  expect(rAttr.err).toContain("FAIL  feat/b");
  const calls = readFileSync(f.callsLog, "utf8").trim().split("\n");
  expect(calls).toHaveLength(3);
  expect(calls[1]).toContain("ref=ci/batch-");
  expect(calls[1]).toContain("cmd=cargo test --lib -- specific");
  expect(calls[2]).toContain("ref=ci/batch-");
  // Each attribution ref is merged onto the exact base commit the batch used.
  expect(rAttr.err.split(`merged 1 refs onto ${f.mainSha} (${f.mainSha})`)).toHaveLength(3);
  expect(git(f.origin, ["for-each-ref", "--format=%(refname:short)", "refs/heads/ci/"])).toBe("");
});

test("attribution calls a ref failing only when its command ran", () => {
  const line = (...args) => Bun.spawnSync(["bash", "-c", `. '${join(SCRIPTS, "lib", "batch-gate.sh")}'; fx_batch_attribution feat/a abc "$@"`, "-", ...args]).stdout.toString().trim().split("  ")[0];
  expect(["0", "1", "10", "101", "124", "2", "3", "13", "75", "12"].map(rc => line(rc))).toEqual(["PASS", "FAIL", "FAIL", "FAIL", "FAIL", "FAIL", "NOT RUN", "NOT RUN", "NOT RUN", "CONFLICT"]);
  expect([line("1", "not-run"), line("12", "not-run"), line("1", "")]).toEqual(["NOT RUN", "CONFLICT", "FAIL"]);
});

test("batch gate cleans up throwaway worktree and temporary ci/* ref on SIGTERM", async () => {
  const f = setupBatchGitFixture("sigterm");
  const readyFile = join(f.root, "ready.flag");

  const child = spawn(
    "bash",
    [FARM_TEST, "--ref", "feat/a", "--ref", "feat/b", "--logdir", f.logDir, "--", "cargo test --lib"],
    {
      cwd: f.repo,
      detached: true,
      env: {
        ...process.env,
        LC_ALL: "C",
        PATH: `${f.bin}:${process.env.PATH}`,
        TEST_ORIGIN: f.origin,
        GH_CALLS_LOG: f.callsLog,
        GH_STATE_DIR: f.stateDir,
        GH_SIGNAL_READY: readyFile,
        FERRYX_BATCH_WT_ROOT: f.wtRoot,
      },
    },
  );

  await new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error("timed out waiting for readyFile")), 15000);
    const watcher = watch(f.root, (_, filename) => {
      if (filename === "ready.flag" || existsSync(readyFile)) {
        clearTimeout(timer);
        watcher.close();
        resolve();
      }
    });
    if (existsSync(readyFile)) {
      clearTimeout(timer);
      watcher.close();
      resolve();
    }
  });

  // Ensure temporary ci/* ref and worktree exist while the gate is running.
  expect(git(f.origin, ["for-each-ref", "--format=%(refname:short)", "refs/heads/ci/"])).toStartWith("ci/batch-");
  expect(git(f.repo, ["worktree", "list", "--porcelain"])).toContain("/batch-");

  process.kill(-child.pid, "SIGTERM");
  const code = await new Promise(resolve => child.on("close", c => resolve(c)));
  expect(code).not.toBe(0);

  expect(git(f.origin, ["for-each-ref", "--format=%(refname:short)", "refs/heads/ci/"])).toBe("");
  expect(git(f.repo, ["worktree", "list", "--porcelain"])).not.toContain("/batch-");
  expect(git(f.repo, ["rev-parse", "main"])).toBe(f.mainSha);
});

test("build-remote batch mode exits 12 on conflict before claiming host and --attribute releases claim before reruns", async () => {
  const f = setupBatchGitFixture("build-remote");
  const scriptsDir = join(f.root, "scripts");
  const lockDir = join(f.root, "locks");
  const sBin = join(f.root, "sbin");
  const sshLog = join(f.root, "ssh.calls");
  mkdirSync(join(scriptsDir, "lib"), { recursive: true });
  mkdirSync(join(scriptsDir, "sccache"), { recursive: true });
  mkdirSync(lockDir, { recursive: true });
  mkdirSync(sBin, { recursive: true });

  for (const name of ["build-remote.sh"]) {
    const src = join(SCRIPTS, name);
    writeFileSync(join(scriptsDir, name), readFileSync(src));
    chmodSync(join(scriptsDir, name), 0o755);
  }
  for (const libName of ["build-host-claims.sh", "batch-gate.sh", "gate-preflight.sh", "split-crates.sh", "batch-setup.sh", "test-env.sh", "test-inputs.txt"]) {
    writeFileSync(join(scriptsDir, "lib", libName), readFileSync(join(SCRIPTS, "lib", libName)));
  }
  writeFileSync(join(scriptsDir, "lib", "prune-shared-target.sh"), "");
  for (const file of ["install-host.sh", "sccache-wrap", "s3.toml"]) writeFileSync(join(scriptsDir, "sccache", file), "");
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
  chmodSync(join(scriptsDir, "pick-build-host.sh"), 0o755);
  const roster = join(f.root, "roster");
  writeFileSync(roster, "stubhost ssh-unix stub-target\n");

  writeFileSync(
    join(sBin, "ssh"),
    `#!/usr/bin/env bash
if [ "\${*: -1}" = "sh -s" ]; then cat >/dev/null; echo __FERRYX_SCCACHE_READY__; exit 0; fi
cat >>"$SSH_CALLS_LOG.scripts"
echo "ssh_call" >> "$SSH_CALLS_LOG"
count=$(wc -l < "$SSH_CALLS_LOG" | tr -d ' ')
if [ "$count" -eq 1 ]; then
  echo "__FERRYX_EXIT__1"
elif [ "$count" -eq 2 ]; then
  echo "__FERRYX_EXIT__0"
else
  echo "__FERRYX_EXIT__7"
fi
`,
  );
  chmodSync(join(sBin, "ssh"), 0o755);

  const runBR = args =>
    new Promise(resolve => {
      const child = spawn("bash", [join(scriptsDir, "build-remote.sh"), ...args], {
        cwd: f.repo,
        detached: true,
        env: cleanChildEnv({
          LC_ALL: "C",
          PATH: `${sBin}:${process.env.PATH}`,
          FERRYX_BUILD_LOCKDIR: lockDir,
          FERRYX_BUILD_HOSTS_FILE: roster,
          FERRYX_BUILD_CLAIM_GRACE: "0",
          FERRYX_BATCH_WT_ROOT: f.wtRoot,
          FERRYX_BATCH_REMOTE_CHECKOUT: "0",
          SSH_CALLS_LOG: sshLog,
        }),
      });
      if (child.pid) activeChildGroups.add(child.pid);
      let out = "";
      let err = "";
      child.stdout.on("data", d => (out += d));
      child.stderr.on("data", d => (err += d));
      child.on("close", code => {
        if (child.pid) activeChildGroups.delete(child.pid);
        resolve({ code, out, err });
      });
    });

  // 1) Conflict exits 12 before claiming host or invoking ssh.
  const rConflict = await runBR(["--refs", "feat/conflict,feat/conflict2", "c-slug", "--", "true"]);
  expect(rConflict.code).toBe(12);
  expect(rConflict.err).toContain("feat/conflict2");
  expect(rConflict.err).toContain("shared.txt");
  expect(existsSync(sshLog)).toBe(false);

  // 2) Failed batch with --attribute runs merged + 2 individual reruns on single-host roster.
  const rAttr = await runBR(["--no-preflight", "--ref", "feat/a", "--ref", "feat/b", "--attribute", "b-slug", "--", "true"]);
  expect(rAttr.code).toBe(1);
  expect(rAttr.err).toContain("culprit not guessed");
  expect(rAttr.err).toContain("PASS  feat/a");
  expect(rAttr.err).toContain("FAIL  feat/b");
  expect(readFileSync(sshLog, "utf8").trim().split("\n")).toHaveLength(3);
  // The merged run and both reruns compare against the exact base commit.
  const base = git(f.repo, ["rev-parse", "origin/main"]);
  const sent = readFileSync(`${sshLog}.scripts`, "utf8");
  expect(sent.match(new RegExp(`export FERRYX_PREFLIGHT_BASE=[^;]*${base}`, "g"))).toHaveLength(3);
  expect(rAttr.err.match(/merged 1 refs onto/g)).toHaveLength(2);
  expect(git(f.origin, ["for-each-ref", "--format=%(refname:short)", "refs/heads/ci/"])).toBe("");

  // 3) A codespace that is not provisioned yet is provisioned at the merged commit.
  git(f.root, ["init", "-q"]);
  writeFileSync(join(scriptsDir, "lib", "linux-build-provision.sh"), "");
  writeFileSync(roster, "stubhost codespace o/r\n");
  writeFileSync(
    join(sBin, "gh"),
    `#!/usr/bin/env bash
case "$*" in
  "codespace create"*) echo cs-1 ;;
  *fx-provision.sh*) cat >/dev/null; printf '%s\\n' "$*" >"$SSH_CALLS_LOG.provision"; echo __FERRYX_PROVISIONED__ ;;
  *"sh -s") cat >/dev/null; echo __FERRYX_SCCACHE_READY__ ;;
  *"bash -l") cat >/dev/null; echo __FERRYX_EXIT__0 ;;
esac
`,
  );
  chmodSync(join(sBin, "gh"), 0o755);
  const rCodespace = await runBR(["--no-preflight", "--ref", "feat/a", "cs-slug", "--", "true"]);
  expect([rCodespace.code, rCodespace.err]).toEqual([0, expect.any(String)]);
  expect(readFileSync(`${sshLog}.provision`, "utf8")).toContain(`'${git(f.repo, ["rev-parse", "feat/a"])}'`);

  // A codespace that cannot be created never starts the command.
  writeFileSync(join(sBin, "gh"), "#!/bin/sh\nexit 1\n");
  expect((await runBR(["--no-preflight", "--ref", "feat/a", "cs-slug", "--", "true"])).code).toBe(13);

  // 4) A cloud box whose setup fails never starts the command; the command's own status passes through.
  const box = join(f.root, "box");
  mkdirSync(box);
  writeFileSync(roster, "stubhost cloud stub\n");
  // The launch returns once the detached job has ended, and a poll without its rc file fails.
  writeFileSync(
    join(sBin, "ferryx-cli"),
    `#!/usr/bin/env bash
export HOME="${box}"
cmd="\${*: -1}"
case "$1 $2" in
  "cloud acquire") echo '{"machine":"box-1","leaseId":"lease-1"}' ;;
  "cloud exec")
    case "$cmd" in
      *"nohup setsid"*)
        rm -f "$HOME/ended"; mkfifo "$HOME/ended"
        bash -c "$cmd" && { if command -v timeout >/dev/null 2>&1; then timeout 15 cat "$HOME/ended"; else cat "$HOME/ended"; fi; } ;;
      *"fxjob/rc"*) [ -e "$HOME/fxjob/rc" ] && bash -c "$cmd" ;;
      *) bash -c "$cmd" ;;
    esac ;;
esac
`,
  );
  writeFileSync(join(sBin, "setsid"), '#!/bin/sh\ntrap \'echo ended >"$HOME/ended"\' EXIT\n"$@"\n');
  writeFileSync(join(sBin, "sleep"), "#!/bin/sh\n");
  for (const stub of ["ferryx-cli", "setsid", "sleep"]) chmodSync(join(sBin, stub), 0o755);
  const checkout = `rm -rf "$3"; git clone -q '${f.origin}' "$3"`;
  for (const [provision, sccache, code, log] of [
    ["exit 1", "", 13, "== provision"],
    [checkout, "", 13, "batch-gate: cloud HEAD"],
    [`${checkout} && git -C "$3" checkout -q "$2"`, "exit 6", 6, "== sccache"],
    [`${checkout} && git -C "$3" checkout -q "$2"`, "", 7, "== command"],
  ]) {
    writeFileSync(join(scriptsDir, "lib", "linux-build-provision.sh"), `${provision}\n`);
    writeFileSync(join(scriptsDir, "sccache", "ensure-host.sh"), `${sccache}\n`);
    const r = await runBR(["--no-preflight", "--ref", "feat/a", "cl-slug", "--", "bash", "-c", "exit 7"]);
    expect([r.code, r.out]).toEqual([code, expect.stringContaining(log)]);
    expect(r.out.includes("== command")).toBe(code === 7);
  }
  rmSync(join(sBin, "sleep"));

  // 5) A rerun that finds no idle host says nothing about its ref.
  writeFileSync(roster, "stubhost ssh-unix stub-target\n");
  rmSync(sshLog);
  const picker = join(scriptsDir, "pick-build-host.sh");
  writeFileSync(picker, readFileSync(picker, "utf8").replace("\n", `\n[ ! -e "${f.root}/picked" ] || exit 3\n: >"${f.root}/picked"\n`));
  const rNoHost = await runBR(["--no-preflight", "--ref", "feat/a", "--ref", "feat/b", "--attribute", "n-slug", "--", "true"]);
  expect(rNoHost.code).toBe(1);
  for (const ref of ["feat/a", "feat/b"]) expect(rNoHost.err).toMatch(new RegExp(`NOT RUN  ${ref} .*exit 3`));
  expect(rNoHost.err).not.toContain("FAIL  ");
  expect(rNoHost.err).not.toContain("merge interaction");
}, 20_000);

test("build-remote batch mode checks out exact FX_BATCH_MERGED_SHA (never FETCH_HEAD) and fails closed if clone missing", async () => {
  const f = setupBatchGitFixture("remote-sha");
  const scriptsDir = join(f.root, "scripts");
  const lockDir = join(f.root, "locks");
  const sBin = join(f.root, "sbin");
  const remoteHome = join(f.root, "remote-home");
  mkdirSync(join(scriptsDir, "lib"), { recursive: true });
  mkdirSync(join(scriptsDir, "sccache"), { recursive: true });
  mkdirSync(lockDir, { recursive: true });
  mkdirSync(sBin, { recursive: true });
  mkdirSync(remoteHome, { recursive: true });

  writeFileSync(join(scriptsDir, "build-remote.sh"), readFileSync(join(SCRIPTS, "build-remote.sh")));
  chmodSync(join(scriptsDir, "build-remote.sh"), 0o755);
  for (const libName of ["build-host-claims.sh", "batch-gate.sh", "gate-preflight.sh", "split-crates.sh", "batch-setup.sh", "test-env.sh", "test-inputs.txt"]) {
    writeFileSync(join(scriptsDir, "lib", libName), readFileSync(join(SCRIPTS, "lib", libName)));
  }
  writeFileSync(join(scriptsDir, "lib", "prune-shared-target.sh"), "");
  for (const file of ["install-host.sh", "sccache-wrap", "s3.toml"]) writeFileSync(join(scriptsDir, "sccache", file), "");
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
  chmodSync(join(scriptsDir, "pick-build-host.sh"), 0o755);
  const roster = join(f.root, "roster");
  writeFileSync(roster, "stubhost ssh-unix stub-target\n");

  writeFileSync(
    join(sBin, "ssh"),
    `#!/usr/bin/env bash
if [ "\${*: -1}" = "sh -s" ]; then cat >/dev/null; echo __FERRYX_SCCACHE_READY__; exit 0; fi
HOME="${remoteHome}" bash -l -s
`,
  );
  chmodSync(join(sBin, "ssh"), 0o755);

  const runBR = args =>
    new Promise(resolve => {
      const child = spawn("bash", [join(scriptsDir, "build-remote.sh"), ...args], {
        cwd: f.repo,
        detached: true,
        env: cleanChildEnv({
          LC_ALL: "C",
          PATH: `${sBin}:${process.env.PATH}`,
          FERRYX_BUILD_LOCKDIR: lockDir,
          FERRYX_BUILD_HOSTS_FILE: roster,
          FERRYX_BUILD_CLAIM_GRACE: "0",
          FERRYX_BATCH_WT_ROOT: f.wtRoot,
        }),
      });
      if (child.pid) activeChildGroups.add(child.pid);
      let out = "";
      let err = "";
      child.stdout.on("data", d => (out += d));
      child.stderr.on("data", d => (err += d));
      child.on("close", code => {
        if (child.pid) activeChildGroups.delete(child.pid);
        resolve({ code, out, err });
      });
    });

  // 1) Missing remote clone must fail loudly instead of silently running in $HOME.
  const rMissing = await runBR(["--no-preflight", "--ref", "feat/a", "--ref", "feat/b", "no-clone", "--", "pwd"]);
  expect(rMissing.code).toBe(13);
  expect(rMissing.out + rMissing.err).toContain("no canonical clone with origin found");

  // 2) With remote canonical clone present, worktree checks out exact merged SHA and cleans up.
  mkdirSync(join(remoteHome, "code", "ferryx-wt"), { recursive: true });
  const remoteClone = join(remoteHome, "code", "ferryx");
  git(join(remoteHome, "code"), ["clone", "-q", f.origin, "ferryx"]);
  const rOk = await runBR([
    "--no-preflight",
    "--ref",
    "feat/a",
    "--ref",
    "feat/b",
    "ok-clone",
    "--",
    "bash",
    "-c",
    "test -f a.txt && test -f b.txt && git rev-parse HEAD",
  ]);
  expect(rOk.code).toBe(0);
  expect(rOk.out + rOk.err).toContain("batch-gate: remote testing ");
  expect(git(remoteClone, ["worktree", "list", "--porcelain"])).not.toContain("/batch-");
});

test("SIGTERM during the ci ref push leaves no ref on origin", async () => {
  const f = setupBatchGitFixture("term-push");
  const pushed = join(f.root, "pushed");
  // The first receive (the ci ref) stalls after the ref exists, while the client still waits.
  writeFileSync(join(f.origin, "hooks", "post-receive"), `#!/bin/sh\ncat >/dev/null\n[ -e '${pushed}' ] && exit 0\ntouch '${pushed}'\nsleep 2\n`);
  chmodSync(join(f.origin, "hooks", "post-receive"), 0o755);
  const started = new Promise(resolve => {
    const watcher = watch(f.root, () => existsSync(pushed) && (watcher.close(), resolve()));
  });
  const child = spawn("bash", ["-c", `. '${join(SCRIPTS, "lib", "batch-gate.sh")}'
trap 'fx_batch_cleanup' EXIT
trap 'fx_batch_cleanup; exit 143' TERM
FERRYX_BATCH_WT_ROOT='${f.wtRoot}' fx_batch_prepare '${f.repo}' origin/main 1 feat/a`]);
  const closed = new Promise(resolve => child.on("close", resolve));
  await started;
  child.kill("SIGTERM");
  expect(await closed).toBe(143);
  expect(git(f.origin, ["for-each-ref", "--format=%(refname:short)", "refs/heads/ci/"])).toBe("");
});

test("batch worktree setup builds ui and FFmpeg in the worktree and reports failure as 13", async () => {
  const f = setupBatchGitFixture("setup");
  const bin = join(f.root, "setup-bin");
  const wt = join(f.root, "setup-wt");
  const calls = join(f.root, "bun.calls");
  for (const d of [bin, join(wt, "src-tauri"), join(wt, "scripts"), join(wt, "ui")]) mkdirSync(d, { recursive: true });
  for (const file of ["src-tauri/Cargo.toml", "scripts/fetch-ffmpeg.mjs", "ui/package.json"]) writeFileSync(join(wt, file), "");
  writeFileSync(join(bin, "bun"), '#!/bin/sh\necho "$*" >>"$BUN_CALLS"\nexit "${BUN_EXIT:-0}"\n');
  chmodSync(join(bin, "bun"), 0o755);
  const setup = exit =>
    Bun.spawnSync(["sh", "-c", `. '${join(SCRIPTS, "lib", "batch-setup.sh")}' && fx_batch_setup '${f.repo}' '${wt}'`], {
      env: { ...process.env, PATH: `${bin}:${process.env.PATH}`, BUN_CALLS: calls, BUN_EXIT: exit },
    });
  expect(setup("0").exitCode).toBe(0);
  expect(readFileSync(calls, "utf8")).toContain("scripts/fetch-ffmpeg.mjs");
  expect(readFileSync(calls, "utf8")).toContain("run --cwd ui build");
  const failed = setup("1");
  expect(failed.exitCode).toBe(13);
  expect(failed.stderr.toString()).toContain("setup failed (exit 13)");
});

test("every failing batch setup step stops the setup with 13", () => {
  const f = setupBatchGitFixture("setup-steps");
  const bin = join(f.root, "setup-bin");
  const wt = join(f.root, "setup-wt");
  const clone = join(f.root, "setup-clone");
  const calls = join(f.root, "steps.calls");
  const pin = "src-tauri/resources/ffmpeg/pin.json";
  for (const d of [bin, join(wt, "scripts"), join(wt, "ui"), join(wt, "src-tauri/resources/ffmpeg"), join(clone, "src-tauri/resources/ffmpeg/sdk")]) {
    mkdirSync(d, { recursive: true });
  }
  for (const file of ["src-tauri/Cargo.toml", "scripts/fetch-ffmpeg.mjs", "ui/package.json", pin]) writeFileSync(join(wt, file), "");
  writeFileSync(join(clone, pin), "");
  writeFileSync(join(wt, ".gitmodules"), "path = src-tauri/vendor/ghostty\n");
  for (const tool of ["git", "cp", "bun"]) {
    writeFileSync(join(bin, tool), `#!/bin/sh\ncase "$1" in config) exit 0;; rev-parse) echo "$PWD/gitdir"; exit 0;; esac\necho "${tool} $*" >>"$STEPS"\ncase "${tool} $*" in *"$FAIL_STEP"*) exit 1;; esac\n`);
    chmodSync(join(bin, tool), 0o755);
  }
  const steps = [
    "submodule update",
    "cp -R",
    "bun scripts/fetch-ffmpeg.mjs",
    "bun install --frozen-lockfile",
    "bun install --cwd ui",
    "bun run --cwd ui build",
  ];
  for (const [index, step] of steps.entries()) {
    writeFileSync(calls, "");
    const r = Bun.spawnSync(["sh", "-c", `. '${join(SCRIPTS, "lib", "batch-setup.sh")}' && fx_batch_setup '${clone}' '${wt}'`], {
      env: { ...process.env, PATH: `${bin}:${process.env.PATH}`, STEPS: calls, FAIL_STEP: step },
    });
    expect([step, r.exitCode]).toEqual([step, 13]);
    expect(readFileSync(calls, "utf8").trim().split("\n")).toHaveLength(index === 0 ? 2 : index + 1); // the submodule step retries once
  }
});

for (const [name, pinnedInClone] of [["has the pinned commit", true], ["lacks the pinned commit", false]]) {
  test(`batch setup checks out the submodule when the canonical clone's local-path URL ${name}`, () => {
    const f = setupBatchGitFixture("local-submodule");
    const path = "src-tauri/vendor/ghostty";
    const upstream = join(f.root, "upstream");
    const clone = join(f.root, "canonical");
    const wt = join(f.root, "sub-wt");
    const allow = ["-c", "protocol.file.allow=always"];
    const commitFile = (repo, file) => {
      writeFileSync(join(repo, file), file);
      git(repo, ["add", "-A"]);
      git(repo, ["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", file]);
    };
    mkdirSync(upstream);
    git(upstream, ["init", "-q"]);
    commitFile(upstream, "one");
    mkdirSync(join(clone, "src-tauri"), { recursive: true });
    git(clone, ["init", "-q"]);
    git(clone, [...allow, "submodule", "add", "-q", upstream, path]);
    commitFile(clone, "src-tauri/Cargo.toml");
    git(clone, ["config", `submodule.${path}.url`, join(clone, path)]);
    if (!pinnedInClone) {
      commitFile(upstream, "two");
      git(clone, ["update-index", "--cacheinfo", `160000,${git(upstream, ["rev-parse", "HEAD"])},${path}`]);
      git(clone, ["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "bump"]);
    }
    git(clone, ["worktree", "add", "-q", "--detach", wt]);

    const r = Bun.spawnSync(["sh", "-c", `. '${join(SCRIPTS, "lib", "batch-setup.sh")}' && fx_batch_setup '${clone}' '${wt}'`]);
    expect([r.exitCode, r.stderr.toString()]).toEqual([0, expect.any(String)]);
    expect(existsSync(join(wt, path, pinnedInClone ? "one" : "two"))).toBe(true);
  });
}
