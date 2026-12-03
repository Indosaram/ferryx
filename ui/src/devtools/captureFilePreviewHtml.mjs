#!/usr/bin/env bun
// Real-surface capture for the HTML file preview: drives headless Chrome over
// CDP against the browser-rendered file-open harness and screenshots the
// rendered and source modes, so the artifact is the shipped renderer, not a mock.
//
//   bun captureFilePreviewHtml.mjs <evidenceDir> [label] [baseUrl]
import { spawn } from "node:child_process";
import { existsSync } from "node:fs";
import { mkdtemp, mkdir, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";

const [evidenceDir, label = "capture", baseUrl = "http://127.0.0.1:5173"] =
  process.argv.slice(2);
if (!evidenceDir) {
  console.error("usage: bun captureFilePreviewHtml.mjs <evidenceDir> [label] [baseUrl]");
  process.exit(2);
}
await mkdir(evidenceDir, { recursive: true });

const logLines = [];
const say = (line) => {
  logLines.push(line);
  console.log(line);
};

const CHROME_CANDIDATES = [
  process.env.CHROME_BIN,
  "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
  "C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe",
  "C:\\Program Files (x86)\\Google\\Chrome\\Application\\chrome.exe",
  "google-chrome",
  "chromium",
  "chromium-browser",
].filter(Boolean);

function resolveChrome() {
  for (const candidate of CHROME_CANDIDATES) {
    if (existsSync(candidate)) return candidate;
    const found = Bun.which(candidate);
    if (found) return found;
  }
  throw new Error(`no Chrome/Chromium found (tried ${CHROME_CANDIDATES.join(", ")}); set CHROME_BIN`);
}

async function waitForHttp(url, deadlineMs = 20000) {
  const started = Date.now();
  for (;;) {
    try {
      const res = await fetch(url);
      if (res.ok) return await res.json();
    } catch {
      // chrome is still binding the port
    }
    if (Date.now() - started > deadlineMs) throw new Error(`timed out waiting for ${url}`);
    await Bun.sleep(100);
  }
}

const profileDir = await mkdtemp(join(tmpdir(), "fx-html-capture-"));
const chrome = spawn(
  resolveChrome(),
  [
    "--headless=new",
    "--remote-debugging-port=0",
    `--user-data-dir=${profileDir}`,
    "--no-sandbox",
    // The DevTools endpoint rejects upgrades carrying an Origin header unless
    // that origin is allowed; the capture connects from a local script.
    "--remote-allow-origins=*",
    "--disable-gpu",
    "--hide-scrollbars",
    "--window-size=1280,900",
    "about:blank",
  ],
  { stdio: ["ignore", "pipe", "pipe"] },
);

let ws;
try {
  // With port=0 Chrome writes "<port>\n<wsPath>" into DevToolsActivePort; the
  // path carries the browser target id and is not a constant.
  const portFile = join(profileDir, "DevToolsActivePort");
  const started = Date.now();
  let target = null;
  while (!target) {
    try {
      const [port, wsPath] = (await Bun.file(portFile).text()).split("\n");
      if (port?.trim() && wsPath?.trim()) {
        target = `ws://127.0.0.1:${port.trim()}${wsPath.trim()}`;
      }
    } catch {
      // chrome has not written the file yet
    }
    if (!target) {
      if (Date.now() - started > 20000) throw new Error("Chrome never wrote DevToolsActivePort");
      await Bun.sleep(100);
    }
  }

  ws = new WebSocket(target);
  await new Promise((resolve, reject) => {
    ws.addEventListener("open", resolve, { once: true });
    ws.addEventListener("error", reject, { once: true });
  });

  let nextId = 1;
  const pending = new Map();
  ws.addEventListener("message", (event) => {
    const message = JSON.parse(event.data);
    const entry = pending.get(message.id);
    if (!entry) return;
    pending.delete(message.id);
    message.error ? entry.reject(new Error(JSON.stringify(message.error))) : entry.resolve(message.result);
  });
  const send = (method, params = {}, sessionId) =>
    new Promise((resolve, reject) => {
      const id = nextId++;
      pending.set(id, { resolve, reject });
      ws.send(JSON.stringify({ id, method, params, sessionId }));
    });

  const { targetId } = await send("Target.createTarget", { url: "about:blank" });
  const { sessionId } = await send("Target.attachToTarget", { targetId, flatten: true });
  await send("Page.enable", {}, sessionId);
  await send("Runtime.enable", {}, sessionId);
  await send("Emulation.setDeviceMetricsOverride", { width: 1280, height: 900, deviceScaleFactor: 1, mobile: false }, sessionId);

  const evaluate = async (expression) => {
    const { result, exceptionDetails } = await send(
      "Runtime.evaluate",
      { expression, returnByValue: true, awaitPromise: true },
      sessionId,
    );
    if (exceptionDetails) throw new Error(exceptionDetails.text + " " + (exceptionDetails.exception?.description ?? ""));
    return result.value;
  };

  const waitForSelector = (selector) =>
    evaluate(`new Promise((resolve, reject) => {
      const started = Date.now();
      const tick = () => {
        if (document.querySelector(${JSON.stringify(selector)})) return resolve(true);
        if (Date.now() - started > 20000) return reject(new Error("timeout waiting for " + ${JSON.stringify(selector)}));
        setTimeout(tick, 50);
      };
      tick();
    }).catch((error) => String(error))`);

  const screenshot = async (name) => {
    const { data } = await send("Page.captureScreenshot", { format: "png" }, sessionId);
    const path = join(evidenceDir, `${label}-${name}.png`);
    await writeFile(path, Buffer.from(data, "base64"));
    return path;
  };

  // Proves the frame is isolated: reading into it from the app origin must throw.
  const probe = () =>
    evaluate(`(() => {
      const frame = document.querySelector('[data-testid="file-preview-html-frame"]');
      const sourceRows = document.querySelectorAll('[data-testid^="file-preview-html-line-"]');
      const toggle = document.querySelector('[data-testid="file-preview-html-source-toggle"]');
      const toolbar = document.querySelector('[data-testid="file-preview-html-toolbar"]');
      let sameOriginAccess = null;
      try {
        sameOriginAccess = Boolean(frame && frame.contentDocument && frame.contentDocument.title);
      } catch (error) {
        sameOriginAccess = false;
      }
      return JSON.stringify({
        framePresent: Boolean(frame),
        sandbox: frame && frame.getAttribute("sandbox"),
        srcdocLength: frame ? (frame.getAttribute("srcdoc") || "").length : 0,
        togglePressed: toggle && toggle.getAttribute("aria-pressed"),
        toolbarText: toolbar ? toolbar.textContent.trim().slice(0, 80) : null,
        sourceRowCount: sourceRows.length,
        sameOriginAccess,
      });
    })()`);

  await send("Page.navigate", { url: `${baseUrl}/file-open-qa.html` }, sessionId);
  say(`waited for harness: ${await waitForSelector('[data-testid="qa-open-html"]')}`);
  // Drive the real button: the harness registers its file-link listener on the
  // same mount, so a pre-mount event would be dropped.
  await evaluate(`(() => {
    const button = document.querySelector('[data-testid="qa-open-html"]');
    if (!button) throw new Error("Open preview.html button missing");
    button.click();
    return true;
  })()`);
  say(`waited for pane: ${await waitForSelector('[data-testid="file-preview-html"]')}`);
  say(`waited for frame: ${await waitForSelector('[data-testid="file-preview-html-frame"]')}`);
  // The fixture's own inline script writes this stamp; seeing it in the PNG is
  // the proof that scripts run inside the sandbox.
  await Bun.sleep(300);
  const renderedShot = await screenshot("rendered");
  say(`rendered: ${await probe()}`);

  await evaluate(`(() => {
    const toggle = document.querySelector('[data-testid="file-preview-html-source-toggle"]');
    if (!toggle) throw new Error("source toggle missing");
    toggle.click();
    return true;
  })()`);
  say(`waited for source: ${await waitForSelector('[data-testid="file-preview-html-source"]')}`);
  const sourceShot = await screenshot("source");
  say(`source: ${await probe()}`);

  say(`evidence: ${renderedShot} ${sourceShot}`);
} finally {
  try {
    ws?.close();
  } catch {
    // socket already gone
  }
  chrome.kill("SIGKILL");
  await writeFile(join(evidenceDir, `${label}-log.txt`), logLines.join("\n") + "\n");
}
