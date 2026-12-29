#!/usr/bin/env bun
/**
 * Fetches the pinned fap-drivers source and the pinned Bun that runs it (>= 1.5.0) into
 * src-tauri/resources/fap/payload, which the macOS and Linux tauri configs bundle as the `fap`
 * resource dir. Windows ships nothing: fap-drivers needs unix sockets and /bin/sh.
 *
 * Verified against src-tauri/resources/fap/pin.json:
 * - fap-drivers: the GitHub source archive of the pinned commit, by sha256.
 * - bun: oven-sh/bun release zip, by sha256 AND the release's SHASUMS256.txt line.
 * - bun's LICENSE.md at the pinned tag, by sha256.
 *
 * Layout per triple:
 *   payload/<triple>/bun/bun
 *   payload/<triple>/fap-drivers/   the whole source tree (LICENSE, THIRD_PARTY_NOTICES.md, scripts/)
 *   payload/<triple>/licenses/bun-LICENSE.md
 *   payload/<triple>/fetch.json     stamp of what was verified; a matching stamp skips the download
 *
 * Usage:
 *   bun scripts/fetch-fap.mjs                  host triple
 *   bun scripts/fetch-fap.mjs --target <triple> [--target ...]
 *   bun scripts/fetch-fap.mjs --from-env       TAURI_ENV_TARGET_TRIPLE (tauri before* hooks), else host
 *   --prune   remove other triples from payload (release builds ship exactly their target)
 *   --check   verify the stamps/files only; never download
 *   bun scripts/fetch-fap.mjs --verify-linux <AppImage> <deb>   release check of the built packages
 */
import { execFileSync } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, renameSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

import { extractZip, hostTriple, pruneOthers, sha256, verifyBunArchive } from "./lib/pinned-archive.mjs";

const REPO_ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..");
export const FAP_RESOURCE_DIR = join(REPO_ROOT, "src-tauri", "resources", "fap");
export const PIN_PATH = join(FAP_RESOURCE_DIR, "pin.json");
export const DEFAULT_DEST = join(FAP_RESOURCE_DIR, "payload");
const STAMP = "fetch.json";

/** Files a shipped `<triple>` dir must hold, relative to it. */
export const REQUIRED_FILES = [
  "bun/bun",
  "fap-drivers/scripts/cli.ts",
  "fap-drivers/LICENSE",
  "fap-drivers/THIRD_PARTY_NOTICES.md",
  "licenses/bun-LICENSE.md",
  STAMP,
];

export function readPin(path = PIN_PATH) {
  const pin = JSON.parse(readFileSync(path, "utf8"));
  if (pin.schemaVersion !== 1 || !pin.fapDrivers?.commit || !pin.bun?.assets) {
    throw new Error(`unsupported fap pin file ${path}`);
  }
  return pin;
}

export function fapArchiveUrl(pin) {
  return `https://github.com/${pin.fapDrivers.repo}/archive/${pin.fapDrivers.commit}.tar.gz`;
}

export function bunAssetUrl(pin, name) {
  return `https://github.com/${pin.bun.repo}/releases/download/${pin.bun.tag}/${name}`;
}

export function bunLicenseUrl(pin) {
  return `https://raw.githubusercontent.com/${pin.bun.repo}/${pin.bun.tag}/LICENSE.md`;
}

/** The requested triples that ship the runtime; Windows ships none, any other unpinned one is an error. */
export function resolveTargets(requested, pin, log = console.log) {
  const triples = [];
  for (const triple of requested) {
    if (triple.includes("windows")) {
      log(`fap runtime is not shipped on Windows; nothing to fetch for ${triple}`);
      continue;
    }
    if (!pin.bun.assets[triple]) throw new Error(`no pinned bun asset for target ${triple}`);
    if (!triples.includes(triple)) triples.push(triple);
  }
  return triples;
}

export function parseArgs(argv, env = process.env) {
  const options = { targets: [], prune: false, check: false, dest: DEFAULT_DEST };
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === "--target") options.targets.push(argv[++i]);
    else if (arg === "--from-env") options.targets.push(env.TAURI_ENV_TARGET_TRIPLE || hostTriple());
    else if (arg === "--prune") options.prune = true;
    else if (arg === "--check") options.check = true;
    else if (arg === "--dest") options.dest = resolve(argv[++i]);
    else throw new Error(`unknown argument ${arg}`);
  }
  if (options.targets.some((target) => !target)) throw new Error("--target needs a value");
  if (options.targets.length === 0) options.targets.push(hostTriple());
  return options;
}

export function expectedStamp(pin, triple) {
  return {
    fapDrivers: { commit: pin.fapDrivers.commit, sha256: pin.fapDrivers.sha256 },
    bun: { tag: pin.bun.tag, asset: pin.bun.assets[triple].name, sha256: pin.bun.assets[triple].sha256 },
  };
}

/** Throws unless `<resourceDir>/<triple>` holds the whole runtime and its licence notices. */
export function verifyFapResources(resourceDir, triple) {
  const missing = REQUIRED_FILES.filter((file) => !existsSync(join(resourceDir, triple, file)));
  if (missing.length > 0) {
    throw new Error(`fap runtime incomplete in ${join(resourceDir, triple)}: missing ${missing.join(", ")}`);
  }
}

/** True when `dest/<triple>` holds exactly the pinned, previously verified fetch. */
export function isCurrent(dest, triple, pin) {
  try {
    verifyFapResources(dest, triple);
    const stamp = JSON.parse(readFileSync(join(dest, triple, STAMP), "utf8"));
    return JSON.stringify(stamp) === JSON.stringify(expectedStamp(pin, triple));
  } catch {
    return false;
  }
}

function assertSha256(name, buffer, expected) {
  const actual = sha256(buffer);
  if (actual !== expected) throw new Error(`${name}: sha256 ${actual} does not match the pinned ${expected}`);
}

async function httpDownload(url) {
  const response = await fetch(url, { redirect: "follow" });
  if (!response.ok) throw new Error(`GET ${url} failed: HTTP ${response.status}`);
  return Buffer.from(await response.arrayBuffer());
}

/** Downloads, verifies and installs one triple. `download(url)` returns a Buffer. */
export async function fetchTriple({ dest, triple, pin, download = httpDownload, log = console.log }) {
  const root = join(dest, triple);
  if (isCurrent(dest, triple, pin)) {
    log(`fap-drivers ${pin.fapDrivers.commit.slice(0, 7)} + ${pin.bun.tag} for ${triple}: already present and verified`);
    return { skipped: true };
  }
  const asset = pin.bun.assets[triple];
  const source = await download(fapArchiveUrl(pin));
  assertSha256("fap-drivers archive", source, pin.fapDrivers.sha256);
  const zip = await download(bunAssetUrl(pin, asset.name));
  const shasums = (await download(bunAssetUrl(pin, "SHASUMS256.txt"))).toString("utf8");
  verifyBunArchive({ archive: zip, shasums, pin, triple });
  const license = await download(bunLicenseUrl(pin));
  assertSha256("bun LICENSE.md", license, pin.bun.licenseSha256);
  log(`${triple}: fap-drivers, ${asset.name} and the bun licence match the pin`);

  const staging = join(dest, `.staging-${triple}-${process.pid}`);
  rmSync(staging, { recursive: true, force: true });
  try {
    const out = join(staging, "out");
    mkdirSync(join(out, "fap-drivers"), { recursive: true });
    mkdirSync(join(out, "bun"));
    mkdirSync(join(out, "licenses"));
    const archivePath = join(staging, "fap-drivers.tar.gz");
    writeFileSync(archivePath, source);
    execFileSync("tar", ["-xzf", archivePath, "-C", join(out, "fap-drivers"), "--strip-components=1"], {
      stdio: ["ignore", "ignore", "pipe"],
    });
    const bunExtract = join(staging, "bun-extract");
    extractZip(zip, bunExtract, (name) => /(^|\/)bun$/.test(name));
    renameSync(join(bunExtract, asset.name.replace(/\.zip$/, ""), "bun"), join(out, "bun", "bun"));
    writeFileSync(join(out, "licenses", "bun-LICENSE.md"), license);
    writeFileSync(join(out, STAMP), `${JSON.stringify(expectedStamp(pin, triple), null, 2)}\n`);
    verifyFapResources(staging, "out");
    rmSync(root, { recursive: true, force: true });
    renameSync(out, root);
  } finally {
    rmSync(staging, { recursive: true, force: true });
  }
  log(`installed ${triple} into ${root}`);
  return { skipped: false };
}

/**
 * Release check of the built Linux packages: the deb lists the runtime, and the bun inside the
 * AppImage still runs and reports the pinned version (linuxdeploy rewrites ELF files it packs).
 */
export function verifyLinuxPackages({ appImage, deb, pin, exec = execFileSync }) {
  const triple = "x86_64-unknown-linux-gnu";
  const listing = String(exec("dpkg-deb", ["-c", deb], { encoding: "utf8", maxBuffer: 1 << 26 }));
  for (const file of REQUIRED_FILES) {
    if (!listing.includes(`usr/lib/Ferryx/fap/${triple}/${file}`)) {
      throw new Error(`${deb} lacks usr/lib/Ferryx/fap/${triple}/${file}`);
    }
  }
  const work = mkdtempSync(join(tmpdir(), "ferryx-fap-appimage-"));
  try {
    exec(resolve(appImage), ["--appimage-extract", "usr/lib/Ferryx/fap/*"], { cwd: work, stdio: "ignore" });
    const resources = join(work, "squashfs-root", "usr", "lib", "Ferryx", "fap");
    verifyFapResources(resources, triple);
    const version = String(exec(join(resources, triple, "bun", "bun"), ["--version"], { encoding: "utf8" })).trim();
    if (`bun-v${version}` !== pin.bun.tag) {
      throw new Error(`${appImage}: bundled bun reports ${JSON.stringify(version)}, pinned ${pin.bun.tag}`);
    }
  } finally {
    rmSync(work, { recursive: true, force: true });
  }
}

export async function main(argv = process.argv.slice(2), { download = httpDownload, log = console.log } = {}) {
  const pin = readPin();
  if (argv[0] === "--verify-linux") {
    const [, appImage, deb] = argv;
    if (!appImage || !deb) throw new Error("--verify-linux needs <AppImage> <deb>");
    verifyLinuxPackages({ appImage, deb, pin });
    log("Linux packages carry the pinned fap runtime");
    return [];
  }
  const options = parseArgs(argv);
  const triples = resolveTargets(options.targets, pin, log);
  if (options.check) {
    const stale = triples.filter((triple) => !isCurrent(options.dest, triple, pin));
    if (stale.length > 0) {
      throw new Error(`bundled fap runtime missing or stale for ${stale.join(", ")}; run: bun scripts/fetch-fap.mjs`);
    }
    return triples;
  }
  for (const triple of triples) await fetchTriple({ dest: options.dest, triple, pin, download, log });
  if (options.prune) {
    for (const name of pruneOthers(options.dest, triples)) log(`pruned ${name} from ${options.dest}`);
  }
  return triples;
}

const invokedDirectly = process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url);
if (invokedDirectly) {
  main().catch((error) => {
    console.error(`fetch-fap: ${error.message}`);
    process.exit(1);
  });
}
