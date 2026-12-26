import { expect, test } from "bun:test";
import { chmodSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";

const SCRIPT = resolve(import.meta.dir, "cargo-test-run.sh");
const REPO_ROOT = resolve(import.meta.dir, "../..");

function makeStubEnv({ withNextest }) {
  const dir = mkdtempSync(join(tmpdir(), "cargo-test-run-"));
  const bin = join(dir, "bin");
  const home = join(dir, "home");
  const log = join(dir, "cargo.log");
  mkdirSync(bin, { recursive: true });
  mkdirSync(home, { recursive: true });
  writeFileSync(join(bin, "cargo"), `#!/usr/bin/env bash\nprintf '%s\\n' "$*" > '${log}'\n`);
  chmodSync(join(bin, "cargo"), 0o755);
  if (withNextest) {
    writeFileSync(join(bin, "cargo-nextest"), "#!/usr/bin/env bash\nexit 0\n");
    chmodSync(join(bin, "cargo-nextest"), 0o755);
  }
  return { dir, bin, home, log };
}

test.skipIf(process.platform === "win32")("cargo-test-run uses cargo-nextest with repo config when available", () => {
  const f = makeStubEnv({ withNextest: true });
  try {
    const r = Bun.spawnSync(
      ["bash", SCRIPT, "--locked", "--manifest-path", "crates/ferryx-hub/Cargo.toml", "--features", "hub-slack"],
      { env: { PATH: `${f.bin}:/usr/bin:/bin`, HOME: f.home } },
    );
    expect(r.exitCode).toBe(0);
    const call = readFileSync(f.log, "utf8").trim();
    expect(call).toBe(
      `nextest run --config-file ${join(REPO_ROOT, ".config/nextest.toml")} --no-fail-fast --no-tests=pass --locked --manifest-path crates/ferryx-hub/Cargo.toml --features hub-slack`,
    );
  } finally {
    rmSync(f.dir, { recursive: true, force: true });
  }
});

test.skipIf(process.platform === "win32")("cargo-test-run falls back cleanly to cargo test -- --test-threads=1 when nextest is absent or disabled", () => {
  for (const [withNextest, envExtra] of [[false, {}], [true, { FERRYX_NO_NEXTEST: "1" }]]) {
    const f = makeStubEnv({ withNextest });
    try {
      const r = Bun.spawnSync(
        ["bash", SCRIPT, "--locked", "--manifest-path", "crates/ferryx-hub/Cargo.toml", "--", "--exact", "foo"],
        { env: { PATH: `${f.bin}:/usr/bin:/bin`, HOME: f.home, ...envExtra } },
      );
      expect(r.exitCode).toBe(0);
      const call = readFileSync(f.log, "utf8").trim();
      expect(call).toBe(
        "test --no-fail-fast --locked --manifest-path crates/ferryx-hub/Cargo.toml -- --test-threads=1 --exact foo",
      );
    } finally {
      rmSync(f.dir, { recursive: true, force: true });
    }
  }
});

test.skipIf(process.platform === "win32")("cargo-test-run forwards --partition to nextest and handles fallback shards safely", () => {
  const f1 = makeStubEnv({ withNextest: true });
  try {
    const r = Bun.spawnSync(
      ["bash", SCRIPT, "--locked", "--manifest-path", "crates/ferryx-hub/Cargo.toml", "--partition", "hash:2/4"],
      { env: { PATH: `${f1.bin}:/usr/bin:/bin`, HOME: f1.home } },
    );
    expect(r.exitCode).toBe(0);
    expect(readFileSync(f1.log, "utf8").trim()).toBe(
      `nextest run --config-file ${join(REPO_ROOT, ".config/nextest.toml")} --no-fail-fast --no-tests=pass --locked --manifest-path crates/ferryx-hub/Cargo.toml --partition hash:2/4`,
    );
  } finally {
    rmSync(f1.dir, { recursive: true, force: true });
  }

  const f2 = makeStubEnv({ withNextest: false });
  try {
    const r1 = Bun.spawnSync(
      ["bash", SCRIPT, "--locked", "--manifest-path", "crates/ferryx-hub/Cargo.toml", "--partition", "hash:1/4"],
      { env: { PATH: `${f2.bin}:/usr/bin:/bin`, HOME: f2.home } },
    );
    expect(r1.exitCode).toBe(0);
    expect(readFileSync(f2.log, "utf8").trim()).toBe(
      "test --no-fail-fast --locked --manifest-path crates/ferryx-hub/Cargo.toml -- --test-threads=1",
    );
    writeFileSync(f2.log, "");
    const r2 = Bun.spawnSync(
      ["bash", SCRIPT, "--locked", "--manifest-path", "crates/ferryx-hub/Cargo.toml", "--partition", "hash:2/4"],
      { env: { PATH: `${f2.bin}:/usr/bin:/bin`, HOME: f2.home } },
    );
    expect(r2.exitCode).toBe(0);
    expect(readFileSync(f2.log, "utf8").trim()).toBe("");
  } finally {
    rmSync(f2.dir, { recursive: true, force: true });
  }
});
