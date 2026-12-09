#!/usr/bin/env bun
/**
 * Moves the mhc pin (src-tauri/resources/mhc/pin.json) to a newer Indosaram/mhc release, so the
 * supervisor runtime a release bundles follows upstream. `release-local.mjs prepare` refuses a
 * commit whose pin is behind the latest mhc release; this script is how that pin moves.
 *
 * Trust stays anchored on the PINNED minisign public key: every asset of the new release is
 * downloaded, its signature is verified with that key, and its signed trusted comment must name
 * the new version. Only then is its sha256 written into the pin. A release signed with another
 * key fails here; rotating the key is a deliberate, reviewed edit of pin.json.
 *
 * Triples the new release no longer publishes are dropped from the pin (with a warning), except
 * RELEASE_TRIPLES, the targets Ferryx ships: a release missing one of those fails the bump.
 *
 * Usage:
 *   bun scripts/bump-mhc.mjs                 pin the latest mhc release
 *   bun scripts/bump-mhc.mjs --tag <tag>     pin a specific release
 *   bun scripts/bump-mhc.mjs --check         exit 1 when the pin is behind the latest release
 *   bun scripts/bump-mhc.mjs --dry-run       verify and print the new pin without writing it
 *
 * The pin change is left in the working tree for review and commit; nothing is committed here.
 */
import { execFileSync } from "node:child_process";
import { writeFileSync } from "node:fs";
import { resolve } from "node:path";
import { fileURLToPath } from "node:url";

import { PIN_PATH, readPin, sha256 } from "./fetch-mhc.mjs";
import { parseSignature, verifyMinisign } from "./lib/minisign-verify.mjs";

/** The targets every Ferryx release bundles mhc for; a bump must keep all of them. */
export const RELEASE_TRIPLES = ["aarch64-apple-darwin", "x86_64-unknown-linux-gnu", "x86_64-pc-windows-msvc"];

/** The tag of the repo's latest (non-draft, non-prerelease) GitHub release, via `gh`. */
export function ghLatestReleaseTag(repo, run = execFileSync) {
  const tag = String(
    run("gh", ["release", "view", "--repo", repo, "--json", "tagName", "--jq", ".tagName"], {
      encoding: "utf8",
      stdio: ["ignore", "pipe", "pipe"],
    }),
  ).trim();
  if (!/^v[0-9][0-9A-Za-z.\-]*$/.test(tag)) {
    throw new Error(`gh returned no usable latest release tag for ${repo}: ${JSON.stringify(tag)}`);
  }
  return tag;
}

function releaseUrl(repo, tag, name) {
  return `https://github.com/${repo}/releases/download/${tag}/${name}`;
}

/** Downloads `url`; resolves null on HTTP 404 so a missing asset is distinguishable. */
async function httpDownload(url) {
  const response = await fetch(url, { redirect: "follow" });
  if (response.status === 404) return null;
  if (!response.ok) throw new Error(`GET ${url} failed: HTTP ${response.status}`);
  return Buffer.from(await response.arrayBuffer());
}

/**
 * Builds the pin for mhc `tag`: verifies every pinned triple's asset of that release against the
 * pinned public key and records its sha256. `download(url)` returns a Buffer, or null for 404.
 */
export async function pinForTag({ pin, tag, download = httpDownload, log = console.log }) {
  const version = tag.replace(/^v/, "");
  const assets = {};
  const dropped = [];
  for (const [triple, asset] of Object.entries(pin.mhc.assets)) {
    const archive = await download(releaseUrl(pin.mhc.repo, tag, asset.name));
    if (archive === null) {
      if (RELEASE_TRIPLES.includes(triple)) {
        throw new Error(`mhc ${tag} does not publish ${asset.name}, which the ${triple} release needs`);
      }
      dropped.push(triple);
      log(`warning: mhc ${tag} does not publish ${asset.name}; dropping ${triple} from the pin`);
      continue;
    }
    const signatureBytes = await download(releaseUrl(pin.mhc.repo, tag, `${asset.name}.minisig`));
    if (signatureBytes === null) throw new Error(`mhc ${tag} publishes ${asset.name} without a .minisig signature`);
    const signature = signatureBytes.toString("utf8");
    verifyMinisign({ data: archive, signature, publicKey: pin.mhc.publicKey });
    const { trustedComment } = parseSignature(signature);
    if (!trustedComment.split(/\s+/).includes(version)) {
      throw new Error(`${asset.name}: signed trusted comment "${trustedComment}" does not name mhc ${version}`);
    }
    assets[triple] = { name: asset.name, sha256: sha256(archive) };
    log(`${asset.name}: minisign signature verified with the pinned key ("${trustedComment}")`);
  }
  for (const triple of RELEASE_TRIPLES) {
    if (!assets[triple]) throw new Error(`mhc pin has no ${triple} asset; Ferryx releases need one`);
  }
  return { pin: { ...pin, mhc: { ...pin.mhc, tag, assets } }, dropped };
}

/** Serializes the pin in its checked-in layout: one line per asset. */
export function formatPin(pin) {
  const section = (key, value, last) => {
    const head = Object.entries(value)
      .filter(([field]) => field !== "assets")
      .map(([field, fieldValue]) => `    ${JSON.stringify(field)}: ${JSON.stringify(fieldValue)},`);
    const entries = Object.entries(value.assets).map(
      ([triple, asset], index, all) =>
        `      ${JSON.stringify(triple)}: { "name": ${JSON.stringify(asset.name)}, "sha256": ${JSON.stringify(asset.sha256)} }${index === all.length - 1 ? "" : ","}`,
    );
    return [`  ${JSON.stringify(key)}: {`, ...head, `    "assets": {`, ...entries, "    }", `  }${last ? "" : ","}`];
  };
  const lines = ["{", `  "schemaVersion": ${JSON.stringify(pin.schemaVersion)},`];
  lines.push(...section("mhc", pin.mhc, false), ...section("bun", pin.bun, true), "}");
  const text = `${lines.join("\n")}\n`;
  if (JSON.stringify(JSON.parse(text)) !== JSON.stringify(pin)) {
    throw new Error("pin.json formatting lost data; refusing to write it");
  }
  return text;
}

export function parseArgs(argv) {
  const options = { tag: null, check: false, dryRun: false };
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === "--tag") options.tag = argv[++i];
    else if (arg === "--check") options.check = true;
    else if (arg === "--dry-run") options.dryRun = true;
    else throw new Error(`unknown argument ${arg}`);
  }
  if (options.tag === undefined || options.tag === "") throw new Error("--tag needs a value");
  return options;
}

export async function main(
  argv = process.argv.slice(2),
  { pinPath = PIN_PATH, latestTag = ghLatestReleaseTag, download = httpDownload, log = console.log } = {},
) {
  const options = parseArgs(argv);
  const pin = readPin(pinPath);
  const target = options.tag ?? latestTag(pin.mhc.repo);
  if (options.check) {
    if (target !== pin.mhc.tag) {
      throw new Error(`mhc pin ${pin.mhc.tag} is behind ${target}; run: bun scripts/bump-mhc.mjs`);
    }
    log(`mhc pin ${pin.mhc.tag} is the latest release`);
    return { changed: false, tag: target };
  }
  if (target === pin.mhc.tag) {
    log(`mhc pin is already ${target}`);
    return { changed: false, tag: target };
  }
  const { pin: next, dropped } = await pinForTag({ pin, tag: target, download, log });
  const text = formatPin(next);
  if (options.dryRun) {
    log(text);
  } else {
    writeFileSync(pinPath, text);
    log(`pinned mhc ${pin.mhc.tag} -> ${target} in ${pinPath}; review and commit it`);
  }
  return { changed: true, tag: target, from: pin.mhc.tag, dropped };
}

const invokedDirectly = process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url);
if (invokedDirectly) {
  main().catch((error) => {
    console.error(`bump-mhc: ${error.message}`);
    process.exit(1);
  });
}
