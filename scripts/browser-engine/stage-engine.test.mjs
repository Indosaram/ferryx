import test from "node:test";
import assert from "node:assert/strict";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { createHash, sign as ed25519Sign, generateKeyPairSync } from "node:crypto";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

import {
  MANIFEST_PLATFORMS,
  artifactOf,
  isCurrent,
  parseArgs,
  payloadFiles,
  platformOfTriple,
  stageEngine,
} from "./stage-engine.mjs";
import { assetUrl } from "./release-engine.mjs";

const __dirname = dirname(fileURLToPath(import.meta.url));
const ENGINE_VERSION = JSON.parse(
  readFileSync(join(__dirname, "../../crates/ferryx-browser/src/browser/fixtures/engine-release/manifest.json"), "utf8"),
).version;

function tempDir() {
  const dir = mkdtempSync(join(tmpdir(), "stage-engine-test-"));
  return { dir, [Symbol.dispose]: () => rmSync(dir, { force: true, recursive: true }) };
}

/** A manifest signed like release-engine.mjs signs it (detached PKCS8 ed25519, base64). */
const TEST_KEYPAIR = generateKeyPairSync("ed25519");
const TEST_PUBLIC_KEY = (() => {
  const der = TEST_KEYPAIR.publicKey.export({ format: "der", type: "spki" });
  return der.subarray(der.length - 32).toString("base64");
})();

function signedManifest({ version = ENGINE_VERSION, platforms } = {}) {
  const manifest = { schemaVersion: 1, version, builtAt: "2026-12-18T00:00:00Z", platforms };
  const bytes = Buffer.from(JSON.stringify(manifest, null, 2));
  const signature = ed25519Sign(null, bytes, TEST_KEYPAIR.privateKey).toString("base64");
  return { manifest, bytes, signature, publicKey: TEST_PUBLIC_KEY };
}

function zipBytes(content = "engine") {
  // A minimal payload: the stager only hashes and copies it; the app's bootstrap unpacks it.
  return Buffer.from(content);
}

function artifact(platform, zip) {
  return {
    url: assetUrl(ENGINE_VERSION, `engine-${platform}.zip`),
    sha256: createHash("sha256").update(zip).digest("hex"),
    size: zip.length,
  };
}

/** A fetch stub that serves the signed manifest, its .sig, and the archive per url. */
function fetchFor({ manifest, signature, archives }) {
  const urls = new Map();
  urls.set(assetUrl(manifest.version, "manifest.json"), Buffer.from(JSON.stringify(manifest, null, 2)));
  urls.set(assetUrl(manifest.version, "manifest.json.sig"), Buffer.from(signature));
  for (const [platform, zip] of Object.entries(archives)) {
    urls.set(assetUrl(manifest.version, `engine-${platform}.zip`), zip);
  }
  return async (url) => {
    const bytes = urls.get(url);
    if (!bytes) throw new Error(`nothing at ${url} (no engine is published for this build's ENGINE_VERSION yet)`);
    return {
      ok: true,
      status: 200,
      arrayBuffer: async () => bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.length),
    };
  };
}

test("parseArgs maps triples to manifest platforms and keeps several --target values", () => {
  assert.deepEqual(parseArgs(["--target", "linux-x86_64", "--target", "linux-aarch64"]), {
    platforms: ["linux-x86_64", "linux-aarch64"],
    check: false,
  });
  assert.deepEqual(parseArgs(["--target", "aarch64-apple-darwin"]).platforms, ["macos-aarch64"]);
  assert.deepEqual(parseArgs(["--target", "x86_64-pc-windows-msvc"]).platforms, ["windows-x86_64"]);
  assert.deepEqual(parseArgs(["--from-env"], { TAURI_ENV_TARGET_TRIPLE: "aarch64-unknown-linux-gnu" }).platforms, [
    "linux-aarch64",
  ]);
});

test("parseArgs refuses a platform the engine release never publishes", () => {
  assert.throws(() => parseArgs(["--target", "macos-x86_64"]), /no Chromium engine/);
  assert.throws(() => parseArgs([]), /pass --target/);
  assert.throws(() => parseArgs(["--from-env"], { TAURI_ENV_TARGET_TRIPLE: "x86_64-apple-darwin" }), /no Chromium engine/);
});

test("platformOfTriple maps exactly the four shipped triples", () => {
  assert.equal(platformOfTriple("aarch64-apple-darwin"), "macos-aarch64");
  assert.equal(platformOfTriple("x86_64-pc-windows-msvc"), "windows-x86_64");
  assert.equal(platformOfTriple("x86_64-unknown-linux-gnu"), "linux-x86_64");
  assert.equal(platformOfTriple("aarch64-unknown-linux-gnu"), "linux-aarch64");
  assert.equal(platformOfTriple("x86_64-apple-darwin"), null);
  assert.deepEqual([...MANIFEST_PLATFORMS].sort(), ["linux-aarch64", "linux-x86_64", "macos-aarch64", "windows-x86_64"]);
});

test("stageEngine stages a zip that matches the signed manifest and writes the record", async () => {
  const zip = zipBytes("fake-engine");
  const { manifest, signature } = signedManifest({
    platforms: { "linux-x86_64": artifact("linux-x86_64", zip) },
  });
  using scratch = tempDir();
  const result = await stageEngine({
    platform: "linux-x86_64",
    dest: scratch.dir,
    fetchImpl: fetchFor({ manifest, signature, archives: { "linux-x86_64": zip } }),
    publicKeys: [TEST_PUBLIC_KEY],
  });
  const { zip: stagedZip, record } = payloadFiles(result.dir);
  assert.equal(result.staged, true);
  assert.deepEqual(readFileSync(stagedZip), zip);
  const written = JSON.parse(readFileSync(record, "utf8"));
  assert.equal(written.version, ENGINE_VERSION);
  assert.equal(written.sha256, createHash("sha256").update(zip).digest("hex"));
  assert.equal(written.size, zip.length);
  assert.equal(written.platform, "linux-x86_64");
});

test("stageEngine refuses a download that does not match the signed manifest's sha256", async () => {
  const expected = zipBytes("what the manifest signed");
  // Same byte length, different bytes: the size check passes, the sha256 check refuses.
  const served = zipBytes("corrupted mirror byte xx");
  assert.equal(served.length, expected.length);
  const { manifest, signature } = signedManifest({
    platforms: { "macos-aarch64": artifact("macos-aarch64", expected) },
  });
  using scratch = tempDir();
  await assert.rejects(
    stageEngine({
      platform: "macos-aarch64",
      dest: scratch.dir,
      fetchImpl: fetchFor({ manifest, signature, archives: { "macos-aarch64": served } }),
      publicKeys: [TEST_PUBLIC_KEY],
    }),
    /sha256/,
  );
  // The mismatched bytes never land in the payload dir.
  assert.equal(isCurrent(join(scratch.dir, "macos-aarch64"), artifact("macos-aarch64", expected)), false);
});

test("stageEngine refuses a manifest whose signature does not verify", async () => {
  const zip = zipBytes("engine");
  const { manifest } = signedManifest({
    platforms: { "windows-x86_64": artifact("windows-x86_64", zip) },
  });
  using scratch = tempDir();
  await assert.rejects(
    stageEngine({
      platform: "windows-x86_64",
      dest: scratch.dir,
      fetchImpl: fetchFor({ manifest, signature: Buffer.alloc(64).toString("base64"), archives: {} }),
      publicKeys: [TEST_PUBLIC_KEY],
    }),
    /does not verify/,
  );
});

test("stageEngine accepts a manifest signed by any trusted key, as the app does across a key rotation", async () => {
  const zip = zipBytes("rotated");
  const { manifest, signature } = signedManifest({
    platforms: { "windows-x86_64": artifact("windows-x86_64", zip) },
  });
  const otherKey = (() => {
    const der = generateKeyPairSync("ed25519").publicKey.export({ format: "der", type: "spki" });
    return der.subarray(der.length - 32).toString("base64");
  })();
  using scratch = tempDir();
  const result = await stageEngine({
    platform: "windows-x86_64",
    dest: scratch.dir,
    fetchImpl: fetchFor({ manifest, signature, archives: { "windows-x86_64": zip } }),
    publicKeys: [otherKey, TEST_PUBLIC_KEY],
  });
  assert.equal(result.staged, true);
  await assert.rejects(
    stageEngine({
      platform: "windows-x86_64",
      dest: scratch.dir,
      fetchImpl: fetchFor({ manifest, signature, archives: { "windows-x86_64": zip } }),
      publicKeys: [otherKey],
    }),
    /does not verify/,
  );
});

test("stageEngine keeps a staged payload that still matches the signed manifest", async () => {
  const zip = zipBytes("already there");
  const art = artifact("linux-aarch64", zip);
  using scratch = tempDir();
  const dir = join(scratch.dir, "linux-aarch64");
  const { zip: stagedZip, record } = payloadFiles(dir);
  mkdirSync(dir, { recursive: true });
  writeFileSync(stagedZip, zip);
  writeFileSync(record, JSON.stringify({ platform: "linux-aarch64", version: ENGINE_VERSION, ...art }));
  const { manifest, signature } = signedManifest({ platforms: { "linux-aarch64": art } });
  let archiveFetches = 0;
  const fetchImpl = async (url) => {
    if (url.endsWith(".zip")) archiveFetches += 1;
    return fetchFor({ manifest, signature, archives: {} })(url);
  };
  const result = await stageEngine({ platform: "linux-aarch64", dest: scratch.dir, fetchImpl, publicKeys: [TEST_PUBLIC_KEY] });
  assert.equal(result.staged, false);
  assert.equal(archiveFetches, 0, "no re-download when the staged payload already matches");
});

test("stageEngine replaces a stale staged payload instead of keeping it", async () => {
  const fresh = zipBytes("fresh engine");
  const stale = zipBytes("stale engine from an older stage");
  const { manifest, signature } = signedManifest({
    platforms: { "linux-x86_64": artifact("linux-x86_64", fresh) },
  });
  using scratch = tempDir();
  const dir = join(scratch.dir, "linux-x86_64");
  mkdirSync(dir, { recursive: true });
  writeFileSync(join(dir, "engine.zip"), stale);
  writeFileSync(join(dir, "payload.json"), JSON.stringify({ version: "156.2.0-ferryx.1" }));
  const result = await stageEngine({
    platform: "linux-x86_64",
    dest: scratch.dir,
    fetchImpl: fetchFor({ manifest, signature, archives: { "linux-x86_64": fresh } }),
    publicKeys: [TEST_PUBLIC_KEY],
  });
  assert.equal(result.staged, true);
  assert.deepEqual(readFileSync(join(dir, "engine.zip")), fresh);
});

test("stageEngine refuses a manifest for another engine version", async () => {
  const zip = zipBytes("engine");
  const { manifest, signature } = signedManifest({
    version: "156.2.0-ferryx.99",
    platforms: { "linux-x86_64": artifact("linux-x86_64", zip) },
  });
  using scratch = tempDir();
  // The manifest the server publishes is for another engine version than this build's
  // ENGINE_VERSION: the signed manifest is served, parsed, then refused.
  const fetchImpl = async (url) => {
    if (url.endsWith("manifest.json")) return Buffer.from(JSON.stringify(manifest, null, 2));
    if (url.endsWith("manifest.json.sig")) return Buffer.from(signature);
    throw new Error(`unexpected fetch ${url}`);
  };
  await assert.rejects(
    stageEngine({
      platform: "linux-x86_64",
      dest: scratch.dir,
      fetchImpl,
      publicKeys: [TEST_PUBLIC_KEY],
    }),
    /this build needs/,
  );
});

test("artifactOf names the per-platform record and refuses an unknown platform", () => {
  const art = artifact("linux-x86_64", zipBytes());
  assert.equal(artifactOf({ platforms: { "linux-x86_64": art } }, "linux-x86_64"), art);
  assert.throws(() => artifactOf({ platforms: {} }, "macos-aarch64"), /no macos-aarch64 archive/);
});
