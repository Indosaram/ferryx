import { afterAll, expect, test } from "bun:test";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { pathToFileURL } from "node:url";

// The check that decides whether the navbar geometry suite measures or is skipped. It reads
// PLAYWRIGHT_MODULE when it is loaded, so each case runs it in its own process.
const PROBE = path.resolve(import.meta.dir, "..", "..", "scripts", "navbar-probe.mjs");
const CHECK = `
  const { missingNavbarBrowser } = await import(${JSON.stringify(pathToFileURL(PROBE).href)});
  console.log(JSON.stringify(await missingNavbarBrowser()));
`;
const DIR = mkdtempSync(path.join(tmpdir(), "ferryx-navbar-check-"));

afterAll(() => rmSync(DIR, { recursive: true, force: true }));

/** Runs the check against a Playwright whose Chrome launch runs `launch`. */
async function check(name: string, launch: string) {
  const playwright = path.join(DIR, `${name}.mjs`);
  await Bun.write(playwright, `export const chromium = { launch: async () => { ${launch} } };`);
  const proc = Bun.spawn([process.execPath, "-e", CHECK], {
    env: { ...process.env, PLAYWRIGHT_MODULE: playwright },
    stdout: "pipe",
    stderr: "pipe",
  });
  const [code, out, err] = await Promise.all([
    proc.exited,
    new Response(proc.stdout).text(),
    new Response(proc.stderr).text(),
  ]);
  return { code, out: out.trim(), err };
}

test("a Chrome that starts is measured", async () => {
  const { code, out, err } = await check("starts", "return { close: async () => {} };");
  expect({ code, out, err: code === 0 ? "" : err }).toEqual({ code: 0, out: "null", err: "" });
});

test("a Chrome that is not installed is named as missing", async () => {
  for (const [name, message] of [
    ["no-channel", "Chromium distribution 'chrome' is not found at /opt/google/chrome/chrome"],
    ["no-executable", "browserType.launch: Executable doesn't exist at /ms-playwright/chrome"],
  ]) {
    const { code, out, err } = await check(name, `throw new Error(${JSON.stringify(message)});`);
    expect({ code, err: code === 0 ? "" : err }).toEqual({ code: 0, err: "" });
    expect(typeof JSON.parse(out)).toBe("string");
  }
});

test("an installed Chrome that fails to start is an error", async () => {
  const { code, out, err } = await check("crashes", 'throw new Error("Target crashed at start");');
  expect(code).not.toBe(0);
  expect(out).toBe("");
  expect(err).toContain("Target crashed at start");
});
