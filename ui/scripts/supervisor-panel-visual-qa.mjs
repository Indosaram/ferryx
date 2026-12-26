#!/usr/bin/env bun
/**
 * ui/scripts/supervisor-panel-visual-qa.mjs
 *
 * Captures the Supervisor panel showcase (ui/supervisor-panel-qa.html) at 1440 px (desktop and
 * phone surfaces side by side) and at 390 px (phone scale on every block), dark theme, and
 * measures every interactive control's hit area at 390 px from the DOM. Fails when a control is
 * smaller than 44x44 CSS px on the phone, when the page overflows horizontally at 390 px, or when
 * the page logs an error.
 *
 *   bun ui/scripts/supervisor-panel-visual-qa.mjs --evidence-dir <dir>
 *   bun ui/scripts/supervisor-panel-visual-qa.mjs --evidence-dir <dir> --orchestration
 *
 * --orchestration captures instead the parts, delivery and backlog panel (`?panel=orchestration`):
 * every state, desktop at 1280 px and phone at 390 px, light and dark, plus the confirm steps
 * open and a `saved` shot after changing a delivery mode, reordering and cancelling a backlog
 * item. It fails on horizontal overflow, a logged error, a capture that cannot be reached or a
 * change the page does not show.
 *
 * Starts its own Vite dev server on a free port and a headless browser on a throwaway profile;
 * both stop before exit.
 */

import { spawn } from "node:child_process";
import { createRequire } from "node:module";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const repo = join(fileURLToPath(import.meta.url), "..", "..", "..");  // <repo>/ui/scripts/<file>
const MIN_TARGET = 44;

function parseArgs(argv) {
  const args = { evidenceDir: null, orchestration: false };
  for (let i = 0; i < argv.length; i += 1) {
    if (argv[i] === "--evidence-dir") args.evidenceDir = argv[++i];
    else if (argv[i] === "--orchestration") args.orchestration = true;
    else {
      console.error(`supervisor-panel-visual-qa: unrecognized argument: ${argv[i]}`);
      process.exit(2);
    }
  }
  if (!args.evidenceDir) {
    console.error("usage: bun ui/scripts/supervisor-panel-visual-qa.mjs --evidence-dir <dir> [--orchestration]");
    process.exit(2);
  }
  return args;
}

function loadPlaywright() {
  const require = createRequire(join(repo, "package.json"));
  return require(process.env.PLAYWRIGHT_CORE_PATH ?? join(repo, "ui", "node_modules", "playwright-core"));
}

function freePort() {
  return new Promise((resolve, reject) => {
    const server = createServer();
    server.once("error", reject);
    server.listen(0, "127.0.0.1", () => {
      const { port } = server.address();
      server.close(() => resolve(port));
    });
  });
}

/** Resolves once Vite prints its ready line; rejects when it exits first or stays silent for 60s. */
function startVite(port) {
  const child = spawn("bun", ["--bun", "vite"], {
    cwd: join(repo, "ui"),
    env: { ...process.env, FERRYX_DEV_PORT: String(port) },
    stdio: ["ignore", "pipe", "pipe"],
  });
  const ready = new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error("vite did not report ready within 60s")), 60_000);
    let output = "";
    const onData = (chunk) => {
      output += chunk.toString();
      if (/ready in/i.test(output)) {
        clearTimeout(timer);
        resolve();
      }
    };
    child.stdout.on("data", onData);
    child.stderr.on("data", onData);
    child.once("exit", (code) => {
      clearTimeout(timer);
      reject(new Error(`vite exited (${code}) before ready:\n${output}`));
    });
  });
  return { child, ready };
}

async function settle(page) {
  await page.waitForSelector('html[data-qa-ready="true"]', { timeout: 30_000 });
  await page.waitForSelector('[data-testid="supervisor-panel-showcase"]', { timeout: 15_000 });
  await page.evaluate(() => document.fonts.ready.then(() => undefined));
  await page.evaluate(() => new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(() => resolve(undefined)))));
}

/** Every visible interactive control with its rect, label and the block it sits in. */
const HIT_TARGET_PROBE = (minTarget) => {
  const selector = 'button, a[href], input, textarea, select, [role="button"], [role="option"], [role="menuitem"], [role="tab"], [tabindex]:not([tabindex="-1"])';
  const text = (el) => (el.getAttribute("aria-label") || el.textContent || el.getAttribute("placeholder") || "").replace(/\s+/g, " ").trim().slice(0, 80);
  const targets = [];
  for (const el of document.querySelectorAll(selector)) {
    const rect = el.getBoundingClientRect();
    const style = getComputedStyle(el);
    if (rect.width === 0 || rect.height === 0 || style.visibility === "hidden" || style.display === "none") continue;
    const block = el.closest("section")?.querySelector("h2")?.textContent?.trim() ?? null;
    targets.push({
      tag: el.tagName.toLowerCase(),
      role: el.getAttribute("role"),
      label: text(el),
      block,
      width: Math.round(rect.width * 10) / 10,
      height: Math.round(rect.height * 10) / 10,
      x: Math.round(rect.x),
      y: Math.round(rect.y + window.scrollY),
      ok: rect.width >= minTarget && rect.height >= minTarget,
    });
  }
  const doc = document.documentElement;
  return {
    targets,
    undersized: targets.filter((target) => !target.ok),
    overflowX: doc.scrollWidth > doc.clientWidth ? { scrollWidth: doc.scrollWidth, clientWidth: doc.clientWidth } : null,
  };
};

const CAPTURES = [
  { name: "showcase-1440-dark", path: "/supervisor-panel-qa.html?theme=dark", viewport: { width: 1440, height: 900 }, measure: false },
  { name: "showcase-390-dark", path: "/supervisor-panel-qa.html?theme=dark&touch=1", viewport: { width: 390, height: 844 }, measure: true, touch: true },
];

const ORCHESTRATION_STATES = ["full", "empty", "paused", "offline", "refused"];
const ORCHESTRATION_SIZES = [
  { surface: "desktop", viewport: { width: 1280, height: 900 } },
  { surface: "phone", viewport: { width: 390, height: 844 } },
];

/** Anything reaching past the window's sides, or a page or scroller that scrolls sideways. */
const OVERFLOW_PROBE = () => {
  const found = [];
  const doc = document.documentElement;
  if (doc.scrollWidth > doc.clientWidth) found.push(`page ${doc.scrollWidth} > ${doc.clientWidth}`);
  for (const el of document.querySelectorAll('[data-testid="qa-orchestration"] *')) {
    const rect = el.getBoundingClientRect();
    if (rect.width <= 1 || rect.height <= 1) continue;
    const scrolls = /auto|scroll/.test(getComputedStyle(el).overflowX) && el.scrollWidth > el.clientWidth + 1;
    if (scrolls || rect.right > window.innerWidth + 1 || rect.left < -1) {
      found.push(`${el.tagName.toLowerCase()} "${(el.getAttribute("aria-label") || el.textContent || "").trim().slice(0, 60)}"`);
    }
  }
  return found.slice(0, 10);
};

/** How much the tallest vertical scroller hides, so the viewport can grow to show all of it. */
const HIDDEN_HEIGHT_PROBE = () =>
  Math.max(0, ...Array.from(document.querySelectorAll('[data-testid="qa-orchestration"] *'), (el) =>
    /auto|scroll/.test(getComputedStyle(el).overflowY) ? el.scrollHeight - el.clientHeight : 0));

const BACKLOG_TITLES = () =>
  Array.from(document.querySelectorAll('[data-testid="backlog-item"]'), (item) => item.querySelector("p")?.textContent ?? "");

/**
 * Changes a delivery mode, a backlog priority and cancels an item through the panel's controls,
 * then checks the page shows what the hub saved. Returns what was observed before and after.
 */
async function saveChanges(page, name, report) {
  const fail = (message) => report.failures.push(`${name}: ${message}`);
  // Waits for the hub's answer to reach the page; the checks below name what did not.
  const answered = async (predicate, arg) => {
    try {
      await page.waitForFunction(predicate, arg, { timeout: 15_000 });
    } catch (error) {
      if (error.name !== "TimeoutError") throw error;
    }
  };
  const modeSelect = 'select[aria-label="ferryx"]';
  const before = { mode: await page.inputValue(modeSelect), order: await page.evaluate(BACKLOG_TITLES) };
  const [asking, running, waiting] = before.order;
  const mode = before.mode === "local" ? "pr" : "local";

  await page.selectOption(modeSelect, mode);
  await answered(([selector, value]) => {
    const select = document.querySelector(selector);
    return select?.value === value && !select.disabled;
  }, [modeSelect, mode]);

  // The waiting item goes to the highest priority, ahead of the running one.
  await page.selectOption(`select[aria-label="Priority of ${waiting}"]`, "0");
  await answered(([ahead, behind]) => {
    const titles = Array.from(document.querySelectorAll('[data-testid="backlog-item"]'), (item) => item.querySelector("p")?.textContent);
    return titles.indexOf(ahead) < titles.indexOf(behind);
  }, [waiting, running]);
  const reordered = await page.evaluate(BACKLOG_TITLES);

  // The item with a question is not running, so it is cancelled without a confirmation; the
  // reordered pair stays on screen.
  await page.click(`button[aria-label="Cancel ${asking}"]`);
  await answered((title) =>
    Array.from(document.querySelectorAll('[data-testid="backlog-item"]')).every((item) => item.querySelector("p")?.textContent !== title), asking);

  const after = { mode: await page.inputValue(modeSelect), order: await page.evaluate(BACKLOG_TITLES) };
  if (after.mode !== mode) fail(`delivery mode of ferryx shows "${after.mode}", expected "${mode}"`);
  if (!(before.order.indexOf(waiting) > before.order.indexOf(running) && reordered.indexOf(waiting) < reordered.indexOf(running))) {
    fail(`"${waiting}" did not move ahead of "${running}": ${JSON.stringify(before.order)} -> ${JSON.stringify(reordered)}`);
  }
  if (after.order.includes(asking)) fail(`cancelled item "${asking}" is still listed`);
  const expected = [waiting, running];
  if (JSON.stringify(after.order) !== JSON.stringify(expected)) {
    fail(`backlog shows ${JSON.stringify(after.order)}, expected ${JSON.stringify(expected)}`);
  }
  return { before, reordered, after, cancelled: asking };
}

async function captureOrchestration(context, port, evidenceDir, report) {
  for (const theme of ["light", "dark"]) {
    for (const { surface, viewport } of ORCHESTRATION_SIZES) {
      const shots = [
        ...ORCHESTRATION_STATES.map((state) => ({ kind: state, state })),
        { kind: "confirm", state: "full" },
        { kind: "saved", state: "full" },
      ];
      for (const { kind, state } of shots) {
        const name = `orchestration-${kind}-${viewport.width}-${theme}`;
        const page = await context.newPage();
        page.on("console", (message) => {
          if (message.type() === "error") report.consoleErrors.push(`${name}: ${message.text()}`);
        });
        page.on("pageerror", (error) => report.consoleErrors.push(`${name}: pageerror ${error.message}`));
        try {
          await page.setViewportSize(viewport);
          await page.goto(`http://127.0.0.1:${port}/supervisor-panel-qa.html?panel=orchestration&surface=${surface}&state=${state}&theme=${theme}`, { waitUntil: "load" });
          await page.waitForSelector('html[data-qa-ready="true"]', { timeout: 30_000 });
          if (surface === "phone") await page.click('[data-testid="phone-supervisor-open-agents"]', { timeout: 15_000 });
          if (state === "offline") {
            await page.waitForSelector('[data-testid="orchestration-panel"] [role="alert"]', { timeout: 15_000 });
          } else {
            await page.waitForSelector('[data-testid="orchestration-backlog"]', { timeout: 15_000 });
            // Finished deliveries and the delivery choice start folded.
            await page.evaluate(() => {
              for (const details of document.querySelectorAll('[data-testid="orchestration-panel"] details')) {
                if (/deliver/i.test(details.querySelector("summary")?.textContent ?? "")) details.open = true;
              }
            });
          }
          if (state === "refused") {
            await page.click('button[aria-label^="Try delivering again: Tidy"]');
            await page.waitForSelector('[data-testid="delivery-item"] [role="alert"]', { timeout: 15_000 });
          }
          const changes = kind === "saved" ? await saveChanges(page, name, report) : undefined;
          if (kind === "confirm") {
            await page.click('button[aria-label^="No, do not deliver"]');
            await page.click('[data-testid="backlog-item"] button[aria-label^="Cancel Rewrite"]');
          }
          await page.evaluate(() => document.fonts.ready.then(() => undefined));
          const hidden = await page.evaluate(HIDDEN_HEIGHT_PROBE);
          if (hidden > 0) await page.setViewportSize({ width: viewport.width, height: viewport.height + hidden });
          await page.evaluate(() => new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(() => resolve(undefined)))));
          const shot = join(evidenceDir, `${name}.png`);
          await page.screenshot({ path: shot, fullPage: true, animations: "disabled" });
          const overflow = await page.evaluate(OVERFLOW_PROBE);
          report.captures[name] = { screenshot: shot, viewport, overflow, ...(changes ? { changes } : {}) };
          if (overflow.length > 0) report.failures.push(`${name}: horizontal overflow: ${overflow.join("; ")}`);
          console.log(`captured ${shot}`);
        } catch (error) {
          report.failures.push(`${name}: ${error.message}`);
        }
        await page.close();
      }
    }
  }
}

async function main() {
  const args = parseArgs(process.argv.slice(2));
  mkdirSync(args.evidenceDir, { recursive: true });
  const port = await freePort();
  const vite = startVite(port);
  const profile = mkdtempSync(join(tmpdir(), "supervisor-panel-qa-"));
  const report = { port, captures: {}, consoleErrors: [], failures: [] };
  let context = null;
  try {
    await vite.ready;
    const { chromium } = loadPlaywright();
    context = await chromium.launchPersistentContext(profile, {
      channel: process.env.PLAYWRIGHT_CHANNEL ?? "chrome",
      headless: true,
      colorScheme: "dark",
    });
    if (args.orchestration) await captureOrchestration(context, port, args.evidenceDir, report);
    for (const capture of args.orchestration ? [] : CAPTURES) {
      const page = await context.newPage();
      page.on("console", (message) => {
        if (message.type() === "error") report.consoleErrors.push(`${capture.name}: ${message.text()}`);
      });
      page.on("pageerror", (error) => report.consoleErrors.push(`${capture.name}: pageerror ${error.message}`));
      await page.setViewportSize(capture.viewport);
      await page.goto(`http://127.0.0.1:${port}${capture.path}`, { waitUntil: "load" });
      await settle(page);
      const shot = join(args.evidenceDir, `${capture.name}.png`);
      await page.screenshot({ path: shot, fullPage: true });
      const entry = { screenshot: shot, viewport: capture.viewport };
      if (capture.measure) {
        const measured = await page.evaluate(HIT_TARGET_PROBE, MIN_TARGET);
        entry.hitTargets = { minTarget: MIN_TARGET, count: measured.targets.length, undersized: measured.undersized, all: measured.targets };
        entry.overflowX = measured.overflowX;
        for (const target of measured.undersized) {
          report.failures.push(`${capture.name}: ${target.tag}${target.role ? `[${target.role}]` : ""} "${target.label}" in "${target.block}" is ${target.width}x${target.height}`);
        }
        if (measured.overflowX) report.failures.push(`${capture.name}: horizontal overflow ${JSON.stringify(measured.overflowX)}`);
      }
      report.captures[capture.name] = entry;
      await page.close();
    }
  } finally {
    await context?.close();
    vite.child.kill("SIGTERM");
    rmSync(profile, { recursive: true, force: true });
  }

  for (const error of report.consoleErrors) report.failures.push(`console: ${error}`);
  const reportName = args.orchestration ? "supervisor-orchestration-report.json" : "supervisor-panel-hit-targets.json";
  writeFileSync(join(args.evidenceDir, reportName), `${JSON.stringify(report, null, 2)}\n`);
  if (report.failures.length > 0) {
    console.error(`supervisor-panel-visual-qa: ${report.failures.length} failure(s)`);
    for (const failure of report.failures) console.error(`  ${failure}`);
    process.exit(1);
  }
  if (args.orchestration) {
    console.log(`supervisor-panel-visual-qa: ok, ${Object.keys(report.captures).length} captures, no overflow or console errors`);
    return;
  }
  const phone = report.captures["showcase-390-dark"].hitTargets;
  console.log(`supervisor-panel-visual-qa: ok, ${phone.count} controls at 390 px, all >= ${MIN_TARGET} px`);
}

await main();
