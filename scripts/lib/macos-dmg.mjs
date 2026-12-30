/**
 * Headless macOS DMG layout and styling builder (zero external dependencies, no Finder GUI).
 *
 * Production macOS releases run over SSH without an Aqua/Finder session, where AppleScript-based
 * DMG scripts fail. This module builds a Finder-styled HFS+ disk image directly from Node.js:
 *   - `.background.tiff` (HiDPI @1x/@2x Retina background image)
 *   - `.VolumeIcon.icns` + `com.apple.FinderInfo` `kHasCustomIcon` (0x0400) on the volume root
 *   - `.DS_Store` (`Bud1` B-tree) with `bwsp` (window bounds/chrome), `icvl` (`icnv`),
 *     `icvp` (icon size, text size, `backgroundType=2`, Mac `Alias v2` to `.background.tiff`),
 *     `vSrn`, and `Iloc` coordinates for `Ferryx.app` and `Applications`.
 */
import {
  copyFileSync,
  existsSync,
  rmSync,
  statSync,
  writeFileSync,
} from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const REPO_ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..", "..");

export const DEFAULT_DMG_BACKGROUND_TIFF = join(
  REPO_ROOT,
  "src-tauri",
  "packaging",
  "macos",
  "dmg-background.tiff",
);
export const DEFAULT_DMG_VOLUME_ICON = join(
  REPO_ROOT,
  "src-tauri",
  "icons",
  "icon.icns",
);

/**
 * Shared Horizon Dusk DMG window layout (kept in sync with src-tauri/tauri.conf.json).
 * Finder's `WindowBounds` specifies the full window frame including the ~28px titlebar;
 * content area is 660x400 matching dmg-background.tiff (@1x 660x400, @2x 1320x800).
 */
export const DMG_LAYOUT = Object.freeze({
  volumeName: "Ferryx",
  backgroundFileName: ".background.tiff",
  windowX: 200,
  windowY: 120,
  windowWidth: 660,
  windowHeight: 428,
  iconSize: 112,
  textSize: 13,
  gridSpacing: 100,
  fallbackRgb: Object.freeze({ r: 0.075, g: 0.067, b: 0.11 }),
  appPosition: Object.freeze({ x: 174, y: 186 }),
  applicationsPosition: Object.freeze({ x: 486, y: 186 }),
});

/** 32-byte FinderInfo with kHasCustomIcon (0x0400) set in flags at offset 8. */
export const CUSTOM_ICON_FINDER_INFO_HEX =
  "0000000000000000040000000000000000000000000000000000000000000000";

const MAC_EPOCH_MS = Date.UTC(1904, 0, 1, 0, 0, 0);

function padEven(buf) {
  return buf.length % 2 === 1 ? Buffer.concat([buf, Buffer.alloc(1)]) : buf;
}

function pascalString(text, totalBytes) {
  const encoded = Buffer.from(text, "utf8").subarray(0, totalBytes - 1);
  const out = Buffer.alloc(totalBytes);
  out[0] = encoded.length;
  encoded.copy(out, 1);
  return out;
}

function aliasTag(tag, payload) {
  const header = Buffer.alloc(4);
  header.writeInt16BE(tag, 0);
  header.writeInt16BE(payload.length, 2);
  return Buffer.concat([header, padEven(payload)]);
}

function utf16be(str) {
  const out = Buffer.alloc(str.length * 2);
  for (let i = 0; i < str.length; i += 1) {
    out.writeUInt16BE(str.charCodeAt(i), i * 2);
  }
  return out;
}

function macSeconds(ms) {
  return Math.max(0, (ms - MAC_EPOCH_MS) / 1000);
}

/**
 * Encodes a Mac OS Alias Manager v2 binary record pointing at a file in a mounted HFS+ volume.
 * Compatible with macOS Finder `icvp.backgroundImageAlias` and `mac_alias.Alias.from_bytes()`.
 */
export function encodeMacAliasV2({
  volumeName,
  volumeCreationMs,
  volumeMountPoint,
  targetName,
  targetCnid,
  parentCnid = 2,
  targetCreationMs = volumeCreationMs,
}) {
  const volSec = macSeconds(volumeCreationMs);
  const fileSec = macSeconds(targetCreationMs);

  const carbonVol = volumeName.replaceAll(":", "/");
  const carbonFile = targetName.replaceAll(":", "/");

  // 8-byte header (recsize patched at the end) + 142-byte v2 fixed body = 150 bytes.
  const fixed = Buffer.alloc(150);
  let off = 0;
  // appinfo (4 bytes zero), recsize (2 bytes placeholder), version = 2
  off += 4;
  off += 2;
  fixed.writeInt16BE(2, off);
  off += 2;
  // kind = 0 (file)
  fixed.writeInt16BE(0, off);
  off += 2;
  pascalString(carbonVol, 28).copy(fixed, off);
  off += 28;
  fixed.writeUInt32BE(Math.floor(volSec) >>> 0, off);
  off += 4;
  fixed.write("H+", off, 2, "ascii");
  off += 2;
  // diskType = 0 (fixed disk)
  fixed.writeInt16BE(0, off);
  off += 2;
  fixed.writeUInt32BE(parentCnid >>> 0, off);
  off += 4;
  pascalString(carbonFile, 64).copy(fixed, off);
  off += 64;
  fixed.writeUInt32BE(targetCnid >>> 0, off);
  off += 4;
  fixed.writeUInt32BE(Math.floor(fileSec) >>> 0, off);
  off += 4;
  // creatorCode (4), typeCode (4) left zero
  off += 8;
  // levelsFrom = -1, levelsTo = -1
  fixed.writeInt16BE(-1, off);
  off += 2;
  fixed.writeInt16BE(-1, off);
  off += 2;
  // volattrs (4), volfsid (2), reserved (10) left zero

  const parts = [fixed];

  // Tag 0: Carbon folder name (volume root)
  parts.push(aliasTag(0, Buffer.from(carbonVol, "utf8")));

  // Tag 16 & 17: High-res volume & file creation dates (1/65536 sec since 1904)
  const hrVol = Buffer.alloc(8);
  hrVol.writeBigUInt64BE(BigInt(Math.round(volSec * 65536)), 0);
  parts.push(aliasTag(16, hrVol));

  const hrFile = Buffer.alloc(8);
  hrFile.writeBigUInt64BE(BigInt(Math.round(fileSec * 65536)), 0);
  parts.push(aliasTag(17, hrFile));

  // Tag 2: Carbon path "<Volume>:<File>"
  parts.push(aliasTag(2, Buffer.from(`${carbonVol}:${carbonFile}`, "utf8")));

  // Tag 14: Unicode filename (uint16 char count + UTF-16BE)
  const uFile = utf16be(targetName.replaceAll(":", "/"));
  const uFileBuf = Buffer.alloc(2 + uFile.length);
  uFileBuf.writeUInt16BE(targetName.length, 0);
  uFile.copy(uFileBuf, 2);
  parts.push(aliasTag(14, uFileBuf));

  // Tag 15: Unicode volume name
  const uVol = utf16be(volumeName.replaceAll(":", "/"));
  const uVolBuf = Buffer.alloc(2 + uVol.length);
  uVolBuf.writeUInt16BE(volumeName.length, 0);
  uVol.copy(uVolBuf, 2);
  parts.push(aliasTag(15, uVolBuf));

  // Tag 18: POSIX path relative to volume mountpoint
  parts.push(aliasTag(18, Buffer.from(`/${targetName}`, "utf8")));

  // Tag 19: POSIX path to mountpoint
  parts.push(aliasTag(19, Buffer.from(volumeMountPoint, "utf8")));

  // End marker (-1, 0)
  const endTag = Buffer.alloc(4);
  endTag.writeInt16BE(-1, 0);
  endTag.writeInt16BE(0, 2);
  parts.push(endTag);

  const result = Buffer.concat(parts);
  result.writeInt16BE(result.length, 4);
  return result;
}

/**
 * Minimal pure-Node Apple binary plist (`bplist00`) encoder supporting the types needed
 * by Finder `.DS_Store` (`bwsp` and `icvp`): plain objects (dicts), strings, booleans,
 * integers (`{ __plistInt: n }`), IEEE-754 doubles (numbers), and Buffers (`data`).
 */
export function encodeBinaryPlist(rootValue) {
  const objects = [];

  function writeIntHeader(typeNibble, length) {
    if (length < 15) {
      return Buffer.from([(typeNibble << 4) | length]);
    }
    let sizeCode;
    let countBuf;
    if (length <= 0xff) {
      sizeCode = 0;
      countBuf = Buffer.from([length]);
    } else if (length <= 0xffff) {
      sizeCode = 1;
      countBuf = Buffer.alloc(2);
      countBuf.writeUInt16BE(length, 0);
    } else {
      sizeCode = 2;
      countBuf = Buffer.alloc(4);
      countBuf.writeUInt32BE(length, 0);
    }
    return Buffer.concat([Buffer.from([(typeNibble << 4) | 0x0f, 0x10 | sizeCode]), countBuf]);
  }

  function addObject(val) {
    const idx = objects.length;
    objects.push(null);

    if (typeof val === "boolean") {
      objects[idx] = Buffer.from([val ? 0x09 : 0x08]);
      return idx;
    }
    if (val && typeof val === "object" && "__plistInt" in val) {
      const n = val.__plistInt;
      if (n >= 0 && n <= 0xff) {
        objects[idx] = Buffer.from([0x10, n]);
      } else if (n >= 0 && n <= 0xffff) {
        const b = Buffer.alloc(3);
        b[0] = 0x11;
        b.writeUInt16BE(n, 1);
        objects[idx] = b;
      } else {
        const b = Buffer.alloc(5);
        b[0] = 0x12;
        b.writeInt32BE(n, 1);
        objects[idx] = b;
      }
      return idx;
    }
    if (typeof val === "number") {
      const b = Buffer.alloc(9);
      b[0] = 0x23; // 64-bit IEEE-754 double
      b.writeDoubleBE(val, 1);
      objects[idx] = b;
      return idx;
    }
    if (typeof val === "string") {
      const isAscii = /^[\x00-\x7f]*$/.test(val);
      if (isAscii) {
        const payload = Buffer.from(val, "ascii");
        objects[idx] = Buffer.concat([writeIntHeader(0x5, payload.length), payload]);
      } else {
        const payload = utf16be(val);
        objects[idx] = Buffer.concat([writeIntHeader(0x6, val.length), payload]);
      }
      return idx;
    }
    if (Buffer.isBuffer(val)) {
      objects[idx] = Buffer.concat([writeIntHeader(0x4, val.length), val]);
      return idx;
    }
    if (val && typeof val === "object" && !Array.isArray(val)) {
      const keys = Object.keys(val).sort();
      const keyRefs = keys.map((k) => addObject(k));
      const valRefs = keys.map((k) => addObject(val[k]));
      objects[idx] = { kind: "dict", keyRefs, valRefs };
      return idx;
    }
    throw new Error(`Unsupported bplist value type: ${typeof val}`);
  }

  addObject(rootValue);

  const objectRefSize = objects.length < 256 ? 1 : 2;
  const serialized = objects.map((obj) => {
    if (Buffer.isBuffer(obj)) return obj;
    if (obj.kind === "dict") {
      const header = writeIntHeader(0xd, obj.keyRefs.length);
      const refs = Buffer.alloc(obj.keyRefs.length * 2 * objectRefSize);
      let pos = 0;
      for (const ref of [...obj.keyRefs, ...obj.valRefs]) {
        if (objectRefSize === 1) refs.writeUInt8(ref, pos);
        else refs.writeUInt16BE(ref, pos);
        pos += objectRefSize;
      }
      return Buffer.concat([header, refs]);
    }
    throw new Error("Unexpected bplist object placeholder");
  });

  const magic = Buffer.from("bplist00", "ascii");
  const offsets = [];
  let cursor = magic.length;
  for (const buf of serialized) {
    offsets.push(cursor);
    cursor += buf.length;
  }

  const offsetTableOffset = cursor;
  const offsetIntSize = offsetTableOffset < 256 ? 1 : offsetTableOffset < 65536 ? 2 : 4;
  const offsetTable = Buffer.alloc(offsets.length * offsetIntSize);
  for (let i = 0; i < offsets.length; i += 1) {
    if (offsetIntSize === 1) offsetTable.writeUInt8(offsets[i], i);
    else if (offsetIntSize === 2) offsetTable.writeUInt16BE(offsets[i], i * 2);
    else offsetTable.writeUInt32BE(offsets[i], i * 4);
  }

  const trailer = Buffer.alloc(32);
  trailer[6] = offsetIntSize;
  trailer[7] = objectRefSize;
  trailer.writeBigUInt64BE(BigInt(objects.length), 8);
  trailer.writeBigUInt64BE(0n, 16); // topObject = 0
  trailer.writeBigUInt64BE(BigInt(offsetTableOffset), 24);

  return Buffer.concat([magic, ...serialized, offsetTable, trailer]);
}

/** Encodes a Finder `Iloc` icon-coordinate record (16 bytes). */
export function encodeIloc(x, y) {
  const buf = Buffer.alloc(16);
  buf.writeUInt32BE(Math.round(x) >>> 0, 0);
  buf.writeUInt32BE(Math.round(y) >>> 0, 4);
  buf.writeUInt32BE(0xffffffff, 8);
  buf.writeUInt32BE(0xffff0000, 12);
  return buf;
}

function encodeDSStoreEntry(entry) {
  const nameBuf = utf16be(entry.filename);
  const head = Buffer.alloc(4 + nameBuf.length + 8);
  head.writeUInt32BE(entry.filename.length, 0);
  nameBuf.copy(head, 4);
  head.write(entry.code, 4 + nameBuf.length, 4, "ascii");
  head.write(entry.type, 4 + nameBuf.length + 4, 4, "ascii");

  if (entry.type === "long") {
    const val = Buffer.alloc(4);
    val.writeUInt32BE(entry.value >>> 0, 0);
    return Buffer.concat([head, val]);
  }
  if (entry.type === "type") {
    return Buffer.concat([head, Buffer.from(entry.value, "ascii").subarray(0, 4)]);
  }
  if (entry.type === "blob") {
    const len = Buffer.alloc(4);
    len.writeUInt32BE(entry.value.length >>> 0, 0);
    return Buffer.concat([head, len, entry.value]);
  }
  throw new Error(`Unsupported .DS_Store entry type: ${entry.type}`);
}

/**
 * Encodes a valid single-leaf Apple `Bud1` `.DS_Store` file.
 * Entries are sorted by case-insensitive filename then 4-byte code per Finder's B-tree order.
 */
export function encodeDSStore(rawEntries) {
  const entries = [...rawEntries].sort((a, b) => {
    const af = a.filename.toLowerCase();
    const bf = b.filename.toLowerCase();
    if (af !== bf) return af < bf ? -1 : 1;
    return a.code < b.code ? -1 : a.code > b.code ? 1 : 0;
  });

  const encodedEntries = entries.map(encodeDSStoreEntry);
  const leafPayloadLen = 8 + encodedEntries.reduce((sum, b) => sum + b.length, 0);
  const pageSize = 4096;
  if (leafPayloadLen > pageSize) {
    throw new Error(`.DS_Store entries exceed single 4096-byte leaf (${leafPayloadLen} bytes)`);
  }

  // Buddy allocator layout (file offsets = 4 + buddy offset):
  //   Block 0: allocator root   @ offset 2048 (width 11, size 2048)
  //   Block 1: DSDB superblock  @ offset 32   (width 5,  size 32)
  //   Block 2: B-tree leaf root @ offset 4096 (width 12, size 4096)
  const totalFileSize = 4 + 8192;
  const file = Buffer.alloc(totalFileSize);

  // Root block content:
  //   count(4)=3, unknown(4)=0, 256*4 offsets, tocCount(4)=1, tocEntry("DSDB" -> 1: 9 bytes), freeLists(32)
  const rootParts = [];
  const blockTable = Buffer.alloc(8 + 256 * 4);
  blockTable.writeUInt32BE(3, 0); // 3 allocated blocks
  blockTable.writeUInt32BE(0, 4);
  blockTable.writeUInt32BE(2048 | 11, 8); // Block 0: root
  blockTable.writeUInt32BE(32 | 5, 12); // Block 1: DSDB superblock
  blockTable.writeUInt32BE(4096 | 12, 16); // Block 2: B-tree root leaf
  rootParts.push(blockTable);

  const toc = Buffer.alloc(4 + 1 + 4 + 4);
  toc.writeUInt32BE(1, 0); // 1 TOC entry
  toc.writeUInt8(4, 4); // "DSDB".length
  toc.write("DSDB", 5, 4, "ascii");
  toc.writeUInt32BE(1, 9); // block index 1
  rootParts.push(toc);

  // Free lists for buddy widths 0..31:
  // Allocated: 0..31 (header, width 5), 32..63 (block 1, width 5), 2048..4095 (block 0, width 11),
  // 4096..8191 (block 2, width 12). Free: widths 6..10 and 13..30 (1 block at 2^w each).
  for (let w = 0; w < 32; w += 1) {
    if ((w >= 6 && w <= 10) || (w >= 13 && w <= 30)) {
      const fl = Buffer.alloc(8);
      fl.writeUInt32BE(1, 0);
      fl.writeUInt32BE((1 << w) >>> 0, 4);
      rootParts.push(fl);
    } else {
      rootParts.push(Buffer.alloc(4));
    }
  }
  const rootBuf = Buffer.concat(rootParts);

  // File header (36 bytes at file offset 0)
  file.writeUInt32BE(1, 0);
  file.write("Bud1", 4, 4, "ascii");
  file.writeUInt32BE(2048, 8);
  file.writeUInt32BE(rootBuf.length, 12);
  file.writeUInt32BE(2048, 16);
  Buffer.from("0000100c000000870000200b00000000", "hex").copy(file, 20);

  // Block 1 (DSDB superblock at file offset 4 + 32 = 36)
  const superOff = 4 + 32;
  file.writeUInt32BE(2, superOff); // root node = block 2
  file.writeUInt32BE(0, superOff + 4); // levels = 0 (root is leaf)
  file.writeUInt32BE(entries.length, superOff + 8);
  file.writeUInt32BE(1, superOff + 12); // node count = 1
  file.writeUInt32BE(pageSize, superOff + 16);

  // Block 0 (allocator root at file offset 4 + 2048 = 2052)
  rootBuf.copy(file, 4 + 2048);

  // Block 2 (B-tree leaf node at file offset 4 + 4096 = 4100)
  let leafOff = 4 + 4096;
  file.writeUInt32BE(0, leafOff); // next_node = 0 (leaf)
  leafOff += 4;
  file.writeUInt32BE(entries.length, leafOff);
  leafOff += 4;
  for (const rec of encodedEntries) {
    rec.copy(file, leafOff);
    leafOff += rec.length;
  }

  return file;
}

/**
 * Builds the complete `.DS_Store` buffer for a mounted Ferryx DMG volume.
 */
export function buildDmgDSStoreBuffer({
  volumeName = DMG_LAYOUT.volumeName,
  volumeMountPoint,
  volumeCreationMs,
  backgroundFileName = DMG_LAYOUT.backgroundFileName,
  backgroundCnid,
  backgroundCreationMs = volumeCreationMs,
  parentCnid = 2,
  layout = DMG_LAYOUT,
}) {
  const windowBounds = `{{${layout.windowX}, ${layout.windowY}}, {${layout.windowWidth}, ${layout.windowHeight}}}`;
  const bwsp = encodeBinaryPlist({
    ContainerShowSidebar: false,
    PreviewPaneVisibility: false,
    ShowPathbar: false,
    ShowSidebar: false,
    ShowStatusBar: false,
    ShowTabView: false,
    ShowToolbar: false,
    SidebarWidth: { __plistInt: 180 },
    WindowBounds: windowBounds,
  });

  const bgAlias = encodeMacAliasV2({
    volumeName,
    volumeCreationMs,
    volumeMountPoint,
    targetName: backgroundFileName,
    targetCnid: backgroundCnid,
    parentCnid,
    targetCreationMs: backgroundCreationMs,
  });

  const icvp = encodeBinaryPlist({
    arrangeBy: "none",
    backgroundColorBlue: layout.fallbackRgb.b,
    backgroundColorGreen: layout.fallbackRgb.g,
    backgroundColorRed: layout.fallbackRgb.r,
    backgroundImageAlias: bgAlias,
    backgroundType: { __plistInt: 2 },
    gridOffsetX: 0,
    gridOffsetY: 0,
    gridSpacing: layout.gridSpacing,
    iconSize: layout.iconSize,
    labelOnBottom: true,
    scrollPositionX: 0,
    scrollPositionY: 0,
    showIconPreview: false,
    showItemInfo: false,
    textSize: layout.textSize,
    viewOptionsVersion: { __plistInt: 1 },
  });

  return encodeDSStore([
    { filename: ".", code: "bwsp", type: "blob", value: bwsp },
    { filename: ".", code: "icvl", type: "type", value: "icnv" },
    { filename: ".", code: "icvp", type: "blob", value: icvp },
    { filename: ".", code: "vSrn", type: "long", value: 1 },
    {
      filename: "Applications",
      code: "Iloc",
      type: "blob",
      value: encodeIloc(layout.applicationsPosition.x, layout.applicationsPosition.y),
    },
    {
      filename: "Ferryx.app",
      code: "Iloc",
      type: "blob",
      value: encodeIloc(layout.appPosition.x, layout.appPosition.y),
    },
  ]);
}

/**
 * Extracts `dev-entry` and `mount-point` from `hdiutil attach -plist` XML output.
 */
export function parseHdiutilAttachPlist(plistXml) {
  const dicts = plistXml.match(/<dict>[\s\S]*?<\/dict>/g) ?? [];
  for (const dict of dicts) {
    const mountMatch = dict.match(/<key>mount-point<\/key>\s*<string>([^<]+)<\/string>/);
    if (!mountMatch) continue;
    const devMatch = dict.match(/<key>dev-entry<\/key>\s*<string>([^<]+)<\/string>/);
    return {
      mountPoint: mountMatch[1].trim(),
      devEntry: devMatch ? devMatch[1].trim() : null,
    };
  }
  throw new Error(`Could not find mount-point in hdiutil attach plist output:\n${plistXml.slice(0, 600)}`);
}

/**
 * Builds a styled, headless, Retina-ready macOS DMG (`UDZO`) from a finalized `.app` bundle.
 *
 * Uses a writable `UDRW` pass so `.DS_Store` encodes the live HFS+ CNID of `.background.tiff`
 * and sets the volume custom-icon flag (`com.apple.FinderInfo`) without touching Finder GUI.
 */
export function buildStyledMacosDmg({
  appPath,
  dmgPath,
  stagingDir,
  volumeName = DMG_LAYOUT.volumeName,
  backgroundPath = DEFAULT_DMG_BACKGROUND_TIFF,
  volumeIconPath = DEFAULT_DMG_VOLUME_ICON,
  layout = DMG_LAYOUT,
  exec,
}) {
  const appName = "Ferryx.app";
  const bgFileName = layout.backgroundFileName ?? DMG_LAYOUT.backgroundFileName;
  const hasBackground = Boolean(backgroundPath) && existsSync(backgroundPath);
  const hasVolumeIcon = Boolean(volumeIconPath) && existsSync(volumeIconPath);
  const rwDmgPath = `${dmgPath}.rw.dmg`;

  exec("rm", ["-rf", stagingDir]);
  exec("mkdir", ["-p", stagingDir]);
  exec("ditto", [appPath, join(stagingDir, appName)]);
  exec("ln", ["-s", "/Applications", join(stagingDir, "Applications")]);

  if (hasBackground) {
    copyFileSync(backgroundPath, join(stagingDir, bgFileName));
  }
  if (hasVolumeIcon) {
    copyFileSync(volumeIconPath, join(stagingDir, ".VolumeIcon.icns"));
  }
  // Reserve space inside the HFS+ volume before `hdiutil create -srcfolder` sizes the image
  // so overwriting `.DS_Store` on the mounted volume never runs out of free blocks.
  if (hasBackground) {
    writeFileSync(join(stagingDir, ".DS_Store"), Buffer.alloc(16384));
  }

  exec("rm", ["-f", rwDmgPath]);
  exec("rm", ["-f", dmgPath]);

  if (!hasBackground) {
    exec("hdiutil", [
      "create",
      "-volname",
      volumeName,
      "-srcfolder",
      stagingDir,
      "-fs",
      "HFS+",
      "-format",
      "UDZO",
      "-ov",
      dmgPath,
    ]);
    exec("rm", ["-rf", stagingDir]);
    return { dmgPath, volumeName, styled: false };
  }

  let attachedDev = null;
  try {
    exec("hdiutil", [
      "create",
      "-volname",
      volumeName,
      "-srcfolder",
      stagingDir,
      "-fs",
      "HFS+",
      "-format",
      "UDRW",
      "-ov",
      rwDmgPath,
    ]);

    const attach = exec("hdiutil", [
      "attach",
      "-nobrowse",
      "-readwrite",
      "-owners",
      "off",
      "-plist",
      rwDmgPath,
    ]);
    const { mountPoint, devEntry } = parseHdiutilAttachPlist(attach.stdout);
    attachedDev = devEntry ?? mountPoint;

    const volStat = statSync(mountPoint);
    const bgPathOnVol = join(mountPoint, bgFileName);
    const bgStat = statSync(bgPathOnVol);

    const dsStoreBuf = buildDmgDSStoreBuffer({
      volumeName,
      volumeMountPoint: mountPoint,
      volumeCreationMs: volStat.birthtimeMs || volStat.ctimeMs || Date.now(),
      backgroundFileName: bgFileName,
      backgroundCnid: bgStat.ino,
      backgroundCreationMs: bgStat.birthtimeMs || bgStat.ctimeMs || Date.now(),
      parentCnid: volStat.ino || 2,
      layout,
    });
    writeFileSync(join(mountPoint, ".DS_Store"), dsStoreBuf);

    // Hide dotfiles cleanly via BSD hidden flag and mark volume root with kHasCustomIcon.
    exec("chflags", ["hidden", bgPathOnVol], { allowFailure: true });
    if (hasVolumeIcon) {
      const iconOnVol = join(mountPoint, ".VolumeIcon.icns");
      exec("chflags", ["hidden", iconOnVol], { allowFailure: true });
      exec("xattr", ["-wx", "com.apple.FinderInfo", CUSTOM_ICON_FINDER_INFO_HEX, mountPoint]);
    }

    // Remove Spotlight/trash artifacts if macOS touched the mounted volume.
    rmSync(join(mountPoint, ".Trashes"), { recursive: true, force: true });

    const detach = exec("hdiutil", ["detach", attachedDev], { allowFailure: true });
    if (detach.status !== 0) {
      exec("hdiutil", ["detach", "-force", attachedDev]);
    }
    attachedDev = null;

    exec("hdiutil", [
      "convert",
      rwDmgPath,
      "-format",
      "UDZO",
      "-imagekey",
      "zlib-level=9",
      "-ov",
      "-o",
      dmgPath,
    ]);
  } finally {
    if (attachedDev) {
      try {
        exec("hdiutil", ["detach", "-force", attachedDev], { allowFailure: true });
      } catch {}
    }
    exec("rm", ["-f", rwDmgPath]);
    exec("rm", ["-rf", stagingDir]);
  }

  return { dmgPath, volumeName, styled: true };
}
