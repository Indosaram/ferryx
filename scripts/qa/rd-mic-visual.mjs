// Renders the viewer's microphone states (ui/remote-desktop-qa.html: the real
// RemoteDesktopPane fed ui/src/devtools/fixtures/rd-mic-states.json, which
// src-tauri's `the_event_payload_matches_the_ui_fixture` pins to the
// `rd-mic-state` contract), checks each state in the DOM and saves one
// screenshot per state and width. The device picker is a native popup, so it is
// captured from the X display: run under Xvfb with ImageMagick on Linux, with
// the UI dev server already up:
//   FERRYX_DEV_PORT=43921 bun run --cwd ui dev
//   xvfb-run -s "-screen 0 1280x1000x24" bun scripts/qa/rd-mic-visual.mjs --out <dir>
import { mkdir } from "node:fs/promises";

const flag = (name) => {
  const index = process.argv.indexOf(name);
  return index >= 0 ? process.argv[index + 1] : undefined;
};
const output = flag("--out");
if (!output) throw new Error("Pass an evidence directory: --out <dir>");
const base = flag("--base") ?? "http://127.0.0.1:43921";
const chrome = process.env.CHROME_PATH ?? "google-chrome";

const WIDTHS = [1280, 500];
// name, fixture key, and what the pane's microphone switch must show.
const STATES = [
  { name: "off", mic: "off", pressed: "false", blocked: "false", live: "false" },
  { name: "on", mic: "on", pressed: "true", blocked: "false", live: "true" },
  { name: "not_granted", mic: "not_granted", pressed: "false", blocked: "true", live: "false" },
  { name: "permission_denied", mic: "permission_denied", pressed: "false", blocked: "false", live: "false" },
  { name: "opening", mic: "opening", pressed: "true", blocked: "false", live: "false" },
  { name: "device_error", mic: "device_error", pressed: "true", blocked: "false", live: "false" },
  { name: "other_pane_active", mic: "other_pane_active", pressed: "false", blocked: "false", live: "false" },
  { name: "device-picker", mic: "off", pressed: "false", blocked: "false", live: "false", picker: true },
  { name: "stats-mic-active", mic: "on", pressed: "true", blocked: "false", live: "true", stats: true },
  { name: "stats-mic-inactive", mic: "off", pressed: "false", blocked: "false", live: "false", stats: true },
];

const probe = `(() => {
  const buttons = [...document.querySelectorAll('[data-testid="rd-mic-toggle"]')];
  const notice = document.querySelector('[data-testid="rd-mic-notice"]');
  const details = document.querySelector('[data-testid="rd-session-details"]');
  const overflow = [...details.querySelectorAll("button, select, p, label")]
    .filter((el) => el.getClientRects().length && el.getBoundingClientRect().right > window.innerWidth + 0.5)
    .map((el) => el.getAttribute("aria-label") ?? el.textContent.slice(0, 40));
  return {
    buttons: buttons.map((b) => ({
      pressed: b.getAttribute("aria-pressed"),
      blocked: b.getAttribute("aria-disabled"),
      live: b.dataset.micLive,
      width: b.offsetWidth,
      height: b.offsetHeight,
      title: b.title,
    })),
    notice: notice?.textContent ?? null,
    overflow,
    viewport: window.innerWidth,
  };
})()`;

const waitFor = (condition) => `new Promise((resolve, reject) => {
  const met = () => ${condition};
  if (met()) return resolve(true);
  const observer = new MutationObserver(() => { if (met()) { observer.disconnect(); clearTimeout(limit); resolve(true); } });
  observer.observe(document, { childList: true, subtree: true, attributes: true });
  const limit = setTimeout(() => { observer.disconnect(); reject(new Error("never met: " + document.body.innerText)); }, 30000);
})`;

async function withBrowser(width, run) {
  const profile = `${output}/cdp-profile-${width}`;
  const browser = Bun.spawn([
    chrome, "--no-first-run", "--no-sandbox", "--disable-gpu", "--remote-debugging-port=0",
    "--test-type", "--window-position=0,0", `--window-size=${width},1000`, `--user-data-dir=${profile}`, "--app=about:blank",
  ], { stdout: "ignore", stderr: "pipe" });
  const deadline = setTimeout(() => browser.kill(), 180000);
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
    const pageErrors = [];
    let loaded = () => {};
    let sequence = 0;
    socket.addEventListener("message", ({ data }) => {
      const message = JSON.parse(data);
      if (message.id) {
        const request = pending.get(message.id);
        pending.delete(message.id);
        if (message.error) request?.reject(new Error(JSON.stringify(message.error)));
        else request?.resolve(message.result);
      } else if (message.method === "Runtime.exceptionThrown") {
        pageErrors.push(message.params.exceptionDetails?.exception?.description ?? "exception");
      } else if (message.method === "Page.loadEventFired") {
        loaded();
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
    const { targetInfos } = await send("Target.getTargets");
    const { targetId } = targetInfos.find((target) => target.type === "page");
    const { sessionId } = await send("Target.attachToTarget", { targetId, flatten: true });
    await send("Runtime.enable", {}, sessionId);
    await send("Page.enable", {}, sessionId);
    // Captures must show each state's final colours, not a transition on the way to them.
    await send("Page.addScriptToEvaluateOnNewDocument", {
      source: "document.addEventListener('DOMContentLoaded',()=>{const style=document.createElement('style');style.textContent='*,*::before,*::after{transition:none!important;animation:none!important}';document.head.append(style)})",
    }, sessionId);
    const page = {
      async open(url) {
        const load = new Promise((resolve) => { loaded = resolve; });
        await send("Page.navigate", { url }, sessionId);
        await load;
      },
      async evaluate(expression) {
        const result = await send("Runtime.evaluate", { expression, awaitPromise: true, returnByValue: true }, sessionId);
        if (result.exceptionDetails) throw new Error(JSON.stringify(result.exceptionDetails));
        return result.result?.value;
      },
      async click(x, y) {
        for (const type of ["mousePressed", "mouseReleased"]) {
          await send("Input.dispatchMouseEvent", { type, x, y, button: "left", clickCount: 1 }, sessionId);
        }
      },
      async screenshot(file) {
        const { data } = await send("Page.captureScreenshot", { format: "png" }, sessionId);
        await Bun.write(file, Buffer.from(data, "base64"));
      },
    };
    await run(page);
    await send("Browser.close");
    socket.close();
    return pageErrors;
  } finally {
    clearTimeout(deadline);
    browser.kill();
  }
}

await mkdir(output, { recursive: true });
const report = { base, failures: [], captures: [] };
for (const width of WIDTHS) {
  const errors = await withBrowser(width, async (page) => {
    const sizes = new Set();
    for (const theme of ["dark", "light"]) {
      for (const state of STATES) {
        await page.open(`${base}/remote-desktop-qa.html?state=session&mic=${state.mic}&theme=${theme}${state.stats ? "&stats=1" : ""}`);
        await page.evaluate(waitFor('document.querySelector(\'[data-testid="rd-session-details-toggle"]\')'));
        await page.evaluate('document.querySelector(\'[data-testid="rd-session-details-toggle"]\').click()');
        // The switch reads "ready" once the session is connected and the fixture arrived.
        await page.evaluate(waitFor(`[...document.querySelectorAll('[data-testid="rd-mic-toggle"]')].length === 2 && [...document.querySelectorAll('[data-testid="rd-mic-toggle"]')].every((b) => !b.title.includes("not ready") && b.getAttribute("aria-pressed") === "${state.pressed}")`));
        if (state.stats) {
          // The overlay is up, and its microphone section only while the microphone is on.
          await page.evaluate(waitFor(`!document.body.innerText.includes("Waiting for video") && document.querySelector('[data-testid="remote-desktop-stats-overlay"]') && Boolean(document.querySelector('[data-testid="remote-desktop-stats-mic"]')) === ${state.pressed}`));
        }
        const seen = await page.evaluate(probe);
        const failures = [];
        for (const button of seen.buttons) {
          for (const key of ["pressed", "blocked", "live"]) {
            if (button[key] !== state[key]) failures.push(`${key} ${button[key]}`);
          }
          sizes.add(`${button.width}x${button.height}`);
        }
        if (seen.overflow.length) failures.push(`overflow: ${seen.overflow.join(", ")}`);
        const suffix = theme === "dark" ? "" : "-light";
        const file = `${output}/task-10-${state.name}-${width === 1280 ? "desktop" : "narrow"}${suffix}.png`;
        if (state.picker) {
          await page.evaluate(waitFor(`document.querySelector('select[aria-label="Microphone input device"]').options.length === 3`));
          const at = await page.evaluate(`(() => {
            const select = document.querySelector('select[aria-label="Microphone input device"]');
            select.scrollIntoView({ block: "center" });
            const box = select.getBoundingClientRect();
            return {
              x: box.x + box.width / 2,
              y: box.y + box.height / 2,
              left: box.left,
              width: box.width,
              bottom: box.bottom,
              screenLeft: window.screenX + (window.outerWidth - window.innerWidth) / 2,
              screenTop: window.screenY + window.outerHeight - window.innerHeight,
            };
          })()`);
          await page.click(at.x, at.y);
          await page.evaluate(waitFor(`document.querySelector('select[aria-label="Microphone input device"]').matches(":open")`));
          // The popup is its own X window and paints after the page says it is open, so grab
          // until the pixels under the picker hold its option text.
          // The popup also fades in, so two grabs in a row must hold the same pixels.
          let painted = false;
          let previous = "";
          for (let attempt = 0; attempt < 50 && !painted; attempt += 1) {
            const grab = Bun.spawn(["import", "-window", "root", "-crop", `${width}x1000+0+0`, file]);
            if ((await grab.exited) !== 0) break;
            const top = Math.round(at.screenTop + at.bottom + 4);
            const count = Bun.spawn(["convert", file, "-crop", `${Math.round(at.width)}x50+${Math.round(at.screenLeft + at.left)}+${top}`, "-format", "%k %#", "info:"], { stdout: "pipe" });
            const pixels = await new Response(count.stdout).text();
            painted = Number(pixels.split(" ")[0]) > 8 && pixels === previous;
            previous = pixels;
          }
          if (!painted) failures.push("the picker popup never painted");
        } else {
          await page.screenshot(file);
        }
        report.captures.push({ state: state.name, width, theme, file, failures, seen });
        for (const failure of failures) report.failures.push(`${state.name} ${width} ${theme}: ${failure}`);
        console.log(`CAPTURED ${state.name} ${width} ${theme} viewport=${seen.viewport} ${failures.length ? `FAIL ${failures.join("; ")}` : "OK"}`);
      }
    }
    if (sizes.size !== 1) report.failures.push(`switch size changes: ${[...sizes].join(", ")}`);
  });
  for (const error of errors) report.failures.push(`page error ${width}: ${error}`);
}
await Bun.write(`${output}/report.json`, JSON.stringify(report, null, 2));
console.log(report.failures.length ? `RD_MIC_VISUAL FAIL ${report.failures.length}` : "RD_MIC_VISUAL OK");
for (const failure of report.failures) console.log(failure);
if (report.failures.length > 0) process.exitCode = 1;
