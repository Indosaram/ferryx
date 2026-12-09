import assert from "node:assert/strict";
import { createHash, generateKeyPairSync, sign } from "node:crypto";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";

import { formatPin, ghLatestReleaseTag, main, parseArgs, pinForTag, RELEASE_TRIPLES } from "./bump-mhc.mjs";
import { PIN_PATH } from "./fetch-mhc.mjs";

const sha256 = (buffer) => createHash("sha256").update(buffer).digest("hex");

function minisignKey() {
  const { publicKey, privateKey } = generateKeyPairSync("ed25519");
  const keyId = Buffer.from("0123456789abcdef", "hex");
  const raw = publicKey.export({ format: "der", type: "spki" }).subarray(12);
  const pub = `untrusted comment: minisign public key TEST\n${Buffer.concat([Buffer.from("Ed"), keyId, raw]).toString("base64")}\n`;
  const signFile = (data, comment) => {
    const payloadSig = sign(null, createHash("blake2b512").update(data).digest(), privateKey);
    const globalSig = sign(null, Buffer.concat([payloadSig, Buffer.from(comment)]), privateKey);
    return [
      "untrusted comment: signature from minisign secret key",
      Buffer.concat([Buffer.from("ED"), keyId, payloadSig]).toString("base64"),
      `trusted comment: ${comment}`,
      globalSig.toString("base64"),
      "",
    ].join("\n");
  };
  return { pub, signFile };
}

const ALL_TRIPLES = {
  "aarch64-apple-darwin": "mhc-macos-aarch64.tar.gz",
  "x86_64-apple-darwin": "mhc-macos-x86_64.tar.gz",
  "x86_64-unknown-linux-gnu": "mhc-linux-x86_64.tar.gz",
  "aarch64-unknown-linux-gnu": "mhc-linux-aarch64.tar.gz",
  "x86_64-pc-windows-msvc": "mhc-windows-x86_64.zip",
};

function fixturePin(publicKey) {
  const assets = Object.fromEntries(Object.entries(ALL_TRIPLES).map(([triple, name]) => [triple, { name, sha256: "0".repeat(64) }]));
  return {
    schemaVersion: 1,
    mhc: { repo: "Indosaram/mhc", tag: "v2026.11.01", publicKey, assets },
    bun: { repo: "oven-sh/bun", tag: "bun-v1.4.4", assets: { "aarch64-apple-darwin": { name: "bun-darwin-aarch64.zip", sha256: "1".repeat(64) } } },
  };
}

/** A fake release server: `published` maps asset name -> bytes; signatures come from `signer`. */
function release({ tag, published, signFile, comment = (name) => `mhc ${tag.replace(/^v/, "")} ${name}` }) {
  const requested = [];
  const download = async (url) => {
    requested.push(url);
    const prefix = `https://github.com/Indosaram/mhc/releases/download/${tag}/`;
    assert.ok(url.startsWith(prefix), `unexpected url ${url}`);
    const name = url.slice(prefix.length);
    if (name.endsWith(".minisig")) {
      const asset = name.slice(0, -".minisig".length);
      return published[asset] ? Buffer.from(signFile(published[asset], comment(asset))) : null;
    }
    return published[name] ?? null;
  };
  return { download, requested };
}

test("bump: re-pins every published asset after verifying it with the pinned key", async () => {
  const { pub, signFile } = minisignKey();
  const published = Object.fromEntries(Object.values(ALL_TRIPLES).map((name) => [name, Buffer.from(`archive ${name}`)]));
  const { download } = release({ tag: "v2026.12.09", published, signFile });
  const { pin, dropped } = await pinForTag({ pin: fixturePin(pub), tag: "v2026.12.09", download, log: () => {} });
  assert.equal(pin.mhc.tag, "v2026.12.09");
  assert.equal(pin.mhc.publicKey, pub, "the trust anchor never moves with a bump");
  assert.deepEqual(dropped, []);
  for (const [triple, name] of Object.entries(ALL_TRIPLES)) {
    assert.deepEqual(pin.mhc.assets[triple], { name, sha256: sha256(published[name]) });
  }
  assert.equal(pin.bun.tag, "bun-v1.4.4", "bun is untouched");
});

test("bump: drops non-release triples the new mhc release stopped publishing", async () => {
  const { pub, signFile } = minisignKey();
  const published = {
    "mhc-macos-aarch64.tar.gz": Buffer.from("a"),
    "mhc-linux-x86_64.tar.gz": Buffer.from("b"),
    "mhc-windows-x86_64.zip": Buffer.from("c"),
  };
  const { download } = release({ tag: "v2026.12.09", published, signFile });
  const logs = [];
  const { pin, dropped } = await pinForTag({ pin: fixturePin(pub), tag: "v2026.12.09", download, log: (line) => logs.push(line) });
  assert.deepEqual(dropped.sort(), ["aarch64-unknown-linux-gnu", "x86_64-apple-darwin"]);
  assert.deepEqual(Object.keys(pin.mhc.assets).sort(), [...RELEASE_TRIPLES].sort());
  assert.ok(logs.some((line) => /dropping x86_64-apple-darwin/.test(line)));
});

test("bump: refuses a release that lacks a triple Ferryx ships", async () => {
  const { pub, signFile } = minisignKey();
  const published = { "mhc-macos-aarch64.tar.gz": Buffer.from("a"), "mhc-linux-x86_64.tar.gz": Buffer.from("b") };
  const { download } = release({ tag: "v2026.12.09", published, signFile });
  await assert.rejects(
    () => pinForTag({ pin: fixturePin(pub), tag: "v2026.12.09", download, log: () => {} }),
    /does not publish mhc-windows-x86_64\.zip, which the x86_64-pc-windows-msvc release needs/,
  );
});

test("bump: refuses a release signed with another key", async () => {
  const pinned = minisignKey();
  const other = minisignKey();
  const published = Object.fromEntries(Object.values(ALL_TRIPLES).map((name) => [name, Buffer.from(name)]));
  const { download } = release({ tag: "v2026.12.09", published, signFile: other.signFile });
  await assert.rejects(() => pinForTag({ pin: fixturePin(pinned.pub), tag: "v2026.12.09", download, log: () => {} }));
});

test("bump: refuses a signature whose trusted comment names another version", async () => {
  const { pub, signFile } = minisignKey();
  const published = Object.fromEntries(Object.values(ALL_TRIPLES).map((name) => [name, Buffer.from(name)]));
  const { download } = release({ tag: "v2026.12.09", published, signFile, comment: (name) => `mhc 2026.11.01 ${name}` });
  await assert.rejects(
    () => pinForTag({ pin: fixturePin(pub), tag: "v2026.12.09", download, log: () => {} }),
    /does not name mhc 2026\.12\.09/,
  );
});

test("bump: refuses an asset published without a signature", async () => {
  const { pub, signFile } = minisignKey();
  const published = Object.fromEntries(Object.values(ALL_TRIPLES).map((name) => [name, Buffer.from(name)]));
  const base = release({ tag: "v2026.12.09", published, signFile });
  const download = async (url) => (url.endsWith("mhc-linux-x86_64.tar.gz.minisig") ? null : base.download(url));
  await assert.rejects(
    () => pinForTag({ pin: fixturePin(pub), tag: "v2026.12.09", download, log: () => {} }),
    /without a \.minisig signature/,
  );
});

test("formatPin: reproduces the checked-in pin.json byte for byte", () => {
  const text = readFileSync(PIN_PATH, "utf8");
  assert.equal(formatPin(JSON.parse(text)), text);
});

test("main: --check fails when behind, passes when current; a bump writes the pin", async () => {
  const { pub, signFile } = minisignKey();
  const dir = mkdtempSync(join(tmpdir(), "bump-mhc-"));
  try {
    const pinPath = join(dir, "pin.json");
    writeFileSync(pinPath, formatPin(fixturePin(pub)));
    const quiet = { pinPath, log: () => {} };
    await assert.rejects(() => main(["--check"], { ...quiet, latestTag: () => "v2026.12.09" }), /v2026\.11\.01 is behind v2026\.12\.09/);
    assert.deepEqual(await main(["--check"], { ...quiet, latestTag: () => "v2026.11.01" }), { changed: false, tag: "v2026.11.01" });

    const published = Object.fromEntries(Object.values(ALL_TRIPLES).map((name) => [name, Buffer.from(name)]));
    const { download } = release({ tag: "v2026.12.09", published, signFile });
    const before = readFileSync(pinPath, "utf8");
    await main(["--dry-run"], { ...quiet, latestTag: () => "v2026.12.09", download });
    assert.equal(readFileSync(pinPath, "utf8"), before, "--dry-run writes nothing");

    const result = await main([], { ...quiet, latestTag: () => "v2026.12.09", download });
    assert.equal(result.changed, true);
    assert.equal(JSON.parse(readFileSync(pinPath, "utf8")).mhc.tag, "v2026.12.09");
    assert.deepEqual(await main([], { ...quiet, latestTag: () => "v2026.12.09", download }), { changed: false, tag: "v2026.12.09" });
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("ghLatestReleaseTag: reads gh's tag and rejects empty output", () => {
  let argv;
  const run = (cmd, args) => {
    argv = [cmd, ...args];
    return "v2026.12.09\n";
  };
  assert.equal(ghLatestReleaseTag("Indosaram/mhc", run), "v2026.12.09");
  assert.deepEqual(argv, ["gh", "release", "view", "--repo", "Indosaram/mhc", "--json", "tagName", "--jq", ".tagName"]);
  assert.throws(() => ghLatestReleaseTag("Indosaram/mhc", () => "\n"), /no usable latest release tag/);
});

test("parseArgs: --tag needs a value", () => {
  assert.throws(() => parseArgs(["--tag"]), /--tag needs a value/);
  assert.deepEqual(parseArgs(["--tag", "v2026.12.09", "--dry-run"]), { tag: "v2026.12.09", check: false, dryRun: true });
});
