#!/usr/bin/env bun
/**
 * Moves the fap runtime pin (src-tauri/resources/fap/pin.json).
 *
 * Usage:
 *   bun scripts/bump-fap.mjs [--bun-tag bun-vX.Y.Z] [--fap-commit <40-hex sha>] [--dry-run]
 *
 * A part whose flag is absent keeps its pin. Every bun asset is downloaded and must match the
 * release's SHASUMS256.txt; bun older than 1.5.0 is refused (fap-drivers needs it). Review the
 * upstream changes and licence before committing; nothing is committed here.
 */
import { writeFileSync } from "node:fs";
import { resolve } from "node:path";
import { fileURLToPath } from "node:url";

import { PIN_PATH, bunAssetUrl, bunLicenseUrl, fapArchiveUrl, readPin } from "./fetch-fap.mjs";
import { sha256, verifyBunArchive } from "./lib/pinned-archive.mjs";

export function parseArgs(argv) {
  const options = { bunTag: null, fapCommit: null, dryRun: false };
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === "--bun-tag") options.bunTag = argv[++i] ?? "";
    else if (arg === "--fap-commit") options.fapCommit = argv[++i] ?? "";
    else if (arg === "--dry-run") options.dryRun = true;
    else throw new Error(`unknown argument ${arg}`);
  }
  if (options.bunTag !== null) {
    const version = /^bun-v(\d+)\.(\d+)\.\d+$/.exec(options.bunTag);
    if (!version) throw new Error("--bun-tag needs a bun-vX.Y.Z tag");
    const [major, minor] = [Number(version[1]), Number(version[2])];
    if (major < 1 || (major === 1 && minor < 5)) throw new Error(`fap-drivers needs bun 1.5.0 or newer, not ${options.bunTag}`);
  }
  if (options.fapCommit !== null && !/^[0-9a-f]{40}$/.test(options.fapCommit)) {
    throw new Error("--fap-commit needs a full 40-character commit sha");
  }
  if (options.bunTag === null && options.fapCommit === null) throw new Error("pass --bun-tag and/or --fap-commit");
  return options;
}

async function httpDownload(url) {
  const response = await fetch(url, { redirect: "follow" });
  if (!response.ok) throw new Error(`GET ${url} failed: HTTP ${response.status}`);
  return Buffer.from(await response.arrayBuffer());
}

/** The pin with the requested parts moved, every new hash taken from the downloaded bytes. */
export async function bumpedPin({ pin, bunTag, fapCommit, download = httpDownload }) {
  const next = structuredClone(pin);
  if (fapCommit) {
    next.fapDrivers.commit = fapCommit;
    next.fapDrivers.sha256 = sha256(await download(fapArchiveUrl(next)));
  }
  if (bunTag) {
    next.bun.tag = bunTag;
    const shasums = (await download(bunAssetUrl(next, "SHASUMS256.txt"))).toString("utf8");
    for (const [triple, asset] of Object.entries(next.bun.assets)) {
      const archive = await download(bunAssetUrl(next, asset.name));
      asset.sha256 = sha256(archive);
      verifyBunArchive({ archive, shasums, pin: next, triple });
    }
    next.bun.licenseSha256 = sha256(await download(bunLicenseUrl(next)));
  }
  return next;
}

export async function main(argv = process.argv.slice(2), { pinPath = PIN_PATH, download = httpDownload, log = console.log } = {}) {
  const options = parseArgs(argv);
  const next = await bumpedPin({ pin: readPin(pinPath), ...options, download });
  const text = `${JSON.stringify(next, null, 2)}\n`;
  if (options.dryRun) log(text);
  else {
    writeFileSync(pinPath, text);
    log(`updated ${pinPath}; review and commit it`);
  }
  return next;
}

const invokedDirectly = process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url);
if (invokedDirectly) {
  main().catch((error) => {
    console.error(`bump-fap: ${error.message}`);
    process.exit(1);
  });
}
