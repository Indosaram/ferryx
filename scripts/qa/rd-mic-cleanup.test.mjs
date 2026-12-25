import { expect, test } from "bun:test";
import { spawn } from "node:child_process";
import path from "node:path";

const MODULE = path.join(import.meta.dir, "rd-mic-cleanup.mjs");

/** Runs `body` with a stack in its own process and sends `signal` once it says READY. */
async function harness(body, signal) {
  const script = `
    import { writeSync } from "node:fs";
    import { cleanupStack } from ${JSON.stringify(MODULE)};
    const say = (line) => writeSync(1, line + "\\n");
    const cleanups = cleanupStack((error) => say("failed: " + error.message));
    ${body}`;
  const child = spawn(process.execPath, ["-e", script], { stdio: ["ignore", "pipe", "inherit"] });
  let said = "";
  child.stdout.on("data", (chunk) => {
    const ready = said.includes("READY");
    said += chunk;
    if (signal && !ready && said.includes("READY")) child.kill(signal);
  });
  const code = await new Promise((resolve) => child.on("close", resolve));
  return { code, said: said.trim().split("\n") };
}

const WAITING = `
  cleanups.add(async () => say("first"));
  cleanups.add(async () => { throw new Error("second"); });
  setInterval(() => {}, 1 << 30);
  say("READY");`;

test.skipIf(process.platform === "win32").each([
  ["SIGINT", 130],
  ["SIGTERM", 143],
])("%s undoes everything, last first, and exits %d", async (signal, exit) => {
  expect(await harness(WAITING, signal)).toEqual({ code: exit, said: ["READY", "failed: second", "first"] });
}, 30_000);

test.skipIf(process.platform === "win32")("a signal keeps its exit code when the interrupted run cleans up as well", async () => {
  const body = `
    let interrupted;
    const work = new Promise((_, reject) => (interrupted = reject));
    cleanups.add(async () => say("undone"));
    cleanups.add(async () => {
      interrupted(new Error("its service is gone"));
      Promise.reject(new Error("nobody waits"));
      await new Promise((resolve) => setImmediate(resolve));
    });
    setInterval(() => {}, 1 << 30);
    say("READY");
    try { await work; } catch {} finally { await cleanups.run(); }
    process.exit(1);`;

  expect(await harness(body, "SIGTERM")).toEqual({ code: 143, said: ["READY", "failed: nobody waits", "undone"] });
}, 30_000);

test("what is made while the cleanup runs is undone too and stops its maker", async () => {
  const body = `
    cleanups.add(async () => {
      try { cleanups.add(async () => say("late")); } catch { say("stopped"); }
    });
    await cleanups.run();
    await cleanups.run();
    process.exit(0);`;

  expect(await harness(body)).toEqual({ code: 0, said: ["stopped", "late"] });
}, 30_000);
