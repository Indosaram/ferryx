import { afterEach, expect, test } from "bun:test";
import { spawn } from "node:child_process";
import { chmodSync, copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, renameSync, rmSync, statSync, symlinkSync, utimesSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";

// A gate runs this suite with the wrapper's own variables and exported function set.
for (const key of Object.keys(process.env)) {
  if (/^(FERRYX_(NO_PREFLIGHT|PREFLIGHT|CHECKOUT|SCCACHE|BATCH|SPLIT|SHARED_TARGET)|CARGO_(BUILD_)?TARGET_DIR|BASH_FUNC_cargo)/.test(key)) delete process.env[key];
}

const SCRIPTS = import.meta.dir;
const PREFLIGHT_LIB = join(SCRIPTS, "lib", "gate-preflight.sh");
const SPLIT_LIB = join(SCRIPTS, "lib", "split-crates.sh");
const BUILD_REMOTE = join(SCRIPTS, "build-remote.sh");
const CLAIMS_LIB = join(SCRIPTS, "lib", "build-host-claims.sh");
const CI_NATIVE = join(SCRIPTS, "ci-native-tests.sh");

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
  metadata)
    printf '%s\\n' "\${FAKE_METADATA:-}"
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
  expect(r.err).toMatch(/^preflight: needs rustfmt: \S+\.rs$/m);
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

for (const [name, header] of [
  ["a file unchanged from base, as after a rustfmt.toml change", "Diff in src-tauri/src/lib.rs:1:"],
  ["a non-ASCII file name", "Diff in src-tauri/src/\u00e9.rs:1:"],
  ["an internal error beside an old diff", "Diff in src-tauri/src/lib.rs:1:\nerror[internal]: left behind trailing whitespace"],
]) {
  test(`any rustfmt violation exits 10: ${name}`, async () => {
    const { repo, bin, log } = makeFixtureRepo("fmt-any");
    const r = await runBash(
      `. '${SPLIT_LIB}' && . '${PREFLIGHT_LIB}' && fx_preflight_install_shim && cargo test --manifest-path src-tauri/Cargo.toml --lib`,
      repo,
      { PATH: `${bin}:${process.env.PATH}`, CARGO_CALL_LOG: log, FAKE_FMT_FAIL: "1", FAKE_FMT_DIFF_HEADER: header },
    );
    expect(r.code).toBe(10);
  });
}

test("preflight stops before test on cargo check failure with exit 11 and forwards package/features", async () => {
  const { repo, bin, log } = makeFixtureRepo("check-fail");
  const r = await runBash(
    `. '${SPLIT_LIB}' && . '${PREFLIGHT_LIB}' && fx_preflight_install_shim && cargo test --manifest-path src-tauri/Cargo.toml --features cli-full --lib -- my_test`,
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
  expect(calls[1]).toContain("check --manifest-path src-tauri/Cargo.toml --features cli-full --profile test --lib");
  expect(calls.some(c => c.startsWith("test "))).toBe(false);
});

for (const [args, check] of [
  // cargo refuses a repeated --profile, so the check may carry only the caller's.
  ["test --profile release --lib", "--profile release --lib"],
  ["test --profile=release --bins", "--profile=release --bins"],
  ["test --release --lib", "--release --lib"],
  // nextest's --profile names a nextest profile, which cargo check does not know.
  ["nextest run --profile ci --lib", "--profile test --lib"],
  ["nextest run -P ci --lib", "--profile test --lib"],
  ["nextest run --profile=ci --cargo-profile release --lib", "--profile release --lib"],
  ["nextest run --cargo-profile=release --lib", "--profile=release --lib"],
]) {
  test(`the check for cargo ${args} names one cargo profile`, async () => {
    const { repo, bin, log } = makeFixtureRepo("profile");
    const command = args.replace(/^(test|nextest run)/, "$1 --manifest-path src-tauri/Cargo.toml");
    const r = await runBash(`. '${PREFLIGHT_LIB}' && fx_preflight_install_shim && cargo ${command}`, repo, {
      PATH: `${bin}:${process.env.PATH}`,
      CARGO_CALL_LOG: log,
    });
    expect(r.code).toBe(0);
    const calls = readFileSync(log, "utf8").trim().split("\n");
    expect(calls.slice(1)).toEqual([`check --manifest-path src-tauri/Cargo.toml ${check}`, command]);
  });
}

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
  for (const f of ["test-env.sh", "test-inputs.txt"]) copyFileSync(join(SCRIPTS, "lib", f), join(scriptsDir, "lib", f));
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
  const fakeHome = join(root, "home");
  mkdirSync(fakeHome, { recursive: true });
  const r2 = await runBash(
    `"${join(scriptsDir, "build-remote.sh")}" --no-preflight optout -- cargo test --manifest-path "${join(repo, "src-tauri/Cargo.toml")}" --lib`,
    repo,
    {
      HOME: fakeHome,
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

// The real helper asks cargo metadata; this stands in so the use of its answer is checked.
function writeFeaturesHelper(repo, body = 'console.log("--features qa-fixture")') {
  mkdirSync(join(repo, "scripts", "lib"), { recursive: true });
  writeFileSync(join(repo, "scripts", "lib", "crate-features.mjs"), `${body}\n`);
}

test("split-crates.txt parser handles missing file, comments/blank lines, and missing manifest error", async () => {
  const { repo, bin, log } = makeFixtureRepo("split-crates");

  // 1) Missing crates/split-crates.txt -> empty list, behaves as today.
  const rMissing = await runBash(`. '${SPLIT_LIB}' && fx_split_crates_list '${repo}'`, repo);
  expect(rMissing.code).toBe(0);
  expect(rMissing.out.trim()).toBe("");

  // 2) Valid list with comments and blank lines -> runs fmt + check on split-a too.
  writeFileSync(
    join(repo, "crates", "split-crates.txt"),
    "# split crates\n\n  crates/split-a/Cargo.toml  # inline comment\n",
  );
  const rList = await runBash(`. '${SPLIT_LIB}' && fx_split_crates_list '${repo}'`, repo);
  expect(rList.code).toBe(0);
  expect(rList.out.trim()).toBe("crates/split-a/Cargo.toml");
  writeFeaturesHelper(repo);

  const rPreflight = await runBash(
    `. '${SPLIT_LIB}' && . '${PREFLIGHT_LIB}' && fx_preflight_install_shim && cargo test --manifest-path src-tauri/Cargo.toml -j 4 --lib -- moved_test --nocapture`,
    repo,
    {
      PATH: `${bin}:${process.env.PATH}`,
      CARGO_CALL_LOG: log,
    },
  );
  expect(rPreflight.code).toBe(0);
  const calls = readFileSync(log, "utf8").trim().split("\n");
  expect(calls.some(c => c.includes("fmt ") && c.includes("crates/split-a/Cargo.toml"))).toBe(true);
  expect(calls.some(c => c.includes("check ") && c.includes("crates/split-a/Cargo.toml"))).toBe(true);
  const splitTestCall = calls.find(c => c.startsWith("test ") && c.includes("crates/split-a/Cargo.toml"));
  expect(splitTestCall).toBeDefined();
  expect(splitTestCall).toContain("-j 4 --lib -- moved_test --nocapture");
  expect(splitTestCall).not.toContain("--lib 4");

  // Failure in a split crate test must fail the src-tauri command.
  const rSplitFail = await runBash(
    `. '${SPLIT_LIB}' && . '${PREFLIGHT_LIB}' && fx_preflight_install_shim && cargo test --manifest-path src-tauri/Cargo.toml --lib -- moved_test`,
    repo,
    {
      PATH: `${bin}:${process.env.PATH}`,
      CARGO_CALL_LOG: log,
      FAKE_FAIL_MANIFEST: "crates/split-a/Cargo.toml",
      FAKE_TEST_EXIT: "101",
    },
  );
  expect(rSplitFail.code).toBe(101);

  // 3) Listed manifest does not exist -> fails naming it.
  writeFileSync(join(repo, "crates", "split-crates.txt"), "crates/does-not-exist/Cargo.toml\n");
  const rBad = await runBash(
    `. '${SPLIT_LIB}' && . '${PREFLIGHT_LIB}' && fx_preflight_install_shim && cargo test --manifest-path src-tauri/Cargo.toml --lib`,
    repo,
    {
      PATH: `${bin}:${process.env.PATH}`,
      CARGO_CALL_LOG: log,
    },
  );
  expect(rBad.code).not.toBe(0);
  expect(rBad.err).toContain("crates/does-not-exist/Cargo.toml");
});

test("ci-native-tests runs full gate across split-crates.txt and fails naming missing manifest", async () => {
  const { repo, bin, log } = makeFixtureRepo("ci-native-split");
  mkdirSync(join(repo, "scripts", "lib"), { recursive: true });
  writeFileSync(join(repo, "scripts", "ci-native-tests.sh"), readFileSync(CI_NATIVE));
  chmodSync(join(repo, "scripts", "ci-native-tests.sh"), 0o755);
  writeFileSync(join(repo, "scripts", "lib", "split-crates.sh"), readFileSync(SPLIT_LIB));
  writeFeaturesHelper(repo);

  // 1) Missing split-crates.txt -> only src-tauri/Cargo.toml runs: its library, then its integration binary.
  const r1 = await runBash(`"${join(repo, "scripts", "ci-native-tests.sh")}" run full`, repo, {
    PATH: `${bin}:${process.env.PATH}`,
    CARGO_CALL_LOG: log,
  });
  expect(r1.code).toBe(0);
  const c1 = readFileSync(log, "utf8").trim().split("\n");
  expect(c1).toHaveLength(2);
  expect(c1.every(call => call.includes("src-tauri/Cargo.toml"))).toBe(true);
  expect(c1[0]).toContain("--lib");
  expect(c1[1]).toContain("--test integration");

  // 2) Valid split-crates.txt -> runs src-tauri and every listed manifest.
  writeFileSync(log, "");
  writeFileSync(join(repo, "crates", "split-crates.txt"), "\n# comment\ncrates/split-a/Cargo.toml\n");
  const r2 = await runBash(`"${join(repo, "scripts", "ci-native-tests.sh")}" run full`, repo, {
    PATH: `${bin}:${process.env.PATH}`,
    CARGO_CALL_LOG: log,
  });
  expect(r2.code).toBe(0);
  const c2 = readFileSync(log, "utf8").trim().split("\n");
  expect(c2).toHaveLength(3);
  expect(c2[2]).toContain("crates/split-a/Cargo.toml");
  expect(c2[2]).toContain("--features qa-fixture");

  // 3) Listed manifest missing -> fails naming it.
  writeFileSync(join(repo, "crates", "split-crates.txt"), "crates/missing-crate/Cargo.toml\n");
  const r3 = await runBash(`"${join(repo, "scripts", "ci-native-tests.sh")}" run full`, repo, {
    PATH: `${bin}:${process.env.PATH}`,
    CARGO_CALL_LOG: log,
  });
  expect(r3.code).not.toBe(0);
  expect(r3.err).toContain("crates/missing-crate/Cargo.toml");
});

const age = path => utimesSync(path, new Date("2020-01-01"), new Date("2020-01-01"));
const touched = path => statSync(path).mtimeMs > Date.parse("2021-01-01");

function makeCheckout(root, name, outsideDep) {
  const repo = join(root, name);
  const files = {
    main: "src-tauri/src/main.rs",
    vendored: "src-tauri/vendor/pp/src/lib.rs",
    direct: "crates/ext/src/lib.rs",
  };
  for (const rel of Object.values(files)) {
    mkdirSync(dirname(join(repo, rel)), { recursive: true });
    writeFileSync(join(repo, rel), "");
  }
  const dep = outsideDep ? 'ext = { path = "../crates/ext" }\n' : "";
  writeFileSync(join(repo, "src-tauri/Cargo.toml"), `[package]\nname = "app"\n[dependencies]\npp = { path = "vendor/pp" }\n${dep}[workspace]\n`);
  writeFileSync(join(repo, "src-tauri/vendor/pp/Cargo.toml"), '[package]\nname = "pp"\n');
  writeFileSync(join(repo, "crates/ext/Cargo.toml"), '[package]\nname = "ext"\n[workspace]\n');
  git(repo, ["init", "-q"]);
  const at = rel => join(repo, files[rel]);
  return { repo, at, ageAll: () => Object.keys(files).forEach(k => age(at(k))) };
}

for (const noPreflight of ["0", "1"]) {
  test(`a shared target recompiles in-root crates when the checkout changes (no-preflight=${noPreflight})`, async () => {
    const { root, bin, log } = makeFixtureRepo("shared-target");
    const a = makeCheckout(root, "A", true);
    const b = makeCheckout(root, "B", true);
    const target = join(root, "target");
    const run = (checkout, command, extra = {}) => {
      checkout.ageAll();
      return runBash(`. '${PREFLIGHT_LIB}' && fx_preflight_install_shim && ${command}`, checkout.repo, {
        PATH: `${bin}:${process.env.PATH}`,
        CARGO_CALL_LOG: log,
        CARGO_TARGET_DIR: target,
        FERRYX_NO_PREFLIGHT: noPreflight,
        ...extra,
      });
    };
    const build = "cargo build --manifest-path src-tauri/Cargo.toml";

    expect((await run(a, build)).code).toBe(0);
    await run(b, build);
    expect(touched(b.at("vendored"))).toBe(true);
    expect(touched(b.at("main"))).toBe(false);

    await run(b, "cd src-tauri && cargo build");
    expect(touched(b.at("vendored"))).toBe(false);

    // Without preflight, so nothing succeeds before the failing test after the checkout change.
    await run(a, "cargo test --manifest-path src-tauri/Cargo.toml", { FAKE_TEST_EXIT: "137", FERRYX_NO_PREFLIGHT: "1" });
    await run(a, build);
    expect(touched(a.at("vendored"))).toBe(true);

    await run(a, build, { CARGO_TARGET_DIR: join(root, "other-target") });
    expect(touched(a.at("vendored"))).toBe(true);

    await run(a, "cd crates/ext && cargo build");
    await run(b, "cargo build --manifest-path crates/ext/Cargo.toml");
    expect(touched(b.at("direct"))).toBe(true);
  });
}

test("a src-tauri without dependencies outside its root also recompiles its root package", async () => {
  const { root, bin, log } = makeFixtureRepo("in-root");
  const b = makeCheckout(root, "B", false);
  b.ageAll();
  const r = await runBash(`. '${PREFLIGHT_LIB}' && fx_preflight_install_shim && cargo build --manifest-path src-tauri/Cargo.toml`, b.repo, {
    PATH: `${bin}:${process.env.PATH}`,
    CARGO_CALL_LOG: log,
    CARGO_TARGET_DIR: join(root, "target"),
  });
  expect(r.code).toBe(0);
  expect(touched(b.at("main"))).toBe(true);
});

for (const [name, spell, configured] of [
  ["forward slashes", path => `C:${path}`, false],
  ["backslashes", path => `C:${path.replaceAll("/", "\\")}`, false],
  ["the target cargo metadata reports", path => `C:${path.replaceAll("/", "\\")}`, true],
]) {
  test(`a shared target named by a drive letter is one record for all checkouts: ${name}`, async () => {
    const { root, bin, log } = makeFixtureRepo("drive-target");
    // Stands in for Git Bash's cygpath, with drive C: mounted at the file system root.
    writeFileSync(join(bin, "cygpath"), `#!/usr/bin/env bash\np="\${2#C:}"\nprintf '%s\\n' "\${p//\\\\//}"\n`);
    chmodSync(join(bin, "cygpath"), 0o755);
    const target = join(root, "shared");
    const a = makeCheckout(root, "A", true);
    const b = makeCheckout(root, "B", true);
    const build = async checkout => {
      checkout.ageAll();
      const env = { PATH: `${bin}:${process.env.PATH}`, CARGO_CALL_LOG: log, CARGO_TARGET_DIR: "", CARGO_BUILD_TARGET_DIR: "" };
      if (configured) {
        mkdirSync(join(checkout.repo, ".cargo"), { recursive: true });
        writeFileSync(join(checkout.repo, ".cargo/config.toml"), "[build]\ntarget-dir = 'elsewhere'\n");
        env.FAKE_METADATA = JSON.stringify({ target_directory: spell(target) });
      } else env.CARGO_TARGET_DIR = spell(target);
      const manifest = spell(join(checkout.repo, "crates/ext/Cargo.toml"));
      const r = await runBash(`. '${PREFLIGHT_LIB}' && fx_preflight_install_shim && cargo build --manifest-path '${manifest}'`, checkout.repo, env);
      expect(r.code).toBe(0);
      return touched(checkout.at("direct"));
    };
    await build(a);
    expect(existsSync(join(target, ".fx-checkout.crates_ext"))).toBe(true);
    expect(await build(b)).toBe(true);
    expect(await build(a)).toBe(true);
    expect(await build(a)).toBe(false);
  });
}

test("a login shell still runs the wrapper", async () => {
  const { root, repo, bin, log } = makeFixtureRepo("login-shell");
  const home = join(root, "home");
  mkdirSync(home);
  writeFileSync(join(home, ".bash_profile"), `export PATH="${bin}:/usr/bin:/bin"\n`);
  const r = await runBash(
    `. '${PREFLIGHT_LIB}' && fx_preflight_install_shim && bash -lc 'cargo test --manifest-path src-tauri/Cargo.toml'`,
    repo,
    { HOME: home, PATH: `${bin}:${process.env.PATH}`, CARGO_CALL_LOG: log, FAKE_FMT_FAIL: "1" },
  );
  expect(r.code).toBe(10);
});

test("the early rustfmt result is not reused after the command changes the checkout", async () => {
  const { repo, bin, log } = makeFixtureRepo("early-fmt");
  const test_ = "cargo test --manifest-path src-tauri/Cargo.toml";
  const script = between =>
    `. '${PREFLIGHT_LIB}' && fx_preflight_early_fmt '${test_}' && fx_preflight_install_shim && ${between} && ${test_}`;
  const env = { PATH: `${bin}:${process.env.PATH}`, CARGO_CALL_LOG: log };
  const fmtCalls = () => readFileSync(log, "utf8").split("\n").filter(c => c.startsWith("fmt ")).length;

  expect((await runBash(script("true"), repo, env)).code).toBe(0);
  expect(fmtCalls()).toBe(1);
  writeFileSync(log, "");
  expect((await runBash(script("echo '// edit' >> src-tauri/src/lib.rs"), repo, env)).code).toBe(0);
  expect(fmtCalls()).toBe(2);
});

function splitFixture(name) {
  const fixture = makeFixtureRepo(name);
  writeFeaturesHelper(fixture.repo);
  writeFileSync(join(fixture.repo, "crates", "split-crates.txt"), "crates/split-a/Cargo.toml\n");
  const splitCall = async (command, cwd = fixture.repo) => {
    writeFileSync(fixture.log, "");
    const r = await runBash(`. '${SPLIT_LIB}' && . '${PREFLIGHT_LIB}' && fx_preflight_install_shim && ${command}`, cwd, {
      PATH: `${fixture.bin}:${process.env.PATH}`,
      CARGO_CALL_LOG: fixture.log,
    });
    expect(r.code).toBe(0);
    return readFileSync(fixture.log, "utf8").split("\n").find(c => /^(test|nextest) .*split-a/.test(c));
  };
  return { ...fixture, splitCall };
}

test("split crates run through a symlinked checkout path", async () => {
  const { root, repo, splitCall } = splitFixture("split-link");
  symlinkSync(repo, join(root, "link"));
  // cd inside the shell: a spawned cwd is already resolved, and the logical path is the bug.
  expect(await splitCall(`cd '${join(root, "link")}' && cargo test --manifest-path src-tauri/Cargo.toml`)).toBeDefined();
});

test("split crates run when git spells the checkout root another way, as on Windows", async () => {
  const { root, repo, bin, log, splitCall } = splitFixture("split-git-root");
  symlinkSync(repo, join(root, "link"));
  writeFileSync(
    join(bin, "git"),
    `#!/bin/sh\ncase "$*" in *--show-toplevel*) echo '${join(root, "link")}' ;; *) exec '${Bun.which("git")}' "$@" ;; esac\n`,
  );
  chmodSync(join(bin, "git"), 0o755);
  expect(await splitCall(`CARGO_TARGET_DIR='${join(root, "target")}' cargo test --manifest-path src-tauri/Cargo.toml`)).toBeDefined();
  expect(readFileSync(log, "utf8")).toMatch(/^check .*split-a/m);
  expect(existsSync(join(root, "target/.fx-checkout.src-tauri"))).toBe(true);
  await splitCall("cargo test --manifest-path crates/split-a/Cargo.toml");
  expect(readFileSync(log, "utf8").match(/^fmt .*split-a/gm)).toHaveLength(1);
});

test("split crates are checked and tested with the features src-tauri enables", async () => {
  const { repo, bin, log, splitCall } = splitFixture("split-features");
  const command = "cargo test --manifest-path src-tauri/Cargo.toml --lib";
  expect(await splitCall(command)).toEndWith("split-a/Cargo.toml --features qa-fixture --lib");
  expect(readFileSync(log, "utf8")).toMatch(/^check .*split-a\/Cargo\.toml --features qa-fixture --tests$/m);

  writeFeaturesHelper(repo, "process.exit(1)");
  // --all-features needs no list.
  expect(await splitCall(`${command} --all-features`)).toBeDefined();
  for (const check of ["auto", "never"]) {
    writeFileSync(log, "");
    const r = await runBash(`. '${SPLIT_LIB}' && . '${PREFLIGHT_LIB}' && fx_preflight_install_shim && ${command}`, repo, {
      PATH: `${bin}:${process.env.PATH}`,
      CARGO_CALL_LOG: log,
      FERRYX_PREFLIGHT_CHECK: check,
    });
    expect(r.code).toBe(11);
    expect(readFileSync(log, "utf8")).not.toMatch(/^(check|test) .*split-a/m);
  }
});

test("nextest runs split crates too", async () => {
  const { splitCall } = splitFixture("split-nextest");
  const call = await splitCall("cargo nextest run --manifest-path src-tauri/Cargo.toml my_filter");
  expect(call).toStartWith("nextest run --no-tests=pass --manifest-path");
  expect(call).toEndWith("my_filter");
  // The profile's name is not a test filter.
  expect(await splitCall("cargo nextest run --manifest-path src-tauri/Cargo.toml -P ci --lib")).toEndWith(" -P ci --lib");
});

test("split crates get --all-features and only target selectors they have", async () => {
  const { repo, splitCall } = splitFixture("split-selectors");
  const command = "cargo test --manifest-path src-tauri/Cargo.toml --all-features --lib";
  expect(await splitCall(command)).toEndWith("--all-features --lib");
  renameSync(join(repo, "crates/split-a/src/lib.rs"), join(repo, "crates/split-a/src/main.rs"));
  expect(await splitCall(command)).toEndWith("--all-features --bins");
});

test("a wrapper installed inside another wrapper still reaches the real cargo", async () => {
  const { repo, bin, log } = makeFixtureRepo("nested");
  const install = `. '${PREFLIGHT_LIB}' && fx_preflight_install_shim`;
  const r = await runBash(
    `${install} && bash -c "${install} && timeout 20 cargo build --manifest-path src-tauri/Cargo.toml"`,
    repo,
    { PATH: `${bin}:${process.env.PATH}`, CARGO_CALL_LOG: log },
  );
  expect(r.code).toBe(0);
  expect(readFileSync(log, "utf8")).toContain("build --manifest-path");
});

test("a failing run records its checkout, a signalled one does not", async () => {
  const { root, bin, log } = makeFixtureRepo("record");
  const a = makeCheckout(root, "A", true);
  const b = makeCheckout(root, "B", true);
  const run = async (checkout, failing) => {
    checkout.ageAll();
    await runBash(`. '${PREFLIGHT_LIB}' && fx_preflight_install_shim && cargo test --manifest-path src-tauri/Cargo.toml`, checkout.repo, {
      PATH: `${bin}:${process.env.PATH}`,
      CARGO_CALL_LOG: log,
      CARGO_TARGET_DIR: join(root, "target"),
      FERRYX_NO_PREFLIGHT: "1",
      FAKE_TEST_EXIT: failing || "0",
    });
    return touched(checkout.at("vendored"));
  };
  await run(a);
  expect(await run(a, "101")).toBe(false);
  expect(await run(a)).toBe(false);
  expect(await run(b, "101")).toBe(true);
  expect(await run(b)).toBe(false);
  expect(await run(a, "137")).toBe(true);
  expect(await run(a)).toBe(true);
});

for (const [name, extra, expected] of [
  ["a bare sccache", { RUSTC_WRAPPER: "/usr/local/bin/sccache" }, "wrap"],
  ["CARGO_BUILD_RUSTC_WRAPPER naming sccache", { CARGO_BUILD_RUSTC_WRAPPER: "sccache" }, "wrap"],
  ["an empty wrapper", { RUSTC_WRAPPER: "" }, "wrap"],
  ["another wrapper", { RUSTC_WRAPPER: "/opt/other-wrapper" }, "/opt/other-wrapper"],
  ["no wrapper variable", {}, "unset"],
  ["FERRYX_SCCACHE_DISABLE=1", { RUSTC_WRAPPER: "sccache", FERRYX_SCCACHE_DISABLE: "1" }, "sccache"],
  ["Windows", { RUSTC_WRAPPER: "sccache", FAKE_UNAME: "MINGW64_NT" }, "sccache"],
  ["no installed sccache-wrap", { RUSTC_WRAPPER: "sccache", NO_WRAP: "1" }, "sccache"],
]) {
  test(`the wrapper variable cargo sees with ${name}`, async () => {
    const { root, repo, bin, log } = makeFixtureRepo("rustc-wrapper");
    const home = join(root, "home");
    const wrap = join(home, ".local/bin/sccache-wrap");
    mkdirSync(dirname(wrap), { recursive: true });
    if (!extra.NO_WRAP) {
      writeFileSync(wrap, "#!/bin/sh\n");
      chmodSync(wrap, 0o755);
    }
    writeFileSync(join(bin, "cargo"), '#!/bin/sh\necho "${RUSTC_WRAPPER-unset} ${CARGO_BUILD_RUSTC_WRAPPER-unset}" >"$CARGO_CALL_LOG"\n');
    writeFileSync(join(bin, "uname"), '#!/bin/sh\necho "${FAKE_UNAME:-Linux}"\n');
    chmodSync(join(bin, "uname"), 0o755);
    const env = { ...process.env, HOME: home, PATH: `${bin}:${process.env.PATH}`, CARGO_CALL_LOG: log };
    delete env.RUSTC_WRAPPER;
    delete env.CARGO_BUILD_RUSTC_WRAPPER;
    delete env.FERRYX_SCCACHE_DISABLE;
    const child = Bun.spawnSync(
      ["bash", "-c", `. '${PREFLIGHT_LIB}' && fx_preflight_install_shim && cargo build --manifest-path src-tauri/Cargo.toml`],
      { cwd: repo, env: { ...env, ...extra } },
    );
    expect(child.exitCode).toBe(0);
    expect(readFileSync(log, "utf8").split(" ")[0]).toBe(expected === "wrap" ? wrap : expected);
    expect(child.stderr.toString().includes("preflight: replaced")).toBe(expected === "wrap");
  });
}

// Real cargo from here on: what matters is what the shared target hands to the next run.
const realPath = process.env.PATH.split(":").filter(d => !existsSync(join(d, ".fx-cargo-shim"))).join(":");
const noCargo = !Bun.which("cargo", { PATH: realPath }) || !Bun.which("setsid");

function sharedTarget() {
  const root = mkTmp("fx-real-cargo-");
  const write = (path, text) => {
    mkdirSync(dirname(path), { recursive: true });
    writeFileSync(path, text);
  };
  const checkout = (name, { old = false } = {}) => {
    const repo = join(root, name);
    const manifest = (pkg, rest = "") => `[package]\nname = "${pkg}"\nversion = "0.1.0"\nedition = "2021"\n${rest}`;
    const files = {
      "crates/ext/Cargo.toml": manifest("ext", "[workspace]\n"),
      "crates/ext/src/lib.rs": `pub const V: &str = "ext-${name}";\n`,
      "src-tauri/vendor/pp/Cargo.toml": manifest("pp"),
      "src-tauri/vendor/pp/src/lib.rs": `pub const V: &str = "pp-${name}";\n`,
      "src-tauri/Cargo.toml": manifest("app", 'build = "gen/script.rs"\n[dependencies]\npp = { path = "vendor/pp" }\next = { path = "../crates/ext" }\n[workspace]\n'),
      "src-tauri/gen/script.rs": `fn main() {\n    println!("cargo:rerun-if-changed=nothing-here/x");\n    println!("cargo:rerun-if-changed=build-input");\n    println!("cargo:rustc-env=BR=br-${name}");\n}\n`,
      "src-tauri/build-input": "",
      "src-tauri/nothing-here/x": "",
      "src-tauri/src/main.rs": 'fn main() {\n    println!("{} {} {}", pp::V, ext::V, env!("BR"));\n}\n#[test]\nfn fails() {\n    panic!();\n}\n',
    };
    for (const [rel, text] of Object.entries(files)) {
      write(join(repo, rel), text);
      if (old) age(join(repo, rel));
    }
    git(repo, ["init", "-q"]);
    return repo;
  };
  const sh = (repo, script, extra = {}) => {
    const env = { ...process.env, PATH: realPath, CARGO_TARGET_DIR: join(root, "target"), FERRYX_NO_PREFLIGHT: "1", CARGO_INCREMENTAL: "0", ...extra };
    delete env.RUSTC_WRAPPER;
    delete env.CARGO_BUILD_RUSTC_WRAPPER;
    for (const [key, value] of Object.entries(env)) if (value === undefined) delete env[key];
    const r = Bun.spawnSync(["setsid", "-w", "bash", "-c", script], { cwd: repo, env });
    return { code: r.exitCode, out: r.stdout.toString().trim(), err: r.stderr.toString() };
  };
  const recorded = (repo, command, extra) =>
    sh(repo, `. '${PREFLIGHT_LIB}' && fx_preflight_install_shim && cargo ${command} --manifest-path src-tauri/Cargo.toml`, extra);
  const output = (repo, extra) => {
    const r = recorded(repo, "run -q", extra);
    expect([r.code, r.err]).toEqual([0, expect.any(String)]);
    return r.out;
  };
  return { root, write, checkout, sh, recorded, output };
}

const of = name => `pp-${name} ext-${name} br-${name}`;

test.skipIf(noCargo)("real cargo: a build script of the other checkout is never reused, even with older files", () => {
  const t = sharedTarget();
  const a = t.checkout("A");
  expect(t.output(a)).toBe(of("A"));
  const b = t.checkout("B", { old: true });
  expect(t.output(b)).toBe(of("B"));
  expect(t.output(a)).toBe(of("A"));
}, 120_000);

test.skipIf(noCargo)("real cargo: a killed build of the other checkout leaves nothing behind, both ways", () => {
  const t = sharedTarget();
  const a = t.checkout("A");
  const b = t.checkout("B", { old: true });
  const killer = join(t.root, "killer.sh");
  // Kills the whole build once the build script has run and the root package starts compiling.
  writeFileSync(killer, '#!/bin/sh\ncase "$*" in *"--crate-name app "*) kill -9 0;; esac\nexec "$@"\n');
  chmodSync(killer, 0o755);
  expect(t.output(a)).toBe(of("A"));
  expect(t.recorded(b, "build -q", { RUSTC_WORKSPACE_WRAPPER: killer }).code).not.toBe(0);
  expect(t.output(a)).toBe(of("A"));
  expect(t.recorded(a, "clean -q -p app").code).toBe(0);
  expect(t.recorded(a, "build -q", { RUSTC_WORKSPACE_WRAPPER: killer }).code).not.toBe(0);
  expect(t.output(b)).toBe(of("B"));
}, 120_000);

test.skipIf(noCargo)("real cargo: a build that bypassed the record is noticed, a failing test run is not", () => {
  const t = sharedTarget();
  const a = t.checkout("A");
  expect(t.output(a)).toBe(of("A"));
  const b = t.checkout("B");
  expect(t.sh(b, "cargo build -q --manifest-path src-tauri/Cargo.toml").code).toBe(0);
  expect(t.output(a)).toBe(of("A"));

  expect(t.recorded(a, "test -q").code).not.toBe(0);
  const again = t.recorded(a, "test");
  expect(again.code).not.toBe(0);
  expect(again.err).not.toContain("Compiling");
}, 120_000);

for (const [form, config] of [
  ["[build] target-dir", '[build]\ntarget-dir = "configured"\n'],
  ["an inline build table", 'build = { target-dir = "configured" }\n'],
]) test.skipIf(noCargo)(`real cargo: the record follows ${form} in a cargo config`, () => {
  const t = sharedTarget();
  t.write(join(t.root, ".cargo/config.toml"), config);
  const configured = { CARGO_TARGET_DIR: undefined };
  const a = t.checkout("A");
  expect(t.output(a, configured)).toBe(of("A"));
  const b = t.checkout("B", { old: true });
  expect(t.output(b, configured)).toBe(of("B"));
  expect(t.output(a, configured)).toBe(of("A"));
  expect(existsSync(join(t.root, "configured/.fx-checkout.src-tauri"))).toBe(true);
}, 120_000);

for (const command of ["fix", "llvm-cov", "tauri build", "install --path src-tauri", "some-alias"]) {
  test(`cargo ${command} recompiles after a checkout change`, async () => {
    const { root, bin, log } = makeFixtureRepo("unknown-subcommand");
    const b = makeCheckout(root, "B", true);
    b.ageAll();
    const env = { PATH: `${bin}:${process.env.PATH}`, CARGO_CALL_LOG: log, CARGO_TARGET_DIR: join(root, "target") };
    const install = `. '${PREFLIGHT_LIB}' && fx_preflight_install_shim`;
    const cwd = command.startsWith("tauri") || command.startsWith("install") ? "." : "src-tauri";
    await runBash(`${install} && cd ${cwd} && cargo metadata`, b.repo, env);
    expect(touched(b.at("vendored"))).toBe(false);
    await runBash(`${install} && cd ${cwd} && cargo ${command}`, b.repo, env);
    expect(touched(b.at("vendored"))).toBe(true);
  });
}

test.skipIf(noCargo)("real cargo: rerunning a red test in a new checkout compiles the root crate once", () => {
  const t = sharedTarget();
  const a = t.checkout("A");
  expect(t.output(a)).toBe(of("A"));
  const b = t.checkout("B");
  const runs = [1, 2, 3].map(() => t.recorded(b, "test"));
  expect(runs.map(r => r.code !== 0)).toEqual([true, true, true]);
  expect(runs.map(r => /Compiling app /.test(r.err))).toEqual([true, false, false]);
}, 120_000);

test.skipIf(noCargo)("real cargo: a compile error halfway leaves neither checkout stale", () => {
  const t = sharedTarget();
  for (const [first, second] of [["A", "B"], ["B", "A"]]) {
    const before = t.checkout(first);
    expect(t.output(before)).toBe(of(first));
    const broken = t.checkout(second, { old: true });
    const main = join(broken, "src-tauri/src/main.rs");
    const source = readFileSync(main, "utf8");
    writeFileSync(main, "fn main() { nope }\n");
    age(main);
    expect(t.recorded(broken, "build -q").code).toBe(101);
    writeFileSync(main, source);
    expect(t.output(broken)).toBe(of(second));
    expect(t.recorded(broken, "build -q").code).toBe(0);
    writeFileSync(main, "fn main() { nope }\n");
    expect(t.recorded(broken, "build -q").code).toBe(101);
    expect(t.output(before)).toBe(of(first));
    writeFileSync(main, source);
  }
}, 240_000);

// cargo itself refuses an inline table on --config, so that form only occurs in a config file.
test.skipIf(noCargo)("real cargo: the record follows --config build.target-dir", () => {
  const t = sharedTarget();
  const command = `run -q --config 'build.target-dir="${t.root}/flagged"'`;
  const env = { CARGO_TARGET_DIR: undefined };
  const a = t.checkout("A");
  expect(t.recorded(a, command, env).out).toBe(of("A"));
  const b = t.checkout("B", { old: true });
  expect(t.recorded(b, command, env).out).toBe(of("B"));
  expect(t.recorded(a, command, env).out).toBe(of("A"));
  expect(existsSync(join(t.root, "flagged/.fx-checkout.src-tauri"))).toBe(true);
}, 120_000);

test("targeted --test and --bin runs skip split-crate preflight checks", async () => {
  const { repo, bin, log } = splitFixture("split-named-target");
  const r = await runBash(
    `. '${SPLIT_LIB}' && . '${PREFLIGHT_LIB}' && fx_preflight_install_shim && cargo test --manifest-path src-tauri/Cargo.toml --test my_contract`,
    repo,
    { PATH: `${bin}:${process.env.PATH}`, CARGO_CALL_LOG: log },
  );
  expect(r.code).toBe(0);
  const calls = readFileSync(log, "utf8").trim().split("\n");
  expect(calls.some(c => c.startsWith("check ") && c.includes("src-tauri/Cargo.toml") && c.includes("--test my_contract"))).toBe(true);
  expect(calls.some(c => c.startsWith("check ") && c.includes("crates/split-a/Cargo.toml"))).toBe(false);
  expect(calls.some(c => c.startsWith("test ") && c.includes("crates/split-a/Cargo.toml"))).toBe(false);
});

test("repeated cargo test calls in the same unchanged checkout reuse the shim fmt cache and rerun after edits", async () => {
  const { root, repo, bin, log } = splitFixture("fmt-cache");
  const r = await runBash(
    `. '${SPLIT_LIB}' && . '${PREFLIGHT_LIB}' && fx_preflight_install_shim && ` +
      `cargo test --manifest-path src-tauri/Cargo.toml --test a && ` +
      `cargo test --manifest-path src-tauri/Cargo.toml --test b && ` +
      `cargo test --manifest-path crates/split-a/Cargo.toml && ` +
      `echo '// edit' >> src-tauri/src/lib.rs && ` +
      `cargo test --manifest-path src-tauri/Cargo.toml --test c`,
    repo,
    { PATH: `${bin}:${process.env.PATH}`, CARGO_CALL_LOG: log, CARGO_TARGET_DIR: join(root, "target") },
  );
  expect(r.code).toBe(0);
  const fmtCalls = readFileSync(log, "utf8").trim().split("\n").filter(c => c.startsWith("fmt "));
  // First invocation formats src-tauri + split-a (2); next two reuse cache (0); edit invalidates cache (+2).
  expect(fmtCalls).toHaveLength(4);
});

test("crate-features.mjs --batch resolves multiple manifests with one cargo metadata invocation", async () => {
  const { repo, bin, log } = splitFixture("features-batch");
  copyFileSync(join(SCRIPTS, "lib", "crate-features.mjs"), join(repo, "scripts", "lib", "crate-features.mjs"));
  mkdirSync(join(repo, "crates", "split-b", "src"), { recursive: true });
  writeFileSync(join(repo, "crates", "split-b", "Cargo.toml"), '[package]\nname = "split-b"\nversion = "0.1.0"\n');
  writeFileSync(join(repo, "crates", "split-b", "src", "lib.rs"), "pub fn b() {}\n");
  writeFileSync(join(repo, "crates", "split-crates.txt"), "crates/split-a/Cargo.toml\ncrates/split-b/Cargo.toml\n");
  writeFileSync(join(bin, "rustc"), '#!/bin/sh\necho "host: x86_64-unknown-linux-gnu"\n');
  chmodSync(join(bin, "rustc"), 0o755);
  const fakeMeta = JSON.stringify({
    packages: [
      { id: "split-a", manifest_path: join(repo, "crates", "split-a", "Cargo.toml") },
      { id: "split-b", manifest_path: join(repo, "crates", "split-b", "Cargo.toml") },
    ],
    resolve: {
      nodes: [
        { id: "split-a", features: ["default", "feat-a"] },
        { id: "split-b", features: ["default"] },
      ],
    },
  });
  const r = await runBash(
    `. '${SPLIT_LIB}' && . '${PREFLIGHT_LIB}' && fx_preflight_install_shim && cargo test --manifest-path src-tauri/Cargo.toml --lib`,
    repo,
    { PATH: `${bin}:${process.env.PATH}`, CARGO_CALL_LOG: log, FAKE_METADATA: fakeMeta },
  );
  expect(r.code).toBe(0);
  const calls = readFileSync(log, "utf8").trim().split("\n");
  expect(calls.filter(c => c.startsWith("metadata "))).toHaveLength(1);
  expect(calls.some(c => c.startsWith("check ") && c.includes("split-a/Cargo.toml --features feat-a --tests"))).toBe(true);
  expect(calls.some(c => c.startsWith("check ") && c.includes("split-b/Cargo.toml --tests"))).toBe(true);
});
