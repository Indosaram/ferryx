import assert from "node:assert/strict";
import test from "node:test";
import { spawnSync } from "node:child_process";
import { chmodSync, mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const WRAP = join(dirname(fileURLToPath(import.meta.url)), "sccache-wrap");

function makeSandbox(t) {
  const root = mkdtempSync(join(tmpdir(), "fx-sccache-wrap-"));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const stateDir = join(root, "state");
  const localDir = join(root, "cache");
  const binDir = join(root, "bin");
  mkdirSync(stateDir, { recursive: true });
  mkdirSync(localDir, { recursive: true });
  mkdirSync(binDir, { recursive: true });

  const fakeCompiler = join(binDir, "fake-rustc");
  writeFileSync(fakeCompiler, "#!/bin/sh\necho \"FAKE_RUSTC:$*\"\n", { mode: 0o755 });

  return { root, stateDir, localDir, binDir, fakeCompiler };
}

test("falls back to local disk cache when S3 endpoint is unreachable", t => {
  const { root, stateDir, localDir, fakeCompiler } = makeSandbox(t);
  const s3Env = join(root, "s3.env");
  writeFileSync(
    s3Env,
    [
      "SCCACHE_BUCKET=ferryx-sccache",
      "SCCACHE_ENDPOINT=http://127.0.0.1:1",
      "SCCACHE_REGION=auto",
      "AWS_ACCESS_KEY_ID=test",
      "AWS_SECRET_ACCESS_KEY=test",
    ].join("\n") + "\n",
  );

  // Stub sccache that prints the effective cache mode env and succeeds on --start-server.
  const stub = join(root, "stub-sccache");
  writeFileSync(
    stub,
    [
      "#!/bin/sh",
      'if [ "$1" = "--start-server" ]; then exit 0; fi',
      'echo "MODE_DIR=${SCCACHE_DIR:-NONE} MODE_BUCKET=${SCCACHE_BUCKET:-NONE} IDLE=${SCCACHE_IDLE_TIMEOUT:-NONE}"',
      'case "$1" in --*) exit 0 ;; esac',
      'exec "$@"',
    ].join("\n") + "\n",
    { mode: 0o755 },
  );

  // Pre-create the local UDS marker? No, let start-server run and check env via --show-stats first.
  const statsRes = spawnSync("sh", [WRAP, "--show-stats"], {
    env: {
      ...process.env,
      FERRYX_SCCACHE_BIN: stub,
      FERRYX_SCCACHE_S3_ENV: s3Env,
      FERRYX_SCCACHE_STATE_DIR: stateDir,
      FERRYX_SCCACHE_LOCAL_DIR: localDir,
      FERRYX_SCCACHE_PROBE_TTL: "60",
    },
    encoding: "utf8",
  });
  assert.equal(statsRes.status, 0, statsRes.stderr);
  assert.match(statsRes.stdout, new RegExp(`MODE_DIR=${localDir.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")}`));
  assert.match(statsRes.stdout, /MODE_BUCKET=NONE/);
  assert.match(statsRes.stdout, /IDLE=0/);

  // Compiler invocation also succeeds even when stub doesn't create a real UDS socket.
  const compileRes = spawnSync("sh", [WRAP, fakeCompiler, "-vV"], {
    env: {
      ...process.env,
      FERRYX_SCCACHE_BIN: stub,
      FERRYX_SCCACHE_S3_ENV: s3Env,
      FERRYX_SCCACHE_STATE_DIR: stateDir,
      FERRYX_SCCACHE_LOCAL_DIR: localDir,
    },
    encoding: "utf8",
  });
  assert.equal(compileRes.status, 0, compileRes.stderr);
  assert.match(compileRes.stdout, /FAKE_RUSTC:-vV/);
});

test("fails open to direct compiler execution when sccache --start-server fails", t => {
  const { root, stateDir, localDir, fakeCompiler } = makeSandbox(t);
  const broken = join(root, "broken-sccache");
  writeFileSync(broken, "#!/bin/sh\necho 'server failed' >&2\nexit 2\n", { mode: 0o755 });

  const res = spawnSync("sh", [WRAP, fakeCompiler, "--crate-name", "demo"], {
    env: {
      ...process.env,
      FERRYX_SCCACHE_MODE: "local",
      FERRYX_SCCACHE_BIN: broken,
      FERRYX_SCCACHE_STATE_DIR: stateDir,
      FERRYX_SCCACHE_LOCAL_DIR: localDir,
    },
    encoding: "utf8",
  });
  assert.equal(res.status, 0, res.stderr);
  assert.equal(res.stdout.trim(), "FAKE_RUSTC:--crate-name demo");
});

test("FERRYX_SCCACHE_DISABLE=1 bypasses sccache unconditionally", t => {
  const { root, fakeCompiler } = makeSandbox(t);
  const broken = join(root, "broken-sccache");
  writeFileSync(broken, "#!/bin/sh\nexit 99\n", { mode: 0o755 });
  chmodSync(broken, 0o755);

  const res = spawnSync("sh", [WRAP, fakeCompiler, "-vV"], {
    env: {
      ...process.env,
      FERRYX_SCCACHE_DISABLE: "1",
      FERRYX_SCCACHE_BIN: broken,
    },
    encoding: "utf8",
  });
  assert.equal(res.status, 0, res.stderr);
  assert.equal(res.stdout.trim(), "FAKE_RUSTC:-vV");
});

test("run as cargo runs it, the compiler receives hyphenated CARGO_BIN_EXE variables", t => {
  const { root } = makeSandbox(t);
  const stub = join(root, "stub-sccache");
  writeFileSync(stub, "#!/bin/sh\nexit 0\n", { mode: 0o755 });

  // Spawned directly, so the wrapper's own shebang picks the shell.
  const res = spawnSync(WRAP, ["env"], {
    env: {
      ...process.env,
      "CARGO_BIN_EXE_ferryx-cli": "/target/debug/ferryx-cli",
      FERRYX_SCCACHE_DISABLE: "1",
      FERRYX_SCCACHE_BIN: stub,
    },
    encoding: "utf8",
  });
  assert.equal(res.status, 0, res.stderr);
  assert.match(res.stdout, /^CARGO_BIN_EXE_ferryx-cli=\/target\/debug\/ferryx-cli$/m);
});

test("--fx-env names the wrapper itself as RUSTC_WRAPPER on Linux and macOS", t => {
  const { root } = makeSandbox(t);
  const stub = join(root, "stub-sccache");
  writeFileSync(stub, "#!/bin/sh\nexit 0\n", { mode: 0o755 });

  const res = spawnSync("sh", [WRAP, "--fx-env"], {
    env: { ...process.env, FERRYX_SCCACHE_MODE: "local", FERRYX_SCCACHE_BIN: stub },
    encoding: "utf8",
  });
  assert.equal(res.status, 0, res.stderr);
  assert.equal(res.stdout, `export RUSTC_WRAPPER='${realpathSync(WRAP)}'\n`);
});

test("--fx-env fails when no sccache binary exists", t => {
  const { root } = makeSandbox(t);
  const res = spawnSync("sh", [WRAP, "--fx-env"], {
    env: { ...process.env, HOME: root, PATH: "/usr/bin:/bin", FERRYX_SCCACHE_BIN: join(root, "missing") },
    encoding: "utf8",
  });
  assert.equal(res.status, 1);
  assert.match(res.stderr, /sccache binary not found/);
});

test("an s3.env with only the bucket token selects the shared R2 bucket over TLS", t => {
  const { root, stateDir } = makeSandbox(t);
  const s3Env = join(root, "s3.env");
  writeFileSync(s3Env, "AWS_ACCESS_KEY_ID=test\nAWS_SECRET_ACCESS_KEY=test\n");
  const stub = join(root, "stub-sccache");
  writeFileSync(
    stub,
    '#!/bin/sh\necho "$SCCACHE_ENDPOINT $SCCACHE_BUCKET $SCCACHE_REGION $SCCACHE_S3_USE_SSL $SCCACHE_S3_KEY_PREFIX"\n',
    { mode: 0o755 },
  );
  const res = spawnSync("sh", [WRAP, "--show-stats"], {
    env: {
      ...process.env,
      FERRYX_SCCACHE_MODE: "s3",
      FERRYX_SCCACHE_BIN: stub,
      FERRYX_SCCACHE_S3_ENV: s3Env,
      FERRYX_SCCACHE_STATE_DIR: stateDir,
    },
    encoding: "utf8",
  });
  assert.equal(res.status, 0, res.stderr);
  assert.equal(
    res.stdout.trim(),
    "https://b1c1bfc44b1313b6f51553095ccb2eb4.r2.cloudflarestorage.com ferryx-sccache auto true ferryx-v2",
  );
});

test("a run keeps its wrapper when another checkout replaces the host's shared one", t => {
  const { root } = makeSandbox(t);
  const home = join(root, "home");
  const payload = join(root, "payload");
  const sccache = join(home, ".local/share/sccache/0.21.0/sccache");
  const shared = join(home, ".local/bin/sccache-wrap");
  for (const dir of [payload, dirname(sccache), dirname(shared), join(home, ".config/sccache"), join(home, ".cargo")]) {
    mkdirSync(dir, { recursive: true });
  }
  // A host that is already set up, so nothing is installed.
  writeFileSync(sccache, "#!/bin/sh\nexit 0\n", { mode: 0o755 });
  const wrapper = readFileSync(WRAP);
  writeFileSync(shared, wrapper, { mode: 0o755 });
  writeFileSync(join(payload, "sccache-wrap"), wrapper);
  writeFileSync(join(payload, "s3.toml"), "");
  writeFileSync(join(home, ".config/sccache/s3.toml"), "");
  writeFileSync(join(home, ".cargo/config.toml"), `rustc-wrapper = "${shared}"\n`);
  const tar = spawnSync("tar", ["-czf", "-", "-C", payload, "."]);
  assert.equal(tar.status, 0, String(tar.stderr));

  const env = { PATH: process.env.PATH, HOME: home, FERRYX_SCCACHE_MODE: "local", FERRYX_INSTALL_JANITOR: "0" };
  // As build-remote.sh sends them: the setup and the build environment run in separate shells.
  const script = name => readFileSync(join(dirname(WRAP), name), "utf8");
  const setup = spawnSync("sh", ["-c", `fx_scc_payload='${tar.stdout.toString("base64")}'\n${script("ensure-host.sh")}`], { env, encoding: "utf8" });
  assert.equal(setup.status, 0, setup.stderr);

  writeFileSync(shared, "#!/bin/sh\nexit 99\n");
  const sum = spawnSync("sh", ["-c", "cksum <\"$1\" | tr ' ' -", "sum", WRAP], { encoding: "utf8" }).stdout.trim();
  const build = spawnSync("sh", ["-c", `fx_scc_sum=${sum}\n${script("build-env.sh")}\nprintf 'RUN_WRAPPER=%s\\n' "$RUSTC_WRAPPER"\n`], { env, encoding: "utf8" });
  assert.equal(build.status, 0, build.stderr);
  assert.deepEqual(readFileSync(build.stdout.match(/^RUN_WRAPPER=(.+)$/m)[1]), wrapper);
});
