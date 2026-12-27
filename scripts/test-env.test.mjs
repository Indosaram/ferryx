import { expect, test } from "bun:test";
import { chmodSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";

import { testEnv } from "./lib/test-env.mjs";

const ROOT = resolve(import.meta.dir, "..");
// What a build host that runs Ferryx itself exports.
const HOST = { FERRYX_HANDOVER_V5: "0", FERRYX_ACCOUNT_ORIGIN: "https://relay.example.invalid" };
const KEPT = { FERRYX_BASE_BIN_DIR: "/base", FERRYX_RELAY_BIN: "/relay", FERRYX_PROBE_TEXT: "x" };

const names = (text) => text.split("\n").map((line) => line.split("=")[0]).filter((name) => name.startsWith("FERRYX_"));

test("testEnv keeps documented inputs and drops the machine's settings", () => {
  expect(testEnv({ ...HOST, ...KEPT, PATH: "/bin" })).toEqual({ ...KEPT, PATH: "/bin" });
});

test.skipIf(process.platform === "win32")("the shell form applies the same list", () => {
  const run = Bun.spawnSync(["sh", "-c",
    '. scripts/lib/test-env.sh; eval "$(fx_scrub_script scripts/lib/test-inputs.txt)"; env'],
  { cwd: ROOT, env: { PATH: process.env.PATH, ...HOST, ...KEPT } });
  expect(run.exitCode).toBe(0);
  expect(names(run.stdout.toString()).sort()).toEqual(Object.keys(KEPT).sort());
});

test.skipIf(process.platform === "win32")("the handover harness hands its daemons none of the machine's settings", () => {
  const dir = mkdtempSync(join(tmpdir(), "fx-test-env-"));
  try {
    const daemon = join(dir, "daemon");
    const seen = join(dir, "env");
    writeFileSync(daemon, `#!/bin/sh\nenv > "${seen}"\n`);
    chmodSync(daemon, 0o755);
    Bun.spawnSync([process.execPath, "scripts/verify-daemon-handover.mjs", daemon, daemon, "--v5"],
      { cwd: ROOT, env: { ...process.env, ...HOST } });
    const inherited = names(readFileSync(seen, "utf8")).filter((name) => name in HOST);
    expect(inherited).toEqual([]);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});
