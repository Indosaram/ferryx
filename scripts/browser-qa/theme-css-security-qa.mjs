// Linux Chromium integration gate. Run from the repository root with
// node scripts/browser-qa/theme-css-security-qa.mjs. No synthetic CSSOM.
import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { mkdir, readFile, writeFile } from "node:fs/promises";
import { resolve } from "node:path";
import { createRequire } from "node:module";

const root = resolve(import.meta.dirname, "../..");
const require = createRequire(resolve(root, "ui/package.json"));
const { chromium } = require("playwright");
const { createServer, transformWithEsbuild } = await import(require.resolve("vite"));
const output = resolve(root, ".omo/evidence/task-15-css-security-and-styles.json");
const report = { host: process.env.HOST_LABEL, hostname: (await import("node:os")).hostname(), checks: {}, themes: [], hooks: [], requests: [], errors: [] };
const pinnedRevision = "b5d21e635c1b453bd57a0e0925a9525841570606";
const ZINC_950 = "rgb(9, 9, 11)";
let browser;
let server;

// Production preview/tab/overlay surfaces measured in every mode. `bg` marks
// surfaces that must paint their own (non-transparent) themed background.
const SURFACES = [
  { name: "notebookPane", selector: '[data-testid="file-preview-notebook"]', bg: true },
  { name: "notebookCodeCell", selector: '[data-testid="notebook-cell"][data-kind="code"]', bg: true, border: true, text: '[data-testid="notebook-cell"][data-kind="code"] pre' },
  { name: "notebookHeading", selector: '[data-testid="file-preview-notebook"] h1' },
  { name: "notebookLink", selector: '[data-testid="notebook-link"]' },
  { name: "notebookError", selector: '[data-testid="notebook-output-error"]', bg: true, border: true },
  { name: "textPreview", selector: '[data-qa-surface="text-pane"] [data-testid="file-preview-text"]', bg: true },
  { name: "tabStrip", selector: '[data-testid="tab-strip"]', bg: true, border: true },
  { name: "activeTab", selector: '[data-testid="tab-strip"] [role="tab"][aria-selected="true"]', bg: true },
  { name: "statsOverlay", selector: '[data-testid="remote-desktop-stats-overlay"]', bg: true, border: true },
];

function channels(color) {
  const match = /^rgba?\(([^)]+)\)$/.exec(color);
  assert(match, `unparseable computed color ${color}`);
  const [r, g, b, a = 1] = match[1].split(/[\s,/]+/).filter(Boolean).map(Number);
  return { r, g, b, a };
}

function luminance(color) {
  const { r, g, b } = channels(color);
  const linear = (v) => { const c = v / 255; return c <= 0.03928 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4; };
  return 0.2126 * linear(r) + 0.7152 * linear(g) + 0.0722 * linear(b);
}

function contrast(a, b) {
  const [hi, lo] = [luminance(a), luminance(b)].sort((x, y) => y - x);
  return (hi + 0.05) / (lo + 0.05);
}

async function measureSurfaces(page) {
  return page.evaluate((surfaces) => Object.fromEntries(surfaces.map(({ name, selector, text }) => {
    // Custom themes compute to oklch()/oklab()/color(); paint through a canvas to get sRGB.
    const ctx = (window.__qaColorCtx ??= Object.assign(document.createElement("canvas"), { width: 1, height: 1 }).getContext("2d", { willReadFrequently: true }));
    const rgba = (css) => {
      ctx.clearRect(0, 0, 1, 1); ctx.fillStyle = "rgba(0, 0, 0, 0)"; ctx.fillStyle = css; ctx.fillRect(0, 0, 1, 1);
      const [r, g, b, a] = ctx.getImageData(0, 0, 1, 1).data;
      return `rgba(${r}, ${g}, ${b}, ${Number((a / 255).toFixed(3))})`;
    };
    const element = document.querySelector(selector);
    if (!element) return [name, null];
    const s = getComputedStyle(element), r = element.getBoundingClientRect();
    const textElement = text ? document.querySelector(text) : null;
    // Surfaces draw one side (e.g. TabBar `border-b`) or all four; report the widest painted side.
    const side = ["Top", "Right", "Bottom", "Left"].reduce((best, edge) => (parseFloat(s[`border${edge}Width`]) > parseFloat(s[`border${best}Width`]) ? edge : best), "Top");
    return [name, { selector, width: r.width, height: r.height, display: s.display, visibility: s.visibility, opacity: Number(s.opacity),
      backgroundColor: rgba(s.backgroundColor), color: rgba(s.color), borderSide: side.toLowerCase(), borderColor: rgba(s[`border${side}Color`]), borderWidth: s[`border${side}Width`],
      computed: { backgroundColor: s.backgroundColor, color: s.color, borderColor: s[`border${side}Color`] },
      ...(textElement ? { textColor: rgba(getComputedStyle(textElement).color) } : {}) }];
  })), SURFACES);
}

function assertSurfaces(label, measured) {
  for (const { name, bg, border } of SURFACES) {
    const m = measured[name];
    assert(m, `${label}: ${name} not mounted`);
    assert(m.width > 0 && m.height > 0, `${label}: ${name} collapsed (${m.width}x${m.height})`);
    assert(m.display !== "none" && m.visibility !== "hidden" && m.opacity > 0, `${label}: ${name} hidden`);
    assert(channels(m.color).a > 0, `${label}: ${name} transparent text`);
    if (bg) assert(channels(m.backgroundColor).a > 0, `${label}: ${name} has no themed background`);
    if (border) assert(parseFloat(m.borderWidth) > 0 && channels(m.borderColor).a > 0, `${label}: ${name} border invisible`);
  }
  const readable = {
    notebookPane: contrast(measured.notebookPane.color, measured.notebookPane.backgroundColor),
    notebookHeading: contrast(measured.notebookHeading.color, measured.notebookPane.backgroundColor),
    notebookCode: contrast(measured.notebookCodeCell.textColor, measured.notebookCodeCell.backgroundColor),
    textPreview: contrast(measured.textPreview.color, measured.textPreview.backgroundColor),
    tabStrip: contrast(measured.activeTab.color, measured.activeTab.backgroundColor),
  };
  for (const [name, ratio] of Object.entries(readable)) assert(ratio >= 4.5, `${label}: ${name} contrast ${ratio.toFixed(2)} < 4.5`);
  return readable;
}

// The unit fixture mounts production components. Reuse that exact fixture in
// Chromium so neither selector presence nor layout comes from invented markup.
async function fixtureSource() {
  const test = await readFile(resolve(root, "ui/src/lib/t3CssHooksParity.test.tsx"), "utf8");
  const imports = test.split("\n").filter((line) => line.startsWith("import ") && !line.includes("@testing-library") && !line.includes('from "vitest"')).join("\n")
    .replaceAll('from "../', 'from "/src/').replaceAll('from "./', 'from "/src/lib/');
  const body = test.slice(test.indexOf("const noop ="), test.indexOf("afterEach("));
  return `import React from "react"; import { createRoot } from "react-dom/client";
    import "/src/index.css"; import "/src/settings-runtime.css";
    import * as appearance from "/src/lib/appearanceSettings.ts";
    import * as css from "/src/lib/themeCss.ts";
    import * as palettes from "/src/lib/themePalettes.ts";
    import { RemoteAppearanceSheet } from "/src/remote/appearance/RemoteAppearanceSheet.tsx";
    import { ThemePreviewCircles } from "/src/components/settings/ThemePreviewCircles.tsx";
    ${imports}\n${body}
    const app = createRoot(document.getElementById("root"));
    window.qa = { appearance, css, palettes, renderApp: async () => { const { default: App } = await import("/src/App.tsx"); app.render(<App />); }, render: (mobile = false) => app.render(mobile
      ? <RemoteAppearanceSheet open onOpenChange={noop} /> : <><Surfaces /><ThemePreviewCircles label="Browser swatch"
        lightColors={palettes.getStandardThemeColors("light")} darkColors={palettes.getStandardThemeColors("dark")} onSelectAppearance={noop} /></>) };
    appearance.applyAppearanceSettings(appearance.DEFAULT_APPEARANCE_SETTINGS);
    window.qa.render();`;
}

try {
  // PostCSS/Tailwind resolves its content globs against cwd, like `cd ui && vite`.
  process.chdir(resolve(root, "ui"));
  server = await createServer({ root: resolve(root, "ui"), server: { port: 0, host: "127.0.0.1", strictPort: false },
    plugins: [{ name: "theme-security-fixture", enforce: "pre",
      resolveId(id) { if (id === "/theme-security-fixture.tsx") return "\0theme-security-fixture.tsx"; },
      async load(id) {
        if (id === "\0theme-security-fixture.tsx") return (await transformWithEsbuild(await fixtureSource(), resolve(root, "ui/theme-security-fixture.tsx"), { loader: "tsx", jsx: "automatic" })).code;
      },
      // The unit fixture pre-opens FilePreviewPane controllers in a global map
      // (vitest swaps the registry with vi.mock); route the real registry to it.
      transform(code, id) {
        if (!id.split("?")[0].endsWith("/src/lib/filePreviewTabRegistry.ts")) return;
        const original = "return entries.get(tabId)?.controller ?? null;";
        assert(code.includes(original), "filePreviewTabRegistry.getFilePreview changed; update the theme QA hook");
        return code.replace(original, "return (globalThis as { __themeQaFilePreviews?: Map<string, FilePreviewController> }).__themeQaFilePreviews?.get(tabId) ?? entries.get(tabId)?.controller ?? null;");
      },
      configureServer(vite) {
      vite.middlewares.use(async (req, res, next) => {
        try {
          if (req.url === "/theme-security-qa") {
            res.setHeader("Content-Type", "text/html");
            res.end(await vite.transformIndexHtml(req.url, '<!doctype html><html><head></head><body><div id="root"></div><script type="module" src="/theme-security-fixture.tsx"></script></body></html>'));
          } else next();
        } catch (error) { next(error); }
      });
    } }],
  });
  await server.listen();
  const origin = `http://127.0.0.1:${server.httpServer.address().port}`;
  browser = await chromium.launch({ headless: true, args: ["--no-sandbox"] });
  const page = await browser.newPage({ viewport: { width: 1440, height: 1200 }, reducedMotion: "reduce" });
  page.on("pageerror", (error) => report.errors.push(error.message));
  // Subscribe before navigation or ANY stylesheet application. Do not abort or
  // route evil.test: a sanitizer failure must remain observable as a request.
  page.on("request", (request) => { if (request.url().startsWith("https://evil.test/")) report.requests.push(request.url()); });
  await page.goto(`${origin}/theme-security-qa`);
  await page.waitForFunction(() => window.qa && document.querySelector('[data-user-message-bubble]')
    && document.querySelector('[data-testid="file-preview-notebook"]') && document.querySelector('[data-qa-surface="text-pane"] [data-testid="file-preview-text"]'));
  await page.addStyleTag({ content: "*, *::before, *::after { transition: none !important; animation: none !important; }" });

  report.surfaces = [];
  for (const mode of ["light", "dark", "custom"]) {
    const measurements = await page.evaluate(async (mode) => {
      const { appearance, palettes, css } = window.qa;
      const doc = palettes.themeDefinitionToDocument(palettes.CURATED_THEMES[0]);
      appearance.applyAppearanceSettings({ ...appearance.DEFAULT_APPEARANCE_SETTINGS, theme: mode === "light" ? "light" : "dark",
        customThemes: mode === "custom" ? [doc] : [], activeCustomThemeId: mode === "custom" ? doc.id : null });
      await document.fonts.ready;
      return css.THEME_CSS_HOOKS.map(({ selector }) => ({ selector, elements: [...document.querySelectorAll(selector)].map((element) => {
        const s = getComputedStyle(element), r = element.getBoundingClientRect();
        return { width: r.width, height: r.height, display: s.display, visibility: s.visibility, opacity: Number(s.opacity), color: s.color, backgroundColor: s.backgroundColor };
      }) }));
    }, mode);
    for (const entry of measurements) {
      assert(entry.elements.some((e) => e.width > 0 && e.height > 0 && e.display !== "none" && e.visibility !== "hidden" && e.opacity > 0 && e.color !== "rgba(0, 0, 0, 0)"), `${mode}: ${entry.selector} collapsed or unreadable`);
    }
    report.hooks.push({ mode, measurements });
    const surfaces = await measureSurfaces(page);
    const entry = { mode, theme: await page.evaluate(() => document.documentElement.dataset.theme), surfaces };
    report.surfaces.push(entry);
    entry.contrast = assertSurfaces(mode, surfaces);
  }
  report.checks.allHooksReadable = true;
  const [lightSurfaces, darkSurfaces] = report.surfaces.map((entry) => entry.surfaces);
  const notebookLight = lightSurfaces.notebookPane.backgroundColor, notebookDark = darkSurfaces.notebookPane.backgroundColor;
  assert.notEqual(notebookLight, ZINC_950, "light notebook still paints hardcoded zinc-950");
  assert(luminance(notebookLight) > luminance(notebookDark), `light notebook ${notebookLight} not lighter than dark ${notebookDark}`);
  assert(luminance(notebookLight) > 0.5, `light notebook background ${notebookLight} is not light`);
  for (const name of ["notebookCodeCell", "textPreview", "tabStrip"]) {
    assert(luminance(lightSurfaces[name].backgroundColor) > luminance(darkSurfaces[name].backgroundColor), `${name} does not follow light/dark`);
  }
  report.notebookLuminance = { light: luminance(notebookLight), dark: luminance(notebookDark), lightBackground: notebookLight, darkBackground: notebookDark };
  report.checks.previewTabOverlayComputed = true;
  report.checks.notebookFollowsLightDark = true;

  const hostile = String.raw`@import url("https://evil.test/import.css");
    :root { --u: url("https://evil.test/x.png"); }
    [data-slot="sidebar"] { background: var(--u); background-color: rgb(21, 22, 23); }
    [data-slot="composer-host"] { background-image: \75 rl("https://evil.test/escaped.png"); }
    @property --registered { syntax: "<image>"; inherits: true; initial-value: url("https://evil.test/property.png"); }
    .chat-markdown { background-image: var(--registered); animation: hostile 1ms both; font-family: EvilFont; }
    @keyframes hostile { from { background-image: url("https://evil.test/keyframe.png"); } to { background-image: url("https://evil.test/keyframe2.png"); } }
    @font-face { font-family: EvilFont; src: url("https://evil.test/font.woff2") format("woff2"); }
    [data-message-role="assistant"] { background-image: image-set("https://evil.test/image-set.png" 1x); }`;
  const security = await page.evaluate(async (hostile) => {
    window.qa.css.applyAppThemeCss(hostile);
    // Force style, layout, font resolution, and a rendering lifecycle. No sleeps.
    for (const element of document.querySelectorAll("*")) { getComputedStyle(element).backgroundImage; element.getBoundingClientRect(); }
    await document.fonts.ready;
    await new Promise((done) => requestAnimationFrame(() => requestAnimationFrame(done)));
    return { sheets: document.adoptedStyleSheets.map((sheet) => [...sheet.cssRules].map((rule) => rule.cssText).join("\n")), background: getComputedStyle(document.querySelector('[data-slot="sidebar"]')).backgroundColor };
  }, hostile);
  assert.equal(report.requests.length, 0, JSON.stringify(report.requests));
  assert(!security.sheets.join("\n").includes("evil.test"), "fetching CSS survived sanitization");
  assert.equal(security.background, "rgb(21, 22, 23)");
  report.security = security;
  report.checks.zeroOutboundRequests = true;

  const malformed = await page.evaluate(() => {
    const valid = '[data-slot="sidebar"] { opacity: 0.9; }';
    window.qa.css.applyAppThemeCss(valid);
    const beforeCount = document.adoptedStyleSheets.length;
    window.qa.css.applyAppThemeCss('x { background: url("https://evil.test/malformed.png"; }');
    const sheets = document.adoptedStyleSheets.map((sheet) => [...sheet.cssRules].map((rule) => rule.cssText).join("\n"));
    window.qa.css.applyAppThemeCss(valid);
    const beforeFailureCount = document.adoptedStyleSheets.length;
    const original = CSSStyleSheet.prototype.replaceSync;
    let injectedFailures = 0;
    try {
      CSSStyleSheet.prototype.replaceSync = function (text) {
        if (injectedFailures === 0) {
          injectedFailures++;
          throw new Error("malformed CSSOM failure");
        }
        return original.call(this, text);
      };
      window.qa.css.applyAppThemeCss('.dark { color: red; }');
    } finally {
      CSSStyleSheet.prototype.replaceSync = original;
    }
    const malformedRemaining = document.adoptedStyleSheets.length;
    window.qa.css.applyAppThemeCss(valid);
    const recoveredCount = document.adoptedStyleSheets.length;
    return { beforeCount, beforeFailureCount, malformedRemaining, remaining: malformedRemaining, recoveredCount, injectedFailures, sheets };
  });
  report.malformed = malformed;
  assert(!malformed.sheets.join("").includes("evil.test"));
  assert.equal(malformed.beforeCount, 1, "valid theme sheet not adopted before malformed input");
  assert.equal(malformed.beforeFailureCount, 1);
  assert.equal(malformed.injectedFailures, 1);
  assert.equal(malformed.malformedRemaining, 0, "CSSOM failure did not clear the prior sheet");
  assert.equal(malformed.recoveredCount, 1, "valid CSS did not recover after CSSOM failure");
  assert.equal(report.requests.length, 0);
  report.checks.malformedCleared = true;

  const svg = 'data:image/svg+xml,%3Csvg xmlns="http://www.w3.org/2000/svg" width="8" height="8"%3E%3Crect width="8" height="8" fill="red"/%3E%3C/svg%3E';
  const dataImage = await page.evaluate(async (svg) => {
    window.qa.css.applyAppThemeCss(`[data-slot="sidebar"] { background-image: url('${svg}'); }`);
    const image = new Image(); image.src = svg; await image.decode();
    return { width: image.naturalWidth, background: getComputedStyle(document.querySelector('[data-slot="sidebar"]')).backgroundImage };
  }, svg);
  assert.equal(dataImage.width, 8); assert(dataImage.background.includes("data:image/svg+xml"));
  report.dataImage = dataImage; report.checks.dataImageRendered = true;

  const gradients = await page.locator('button[aria-label^="Use Browser swatch"]').evaluateAll((elements) => elements.map((element) => getComputedStyle(element).backgroundImage));
  assert.equal(gradients.length, 2); assert(gradients.every((value) => value.includes("radial-gradient"))); assert.notEqual(gradients[0], gradients[1]);
  report.gradients = gradients;

  for (const name of ["liquid-glass", "claude-desktop-dark", "moon-haze"]) {
    // Fixture location is canonical. The pinned fallback supports older W2
    // snapshots which did not retain Todo 1's downloaded fixtures.
    let bytes;
    let source = `ui/src/test/fixtures/t3-themes/${name}.json`;
    try { bytes = await readFile(resolve(root, source)); }
    catch (error) {
      if (error.code !== "ENOENT") throw error;
      source = `https://raw.githubusercontent.com/SunkenInTime/t3-themes/${pinnedRevision}/themes/${name}.json`;
      const response = await fetch(source); assert(response.ok, `fixture HTTP ${response.status}`); bytes = Buffer.from(await response.arrayBuffer());
    }
    const raw = JSON.parse(bytes);
    const styles = await page.evaluate(async (raw) => {
      const { palettes, appearance } = window.qa;
      const parsed = palettes.parseT3ThemeFile(raw);
      if (!parsed.ok) throw new Error(JSON.stringify(parsed.errors));
      appearance.applyAppearanceSettings({ ...appearance.DEFAULT_APPEARANCE_SETTINGS, theme: parsed.definition.appearance, customThemes: [parsed.doc], activeCustomThemeId: parsed.doc.id });
      await document.fonts.ready;
      return ['[data-slot="sidebar"]', '[data-slot="composer-host"]', '[data-message-role="assistant"]', '.chat-markdown'].map((selector) => {
        const element = document.querySelector(selector), s = getComputedStyle(element), r = element.getBoundingClientRect();
        return { selector, borderRadius: s.borderRadius, background: s.background, backgroundColor: s.backgroundColor, boxShadow: s.boxShadow, fontFamily: s.fontFamily, width: r.width, height: r.height, color: s.color, opacity: s.opacity };
      });
    }, raw);
    for (const surface of styles) {
      assert(surface.width > 0 && surface.height > 0, `${name} ${surface.selector} collapsed`);
      assert(surface.fontFamily.length > 0 && surface.borderRadius.length > 0 && surface.background.length > 0 && surface.boxShadow.length > 0);
      assert(Number(surface.opacity) > 0 && surface.color !== "rgba(0, 0, 0, 0)");
    }
    const expected = {
      "liquid-glass": { radius: "22px", sidebar: "rgb(7, 7, 9)", font: "SF Pro Text" },
      "claude-desktop-dark": { radius: "16px", sidebar: "rgb(24, 23, 21)", font: "Geist" },
      "moon-haze": { radius: "20px", sidebar: "rgb(30, 34, 45)", font: "Geist" },
    }[name];
    assert.equal(styles[0].backgroundColor, expected.sidebar, `${name} sidebar palette not applied`);
    assert.equal(styles[1].borderRadius, expected.radius, `${name} composer CSS not applied`);
    assert(styles[0].fontFamily.includes(expected.font), `${name} font not applied`);
    if (name !== "liquid-glass") {
      const colors = [...styles[1].boxShadow.matchAll(/rgba?\(([^)]+)\)/g)];
      assert(colors.some(([, channels]) => {
        const values = channels.split(",").map(Number);
        return values.length === 3 || (values.length === 4 && values[3] > 0);
      }), `${name} composer shadow has no visible non-zero-alpha color: ${styles[1].boxShadow}`);
    }
    report.themes.push({ name, source, sha256: createHash("sha256").update(bytes).digest("hex"), styles });
    const surfaces = await measureSurfaces(page);
    const entry = { mode: `pinned:${name}`, theme: await page.evaluate(() => document.documentElement.dataset.theme), surfaces };
    report.surfaces.push(entry);
    entry.contrast = assertSurfaces(name, surfaces);
  }
  report.checks.pinnedThemesComputed = true;
  report.checks.pinnedSurfacesComputed = true;

  await page.evaluate(() => { window.qa.appearance.applyAppearanceSettings(window.qa.appearance.DEFAULT_APPEARANCE_SETTINGS); window.qa.render(true); });
  await page.getByTestId("remote-appearance-sheet").waitFor();
  const controls = await page.getByTestId("remote-appearance-sheet").locator('button, input:not([type="file"]), textarea, select').evaluateAll((elements) => elements.map((element) => ({ name: element.getAttribute("aria-label") ?? element.textContent, height: element.getBoundingClientRect().height })));
  assert(controls.length > 5); for (const control of controls) assert(control.height >= 44, `${control.name}: ${control.height}px`);
  report.controls = controls; report.checks.mobile44px = true;

  // Fresh documents ensure platform detection happens before App and its
  // shortcut hooks initialize. Both paths invoke the actual App handler.
  for (const [platform, chord, check] of [
    ["Linux x86_64", "Control+Alt+KeyA", "ctrlAltRecovery"],
    ["MacIntel", "Meta+Alt+KeyA", "cmdOptionRecovery"],
  ]) {
    const recoveryPage = await browser.newPage({ viewport: { width: 1440, height: 1200 } });
    recoveryPage.on("pageerror", (error) => report.errors.push(error.message));
    recoveryPage.on("request", (request) => { if (request.url().startsWith("https://evil.test/")) report.requests.push(request.url()); });
    await recoveryPage.addInitScript((platform) => { Object.defineProperty(navigator, "platform", { get: () => platform }); }, platform);
    await recoveryPage.goto(`${origin}/theme-security-qa`);
    await recoveryPage.waitForFunction(() => window.qa);
    await recoveryPage.evaluate(() => window.qa.renderApp());
    await recoveryPage.waitForFunction(() => document.querySelector('[data-slot="sidebar"]'));
    await recoveryPage.evaluate(async () => {
    const appearance = await import("/src/lib/appearanceSettings.ts");
    const palettes = await import("/src/lib/themePalettes.ts");
    const doc = palettes.themeDefinitionToDocument({ ...palettes.CURATED_THEMES[0], id: "qa-hidden", css: "button { display: none !important; }" });
    appearance.saveAppearanceSettings({ theme: "dark", themeHalves: undefined, customThemes: [doc], activeCustomThemeId: doc.id });
    appearance.applyAppearanceSettings(appearance.loadAppearanceSettings());
  });
    await recoveryPage.waitForFunction(() => [...document.querySelectorAll("button")].length > 0 && [...document.querySelectorAll("button")].every((button) => getComputedStyle(button).display === "none"));
    await recoveryPage.keyboard.press(chord);
    await recoveryPage.waitForFunction(() => !document.documentElement.dataset.customTheme && [...document.querySelectorAll("button")].some((button) => getComputedStyle(button).display !== "none"));
    report.checks[check] = true;
    await recoveryPage.close();
  }
  report.checks.keyboardRecovery = report.checks.ctrlAltRecovery && report.checks.cmdOptionRecovery;
  assert.equal(report.requests.length, 0);
  assert.deepEqual(report.errors, [], "browser runtime errors");
  assert.equal(report.malformed.remaining, 0, "applyAppThemeCss did not clear the prior sheet fail-closed");
  report.passed = true;
} catch (error) {
  report.passed = false; report.failure = error.stack; process.exitCode = 1;
} finally {
  await browser?.close(); await server?.close();
  await mkdir(resolve(root, ".omo/evidence"), { recursive: true });
  await writeFile(output, `${JSON.stringify(report, null, 2)}\n`);
  console.log(JSON.stringify(report, null, 2));
}
