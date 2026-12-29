#!/usr/bin/env bun
/**
 * Stages the pinned Chromium (CEF) engine payload into src-tauri/resources/browser-engine/payload
 * so release builds bundle it and first run needs no download (browser-engine-automation T1).
 *
 * The payload is the same per-platform zip the on-demand install downloads (MANIFEST_URL in
 * crates/ferryx-browser/src/browser/engine_install.rs): the script downloads the published manifest and its
 * detached ed25519 signature, verifies the signature against the key compiled into
 * TRUSTED_MANIFEST_KEYS, then downloads this platform's archive and checks its size and SHA-256
 * against the signed manifest before staging it. A stale, corrupted or wrongly signed payload
 * never reaches the bundle. The bootstrap in engine_install.rs re-verifies the staged zip at
 * unpack time, so a tampered bundle resource is refused at first run as well.
 *
 * Linux ships x86_64 and aarch64 packages from one x86_64 build host, so --target accepts the
 * manifest platform keys directly and repeats (one call stages exactly one platform; the release
 * scripts stage every platform the run packages). The tauri beforeBuild hook passes the key
 * derived from TAURI_ENV_TARGET_TRIPLE (--from-env).
 *
 *   bun scripts/browser-engine/stage-engine.mjs --target <platform> [--target ...]  e.g. macos-aarch64
 *   bun scripts/browser-engine/stage-engine.mjs --from-env               from TAURI_ENV_TARGET_TRIPLE, else host
 *   bun scripts/browser-engine/stage-engine.mjs --target <platform> --check   re-verify the staged payload only
 *
 * The staged payload (engine.zip + payload.json) lands in
 * src-tauri/resources/browser-engine/payload/<platform>/ (gitignored).
 */
import { existsSync, mkdirSync, readFileSync, renameSync, rmSync, statSync, writeFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

import { hostTriple } from "../lib/pinned-archive.mjs";
import { assetUrl, engineVersion, platformKey, sha256File, trustedManifestKeys, verifyManifestSignature, REPO_ROOT } from "./release-engine.mjs";

export const RESOURCE_DIR = join(REPO_ROOT, "src-tauri", "resources", "browser-engine");
export const PAYLOAD_ROOT = join(RESOURCE_DIR, "payload");
export const MANIFEST_PLATFORMS = Object.freeze(["macos-aarch64", "windows-x86_64", "linux-x86_64", "linux-aarch64"]);

/** The manifest platform key for a cargo target triple. */
export function platformOfTriple(triple) {
  if (triple === "aarch64-apple-darwin") return "macos-aarch64";
  if (triple === "x86_64-pc-windows-msvc") return "windows-x86_64";
  if (triple === "x86_64-unknown-linux-gnu") return "linux-x86_64";
  if (triple === "aarch64-unknown-linux-gnu") return "linux-aarch64";
  return null;
}

/** The files one staged platform dir must hold. */
export function payloadFiles(dir) {
  return { zip: join(dir, "engine.zip"), record: join(dir, "payload.json") };
}

/** True when `dir` holds a payload matching the manifest artifact for `platform`. */
export function isCurrent(dir, artifact) {
  const { zip, record } = payloadFiles(dir);
  if (!existsSync(zip) || !existsSync(record)) return false;
  let expected;
  try {
    expected = JSON.parse(readFileSync(record, "utf8"));
  } catch {
    return false;
  }
  if (expected.sha256 !== artifact.sha256 || expected.size !== artifact.size) return false;
  return statSync(zip).size === artifact.size && sha256File(zip) === artifact.sha256;
}

/**
 * The per-platform manifest entry the app verifies the staged zip against: sha256 and size come
 * from the ed25519-signed manifest; the url is informational (the staged payload is local).
 */
export function artifactOf(manifest, platform) {
  const artifact = manifest.platforms?.[platform];
  if (!artifact) throw new Error(`the engine manifest has no ${platform} archive`);
  return artifact;
}

async function fetchBytes(url) {
  const response = await fetch(url);
  if (response.status === 404) {
    throw new Error(`nothing at ${url} (no engine is published for this build's ENGINE_VERSION yet)`);
  }
  if (!response.ok) throw new Error(`downloading ${url} failed: HTTP ${response.status}`);
  return Buffer.from(await response.arrayBuffer());
}

/** Bytes from the network or a test stub: a Buffer passes through, a Response-like is read. */
async function asBytes(fetched) {
  if (Buffer.isBuffer(fetched)) return fetched;
  if (fetched && typeof fetched.arrayBuffer === "function") {
    if (fetched.ok === false) throw new Error(`download failed: HTTP ${fetched.status}`);
    return Buffer.from(await fetched.arrayBuffer());
  }
  if (fetched instanceof Uint8Array) return Buffer.from(fetched.buffer, fetched.byteOffset, fetched.byteLength);
  throw new Error("fetchImpl must return a Buffer or a Response-like");
}

/**
 * Downloads and ed25519-verifies the published manifest; returns the parsed manifest. The
 * signature has to verify with one of the keys the app compiles in (TRUSTED_MANIFEST_KEYS in
 * engine_install.rs, read from the source so the two never drift apart across a key rotation).
 */
export async function fetchManifest(version, { fetchImpl = fetchBytes, publicKeys = trustedManifestKeys() } = {}) {
  const url = assetUrl(version, "manifest.json");
  const bytes = await asBytes(await fetchImpl(url));
  const signature = (await asBytes(await fetchImpl(`${url}.sig`))).toString("utf8");
  if (!publicKeys.some((publicKey) => verifyManifestSignature(bytes, signature, publicKey))) {
    throw new Error("manifest.json.sig does not verify with any key in TRUSTED_MANIFEST_KEYS");
  }
  const manifest = JSON.parse(bytes.toString("utf8"));
  // The staging target dir is gitignored; only the record the bootstrap verifies is written.
  // Manifests published before the schema field existed carry no schemaVersion; they are exactly
  // the schema-1 shape ({ version, platforms }), so a missing field defaults to 1.
  const schemaVersion = manifest.schemaVersion ?? 1;
  if (schemaVersion !== 1) {
    throw new Error(`the engine manifest is schema ${manifest.schemaVersion}, this stager reads 1`);
  }
  return manifest;
}

/** Downloads the archive and checks it against the signed manifest entry before it lands. */
async function downloadTo(url, dest, artifact, fetchImpl = fetchBytes) {
  const part = `${dest}.part`;
  rmSync(part, { force: true });
  try {
    await Bun.write(part, await asBytes(await fetchImpl(url)));
    if (statSync(part).size !== artifact.size) {
      throw new Error(`engine download is ${statSync(part).size} of the ${artifact.size} bytes the signed manifest says`);
    }
    if (sha256File(part) !== artifact.sha256) {
      throw new Error("engine download does not match the signed manifest's sha256");
    }
    mkdirSync(dirname(dest), { recursive: true });
    rmSync(dest, { force: true });
    renameSync(part, dest);
  } finally {
    rmSync(part, { force: true });
  }
}

/**
 * Stages the payload for `platform` into the resource dir. A staged payload that still matches
 * the signed manifest is kept (idempotent re-runs of a release assemble); anything else is
 * replaced. `check` re-verifies what is staged and stages nothing.
 */
export async function stageEngine({ platform, dest = PAYLOAD_ROOT, check = false, fetchImpl, publicKeys } = {}) {
  const version = engineVersion();
  const manifest = await fetchManifest(version, { fetchImpl, publicKeys });
  if (manifest.version !== version) {
    throw new Error(`engine manifest is for ${manifest.version}, this build needs ${version}`);
  }
  const artifact = artifactOf(manifest, platform);
  const dir = join(dest, platform);
  if (isCurrent(dir, artifact)) return { platform, dir, staged: false };
  if (check) throw new Error(`${dir} holds no current ${platform} payload`);
  rmSync(dir, { force: true, recursive: true });
  const { zip, record } = payloadFiles(dir);
  await downloadTo(artifact.url, zip, artifact, fetchImpl);
  writeFileSync(record, `${JSON.stringify({ platform, version, ...artifact }, null, 2)}\n`);
  return { platform, dir, staged: true };
}

export function parseArgs(argv, env = process.env) {
  const options = { targets: [], check: false };
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === "--target") options.targets.push(argv[++i]);
    else if (arg === "--from-env") options.targets.push(env.TAURI_ENV_TARGET_TRIPLE || hostTriple());
    else if (arg === "--check") options.check = true;
    else throw new Error(`unknown argument ${arg}`);
  }
  if (options.targets.some((target) => !target)) throw new Error("--target needs a value");
  if (options.targets.length === 0) throw new Error("pass --target <platform> or --from-env");
  const platforms = [];
  for (const target of options.targets) {
    const platform = platformOfTriple(target) ?? target;
    if (!MANIFEST_PLATFORMS.includes(platform)) throw new Error(`no Chromium engine is published for ${target}`);
    if (!platforms.includes(platform)) platforms.push(platform);
  }
  return { platforms, check: options.check };
}

/** The platform dir a tauri beforeBuild hook of the running build targets. */
export function hookPlatform(env = process.env) {
  const triple = env.TAURI_ENV_TARGET_TRIPLE || hostTriple();
  const platform = platformOfTriple(triple);
  if (!platform) throw new Error(`no Chromium engine payload for target triple ${triple}`);
  return platform;
}

async function main(argv) {
  const options = parseArgs(argv);
  for (const platform of options.platforms) {
    const result = await stageEngine({ platform, check: options.check });
    console.log(
      result.staged
        ? `staged the ${result.platform} engine into ${result.dir}`
        : `the ${result.platform} engine at ${result.dir} already matches the signed manifest`,
    );
  }
}

if (process.argv[1] && resolve(process.argv[1]) === resolve(fileURLToPath(import.meta.url))) {
  main(process.argv.slice(2)).catch((error) => {
    console.error(`stage-engine: ${error.message}`);
    process.exit(1);
  });
}
