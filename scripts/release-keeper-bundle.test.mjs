// Coverage for the QA keeper staging helpers (scripts/lib/keeper-bundle.mjs): version and protocol
// parsing, and the single-slice staging that writes keeper.json from the copied bytes.
import test from "node:test";
import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import {
  mkdirSync,
  mkdtempSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

import {
  KEEPER_BINARY_NAME,
  KEEPER_MANIFEST_NAME,
  KEEPER_MANIFEST_SCHEMA,
  KeeperBundleError,
  keeperCrateVersion,
  keeperProtocol,
  stageKeeper,
} from "./lib/keeper-bundle.mjs";
import { buildProvenance } from "./release-provenance.mjs";

function fixture(t) {
  const root = mkdtempSync(join(tmpdir(), "keeper-bundle-"));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  return root;
}

/**
 * A source tree with the files the parsers read.
 *
 * `appVersion` is the app crate's `[package] version` — what its `CARGO_PKG_VERSION` compiles to and
 * therefore the generation name the daemon installs under. It defaults to the generation name the
 * staged fixtures use, so a case that is not about version agreement keeps passing.
 */
function writeSource(root, { version = "0.1.0", major = 1, minor = 0, appVersion = "2026.1115.1" } = {}) {
  const crateDir = join(root, "crates", "ferryx-ptykeeper");
  mkdirSync(join(crateDir, "src"), { recursive: true });
  writeFileSync(
    join(crateDir, "Cargo.toml"),
    [
      "[package]",
      'name = "ferryx-ptykeeper"',
      `version = "${version}"`,
      'edition = "2021"',
      "",
      "[dependencies]",
      'serde = "1"',
      "",
    ].join("\n"),
  );
  writeFileSync(
    join(crateDir, "src", "lib.rs"),
    `pub const PROTOCOL_MAJOR: u16 = ${major};\npub const PROTOCOL_MINOR: u16 = ${minor};\n`,
  );
  const appDir = join(root, "src-tauri");
  mkdirSync(appDir, { recursive: true });
  writeFileSync(
    join(appDir, "Cargo.toml"),
    ["[package]", 'name = "ferryx"', `version = "${appVersion}"`, 'edition = "2021"', ""].join("\n"),
  );
  return root;
}

function sha256(bytes) {
  return createHash("sha256").update(bytes).digest("hex");
}

function refusal(code, fn) {
  assert.throws(fn, (error) => {
    assert.ok(error instanceof KeeperBundleError, `expected KeeperBundleError, got ${error?.name}: ${error?.message}`);
    assert.equal(error.code, code, `expected ${code}, got ${error.code}: ${error.message}`);
    return true;
  });
}

test("keeperCrateVersion reads the [package] version and refuses a missing crate", (t) => {
  const root = fixture(t);
  writeSource(root, { version: "2026.1115.1" });
  assert.equal(keeperCrateVersion(root), "2026.1115.1");

  // `version.workspace = true` has no literal to read; a guess would name the wrong generation
  // directory, so it is refused rather than defaulted.
  writeFileSync(join(root, "crates", "ferryx-ptykeeper", "Cargo.toml"), "[package]\nversion.workspace = true\n");
  refusal("KEEPER_VERSION_UNREADABLE", () => keeperCrateVersion(root));

  refusal("KEEPER_CRATE_MISSING", () => keeperCrateVersion(join(root, "nope")));
});

test("keeperProtocol reads both protocol numbers and refuses an unreadable library", (t) => {
  const root = fixture(t);
  writeSource(root, { major: 2, minor: 3 });
  assert.deepEqual(keeperProtocol(root), { major: 2, minor: 3 });

  writeFileSync(join(root, "crates", "ferryx-ptykeeper", "src", "lib.rs"), "// no protocol here\n");
  refusal("KEEPER_PROTOCOL_UNREADABLE", () => keeperProtocol(root));
});

test("stageKeeper rejects multiple slices", (t) => {
  const root = fixture(t);
  refusal("KEEPER_MULTIPLE_SLICES", () => stageKeeper({
    destDir: join(root, "staged"), slices: ["arm", "other"],
    version: "2026.1115.1", protocol: { major: 1, minor: 0 },
  }));
  refusal("KEEPER_NO_SLICES", () => stageKeeper({
    destDir: join(root, "empty"), slices: [], version: "2026.1115.1", protocol: { major: 1, minor: 0 },
  }));
});

test("stageKeeper copies a single slice without invoking build tools", (t) => {
  const root = fixture(t);
  const slice = join(root, "host");
  writeFileSync(slice, "host-bytes");
  let invoked = false;
  const staged = stageKeeper({
    destDir: join(root, "staged"),
    slices: [slice],
    version: "2026.1115.1",
    protocol: { major: 1, minor: 0 },
    exec: () => {
      invoked = true;
      return { status: 0 };
    },
  });
  assert.equal(invoked, false, "a single slice must be copied");
  assert.equal(staged.manifest.sha256, sha256("host-bytes"));
});

test("provenance records the keeper and stays null without one", () => {
  const plan = {
    repo: "ferryx/ferryx",
    tag: "v2026.1115.1",
    appVersion: "2026.1115.1",
    runId: "run-1",
    commitSha: "0".repeat(40),
    sourceDateEpoch: 1763000000,
    toolchains: { rust: "1.98.0" },
  };
  const keeper = {
    version: "0.1.0",
    protocolMajor: 1,
    protocolMinor: 0,
    binary: "Ferryx.app/Contents/Resources/keeper/ferryx-ptykeeper",
    sha256: "a".repeat(64),
  };
  const withKeeper = buildProvenance({ plan, receipts: [], sbomTools: null, keeper });
  assert.equal(withKeeper.sessionKeeper.version, "0.1.0");
  assert.equal(withKeeper.sessionKeeper.protocolMajor, 1);

  // The rollback floor is owned by scripts/lib/release-keeper.mjs (checked-in ledger); provenance
  // only echoes what it was given, so a caller that omits it records null rather than inventing one.
  const withFloor = buildProvenance({
    plan,
    receipts: [],
    sbomTools: null,
    keeper: { ...keeper, oldestSafeRollbackVersion: "2026.1115.1" },
  });
  assert.equal(withFloor.compatibility.oldestSafeRollbackVersion, "2026.1115.1");

  // Runs without a macOS build (or older run dirs) still assemble: the keys exist and are null,
  // so a consumer reads "unknown", never a crash or a missing field.
  const withoutKeeper = buildProvenance({ plan, receipts: [], sbomTools: null });
  assert.equal(withoutKeeper.sessionKeeper, null);
  assert.equal(withoutKeeper.compatibility.oldestSafeRollbackVersion, null);
});
