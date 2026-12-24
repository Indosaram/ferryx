// Renders host settings' microphone states (ui/rd-host-mic-qa.html: the real
// RemoteDesktopHostSection against the real command names, fed fixtures that
// src-tauri's `ui_mic_fixtures_match_the_host_state_contract` pins to
// RdHostState) in headless Chrome, checks each state in the DOM and saves one
// screenshot per state. Start the UI dev server first:
//   FERRYX_DEV_PORT=43921 bun run --cwd ui dev
//   bun scripts/qa/rd-host-mic-visual.mjs --out <dir> [--base http://127.0.0.1:43921]
import { mkdir } from "node:fs/promises";

const flag = (name) => {
  const index = process.argv.indexOf(name);
  return index >= 0 ? process.argv[index + 1] : undefined;
};
const output = flag("--out");
if (!output) throw new Error("Pass an evidence directory: --out <dir>");
const base = flag("--base") ?? "http://127.0.0.1:43921";
const chrome = process.env.CHROME_PATH ?? {
  win32: "C:/Program Files/Google/Chrome/Application/chrome.exe",
  darwin: "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
  linux: "google-chrome",
}[process.platform];

// Each state: the page scenario, an optional click, and the DOM it must show.
const STATES = [
  {
    name: "grant-off",
    check: `(() => {
      const grant = document.querySelector('button[role="switch"][aria-label="Allow microphone"]');
      if (!grant) return ["no microphone switch"];
      return grant.getAttribute("aria-checked") === "false" ? [] : ["grant is not off"];
    })()`,
  },
  {
    name: "grant-on",
    check: `(() => {
      const grant = document.querySelector('button[role="switch"][aria-label="Allow microphone"]');
      return grant && grant.getAttribute("aria-checked") === "true" ? [] : ["grant is not on"];
    })()`,
  },
  {
    name: "not-installed",
    check: `(() => {
      const failures = [];
      const sink = document.querySelector('[data-testid="rd-host-mic-sink"]');
      if (sink?.dataset.sink !== "notInstalled") failures.push("sink " + sink?.dataset.sink);
      const install = [...document.querySelectorAll("button")].find((b) => b.textContent.trim() === "Install");
      if (!install || install.disabled) failures.push("no enabled Install button");
      return failures;
    })()`,
  },
  {
    name: "install-error",
    click: `[...document.querySelectorAll("button")].find((b) => b.textContent.trim() === "Install").click()`,
    waitFor: '[data-testid="rd-host-mic-error"]',
    check: `(() => {
      const failures = [];
      const alert = document.querySelector('[data-testid="rd-host-mic-error"]');
      if (alert?.dataset.code !== "MIC_INSTALL_CANCELLED") failures.push("error code " + alert?.dataset.code);
      if (!alert?.textContent.includes("administrator prompt was dismissed")) failures.push("error text");
      const sink = document.querySelector('[data-testid="rd-host-mic-sink"]');
      if (sink?.dataset.sink !== "notInstalled") failures.push("sink " + sink?.dataset.sink);
      return failures;
    })()`,
  },
  {
    name: "in-use",
    check: `(() => {
      const line = document.querySelector('[data-testid="rd-host-mic-in-use"]');
      return line?.textContent.includes("Microphone in use by MacBook Air") ? [] : ["no in-use line"];
    })()`,
  },
];

await mkdir(output, { recursive: true });
const browser = Bun.spawn([
  chrome,
  "--headless=new", "--disable-gpu", "--no-first-run", "--remote-debugging-port=0",
  `--user-data-dir=${output}/cdp-profile`, "about:blank",
], { stdout: "pipe", stderr: "pipe" });
const deadline = setTimeout(() => browser.kill(), 90000);
try {
  let stderr = "";
  let address;
  for await (const chunk of browser.stderr) {
    stderr += new TextDecoder().decode(chunk);
    address = stderr.match(/DevTools listening on (ws:\/\/[^\s]+)/)?.[1];
    if (address) break;
  }
  if (!address) throw new Error(`No DevTools endpoint: ${stderr}`);
  const socket = new WebSocket(address);
  const pending = new Map();
  let sequence = 0;
  const pageErrors = [];
  socket.addEventListener("message", ({ data }) => {
    const message = JSON.parse(data);
    if (message.id) {
      const request = pending.get(message.id);
      pending.delete(message.id);
      if (message.error) request?.reject(new Error(JSON.stringify(message.error)));
      else request?.resolve(message.result);
    } else if (message.method === "Runtime.exceptionThrown") {
      pageErrors.push(JSON.stringify(message.params.exceptionDetails?.exception?.description ?? message.params));
    }
  });
  await new Promise((resolve, reject) => {
    socket.addEventListener("open", resolve, { once: true });
    socket.addEventListener("error", reject, { once: true });
  });
  const send = (method, params = {}, sessionId) => new Promise((resolve, reject) => {
    const id = ++sequence;
    pending.set(id, { resolve, reject });
    socket.send(JSON.stringify({ id, method, params, sessionId }));
  });
  const evaluate = async (expression, sessionId) => {
    const result = await send("Runtime.evaluate", { expression, awaitPromise: true, returnByValue: true }, sessionId);
    if (result.exceptionDetails) throw new Error(JSON.stringify(result.exceptionDetails));
    return result.result?.value;
  };
  const waitFor = (selector) => `new Promise((resolve, reject) => {
    const found = () => document.querySelector(${JSON.stringify(selector)});
    if (found()) return resolve(true);
    const observer = new MutationObserver(() => { if (found()) { observer.disconnect(); resolve(true); } });
    observer.observe(document, { childList: true, subtree: true, attributes: true });
    setTimeout(() => { observer.disconnect(); reject(new Error("missing " + ${JSON.stringify(selector)} + ": " + document.body.innerText)); }, 15000);
  })`;
  const { targetId } = await send("Target.createTarget", { url: "about:blank" });
  const { sessionId } = await send("Target.attachToTarget", { targetId, flatten: true });
  await send("Runtime.enable", {}, sessionId);
  await send("Page.enable", {}, sessionId);
  await send("Page.addScriptToEvaluateOnNewDocument", {
    source: `document.addEventListener('DOMContentLoaded',()=>{const style=document.createElement('style');style.textContent='*,*::before,*::after{transition:none!important;animation:none!important}';document.head.append(style)})`,
  }, sessionId);
  await send("Emulation.setDeviceMetricsOverride", { width: 720, height: 980, deviceScaleFactor: 2, mobile: false }, sessionId);
  const report = { base, failures: [], captures: [] };
  for (const state of STATES) {
    await send("Page.navigate", { url: `${base}/rd-host-mic-qa.html?state=${state.name}&theme=dark` }, sessionId);
    // The switch is enabled only once the host state has loaded.
    await evaluate(waitFor('button[role="switch"][aria-label="Allow microphone"]:not([disabled])'), sessionId);
    await evaluate(waitFor('[data-testid="rd-host-mic-sink"]'), sessionId);
    if (state.click) await evaluate(state.click, sessionId);
    if (state.waitFor) await evaluate(waitFor(state.waitFor), sessionId);
    const failures = (await evaluate(state.check, sessionId)) ?? ["check returned nothing"];
    const { data } = await send("Page.captureScreenshot", { format: "png", captureBeyondViewport: true }, sessionId);
    const file = `${output}/task-11-${state.name}.png`;
    await Bun.write(file, Buffer.from(data, "base64"));
    report.captures.push({ name: state.name, file, failures });
    for (const failure of failures) report.failures.push(`${state.name}: ${failure}`);
    console.log(`CAPTURED ${state.name}${failures.length ? ` FAIL ${failures.join("; ")}` : " OK"}`);
  }
  for (const error of pageErrors) report.failures.push(`page error: ${error}`);
  await Bun.write(`${output}/report.json`, JSON.stringify(report, null, 2));
  console.log(report.failures.length ? `RD_HOST_MIC_VISUAL FAIL ${report.failures.length}` : "RD_HOST_MIC_VISUAL OK");
  if (report.failures.length > 0) process.exitCode = 1;
  await send("Browser.close");
  socket.close();
} finally {
  clearTimeout(deadline);
  browser.kill();
}
