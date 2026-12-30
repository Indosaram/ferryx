import assert from "node:assert/strict";
import { execFileSync, spawnSync } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

import {
  DEFAULT_DMG_BACKGROUND_TIFF,
  DEFAULT_DMG_VOLUME_ICON,
  DMG_LAYOUT,
  buildDmgDSStoreBuffer,
  buildStyledMacosDmg,
  encodeBinaryPlist,
  encodeIloc,
  encodeMacAliasV2,
  parseHdiutilAttachPlist,
} from "./macos-dmg.mjs";

const REPO_ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..", "..");

test("installer visual assets exist with exact required dimensions and formats", () => {
  const tauriConf = JSON.parse(readFileSync(join(REPO_ROOT, "src-tauri", "tauri.conf.json"), "utf8"));
  const nsis = tauriConf.bundle.windows.nsis;
  const wix = tauriConf.bundle.windows.wix;
  const dmg = tauriConf.bundle.macOS.dmg;

  assert.equal(nsis.installerIcon, "icons/icon.ico");
  assert.equal(nsis.sidebarImage, "windows/installer/nsis-sidebar.bmp");
  assert.equal(nsis.headerImage, "windows/installer/nsis-header.bmp");
  const nsisHooks = readFileSync(join(REPO_ROOT, "src-tauri", nsis.installerHooks), "utf8");
  assert.match(nsisHooks, /^\s*!define\s+MUI_HEADERIMAGE_RIGHT\b/m);
  assert.equal(wix.dialogImagePath, "windows/installer/wix-dialog.bmp");
  assert.equal(wix.bannerPath, "windows/installer/wix-banner.bmp");
  assert.equal(dmg.background, "packaging/macos/dmg-background.png");
  assert.deepEqual(dmg.windowSize, { width: 660, height: 400 });
  assert.deepEqual(dmg.appPosition, { x: DMG_LAYOUT.appPosition.x, y: DMG_LAYOUT.appPosition.y });
  assert.deepEqual(dmg.applicationFolderPosition, {
    x: DMG_LAYOUT.applicationsPosition.x,
    y: DMG_LAYOUT.applicationsPosition.y,
  });

  // Validate 24-bit uncompressed Windows BMP headers (width, height, bpp=24, compression=0)
  const bmpSpecs = [
    ["windows/installer/nsis-sidebar.bmp", 164, 314],
    ["windows/installer/nsis-header.bmp", 150, 57],
    ["windows/installer/wix-dialog.bmp", 493, 312],
    ["windows/installer/wix-banner.bmp", 493, 58],
  ];
  for (const [rel, expectedW, expectedH] of bmpSpecs) {
    const buf = readFileSync(join(REPO_ROOT, "src-tauri", rel));
    assert.equal(buf.toString("ascii", 0, 2), "BM", `${rel} must be a BMP file`);
    assert.equal(buf.readUInt32LE(14), 40, `${rel} must use BITMAPINFOHEADER (BMPv3) for NSIS/WiX compatibility`);
    assert.equal(buf.readInt32LE(18), expectedW, `${rel} width`);
    assert.equal(Math.abs(buf.readInt32LE(22)), expectedH, `${rel} height`);
    assert.equal(buf.readUInt16LE(28), 24, `${rel} must be 24-bit RGB`);
    assert.equal(buf.readUInt32LE(30), 0, `${rel} must be uncompressed (BI_RGB)`);
  }

  // Validate macOS DMG PNG @1x, @2x and HiDPI TIFF exist
  assert.equal(existsSync(DEFAULT_DMG_BACKGROUND_TIFF), true);
  assert.equal(existsSync(DEFAULT_DMG_VOLUME_ICON), true);
  for (const [rel, w, h] of [
    ["packaging/macos/dmg-background.png", 660, 400],
    ["packaging/macos/dmg-background@2x.png", 1320, 800],
  ]) {
    const png = readFileSync(join(REPO_ROOT, "src-tauri", rel));
    assert.equal(png.toString("hex", 0, 8), "89504e470d0a1a0a", `${rel} must be PNG`);
    assert.equal(png.readUInt32BE(16), w, `${rel} width`);
    assert.equal(png.readUInt32BE(20), h, `${rel} height`);
  }
});

test("encodeBinaryPlist produces a valid Apple bplist00 readable by plutil on macOS", () => {
  const buf = encodeBinaryPlist({
    WindowBounds: "{{200, 120}, {660, 428}}",
    ShowToolbar: false,
    SidebarWidth: { __plistInt: 180 },
    iconSize: 112,
    raw: Buffer.from([1, 2, 3, 4]),
  });
  assert.equal(buf.toString("ascii", 0, 8), "bplist00");

  if (process.platform === "darwin") {
    const tmp = mkdtempSync(join(tmpdir(), "ferryx-bplist-"));
    try {
      const p = join(tmp, "test.plist");
      writeFileSync(p, buf);
      execFileSync("/usr/bin/plutil", ["-lint", p], { stdio: "pipe" });
      const xml = execFileSync("/usr/bin/plutil", ["-convert", "xml1", "-o", "-", p], { encoding: "utf8" });
      assert.match(xml, /<key>WindowBounds<\/key>\s*<string>\{\{200, 120\}, \{660, 428\}\}<\/string>/);
      assert.match(xml, /<key>ShowToolbar<\/key>\s*<false\/>/);
      assert.match(xml, /<key>SidebarWidth<\/key>\s*<integer>180<\/integer>/);
      assert.match(xml, /<key>iconSize<\/key>\s*<real>112<\/real>/);
    } finally {
      rmSync(tmp, { recursive: true, force: true });
    }
  }
});

test("encodeMacAliasV2 and buildDmgDSStoreBuffer produce valid Alias v2 and Bud1 .DS_Store", () => {
  const alias = encodeMacAliasV2({
    volumeName: "Ferryx",
    volumeCreationMs: Date.UTC(2026, 11, 30, 5, 0, 0),
    volumeMountPoint: "/Volumes/Ferryx",
    targetName: ".background.tiff",
    targetCnid: 42,
    parentCnid: 2,
  });
  assert.equal(alias.readInt16BE(4), alias.length);
  assert.equal(alias.readInt16BE(6), 2);
  assert.equal(alias.toString("ascii", 42, 44), "H+");

  const dsStore = buildDmgDSStoreBuffer({
    volumeName: "Ferryx",
    volumeMountPoint: "/Volumes/Ferryx",
    volumeCreationMs: Date.UTC(2026, 11, 30, 5, 0, 0),
    backgroundCnid: 42,
  });
  assert.equal(dsStore.readUInt32BE(0), 1);
  assert.equal(dsStore.toString("ascii", 4, 8), "Bud1");
  assert.equal(encodeIloc(174, 186).readUInt32BE(0), 174);
  assert.equal(encodeIloc(174, 186).readUInt32BE(4), 186);
});

test("parseHdiutilAttachPlist parses mount-point and dev-entry", () => {
  const xml = `<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict><key>system-entities</key><array>
  <dict><key>dev-entry</key><string>/dev/disk7</string></dict>
  <dict><key>dev-entry</key><string>/dev/disk7s1</string><key>mount-point</key><string>/Volumes/Ferryx 1</string></dict>
</array></dict></plist>`;
  assert.deepEqual(parseHdiutilAttachPlist(xml), {
    mountPoint: "/Volumes/Ferryx 1",
    devEntry: "/dev/disk7s1",
  });
});

test("buildStyledMacosDmg builds a real mountable Horizon Dusk DMG on macOS", { skip: process.platform !== "darwin" }, () => {
  const tmp = mkdtempSync(join(tmpdir(), "ferryx-real-dmg-"));
  const fakeApp = join(tmp, "Ferryx.app");
  mkdirSync(join(fakeApp, "Contents", "MacOS"), { recursive: true });
  writeFileSync(join(fakeApp, "Contents", "MacOS", "ferryx"), "#!/bin/sh\necho ok\n");
  const dmgPath = join(tmp, "Ferryx_test.dmg");
  const stagingDir = join(tmp, "staging");

  const exec = (command, args, { allowFailure = false } = {}) => {
    const res = spawnSync(command, args, { encoding: "utf8" });
    if (res.error) throw res.error;
    if (res.status !== 0 && !allowFailure) {
      throw new Error(`${command} ${args.join(" ")} failed (${res.status}): ${res.stderr || res.stdout}`);
    }
    return { status: res.status ?? 0, stdout: res.stdout || "", stderr: res.stderr || "" };
  };

  let mountedDev = null;
  try {
    const result = buildStyledMacosDmg({
      appPath: fakeApp,
      dmgPath,
      stagingDir,
      exec,
    });
    assert.equal(result.styled, true);
    assert.equal(existsSync(dmgPath), true);
    assert.equal(existsSync(stagingDir), false);

    // Mount the final compressed UDZO DMG read-only and verify all layout artifacts
    const attach = exec("hdiutil", ["attach", "-nobrowse", "-readonly", "-plist", dmgPath]);
    const { mountPoint, devEntry } = parseHdiutilAttachPlist(attach.stdout);
    mountedDev = devEntry ?? mountPoint;

    assert.equal(existsSync(join(mountPoint, "Ferryx.app", "Contents", "MacOS", "ferryx")), true);
    assert.equal(existsSync(join(mountPoint, ".background.tiff")), true);
    assert.equal(existsSync(join(mountPoint, ".VolumeIcon.icns")), true);
    assert.equal(existsSync(join(mountPoint, ".DS_Store")), true);

    const finderInfo = exec("xattr", ["-px", "com.apple.FinderInfo", mountPoint]).stdout.replace(/\s+/g, "").toLowerCase();
    assert.equal(finderInfo.slice(16, 20), "0400", "volume root must carry kHasCustomIcon flag");

    // Verify with ds_store + mac_alias if Python's dmgbuild libraries are installed
    const pyCheck = spawnSync(
      "python3",
      [
        "-c",
        `import sys
from ds_store import DSStore
from mac_alias import Alias
with DSStore.open(sys.argv[1], "r") as d:
    bwsp = d["."]["bwsp"]
    icvp = d["."]["icvp"]
    assert bwsp["WindowBounds"] == "{{200, 120}, {660, 428}}", bwsp
    assert bwsp["ShowToolbar"] is False
    assert icvp["backgroundType"] == 2
    assert icvp["iconSize"] == 112.0
    alias = Alias.from_bytes(icvp["backgroundImageAlias"])
    assert alias.target.filename == ".background.tiff", alias.target
    assert d["Ferryx.app"]["Iloc"] == (174, 186), d["Ferryx.app"]["Iloc"]
    assert d["Applications"]["Iloc"] == (486, 186), d["Applications"]["Iloc"]
print("DS_STORE_VERIFIED")`,
        join(mountPoint, ".DS_Store"),
      ],
      { encoding: "utf8" },
    );
    if (pyCheck.status === 0) {
      assert.match(pyCheck.stdout, /DS_STORE_VERIFIED/);
    } else if (!/ModuleNotFoundError/.test(pyCheck.stderr)) {
      assert.fail(`Python ds_store verification failed:\n${pyCheck.stderr}`);
    }
  } finally {
    if (mountedDev) {
      spawnSync("hdiutil", ["detach", "-force", mountedDev], { stdio: "ignore" });
    }
    rmSync(tmp, { recursive: true, force: true });
  }
});
