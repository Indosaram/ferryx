#!/usr/bin/env bun
// Real-OS-input UI audit for the Ferryx built-in browser, run on GitHub-hosted runners.
//
// Launches the debug executable with isolated FERRYX_* directories, drives it only through the
// host's own input injection (Linux xdotool, macOS osascript/cliclick, Windows SendInput), finds
// on-screen labels with tesseract OCR so clicks land on real controls, and captures a full-screen
// screenshot after every step. Each step's outcome and its visible-text check go to summary.json,
// and the script exits 0 once it has started. The job then fails on any false entry of a `checks`
// object outside `steps` unless the object's `informational` list names it
// (scripts/browser-qa/check-summary.mjs).
//
// Chromium engine checks (every OS): set FERRYX_UI_AUDIT_ENGINE_ZIP to the engine archive the
// app installs on this platform (engine-linux-<arch>.zip, engine-macos-aarch64.zip with
// ferryx_engine.app at its root, engine-windows-x86_64.zip with ferryx_engine.exe at its root).
// The script serves it with a manifest signed by a throwaway ed25519 key that only debug builds
// accept (FERRYX_BROWSER_ENGINE_PUBLIC_KEY), installs it from Settings > Browser, opens a
// Chromium tab, types into a fixture page and kills the engine. The engine's window is a child
// X window on Linux, a separate app's window on macOS and a child HWND owned by another process
// on Windows; keyboard focus and the engine processes are read per platform.
//
// Extension scenario (needs the engine and network): installs uBlock Origin Lite from the Chrome
// Web Store in an engine tab (the app has no other install path: Settings > Browser > Extensions
// only links to the store), removes it with the trash button of its row in Settings > Browser >
// Extensions, restarts the app and checks it stays removed. Results go to summary.extension.
//
// Agent automation: `ferryx browser snapshot` and act commands (fill, click with an
// --expect-text postcondition, a click with a ref from before a reload) run against a local
// agent fixture page in the system webview tab on every OS and, when the engine is installed,
// in the Chromium engine tab; outcomes go to summary.agent.<engine>.
//
// Usage: bun scripts/browser-qa/gha-ui-audit.mjs --binary <path> --out <dir>
//        [--scenario full|drag-mask]
//
// --scenario drag-mask (needs FERRYX_UI_AUDIT_ENGINE_DIR, an unpacked engine dir, passed to the
// app as FERRYX_CEF_ENGINE_DIR so new browser tabs open on Chromium): opens a browser tab on the
// fixture page, drags that tab in the tab bar with real OS mouse input and checks from the
// screenshot pixels that the engine's native window is hidden mid-drag and shown again after
// the drop. Results go to summary.drag_mask; none of the full flow runs.
import { spawn, spawnSync } from "node:child_process";
import { createHash, generateKeyPairSync, sign } from "node:crypto";
import { existsSync, mkdirSync, openSync, readdirSync, readFileSync, writeFileSync } from "node:fs";
import { basename, join, resolve } from "node:path";
import { inflateSync } from "node:zlib";
import {
  assertStepLive,
  dailyChromium,
  dailyInbound,
  dailyFixtures,
  dailyRestart,
  dailyWebviewAfter,
  dailyWebviewBefore,
  outsideSessionFiles,
  statOrNull,
  StepExpired,
  stepScope,
} from "./daily-scenarios.mjs";

const argv = process.argv.slice(2);
const option = (name) => {
  const index = argv.indexOf(`--${name}`);
  return index >= 0 ? argv[index + 1] : undefined;
};
const platform = process.platform; // linux | darwin | win32
const binary = resolve(option("binary") ?? "");
const out = resolve(option("out") ?? "ui-audit");
const scenario = option("scenario") ?? "full";
if (!["full", "drag-mask", "daily-mac"].includes(scenario)) throw new Error(`unknown --scenario ${scenario} (full | drag-mask | daily-mac)`);
// Wall-clock budget for the whole audit. The CI step timeout (75 min) kills the driver before
// teardown, which loses the totals (Windows run 41824966041 stopped in daily-g11-profiles), so
// past the budget every later step is recorded as skipped and the run goes on to teardown.
// 70 min, measured on run 41846200603: Windows spent 50.0 min on the 57 steps before
// chromium-typing (11.7 of them in its 7 failing steps) and skipped 16; those 16 took 6.4 min on
// macOS, and Windows runs the 45 steps both passed 2.39x slower (31.7 vs 13.3 min), so about
// 15 min there. With the failing steps at passing speed that is about 60 min of real steps;
// Linux spent 51.2 min. 70 stays under the 75 min step timeout.
const budgetMinutes = Number(option("budget-minutes") ?? process.env.FERRYX_UI_AUDIT_BUDGET_MIN ?? 70);
if (!(budgetMinutes > 0)) throw new Error(`--budget-minutes must be a positive number (got ${budgetMinutes})`);
// Default cap for one step's actions; a step with a longer known wait passes its own.
const STEP_CAP_MS = 240000;
const shots = join(out, "screenshots");
const ocrDir = join(out, "ocr");
mkdirSync(shots, { recursive: true });
mkdirSync(ocrDir, { recursive: true });

// One isolation dir per scenario: two invocations in one job must not share FERRYX_* dirs.
// FERRYX_RUNTIME_DIR holds the daemon's unix sockets, and macOS caps a socket path at SUN_LEN
// (104 bytes): a long --out under a deep evidence tree overflowed it and the app panicked in its
// setup hook ("path must be shorter than SUN_LEN"). RUNNER_TEMP is short on CI; a local run can
// point FERRYX_UI_AUDIT_ISOLATION at a short dir of its own.
const isolation = process.env.FERRYX_UI_AUDIT_ISOLATION
  ? resolve(process.env.FERRYX_UI_AUDIT_ISOLATION)
  : join(process.env.RUNNER_TEMP ?? out, scenario === "full" ? "ferryx-ui-audit-isolation" : `ferryx-ui-audit-isolation-${scenario}`);
if (platform === "darwin" && join(isolation, "runtime", "daemon.sock").length >= 104) {
  throw new Error(`isolation dir is too long for the daemon socket (${join(isolation, "runtime", "daemon.sock").length} >= 104 bytes): set FERRYX_UI_AUDIT_ISOLATION to a short path`);
}
const dirs = Object.fromEntries(["data", "runtime", "session", "tmp", "home"].map((name) => [name, join(isolation, name)]));
for (const dir of Object.values(dirs)) mkdirSync(dir, { recursive: true });

// The Settings install flow is part of the full scenario only; drag-mask uses a local engine dir.
const engineZip = scenario === "full" && process.env.FERRYX_UI_AUDIT_ENGINE_ZIP && existsSync(process.env.FERRYX_UI_AUDIT_ENGINE_ZIP)
  ? resolve(process.env.FERRYX_UI_AUDIT_ENGINE_ZIP)
  : null;
// The app's engine platform key and executable (platform_key in engine_install.rs, ENGINE_EXE in
// cef_engine/{linux,macos,windows}.rs).
const enginePlatformKey = platform === "darwin"
  ? "macos-aarch64"
  : platform === "win32"
    ? "windows-x86_64"
    : `linux-${process.arch === "arm64" ? "aarch64" : "x86_64"}`;
const ENGINE_EXE = { linux: "ferryx_engine", darwin: "ferryx_engine.app/Contents/MacOS/ferryx_engine", win32: "ferryx_engine.exe" }[platform];
const dragEngineDir = scenario === "drag-mask" && process.env.FERRYX_UI_AUDIT_ENGINE_DIR ? resolve(process.env.FERRYX_UI_AUDIT_ENGINE_DIR) : null;
if (scenario === "drag-mask" && (!dragEngineDir || !existsSync(dragEngineDir))) {
  throw new Error("--scenario drag-mask needs FERRYX_UI_AUDIT_ENGINE_DIR naming an unpacked engine directory");
}

const summary = {
  platform,
  scenario,
  binary,
  commit: process.env.GITHUB_SHA ?? null,
  started_at: new Date().toISOString(),
  isolation: dirs,
  notes: [
    "New browser tab: registered shortcut tab.newBrowser (Mod+Shift+B); the command palette lists only worktrees, tabs and 'Show changes', so it has no browser-tab command.",
    "Downloads shelf: no shortcut or palette command; it renders only while a download exists, so the step navigates to a local attachment URL.",
    "Settings > Browser is hidden until General > Advanced features is on (fresh-install default is off), so the run enables it first.",
    "Controls are located from their own on-screen text: the address bar by its URL/about:blank text, Settings nav items in the column of 'General', the Advanced features switch from the row's pixels. Settings groups are reached with real mouse-wheel input: scroll until the exact heading (at the content column edge, nothing after it on the line) is read, turning around at the pane end, bounded by a step count.",
    "Page loads use a local fixture server (example.html, download.html), so results do not depend on the network.",
    "ui_check uses tesseract OCR on the step screenshot: pass = expected text visible, fail = not visible, unavailable = OCR missing.",
    "Agent automation runs with Settings > Browser > Agent access 'require pairing' off (seeded agent-authority.json), so the CLI uses the transport token only.",
  ],
  engine: engineZip
    ? {
        zip: engineZip,
        platform_key: enginePlatformKey,
        // Every engine check starts false, so a run that stops early reports what it never reached.
        checks: Object.fromEntries(["installed_from_settings", "engine_process_started", "fixture_loaded", "typing_reaches_page", "agent_automation", "engine_kill_closes_tabs"].map((name) => [name, false])),
      }
    : { skipped: scenario === "full" ? "FERRYX_UI_AUDIT_ENGINE_ZIP not set or missing" : `not part of the ${scenario} scenario` },
  drag_mask: dragEngineDir ? { engine_dir: dragEngineDir } : undefined,
  agent: {},
  budget: { minutes: budgetMinutes, step_cap_ms: STEP_CAP_MS, exceeded_at: null, first_skipped_step: null },
  steps: [],
};
const writeSummary = () => writeFileSync(join(out, "summary.json"), JSON.stringify(summary, null, 2));
const sleep = (ms) => new Promise((done) => setTimeout(done, ms)).then(assertStepLive);

function run(command, args, options = {}) {
  const result = spawnSync(command, args, { encoding: "utf8", timeout: options.timeout ?? 30000, maxBuffer: 64 * 1024 * 1024, ...options });
  return {
    ok: result.status === 0 && !result.error,
    status: result.status,
    stdout: (result.stdout ?? "").trim(),
    stderr: ((result.stderr ?? "").trim() || String(result.error ?? "")).slice(0, 2000),
  };
}

// ---------------------------------------------------------------- local fixture server
const FIXTURE = `<!doctype html><html><head><title>fixture-ready</title><style>
html,body{margin:0;height:100%;background:#00a86b}
textarea{position:fixed;inset:40px;width:calc(100% - 80px);height:calc(100% - 80px);font:28px sans-serif;background:#ffd400;border:0}
</style></head><body><textarea id=t autofocus placeholder="Ferryx CEF fixture: type here"></textarea>
<script>t.addEventListener('input',()=>{document.title='typed:'+t.value})</script></body></html>`;
const served = new Map([
  ["/fixture.html", { body: FIXTURE, type: "text/html" }],
  ["/agent.html", {
    body: `<!doctype html><html><head><title>agent-fixture</title><style>body{font:28px sans-serif;margin:60px;background:#fff}
input,button{font:28px sans-serif;margin:12px 0;display:block}</style></head><body><h1>Agent fixture</h1>
<input id=e aria-label=Email placeholder=Email><button id=b type=button>Save</button><p id=s>idle</p>
<script>b.addEventListener('click',()=>{s.textContent='Saved '+e.value;document.title='saved:'+e.value})</script></body></html>`,
    type: "text/html",
  }],
  ["/example.html", {
    body: `<!doctype html><html><head><title>Example Domain</title><style>body{background:#eee;font:20px sans-serif;margin:0}
div{width:600px;margin:15vh auto;padding:2em;background:#fdfdff;border-radius:.5em}h1{font-size:40px}</style></head>
<body><div><h1>Example Domain</h1><p>This domain is for use in illustrative examples in documents.</p>
<p>Example text repeated for find: Example, example, EXAMPLE.</p><p><a href="/download.html">More information...</a></p></div></body></html>`,
    type: "text/html",
  }],
  ["/download.html", {
    body: `<!doctype html><title>download-fixture</title><style>html,body{margin:0;height:100%;background:#fff}
a{display:flex;align-items:center;justify-content:center;position:fixed;inset:0;font:bold 40px sans-serif;color:#000;text-decoration:none}</style>
<a id=d href="/download/ferryx-qa.txt" download="ferryx-qa.txt">FERRYXDOWNLOAD</a>`,
    type: "text/html",
  }],
  ["/download/ferryx-qa.txt", { body: "ferryx ui audit download\n", type: "text/plain", headers: { "Content-Disposition": 'attachment; filename="ferryx-qa.txt"' } }],
  ["/media.html", {
    body: `<!doctype html><title>media-fixture</title><style>html,body{margin:0;height:100%;background:#fff}
button{position:fixed;inset:0;width:100%;height:100%;font:bold 40px sans-serif;background:#fff;color:#000;border:0}</style>
<button id=m type=button>MEDIAREQUEST</button>
<script>m.addEventListener('click',()=>{document.title='media:asking';navigator.mediaDevices.getUserMedia({video:true,audio:true})
.then((stream)=>{stream.getTracks().forEach((track)=>track.stop());document.title='media:granted'})
.catch((error)=>{document.title='media:'+error.name})})</script>`,
    type: "text/html",
  }],
]);
let engineKeyPublic = null;
if (engineZip) {
  const zipBytes = readFileSync(engineZip);
  const versionMatch = /ENGINE_VERSION: &str = "([^"]+)"/.exec(
    existsSync("crates/ferryx-browser/src/browser/engine_install.rs") ? readFileSync("crates/ferryx-browser/src/browser/engine_install.rs", "utf8") : "",
  );
  summary.engine.version = versionMatch?.[1] ?? null;
  served.set(`/${basename(engineZip)}`, { body: zipBytes, type: "application/zip" });
  const { privateKey, publicKey } = generateKeyPairSync("ed25519");
  engineKeyPublic = publicKey.export({ format: "der", type: "spki" }).subarray(-32).toString("base64");
  summary.engine.signing_key = "throwaway ed25519 generated for this run (debug-build override)";
  served.set("/__engine-key", { privateKey, zipBytes });
}
const serveFixture = (request) => {
  const entry = served.get(new URL(request.url).pathname);
  if (!entry || entry.privateKey) return new Response("not found", { status: 404 });
  const body = entry.dynamic ? entry.dynamic(request) : entry.body;
  return new Response(body, { headers: { "Content-Type": entry.type, ...(entry.headers ?? {}) } });
};
const server = Bun.serve({ port: 0, hostname: "127.0.0.1", fetch: serveFixture });
// A second origin (another port) for per-site zoom and the cross-origin login iframe.
const serverB = Bun.serve({ port: 0, hostname: "127.0.0.1", fetch: serveFixture });
const fixtureBase = `http://127.0.0.1:${server.port}`;
const siteB = `http://127.0.0.1:${serverB.port}`;
for (const [path, entry] of dailyFixtures({ siteB })) served.set(path, entry);
if (engineZip) {
  const { privateKey, zipBytes } = served.get("/__engine-key");
  const manifest = Buffer.from(JSON.stringify({
    version: summary.engine.version,
    platforms: {
      [enginePlatformKey]: {
        url: `${fixtureBase}/${basename(engineZip)}`,
        sha256: createHash("sha256").update(zipBytes).digest("hex"),
        size: zipBytes.length,
      },
    },
  }));
  served.set("/manifest.json", { body: manifest, type: "application/json" });
  served.set("/manifest.json.sig", { body: `${sign(null, manifest, privateKey).toString("base64")}\n`, type: "text/plain" });
  served.delete("/__engine-key");
}

// ---------------------------------------------------------------- platform: Linux (X11)
const linux = {
  windowId: null,
  findWindow(pid) {
    for (const query of [["search", "--onlyvisible", "--pid", String(pid)], ["search", "--onlyvisible", "--name", "Ferryx"]]) {
      const ids = run("xdotool", query).stdout.split(/\s+/).filter(Boolean);
      if (ids.length) return ids[ids.length - 1];
    }
    return null;
  },
  focus() {
    return this.windowId ? run("xdotool", ["windowactivate", "--sync", this.windowId]) : { ok: false, stderr: "no window" };
  },
  keyName(key) {
    return { Tab: "Tab", Enter: "Return", Escape: "Escape", Space: "space", ",": "comma", "=": "equal", "[": "bracketleft", Down: "Down", BackSpace: "BackSpace", F4: "F4" }[key] ?? key;
  },
  key({ key, mods = [] }) {
    return run("xdotool", ["key", "--clearmodifiers", [...mods.map((mod) => (mod === "mod" ? "ctrl" : mod)), this.keyName(key)].join("+")]);
  },
  type(text) {
    return run("xdotool", ["type", "--delay", "40", text]);
  },
  click(x, y) {
    return run("xdotool", ["mousemove", "--sync", String(x), String(y), "click", "1"]);
  },
  rightClick(x, y) {
    return run("xdotool", ["mousemove", "--sync", String(x), String(y), "click", "3"]);
  },
  // Left button press, move with the button held, release: a real pointer drag for dnd-kit.
  mouseDown(x, y) {
    return run("xdotool", ["mousemove", "--sync", String(x), String(y), "mousedown", "1"]);
  },
  mouseMove(x, y) {
    return run("xdotool", ["mousemove", "--sync", String(x), String(y)]);
  },
  mouseUp(x, y) {
    return run("xdotool", ["mousemove", "--sync", String(x), String(y), "mouseup", "1"]);
  },
  resize(width, height) {
    return run("xdotool", ["windowsize", "--sync", this.windowId, String(width), String(height)]);
  },
  /** Window box on the root screen (client area plus a 30px margin for the frame), or null. */
  geometry() {
    if (!this.windowId) return null;
    const out = run("xdotool", ["getwindowgeometry", "--shell", this.windowId]);
    const value = (name) => Number(new RegExp(`^${name}=(-?\\d+)`, "m").exec(out.stdout)?.[1]);
    const [x, y, width, height] = ["X", "Y", "WIDTH", "HEIGHT"].map(value);
    if (!out.ok || ![x, y, width, height].every(Number.isFinite) || width < 200 || height < 200) return null;
    const left = Math.max(0, x - 30), top = Math.max(0, y - 30);
    return { x: left, y: top, width: width + (x - left) + 30, height: height + (y - top) + 30 };
  },
  wheel(x, y, notches) {
    return run("xdotool", ["mousemove", "--sync", String(x), String(y), "click", "--repeat", String(Math.abs(notches)), "--delay", "60", notches > 0 ? "5" : "4"]);
  },
  screenshot(path) {
    const result = run("import", ["-window", "root", path]);
    return result.ok ? result : run("sh", ["-c", `xwd -root -silent | convert xwd:- png:'${path}'`]);
  },
  scale: () => 1,
};

// ---------------------------------------------------------------- platform: macOS
const macKeyCodes = { Tab: 48, Enter: 36, Escape: 53, Space: 49, Down: 125, BackSpace: 51 };
const mac = {
  pid: null,
  pixelScale: null,
  envFlagSupported: undefined,
  osa(script) {
    return run("osascript", ["-e", script]);
  },
  findWindow(pid) {
    const result = this.osa(`tell application "System Events" to count windows of (first process whose unix id is ${pid})`);
    return result.ok && Number(result.stdout) > 0 ? String(pid) : null;
  },
  focus() {
    // `set frontmost` on an app that is already frontmost still brings all of its windows to the
    // front, which buries the engine's pane windows (a separate app ordered above Ferryx) without
    // a focus change that would raise them again. Only activate when Ferryx is not frontmost.
    const front = this.osa('tell application "System Events" to get unix id of first process whose frontmost is true');
    if (front.ok && Number(front.stdout) === this.pid) return { ok: true, already_frontmost: true };
    return this.osa(`tell application "System Events" to set frontmost of (first process whose unix id is ${this.pid}) to true`);
  },
  key({ key, mods = [] }) {
    const using = mods.map((mod) => ({ mod: "command down", shift: "shift down", alt: "option down", ctrl: "control down" })[mod]);
    const suffix = using.length ? ` using {${using.join(", ")}}` : "";
    const action = macKeyCodes[key] !== undefined ? `key code ${macKeyCodes[key]}${suffix}` : `keystroke "${key}"${suffix}`;
    const result = this.osa(`tell application "System Events" to ${action}`);
    if (result.ok) return result;
    const cliMods = mods.map((mod) => ({ mod: "cmd", shift: "shift", alt: "alt", ctrl: "ctrl" })[mod]);
    const named = { Tab: "tab", Enter: "return", Escape: "esc", Space: "space", Down: "arrow-down", BackSpace: "delete" }[key];
    const fallback = run("cliclick", [...(cliMods.length ? [`kd:${cliMods.join(",")}`] : []), named ? `kp:${named}` : `t:${key}`, ...(cliMods.length ? [`ku:${cliMods.join(",")}`] : [])]);
    return { ...fallback, stderr: `osascript: ${result.stderr}; cliclick: ${fallback.stderr}` };
  },
  type(text) {
    const result = this.osa(`tell application "System Events" to keystroke "${text}"`);
    return result.ok ? result : run("cliclick", [`t:${text}`]);
  },
  click(x, y) {
    const scale = this.scale();
    return run("cliclick", [`c:${Math.round(x / scale)},${Math.round(y / scale)}`]);
  },
  rightClick(x, y) {
    const scale = this.scale();
    return run("cliclick", [`rc:${Math.round(x / scale)},${Math.round(y / scale)}`]);
  },
  // cliclick dd/dm/du: button down, drag-move with the button held, button up (points, like click).
  cliMouse(command, x, y) {
    const scale = this.scale();
    return run("cliclick", [`${command}:${Math.round(x / scale)},${Math.round(y / scale)}`]);
  },
  mouseDown(x, y) {
    return this.cliMouse("dd", x, y);
  },
  mouseMove(x, y) {
    return this.cliMouse("dm", x, y);
  },
  mouseUp(x, y) {
    return this.cliMouse("du", x, y);
  },
  resize(width, height) {
    return this.osa(`tell application "System Events" to tell (first process whose unix id is ${this.pid}) to set size of window 1 to {${width}, ${height}}`);
  },
  screenshot(path) {
    return run("screencapture", ["-x", "-t", "png", path]);
  },
  /**
   * Hands `url` to the app the way the OS does for an inbound link: `open -a <bundle> <url>`.
   * LaunchServices routes it to the running app as a kAEGetURL Apple Event, or starts the app
   * when none is running. `open` exits 0 once LaunchServices accepts the request, so the status
   * proves the hand-off happened, never that a tab appeared.
   *
   * `env` is passed with `open --env KEY=VAL` (macOS 13+). It is mandatory for a cold start:
   * LaunchServices launches the app from launchd with the caller's environment dropped, so
   * without it a QA `open` would start the real user profile and could attach to the production
   * daemon. A cold-started process also receives the URL as an Apple Event, not in argv, so the
   * env is the only thing that keeps the new instance isolated.
   */
  openUrl(bundle, url, env = null) {
    const envArgs = Object.entries(env ?? {}).flatMap(([key, value]) => ["--env", `${key}=${value}`]);
    const args = [...envArgs, "-a", bundle, url];
    const result = run("open", args, { timeout: 60000 });
    return { ok: result.ok, status: result.status, stderr: result.stderr, env_keys: Object.keys(env ?? {}), args: envArgs.length ? args.map((arg) => (/^-\-env$/.test(arg) ? arg : arg.replace(/=.*/, "=***"))) : args };
  },
  /**
   * Whether this `open` supports `--env`. Checked once: without it a cold-started app cannot be
   * kept in the isolation dirs, and the caller must refuse the closed-app case instead of
   * starting a process that would use the real profile.
   */
  openSupportsEnv() {
    if (this.envFlagSupported !== undefined) return this.envFlagSupported;
    const help = run("open", ["--help"], { timeout: 15000 });
    this.envFlagSupported = /--env\b/.test(`${help.stdout}${help.stderr}`);
    return this.envFlagSupported;
  },
  wheelBinary: null,
  wheel(x, y, notches) {
    if (!this.wheelBinary) {
      const source = join(out, "mac-wheel.swift");
      const binaryPath = join(out, "mac-wheel");
      writeFileSync(source, [
        "import CoreGraphics",
        "import Foundation",
        "let a = CommandLine.arguments",
        "let point = CGPoint(x: Double(a[1])!, y: Double(a[2])!)",
        "CGEvent(mouseEventSource: nil, mouseType: .mouseMoved, mouseCursorPosition: point, mouseButton: .left)?.post(tap: .cghidEventTap)",
        "usleep(100000)",
        "let lines = Int32(a[3])!",
        "for _ in 0..<abs(lines) {",
        "  CGEvent(scrollWheelEvent2Source: nil, units: .line, wheelCount: 1, wheel1: lines > 0 ? -3 : 3, wheel2: 0, wheel3: 0)?.post(tap: .cghidEventTap)",
        "  usleep(60000)",
        "}",
      ].join("\n"));
      const built = run("swiftc", ["-O", source, "-o", binaryPath], { timeout: 180000 });
      this.wheelBinary = built.ok ? binaryPath : "";
      if (!built.ok) summary.notes.push(`mac wheel helper failed to build: ${built.stderr.slice(0, 300)}`);
    }
    if (!this.wheelBinary) return { ok: false, stderr: "no wheel helper" };
    const scale = this.scale();
    return run(this.wheelBinary, [String(Math.round(x / scale)), String(Math.round(y / scale)), String(notches)]);
  },
  scale() {
    if (this.pixelScale) return this.pixelScale;
    const bounds = this.desktopBounds();
    const probe = join(ocrDir, "scale-probe.png");
    this.screenshot(probe);
    const width = existsSync(probe) ? readFileSync(probe).readUInt32BE(16) : 0;
    this.pixelScale = bounds && bounds.width > 0 && width > 0 ? width / bounds.width : 1;
    return this.pixelScale;
  },
  /**
   * The main display in points, or null. `Finder` is the usual source, but Automation may be
   * denied for it (macOS maho-mac: -1743 "Not authorized to send Apple events to Finder"), and a
   * silent 1.0 scale then made every point-space click land at half the intended pixel on a 2x
   * display. CoreGraphics always answers, so it is the fallback.
   */
  desktopBounds() {
    const viaFinder = this.osa('tell application "Finder" to get bounds of window of desktop');
    if (viaFinder.ok) {
      const [x, y, right, bottom] = viaFinder.stdout.split(/,\s*/).map(Number);
      if ([x, y, right, bottom].every(Number.isFinite) && right > 0 && bottom > 0) {
        return { x, y, width: right - x, height: bottom - y, via: "Finder" };
      }
    }
    const viaCG = run("osascript", ["-l", "JavaScript", "-e", `ObjC.import('CoreGraphics');
const id = $.CGMainDisplayID();
const r = $.CGDisplayBounds(id);
JSON.stringify({ x: r.origin.x, y: r.origin.y, width: r.size.width, height: r.size.height })`]);
    if (viaCG.ok) {
      try {
        const box = JSON.parse(viaCG.stdout.trim());
        if (box.width > 0 && box.height > 0) return { ...box, via: "CoreGraphics" };
      } catch {}
    }
    return null;
  },
  /**
   * The app window in screenshot PIXELS, or null. Other users' windows are open on this host, so
   * an uncropped frame lets OCR find their text and a click then lands in their app; every read
   * and click is confined to this box.
   */
  geometry() {
    if (!this.pid) return null;
    const result = this.osa(`tell application "System Events" to tell (first process whose unix id is ${this.pid}) to get {position, size} of window 1`);
    if (!result.ok) return null;
    const [x, y, width, height] = result.stdout.split(/,\s*/).map(Number);
    if (![x, y, width, height].every(Number.isFinite) || width < 200 || height < 200) return null;
    const scale = this.scale();
    return { x: Math.round(x * scale), y: Math.round(y * scale), width: Math.round(width * scale), height: Math.round(height * scale) };
  },
};

// ---------------------------------------------------------------- platform: Windows
const winHelper = join(out, "win-input.ps1");
const winVk = { Tab: 0x09, Enter: 0x0d, Escape: 0x1b, Space: 0x20, ",": 0xbc, "=": 0xbb, "[": 0xdb, mod: 0x11, ctrl: 0x11, shift: 0x10, alt: 0x12, Down: 0x28, BackSpace: 0x08, F4: 0x73 };
const win = {
  pid: null,
  hwnd: null,
  ps(action, extra = []) {
    return run("powershell.exe", ["-NoProfile", "-ExecutionPolicy", "Bypass", "-File", winHelper, "-Action", action, ...extra], { timeout: 60000 });
  },
  findWindow(pid) {
    const result = this.ps("find", ["-ProcessId", String(pid)]);
    const hwnd = result.stdout.split(/\s+/).pop();
    return result.ok && hwnd && hwnd !== "0" ? hwnd : null;
  },
  focus() {
    return this.ps("focus", ["-Hwnd", this.hwnd]);
  },
  key({ key, mods = [] }) {
    const codes = [...mods.map((mod) => winVk[mod]), winVk[key] ?? key.toUpperCase().charCodeAt(0)];
    return this.ps("keys", ["-Hwnd", this.hwnd, "-Codes", codes.join(",")]);
  },
  type(text) {
    return this.ps("type", ["-Hwnd", this.hwnd, "-Text", text]);
  },
  click(x, y) {
    return this.ps("click", ["-Hwnd", this.hwnd, "-Width", String(x), "-Height", String(y)]);
  },
  /** Which window owns screen point (x, y); Windows only, null elsewhere. */
  hit(x, y) {
    const result = this.ps("hit", ["-Width", String(x), "-Height", String(y)]);
    if (!result.ok) return null;
    const [hwnd, className, pid, left, top, right, bottom, root] = result.stdout.trim().split(/\s+/);
    return { hwnd: Number(hwnd), className, pid: Number(pid), rect: [Number(left), Number(top), Number(right), Number(bottom)], root: Number(root) };
  },
  /**
   * The foreground window and the window under the cursor, as "hwnd:<class>@<pid>". A click on a
   * window that is not foreground is first consumed by activation, so the caller can tell that
   * apart from a click that arrived and ran no handler. Windows only, null elsewhere.
   */
  foreground() {
    const result = this.ps("foreground");
    return result.ok ? result.stdout.trim() || null : null;
  },
  rightClick(x, y) {
    return this.ps("rclick", ["-Width", String(x), "-Height", String(y)]);
  },
  // Each call is a separate helper process, so moves are slower than on the other hosts; the
  // button state lives in the OS, so it stays held between calls.
  mouseDown(x, y) {
    return this.ps("down", ["-Width", String(x), "-Height", String(y)]);
  },
  mouseMove(x, y) {
    return this.ps("move", ["-Width", String(x), "-Height", String(y)]);
  },
  mouseUp(x, y) {
    return this.ps("up", ["-Width", String(x), "-Height", String(y)]);
  },
  resize(width, height) {
    return this.ps("resize", ["-Hwnd", this.hwnd, "-Width", String(width), "-Height", String(height)]);
  },
  closeDialogs() {
    const result = this.ps("closedialogs", ["-ProcessId", String(this.pid)]);
    return { ...result, closed: Number(result.stdout.split(/\s+/).pop()) || 0 };
  },
  wheel(x, y, notches) {
    return this.ps("wheel", ["-Hwnd", this.hwnd, "-Width", String(x), "-Height", String(y), "-Codes", String(notches)]);
  },
  screenshot(path) {
    return this.ps("shot", ["-Path", path]);
  },
  /** Rows of "kind hwnd pid class title" (focuschain / topwindows), each with its process name. */
  windowRows(action) {
    const rows = this.ps(action).stdout.split(/\r?\n/).map((line) => line.split("\t")).filter((cells) => cells.length >= 4)
      .map(([kind, hwnd, pid, cls, title = ""]) => ({ kind, hwnd: Number(hwnd), pid: Number(pid), class: cls, title }));
    const names = new Map();
    for (const line of run("tasklist", ["/FO", "CSV", "/NH"]).stdout.split(/\r?\n/)) {
      const match = /^"([^"]+)","(\d+)"/.exec(line.trim());
      if (match) names.set(Number(match[2]), match[1]);
    }
    return rows.map((row) => ({ ...row, process: names.get(row.pid) ?? null }));
  },
  /**
   * The app window's whole native view tree (every descendant HWND with visibility and screen
   * rect, in z-order) plus the Chrome_WidgetWin_1 top windows of other processes. Diagnostic:
   * tells a stale WebView2/engine view left over the active one from the one the tab list names.
   */
  windowTree() {
    const result = this.ps("tree", ["-ProcessId", String(this.pid)]);
    const names = new Map();
    for (const line of run("tasklist", ["/FO", "CSV", "/NH"]).stdout.split(/\r?\n/)) {
      const match = /^"([^"]+)","(\d+)"/.exec(line.trim());
      if (match) names.set(Number(match[2]), match[1]);
    }
    return result.stdout.split(/\r?\n/).map((line) => line.split("\t")).filter((cells) => cells.length >= 8)
      .map(([kind, hwnd, pid, cls, title, visible, rect, parent]) => ({
        kind, hwnd: Number(hwnd), pid: Number(pid), process: names.get(Number(pid)) ?? null, class: cls, title,
        visible: visible === "1", rect: rect.split(",").map(Number), parent: Number(parent),
      }));
  },
  scale: () => 1,
};
if (platform === "win32") {
  writeFileSync(
    winHelper,
    String.raw`param([string]$Action, [int]$ProcessId = 0, [string]$Hwnd = "0", [string]$Codes = "", [string]$Text = "", [int]$Width = 0, [int]$Height = 0, [string]$Path = "")
$ErrorActionPreference = "Stop"
Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
public static class FxInput {
  [StructLayout(LayoutKind.Sequential)] public struct KEYBDINPUT { public ushort wVk; public ushort wScan; public uint dwFlags; public uint time; public IntPtr dwExtraInfo; }
  [StructLayout(LayoutKind.Sequential)] public struct MOUSEINPUT { public int dx; public int dy; public uint mouseData; public uint dwFlags; public uint time; public IntPtr dwExtraInfo; }
  [StructLayout(LayoutKind.Explicit)] public struct INPUTUNION { [FieldOffset(0)] public MOUSEINPUT mi; [FieldOffset(0)] public KEYBDINPUT ki; }
  [StructLayout(LayoutKind.Sequential)] public struct INPUT { public uint type; public INPUTUNION u; }
  [DllImport("user32.dll", SetLastError = true)] public static extern uint SendInput(uint n, INPUT[] inputs, int size);
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
  [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr h, int cmd);
  [DllImport("user32.dll")] public static extern bool BringWindowToTop(IntPtr h);
  [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
  [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h, IntPtr pid);
  [DllImport("user32.dll")] public static extern bool AttachThreadInput(uint a, uint b, bool attach);
  [DllImport("kernel32.dll")] public static extern uint GetCurrentThreadId();
  [DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr h, IntPtr after, int x, int y, int cx, int cy, uint flags);
  [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
  [DllImport("user32.dll")] public static extern bool SetProcessDPIAware();
  [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern int GetClassName(IntPtr h, System.Text.StringBuilder name, int max);
  [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr h, uint msg, IntPtr w, IntPtr l);
  [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left; public int Top; public int Right; public int Bottom; }
  [StructLayout(LayoutKind.Sequential)] public struct POINT { public int X; public int Y; }
  [DllImport("user32.dll")] public static extern IntPtr WindowFromPoint(POINT p);
  [DllImport("user32.dll")] public static extern bool GetCursorPos(out POINT p);
  [DllImport("user32.dll")] public static extern IntPtr GetAncestor(IntPtr h, uint flags);
  [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
  /** The foreground window and the window under the cursor as "hwnd:<class>@<pid>". */
  public static string Foreground() {
    var fg = GetForegroundWindow();
    var name = new System.Text.StringBuilder(128);
    uint pid = 0;
    if (fg != IntPtr.Zero) { GetWindowThreadProcessId(fg, out pid); GetClassName(fg, name, 128); }
    POINT p; GetCursorPos(out p);
    var under = WindowFromPoint(p);
    var underName = new System.Text.StringBuilder(128);
    uint underPid = 0;
    if (under != IntPtr.Zero) { GetWindowThreadProcessId(under, out underPid); GetClassName(under, underName, 128); }
    return ((long)fg).ToString() + ":" + name.ToString() + "@" + pid.ToString() + " under " + ((long)under).ToString() + ":" + underName.ToString() + "@" + underPid.ToString();
  }
  /** Which window owns screen point (x, y): its hwnd, class, pid and rect. */
  public static string Hit(int x, int y) {
    var p = new POINT(); p.X = x; p.Y = y;
    var h = WindowFromPoint(p);
    if (h == IntPtr.Zero) return "0 none 0 0 0 0 0";
    uint pid; GetWindowThreadProcessId(h, out pid);
    var name = new System.Text.StringBuilder(128); GetClassName(h, name, 128);
    RECT r; GetWindowRect(h, out r);
    var root = GetAncestor(h, 2);
    return ((long)h).ToString() + " " + name.ToString() + " " + pid.ToString() + " " + r.Left + " " + r.Top + " " + r.Right + " " + r.Bottom + " " + ((long)root).ToString();
  }
  [StructLayout(LayoutKind.Sequential)] public struct GUITHREADINFO { public int cbSize; public uint flags; public IntPtr hwndActive; public IntPtr hwndFocus; public IntPtr hwndCapture; public IntPtr hwndMenuOwner; public IntPtr hwndMoveSize; public IntPtr hwndCaret; public RECT rcCaret; }
  [DllImport("user32.dll")] public static extern bool GetGUIThreadInfo(uint thread, ref GUITHREADINFO info);
  /** "<focus hwnd> <its process id>" of the foreground thread's keyboard focus (a child HWND of
   * another process, such as the engine's pane window, included). */
  public static string FocusOwner() {
    uint ignored;
    uint thread = GetWindowThreadProcessId(GetForegroundWindow(), out ignored);
    var info = new GUITHREADINFO(); info.cbSize = Marshal.SizeOf(typeof(GUITHREADINFO));
    if (!GetGUIThreadInfo(thread, ref info) || info.hwndFocus == IntPtr.Zero) return "0 0";
    uint pid; GetWindowThreadProcessId(info.hwndFocus, out pid);
    return ((long)info.hwndFocus).ToString() + " " + pid.ToString();
  }
  [DllImport("user32.dll")] public static extern IntPtr GetParent(IntPtr h);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern int GetWindowText(IntPtr h, System.Text.StringBuilder text, int max);
  static string Describe(IntPtr h) {
    uint pid; GetWindowThreadProcessId(h, out pid);
    var cls = new System.Text.StringBuilder(128); GetClassName(h, cls, 128);
    var title = new System.Text.StringBuilder(160); GetWindowText(h, title, 160);
    return ((long)h).ToString() + "\t" + pid.ToString() + "\t" + cls.ToString() + "\t" + title.ToString().Replace("\t", " ").Replace("\r", " ").Replace("\n", " ");
  }
  /** "fg<TAB>hwnd<TAB>pid<TAB>class<TAB>title" for the foreground window, then "focus<TAB>..."
   * for the keyboard focus HWND and each parent up its chain. */
  public static string FocusChain() {
    IntPtr fg = GetForegroundWindow();
    uint ignored;
    uint thread = GetWindowThreadProcessId(fg, out ignored);
    var lines = new System.Collections.Generic.List<string>();
    lines.Add("fg\t" + Describe(fg));
    var info = new GUITHREADINFO(); info.cbSize = Marshal.SizeOf(typeof(GUITHREADINFO));
    IntPtr h = GetGUIThreadInfo(thread, ref info) ? info.hwndFocus : IntPtr.Zero;
    for (int depth = 0; h != IntPtr.Zero && depth < 32; depth++) { lines.Add("focus\t" + Describe(h)); h = GetParent(h); }
    return string.Join("\n", lines);
  }
  /** "top<TAB>hwnd<TAB>pid<TAB>class<TAB>title" for every visible top-level window, in z-order. */
  public static string TopWindows() {
    var lines = new System.Collections.Generic.List<string>();
    EnumWindows((h, l) => { if (IsWindowVisible(h)) lines.Add("top\t" + Describe(h)); return true; }, IntPtr.Zero);
    return string.Join("\n", lines);
  }
  [DllImport("user32.dll")] public static extern bool EnumChildWindows(IntPtr parent, EnumProc cb, IntPtr l);
  /** Every window (visible or not) of process ProcessId's top-level windows, their descendants
   * and every msedgewebview2/ferryx_engine top window, as "kind hwnd pid class title" plus
   * "<TAB>visible<TAB>left,top,right,bottom<TAB>parent". Children are listed in z-order. */
  public static string Tree(uint pid) {
    var lines = new System.Collections.Generic.List<string>();
    EnumWindows((h, l) => {
      uint p; GetWindowThreadProcessId(h, out p);
      var cls = new System.Text.StringBuilder(128); GetClassName(h, cls, 128);
      if (p != pid && cls.ToString() != "Chrome_WidgetWin_1") return true;
      RECT r; GetWindowRect(h, out r);
      lines.Add("top\t" + Describe(h) + "\t" + (IsWindowVisible(h) ? "1" : "0") + "\t" + r.Left + "," + r.Top + "," + r.Right + "," + r.Bottom + "\t0");
      if (p != pid) return true;
      EnumChildWindows(h, (c, l2) => {
        RECT cr; GetWindowRect(c, out cr);
        lines.Add("child\t" + Describe(c) + "\t" + (IsWindowVisible(c) ? "1" : "0") + "\t" + cr.Left + "," + cr.Top + "," + cr.Right + "," + cr.Bottom + "\t" + ((long)GetParent(c)).ToString());
        return true;
      }, IntPtr.Zero);
      return true;
    }, IntPtr.Zero);
    return string.Join("\n", lines);
  }
  public delegate bool EnumProc(IntPtr h, IntPtr l);
  [DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc cb, IntPtr l);
  [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
  public static IntPtr FindTopWindow(uint pid) {
    IntPtr found = IntPtr.Zero;
    EnumWindows((h, l) => { uint p; GetWindowThreadProcessId(h, out p); if (p == pid && IsWindowVisible(h)) { found = h; return false; } return true; }, IntPtr.Zero);
    return found;
  }
  /** Posts WM_CLOSE to visible standard dialogs (#32770, e.g. a file picker) of a process. */
  public static int CloseDialogs(uint pid) {
    int closed = 0;
    EnumWindows((h, l) => {
      uint p; GetWindowThreadProcessId(h, out p);
      var name = new System.Text.StringBuilder(64); GetClassName(h, name, 64);
      if (p == pid && IsWindowVisible(h) && name.ToString() == "#32770") { PostMessage(h, 0x0010, IntPtr.Zero, IntPtr.Zero); closed++; }
      return true;
    }, IntPtr.Zero);
    return closed;
  }
  static INPUT Key(ushort vk, ushort scan, uint flags) { var i = new INPUT(); i.type = 1; i.u.ki.wVk = vk; i.u.ki.wScan = scan; i.u.ki.dwFlags = flags; return i; }
  static INPUT Mouse(uint flags) { var i = new INPUT(); i.type = 0; i.u.mi.dwFlags = flags; return i; }
  public static uint Chord(ushort[] vks) {
    var list = new System.Collections.Generic.List<INPUT>();
    foreach (var vk in vks) list.Add(Key(vk, 0, 0));
    for (int k = vks.Length - 1; k >= 0; k--) list.Add(Key(vks[k], 0, 2));
    return SendInput((uint)list.Count, list.ToArray(), Marshal.SizeOf(typeof(INPUT)));
  }
  public static uint Type(string text) {
    var list = new System.Collections.Generic.List<INPUT>();
    foreach (var c in text) { list.Add(Key(0, c, 4)); list.Add(Key(0, c, 4 | 2)); }
    return SendInput((uint)list.Count, list.ToArray(), Marshal.SizeOf(typeof(INPUT)));
  }
  public static uint Wheel(int x, int y, int notches) {
    SetCursorPos(x, y);
    var list = new System.Collections.Generic.List<INPUT>();
    for (int k = 0; k < Math.Abs(notches); k++) { var i = Mouse(0x0800); i.u.mi.mouseData = (uint)(notches > 0 ? -120 : 120); list.Add(i); }
    return SendInput((uint)list.Count, list.ToArray(), Marshal.SizeOf(typeof(INPUT)));
  }
  public static uint Click(int x, int y) {
    SetCursorPos(x, y);
    return SendInput(2, new INPUT[] { Mouse(0x0002), Mouse(0x0004) }, Marshal.SizeOf(typeof(INPUT)));
  }
  /** Cursor to (x, y), then one mouse event: 0x0002 left down, 0x0001 move, 0x0004 left up. */
  public static uint Button(int x, int y, uint flags) {
    SetCursorPos(x, y);
    return SendInput(1, new INPUT[] { Mouse(flags) }, Marshal.SizeOf(typeof(INPUT)));
  }
  public static bool Focus(IntPtr h) {
    // Already foreground: touch nothing. An Alt tap here opens the window menu or moves
    // keyboard focus off the page, which swallowed typed text in the first smoke run.
    if (GetForegroundWindow() == h) return true;
    ShowWindow(h, 9);
    // Tap Alt so the foreground lock lets this process move focus, then attach input queues.
    Chord(new ushort[] { 0x12 });
    uint fg = GetWindowThreadProcessId(GetForegroundWindow(), IntPtr.Zero);
    uint me = GetCurrentThreadId();
    AttachThreadInput(me, fg, true);
    BringWindowToTop(h);
    bool ok = SetForegroundWindow(h);
    AttachThreadInput(me, fg, false);
    return ok && GetForegroundWindow() == h;
  }
}
"@
[void][FxInput]::SetProcessDPIAware()
$handle = [IntPtr]::new([long]$Hwnd)
switch ($Action) {
  "find" { $h = [FxInput]::FindTopWindow([uint32]$ProcessId); if ($h -eq [IntPtr]::Zero) { foreach ($p in Get-Process -Name ferryx -ErrorAction SilentlyContinue) { if ($p.MainWindowHandle -ne 0) { $h = $p.MainWindowHandle } } }; Write-Output ([long]$h) }
  "focus" { if (-not [FxInput]::Focus($handle)) { Write-Output "foreground not confirmed"; exit 3 } }
  "keys" { [void][FxInput]::Focus($handle); $n = [FxInput]::Chord([uint16[]]($Codes -split "," | ForEach-Object { [uint16]$_ })); if ($n -eq 0) { exit 4 } }
  "type" { [void][FxInput]::Focus($handle); $n = [FxInput]::Type($Text); if ($n -eq 0) { exit 4 } }
  "click" { $n = [FxInput]::Click($Width, $Height); if ($n -eq 0) { exit 4 } }
  "hit" { Write-Output ([FxInput]::Hit($Width, $Height)) }
  "foreground" { Write-Output ([FxInput]::Foreground()) }
  "rclick" { [void][FxInput]::SetCursorPos($Width, $Height); $n = [FxInput]::Button($Width, $Height, 0x0008) + [FxInput]::Button($Width, $Height, 0x0010); if ($n -eq 0) { exit 4 } }
  "typeraw" { $n = [FxInput]::Type($Text); if ($n -eq 0) { exit 4 } }
  "keysraw" { $n = [FxInput]::Chord([uint16[]]($Codes -split "," | ForEach-Object { [uint16]$_ })); if ($n -eq 0) { exit 4 } }
  "down" { $n = [FxInput]::Button($Width, $Height, 0x0002); if ($n -eq 0) { exit 4 } }
  "move" { $n = [FxInput]::Button($Width, $Height, 0x0001); if ($n -eq 0) { exit 4 } }
  "up" { $n = [FxInput]::Button($Width, $Height, 0x0004); if ($n -eq 0) { exit 4 } }
  "closedialogs" { Write-Output ([FxInput]::CloseDialogs([uint32]$ProcessId)) }
  "focusowner" { Write-Output ([FxInput]::FocusOwner()) }
  "focuschain" { Write-Output ([FxInput]::FocusChain()) }
  "topwindows" { Write-Output ([FxInput]::TopWindows()) }
  "tree" { Write-Output ([FxInput]::Tree([uint32]$ProcessId)) }
  "wheel" { $n = [FxInput]::Wheel($Width, $Height, [int]$Codes); if ($n -eq 0) { exit 4 } }
  # A maximised window ignores SetWindowPos size changes, so restore it first (SW_RESTORE = 9);
  # the Explorer drag source opened maximised and covered the page's drop point.
  "resize" { [void][FxInput]::ShowWindow($handle, 9); Start-Sleep -Milliseconds 150; if (-not [FxInput]::SetWindowPos($handle, [IntPtr]::Zero, 40, 40, $Width, $Height, 0x0004)) { exit 5 } }
  "upscale" {
    # Writes <Text> (3x grayscale) and <Text>.neg.png (2x grayscale inverted): light-on-dark UI
    # text OCRs far better inverted.
    Add-Type -AssemblyName System.Drawing
    $src = [System.Drawing.Image]::FromFile($Path)
    foreach ($negate in @($false, $true)) {
      $factor = if ($negate) { 2 } else { 3 }
      $dst = New-Object System.Drawing.Bitmap ($src.Width * $factor), ($src.Height * $factor)
      $g = [System.Drawing.Graphics]::FromImage($dst)
      $g.InterpolationMode = [System.Drawing.Drawing2D.InterpolationMode]::HighQualityBicubic
      $rect = New-Object System.Drawing.Rectangle 0, 0, $dst.Width, $dst.Height
      if ($negate) {
        $m = New-Object System.Drawing.Imaging.ColorMatrix
        $m.Matrix00 = -0.299; $m.Matrix01 = -0.299; $m.Matrix02 = -0.299
        $m.Matrix10 = -0.587; $m.Matrix11 = -0.587; $m.Matrix12 = -0.587
        $m.Matrix20 = -0.114; $m.Matrix21 = -0.114; $m.Matrix22 = -0.114
        $m.Matrix33 = 1; $m.Matrix40 = 1; $m.Matrix41 = 1; $m.Matrix42 = 1; $m.Matrix44 = 1
        $attributes = New-Object System.Drawing.Imaging.ImageAttributes
        $attributes.SetColorMatrix($m)
        $g.DrawImage($src, $rect, 0, 0, $src.Width, $src.Height, [System.Drawing.GraphicsUnit]::Pixel, $attributes)
        $dst.Save($Text + ".neg.png", [System.Drawing.Imaging.ImageFormat]::Png)
      } else {
        $m = New-Object System.Drawing.Imaging.ColorMatrix
        $m.Matrix00 = 0.299; $m.Matrix01 = 0.299; $m.Matrix02 = 0.299
        $m.Matrix10 = 0.587; $m.Matrix11 = 0.587; $m.Matrix12 = 0.587
        $m.Matrix20 = 0.114; $m.Matrix21 = 0.114; $m.Matrix22 = 0.114
        $m.Matrix33 = 1; $m.Matrix44 = 1
        $attributes = New-Object System.Drawing.Imaging.ImageAttributes
        $attributes.SetColorMatrix($m)
        $g.DrawImage($src, $rect, 0, 0, $src.Width, $src.Height, [System.Drawing.GraphicsUnit]::Pixel, $attributes)
        $dst.Save($Text, [System.Drawing.Imaging.ImageFormat]::Png)
      }
      $g.Dispose(); $dst.Dispose()
    }
    $src.Dispose()
  }
  "shot" {
    Add-Type -AssemblyName System.Windows.Forms, System.Drawing
    $b = [System.Windows.Forms.SystemInformation]::VirtualScreen
    $bmp = New-Object System.Drawing.Bitmap $b.Width, $b.Height
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $g.CopyFromScreen($b.Left, $b.Top, 0, 0, $bmp.Size)
    $bmp.Save($Path, [System.Drawing.Imaging.ImageFormat]::Png)
    $g.Dispose(); $bmp.Dispose()
  }
}
`,
  );
}

const host = { linux, darwin: mac, win32: win }[platform];
if (!host) throw new Error(`unsupported platform ${platform}`);
// OS input from a step that ran past its time cap throws instead of reaching the screen.
for (const name of ["focus", "key", "type", "click", "rightClick", "mouseDown", "mouseMove", "mouseUp", "resize", "wheel"]) {
  const original = host[name];
  if (typeof original !== "function") continue;
  host[name] = function guarded(...args) {
    assertStepLive();
    return original.apply(this, args);
  };
}

// ---------------------------------------------------------------- OCR (tesseract)
const tesseract = (() => {
  for (const candidate of ["tesseract", "C:/Program Files/Tesseract-OCR/tesseract.exe", "/opt/homebrew/bin/tesseract", "/usr/local/bin/tesseract"]) {
    if (run(candidate, ["--version"]).ok) return candidate;
  }
  return null;
})();
summary.ocr = tesseract ? { tesseract } : { unavailable: true };

let ocrIndex = 0;
const imageMagick = ["magick", "convert"].find((candidate) => run(candidate, ["-version"]).ok) ?? null;
summary.ocr.image_magick = imageMagick ?? (platform === "win32" ? "System.Drawing" : "missing: raw-only OCR, nav labels may be unreadable");
/** OCR inputs: raw, 2x, and 2x inverted grayscale (sidebar/nav labels are light on dark). */
function ocrVariants(path) {
  const x2 = path.replace(/\.png$/, ".x2.png");
  const neg = path.replace(/\.png$/, ".x2n.png");
  if (imageMagick && platform !== "win32") {
    // Linux: the 1920x1080 root shot is mostly black around the 1280x870 window, and tesseract
    // reads nothing from some of those frames (measured on run 41334976522 probes: 0 words full
    // frame, 47 lines cropped). Crop every variant to the window; words are shifted back.
    // macOS: a shared host (maho-mac) has other users' windows on screen, so an uncropped frame
    // both buries this app's text under theirs and, worse, lets a located word belong to another
    // app that a click would then hit. Crop to the app window there too.
    const box = platform === "linux" ? linux.geometry() : platform === "darwin" ? mac.geometry() : null;
    const crop = box ? ["-crop", `${box.width}x${box.height}+${box.x}+${box.y}`, "+repage"] : [];
    const base = { dx: box?.x ?? 0, dy: box?.y ?? 0 };
    const variants = [];
    if (box) {
      const cropped = path.replace(/\.png$/, ".crop.png");
      if (run(imageMagick, [path, ...crop, cropped]).ok) variants.push({ file: cropped, factor: 1, ...base });
    }
    if (!variants.length) variants.push({ file: path, factor: 1, dx: 0, dy: 0 });
    // Measured on run 41327378231 screenshots: 3x gray reads dark-on-light and Windows/macOS
    // settings rows; 2x inverted reads Linux light-on-dark nav and sidebar labels.
    // "-alpha off" first: macOS screencapture writes RGBA, and -negate on an RGBA frame inverts
    // alpha to 0 as well, so tesseract read 0 words from every macOS .x2n.png (run 41846200603
    // probes 001-599, mean alpha 0).
    if (run(imageMagick, [path, "-alpha", "off", ...crop, "-colorspace", "gray", "-resize", "300%", x2]).ok) variants.push({ file: x2, factor: 3, ...base });
    if (run(imageMagick, [path, "-alpha", "off", ...crop, "-colorspace", "gray", "-negate", "-resize", "200%", neg]).ok) variants.push({ file: neg, factor: 2, ...base });
    return variants;
  }
  if (platform === "win32" && win.ps("upscale", ["-Path", path, "-Text", x2]).ok) {
    return [{ file: path, factor: 1 }, { file: x2, factor: 3 }, { file: `${x2}.neg.png`, factor: 2 }].filter((variant) => existsSync(variant.file));
  }
  return [{ file: path, factor: 1 }];
}
const bandDir = join(out, "ocr-bands");
/**
 * Banded OCR: horizontal bands of the frame (the window crop on Linux), 130px tall every 100px,
 * grayscale, 300%, read by one tesseract call over a list file (its page_num is the band).
 * Full-frame OCR misses inactive tab titles, the omnibox "Switch to tab" row and small
 * toolbar/prompt text that bands read (measured on run 41767162699 linux probe-045, about 2s a
 * frame). Needs ImageMagick; on Windows only the real "magick" (convert.exe there is a disk
 * tool), otherwise the PowerShell upscale variants stay the only extra pass.
 */
function ocrBands(path, { height: bandHeight = 130, step: bandStep = 100, prefix = "band" } = {}) {
  if (!imageMagick || (platform === "win32" && imageMagick !== "magick")) return [];
  const box = platform === "linux" ? linux.geometry() : platform === "darwin" ? mac.geometry() : null;
  let { width, height } = box ?? {};
  if (!box) {
    const header = readFileSync(path).subarray(0, 24);
    width = header.readUInt32BE(16);
    height = header.readUInt32BE(20);
  }
  mkdirSync(bandDir, { recursive: true });
  const args = [path, "-alpha", "off", ...(box ? ["-crop", `${box.width}x${box.height}+${box.x}+${box.y}`, "+repage"] : []), "-colorspace", "gray"];
  const bands = [];
  for (let y = 0; y < height; y += bandStep) {
    const file = join(bandDir, `${prefix}-${bands.length}.png`);
    args.push("(", "-clone", "0", "-crop", `${width}x${bandHeight}+0+${y}`, "+repage", "-resize", "300%", "-write", file, "+delete", ")");
    bands.push({ file, y });
  }
  args.push("null:");
  if (!run(imageMagick, args, { timeout: 60000 }).ok) return [];
  const list = join(bandDir, `${prefix}s.txt`);
  writeFileSync(list, `${bands.map((band) => band.file).join("\n")}\n`);
  const result = run(tesseract, [list, "-", "--psm", "11", "tsv"], { timeout: 120000 });
  if (!result.ok) return [];
  const lines = result.stdout.split(/\r?\n/);
  const header = lines.shift()?.split("\t") ?? [];
  const col = (name) => header.indexOf(name);
  const words = [];
  for (const cells of lines.map((line) => line.split("\t"))) {
    if (cells.length < header.length || !cells[col("text")]?.trim() || Number(cells[col("conf")]) <= 0) continue;
    const band = bands[Number(cells[col("page_num")]) - 1];
    if (!band) continue;
    words.push({
      text: cells[col("text")].trim(),
      left: Math.round(Number(cells[col("left")]) / 3) + (box?.x ?? 0),
      top: Math.round(Number(cells[col("top")]) / 3) + band.y + (box?.y ?? 0),
      width: Math.round(Number(cells[col("width")]) / 3),
      height: Math.round(Number(cells[col("height")]) / 3),
      band: true,
    });
  }
  return words;
}
/**
 * Thin strips: 44px tall every 11px, the same pipeline as ocrBands. Single toolbar and menu
 * lines that neither the full frame nor the 130px bands read are read here: on macOS run
 * 41846200603 the address bar URL (probes 047-067, 142-146: toolbar anchor lost, so the History
 * menu, the bookmark folder and the G2 restart checks never ran), the highlighted "Duplicate
 * browser tab" item of the tab context menu (probes 180-182, 275) and the "uBlock" tab title
 * (screenshot 63). About 4s a frame, so it runs for step ui_checks and as a fallback after a miss.
 */
function ocrStrips(path) {
  if (!tesseract || !path || !existsSync(path)) return [];
  return ocrBands(path, { height: 44, step: 11, prefix: "strip" }).map((word) => ({ ...word, strip: true }));
}
/**
 * Words on screen. `bands: true` adds the banded pass (ocrBands); only the step ui_check and the
 * daily scenarios ask for it; `strips: true` adds ocrStrips (step ui_check only). Run
 * 41801115761 ran the bands on every probe: per-step time grew up to
 * 2-4x on Windows (daily-g11-private 69s -> 307s) and the Windows and Linux audits hit the 60 min
 * step timeout before the engine and extension sections (Windows stopped at
 * settings-browser-site-settings, Linux at extension-store-open).
 *
 * `psm` is tesseract's page segmentation mode, 11 (sparse text) by default so every existing caller
 * keeps the mode it was measured with. Layout modes read labels that sparse mode drops: the store's
 * in-iframe "No thanks" is absent from `--psm 11` on all 21 archived macOS frames 289-309 and read
 * at ~96% confidence by `--psm 6` ("No" @2432,1389 / "thanks" @2499,1387 on the 3x variant). The
 * mode changes nothing about coordinates: every pass still divides its boxes by the variant's own
 * upscale factor and adds the Linux window crop, so pixels->screen scaling is identical.
 */
function ocr(path, { bands = false, strips = false, outside = false, psm = 11 } = {}) {
  if (!tesseract || !path || !existsSync(path)) return null;
  const words = [];
  let anyPass = false;
  for (const { file, factor, dx = 0, dy = 0 } of ocrVariants(path)) {
    const result = run(tesseract, [file, "-", "--psm", String(psm), "tsv"], { timeout: 120000 });
    if (!result.ok) continue;
    anyPass = true;
    const lines = result.stdout.split(/\r?\n/);
    const header = lines.shift()?.split("\t") ?? [];
    const col = (name) => header.indexOf(name);
    for (const cells of lines.map((line) => line.split("\t"))) {
      if (cells.length < header.length || !cells[col("text")]?.trim() || Number(cells[col("conf")]) <= 0) continue;
      words.push({
        text: cells[col("text")].trim(),
        left: Math.round(Number(cells[col("left")]) / factor) + dx,
        top: Math.round(Number(cells[col("top")]) / factor) + dy,
        width: Math.round(Number(cells[col("width")]) / factor),
        height: Math.round(Number(cells[col("height")]) / factor),
      });
    }
  }
  if (anyPass && bands) words.push(...ocrBands(path));
  if (anyPass && strips) words.push(...ocrStrips(path));
  // A popup menu can be drawn outside the window crop (Linux run 42368667682 probe-265: the
  // Duplicate submenu sat at x=1694 while the window ended at 1600, so no cropped pass could read
  // "work"). The frame is read uncropped only after a cropped pass succeeded, and only when
  // `outside` is asked for, so the extra tesseract call stays off the hot path.
  if (anyPass && outside && platform === "linux") {
    const result = run(tesseract, [path, "-", "--psm", String(psm), "tsv"], { timeout: 120000 });
    if (result.ok) {
      const lines = result.stdout.split(/\r?\n/);
      const header = lines.shift()?.split("\t") ?? [];
      const col = (name) => header.indexOf(name);
      for (const cells of lines.map((line) => line.split("\t"))) {
        if (cells.length < header.length || !cells[col("text")]?.trim() || Number(cells[col("conf")]) <= 0) continue;
        const left = Number(cells[col("left")]);
        const top = Number(cells[col("top")]);
        if (words.some((word) => word.left === left && word.top === top)) continue;
        words.push({ text: cells[col("text")].trim(), left, top, width: Number(cells[col("width")]), height: Number(cells[col("height")]) });
      }
    }
  }
  return anyPass ? words : null;
}

// ---------------------------------------------------------------- PNG pixels (switch detection)
/** Minimal 8-bit non-interlaced PNG decoder (RGB/RGBA/gray), enough for the three screenshot tools. */
function decodePng(path) {
  const data = readFileSync(path);
  let offset = 8;
  let width = 0, height = 0, colorType = 0, bitDepth = 0;
  const idat = [];
  while (offset < data.length) {
    const length = data.readUInt32BE(offset);
    const type = data.toString("ascii", offset + 4, offset + 8);
    const body = data.subarray(offset + 8, offset + 8 + length);
    if (type === "IHDR") {
      width = body.readUInt32BE(0);
      height = body.readUInt32BE(4);
      bitDepth = body[8];
      colorType = body[9];
    } else if (type === "IDAT") idat.push(body);
    else if (type === "IEND") break;
    offset += 12 + length;
  }
  if (bitDepth !== 8) throw new Error(`unsupported PNG bit depth ${bitDepth}`);
  const channels = { 0: 1, 2: 3, 4: 2, 6: 4 }[colorType];
  if (!channels) throw new Error(`unsupported PNG color type ${colorType}`);
  const raw = inflateSync(Buffer.concat(idat));
  const stride = width * channels;
  const pixels = Buffer.alloc(height * stride);
  for (let y = 0; y < height; y += 1) {
    const filter = raw[y * (stride + 1)];
    const line = raw.subarray(y * (stride + 1) + 1, (y + 1) * (stride + 1));
    for (let x = 0; x < stride; x += 1) {
      const a = x >= channels ? pixels[y * stride + x - channels] : 0;
      const b = y > 0 ? pixels[(y - 1) * stride + x] : 0;
      const c = x >= channels && y > 0 ? pixels[(y - 1) * stride + x - channels] : 0;
      let value = line[x];
      if (filter === 1) value += a;
      else if (filter === 2) value += b;
      else if (filter === 3) value += (a + b) >> 1;
      else if (filter === 4) {
        const p = a + b - c;
        const pa = Math.abs(p - a), pb = Math.abs(p - b), pc = Math.abs(p - c);
        value += pa <= pb && pa <= pc ? a : pb <= pc ? b : c;
      }
      pixels[y * stride + x] = value & 0xff;
    }
  }
  const rgb = (x, y) => {
    const i = y * stride + x * channels;
    return channels >= 3 ? [pixels[i], pixels[i + 1], pixels[i + 2]] : [pixels[i], pixels[i], pixels[i]];
  };
  return { width, height, rgb };
}
/**
 * The toggle switch on a settings row. A row label's OCR box centre is not the switch centre, so
 * scan every line in label.y-12..+12; on each line, take runs of pixels that differ from the
 * line's dominant colour by more than 18, merging gaps under 6px. Keep runs
 * 22-70 px wide (narrower are scrollbars/borders, wider are select boxes) whose right edge is the
 * rightmost such run on that line, then pick the run seen on the most lines. Returns its centre.
 */
function findRowSwitch(path, label, { below = 12 } = {}) {
  const image = decodePng(path);
  const votes = new Map();
  for (let dy = -12; dy <= below; dy += 1) {
    const y = Math.min(image.height - 1, Math.max(0, label.y + dy));
    // Background = the most common colour on this line (a single sample can land on a glyph).
    const counts = new Map();
    for (let x = 0; x < image.width; x += 3) {
      const key = image.rgb(x, y).map((value) => value >> 3).join(",");
      counts.set(key, (counts.get(key) ?? 0) + 1);
    }
    const background = [...counts.entries()].sort((a, b) => b[1] - a[1])[0][0].split(",").map((value) => (Number(value) << 3) + 4);
    const differs = (x) => image.rgb(x, y).reduce((sum, value, index) => sum + Math.abs(value - background[index]), 0) > 24;
    const runs = [];
    let start = -1, lastHit = -10;
    for (let x = label.right + 40; x < image.width; x += 1) {
      if (!differs(x)) continue;
      if (start < 0 || x - lastHit > 6) {
        if (start >= 0) runs.push([start, lastHit]);
        start = x;
      }
      lastHit = x;
    }
    if (start >= 0) runs.push([start, lastHit]);
    const best = runs.filter(([a, b]) => b - a >= 22 && b - a <= 70).at(-1);
    if (!best) continue;
    const key = `${Math.round(best[0] / 4)}:${Math.round(best[1] / 4)}`;
    const vote = votes.get(key) ?? { count: 0, run: best, ys: [] };
    vote.count += 1;
    vote.ys.push(y);
    votes.set(key, vote);
  }
  const winner = [...votes.values()].sort((a, b) => b.count - a.count)[0];
  if (!winner || winner.count < 3) return null;
  const ys = winner.ys.sort((a, b) => a - b);
  return { x: Math.round((winner.run[0] + winner.run[1]) / 2), y: ys[Math.floor(ys.length / 2)], lines: winner.count, width: winner.run[1] - winner.run[0] };
}

const norm = (text) => text.toLowerCase().replace(/[^a-z0-9:%./]/g, "");
/**
 * The destructive (red) button on the line of `prompt` (an OCR phrase hit), right of the
 * prompt's text: the bounding box of strongly red pixels within 24px above or below the
 * prompt's centre line. Returns its centre and size, or null when no button-sized red area.
 */
const isDestructiveRed = ([r, g, b]) => r > 170 && r - g > 80 && r - b > 80;
/** Chrome's filled primary button (Remove in its uninstall dialog): white text on blue. */
const isChromeBlue = ([r, g, b]) => b > 170 && b - r > 110 && b - g > 60;
function findRedButton(path, prompt, matches = isDestructiveRed) {
  const image = decodePng(path);
  const y0 = Math.max(0, prompt.y - 24), y1 = Math.min(image.height - 1, prompt.y + 24);
  return buttonBlob(image, Math.round(prompt.right ?? prompt.x), image.width - 1, y0, y1, matches, { minWidth: 30, maxWidth: 220, minHeight: 14, maxHeight: 60 });
}
/**
 * The button-sized area of `matches` pixels in the box: matching columns grouped into runs
 * (gaps up to 3px), each run's box kept when its size fits, and the run with the most matching
 * pixels wins. Stray pixels elsewhere on the line (run 41658910729 Windows: a 482px-wide box)
 * or a large area of the same colour (the Windows desktop) are separate runs and drop out.
 */
function buttonBlob(image, x0, x1, y0, y1, matches, { minWidth, maxWidth, minHeight, maxHeight }) {
  const runs = [];
  let run = null;
  for (let x = x0; x <= x1; x += 1) {
    let top = -1, bottom = -1, count = 0;
    for (let y = y0; y <= y1; y += 1) {
      if (matches(image.rgb(x, y))) {
        if (top < 0) top = y;
        bottom = y;
        count += 1;
      }
    }
    if (!count) continue;
    if (run && x - run.right <= 3) {
      run.right = x; run.top = Math.min(run.top, top); run.bottom = Math.max(run.bottom, bottom); run.count += count;
    } else {
      run = { left: x, right: x, top, bottom, count };
      runs.push(run);
    }
  }
  const fits = runs
    .map((entry) => ({ ...entry, width: entry.right - entry.left + 1, height: entry.bottom - entry.top + 1 }))
    .filter((entry) => entry.count >= 200 && entry.width >= minWidth && entry.width <= maxWidth && entry.height >= minHeight && entry.height <= maxHeight)
    .sort((a, b) => b.count - a.count);
  const best = fits[0];
  if (!best) return null;
  return { x: Math.round((best.left + best.right) / 2), y: Math.round((best.top + best.bottom) / 2), width: best.width, height: best.height };
}
/**
 * Chrome's uninstall dialog Remove found from the dialog's title ('Remove "uBlock Origin
 * Lite"?', OCR reads it where it misses the buttons: runs 41658910729 macOS probe-093, Windows
 * probe-090): the filled blue button in the 40-200px below the title. Windows puts Remove left
 * of Cancel, macOS and Linux right of it, so only the colour picks it.
 */
function findChromeDialogRemove(path, title) {
  const image = decodePng(path);
  const x0 = Math.max(0, title.left - 80), x1 = Math.min(image.width - 1, title.left + 420);
  const y0 = Math.min(image.height - 1, title.top + 40), y1 = Math.min(image.height - 1, title.top + 200);
  return buttonBlob(image, x0, x1, y0, y1, isChromeBlue, { minWidth: 50, maxWidth: 200, minHeight: 20, maxHeight: 70 });
}
/**
 * The controls at the right end of a multi-line row whose first-line label is `label`: column
 * runs that differ from the row background anywhere in the band from 6px above the label to
 * 36px below it, right of the label's text. Returns the cluster at the right end (runs closer
 * than 120px to each other), e.g. pin, trash and switch of an extension row, left to right.
 */
function findRowIcons(path, label) {
  const image = decodePng(path);
  const y0 = Math.max(0, label.y - 6), y1 = Math.min(image.height - 1, label.y + 36);
  const counts = new Map();
  for (let x = 0; x < image.width; x += 3) {
    const key = image.rgb(x, Math.min(image.height - 1, label.y + 10)).map((value) => value >> 3).join(",");
    counts.set(key, (counts.get(key) ?? 0) + 1);
  }
  const background = [...counts.entries()].sort((a, b) => b[1] - a[1])[0][0].split(",").map((value) => (Number(value) << 3) + 4);
  const differs = (x, y) => image.rgb(x, y).reduce((sum, value, index) => sum + Math.abs(value - background[index]), 0) > 40;
  const runs = [];
  let start = -1, last = -99;
  for (let x = label.right + 40; x < image.width; x += 1) {
    let hit = false;
    for (let y = y0; y <= y1 && !hit; y += 2) hit = differs(x, y);
    if (!hit) continue;
    if (start < 0 || x - last > 4) {
      if (start >= 0) runs.push([start, last]);
      start = x;
    }
    last = x;
  }
  if (start >= 0) runs.push([start, last]);
  // A trailing run wider than any control is the window edge or the screen outside it.
  while (runs.length && runs.at(-1)[1] - runs.at(-1)[0] > 100) runs.pop();
  // The switch is the rightmost run 26-48px wide (a scrollbar or window edge can follow it); the
  // controls left of it are the narrow icon runs before it (pin, trash), up to 60px apart.
  const switchIndex = runs.findLastIndex(([a, b]) => b - a + 1 >= 26 && b - a + 1 <= 48);
  if (switchIndex < 0) return null;
  const cluster = [runs[switchIndex]];
  for (let index = switchIndex - 1; index >= 0 && cluster[0][0] - runs[index][1] <= 60 && runs[index][1] - runs[index][0] < 26; index -= 1) cluster.unshift(runs[index]);
  return cluster.map(([a, b]) => ({ x: Math.round((a + b) / 2), width: b - a + 1 }));
}
function findWord(words, text, { nth = 0, minX = 0, maxX = Infinity, pick = "first", match = null } = {}) {
  const test = match ?? ((word) => norm(word.text) === norm(text));
  const hits = (words ?? []).filter((word) => test(word) && word.left >= minX && word.left <= maxX).sort((a, b) => a.top - b.top || a.left - b.left);
  const word = pick === "rightmost" ? [...hits].sort((a, b) => b.left - a.left)[0] : pick === "leftmost" ? [...hits].sort((a, b) => a.left - b.left)[0] : hits[nth];
  return word ? { x: word.left + Math.round(word.width / 2), y: word.top + Math.round(word.height / 2), right: word.left + word.width, height: word.height, left: word.left, hits: hits.length } : null;
}
function probeShot() {
  ocrIndex += 1;
  const path = join(ocrDir, `probe-${String(ocrIndex).padStart(3, "0")}.png`);
  host.screenshot(path);
  return path;
}
/** Screenshot, OCR, click the label's centre with real OS mouse input. */
async function clickText(text, options = {}) {
  const deadline = Date.now() + (options.timeout ?? 8000);
  do {
    const words = ocr(probeShot());
    if (!words) return { ok: false, stderr: "OCR unavailable" };
    const hit = findWord(words, text, options);
    if (hit) {
      const result = host.click(hit.x + (options.dx ?? 0), hit.y);
      return { ...result, stderr: result.ok ? "" : result.stderr, at: [hit.x + (options.dx ?? 0), hit.y] };
    }
    await sleep(1000);
  } while (Date.now() < deadline);
  return { ok: false, stderr: `text not visible: ${text}` };
}

// ---------------------------------------------------------------- launch
const env = {
  ...process.env,
  FERRYX_DATA_DIR: dirs.data,
  FERRYX_RUNTIME_DIR: dirs.runtime,
  FERRYX_SESSION_DIR: dirs.session,
  RUST_LOG: process.env.RUST_LOG ?? "info",
  FERRYX_BROWSER_ENGINE_MANIFEST_URL: `${fixtureBase}/manifest.json`,
  ...(engineKeyPublic ? { FERRYX_BROWSER_ENGINE_PUBLIC_KEY: engineKeyPublic } : {}),
  ...(dragEngineDir ? { FERRYX_CEF_ENGINE_DIR: dragEngineDir } : {}),
};
if (platform === "linux") Object.assign(env, { GDK_BACKEND: "x11", LIBGL_ALWAYS_SOFTWARE: "1", WEBKIT_DISABLE_DMABUF_RENDERER: "1", WEBKIT_DISABLE_COMPOSITING_MODE: "1" });

// `ferryx browser ...` from this harness carries only the transport token. Settings > Browser >
// Agent access "require pairing" is persisted in <data>/browser/agent-authority.json; turning it
// off for this isolated profile lets `browser list` / `navigate` answer instead of
// BROWSER_CONTROLLER_PAIRING_REQUIRED.
const agentAuthority = join(dirs.data, "browser", "agent-authority.json");
mkdirSync(join(dirs.data, "browser"), { recursive: true });
writeFileSync(agentAuthority, JSON.stringify({ settings: { requirePairing: false } }));
summary.agent_access = { requirePairing: false, file: agentAuthority };

let app = null;
/**
 * Pids of QA app processes this harness did not spawn (a LaunchServices cold start). They are
 * stopped at teardown by exact pid, resolved from the QA bundle identifier.
 */
const adoptedPids = [];
/**
 * The QA bundle identifier, read from the launched bundle's Info.plist. It is what proves
 * ownership of a process this harness did not spawn: the production app is `com.ferryx.app`, and
 * a run must never resolve, adopt or stop that one.
 */
const qaBundleId = (() => {
  if (platform !== "darwin" || !binary) return null;
  // The binary lives at <Bundle>.app/Contents/MacOS/ferryx.
  const bundle = binary.replace(/\/Contents\/MacOS\/[^/]+$/, "");
  const plist = join(bundle, "Contents", "Info.plist");
  if (!existsSync(plist)) return null;
  const result = run("/usr/libexec/PlistBuddy", ["-c", "Print :CFBundleIdentifier", plist], { timeout: 15000 });
  const id = result.ok ? result.stdout.trim() : "";
  if (!id) return null;
  if (id === "com.ferryx.app") {
    summary.notes.push("Refusing to run against the production bundle identifier com.ferryx.app: a QA run must never adopt or stop the user's app.");
    return null;
  }
  return id;
})();
/** The log file of the running app (app.log, then the restart logs). */
let currentAppLog = "app.log";
// Session files outside the isolation dirs, before the app ever ran (G1: nothing is written there).
const startedAtMs = Date.now();
const outsideBefore = Object.fromEntries(outsideSessionFiles(platform).map((path) => [path, statOrNull(path)]));
/** Starts the app with the isolated env; its exit is recorded unless the harness restarted it. */
function launchApp(logName) {
  currentAppLog = logName;
  const log = openSync(join(out, logName), "w");
  const child = spawn(binary, [], { env, stdio: ["ignore", log, log], cwd: dirs.tmp, detached: platform !== "win32" });
  child.on("exit", (code, signal) => {
    if (child !== app) return;
    summary.app_exit = { code, signal, at: new Date().toISOString(), during_teardown: Boolean(summary.finished_at) };
    writeSummary();
  });
  mac.pid = win.pid = child.pid;
  return child;
}
if (!existsSync(binary)) {
  summary.launch = { ok: false, error: `binary not found: ${binary}` };
} else {
  app = launchApp("app.log");
  summary.launch = { ok: true, pid: app.pid };
}
writeSummary();

/** `ferryx browser <args>` against the running app (same isolated env), recorded verbatim. */
function cli(...args) {
  const result = run(binary, ["browser", ...args], { env, timeout: 30000 });
  return { ok: result.ok, status: result.status, stdout: result.stdout.slice(0, 4000), stderr: result.stderr };
}
function sessions() {
  const result = cli("list");
  try {
    return { list: JSON.parse(result.stdout), raw: result };
  } catch {
    return { list: [], raw: result };
  }
}

/**
 * `cli` without blocking this process: the fixture server runs on this event loop, so a page
 * the command waits on (wait, snapshot, act postconditions) could not load during spawnSync.
 */
async function cliAsync(...args) {
  return cliAsyncWithin(30000, ...args);
}
/** `cliAsync` with its own kill timeout (a remove waits on Chrome's dialog, up to 120s). */
async function cliAsyncWithin(timeoutMs, ...args) {
  const child = Bun.spawn([binary, "browser", ...args], { env, stdout: "pipe", stderr: "pipe" });
  const timer = setTimeout(() => child.kill(), timeoutMs);
  const [stdout, stderr, status] = await Promise.all([new Response(child.stdout).text(), new Response(child.stderr).text(), child.exited]);
  clearTimeout(timer);
  // The step that started this command may have been abandoned at its cap meanwhile.
  assertStepLive();
  return { ok: status === 0, status, stdout: stdout.trim().slice(0, 4000), stderr: stderr.trim().slice(0, 2000) };
}

/** The error code a failed CLI call printed (first JSON line on stderr). */
function cliCode(result) {
  for (const line of result.stderr.split("\n")) {
    try {
      const parsed = JSON.parse(line);
      if (parsed?.code) return parsed.code;
    } catch {}
  }
  return null;
}

/**
 * Agent automation against /agent.html in tab `browserId`, through the CLI only: a ref from
 * before a reload must fail as stale, then snapshot, fill the Email box, click Save with an
 * --expect-text postcondition and read the page back. Recorded in summary.agent[engine].
 */
async function agentQa(engine, browserId) {
  const record = { browser_id: browserId, checks: {} };
  summary.agent[engine] = record;
  if (!browserId) {
    record.error = `no ${engine} browser tab listed`;
    return { ok: false, stderr: record.error };
  }
  const id = ["--browser-id", browserId];
  const load = async (label) => {
    const waited = await cliAsync("wait", ...id, "--text", "Agent fixture", "--timeout-ms", "20000");
    record[label] = waited.ok ? "ok" : { status: waited.status, code: cliCode(waited), stderr: waited.stderr.slice(0, 500) };
    return waited.ok;
  };
  const snapshot = async (label) => {
    const result = await cliAsync("snapshot", ...id);
    try {
      const parsed = JSON.parse(result.stdout);
      const ref = (predicate) => parsed.elements.find(predicate)?.reference ?? null;
      const taken = {
        generation: parsed.generation,
        isolated: parsed.isolated,
        url: parsed.url,
        title: parsed.title,
        elements: parsed.elements.length,
        seen: parsed.elements.slice(0, 8).map((element) => `${element.tagName}/${element.role}/${element.name}`.slice(0, 80)),
        save: ref((element) => element.tagName === "button" && /save/i.test(element.name)),
        email: ref((element) => element.tagName === "input"),
      };
      record[label] = taken;
      return taken;
    } catch {
      record[label] = { error: `snapshot not JSON (status ${result.status})`, code: cliCode(result), stderr: result.stderr.slice(0, 500) };
      return null;
    }
  };
  const act = async (verb, taken, ...args) => {
    const result = await cliAsync(verb, ...id, "--generation", String(taken.generation), ...args);
    let outcome = null;
    try {
      outcome = JSON.parse(result.stdout);
    } catch {}
    return { ok: result.ok, status: result.status, outcome, code: result.ok ? null : cliCode(result), stderr: result.ok ? undefined : result.stderr.slice(0, 500) };
  };

  // `navigate` returns once the load is requested; a navigation still settling from the UI
  // steps can replace it, so a page that did not arrive is navigated once more.
  const navigate = async (label) => {
    const navigated = await cliAsync("navigate", ...id, "--url", `${fixtureBase}/agent.html`);
    record[label] = navigated.ok ? "ok" : { status: navigated.status, code: cliCode(navigated), stderr: navigated.stderr.slice(0, 500) };
    return navigated.ok;
  };
  const loaded = async (label) => {
    const waited = await cliAsync("wait", ...id, "--url-contains", "/agent.html", "--timeout-ms", "10000");
    record[label] = waited.ok ? "ok" : { status: waited.status, code: cliCode(waited) };
    return waited.ok;
  };
  let arrived = (await navigate("navigate")) && (await loaded("wait_url"));
  if (!arrived) arrived = (await navigate("navigate_retry")) && (await loaded("wait_url_retry"));
  record.checks.fixture_loaded = arrived && (await load("wait_loaded"));
  // What the page script sees when the wait does not match: where it runs and what it reads.
  if (!record.checks.fixture_loaded) {
    const probe = await cliAsync("eval", ...id, "--script", "JSON.stringify({href: location.href, title: document.title, ready: document.readyState, text: (document.body && document.body.innerText || '').slice(0, 120)})");
    record.eval_probe = probe.ok ? probe.stdout.slice(0, 600) : { status: probe.status, code: cliCode(probe), stderr: probe.stderr.slice(0, 400) };
    const listed = sessions().list.find((entry) => entry.browserId === browserId);
    record.listed = listed ? { url: listed.url, title: listed.title, engine: listed.engine ?? null } : null;
  }

  // A ref observed before a reload names a node of the old document.
  const before = await snapshot("snapshot_before_reload");
  record.checks.snapshot = Boolean(before?.save && before?.email);
  record.checks.isolated_world = before?.isolated ?? null;
  if (before?.save) {
    const reloaded = await cliAsync("reload", ...id);
    record.reload = reloaded.ok ? "ok" : { status: reloaded.status, code: cliCode(reloaded) };
    await load("wait_reloaded");
    record.stale_click = await act("click", before, "--ref", before.save);
    record.checks.stale_ref_refused = !record.stale_click.ok && ["BROWSER_STALE_REF", "BROWSER_INVALID_REFERENCE"].includes(record.stale_click.code);
  }

  const current = await snapshot("snapshot");
  if (current?.save && current?.email) {
    record.fill = await act("fill", current, "--ref", current.email, "--value", "agentqa");
    record.checks.fill_dispatched = record.fill.ok && record.fill.outcome?.dispatched === true;
    record.click = await act("click", current, "--ref", current.save, "--expect-text", "Saved agentqa", "--expect-timeout-ms", "8000");
    record.checks.click_applied = record.click.ok && record.click.outcome?.applied === true;
    const read = await cliAsync("eval", ...id, "--script", "document.getElementById('s').textContent");
    record.page_text = read.ok ? read.stdout.slice(0, 200) : { status: read.status, code: cliCode(read) };
    record.checks.page_reflects_act = read.ok && read.stdout.includes("Saved agentqa");
  }
  const required = ["fixture_loaded", "snapshot", "stale_ref_refused", "fill_dispatched", "click_applied", "page_reflects_act"];
  record.ok = required.every((name) => record.checks[name] === true);
  // Observations outside `required` (isolated_world) do not fail the job.
  record.informational = Object.keys(record.checks).filter((name) => !required.includes(name));
  writeSummary();
  return { ok: record.ok, checks: record.checks, stderr: record.ok ? "" : `failed: ${required.filter((name) => record.checks[name] !== true).join(", ")}` };
}

let shotIndex = 0;
function screenshot(name) {
  shotIndex += 1;
  const file = `${String(shotIndex).padStart(2, "0")}-${name}.png`;
  const path = join(shots, file);
  const result = host.screenshot(path);
  const exists = existsSync(path);
  return {
    path: exists ? path : null,
    file: exists ? `screenshots/${file}` : null,
    ok: result.ok && exists,
    sha256: exists ? createHash("sha256").update(readFileSync(path)).digest("hex") : null,
    error: result.ok ? undefined : result.stderr,
  };
}

/**
 * actions: [label, fn] pairs (fn may be async and returns {ok, stderr}) or a number (sleep ms).
 * expect: { any: [words] } visible-text check on the final screenshot, or { none: [words] }.
 * options.capMs: time cap for the actions (default STEP_CAP_MS); past it the step records
 * "step_timeout" and the run moves on. Once the audit budget is spent, the step records
 * "skipped_budget" without running its actions, screenshot or OCR.
 */
async function step(name, description, actions, expect = null, { capMs = STEP_CAP_MS } = {}) {
  const record = { name, description, started_at: new Date().toISOString(), actions: [], outcome: "ok" };
  if (!summary.budget.exceeded_at && Date.now() - startedAtMs > budgetMinutes * 60000) {
    summary.budget.exceeded_at = record.started_at;
    summary.budget.first_skipped_step = name;
    summary.notes.push(`Audit budget of ${budgetMinutes} min spent: '${name}' and every step after it were skipped (outcome skipped_budget); their checks stay false.`);
  }
  if (summary.budget.exceeded_at) {
    record.outcome = "skipped_budget";
    summary.steps.push(record);
    writeSummary();
    console.log(`[ui-audit] ${name}: ${record.outcome}`);
    return record;
  }
  if (summary.app_exit) {
    record.outcome = "skipped_app_exited";
  } else {
    // Actions push into their own list; a step abandoned at its cap keeps a promise that may
    // settle later, and nothing it does after that may land in this record or the next ones.
    const scope = { name, expired: false };
    const actionLog = [];
    let failed = false;
    // The label of the action that is running now, so a step abandoned at its cap says which
    // wait ate the time: run 42204359085 reported "actions still running after 240000 ms" with an
    // empty failed_actions, so the 240 s could have been any of the four waits in daily-g8-upload.
    let running = null;
    const body = stepScope.run(scope, async () => {
      for (const entry of actions) {
        if (typeof entry === "number") {
          await sleep(entry);
          continue;
        }
        const [label, action] = entry;
        running = label;
        const result = await action();
        assertStepLive();
        running = null;
        const { ok, status, stderr, ...rest } = result ?? { ok: false, stderr: "no result" };
        const detail = Object.fromEntries(Object.entries(rest).filter(([key]) => !["stdout"].includes(key)));
        actionLog.push({ label, ok, ...(ok ? {} : { status, error: stderr }), ...detail });
        if (!ok && !label.startsWith("optional")) failed = true;
        await sleep(350);
      }
    });
    let timer = null;
    const cap = new Promise((done) => {
      timer = setTimeout(() => done("timeout"), capMs);
    });
    try {
      const settled = await Promise.race([body.then(() => "done"), cap]);
      if (settled === "timeout") {
        scope.expired = true;
        record.outcome = "step_timeout";
        record.error = `actions still running after ${capMs} ms; abandoned`;
        record.running_action = running;
        // The abandoned body ends on its next sleep or input (StepExpired); nothing reads it.
        body.catch(() => {});
      } else if (failed) {
        record.outcome = "input_failed";
      }
    } catch (error) {
      record.outcome = error instanceof StepExpired ? "step_timeout" : "harness_error";
      record.error = String(error?.stack ?? error);
    } finally {
      clearTimeout(timer);
      scope.expired = true;
    }
    record.actions = actionLog.slice();
  }
  const shot = screenshot(name);
  record.screenshot = { file: shot.file, ok: shot.ok, sha256: shot.sha256, error: shot.error };
  if (!shot.ok && record.outcome === "ok") record.outcome = "screenshot_failed";
  if (expect) {
    const extra = record.actions.flatMap((action) => action.seen_text ?? []).map((text) => ({ text }));
    const words = shot.path ? [...(ocr(shot.path, { bands: true, strips: true }) ?? []), ...extra] : null;
    if (!words) {
      record.ui_check = { result: "unavailable", expect };
    } else {
      // "text" = exact word, "text*" = word starts with text, "~text" = word contains text
      // (tab titles and caret-adjacent page text glue extra characters onto the word).
      const visible = (text) => (word) => {
        const read = norm(word.text);
        if (text.startsWith("~")) {
          const needle = norm(text.slice(1));
          return needle.length > 0 && read.includes(needle);
        }
        return read === norm(text) || (text.endsWith("*") && read.startsWith(norm(text.slice(0, -1))));
      };
      const seen = (list) => list.filter((text) => words.some(visible(text)));
      const anySeen = expect.any ? seen(expect.any) : [];
      const noneSeen = expect.none ? seen(expect.none) : [];
      const pass = (expect.any ? anySeen.length > 0 : true) && noneSeen.length === 0;
      record.ui_check = { result: pass ? "pass" : "fail", expect, seen: anySeen, unexpected: noneSeen };
    }
  }
  summary.steps.push(record);
  writeSummary();
  console.log(`[ui-audit] ${name}: ${record.outcome}${record.ui_check ? ` (ui_check ${record.ui_check.result})` : ""}`);
  return record;
}

const focus = ["focus window", () => host.focus()];
const key = (label, spec) => [label, () => host.key(spec)];
const repeat = (count, label, spec) => Array.from({ length: count }, (_, index) => key(`${label} ${index + 1}/${count}`, spec));
/** Prefer an OCR-located click; fall back to keyboard actions when the label is not visible. */
const clickOr = (text, fallback, options = {}) => [
  `click "${text}" (keyboard fallback)`,
  async () => {
    const clicked = await clickText(text, options);
    if (clicked.ok) return { ...clicked, via: "ocr-click" };
    for (const [, action] of fallback) {
      const result = await action();
      if (!result.ok) return { ...result, via: "keyboard", ocr_error: clicked.stderr };
      await sleep(300);
    }
    return { ok: true, via: "keyboard", ocr_error: clicked.stderr };
  },
];

// ---------------------------------------------------------------- UI audit steps
/** Waits for the app's main window and its first render; the result goes to summary.window. */
async function waitForWindow() {
  const deadline = Date.now() + 90000;
  let windowId = null;
  while (!windowId && Date.now() < deadline && !summary.app_exit) {
    await sleep(2000);
    windowId = host.findWindow(app.pid);
  }
  linux.windowId = windowId;
  win.hwnd = windowId;
  const found = { found: Boolean(windowId), id: windowId, waited_ms: 90000 - Math.max(0, deadline - Date.now()) };
  await sleep(15000); // first render of the web UI and daemon startup
  return found;
}
if (app) summary.window = await waitForWindow();

/**
 * Click a non-interactive sidebar label so keyboard focus leaves an embedded webview and app
 * shortcuts reach the UI. Target: the "Projects" section header (plain text). The old target,
 * /^worktrees$/i, also matched the "Filter worktrees" placeholder: on Windows run 41767162699
 * the click at (139,169) focused that input, Mod+Shift+B went nowhere and the next URL was typed
 * into the filter. Fallback: the "Worktrees" tab, case-sensitive and not after "Filter".
 */
const chromeFocus = [
  "optional click sidebar 'Projects' header (focus app chrome)",
  async () => {
    // Fallbacks, in order: the header row 30px below the "Filter worktrees" input (the header
    // sits right under it), then Escape (twice on macOS: the "Go to folder" sheet, then the open
    // panel under it) and a second look. On macOS run 41801115761 an open panel left by the
    // Chromium upload scenario covered the app from daily-g8-chromium to extension-listed, so
    // "Projects" was never read and Mod+Shift+B / Mod+, went to the panel.
    const locate = (words) => {
      const afterFilter = (word) => words.some((prev) => /^filter$/i.test(prev.text) && Math.abs(prev.top - word.top) <= 8 && prev.left < word.left && word.left - (prev.left + prev.width) < 40);
      const header =
        findWord(words, "", { match: (word) => word.text === "Projects", pick: "leftmost" }) ??
        findWord(words, "", { match: (word) => word.text === "Worktrees" && !afterFilter(word), pick: "leftmost" });
      if (header) return { x: header.x, y: header.y, via: "label" };
      const filter = findWord(words, "", { match: (word) => word.text === "Filter", pick: "leftmost" });
      return filter ? { x: filter.x, y: filter.y + 30, via: "30px below 'Filter worktrees'" } : null;
    };
    const look = async (ms) => {
      const deadline = Date.now() + ms;
      do {
        const words = ocr(probeShot());
        if (!words) return { unavailable: true };
        const hit = locate(words);
        if (hit) return hit;
        await sleep(1000);
      } while (Date.now() < deadline);
      return null;
    };
    let hit = await look(3000);
    if (hit?.unavailable) return { ok: false, stderr: "OCR unavailable" };
    let escaped = 0;
    if (!hit) {
      for (; escaped < (platform === "darwin" ? 2 : 1); escaped += 1) {
        host.key({ key: "Escape" });
        await sleep(700);
      }
      hit = await look(2000);
    }
    if (!hit || hit.unavailable) return { ok: false, escaped, stderr: "text not visible: Projects/Worktrees/Filter (also after Escape)" };
    const result = host.click(hit.x, hit.y);
    return { ...result, stderr: result.ok ? "" : result.stderr, at: [hit.x, hit.y], via: hit.via, escaped };
  },
];
const exactly = (label) => (word) => word.text === label;
/** OCR the browser toolbar zoom label (e.g. "100%"). */
function zoomLabel(words = ocr(probeShot()) ?? []) {
  return words.map((word) => word.text).find((text) => /^\d{2,3}%$/.test(text)) ?? null;
}
/** The address bar's own text: about:blank, a URL, or the fixture host. Leftmost hit wins. */
const ADDRESS_TEXT = /^(about:blank|https?:\/\/\S+|\S*127\.0\.0\.1\S*|\S*example\.com\S*)$/i;
async function clickAddressBar() {
  const deadline = Date.now() + 6000;
  do {
    const words = ocr(probeShot());
    const hit = findWord(words, "", { match: (word) => ADDRESS_TEXT.test(word.text), pick: "leftmost" });
    if (hit) return { ...host.click(hit.x, hit.y), via: "ocr-click", at: [hit.x, hit.y], text_seen: true };
    await sleep(800);
  } while (Date.now() < deadline);
  return { ...host.key({ key: "l", mods: ["mod"] }), via: "keyboard Mod+L" };
}
const typeUrl = (url) => [
  ["click address bar by its own text (Mod+L fallback)", clickAddressBar],
  key("Mod+A", { key: "a", mods: ["mod"] }),
  ["type URL", () => host.type(url)],
  key("Enter", { key: "Enter" }),
  ["optional address bar shows the typed URL (retyped once if not)", async () => {
    const path = new URL(url).pathname.split("/").pop() || new URL(url).host;
    const shows = (words) => (words ?? []).some((word) => word.text.includes(path));
    if (shows(ocr(probeShot()))) return { ok: true, retyped: false };
    await clickAddressBar();
    host.key({ key: "a", mods: ["mod"] });
    host.type(url);
    host.key({ key: "Enter" });
    await sleep(1500);
    const ok = shows(ocr(probeShot()));
    return { ok, retyped: true, stderr: ok ? "" : `address bar does not show ${path}` };
  }],
];
/** Poll OCR until one of `texts` is visible (page painted), bounded; records how long it took. */
const waitForText = (texts, timeout = 15000) => [
  `optional wait for page text (${texts.join("/")})`,
  async () => {
    const started = Date.now();
    do {
      const words = ocr(probeShot()) ?? [];
      const seen = texts.find((text) => words.some((word) => norm(word.text) === norm(text)));
      if (seen) return { ok: true, seen, waited_ms: Date.now() - started };
      await sleep(1000);
    } while (Date.now() - started < timeout);
    return { ok: false, waited_ms: Date.now() - started, stderr: `page text not visible after ${timeout}ms: ${texts.join("/")}` };
  },
];
/**
 * A Settings nav item, located by its own label in the nav column (the column of the leftmost
 * "General"). When OCR misses the label itself, interpolate from the neighbours it did read.
 */
const NAV_ORDER = ["General", "Appearance", "Terminal", "Keyboard", "Agents", "Browser", "Notifications", "Permissions", "Remote"];
function navTarget(words, name) {
  // Column anchor: the leftmost of any nav label (or "Back" of "Back to app"); "General" alone is
  // not enough because the content header also reads "General" and OCR may miss the nav one.
  const anchors = (words ?? []).filter((word) => [...NAV_ORDER, "Back"].includes(word.text));
  if (!anchors.length) return null;
  const columnLeft = Math.min(...anchors.map((word) => word.left));
  const inColumn = (word) => Math.abs(word.left - columnLeft) <= 14;
  const general = findWord(words, "", { match: (word) => word.text === "General" && inColumn(word) })
    ?? findWord(words, "", { match: (word) => NAV_ORDER.includes(word.text) && inColumn(word) });
  if (!general) return null;
  const direct = findWord(words, "", { match: (word) => word.text === name && inColumn(word) });
  if (direct) return { ...direct, how: "label" };
  const seen = NAV_ORDER.map((label, index) => {
    const hit = findWord(words, "", { match: (word) => word.text === label && inColumn(word) });
    return hit ? { index, y: hit.y } : null;
  }).filter(Boolean);
  if (seen.length < 2) return null;
  // Browser and Notifications are only in the nav with Advanced features on. When the labels
  // read on both sides of `name` sit closer than the rows between them need, `name` is absent:
  // on Windows run 41767162699 (Settings reopened) interpolating Browser's slot clicked "Agents"
  // (probe-232) and the Chromium Engine group was then "absent at both ends".
  const index = NAV_ORDER.indexOf(name);
  const below = seen.filter((entry) => entry.index < index).at(-1);
  const above = seen.find((entry) => entry.index > index);
  const rows = seen.slice(1).map((entry, at) => (entry.index - seen[at].index === 1 ? entry.y - seen[at].y : null)).filter((gap) => gap > 0);
  const row = rows.length ? Math.min(...rows) : null;
  if (below && above && row && above.y - below.y < (above.index - below.index - 0.5) * row) return { absent: true };
  const pitch = (seen.at(-1).y - seen[0].y) / (seen.at(-1).index - seen[0].index);
  return { x: columnLeft + 24, y: Math.round(seen[0].y + (NAV_ORDER.indexOf(name) - seen[0].index) * pitch), how: `interpolated, pitch ${pitch.toFixed(1)}` };
}
async function clickNav(name) {
  const deadline = Date.now() + 6000;
  do {
    const target = navTarget(ocr(probeShot()), name);
    if (target?.absent) return { ok: false, absent: true, stderr: `'${name}' is not in the Settings nav (Advanced features off?)` };
    if (target) return { ...host.click(target.x, target.y), via: "ocr-click", at: [target.x, target.y], how: target.how };
    await sleep(800);
  } while (Date.now() < deadline);
  return { ok: false, stderr: `Settings nav not readable (looking for ${name})` };
}
/** The switch on the row whose label starts with `label`, found from the row's own pixels. */
async function clickRowSwitch(label) {
  const deadline = Date.now() + 6000;
  do {
    const path = probeShot();
    const row = findWord(ocr(path), "", { match: exactly(label), pick: "leftmost" });
    if (row) {
      const knob = findRowSwitch(path, row);
      if (knob) return { ...host.click(knob.x, knob.y), via: "pixel-switch", at: [knob.x, knob.y], label_at: [row.x, row.y] };
      return { ok: false, stderr: `no switch-sized control right of "${label}"`, label_at: [row.x, row.y] };
    }
    await sleep(800);
  } while (Date.now() < deadline);
  return { ok: false, stderr: `row label not visible: ${label}` };
}
/** Left edge of the Settings nav column (leftmost nav label or "Back"), or null. */
function navColumnLeft(words) {
  const anchors = (words ?? []).filter((word) => [...NAV_ORDER, "Back"].includes(word.text));
  return anchors.length ? Math.min(...anchors.map((word) => word.left)) : null;
}
/**
 * A multi-word phrase read left to right on one OCR line: each next word starts within 40px of
 * the previous word's end and within 8px vertically. Also reports the word that directly follows
 * the phrase on that line, so a group heading ("Import") is not confused with a button label that
 * merely starts with it ("Import Cookies", "Import from Chrome").
 */
function findPhrase(words, phrase, { minX = 0 } = {}) {
  const parts = phrase.split(/\s+/);
  const after = (prev, test) =>
    (words ?? []).find((word) => test(word) && Math.abs(word.top - prev.top) <= 8 && word.left > prev.left && word.left - (prev.left + prev.width) < 40);
  const hits = [];
  for (const first of (words ?? []).filter((word) => word.text === parts[0] && word.left >= minX)) {
    let prev = first;
    for (const part of parts.slice(1)) {
      prev = after(prev, (word) => word.text === part);
      if (!prev) break;
    }
    if (!prev) continue;
    const right = prev.left + prev.width;
    hits.push({
      x: Math.round((first.left + right) / 2),
      y: first.top + Math.round(first.height / 2),
      left: first.left,
      top: first.top,
      right,
      height: first.height,
      followedBy: after(prev, (word) => word !== prev && !parts.includes(word.text))?.text ?? null,
    });
  }
  // The multi-pass OCR reports the same word once per variant; keep one hit per position.
  const unique = new Map(hits.map((hit) => [`${Math.round(hit.left / 8)}:${Math.round(hit.top / 8)}`, hit]));
  return [...unique.values()].sort((a, b) => a.top - b.top);
}
/**
 * A Settings group heading: the exact title phrase with nothing glued after it on the same line,
 * starting at the content column's left edge (the most common left edge of words right of the
 * nav: headings and row labels share it; buttons and later words of descriptions do not).
 */
function findSettingsHeading(words, title) {
  const nav = navColumnLeft(words);
  const minX = nav === null ? 0 : nav + 150;
  const lefts = new Map();
  for (const word of words ?? []) {
    if (word.left < minX) continue;
    const bucket = Math.round(word.left / 6);
    lefts.set(bucket, (lefts.get(bucket) ?? 0) + 1);
  }
  const column = [...lefts.entries()].sort((a, b) => b[1] - a[1])[0];
  const contentLeft = column ? column[0] * 6 : null;
  const candidates = findPhrase(words, title, { minX });
  const heading = candidates.find((hit) => !hit.followedBy && (contentLeft === null || Math.abs(hit.left - contentLeft) <= 12)) ?? null;
  return { heading, candidates, contentLeft, nav };
}
/** Content-pane text with positions, to tell "the wheel moved the pane" from "end of pane". */
const paneFingerprint = (words, minX) =>
  [...new Set((words ?? []).filter((word) => word.left >= minX).map((word) => `${word.text}@${Math.round(word.top / 12)}`))].sort().join("|");
/**
 * Scroll the Settings content pane with the mouse wheel until a group heading is visible.
 * Starts downwards; when two consecutive probes read the same pane text that end is reached, so
 * it turns around. Fails after both ends were seen (the group is absent, not off-screen) or after
 * maxSteps wheel steps. A heading in the lower half is nudged up so its body is in the shot.
 */
async function scrollSettingsTo(title, { notches = 4, maxSteps = 30, direction = 1 } = {}) {
  if (!host.wheel) return { ok: false, stderr: "no wheel input on this platform" };
  let dir = direction;
  let previous = null;
  const ends = [];
  const trail = [];
  for (let count = 0; count <= maxSteps; count += 1) {
    const path = probeShot();
    const words = ocr(path);
    if (!words) return { ok: false, stderr: "OCR unavailable" };
    const found = findSettingsHeading(words, title);
    const general = findWord(words, "", { match: exactly("General"), pick: "leftmost" });
    // Wheel over the content pane: well right of the nav column, mid-height.
    const wheelAt = [found.nav !== null ? found.nav + 640 : 900, general ? general.y + 300 : 500];
    if (found.heading) {
      let hit = found.heading;
      const nudged = hit.y > wheelAt[1] + 60;
      if (nudged) {
        host.wheel(...wheelAt, 2);
        await sleep(700);
        const again = findSettingsHeading(ocr(probeShot()), title).heading;
        if (again) hit = again;
        else {
          host.wheel(...wheelAt, -2);
          await sleep(700);
        }
      }
      return { ok: true, at: [hit.x, hit.y], wheel_steps: count, nudged, ends_seen: ends, probe: basename(path) };
    }
    const fingerprint = paneFingerprint(words, found.nav === null ? 0 : found.nav + 150);
    if (previous !== null && fingerprint === previous) {
      ends.push(dir > 0 ? "bottom" : "top");
      if (ends.length >= 2) break;
      dir = -dir;
    }
    previous = fingerprint;
    trail.push({ probe: basename(path), dir, near_misses: found.candidates.map((hit) => `${hit.followedBy ? `${title} ${hit.followedBy}…` : title}@${hit.left},${hit.top}`) });
    host.wheel(...wheelAt, dir * notches);
    await sleep(700);
  }
  return {
    ok: false,
    stderr: ends.length >= 2 ? `group '${title}' absent: scrolled Settings > Browser to both ends` : `group heading not visible after ${maxSteps} wheel steps: ${title}`,
    ends_seen: ends,
    trail: trail.slice(-8),
  };
}
/** Open Settings: Mod+, then, when the nav is not visible, click the app sidebar and retry once. */
async function openSettings() {
  const settingsVisible = (words) => Boolean(findWord(words, "", { match: (word) => /^(Appearance|Keyboard)$/.test(word.text) }));
  host.key({ key: ",", mods: ["mod"] });
  await sleep(1800);
  if (settingsVisible(ocr(probeShot()))) return { ok: true, attempts: 1 };
  const focused = await chromeFocus[1]();
  await sleep(400);
  host.key({ key: ",", mods: ["mod"] });
  await sleep(1800);
  const visible = settingsVisible(ocr(probeShot()));
  return { ok: visible, attempts: 2, refocus_click: focused.ok, stderr: visible ? "" : "Settings did not open after Mod+, twice (second after clicking the sidebar)" };
}
/** Optional: dismiss the Windows "moving to the Microsoft Store" toast so it does not cover rows. */
/**
 * OCR never reads the toast's "Got it" button, but reads the toast body reliably. Measured on
 * runs 41322108840/41331914682 at two window sizes: the button centre is at
 * (moving.left + 200, moving.top + 41), where "moving" is from "is moving to the Microsoft Store".
 */
async function dismissToastNow() {
  if (platform !== "win32") return { ok: true, skipped: "not Windows" };
  const words = ocr(probeShot());
  const direct = findWord(words, "", { match: exactly("Got") });
  if (direct) return { ...host.click(direct.x + 8, direct.y), via: "Got label", at: [direct.x + 8, direct.y] };
  const anchor = (words ?? []).find((word) => word.text === "moving");
  if (!anchor) return { ok: true, skipped: "no toast visible" };
  const at = [anchor.left + 200, anchor.top + 41];
  const clicked = host.click(...at);
  await sleep(800);
  const still = (ocr(probeShot()) ?? []).some((word) => word.text === "moving");
  return { ...clicked, ok: clicked.ok && !still, via: "offset from 'moving'", at, stderr: still ? "toast still visible after click" : "" };
}
const dismissStoreToast = ["optional dismiss Windows store toast", dismissToastNow];
/** A stray native dialog (file picker) owned by the app swallows all later input; close it. */
const closeStrayDialogs = [
  "optional close stray native dialogs",
  () => (platform === "win32" ? win.closeDialogs() : { ok: true, skipped: "not Windows" }),
];

/** Every ferryx_engine process (the engine and its helpers): pgrep on Linux and macOS, tasklist on Windows. */
const enginePids = () => {
  if (platform === "win32") {
    return run("tasklist", ["/FI", "IMAGENAME eq ferryx_engine.exe", "/FO", "CSV", "/NH"]).stdout
      .split(/\r?\n/)
      .map((line) => /^"ferryx_engine\.exe","(\d+)"/i.exec(line.trim())?.[1])
      .filter(Boolean)
      .map(Number);
  }
  return run("pgrep", ["-f", "ferryx_engine"]).stdout.split(/\s+/).filter(Boolean).map(Number);
};
/**
 * Which process holds keyboard focus, as { engine, detail }. Linux: the raw X focus window is a
 * window other than the Ferryx toplevel (the engine pane is a child X window). macOS: the
 * frontmost app is the engine (its windows belong to a separate app ordered above Ferryx).
 * Windows: the foreground thread's focus HWND belongs to an engine process (a child HWND of the
 * Ferryx window owned by the engine).
 */
function engineKeyboardFocus() {
  if (platform === "linux") {
    const focused = run("xdotool", ["getwindowfocus", "-f"]).stdout;
    return { engine: /^\d+$/.test(focused) && Number(focused) > 1 && focused !== String(linux.windowId), detail: { focused, ferryx: linux.windowId } };
  }
  if (platform === "darwin") {
    const front = Number(mac.osa('tell application "System Events" to get unix id of first process whose frontmost is true').stdout);
    return { engine: enginePids().includes(front), detail: { frontmost_pid: front, ferryx_pid: mac.pid } };
  }
  // The engine's pane is a child HWND of the Ferryx window owned by an engine process: the focus
  // HWND must be an engine window and its parent chain must reach this Ferryx window's handle.
  // Windows run 41846200603 had focus on hwnd 458840 / pid 1560 (neither engine nor Ferryx), so
  // the chain and the foreground window are recorded with their process names.
  const rows = win.windowRows("focuschain");
  const chain = rows.filter((row) => row.kind === "focus");
  const foreground = rows.find((row) => row.kind === "fg") ?? null;
  const engines = enginePids();
  const inFerryx = chain.some((row) => String(row.hwnd) === String(win.hwnd));
  const engine = chain.length > 0 && engines.includes(chain[0].pid) && inFerryx;
  return {
    engine,
    detail: { focus_hwnd: chain[0]?.hwnd ?? null, focus_pid: chain[0]?.pid ?? null, ferryx_pid: win.pid, ferryx_hwnd: win.hwnd, engine_pids: engines, in_ferryx_window: inFerryx, foreground, focus_chain: chain },
  };
}

// ---------------------------------------------------------------- drag-mask scenario
// While a tab is dragged, TerminalSplitView renders browser panes hidden (browserPanesVisible is
// activeDrag === null), which hides the Chromium engine's native window. That window sits above
// the web UI, so fixture green in a mid-drag screenshot means the mask failed.
const FIXTURE_GREEN = [0, 168, 107];
const FIXTURE_YELLOW = [255, 212, 0];
const FIXTURE_TOLERANCE = 30;
const FIXTURE_SAMPLE_STEP = 4;
// Counts are of every 4th pixel in both directions. The fixture's 40px green frame around a
// ~1000x700 pane gives several thousand samples; a hidden pane gives (near) none.
const FIXTURE_VISIBLE_MIN = 800;
const FIXTURE_MASKED_MAX = 40;
function fixturePixels(path) {
  if (!path || !existsSync(path)) return { error: "no screenshot" };
  try {
    const image = decodePng(path);
    const near = (pixel, expected) => pixel.every((value, index) => Math.abs(value - expected[index]) <= FIXTURE_TOLERANCE);
    let green = 0, yellow = 0;
    for (let y = 0; y < image.height; y += FIXTURE_SAMPLE_STEP) {
      for (let x = 0; x < image.width; x += FIXTURE_SAMPLE_STEP) {
        const pixel = image.rgb(x, y);
        if (near(pixel, FIXTURE_GREEN)) green += 1;
        else if (near(pixel, FIXTURE_YELLOW)) yellow += 1;
      }
    }
    return { green, yellow, width: image.width, height: image.height };
  } catch (error) {
    return { error: String(error?.message ?? error) };
  }
}
/** Any ferryx_engine process (pgrep on mac/linux, tasklist on Windows). */
const engineProcessRunning = () =>
  platform === "win32"
    ? run("tasklist", ["/FI", "IMAGENAME eq ferryx_engine.exe", "/NH"]).stdout.toLowerCase().includes("ferryx_engine")
    : run("pgrep", ["-f", "ferryx_engine"]).ok;

async function dragMaskFlow() {
  const record = summary.drag_mask;
  record.thresholds = { visible_min: FIXTURE_VISIBLE_MIN, masked_max: FIXTURE_MASKED_MAX, tolerance: FIXTURE_TOLERANCE, sample_step: FIXTURE_SAMPLE_STEP };
  const shotPath = (entry) => (entry.screenshot?.file ? join(out, entry.screenshot.file) : null);

  await step(
    "drag-mask-open-browser",
    "Mod+Shift+B opens a browser tab (Chromium via FERRYX_CEF_ENGINE_DIR); the CLI navigates it to the fixture page; wait until its pixels are on screen",
    [
      focus,
      chromeFocus,
      key("Mod+Shift+B", { key: "b", mods: ["mod", "shift"] }),
      ["optional wait for the engine process", async () => {
        const deadline = Date.now() + 30000;
        while (Date.now() < deadline) {
          if (engineProcessRunning()) return { ok: true };
          await sleep(1000);
        }
        return { ok: false, stderr: "no ferryx_engine process after 30s" };
      }],
      ["navigate the tab to the fixture (CLI)", async () => {
        const deadline = Date.now() + 30000;
        let listed = sessions();
        while (!listed.list.length && Date.now() < deadline) {
          await sleep(1000);
          listed = sessions();
        }
        record.browser_list_after_open = listed.raw;
        const tab = listed.list.find((entry) => entry.engine === "chromium") ?? listed.list.at(-1);
        record.browser_id = tab?.browserId ?? null;
        record.engine = tab?.engine ?? null;
        record.chromium = tab?.engine === "chromium";
        if (!tab) return { ok: false, stderr: "browser list reported no tab" };
        const navigated = await cliAsync("navigate", "--browser-id", tab.browserId, "--url", `${fixtureBase}/fixture.html`);
        return { ok: navigated.ok, status: navigated.status, engine: record.engine, stderr: navigated.stderr };
      }],
      ["wait for fixture pixels", async () => {
        const started = Date.now();
        let pixels = null;
        do {
          pixels = fixturePixels(probeShot());
          if ((pixels.green ?? 0) >= FIXTURE_VISIBLE_MIN) return { ok: true, waited_ms: Date.now() - started, pixels };
          await sleep(1000);
        } while (Date.now() - started < 60000);
        return { ok: false, waited_ms: Date.now() - started, pixels, stderr: "fixture green not on screen after 60s" };
      }],
    ],
  );
  const listedAfter = sessions();
  record.browser_list_after_navigate = listedAfter.raw;
  record.title = listedAfter.list.find((entry) => entry.browserId === record.browser_id)?.title ?? null;

  const before = await step("drag-mask-before", "Fixture page in the browser tab before any drag: fixture green on screen", [focus, 1000]);
  record.before = fixturePixels(shotPath(before));
  record.visible_before = (record.before.green ?? 0) >= FIXTURE_VISIBLE_MIN;

  // dnd-kit's PointerSensor activates after 12px of movement; 8 moves of 10px with ~100ms
  // between them start the drag well before the hold, and the button stays down for the shot.
  const drag = { start: null, at: null, pressed: false };
  const mid = await step(
    "drag-mask-mid-drag",
    "Press the left button on the browser tab (found by its 'fixture' title), drag 80px right in 8 steps, hold for 1s; the engine window must be hidden",
    [
      ["locate the browser tab by its title (OCR, topmost hit)", async () => {
        const deadline = Date.now() + 10000;
        do {
          const words = ocr(probeShot());
          if (!words) return { ok: false, stderr: "OCR unavailable" };
          // Topmost: the tab bar is above the address bar, which also contains "fixture".
          const hit = findWord(words, "", { match: (word) => norm(word.text).includes("fixture") });
          if (hit) {
            drag.start = [hit.x, hit.y];
            return { ok: true, at: drag.start, hits: hit.hits };
          }
          await sleep(1000);
        } while (Date.now() < deadline);
        return { ok: false, stderr: "no OCR word containing 'fixture' (the browser tab title) on screen" };
      }],
      ["press, drag right 80px in 8 steps, keep holding", async () => {
        if (!drag.start) return { ok: false, stderr: "browser tab not located" };
        const [x, y] = drag.start;
        const down = host.mouseDown(x, y);
        if (!down.ok) return { ...down, stage: "down" };
        drag.pressed = true;
        await sleep(150);
        for (let index = 1; index <= 8; index += 1) {
          const moved = host.mouseMove(x + index * 10, y);
          if (!moved.ok) return { ...moved, stage: `move ${index}` };
          drag.at = [x + index * 10, y];
          await sleep(100);
        }
        return { ok: true, from: drag.start, to: drag.at };
      }],
      1000,
    ],
  );
  record.tab_found = Boolean(drag.start);
  record.tab_at = drag.start;
  record.mid_drag = fixturePixels(shotPath(mid));
  record.masked_mid_drag = drag.pressed && Boolean(drag.at) && (record.mid_drag.green ?? Infinity) <= FIXTURE_MASKED_MAX;

  const after = await step(
    "drag-mask-after",
    "Move back to the start and release (no reorder); 2s later the fixture is visible again",
    [
      ["move back and release", async () => {
        if (!drag.pressed) return { ok: false, stderr: "the button was never pressed" };
        const [x, y] = drag.start;
        for (let px = (drag.at ?? drag.start)[0] - 10; px > x; px -= 10) {
          host.mouseMove(px, y);
          await sleep(100);
        }
        const up = host.mouseUp(x, y);
        if (up.ok) drag.pressed = false;
        return { ...up, stage: "up" };
      }],
      2000,
    ],
  );
  record.after = fixturePixels(shotPath(after));
  record.restored_after_drop = (record.after.green ?? 0) >= FIXTURE_VISIBLE_MIN;
  record.pass = record.visible_before && record.masked_mid_drag && record.restored_after_drop;
  record.checks = {
    chromium: record.chromium === true,
    visible_before: record.visible_before === true,
    masked_mid_drag: record.masked_mid_drag === true,
    restored_after_drop: record.restored_after_drop === true,
  };
  writeSummary();
}

// ---------------------------------------------------------------- base flow
await step("launch", "App window after startup", [focus, dismissStoreToast]);
await step(
  "dismiss-onboarding",
  "Click 'Skip setup' in the first-run wizard (fallback: Tab into the wizard, Escape)",
  [focus, clickOr("Skip", [key("Tab", { key: "Tab" }), key("Escape", { key: "Escape" })], { timeout: 5000 }), 2000],
  { none: ["Skip"] },
);
if (scenario === "drag-mask") {
  await dragMaskFlow();
  await teardown();
}
await step("new-browser-tab", "Mod+Shift+B (tab.newBrowser) opens a browser tab", [focus, chromeFocus, key("Mod+Shift+B", { key: "b", mods: ["mod", "shift"] }), 5000], {
  any: ["about:blank", "Browser"],
});
summary.cli_after_new_tab = sessions().raw;
await step(
  "address-bar-example",
  "Click the address bar (located by its own text), select all, type https://example.com, Enter",
  [focus, ...typeUrl("https://example.com"), 8000],
  { any: ["Domain", "documentation", "illustrative"] },
);
await step(
  "page-load-fixture",
  "Address bar: local example page (fixture server), Enter; the page renders its heading",
  [focus, ...typeUrl(`${fixtureBase}/example.html`), waitForText(["Domain", "illustrative"])],
  { any: ["Domain", "illustrative"] },
);
await step(
  "agent-webview",
  "Agent automation in the system webview tab (CLI): stale ref after reload refused, snapshot, fill Email, click Save with --expect-text, page shows 'Saved agentqa'; then back to the example page",
  [
    focus,
    ["agent snapshot/act", () => {
      const list = sessions().list;
      const tab = list.find((entry) => entry.engine === "system") ?? list.at(-1);
      return agentQa("webview", tab?.browserId ?? null);
    }],
    1500,
    ["screenshot agent page", () => ({ ok: screenshot("agent-webview-page").ok })],
    ["optional back to the example page", () => {
      const browserId = summary.agent.webview?.browser_id;
      if (!browserId) return { ok: false, stderr: "no tab" };
      const result = cli("navigate", "--browser-id", browserId, "--url", `${fixtureBase}/example.html`);
      return { ok: result.ok, stderr: result.stderr };
    }],
    2000,
  ],
);
await step("settings-open", "Click the sidebar, Mod+, opens Settings (retried once after re-focusing the app)", [focus, chromeFocus, ["open Settings", openSettings], dismissStoreToast], {
  any: ["General", "Appearance"],
});

// ---------------------------------------------------------------- daily browser (F4 gaps)
/**
 * Quit like a user (macOS Mod+Q, else Alt+F4 on the Ferryx window), falling back to the signal
 * the extension restart uses when the app is still running after 20s; then relaunch on the same
 * dirs and wait for the window.
 */
async function quitAndRelaunch(logName) {
  const old = app;
  app = null;
  const exited = new Promise((done) => old.once("exit", done));
  host.focus();
  await sleep(500);
  if (platform === "darwin") host.key({ key: "q", mods: ["mod"] });
  else host.key({ key: "F4", mods: ["alt"] });
  let quitVia = platform === "darwin" ? "Mod+Q" : "Alt+F4";
  let stopped = await Promise.race([exited.then(() => true), sleep(20000).then(() => false)]);
  if (!stopped) {
    quitVia = "fallback-kill";
    if (platform === "win32") run("taskkill", ["/PID", String(old.pid), "/F"]);
    else old.kill("SIGTERM");
    stopped = await Promise.race([exited.then(() => true), sleep(20000).then(() => false)]);
  }
  const deadline = Date.now() + 30000;
  while (enginePids().length && Date.now() < deadline) await sleep(1000);
  for (const pid of enginePids()) {
    try {
      process.kill(pid, "SIGKILL");
    } catch {}
  }
  app = launchApp(logName);
  const window = await waitForWindow();
  await clickText("Skip", { timeout: 4000 });
  return { ok: stopped && window.found, quit_via: quitVia, exited: stopped, window, pid: app.pid };
}
const daily = {
  summary,
  state: {},
  platform,
  out,
  dirs,
  fixtureBase,
  siteB,
  host,
  win,
  run,
  /**
   * Quits the app like a user and waits for its pid to exit, leaving it closed.
   *
   * G10's closed case needs the app really gone before `open -a`: LaunchServices then starts it
   * with the URL in argv instead of sending a kAEGetURL Apple Event to a running instance. The
   * fallback SIGTERM (and a last SIGKILL) exists because a debug build can ignore Mod+Q while a
   * modal sheet holds the window; the pid is the only process this touches.
   */
  async quitApp() {
    const old = app;
    if (!old) return { ok: true, already_closed: true };
    app = null;
    const exited = new Promise((done) => old.once("exit", done));
    host.focus();
    await sleep(500);
    if (platform === "darwin") host.key({ key: "q", mods: ["mod"] });
    else host.key({ key: "F4", mods: ["alt"] });
    let quitVia = platform === "darwin" ? "Mod+Q" : "Alt+F4";
    let stopped = await Promise.race([exited.then(() => true), sleep(20000).then(() => false)]);
    if (!stopped) {
      quitVia = "fallback-kill";
      try {
        old.kill("SIGTERM");
      } catch {}
      stopped = await Promise.race([exited.then(() => true), sleep(15000).then(() => false)]);
    }
    if (!stopped) {
      try {
        old.kill("SIGKILL");
      } catch {}
      stopped = await Promise.race([exited.then(() => true), sleep(10000).then(() => false)]);
    }
    // The daemon outlives the GUI by design; only the GUI pid is waited for here.
    return { ok: stopped, quit_via: quitVia, pid: old.pid };
  },
  /**
   * The GUI pids of this QA bundle, oldest first. Ownership is the bundle identifier of the QA
   * build (`com.ferryx.app.qa.*`, never `com.ferryx.app`), and the `--daemon` child is dropped: it
   * runs the same executable but owns no window and no tab list. Resolving by process name would
   * also match the production app and other users' copies, so it is never used.
   */
  qaGuiPids() {
    if (platform !== "darwin" || !qaBundleId) return [];
    const listed = host.osa(`tell application "System Events" to get unix id of every process whose bundle identifier is "${qaBundleId}"`);
    if (!listed.ok) return [];
    return listed.stdout.split(/,\s*/).map(Number).filter(Number.isFinite).filter((pid) => {
      const argv = run("ps", ["-o", "command=", "-p", String(pid)]).stdout;
      return Boolean(argv) && !/--daemon\b/.test(argv);
    });
  },
  /**
   * Adopts a process this harness did not spawn (a LaunchServices cold start) so teardown and the
   * window helpers address it. Only a pid of the QA bundle that was not present before counts; if
   * none appeared, nothing is adopted and teardown has nothing extra to stop.
   */
  async adoptColdStart() {
    const known = new Set(adoptedPids);
    if (app?.pid) known.add(app.pid);
    const found = await until(() => daily.qaGuiPids().find((pid) => !known.has(pid)) ?? null, 60000, 1000);
    if (!found) return { ok: false, stderr: "no new QA app process appeared" };
    adoptedPids.push(found);
    mac.pid = found;
    return { ok: true, pid: found };
  },
  // The daily scenarios read inactive tab titles, toolbar and prompt text: banded OCR on.
  ocr: (path) => ocr(path, { bands: true }),
  // Strip-only pass on the same frame, for a locator that missed its word in `ocr`.
  ocrStrips,
  ocrOutside: (path) => ocr(path, { outside: true }),
  probeShot,
  decodePng,
  step,
  cli,
  cliAsync,
  sessions,
  typeUrl,
  clickAddressBar,
  openSettings,
  clickNav,
  scrollSettingsTo,
  quitAndRelaunch,
  quitApp: () => daily.quitApp(),
  adoptColdStart: () => daily.adoptColdStart(),
  bundle: process.env.FERRYX_UI_AUDIT_BUNDLE ? resolve(process.env.FERRYX_UI_AUDIT_BUNDLE) : null,
  /** The isolated dirs a cold start must inherit, so `open --env` can pass them through. */
  isolatedEnv: { FERRYX_DATA_DIR: dirs.data, FERRYX_RUNTIME_DIR: dirs.runtime, FERRYX_SESSION_DIR: dirs.session, HOME: dirs.home },
  startedAtMs,
  outsideBefore,
  closeDialogs: () => (platform === "win32" ? win.closeDialogs() : { ok: true }),
  appLogName: () => currentAppLog,
  chromeFocusClick: () => chromeFocus[1](),
};
if (scenario === "daily-mac") {
  // The focused macOS daily run: G1 (restart restores tabs and their back stack), G3 (vault save,
  // restart, fill offer, autofill, keychain item) and G10 (an inbound link with the app running
  // and with it closed). It exists because the full scenario reaches the daily gaps only after ~20
  // minutes of unrelated steps, and the macOS daily work needs several isolated repeats.
  if (platform !== "darwin") throw new Error("--scenario daily-mac runs on macOS only");
  const bundle = daily.bundle;
  if (!bundle || !existsSync(bundle)) throw new Error("--scenario daily-mac needs FERRYX_UI_AUDIT_BUNDLE naming the .app bundle for `open -a`");
  await step("daily-mac-skip-onboarding", "Click 'Skip setup' so the wizard does not cover the app", [focus, clickOr("Skip", [key("Tab", { key: "Tab" }), key("Escape", { key: "Escape" })], { timeout: 8000 }), 2000]);
  await step("daily-mac-advanced", "Turn Advanced features on, which is what offers 'New Browser Tab' in the tab strip '+' menu", [focus, dismissStoreToast, ["open Settings", openSettings], 2500, ["click Advanced features switch", () => clickRowSwitch("Advanced")], 1500, ["close Settings", () => host.key({ key: "Escape" })], 1500]);
  await dailyWebviewBefore(daily);
  await dailyRestart(daily);
  await dailyWebviewAfter(daily);
  // G10 runs last: its closed case quits the app and starts a fresh one, which would disturb any
  // step after it.
  await dailyInbound(daily, { bundle, marker: "inbound=running", closed: false });
  await dailyInbound(daily, { bundle, marker: "inbound=closed", closed: true, env: daily.isolatedEnv });
  await teardown();
}
// Settings is open: these run on the page, so close it first; they need the system webview.
await step("daily-settings-closed", "Escape closes Settings before the daily-browser scenarios", [focus, key("Escape", { key: "Escape" }), 1500]);
await dailyWebviewBefore(daily);
await dailyRestart(daily);
await dailyWebviewAfter(daily);
await step("daily-settings-reopen", "Reopen Settings after the daily-browser scenarios", [focus, chromeFocus, ["open Settings", openSettings], dismissStoreToast], {
  any: ["General", "Appearance"],
});
await step(
  "settings-enable-advanced",
  "Click the switch on General > 'Advanced features' (row found by label, switch by its pixels); Browser/Notifications appear in the nav",
  [focus, dismissStoreToast, ["click Advanced features switch", () => clickRowSwitch("Advanced")], 1500],
  { any: ["Notifications"] },
);
await step(
  "settings-browser",
  "Click 'Browser' in the Settings nav (nav column found from 'General')",
  [focus, dismissStoreToast, ["click nav Browser", () => clickNav("Browser")], 2500],
  { any: ["Web", "Navigation", "Chromium"] },
);
// Settings > Browser group order (integration): Web & Navigation, Default Browser, Chromium Engine,
// Extensions, Site settings, Agent access, Passwords, Link Routing, File Links, Session & Cookies,
// Active Browser Tabs, Import. scrollSettingsTo scans both directions, so order only affects time.
for (const [name, title] of [
  ["default-browser", "Default Browser"],
  ["extensions", "Extensions"],
  ["site-settings", "Site settings"],
  ["passwords", "Passwords"],
  ["import", "Import"],
]) {
  await step(
    `settings-browser-${name}`,
    `Settings > Browser: scroll the content pane with the mouse wheel to the '${title}' group`,
    [focus, dismissStoreToast, [`scroll to ${title}`, () => scrollSettingsTo(title)], 800],
    { any: [title.split(" ")[0]] },
  );
}
await step(
  "settings-browser-import-dialog",
  "Click 'Import browser data…' in the Import group; the import dialog opens",
  [
    focus,
    dismissStoreToast,
    ["click Import browser data", async () => {
      // Target = the phrase "Import browser" (never "Import Cookies", which opens a native file
      // dialog), on the Import group's heading line (the button is the group's header action).
      const locate = (words) => {
        const group = findSettingsHeading(words, "Import").heading;
        const button = findPhrase(words, "Import browser").find((hit) => !group || Math.abs(hit.top - group.top) <= 40);
        return { group, button };
      };
      let words = ocr(probeShot()) ?? [];
      let { group, button } = locate(words);
      if (!button) {
        const scrolled = await scrollSettingsTo("Import");
        if (!scrolled.ok) return { ...scrolled, stderr: `Import group not reachable: ${scrolled.stderr}` };
        words = ocr(probeShot()) ?? [];
        ({ group, button } = locate(words));
      }
      if (!button) return { ok: false, stderr: "'Import browser data…' button not visible next to the Import heading", group_at: group ? [group.x, group.y] : null };
      const at = [button.x, button.y];
      const clicked = host.click(...at);
      await sleep(1500);
      // Verify: the dialog title "Import browser data" is on screen and the button row is not the
      // only match (dialog overlays the page, so the title is a second, separate hit).
      const after = ocr(probeShot()) ?? [];
      const dialogOpen = findPhrase(after, "Import browser data").some((hit) => Math.abs(hit.y - button.y) > 20) || findPhrase(after, "browser data").length > 1;
      return { ...clicked, ok: clicked.ok && dialogOpen, at, group_at: group ? [group.x, group.y] : null, dialog_open: dialogOpen, stderr: dialogOpen ? "" : "clicked 'Import browser data…' but no import dialog title appeared" };
    }],
    1000,
  ],
  { any: ["Bookmarks", "History", "Cookies", "Passwords", "Chrome", "Firefox", "Safari", "Edge", "Choose", "Cancel"] },
);
await step("settings-import-dialog-closed", "Escape closes the import dialog", [focus, key("Escape", { key: "Escape" }), 1000, closeStrayDialogs]);
/** True once the install left anything in the engine root (part file, staging dir, pointer). */
const engineInstallStarted = () => {
  const root = join(dirs.data, "browser-engine");
  return existsSync(root) && readdirSync(root).length > 0;
};
/**
 * Click the Chromium Engine "Download" button: every "Download" word not followed on its line
 * by "size" (the row label), deduped by position, rightmost first. When neither the engine dir
 * nor "Downloading..."/"Installing..." shows up within 10s, the next candidate is clicked.
 * The banded OCR pass is included: on linux run 41846200603 (probe-209) the full-frame variants
 * read only the "Download size" label and never the small button text, so the label was clicked
 * and no install started; the bands read the button at (1485, 525) on the same frame.
 */
async function clickEngineDownload() {
  const deadline = Date.now() + 8000;
  let candidates = [];
  do {
    const shot = probeShot();
    let words = ocr(shot, { bands: true }) ?? [];
    const isLabel = (list, word) => list.some((next) => /^size$/i.test(next.text) && Math.abs(next.top - word.top) <= 8 && next.left > word.left && next.left - (word.left + word.width) < 40);
    const collect = (list) => {
      const unique = new Map();
      for (const word of list.filter((entry) => entry.text === "Download")) {
        const keyed = `dl:${Math.round(word.left / 12)}:${Math.round(word.top / 12)}`;
        const label = isLabel(list, word);
        const prev = unique.get(keyed);
        const combinedLabel = prev ? prev.label && label : label;
        unique.set(keyed, { word, label: combinedLabel, tier: combinedLabel ? 2 : 0 });
      }
      for (const word of list.filter((entry) => entry.text === "Install")) {
        const eng = list.find((next) => /^engine$/i.test(next.text) && Math.abs(next.top - word.top) <= 10 && next.left > word.left && next.left - (word.left + word.width) < 60);
        if (!eng) continue;
        const keyed = `ie:${Math.round(word.left / 12)}:${Math.round(word.top / 12)}`;
        if (!unique.has(keyed)) unique.set(keyed, { word: { left: word.left, top: word.top, width: (eng.left + eng.width) - word.left, height: Math.max(word.height, eng.height) }, label: false, tier: 1 });
      }
      return [...unique.values()];
    };
    candidates = collect(words);
    // --psm 11 can drop the right-hand [Download] button on macOS while reading the left-hand
    // "Download size" label (runs 45080861572, 45090822213); re-scan the same frame in layout mode.
    if (!candidates.some((entry) => entry.tier === 0)) {
      const layoutWords = ocr(shot, { bands: true, psm: 6 }) ?? [];
      words = [...words, ...layoutWords];
      candidates = collect(words);
    }
    // Tier 0: Download button, Tier 1: Install engine button, Tier 2: Download size fallback; rightmost first in each.
    candidates.sort((a, b) => a.tier - b.tier || b.word.left - a.word.left);
    if (candidates.length) break;
    await sleep(1000);
  } while (Date.now() < deadline);
  if (!candidates.length) return { ok: false, stderr: "text not visible: Download" };
  const tries = [];
  for (const { word, label } of candidates.slice(0, 2)) {
    const at = [word.left + Math.round(word.width / 2), word.top + Math.round(word.height / 2)];
    const result = host.click(...at);
    tries.push({ at, label, ok: result.ok });
    const started = Date.now();
    while (Date.now() - started < 10000) {
      await sleep(1500);
      if (engineInstallStarted()) return { ok: true, at, tries, started_via: "engine dir" };
      if (findWord(ocr(probeShot()), "", { match: (entry) => /^(Downloading|Installing)/.test(entry.text) })) return { ok: true, at, tries, started_via: "progress text" };
    }
  }
  // Report the first click; the wait below decides whether the install happened.
  return { ok: true, at: tries[0].at, tries, started_via: null };
}
if (engineZip) {
  await step(
    "engine-install",
    "Settings > Browser > Chromium Engine: click 'Download', wait for the install",
    [
      focus,
      // The Import steps can leave Settings closed (on Windows run 41635903718 the wheel did not
      // scroll, the import dialog never opened and its Escape closed Settings): reopen it here.
      ["Settings > Browser on screen", async () => {
        const words = ocr(probeShot()) ?? [];
        if (findWord(words, "", { match: (word) => /^(Appearance|Keyboard)$/.test(word.text) })) return { ok: true, already_open: true };
        const opened = await openSettings();
        if (!opened.ok) return opened;
        await sleep(500);
        const nav = await clickNav("Browser");
        if (!nav.absent) return { ...nav, reopened: true };
        // Settings came back with Advanced features off (no Browser in the nav): turn it on
        // again from General, then open Browser.
        await clickNav("General");
        await sleep(800);
        const advanced = await clickRowSwitch("Advanced");
        await sleep(1500);
        return { ...(await clickNav("Browser")), reopened: true, advanced_reenabled: advanced.ok };
      }],
      1500,
      // The Import step left the pane scrolled to the bottom; Chromium Engine sits above Extensions.
      ["scroll up to the Chromium Engine group", () => scrollSettingsTo("Chromium Engine", { direction: -1 })],
      // The group has a "Download size" row label (left) and the "Download" button (right, next
      // to "Not installed"); on linux run 41767162699 the rightmost-only pick landed on the label.
      ["click Download", clickEngineDownload],
      3000,
      ["wait for ferryx_engine on disk", async () => {
        // The install unpacks into <root>/.staging-<uuid>/ (the executable is there before the
        // unpack ends), then renames it and writes the "active" pointer last. Only the directory
        // the pointer names counts as installed.
        const root = join(dirs.data, "browser-engine");
        const pointer = join(root, "active");
        const deadline = Date.now() + 240000;
        while (Date.now() < deadline) {
          if (existsSync(pointer)) {
            const name = readFileSync(pointer, "utf8").trim();
            if (name && !name.startsWith(".") && !/[\\/]/.test(name) && existsSync(join(root, name, ENGINE_EXE))) {
              return { ok: true, dir: join(root, name), active: name };
            }
          }
          await sleep(2000);
        }
        return { ok: false, stderr: `no "active" pointer naming a directory with ${ENGINE_EXE} under ${root}` };
      }],
      // The UI resolves the install after the pointer is written; wait for its result, bounded.
      waitForText(["Remove", "Installed"], 90000),
    ],
    { any: ["Remove", "Installed"] },
    // Download wait (240 s) plus the UI wait (90 s) plus opening Settings.
    { capMs: 420000 },
  );
  summary.engine.checks.installed_from_settings = summary.steps.at(-1).actions.find((action) => action.label === "wait for ferryx_engine on disk")?.ok ?? false;
}

await step("settings-closed", "Escape closes Settings", [focus, key("Escape", { key: "Escape" }), 1500], { none: ["Appearance"] });

// ---------------------------------------------------------------- page interactions (every OS)
await step(
  "download-trigger",
  "Load the local download page and click its download link; the downloads surface (prompt or shelf) shows ferryx-qa.txt, Save or Download",
  [closeStrayDialogs, focus, dismissStoreToast, ...typeUrl(`${fixtureBase}/download.html`), waitForText(["FERRYXDOWNLOAD"]), ["click download link", () => clickText("FERRYXDOWNLOAD", { timeout: 15000 })], 4000],
  { any: ["ferryx-qa.txt", "Save", "Download"] },
);
if (platform === "darwin") {
  let mediaPageTitle = null;
  // WKWebView routes camera and microphone requests through Ferryx's own permission prompt.
  await step(
    "media-prompt",
    "Load the local media page and click its button (getUserMedia camera+microphone); Ferryx's prompt shows '<origin> wants to use camera and microphone' with Block and Allow",
    [focus, ...typeUrl(`${fixtureBase}/media.html`), waitForText(["MEDIAREQUEST"]), ["click media request button", () => clickText("MEDIAREQUEST", { timeout: 15000 })], waitForText(["wants", "Allow", "Block"], 15000),
      // The fixture writes getUserMedia's outcome into its title. Run 41801115761 read
      // "media:OverconstrainedError" in the tab strip: WebKit rejected the request before asking
      // for permission, as it does when the machine has no camera/microphone.
      ["optional page title after the request (CLI)", () => {
        const title = sessions().list.map((entry) => entry.title).find((text) => /^media:/.test(text ?? "")) ?? null;
        mediaPageTitle = title;
        return { ok: title === "media:asking" || title === "media:granted", title, stderr: title ? `page reports ${title}` : "no media tab listed" };
      }]],
    { any: ["wants", "Allow", "Block"] },
  );
  // Evidence for the report, not a check: WebKit rejects getUserMedia with OverconstrainedError
  // or NotFoundError before asking when the machine has no camera/microphone, so there is no
  // prompt to see. That is "n/a", never a pass.
  const noDevice = mediaPageTitle === "media:OverconstrainedError" || mediaPageTitle === "media:NotFoundError";
  summary.media_prompt = noDevice
    ? { result: "n/a", reason: "no capture device on the runner", page_title: mediaPageTitle }
    : { result: summary.steps.at(-1).ui_check?.result ?? null, page_title: mediaPageTitle };
  // Platform-conditional, not a pass: with no capture device WebKit never asks, so there is no
  // prompt this step could see (hosted macOS runners have no camera or microphone). The prompt
  // itself is proven by the CDP audit's G5 media checks with a fake device
  // (scripts/browser-qa/gha-cdp-audit.mjs, media.checks.*). With a device, the check stands.
  const mediaStep = summary.steps.at(-1);
  if (noDevice && mediaStep?.name === "media-prompt" && mediaStep.ui_check?.result === "fail") {
    mediaStep.ui_check = { ...mediaStep.ui_check, result: "n/a", reason: `no capture device: the page reports ${mediaPageTitle}; prompt covered by gha-cdp-audit.mjs G5 media checks` };
    writeSummary();
  }
  await step("media-prompt-dismissed", "Block dismisses the media prompt so later steps are not covered", [
    // With no prompt on screen a "Block" elsewhere must not be clicked.
    ["optional click Block", () => (noDevice ? { ok: true, skipped: "no prompt: no capture device" } : clickText("Block"))],
  ]);
}
await step(
  "page-for-find",
  "Load the local example page again (find and zoom target)",
  [focus, ...typeUrl(`${fixtureBase}/example.html`), waitForText(["Domain", "illustrative"])],
  { any: ["Domain", "illustrative"] },
);
await step("find-open", "Mod+F opens the find bar; type 'Example' (page has 6 case-insensitive matches)", [
  focus,
  chromeFocus,
  key("Mod+F", { key: "f", mods: ["mod"] }),
  1000,
  ["type query", () => host.type("Example")],
  1500,
  ["optional read find-bar match count", () => {
    // The "N matches" label is small grey-on-dark text that full-frame OCR misses on every OS.
    // Re-OCR a strip right of the find input (the input holds the query "Example") at 6x, normalized.
    const path = probeShot();
    const words = ocr(path) ?? [];
    // The find input: an "Example" with nothing after it on its line (tab title and heading read "Example Domain").
    const query = findPhrase(words, "Example").find((hit) => !hit.followedBy);
    if (!query || !imageMagick || !tesseract) return { ok: false, stderr: "find input not located" };
    const top = Math.max(0, query.y - 14);
    const readStrip = (strip, box) => {
      const file = path.replace(/\.png$/, `.${strip}.png`);
      run(imageMagick, [path, "-crop", box, "+repage", "-colorspace", "gray", "-normalize", "-resize", "600%", file]);
      const text = run(tesseract, [file, "-", "--psm", "7"]).stdout.replace(/\s+/g, " ").trim();
      return { strip, box, text, count: /(\d+|[GbS])?\s*mat[ce][hn]es/i.test(text) };
    };
    const tries = [readStrip("findcount", `120x28+${query.left + 600}+${top}`)];
    if (!tries[0].count) {
      // Linux: the 1280-wide window puts the count ~870px right of the query, outside the box
      // above; read a strip from just right of the query to the window (or screen) right edge.
      const x0 = query.left + 300;
      const frame = platform === "linux" ? linux.geometry() : null;
      const right = frame ? frame.x + frame.width : decodePng(path).width;
      if (right > x0) tries.push(readStrip("findcount-right", `${right - x0}x28+${x0}+${top}`));
    }
    const hit = tries.find((attempt) => attempt.count) ?? null;
    const last = hit ?? tries.at(-1);
    return {
      ok: Boolean(hit),
      text: last.text,
      box: last.box,
      matched_strip: hit?.strip ?? null,
      tries: tries.map(({ strip, box, text }) => ({ strip, box, text })),
      seen_text: hit ? ["matches"] : [],
      stderr: hit ? "" : "match count not read",
    };
  }],
], {
  any: ["matches", "match", "6matches", "of"],
});
await step("find-close", "Escape closes the find bar (no alert expected)", [focus, key("Escape", { key: "Escape" }), 1500], {
  none: ["matches", "failed:", "BROWSER_FIND_FAILED"],
});
let zoomBefore = null;
await step(
  "zoom-in",
  "Mod+= twice; the toolbar zoom label must change from 100%",
  [
    focus,
    chromeFocus,
    ["read zoom label", () => ((zoomBefore = zoomLabel()), { ok: true, zoom_before: zoomBefore })],
    key("Mod+= 1", { key: "=", mods: ["mod"] }),
    key("Mod+= 2", { key: "=", mods: ["mod"] }),
    2000,
    ["optional zoom label changed", () => {
      const after = zoomLabel();
      const changed = Boolean(after) && after !== zoomBefore;
      return { ok: changed, zoom_before: zoomBefore, zoom_after: after, stderr: changed ? "" : "zoom label unchanged or unreadable" };
    }],
  ],
);
await step("zoom-reset", "Mod+0 resets zoom", [focus, key("Mod+0", { key: "0", mods: ["mod"] }), 1500]);
await step("narrow-900", "Resize the window to 900x800 (toolbar must stay legible)", [focus, ["resize 900x800", () => host.resize(900, 800)], 2500], {
  any: ["127.0.0.1", "example.html", "Domain"],
});
await step("narrow-900-settings", "At 900px, open Settings > Browser", [closeStrayDialogs, focus, chromeFocus, ["open Settings", openSettings], dismissStoreToast, ["click nav Browser", () => clickNav("Browser")], 2000], {
  any: ["Web", "Navigation"],
});
await step("narrow-900-settings-closed", "Escape closes Settings at 900px", [focus, key("Escape", { key: "Escape" }), 1500]);

// ---------------------------------------------------------------- Chromium engine checks
let xStateIndex = 0;
/** Writes the X window tree, the raw focus window and its properties to x-state/<n>-<name>.txt. */
const captureXState = (name) => {
  if (platform !== "linux") return { file: null };
  xStateIndex += 1;
  const dir = join(out, "x-state");
  mkdirSync(dir, { recursive: true });
  const rawFocus = run("xdotool", ["getwindowfocus", "-f"]).stdout;
  const file = `x-state/${String(xStateIndex).padStart(2, "0")}-${name}.txt`;
  writeFileSync(join(out, file), [
    `ferryx toplevel: ${linux.windowId}`,
    `raw focus (xdotool getwindowfocus -f): ${rawFocus}`,
    `client focus (xdotool getwindowfocus): ${run("xdotool", ["getwindowfocus"]).stdout}`,
    "--- xprop -id <raw focus>",
    /^\d+$/.test(rawFocus) ? run("xprop", ["-id", rawFocus]).stdout : "(none)",
    "--- xwininfo -root -tree",
    run("xwininfo", ["-root", "-tree"]).stdout,
  ].join("\n"));
  return { file, raw_focus: rawFocus };
};
/** Waits until keyboard focus moves to the engine (it does so asynchronously after Mod+L or a
 * click), bounded by `timeout`; see engineKeyboardFocus for what that means on each platform.
 * Linux reads the raw focus window (`-f`): the engine window is a child of the Ferryx window
 * without WM_STATE, and plain `getwindowfocus` walks up from it to the Ferryx client window. */
const waitForEngineFocus = (label, timeout = 8000) => [label, async () => {
  const deadline = Date.now() + timeout;
  let focus = null;
  while (Date.now() < deadline) {
    focus = engineKeyboardFocus();
    if (focus.engine) {
      return { ok: true, ...focus.detail, x_state: captureXState(label.replace(/\W+/g, "-")).file };
    }
    await sleep(200);
  }
  return { ok: false, ...(focus?.detail ?? {}), x_state: captureXState(label.replace(/\W+/g, "-")).file, stderr: "keyboard focus stayed off the engine" };
}];
if (engineZip && summary.engine.checks.installed_from_settings) {
  await step("engine-restore-size", "Resize back to 1280x850 before the Chromium tab", [focus, ["resize", () => host.resize(1280, 850)], 1500]);
  let browserId = null;
  await step(
    "chromium-tab",
    "Mod+Shift+B opens a browser tab, now on the Chromium engine",
    [
      focus,
      key("Mod+Shift+B", { key: "b", mods: ["mod", "shift"] }),
      ["wait for the engine process", async () => {
        const deadline = Date.now() + 30000;
        while (Date.now() < deadline) {
          if (enginePids().length) return { ok: true, pids: enginePids() };
          await sleep(1000);
        }
        return { ok: false, stderr: "no ferryx_engine process" };
      }],
      5000,
    ],
  );
  summary.engine.checks.engine_process_started = enginePids().length > 0;
  await step(
    "chromium-navigate-fixture",
    "Mod+L inside the Chromium tab, type the local fixture URL, Enter (CLI navigate as fallback)",
    [
      focus,
      // Windows gives the engine pane keyboard focus only from the mouse hook the product
      // installs (see platform.rs focus_on_click): a child window is never activated on its own,
      // so Mod+L after a bare window focus leaves the keys with Ferryx. chromium-typing clicks
      // first and passes on the same run; this step waited for a focus that never came (run
      // 42161639757). Click the page before reaching for the address bar on every platform: the
      // click is harmless where focus already moved.
      ["click page", async () => {
        const words = ocr(probeShot());
        const hint = findWord(words, "fixture:") ?? findWord(words, "CEF");
        return hint ? host.click(hint.x, hint.y + 60) : host.click(760, 520);
      }],
      waitForEngineFocus("engine window takes keyboard focus after the click"),
      key("Mod+L", { key: "l", mods: ["mod"] }),
      ["type URL", () => host.type(`${fixtureBase}/fixture.html`)],
      ["screenshot after typing the URL", () => {
        const shot = screenshot("chromium-typed-url");
        return { ok: shot.ok, file: shot.file };
      }],
      key("Enter", { key: "Enter" }),
      5000,
      ["optional title via CLI", async () => {
        let current = sessions();
        const chromium = current.list.find((entry) => entry.engine === "chromium") ?? current.list.at(-1);
        browserId = chromium?.browserId ?? null;
        // Whether the typed URL loaded the page, before any CLI fallback.
        const typed = chromium?.title === "fixture-ready";
        summary.engine.fixture_loaded_by = typed ? "typed-url" : "cli-navigate";
        if (browserId && !typed) {
          cli("navigate", "--browser-id", browserId, "--url", `${fixtureBase}/fixture.html`);
          await sleep(5000);
          current = sessions();
        }
        const titles = current.list.map((entry) => entry.title);
        return { ok: titles.includes("fixture-ready"), via: summary.engine.fixture_loaded_by, title_after_typing: chromium?.title ?? null, titles, cli: current.raw.ok ? "ok" : current.raw.stderr, stderr: titles.includes("fixture-ready") ? "" : "fixture title not reported" };
      }],
    ],
    { any: ["Ferryx", "fixture:", "CEF"] },
  );
  summary.engine.checks.fixture_loaded = summary.steps.at(-1).actions.at(-1)?.ok ?? false;
  await step(
    "chromium-typing",
    "Click the page centre, type 'ferryxqa'; the fixture echoes it into its title and page (substring match); no downloads shelf on this tab",
    [
      focus,
      ["click page", async () => {
        const words = ocr(probeShot());
        const hint = findWord(words, "fixture:") ?? findWord(words, "CEF");
        return hint ? host.click(hint.x, hint.y + 60) : host.click(760, 520);
      }],
      waitForEngineFocus("engine window takes keyboard focus after the click"),
      ["type", () => host.type("ferryxqa")],
      2000,
      ["optional title via CLI", async () => {
        const titles = sessions().list.map((entry) => entry.title);
        return { ok: titles.includes("typed:ferryxqa"), titles, stderr: titles.includes("typed:ferryxqa") ? "" : "typed title not reported" };
      }],
    ],
    { any: ["~ferryxqa"], none: ["DOWNLOADS"] },
  );
  summary.engine.checks.typing_reaches_page = summary.steps.at(-1).ui_check?.result === "pass" || (summary.steps.at(-1).actions.at(-1)?.ok ?? false);
  await step(
    "agent-chromium",
    "Agent automation in the Chromium engine tab (CLI over DevTools, isolated world): stale ref after reload refused, snapshot, fill, click with --expect-text",
    [
      ["agent snapshot/act", () => {
        const list = sessions().list;
        const tab = list.find((entry) => entry.engine === "chromium") ?? (browserId ? { browserId } : null);
        return agentQa("chromium", tab?.browserId ?? null);
      }],
      1500,
    ],
    { any: ["agentqa", "Saved"] },
  );
  summary.engine.checks.agent_automation = summary.agent.chromium?.ok ?? false;
  await step(
    "chromium-tab-switch",
    "Mod+T (terminal tab) hides the engine view; Mod+Shift+[ returns to the Chromium tab",
    [focus, key("Mod+T", { key: "t", mods: ["mod"] }), 3000, ["screenshot hidden", () => ({ ok: screenshot("chromium-hidden-on-terminal-tab").ok })], key("Mod+Shift+[", { key: "[", mods: ["mod", "shift"] }), 3000],
    // agent-chromium navigated this tab to /agent.html, so its page/title read "agentqa" now.
    { any: ["~agentqa", "~ferryxqa", "fixture:"] },
  );
  // Daily browser on Chromium tabs (upload/drag-in, PDF viewer, named profile separation),
  // while the engine is still alive (engine-kill below closes its tabs).
  await dailyChromium(daily);
  await step(
    "engine-kill",
    "SIGKILL the engine; its tabs must close instead of leaving a blank pane",
    [
      ["kill engine", () => {
        const pids = enginePids();
        for (const pid of pids) {
          try {
            process.kill(pid, "SIGKILL");
          } catch {}
        }
        return { ok: pids.length > 0, pids, stderr: pids.length ? "" : "no engine process" };
      }],
      8000,
      ["optional tabs closed via CLI", async () => {
        // Bounded wait for the close, then evidence for a product report: what still runs from
        // the engine install dir (a process holding the engine's stdout keeps Ferryx's reader
        // from seeing the engine's end).
        const deadline = Date.now() + 20000;
        let list = sessions().list;
        while (browserId && list.some((entry) => entry.browserId === browserId) && Date.now() < deadline) {
          await sleep(1000);
          list = sessions().list;
        }
        const gone = !browserId || !list.some((entry) => entry.browserId === browserId);
        const leftover = platform === "win32" ? [] : run("pgrep", ["-af", "browser-engine"]).stdout.split("\n").filter(Boolean).slice(0, 20);
        return { ok: gone, remaining: list.map((entry) => `${entry.browserId}:${entry.engine}`), engine_dir_processes: leftover, stderr: gone ? "" : "engine tab still listed 28s after the kill" };
      }],
    ],
  );
  summary.engine.checks.engine_kill_closes_tabs = summary.steps.at(-1).actions.at(-1)?.ok ?? false;
}

// ---------------------------------------------------------------- extension: install, remove, restart
// uBlock Origin Lite comes from the Chrome Web Store in an engine tab: Ferryx has no other way to
// install an extension (Settings > Browser > Extensions only opens the store). It is removed with
// the trash button of its row in Settings > Browser > Extensions, then the app restarts and the
// row and the profile's extension data must stay gone.
const UBOL_ID = "ddkjiahejlhfcafbddmgiahcphecmpfh";
const UBOL_URL = `https://chromewebstore.google.com/detail/ublock-origin-lite/${UBOL_ID}`;
/** uBlock Origin Lite in the engine's default profile data: its Extensions/<id> dir and its
 * extensions.settings entry in Preferences / Secure Preferences. `prefs` counts only an entry
 * that describes an install (a manifest, path or state): after an uninstall Chromium leaves an
 * empty `{}` husk under the id (run 41670774160, all 3 OSes), reported as `prefs_husk`. */
function ubolOnDisk() {
  const unified = join(dirs.data, "browser-profiles", "default", "chromium");
  const root = existsSync(unified) ? unified : join(dirs.data, "browser-cef", "default");
  const result = { dir: false, prefs: false, prefs_husk: false, prefs_read: [] };
  for (const profile of [join(root, "Default"), root]) {
    if (existsSync(join(profile, "Extensions", UBOL_ID))) result.dir = true;
    for (const file of ["Preferences", "Secure Preferences"]) {
      const path = join(profile, file);
      if (!existsSync(path)) continue;
      try {
        const settings = JSON.parse(readFileSync(path, "utf8"))?.extensions?.settings ?? {};
        result.prefs_read.push(`${basename(profile)}/${file}`);
        if (settings[UBOL_ID]) {
          const entry = settings[UBOL_ID];
          const installed = Boolean(entry.manifest) || entry.path != null || entry.state != null;
          if (installed) result.prefs = true;
          else result.prefs_husk = true;
          // What the entry is (a live install, or a leftover such as an uninstall husk):
          // its top-level keys and the fields Chrome uses for state.
          result.prefs_entry ??= {};
          result.prefs_entry[`${basename(profile)}/${file}`] = {
            keys: Object.keys(entry).sort().slice(0, 40),
            state: entry.state ?? null,
            location: entry.location ?? null,
            path: entry.path ?? null,
            disable_reasons: entry.disable_reasons ?? null,
            has_manifest: Boolean(entry.manifest),
          };
        }
      } catch {}
    }
  }
  return result;
}
/** OCR words of the extension's row label ("uBlock Origin Lite"). */
const ubolWords = (words) => (words ?? []).filter((word) => /^u?b[li1|]ock$/i.test(word.text.replace(/[^a-z0-9|]/gi, "")));
/** Settings > Browser > Extensions on screen: opens Settings, the Browser nav, scrolls to the group. */
const openExtensionsGroup = [
  closeStrayDialogs,
  focus,
  chromeFocus,
  ["open Settings", openSettings],
  dismissStoreToast,
  ["click nav Browser", () => clickNav("Browser")],
  2000,
  ["scroll to Extensions", () => scrollSettingsTo("Extensions")],
  3000,
];
if (engineZip && summary.engine.checks.installed_from_settings) {
  const record = {
    extension: "uBlock Origin Lite",
    id: UBOL_ID,
    install_path: "Chrome Web Store page in a Chromium engine tab ('Add to Chrome', then Chrome's 'Add extension' dialog)",
    checks: Object.fromEntries(["installed_from_web_store", "listed_in_settings", "removed_from_settings", "removed_from_profile", "stays_removed_after_restart"].map((name) => [name, false])),
  };
  summary.extension = record;
  let storeTab = null;
  let installButton = null;
  let confirmPrompt = null;
  let confirmed = false;
  let cliRemove = null;
  await step(
    "extension-store-open",
    "Mod+Shift+B opens a Chromium tab; the CLI navigates it to uBlock Origin Lite's Chrome Web Store page",
    [
      focus,
      chromeFocus,
      key("Mod+Shift+B", { key: "b", mods: ["mod", "shift"] }),
      ["navigate to the store page (CLI)", async () => {
        const findTab = async (ms) => {
          const deadline = Date.now() + ms;
          while (Date.now() < deadline && !storeTab) {
            storeTab = sessions().list.find((entry) => entry.engine === "chromium") ?? null;
            if (!storeTab) await sleep(1000);
          }
        };
        await findTab(15000);
        // Mod+Shift+B can miss the app (macOS run 41801115761: a native open panel had focus).
        // `ferryx browser tab new` has no engine option, but with the engine installed every
        // new tab that is not a popup opens on Chromium (create_browser_session, engine_dir).
        let via = "Mod+Shift+B";
        if (!storeTab) {
          via = "ferryx browser tab new";
          const before = new Set(sessions().list.map((entry) => entry.browserId));
          const opened = await cliAsync("tab", "new", "--url", UBOL_URL);
          await findTab(15000);
          if (!storeTab) {
            const added = sessions().list.filter((entry) => !before.has(entry.browserId));
            return { ok: false, via, cli: opened.ok ? "ok" : opened.stderr, new_tabs: added.map((entry) => `${entry.browserId}:${entry.engine}`), stderr: "no chromium tab listed" };
          }
          return { ok: true, via, browser_id: storeTab.browserId };
        }
        const navigated = await cliAsync("navigate", "--browser-id", storeTab.browserId, "--url", UBOL_URL);
        return { ok: navigated.ok, via, browser_id: storeTab.browserId, stderr: navigated.stderr };
      }],
      waitForText(["Chrome"], 45000),
    ],
    { any: ["Chrome", "uBlock"] },
  );
  // Page scripts for the store install. They run in the real page through the CLI; only what is
  // measured there (rects, hit tests) and the OCR-friendly colours change in the page - every
  // click on the install button itself is still the host's own OS input.
  //
  // The store answers a non-Chrome Chromium in two shapes: a "Switch to Chrome?" dialog with
  // "No thanks", and an inline banner reading "Switch to Chrome to install extensions and
  // themes". macOS run 45014020714 showed the banner while this dismissal looked only for the
  // dialog's "No thanks" and recorded `absent`, so both shapes are detected and the variant is
  // recorded.
  const dismissScript =
    "(() => {" +
    " const textOf = (el) => (el.textContent || '').replace(/\\s+/g, ' ').trim();" +
    " const shown = (el) => Boolean(el) && el.getBoundingClientRect().height > 0;" +
    " const body = (document.body && document.body.innerText) || '';" +
    " const noThanks = [...document.querySelectorAll('button,a,[role=button],span')].filter((el) => textOf(el) === 'No thanks' && shown(el)).pop();" +
    " const dialog = Boolean(noThanks) || /Google recommends using Chrome/.test(body);" +
    // Only a banner-sized element whose text starts with the sentence: the whole page also
    // contains it, further down, and a control found there would not be the banner's own.
    " const banners = [...document.querySelectorAll('div,section,aside')].filter((el) => { const t = textOf(el); const r = el.getBoundingClientRect(); return t.startsWith('Switch to Chrome to install extensions and themes') && t.length < 120 && r.height > 0 && r.height < 200; });" +
    " const banner = banners.length ? banners[banners.length - 1] : null;" +
    " const control = banner ? [...banner.querySelectorAll('button,[role=button],a')].find((el) => /dismiss|close|no,?\\s*thanks|got it/i.test((el.getAttribute('aria-label') || '') + ' ' + textOf(el))) : null;" +
    " const variant = dialog && banner ? 'both' : dialog ? 'dialog' : banner ? 'banner' : 'none';" +
    " if (noThanks) { noThanks.click(); return JSON.stringify({variant, dismissed: true, via: 'No thanks'}); }" +
    " if (shown(control)) { control.click(); return JSON.stringify({variant, dismissed: true, via: 'banner ' + ((control.getAttribute('aria-label') || textOf(control)).slice(0, 40))}); }" +
    " if (banner) return JSON.stringify({variant, dismissed: false, why: 'the inline banner has no dismiss control'});" +
    " if (dialog) return JSON.stringify({variant, dismissed: false, why: 'no shown No thanks button'});" +
    " return JSON.stringify({variant});" +
    "})()";
  // Scroll the install button into view, then measure it where it ended up. The rect alone was
  // not enough (macOS run 45014020714: centre 467,216 inside a 644px viewport, yet the screenshot
  // showed a blank page), so the same script also reports whether elementFromPoint at the measured
  // centre hits the button and, when it does not, which element is on top there.
  const measureScript =
    "(() => {" +
    " const b = [...document.querySelectorAll('button')].find((el) => /Add to Chrome/i.test(el.textContent || ''));" +
    " if (!b) return JSON.stringify({found: false});" +
    " b.style.setProperty('background', '#ffffff', 'important');" +
    " b.style.setProperty('color', '#000000', 'important');" +
    " b.querySelectorAll('*').forEach((el) => el.style.setProperty('color', '#000000', 'important'));" +
    " const rect = () => b.getBoundingClientRect();" +
    " const before = rect();" +
    " const vw = innerWidth, vh = innerHeight;" +
    " const inside = (r) => r.width > 0 && r.height > 0 && r.left >= 0 && r.top >= 0 && r.right <= vw && r.bottom <= vh;" +
    " b.scrollIntoView({block: 'center', inline: 'center'});" +
    " let after = rect();" +
    // scrollIntoView moves scroll containers of the document, not an ancestor's own scrollbar.
    " for (let p = b.parentElement; p && p !== document.documentElement; p = p.parentElement) {" +
    "   const style = getComputedStyle(p);" +
    "   if (!/(auto|scroll)/.test(style.overflowX + style.overflowY)) continue;" +
    "   p.scrollLeft += Math.round(after.left + after.width / 2 - p.clientWidth / 2);" +
    "   p.scrollTop += Math.round(after.top + after.height / 2 - p.clientHeight / 2);" +
    "   after = rect();" +
    " }" +
    " if (!inside(after)) { window.scrollBy({top: after.top + after.height / 2 - vh / 2, left: after.left + after.width / 2 - vw / 2, behavior: 'auto'}); after = rect(); }" +
    " const x = Math.round(after.left + after.width / 2), y = Math.round(after.top + after.height / 2);" +
    " const top = inside(after) ? document.elementFromPoint(x, y) : null;" +
    " const hit = Boolean(top) && (top === b || b.contains(top) || top.contains(b));" +
    " const anchors = [];" +
    " for (const text of ['Share', 'Featured', 'Overview', 'Extension', 'Privacy & Security', 'uBlock Origin Lite']) {" +
    "   const el = [...document.querySelectorAll('a,button,span,div,h1,h2,h3,p')].find((e) => (e.textContent || '').trim() === text && e.children.length === 0);" +
    "   if (!el) continue; const r = el.getBoundingClientRect();" +
    "   if (r.width > 0 && r.height > 0 && r.left >= 0 && r.top >= 0 && r.right <= vw && r.bottom <= vh) anchors.push({text, x: Math.round(r.left + r.width / 2), y: Math.round(r.top + r.height / 2), w: Math.round(r.width), h: Math.round(r.height)});" +
    " }" +
    " const share = anchors.find((a) => a.text === 'Share') || null;" +
    " const onTop = top ? ((top.tagName || '') + ' ' + (top.textContent || '').replace(/\\s+/g, ' ').trim().slice(0, 40)) : null;" +
    " return JSON.stringify({found: true, x, y, w: Math.round(after.width), h: Math.round(after.height), disabled: b.disabled, text: (b.textContent || '').trim(), before: {x: Math.round(before.left + before.width / 2), y: Math.round(before.top + before.height / 2)}, share: share ? {x: share.x, y: share.y} : null, anchors, dpr: devicePixelRatio, vw, vh, in_view: inside(after), hit_test: hit, on_top: onTop});" +
    "})()";
  /** The parsed JSON payload of a CLI eval, which may arrive quoted as a JSON string. */
  const evalJson = (result) => {
    if (!result?.ok) return null;
    try {
      let parsed = JSON.parse(result.stdout);
      if (typeof parsed === "string") parsed = JSON.parse(parsed);
      return parsed ?? null;
    } catch {
      return null;
    }
  };
  const storeEval = (script) => (storeTab ? cliAsync("eval", "--browser-id", storeTab.browserId, "--script", script) : { ok: false, stderr: "no store tab" });
  /**
   * Where the install button is on screen when OCR cannot read its label: its page rect moved by
   * the offset between page CSS pixels and screenshot pixels, measured from page texts that OCR
   * did read. Two different anchor texts must agree on that offset before a click is aimed, so a
   * stray instance of one label (a tab title, a breadcrumb) cannot move the pointer.
   */
  const anchoredPoint = (words, button) => {
    if (!button?.anchors?.length) return null;
    const scale = button.dpr || 1;
    const found = new Map();
    for (const anchor of button.anchors) {
      const word = words.find((entry) => norm(entry.text) === norm(anchor.text));
      if (!word) continue;
      found.set(anchor.text, { x: word.left + word.width / 2 - anchor.x * scale, y: word.top + word.height / 2 - anchor.y * scale });
    }
    const origins = [...found.entries()];
    if (origins.length < 2) return null;
    const agreeing = origins.filter(([, a]) => origins.filter(([, b]) => Math.abs(a.x - b.x) <= 12 && Math.abs(a.y - b.y) <= 12).length >= 2);
    if (!agreeing.length) return null;
    const mid = (values) => [...values].sort((a, b) => a - b)[Math.floor(values.length / 2)];
    const origin = { x: mid(agreeing.map(([, a]) => a.x)), y: mid(agreeing.map(([, a]) => a.y)) };
    return { at: [Math.round(origin.x + button.x * scale), Math.round(origin.y + button.y * scale)], anchors: agreeing.map(([text]) => text) };
  };
  /** Focus the install button in the page, then press Enter with the host's own keyboard. */
  const activateAddToChrome = async () => {
    const script = "(() => { const b = [...document.querySelectorAll('button')].find((el) => /Add to Chrome/i.test(el.textContent || '')); if (!b) return JSON.stringify({focused: false, why: 'no button'}); b.focus(); const a = document.activeElement; return JSON.stringify({focused: Boolean(a) && (a === b || b.contains(a)), disabled: b.disabled, text: (b.textContent || '').trim()}); })()";
    const result = await storeEval(script);
    const focused = evalJson(result);
    if (!focused?.focused) return { ok: false, stderr: `the install button did not take focus (${result?.stdout?.slice(0, 120) || result?.stderr || "no result"})` };
    host.focus();
    await sleep(400);
    const pressed = host.key({ key: "Enter" });
    await sleep(1200);
    return { ok: pressed.ok, via: "keyboard after CLI focus", focused, stderr: pressed.ok ? "" : pressed.stderr };
  };
  /**
   * The store draws its "Switch to Chrome?" callout inside a cross-origin iframe on some runs
   * (macOS run 45049171770, screenshot 63: elementFromPoint over "Add to Chrome" hit "IFRAME ").
   * A CLI eval in the top document cannot reach that iframe's "No thanks" button, but the button
   * is plain blue text on white, so OCR reads it there and the host clicks it with real input.
   */
  // OCR splits the label on the space it reads, so the phrase hit is preferred and the single word
  // (norm() drops the space) is the fallback.
  const noThanksHit = (words) => findPhrase(words, "No thanks")[0] ?? findWord(words, "No thanks");
  /**
   * Locate "No thanks" on one screenshot. `--psm 11` (the default everywhere else, sparse text)
   * never yields this label, so the line mode then the block mode are tried first on the very same
   * image and sparse mode is only the last resort; the mode that matched is reported back so the
   * post-click read uses the same one.
   */
  const readNoThanks = (shot) => {
    for (const psm of [6, 3, 11]) {
      const hit = noThanksHit(ocr(shot, { psm }) ?? []);
      if (hit) return { hit, psm };
    }
    return { hit: null, psm: null };
  };
  const dismissNoThanksByOcr = async ({ attempts = 3 } = {}) => {
    let clickedAt = null;
    for (let attempt = 1; attempt <= attempts; attempt += 1) {
      const found = readNoThanks(probeShot());
      if (found.hit) {
        const clicked = host.click(found.hit.x, found.hit.y);
        clickedAt = [found.hit.x, found.hit.y];
        if (!clicked.ok) return { dismissed: false, verified: false, via: "ocr No thanks (iframe)", at: clickedAt, psm: found.psm, attempt, stderr: clicked.stderr ?? "the click failed" };
        await sleep(800);
        // A click that landed is not a dismissal: the callout can stay up over the iframe (run
        // 45058174460 recorded hit_test:false, on_top:"IFRAME " after the click). Only a frame the
        // same mode no longer reads the label on counts as dismissed.
        const after = ocr(probeShot(), { psm: found.psm });
        if (after === null) return { dismissed: false, verified: false, unreadable: true, via: "ocr No thanks (iframe)", at: clickedAt, psm: found.psm, attempt, stderr: "the frame after the click could not be read, so the dismissal is unconfirmed" };
        if (!noThanksHit(after)) return { dismissed: true, verified: true, via: "ocr No thanks (iframe)", at: clickedAt, psm: found.psm, attempt, stderr: "" };
      }
      if (attempt < attempts) await sleep(800);
    }
    return {
      dismissed: false,
      verified: false,
      via: clickedAt ? "ocr No thanks (iframe)" : "none",
      ...(clickedAt ? { at: clickedAt, still_visible: true } : {}),
      attempt: attempts,
      stderr: clickedAt ? "'No thanks' is still on screen after the click" : "OCR read no 'No thanks'",
    };
  };
  /** The measure script's report that an iframe, not the button, is at the button's centre. */
  const overlaidByIframe = (button) => Boolean(button) && button.hit_test === false && /^IFRAME/i.test(button.on_top ?? "");
  await step(
    "extension-store-install",
    "Click 'Add to Chrome', then 'Add extension' in Chrome's dialog; wait until the extension is in the profile",
    [
      // The store shows "Switch to Chrome?" to every Chromium that is not Google Chrome, either as
      // a dialog or as an inline banner. It can cover the install button, so it is answered in the
      // page before the click; both shapes are detected and the variant is recorded.
      ["dismiss the 'Switch to Chrome' prompt (CLI eval)", async () => {
        const result = await storeEval(dismissScript);
        const parsed = evalJson(result);
        record.switch_to_chrome = parsed ?? { variant: null, dismissed: false, why: result?.stderr || "the eval returned no JSON" };
        // The callout can sit in a cross-origin iframe, where the page script sees neither it nor
        // its "No thanks" (variant banner/none, dismissed false). OCR sees the button, so it is
        // clicked with the host's own mouse before anything below tries to click through it.
        let ocrDismiss = null;
        if (record.switch_to_chrome.dismissed !== true) {
          ocrDismiss = await dismissNoThanksByOcr();
          record.switch_to_chrome = ocrDismiss.dismissed
            ? { ...record.switch_to_chrome, dismissed: true, via: ocrDismiss.via, ocr_at: ocrDismiss.at }
            : { ...record.switch_to_chrome, ocr: ocrDismiss.stderr };
        }
        record.switch_to_chrome_prompt = record.switch_to_chrome.variant ? `${record.switch_to_chrome.variant}${record.switch_to_chrome.dismissed ? " dismissed" : ""}` : null;
        // A dialog left in place would swallow the click below: that is a real failure. The inline
        // banner does not cover the button, so a banner without a dismiss control is reported only.
        const blocked = parsed?.variant === "dialog" || parsed?.variant === "both" ? !record.switch_to_chrome.dismissed : false;
        const ok = (Boolean(parsed) || Boolean(ocrDismiss?.dismissed)) && !blocked;
        return { ok, prompt: record.switch_to_chrome_prompt, ...(parsed ?? {}), ...(ocrDismiss ? { ocr: ocrDismiss } : {}), stderr: blocked ? parsed.why : result?.ok || ocrDismiss?.dismissed ? "" : result?.stderr ?? ocrDismiss?.stderr };
      }],
      1500,
      // The store page is wider than the pane: the button is scrolled into view and given
      // dark-on-white colours so OCR reads its label (white on blue it reads nothing); the click
      // on it is still real OS input. The rect is recomputed after the scroll, and a second pass
      // after a short pause confirms where the page settled.
      ["scroll the install button into view (CLI eval)", async () => {
        const passes = [];
        const deadline = Date.now() + 30000;
        do {
          const measured = evalJson(await storeEval(measureScript));
          if (measured && measured.found === false) {
            await sleep(2000);
            continue;
          }
          if (measured) {
            installButton = measured;
            passes.push({ in_view: measured.in_view, hit_test: measured.hit_test, at: [measured.x, measured.y], on_top: measured.on_top, vw: measured.vw, vh: measured.vh });
            // Two passes: the second re-measures after the page has painted the scroll.
            if (passes.length >= 2) break;
            await sleep(800);
            continue;
          }
          await sleep(2000);
        } while (Date.now() < deadline);
        // The prompt can also arrive (or stay) after the dismissal above, still covering the
        // button: an iframe on top of the button's centre is answered once more, then re-measured.
        if (overlaidByIframe(installButton)) {
          const ocrDismiss = await dismissNoThanksByOcr({ attempts: 2 });
          record.install_iframe_dismiss = ocrDismiss;
          const remeasured = ocrDismiss.dismissed ? evalJson(await storeEval(measureScript)) : null;
          if (remeasured?.found) {
            installButton = remeasured;
            passes.push({ after: ocrDismiss.via, in_view: remeasured.in_view, hit_test: remeasured.hit_test, at: [remeasured.x, remeasured.y], on_top: remeasured.on_top, vw: remeasured.vw, vh: remeasured.vh });
          }
        }
        record.install_scroll = { attempts: passes.length, passes, button: installButton };
        if (!installButton) {
          record.error = "the store page offers no 'Add to Chrome' button";
          return { ok: false, stderr: "no 'Add to Chrome' button in the page", passes };
        }
        // Not being in view is evidence for the click step, not a verdict here: the click has
        // fallbacks (anchored rect, focus + Enter) that do not need the label on screen.
        return { ok: true, button: installButton, passes };
      }],
      1500,
      ["click Add to Chrome", async () => {
        const ocrDeadline = Date.now() + 8000;
        do {
          const words = ocr(probeShot()) ?? [];
          const hit = findPhrase(words, "Add to Chrome")[0];
          if (hit) {
            const clicked = host.click(hit.x, hit.y);
            record.install_click = { via: "ocr", at: [hit.x, hit.y], ok: clicked.ok };
            if (clicked.ok) return { ...clicked, at: [hit.x, hit.y], via: "ocr" };
          }
          await sleep(1500);
        } while (Date.now() < ocrDeadline);
        // The label is white on blue and OCR can miss it entirely: aim at the button's page rect
        // through page text OCR did read (the old fallback used the "Share" link alone, which is
        // off screen on a narrow pane).
        const words = ocr(probeShot()) ?? [];
        const point = anchoredPoint(words, installButton);
        if (point) {
          const clicked = host.click(...point.at);
          record.install_click = { via: `page rect anchored on ${point.anchors.join(", ")}`, at: point.at, ok: clicked.ok };
          if (clicked.ok) return { ...clicked, at: point.at, via: "page rect anchored on page text", anchors: point.anchors };
        }
        // Last: focus the button in the page and press Enter, which activates it under an overlay
        // too. Still the host's input, and it names the button it hit in the record.
        const keyboard = await activateAddToChrome();
        record.install_click = { via: keyboard.via ?? "none", ok: keyboard.ok, focused: keyboard.focused ?? null };
        if (keyboard.ok) return keyboard;
        record.error ??= `'Add to Chrome' could not be clicked (page rect ${JSON.stringify(installButton)}, keyboard: ${keyboard.stderr})`;
        return { ok: false, stderr: "'Add to Chrome' not visible", keyboard: keyboard.stderr };
      }],
      ["click Add extension", async () => {
        const deadline = Date.now() + 30000;
        do {
          await sleep(1500);
          const words = ocr(probeShot()) ?? [];
          const hit = findPhrase(words, "Add extension").at(-1);
          if (hit) return { ...host.click(hit.x, hit.y), at: [hit.x, hit.y] };
        } while (Date.now() < deadline);
        const text = storeTab ? await cliAsync("eval", "--browser-id", storeTab.browserId, "--script", "(document.body && document.body.innerText || '').slice(0, 600)") : null;
        record.error ??= "Chrome's 'Add extension' dialog did not appear after clicking 'Add to Chrome'";
        record.page_after_click = text?.stdout ?? null;
        return { ok: false, stderr: "Chrome's 'Add extension' button not visible" };
      }],
      ["wait for the extension in the profile", async () => {
        const deadline = Date.now() + 120000;
        let disk = ubolOnDisk();
        while (!disk.dir && Date.now() < deadline) {
          await sleep(2000);
          disk = ubolOnDisk();
        }
        if (!disk.dir) record.error ??= `no Extensions/${UBOL_ID} in the engine profile after 120s`;
        return { ok: disk.dir, disk, stderr: disk.dir ? "" : `no Extensions/${UBOL_ID} in the engine profile after 120s` };
      }],
      // Chrome commits Preferences on a 10s timer; the Settings list reads them when no engine runs.
      12000,
      // After "Add extension" Chromium focuses a New Tab (macOS runs 41846200603 and 41949155327,
      // screenshot 63 and probes 289-292), so neither Chrome's "added" bubble nor the store page
      // was on screen and this ui_check failed on every run. The store tab is brought back and its
      // install button, which reads "Remove from Chrome" only once the extension is installed, is
      // given OCR-readable colours like "Add to Chrome" above; the ui_check reads it on screen.
      ["show the store tab's 'Remove from Chrome' button (CLI tab switch + eval)", async () => {
        if (!storeTab) return { ok: false, stderr: "no store tab" };
        const switched = cli("tab", "switch", "--browser-id", storeTab.browserId);
        const script = "(() => { const b = [...document.querySelectorAll('button')].find((e) => /Remove from Chrome/i.test(e.textContent || '')); if (!b) return 'none'; b.scrollIntoView({block: 'center', inline: 'center'}); b.style.setProperty('background', '#ffffff', 'important'); b.style.setProperty('color', '#000000', 'important'); b.querySelectorAll('*').forEach((e) => e.style.setProperty('color', '#000000', 'important')); return b.textContent.trim(); })()";
        const deadline = Date.now() + 30000;
        let result = null;
        do {
          result = await cliAsync("eval", "--browser-id", storeTab.browserId, "--script", script);
          if (result.ok && !result.stdout.includes("none")) return { ok: true, switched: switched.ok, button: result.stdout.replace(/"/g, "") };
          await sleep(2000);
        } while (Date.now() < deadline);
        return { ok: false, switched: switched.ok, stderr: `store page shows no 'Remove from Chrome' button (${result?.stdout ?? result?.stderr ?? "no result"})` };
      }],
      waitForText(["Remove"], 15000),
    ],
    // "uBlock" is in the store tab's title before any install, so it no longer counts here.
    { any: ["added", "Remove"] },
    // The profile wait alone is up to 120 s, after the store page and Chrome's dialog.
    { capMs: 360000 },
  );
  record.checks.installed_from_web_store = summary.steps.at(-1).actions.at(-1)?.ok ?? false;
  await step("extension-store-tab-closed", "Close the store tab (CLI) so its page cannot show through Settings", [
    ["close the store tab", () => (storeTab ? cli("close", "--browser-id", storeTab.browserId) : { ok: false, stderr: "no store tab" })],
    2000,
  ]);
  let row = null;
  await step(
    "extension-listed",
    "Settings > Browser > Extensions lists uBlock Origin Lite",
    [
      ...openExtensionsGroup,
      ["find the uBlock Origin Lite row", async () => {
        const deadline = Date.now() + 30000;
        do {
          const path = probeShot();
          const label = ubolWords(ocr(path))[0];
          if (label) {
            const word = { ...label, x: label.left + Math.round(label.width / 2), y: label.top + Math.round(label.height / 2), right: label.left + label.width };
            // The name is the row's first line; the switch is centred on the whole (3-line) row,
            // about 17px lower, so the probe looks further down than for single-line rows.
            row = { label: word, knob: findRowSwitch(path, word, { below: 32 }), icons: findRowIcons(path, word) };
            return { ok: true, label_at: [word.x, word.y], switch: row.knob, icons: row.icons };
          }
          await sleep(2000);
        } while (Date.now() < deadline);
        return { ok: false, stderr: "no uBlock row in the Extensions group" };
      }],
    ],
    { any: ["uBlock", "Origin"] },
  );
  record.checks.listed_in_settings = Boolean(row);
  await step(
    "extension-remove",
    "Click the row's trash button (left of its switch), confirm with Remove, then Remove in Chrome's own dialog; the row disappears",
    [
      ["click the trash button", async () => {
        // The row ends in pin, trash and the switch: the trash is the control left of the switch.
        // The controls are centred on the row, about 17px below its first-line name.
        const candidates = [];
        if (row?.icons?.length >= 2) candidates.push([row.icons.at(-2).x, row.label.y + 17]);
        if (row?.knob) {
          // Fallback: switch w-9 (36px), gap-1.5, trash size-6: 18px left of the switch's edge.
          const scale = row.knob.width / 34;
          const switchLeft = row.knob.x - row.knob.width / 2;
          for (const offset of [18, 22, 14]) candidates.push([Math.round(switchLeft - offset * scale), row.knob.y]);
        }
        if (!candidates.length) return { ok: false, stderr: "row controls not located" };
        for (const at of candidates) {
          host.click(...at);
          await sleep(1200);
          const words = ocr(probeShot()) ?? [];
          const prompt = findPhrase(words, "Chrome may ask")[0] ?? findPhrase(words, "once more")[0];
          if (prompt) {
            confirmPrompt = prompt;
            return { ok: true, at, tried: candidates.indexOf(at) + 1 };
          }
        }
        return { ok: false, stderr: "the remove confirmation did not appear" };
      }],
      // The confirmation's Remove is white text on the destructive red: OCR does not read it
      // (runs 41635903718 and 41642552143 clicked off it), so it is the red button on the
      // prompt's line, right of the prompt. Only that one: the Chromium Engine group's own
      // "Remove" uninstalls the engine.
      ["click Remove (Ferryx confirmation)", async () => {
        if (!confirmPrompt) return { ok: false, stderr: "no row confirmation open" };
        // The trash button's tooltip ("Remove uBlock Origin Lite") covers the red button while
        // the pointer stays on the trash (run 41658910729 Linux probe-072): move onto the prompt.
        host.mouseMove(confirmPrompt.x, confirmPrompt.y);
        await sleep(800);
        const path = probeShot();
        const button = findRedButton(path, confirmPrompt);
        if (!button) return { ok: false, probe: basename(path), stderr: "no red Remove button on the confirmation line" };
        const at = [button.x, button.y];
        const clicked = host.click(...at);
        await sleep(1500);
        // The confirmation closes when its Remove is clicked (the row's change starts).
        const after = ocr(probeShot()) ?? [];
        confirmed = !(findPhrase(after, "Chrome may ask").length || findPhrase(after, "once more").length);
        return { ...clicked, ok: clicked.ok && confirmed, at, button, stderr: confirmed ? "" : "the confirmation stayed open after clicking its Remove" };
      }],
      // The product path from here: Ferryx asks the engine to uninstall and Chrome shows its own
      // dialog. When the click above did not get there, `ferryx browser extensions remove` runs
      // the same engine call (the CLI's admitted path), and Chrome's dialog is answered below.
      ["optional CLI fallback (ferryx browser extensions remove)", () => {
        if (confirmed) return { ok: true, skipped: "the Settings row started the removal" };
        cliRemove = cliAsyncWithin(150000, "extensions", "remove", UBOL_ID);
        record.removed_via = "cli";
        return { ok: true, started: true };
      }],
      ["click Remove in Chrome's dialog", async () => {
        if (confirmed) record.removed_via = "settings-row";
        // Chrome's uninstall dialog: 'Remove "uBlock Origin Lite"?' over Cancel and Remove, with
        // Remove right of Cancel on one line. Ferryx's own rows have Remove buttons too (the
        // engine's, the confirmation's Remove left of its Cancel), so only that pair counts.
        const deadline = Date.now() + 30000;
        do {
          await sleep(1500);
          const path = probeShot();
          const words = ocr(path) ?? [];
          const cancels = words.filter((word) => word.text === "Cancel");
          const hit = words.find((word) => word.text === "Remove"
            && cancels.some((cancel) => Math.abs(cancel.top - word.top) <= 12 && word.left > cancel.left && word.left - (cancel.left + cancel.width) < 120));
          if (hit) {
            const at = [hit.left + Math.round(hit.width / 2), hit.top + Math.round(hit.height / 2)];
            return { ...host.click(...at), at, via: "ocr" };
          }
          // White on blue, OCR reads the label partly or not at all (run 41653314878 probe-095):
          // the filled blue button on a Cancel's line, right of it.
          for (const cancel of cancels) {
            const anchor = { x: cancel.left, y: cancel.top + Math.round(cancel.height / 2), right: cancel.left + cancel.width };
            const button = findRedButton(path, anchor, isChromeBlue);
            if (button && button.x - anchor.right < 160) {
              const at = [button.x, button.y];
              return { ...host.click(...at), at, via: "blue button right of Cancel", button };
            }
          }
          // The dialog's title: a "Remove" with a quoted uBlock right after it on its line.
          const title = words.find((word) => word.text === "Remove"
            && words.some((next) => /^["“”']/.test(next.text) && ubolWords([next]).length
              && Math.abs(next.top - word.top) <= 8 && next.left > word.left && next.left - (word.left + word.width) < 30));
          if (title) {
            const button = findChromeDialogRemove(path, title);
            if (button) {
              const at = [button.x, button.y];
              return { ...host.click(...at), at, via: "blue button below the dialog title", button };
            }
          }
          if (!ubolOnDisk().prefs && !ubolWords(words).length) return { ok: true, skipped: "already removed, no Chrome dialog" };
        } while (Date.now() < deadline);
        return { ok: false, stderr: "Chrome's Remove dialog not visible" };
      }],
      ["optional CLI fallback answered", async () => {
        if (!cliRemove) return { ok: true, skipped: "no CLI fallback" };
        const result = await cliRemove;
        let listing = null;
        try {
          listing = JSON.parse(result.stdout);
        } catch {}
        record.cli_remove = { ok: result.ok, status: result.status, still_listed: listing ? listing.extensions?.some((entry) => entry.id === UBOL_ID) : null, stderr: result.stderr.slice(0, 400) };
        return { ok: result.ok, ...record.cli_remove };
      }],
      ["wait for the row to disappear", async () => {
        const deadline = Date.now() + 60000;
        let words = [];
        do {
          await sleep(2000);
          words = ocr(probeShot()) ?? [];
          if (!ubolWords(words).length && findSettingsHeading(words, "Extensions").heading) return { ok: true };
        } while (Date.now() < deadline);
        return { ok: false, stderr: "uBlock row still listed (or the Extensions group is off screen)", seen: ubolWords(words).map((word) => word.text) };
      }],
    ],
    { none: ["uBlock"] },
    // The CLI remove fallback waits up to 150 s on Chrome's dialog.
    { capMs: 360000 },
  );
  // Removal checks only count once the extension was really installed: without it the row and
  // the profile data are absent anyway.
  const installed = record.checks.installed_from_web_store;
  record.checks.removed_from_settings = installed && (summary.steps.at(-1).actions.at(-1)?.ok ?? false);
  // Which product path removed it: the Settings row (real clicks) or the CLI's extensions
  // remove (the same engine call); either way Chrome's own dialog was answered by a click.
  record.removed_via ??= null;
  // Chrome commits Preferences on a 10s timer.
  await sleep(15000);
  record.disk_after_remove = ubolOnDisk();
  record.checks.removed_from_profile = installed && !record.disk_after_remove.prefs && !record.disk_after_remove.dir;
  await step("extension-settings-closed", "Escape closes Settings", [focus, key("Escape", { key: "Escape" }), 1500]);

  // Restart: stop only the app process, so its engine sees stdin close and quits by itself
  // (as when the user quits Ferryx), then launch the same binary on the same data dirs.
  await step("extension-restart", "Quit the app (its engine follows), launch it again on the same data", [
    ["stop the app", async () => {
      const old = app;
      app = null;
      const exited = new Promise((done) => old.once("exit", done));
      if (platform === "win32") run("taskkill", ["/PID", String(old.pid), "/F"]);
      else old.kill("SIGTERM");
      const stopped = await Promise.race([exited.then(() => true), sleep(20000).then(() => false)]);
      const deadline = Date.now() + 30000;
      while (enginePids().length && Date.now() < deadline) await sleep(1000);
      const leftover = enginePids();
      for (const pid of leftover) {
        try {
          process.kill(pid, "SIGKILL");
        } catch {}
      }
      return { ok: stopped, engine_left_running: leftover, stderr: stopped ? "" : "the app did not exit within 20s" };
    }],
    ["launch again", async () => {
      app = launchApp("app-restart.log");
      record.restart_window = await waitForWindow();
      return { ok: record.restart_window.found, pid: app.pid, stderr: record.restart_window.found ? "" : "no window after the restart" };
    }],
    ["optional dismiss onboarding", () => clickText("Skip", { timeout: 4000 })],
  ]);
  // A skipped or abandoned restart step has no actions: that is not a restart.
  const restartActions = summary.steps.at(-1).actions.slice(0, 2);
  record.restarted = restartActions.length === 2 && restartActions.every((action) => action.ok);
  await step(
    "extension-after-restart",
    "After the restart, Settings > Browser > Extensions still has no uBlock Origin Lite row",
    [
      ...openExtensionsGroup,
      ["the group is shown without the uBlock row", async () => {
        let words = [];
        for (let attempt = 0; attempt < 5; attempt += 1) {
          words = ocr(probeShot()) ?? [];
          if (findSettingsHeading(words, "Extensions").heading && findPhrase(words, "Open Chrome Web Store").length) break;
          await sleep(2000);
        }
        const heading = Boolean(findSettingsHeading(words, "Extensions").heading);
        const listed = ubolWords(words).length > 0;
        return { ok: heading && !listed, heading, listed, empty_message: findPhrase(words, "No extensions installed").length > 0, stderr: !heading ? "Extensions group not on screen" : listed ? "uBlock row is back" : "" };
      }],
    ],
    { any: ["Extensions"], none: ["uBlock"] },
  );
  record.disk_after_restart = ubolOnDisk();
  // Second, independent signal: the product's own listing (`ferryx browser extensions list`,
  // the running engine's answer, else the profile files) must not name the id.
  const listed = await cliAsync("extensions", "list");
  let listing = null;
  try {
    listing = JSON.parse(listed.stdout);
  } catch {}
  const ids = Array.isArray(listing?.extensions) ? listing.extensions.map((entry) => entry.id) : null;
  record.cli_list_after_restart = {
    ok: listed.ok && ids !== null,
    status: listed.status,
    engine_running: listing?.engineRunning ?? null,
    ids,
    listed: ids ? ids.includes(UBOL_ID) : null,
    stderr: listed.stderr.slice(0, 400),
  };
  record.removal_signals_after_restart = {
    profile_files: !record.disk_after_restart.dir && !record.disk_after_restart.prefs,
    cli_list: record.cli_list_after_restart.ok && record.cli_list_after_restart.listed === false,
  };
  record.checks.stays_removed_after_restart = installed
    && record.restarted
    && (summary.steps.at(-1).actions.at(-1)?.ok ?? false)
    && record.removal_signals_after_restart.profile_files
    && record.removal_signals_after_restart.cli_list;
  await step("extension-settings-closed-after-restart", "Escape closes Settings", [focus, key("Escape", { key: "Escape" }), 1500]);
  writeSummary();
}

// ---------------------------------------------------------------- teardown
await teardown();

/** Totals, stop the app, its engine and the fixture server, print the verdict, exit 0. */
async function teardown() {
  summary.finished_at = new Date().toISOString();
  summary.totals = summary.steps.reduce((counts, entry) => ({ ...counts, [entry.outcome]: (counts[entry.outcome] ?? 0) + 1 }), {});
  summary.ui_checks = summary.steps.reduce((counts, entry) => (entry.ui_check ? { ...counts, [entry.ui_check.result]: (counts[entry.ui_check.result] ?? 0) + 1 } : counts), {});
  writeSummary();
  if (app && !summary.app_exit) {
    if (platform === "win32") run("taskkill", ["/PID", String(app.pid), "/T", "/F"]);
    else {
      try {
        process.kill(-app.pid, "SIGTERM");
      } catch {}
    }
  }
  // A cold start (G10 closed) is not `app`: stop each adopted pid by exact pid, and only while it
  // still belongs to the QA bundle, so a recycled pid is never signalled.
  for (const pid of adoptedPids) {
    if (platform === "darwin" && !daily.qaGuiPids().includes(pid)) continue;
    try {
      process.kill(pid, "SIGTERM");
    } catch {}
  }
  if (adoptedPids.length) {
    await sleep(4000);
    for (const pid of adoptedPids) {
      if (platform === "darwin" && !daily.qaGuiPids().includes(pid)) continue;
      try {
        process.kill(pid, "SIGKILL");
      } catch {}
    }
  }
  for (const pid of enginePids()) {
    try {
      process.kill(pid, "SIGKILL");
    } catch {}
  }
  // A local engine dir is launched on every OS; do not leave it running for the next step.
  if (scenario === "drag-mask") {
    if (platform === "win32") run("taskkill", ["/F", "/IM", "ferryx_engine.exe"]);
    else run("pkill", ["-f", "ferryx_engine"]);
  }
  await sleep(1500);
  server.stop(true);
  serverB.stop(true);
  writeSummary();
  const dragMask = summary.drag_mask;
  console.log(JSON.stringify({
    scenario,
    totals: summary.totals,
    budget: summary.budget,
    ui_checks: summary.ui_checks,
    engine: summary.engine.checks ?? summary.engine.skipped,
    daily: Object.fromEntries(Object.entries(summary.daily ?? {}).map(([name, record]) => [name, record.checks])),
    agent: Object.fromEntries(Object.entries(summary.agent).map(([engine, record]) => [engine, { ok: record.ok ?? false, checks: record.checks }])),
    // A gap that failed carries the evidence that explains it (which point was clicked, what the
    // dialog answered, where the navigation went). Echo it for failing gaps only, so the CI log
    // answers "why" without the multi-GB artefact. Values are cut to keep the line bounded.
    failed_gap_evidence: Object.fromEntries(
      Object.entries(summary.daily ?? {})
        .filter(([, record]) => Object.values(record.checks ?? {}).includes(false))
        .map(([name, record]) => [
          name,
          JSON.stringify(
            Object.fromEntries(
              Object.entries(record).filter(([key]) => key !== "checks"),
            ),
          ).slice(0, 2000),
        ]),
    ),
    // The ui-audit-windows artefact is 2.3 GB, so a failure there cannot be read from CI output
    // without a full download. Echo what each non-ok step recorded -- its error and the actions
    // that refused input -- so the log alone says why a step did not pass. No check moves.
    failed_steps: summary.steps
      .filter((record) => record.outcome !== "ok")
      .map((record) => ({
        name: record.name,
        outcome: record.outcome,
        ...(record.error ? { error: record.error.slice(0, 500) } : {}),
        failed_actions: (record.actions ?? [])
          .filter((action) => action.ok === false)
          .map((action) => ({ label: action.label, status: action.status, error: String(action.error ?? "").slice(0, 400) })),
      })),
    ...(dragMask
      ? {
          drag_mask: {
            pass: dragMask.pass ?? false,
            chromium: dragMask.chromium ?? null,
            visible_before: dragMask.visible_before ?? null,
            masked_mid_drag: dragMask.masked_mid_drag ?? null,
            restored_after_drop: dragMask.restored_after_drop ?? null,
            green: [dragMask.before?.green, dragMask.mid_drag?.green, dragMask.after?.green],
          },
        }
      : {}),
  }));
  process.exit(0);
}
