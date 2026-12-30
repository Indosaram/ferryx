#!/usr/bin/env node
/**
 * Generates Ferryx's "Horizon Dusk" installer visual assets:
 *   macOS DMG:
 *     - src-tauri/packaging/macos/dmg-background.png      (660x400 @1x)
 *     - src-tauri/packaging/macos/dmg-background@2x.png   (1320x800 @2x Retina)
 *     - src-tauri/packaging/macos/dmg-background.tiff     (combined @1x+@2x HiDPI TIFF via tiffutil)
 *   Windows NSIS (24-bit uncompressed BMP):
 *     - src-tauri/windows/installer/nsis-sidebar.bmp      (164x314 Welcome/Finish left panel)
 *     - src-tauri/windows/installer/nsis-header.bmp       (150x57 interior right header, #FFFFFF)
 *   Windows WiX / MSI (24-bit uncompressed BMP):
 *     - src-tauri/windows/installer/wix-dialog.bmp        (493x312 Welcome/Finish full backdrop)
 *     - src-tauri/windows/installer/wix-banner.bmp        (493x58 interior full banner, #FFFFFF)
 *
 * Uses headless Chrome for crisp typography/composition and ImageMagick (`magick`) + macOS
 * `tiffutil` to encode 24-bit uncompressed BMPv3 (required by NSIS/WiX) and HiDPI TIFF.
 */
import { execFileSync } from "node:child_process";
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const REPO_ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const MAC_DIR = join(REPO_ROOT, "src-tauri", "packaging", "macos");
const WIN_DIR = join(REPO_ROOT, "src-tauri", "windows", "installer");

const ICON_PATH = join(REPO_ROOT, "src-tauri", "icons", "128x128@2x.png");
const CROWN_PATH = join(REPO_ROOT, "ui", "public", "boot-crown.png");
const DMG_PHOTO_PATH = join(MAC_DIR, "horizon-dusk-dmg-source.jpg");
const SIDEBAR_PHOTO_PATH = join(MAC_DIR, "horizon-dusk-sidebar-source.jpg");

function findChrome() {
  const candidates = [
    process.env.CHROME_PATH,
    "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
    "/Applications/Chromium.app/Contents/MacOS/Chromium",
    "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
  ].filter(Boolean);
  for (const candidate of candidates) {
    if (existsSync(candidate)) return candidate;
  }
  throw new Error("Headless Chrome not found (set CHROME_PATH)");
}

function dataUri(filePath, mime) {
  return `data:${mime};base64,${readFileSync(filePath).toString("base64")}`;
}

function renderHtmlToPng({ chrome, html, width, height, scale = 1, outPng, tmpDir }) {
  const htmlPath = join(tmpDir, `render-${width}x${height}-${scale}x.html`);
  writeFileSync(htmlPath, html, "utf8");
  execFileSync(
    chrome,
    [
      "--headless=new",
      "--disable-gpu",
      "--hide-scrollbars",
      "--no-first-run",
      "--no-default-browser-check",
      `--force-device-scale-factor=${scale}`,
      `--window-size=${width},${height}`,
      `--screenshot=${outPng}`,
      `file://${htmlPath}`,
    ],
    { stdio: "pipe" },
  );
}

/**
 * Converts a PNG to an uncompressed 24-bit Windows BMP (BMP3, RGB, no alpha/RLE)
 * that NSIS MUI2 and WiX Toolset load reliably on every Windows version.
 */
function pngToWinBmp(srcPng, outBmp, width, height) {
  execFileSync(
    "magick",
    [
      srcPng,
      "-background",
      "#ffffff",
      "-alpha",
      "remove",
      "-alpha",
      "off",
      "-resize",
      `${width}x${height}!`,
      "-depth",
      "8",
      "-compress",
      "none",
      `BMP3:${outBmp}`,
    ],
    { stdio: "pipe" },
  );
}

function dmgBackgroundHtml({ photoUri, crownUri }) {
  return `<!doctype html>
<html>
<head>
<meta charset="utf-8" />
<style>
  * { box-sizing: border-box; margin: 0; padding: 0; }
  html, body {
    width: 660px;
    height: 400px;
    overflow: hidden;
    background: #13111c;
    font-family: -apple-system, BlinkMacSystemFont, 'SF Pro Display', 'Inter', 'Helvetica Neue', sans-serif;
    -webkit-font-smoothing: antialiased;
  }
  .canvas {
    width: 660px;
    height: 400px;
    position: relative;
    overflow: hidden;
  }
  .photo {
    position: absolute;
    inset: 0;
    width: 100%;
    height: 100%;
    object-fit: cover;
    object-position: center 74%;
  }
  .scrim {
    position: absolute;
    inset: 0;
    background: linear-gradient(
      180deg,
      rgba(14, 12, 22, 0.34) 0%,
      rgba(14, 12, 22, 0.08) 54%,
      rgba(12, 10, 16, 0.24) 100%
    );
  }
  .brand-top {
    position: absolute;
    top: 30px;
    left: 0;
    right: 0;
    display: flex;
    align-items: center;
    justify-content: center;
    gap: 9px;
    z-index: 2;
  }
  .crown {
    height: 19px;
    width: auto;
    filter: drop-shadow(0 2px 6px rgba(0, 0, 0, 0.55));
  }
  .wordmark {
    font-size: 18px;
    font-weight: 600;
    letter-spacing: -0.025em;
    color: #fff9ef;
    text-shadow: 0 1px 6px rgba(10, 8, 16, 0.75);
  }
  /* Curved luminous drag arc centered between Ferryx.app (174, 186) and Applications (486, 186) */
  .arc {
    position: absolute;
    top: 162px;
    left: 274px;
    width: 112px;
    height: 44px;
    display: flex;
    align-items: center;
    justify-content: center;
    z-index: 2;
  }
  /*
   * macOS Finder always draws custom-DMG-background icon labels in black (#000000),
   * even in Dark Mode. Translucent warm-ivory capsules positioned directly behind
   * Ferryx (174, 265) and Applications (486, 265) give >13:1 contrast in both
   * macOS Light Mode and Dark Mode while keeping the twilight sky open behind icons.
   */
  .label-pill {
    position: absolute;
    top: 251px;
    height: 20px;
    border-radius: 999px;
    background: rgba(248, 243, 235, 0.84);
    border: 0.5px solid rgba(255, 250, 242, 0.72);
    box-shadow: 0 2px 10px rgba(0, 0, 0, 0.38);
    z-index: 2;
  }
  .label-pill.app {
    left: 141px;
    width: 66px;
  }
  .label-pill.apps {
    left: 436px;
    width: 100px;
  }
  .footer-note {
    position: absolute;
    bottom: 24px;
    left: 0;
    right: 0;
    text-align: center;
    font-size: 13px;
    font-weight: 500;
    letter-spacing: -0.01em;
    color: rgba(255, 249, 239, 0.94);
    text-shadow: 0 1px 10px rgba(10, 8, 16, 0.95);
    z-index: 2;
  }
</style>
</head>
<body>
  <div class="canvas">
    <img class="photo" src="${photoUri}" alt="" />
    <div class="scrim"></div>
    <div class="brand-top">
      <img class="crown" src="${crownUri}" alt="" />
      <span class="wordmark">Ferryx</span>
    </div>
    <div class="arc">
      <svg width="96" height="32" viewBox="0 0 96 32" fill="none">
        <path d="M8 20C28 8 60 8 82 18" stroke="rgba(255,249,239,0.82)" stroke-width="1.9" stroke-linecap="round" />
        <path d="M74 11L84 18.5L73 23" stroke="#FFF9EF" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round" />
      </svg>
    </div>
    <div class="label-pill app"></div>
    <div class="label-pill apps"></div>
    <div class="footer-note">Drag Ferryx to Applications</div>
  </div>
</body>
</html>`;
}

function nsisSidebarHtml({ photoUri, crownUri, width = 164, height = 314 }) {
  return `<!doctype html>
<html>
<head>
<meta charset="utf-8" />
<style>
  * { box-sizing: border-box; margin: 0; padding: 0; }
  html, body {
    width: ${width}px;
    height: ${height}px;
    overflow: hidden;
    background: #13111c;
    font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', 'Inter', 'Helvetica Neue', sans-serif;
    -webkit-font-smoothing: antialiased;
  }
  .sidebar {
    width: ${width}px;
    height: ${height}px;
    position: relative;
    overflow: hidden;
  }
  .photo {
    position: absolute;
    inset: 0;
    width: 100%;
    height: 100%;
    object-fit: cover;
    object-position: center 68%;
  }
  .overlay {
    position: relative;
    z-index: 2;
    width: 100%;
    height: 100%;
    display: flex;
    flex-direction: column;
    align-items: center;
    justify-content: space-between;
    padding: 46px 14px 20px;
    background: linear-gradient(
      180deg,
      rgba(16, 14, 24, 0.34) 0%,
      rgba(16, 14, 24, 0.04) 58%,
      rgba(14, 12, 18, 0.46) 100%
    );
  }
  .brand {
    display: flex;
    flex-direction: column;
    align-items: center;
    gap: 12px;
  }
  .crown {
    width: 64px;
    height: auto;
    filter: drop-shadow(0 6px 14px rgba(0, 0, 0, 0.65));
  }
  .wordmark {
    font-size: 18px;
    font-weight: 600;
    letter-spacing: -0.02em;
    color: #fff9ef;
    text-shadow: 0 1px 6px rgba(10, 8, 16, 0.8);
  }
  .caption {
    font-size: 12px;
    font-weight: 500;
    color: rgba(255, 249, 239, 0.92);
    text-shadow: 0 1px 5px rgba(0, 0, 0, 0.9);
    letter-spacing: -0.01em;
  }
</style>
</head>
<body>
  <div class="sidebar">
    <img class="photo" src="${photoUri}" alt="" />
    <div class="overlay">
      <div class="brand">
        <img class="crown" src="${crownUri}" alt="" />
        <span class="wordmark">Ferryx</span>
      </div>
      <span class="caption">Leave it running.</span>
    </div>
  </div>
</body>
</html>`;
}

function nsisHeaderHtml({ iconUri, width = 150, height = 57 }) {
  return `<!doctype html>
<html>
<head>
<meta charset="utf-8" />
<style>
  * { box-sizing: border-box; margin: 0; padding: 0; }
  html, body {
    width: ${width}px;
    height: ${height}px;
    overflow: hidden;
    background: #ffffff;
    font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', 'Inter', 'Helvetica Neue', sans-serif;
    -webkit-font-smoothing: antialiased;
  }
  .header {
    width: ${width}px;
    height: ${height}px;
    background: #ffffff;
    display: flex;
    align-items: center;
    justify-content: flex-end;
    padding-right: 16px;
    gap: 9px;
  }
  .icon {
    width: 30px;
    height: 30px;
    border-radius: 6px;
    display: block;
  }
  .wordmark {
    font-size: 15px;
    font-weight: 600;
    letter-spacing: -0.02em;
    color: #181523;
  }
</style>
</head>
<body>
  <div class="header">
    <img class="icon" src="${iconUri}" alt="" />
    <span class="wordmark">Ferryx</span>
  </div>
</body>
</html>`;
}

function wixDialogHtml({ photoUri, crownUri }) {
  return `<!doctype html>
<html>
<head>
<meta charset="utf-8" />
<style>
  * { box-sizing: border-box; margin: 0; padding: 0; }
  html, body {
    width: 493px;
    height: 312px;
    overflow: hidden;
    background: #ffffff;
    font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', 'Inter', 'Helvetica Neue', sans-serif;
    -webkit-font-smoothing: antialiased;
  }
  .dialog {
    width: 493px;
    height: 312px;
    display: flex;
    background: #ffffff;
  }
  .sidebar {
    width: 164px;
    height: 312px;
    position: relative;
    overflow: hidden;
    border-right: 1px solid #d9d4cf;
    flex-shrink: 0;
  }
  .photo {
    position: absolute;
    inset: 0;
    width: 100%;
    height: 100%;
    object-fit: cover;
    object-position: center 68%;
  }
  .overlay {
    position: relative;
    z-index: 2;
    width: 100%;
    height: 100%;
    display: flex;
    flex-direction: column;
    align-items: center;
    justify-content: space-between;
    padding: 46px 14px 20px;
    background: linear-gradient(
      180deg,
      rgba(16, 14, 24, 0.34) 0%,
      rgba(16, 14, 24, 0.04) 58%,
      rgba(14, 12, 18, 0.46) 100%
    );
  }
  .brand { display: flex; flex-direction: column; align-items: center; gap: 12px; }
  .crown { width: 64px; height: auto; filter: drop-shadow(0 6px 14px rgba(0, 0, 0, 0.65)); }
  .wordmark { font-size: 18px; font-weight: 600; letter-spacing: -0.02em; color: #fff9ef; }
  .caption { font-size: 12px; font-weight: 500; color: rgba(255, 249, 239, 0.92); }
  .body { flex: 1; background: #ffffff; }
</style>
</head>
<body>
  <div class="dialog">
    <div class="sidebar">
      <img class="photo" src="${photoUri}" alt="" />
      <div class="overlay">
        <div class="brand">
          <img class="crown" src="${crownUri}" alt="" />
          <span class="wordmark">Ferryx</span>
        </div>
        <span class="caption">Leave it running.</span>
      </div>
    </div>
    <div class="body"></div>
  </div>
</body>
</html>`;
}

function main() {
  for (const required of [ICON_PATH, CROWN_PATH, DMG_PHOTO_PATH, SIDEBAR_PHOTO_PATH]) {
    if (!existsSync(required)) {
      throw new Error(`Missing required source asset: ${required}`);
    }
  }

  const chrome = findChrome();
  const tmpDir = mkdtempSync(join(tmpdir(), "ferryx-installer-assets-"));
  try {
    const iconUri = dataUri(ICON_PATH, "image/png");
    const crownUri = dataUri(CROWN_PATH, "image/png");
    const dmgPhotoUri = dataUri(DMG_PHOTO_PATH, "image/jpeg");
    const sidebarPhotoUri = dataUri(SIDEBAR_PHOTO_PATH, "image/jpeg");

    // 1. macOS DMG background @1x (660x400) and @2x (1320x800) + combined HiDPI TIFF
    const dmgHtml = dmgBackgroundHtml({ photoUri: dmgPhotoUri, crownUri });
    const dmg1x = join(MAC_DIR, "dmg-background.png");
    const dmg2x = join(MAC_DIR, "dmg-background@2x.png");
    const dmgTiff = join(MAC_DIR, "dmg-background.tiff");
    renderHtmlToPng({ chrome, html: dmgHtml, width: 660, height: 400, scale: 1, outPng: dmg1x, tmpDir });
    renderHtmlToPng({ chrome, html: dmgHtml, width: 660, height: 400, scale: 2, outPng: dmg2x, tmpDir });

    // Combine into a single multi-resolution Retina TIFF (compressed with LZW so repo footprint stays tiny).
    const rawTiff = join(tmpDir, "dmg-background-raw.tiff");
    execFileSync("/usr/bin/tiffutil", ["-cathidpicheck", dmg1x, dmg2x, "-out", rawTiff], { stdio: "pipe" });
    execFileSync("/usr/bin/tiffutil", ["-lzw", rawTiff, "-out", dmgTiff], { stdio: "pipe" });

    // 2. Windows NSIS bitmaps (24-bit uncompressed BMP3)
    const nsisSidebarPng = join(tmpDir, "nsis-sidebar.png");
    const nsisHeaderPng = join(tmpDir, "nsis-header.png");
    renderHtmlToPng({
      chrome,
      html: nsisSidebarHtml({ photoUri: sidebarPhotoUri, crownUri, width: 164, height: 314 }),
      width: 164,
      height: 314,
      scale: 2,
      outPng: nsisSidebarPng,
      tmpDir,
    });
    renderHtmlToPng({
      chrome,
      html: nsisHeaderHtml({ iconUri, width: 150, height: 57 }),
      width: 150,
      height: 57,
      scale: 2,
      outPng: nsisHeaderPng,
      tmpDir,
    });
    pngToWinBmp(nsisSidebarPng, join(WIN_DIR, "nsis-sidebar.bmp"), 164, 314);
    pngToWinBmp(nsisHeaderPng, join(WIN_DIR, "nsis-header.bmp"), 150, 57);

    // 3. Windows WiX / MSI bitmaps (493x312 dialog, 493x58 banner, 24-bit uncompressed BMP3)
    const wixDialogPng = join(tmpDir, "wix-dialog.png");
    const wixBannerPng = join(tmpDir, "wix-banner.png");
    renderHtmlToPng({
      chrome,
      html: wixDialogHtml({ photoUri: sidebarPhotoUri, crownUri }),
      width: 493,
      height: 312,
      scale: 2,
      outPng: wixDialogPng,
      tmpDir,
    });
    renderHtmlToPng({
      chrome,
      html: nsisHeaderHtml({ iconUri, width: 493, height: 58 }),
      width: 493,
      height: 58,
      scale: 2,
      outPng: wixBannerPng,
      tmpDir,
    });
    pngToWinBmp(wixDialogPng, join(WIN_DIR, "wix-dialog.bmp"), 493, 312);
    pngToWinBmp(wixBannerPng, join(WIN_DIR, "wix-banner.bmp"), 493, 58);

    console.log("Generated Horizon Dusk installer assets:");
    for (const p of [
      dmg1x,
      dmg2x,
      dmgTiff,
      join(WIN_DIR, "nsis-sidebar.bmp"),
      join(WIN_DIR, "nsis-header.bmp"),
      join(WIN_DIR, "wix-dialog.bmp"),
      join(WIN_DIR, "wix-banner.bmp"),
    ]) {
      console.log(`  - ${p}`);
    }
  } finally {
    rmSync(tmpDir, { recursive: true, force: true });
  }
}

main();
