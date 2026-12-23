import { expect, test } from "bun:test";
import { spawn, spawnSync } from "node:child_process";
import { chmod, mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";

import { LINUX_HOST_RECORD, LINUX_WAIT_MIC, STAMPER, clockWindows } from "./rd-mic-host.mjs";

/** Runs a host script against a PipeWire that shows `graph`; resolves on the first marker. */
async function host(script, { graph = "", outputs = "ferryx_mic:capture_MONO\nsink:monitor_FL\n" } = {}) {
  const dir = await mkdtemp(path.join(tmpdir(), "rdmic-host-"));
  const fake = async (name, body) => {
    await writeFile(path.join(dir, name), `#!/bin/sh\n${body}\n`);
    await chmod(path.join(dir, name), 0o755);
  };
  await writeFile(path.join(dir, "graph"), graph);
  await writeFile(path.join(dir, "outputs"), outputs);
  await fake("pactl", "echo sink");
  await fake("pw-link", 'case "$1" in -l) cat "$0.d/graph" ;; -o) cat "$0.d/outputs" ;; -i) printf "rdmic_hostrec:input_FL\\nrdmic_hostrec:input_FR\\n" ;; esac'.replaceAll("$0.d", dir));
  await fake("pw-record", "head -c 65536 /dev/zero; exec tail -f /dev/null");
  const child = spawn("sh", ["-c", script, "sh", path.join(dir, "out.raw"), STAMPER], {
    env: { ...process.env, PATH: `${dir}:${process.env.PATH}` }, detached: true, stdio: ["ignore", "pipe", "ignore"],
  });
  let said = "";
  const result = await new Promise((resolve) => {
    child.stdout.on("data", (chunk) => {
      said += chunk;
      if (said.includes("RD_HOST_RECORDING")) resolve({ said, code: null });
    });
    child.on("close", (code) => resolve({ said, code }));
  });
  if (result.code === null) process.kill(-child.pid, "SIGKILL");
  await rm(dir, { recursive: true, force: true });
  return result;
}

const HEARD = "ferryx_mic:capture_MONO\n  |-> input.pw-loopback-7:input_MONO\n";
const PLAYED = "output.pw-loopback-7:output_FL\n  |-> sink:playback_FL\n";

test("recording starts once both ends of the loopback are linked", async () => {
  expect((await host(LINUX_HOST_RECORD, { graph: HEARD + PLAYED })).code).toBeNull();
}, 30_000);

test.each([
  ["nothing is linked", ""],
  ["the loopback hears but does not play", HEARD],
  ["the loopback plays somewhere else", HEARD + PLAYED.replace("sink:", "other:")],
])("recording refuses to start when %s", async (_, graph) => {
  const { said, code } = await host(LINUX_HOST_RECORD, { graph });

  expect(code).toBe(3);
  expect(said).toContain("RD_HOST_ERROR the host loopback never linked");
}, 30_000);

test("the loopback is not started before the microphone exists", async () => {
  const { said, code } = await host(LINUX_WAIT_MIC, { outputs: "sink:monitor_FL\n" });

  expect(code).toBe(3);
  expect(said).toContain("Ferryx Microphone never appeared");
}, 30_000);

test("the stamper ties the samples to the monotonic clock", async () => {
  const dir = await mkdtemp(path.join(tmpdir(), "rdmic-stamp-"));
  const child = spawn("python3", ["-u", "-c", STAMPER, "1", path.join(dir, "out.raw")], { stdio: ["pipe", "pipe", "inherit"] });
  let said = "";
  child.stdout.on("data", (chunk) => (said += chunk));
  // The stampers' clock, not this runtime's `hrtime`, which starts with the process.
  const before = Number(spawnSync("python3", ["-c", "import time; print(time.monotonic_ns())"]).stdout);
  // Two reads of half a second each, so one delivery period is seen.
  child.stdin.write(Buffer.alloc(96_000), () => child.stdin.end(Buffer.alloc(96_000)));
  await new Promise((resolve) => child.on("close", resolve));
  await rm(dir, { recursive: true, force: true });

  const [last] = clockWindows(said).slice(-1);
  // Reports come every half second of audio; the tail after the last one is not repeated.
  expect(last.frames).toBeGreaterThanOrEqual(24_000);
  // The first sample was captured at least the recording's length before it all arrived.
  expect(last.start).toBeLessThan(before);
  expect(last.start).toBeGreaterThan(before - 2e9);
});
