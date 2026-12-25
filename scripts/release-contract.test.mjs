import assert from "node:assert/strict";
import test from "node:test";

import {
  KIND_DEFINITIONS,
  listZipEntries,
  missingZipEntries,
  parsePlan,
  parseReceipt,
  requiredKinds,
} from "./lib/release-contract.mjs";
import { buildZip } from "./fixtures/rd-client-artifact.mjs";

function makeValidPlan(overrides = {}) {
  return {
    schemaVersion: 1,
    runId: "rel-20260908-1",
    repo: "Indosaram/ferryx",
    commitSha: "5d5499806a1b207849778f488b4e3e7b821a751b",
    tag: "v2026.09.08.1",
    appVersion: "2026.908.1",
    msixVersion: "2026.908.1.0",
    channels: {
      store: true,
      nsisMigration: false,
    },
    requiredTargets: [
      "darwin-aarch64",
      "linux-x86_64",
    ],
    toolchains: {
      node: ">=22.0.0",
      bun: ">=1.4.0",
      zig: "0.17.0",
    },
    sourceDateEpoch: 1788868800,
    createdAt: "2026-09-08T12:00:00.000Z",
    ...overrides,
  };
}

function makeValidReceipt(host = "macbook", plan = makeValidPlan(), overrides = {}) {
  let artifacts = [];
  if (host === "macbook") {
    artifacts = [
      {
        kind: "macos-updater",
        name: "Ferryx.app.tar.gz",
        relPath: "darwin/Ferryx.app.tar.gz",
        bytes: 28491024,
        sha256: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        signatureRelPath: "darwin/Ferryx.app.tar.gz.sig",
        targets: ["darwin-aarch64"],
      },
      {
        kind: "dmg",
        name: "Ferryx.dmg",
        relPath: "darwin/Ferryx.dmg",
        bytes: 35123456,
        sha256: "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789",
        signatureRelPath: null,
        targets: [],
      },
    ];
  } else if (host === "omaki") {
    artifacts = [
      {
        kind: "appimage",
        name: "Ferryx_amd64.AppImage",
        relPath: "linux/Ferryx_amd64.AppImage",
        bytes: 45123456,
        sha256: "1123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        signatureRelPath: "linux/Ferryx_amd64.AppImage.sig",
        targets: ["linux-x86_64"],
      },
      {
        kind: "deb",
        name: "Ferryx_amd64.deb",
        relPath: "linux/Ferryx_amd64.deb",
        bytes: 15123456,
        sha256: "2223456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        signatureRelPath: null,
        targets: [],
      },
    ];
  } else if (host === "maho-win") {
    artifacts = [
      {
        kind: "msix",
        name: "Ferryx_x64.msix",
        relPath: "windows/Ferryx_x64.msix",
        bytes: 55123456,
        sha256: "3323456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        signatureRelPath: null,
        targets: [],
      },
    ];
  }

  return {
    schemaVersion: 1,
    runId: plan.runId,
    host,
    commitSha: plan.commitSha,
    appVersion: plan.appVersion,
    completedAt: "2026-09-08T12:30:00.000Z",
    exitCode: 0,
    artifacts,
    ...overrides,
  };
}

// ------------------- parsePlan tests -------------------

test("parsePlan accepts valid standard plan without NSIS migration", () => {
  const plan = makeValidPlan();
  const parsed = parsePlan(plan);
  assert.equal(parsed.runId, plan.runId);
  assert.equal(parsed.schemaVersion, 1);
  assert.equal(parsed.appVersion, "2026.908.1");
  assert.equal(parsed.msixVersion, "2026.908.1.0");
  assert.deepEqual(parsed.requiredTargets, [
    "darwin-aarch64",
    "linux-x86_64",
  ]);
});

test("parsePlan accepts valid plan with NSIS migration and windows-x86_64 target", () => {
  const plan = makeValidPlan({
    channels: { store: true, nsisMigration: true },
    requiredTargets: [
      "darwin-aarch64",
      "linux-x86_64",
      "windows-x86_64",
    ],
    toolchains: {
      node: ">=22.0.0",
      bun: ">=1.4.0",
      zig: "0.17.0",
      rust: "1.85.0",
      tauri: "2.3.0",
    },
  });
  const parsed = parsePlan(plan);
  assert.equal(parsed.channels.nsisMigration, true);
  assert.ok(parsed.requiredTargets.includes("windows-x86_64"));
});

test("parsePlan rejects unknown top-level properties and schema URLs", () => {
  assert.throws(
    () => parsePlan(makeValidPlan({ $schema: "https://ferryx.dev/schemas/release-plan-v1.json" })),
    /unexpected property: \$schema/i,
  );
  assert.throws(
    () => parsePlan(makeValidPlan({ credentials: "secret-token" })),
    /unexpected property: credentials/i,
  );
  assert.throws(
    () => parsePlan(makeValidPlan({ unknownField: true })),
    /unexpected property: unknownField/i,
  );
});

test("parsePlan rejects missing required plan properties", () => {
  const plan = makeValidPlan();
  delete plan.sourceDateEpoch;
  assert.throws(() => parsePlan(plan), /missing required property: sourceDateEpoch/i);
});

test("parsePlan rejects schemaVersion other than 1", () => {
  assert.throws(() => parsePlan(makeValidPlan({ schemaVersion: 2 })), /schemaVersion must be 1/i);
  assert.throws(() => parsePlan(makeValidPlan({ schemaVersion: "1" })), /schemaVersion must be 1/i);
});

test("parsePlan rejects non-canonical or invalid calendar tags", () => {
  assert.throws(() => parsePlan(makeValidPlan({ tag: "v2026.02.29" })), /invalid calendar date|leap year/i);
  assert.throws(() => parsePlan(makeValidPlan({ tag: "v2026.13.01" })), /month must be 1\.\.12/i);
  assert.throws(() => parsePlan(makeValidPlan({ tag: "v2025.12.31" })), /year must be >= 2026/i);
});

test("parsePlan rejects appVersion or msixVersion mismatch with tag", () => {
  assert.throws(
    () => parsePlan(makeValidPlan({ appVersion: "2026.908.2" })),
    /appVersion does not match tag/i,
  );
  assert.throws(
    () => parsePlan(makeValidPlan({ msixVersion: "2026.908.1.5" })),
    /msixVersion does not match tag/i,
  );
});

test("parsePlan rejects target/channel inconsistency", () => {
  // NSIS migration is false, but windows target included
  assert.throws(
    () =>
      parsePlan(
        makeValidPlan({
          channels: { store: true, nsisMigration: false },
          requiredTargets: [
            "darwin-aarch64",
            "linux-x86_64",
            "windows-x86_64",
          ],
        }),
      ),
    /target 'windows-x86_64' requires channels\.nsisMigration to be true/i,
  );

  // NSIS migration is true, but windows target missing
  assert.throws(
    () =>
      parsePlan(
        makeValidPlan({
          channels: { store: true, nsisMigration: true },
          requiredTargets: ["darwin-aarch64", "linux-x86_64"],
        }),
      ),
    /channels\.nsisMigration requires 'windows-x86_64' in requiredTargets/i,
  );
});

test("parsePlan rejects duplicate targets in requiredTargets", () => {
  assert.throws(
    () =>
      parsePlan(
        makeValidPlan({
          requiredTargets: [
            "darwin-aarch64",
            "darwin-aarch64",
            "linux-x86_64",
          ],
        }),
      ),
    /duplicate target/i,
  );
});

test("parsePlan validates toolchains strict keys", () => {
  // Missing required zig
  assert.throws(
    () =>
      parsePlan(
        makeValidPlan({
          toolchains: { node: ">=22.0.0", bun: ">=1.4.0" },
        }),
      ),
    /missing required toolchain: zig/i,
  );

  // Unknown toolchain key
  assert.throws(
    () =>
      parsePlan(
        makeValidPlan({
          toolchains: {
            node: ">=22.0.0",
            bun: ">=1.4.0",
            zig: "0.17.0",
            python: "3.12",
          },
        }),
      ),
    /unexpected toolchain property: python/i,
  );
});

test("parsePlan validates sourceDateEpoch and createdAt", () => {
  assert.throws(
    () => parsePlan(makeValidPlan({ sourceDateEpoch: -1 })),
    /sourceDateEpoch must be a positive integer/i,
  );
  assert.throws(
    () => parsePlan(makeValidPlan({ sourceDateEpoch: "1788868800" })),
    /sourceDateEpoch must be a positive integer/i,
  );
  assert.throws(
    () => parsePlan(makeValidPlan({ createdAt: "not-a-date" })),
    /createdAt must be a valid ISO 8601 date string/i,
  );
});

// ------------------- requiredKinds tests -------------------

test("requiredKinds returns the standard seventeen kinds without NSIS migration", () => {
  const plan = makeValidPlan();
  const kinds = requiredKinds(plan);
  assert.deepEqual(kinds, [
    "macos-updater",
    "dmg",
    "appimage",
    "deb",
    "msix",
    "cli-linux-amd64",
    "cli-bundle-linux-amd64",
    "cli-linux-amd64-headless",
    "cli-darwin-arm64",
    "cli-bundle-darwin-arm64",
    "cli-linux-arm64",
    "cli-darwin-amd64",
    "cli-bundle-darwin-amd64",
    "cli-windows-amd64",
    "rd-client-linux-amd64",
    "rd-client-darwin-arm64",
    "rd-client-windows-amd64",
  ]);
});

test("requiredKinds returns eighteen kinds when nsisMigration is true", () => {
  const plan = makeValidPlan({
    channels: { store: true, nsisMigration: true },
    requiredTargets: [
      "darwin-aarch64",
      "linux-x86_64",
      "windows-x86_64",
    ],
  });
  const kinds = requiredKinds(plan);
  assert.deepEqual(kinds, [
    "macos-updater",
    "dmg",
    "appimage",
    "deb",
    "msix",
    "cli-linux-amd64",
    "cli-bundle-linux-amd64",
    "cli-linux-amd64-headless",
    "cli-darwin-arm64",
    "cli-bundle-darwin-arm64",
    "cli-linux-arm64",
    "cli-darwin-amd64",
    "cli-bundle-darwin-amd64",
    "cli-windows-amd64",
    "rd-client-linux-amd64",
    "rd-client-darwin-arm64",
    "rd-client-windows-amd64",
    "nsis",
  ]);
});

// ------------------- parseReceipt tests -------------------

test("parseReceipt accepts valid host receipts bound to plan", () => {
  const plan = makeValidPlan();

  const macReceipt = parseReceipt(makeValidReceipt("macbook", plan), plan);
  assert.equal(macReceipt.host, "macbook");
  assert.equal(macReceipt.exitCode, 0);
  assert.equal(macReceipt.artifacts.length, 2);

  const linuxReceipt = parseReceipt(makeValidReceipt("omaki", plan), plan);
  assert.equal(linuxReceipt.host, "omaki");

  const winReceipt = parseReceipt(makeValidReceipt("maho-win", plan), plan);
  assert.equal(winReceipt.host, "maho-win");
});

test("parseReceipt accepts host receipts containing standalone ferryx-cli artifacts", () => {
  const plan = makeValidPlan();

  const linuxReceiptWithCli = makeValidReceipt("omaki", plan);
  linuxReceiptWithCli.artifacts.push(
    {
      kind: "cli-linux-amd64",
      name: "ferryx-cli-linux-amd64",
      relPath: "linux/ferryx-cli-linux-amd64",
      signatureRelPath: null,
      sha256: "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
      bytes: 1048576,
      targets: [],
    },
    {
      kind: "cli-linux-amd64-headless",
      name: "ferryx-cli-linux-amd64-headless",
      relPath: "linux/ferryx-cli-linux-amd64-headless",
      signatureRelPath: null,
      sha256: "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
      bytes: 524288,
      targets: [],
    },
  );
  const parsedLinux = parseReceipt(linuxReceiptWithCli, plan);
  assert.equal(parsedLinux.artifacts.length, 4);

  const macReceiptWithCli = makeValidReceipt("macbook", plan);
  macReceiptWithCli.artifacts.push({
    kind: "cli-darwin-arm64",
    name: "ferryx-cli-darwin-arm64",
    relPath: "darwin/ferryx-cli-darwin-arm64",
    signatureRelPath: null,
    sha256: "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
    bytes: 1048576,
    targets: [],
  });
  const parsedMac = parseReceipt(macReceiptWithCli, plan);
  assert.equal(parsedMac.artifacts.length, 3);
});

test("parseReceipt rejects unknown receipt properties or schema URLs", () => {
  const plan = makeValidPlan();
  assert.throws(
    () =>
      parseReceipt(
        makeValidReceipt("macbook", plan, { $schema: "https://ferryx.dev/schemas/build-receipt-v1.json" }),
        plan,
      ),
    /unexpected property: \$schema/i,
  );
  assert.throws(
    () =>
      parseReceipt(
        makeValidReceipt("macbook", plan, { extraProperty: 123 }),
        plan,
      ),
    /unexpected property: extraProperty/i,
  );
});

test("parseReceipt rejects non-zero exitCode", () => {
  const plan = makeValidPlan();
  assert.throws(
    () => parseReceipt(makeValidReceipt("macbook", plan, { exitCode: 1 }), plan),
    /exitCode must be 0/i,
  );
});

test("parseReceipt rejects mismatched runId, commitSha, or appVersion against plan", () => {
  const plan = makeValidPlan();
  assert.throws(
    () => parseReceipt(makeValidReceipt("macbook", plan, { runId: "mismatch" }), plan),
    /runId mismatch/i,
  );
  assert.throws(
    () =>
      parseReceipt(
        makeValidReceipt("macbook", plan, { commitSha: "0000000000000000000000000000000000000000" }),
        plan,
      ),
    /commitSha mismatch/i,
  );
  assert.throws(
    () => parseReceipt(makeValidReceipt("macbook", plan, { appVersion: "2026.908.9" }), plan),
    /appVersion mismatch/i,
  );
});

test("parseReceipt enforces host-to-kind bindings", () => {
  const plan = makeValidPlan();

  // macbook producing linux artifact
  const invalidMacReceipt = makeValidReceipt("macbook", plan, {
    artifacts: [
      {
        kind: "appimage",
        name: "Ferryx_amd64.AppImage",
        relPath: "linux/Ferryx_amd64.AppImage",
        bytes: 1234,
        sha256: "1123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        signatureRelPath: "linux/Ferryx_amd64.AppImage.sig",
        targets: ["linux-x86_64"],
      },
    ],
  });
  assert.throws(() => parseReceipt(invalidMacReceipt, plan), /kind 'appimage' not permitted for host 'macbook'/i);

  // omaki producing macos-updater
  const invalidOmakiReceipt = makeValidReceipt("omaki", plan, {
    artifacts: [
      {
        kind: "macos-updater",
        name: "Ferryx.app.tar.gz",
        relPath: "darwin/Ferryx.app.tar.gz",
        bytes: 1234,
        sha256: "1123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        signatureRelPath: "darwin/Ferryx.app.tar.gz.sig",
        targets: ["darwin-aarch64"],
      },
    ],
  });
  assert.throws(() => parseReceipt(invalidOmakiReceipt, plan), /kind 'macos-updater' not permitted for host 'omaki'/i);
});

test("parseReceipt validates targets against artifact kind", () => {
  const plan = makeValidPlan();

  // dmg with targets declared (must be empty)
  const invalidDmg = makeValidReceipt("macbook", plan, {
    artifacts: [
      {
        kind: "dmg",
        name: "Ferryx.dmg",
        relPath: "darwin/Ferryx.dmg",
        bytes: 1234,
        sha256: "1123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        signatureRelPath: null,
        targets: ["darwin-aarch64"],
      },
    ],
  });
  assert.throws(() => parseReceipt(invalidDmg, plan), /targets for kind 'dmg' must be empty/i);

  // updater kind with invalid target
  const invalidUpdater = makeValidReceipt("macbook", plan, {
    artifacts: [
      {
        kind: "macos-updater",
        name: "Ferryx.app.tar.gz",
        relPath: "darwin/Ferryx.app.tar.gz",
        bytes: 1234,
        sha256: "1123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        signatureRelPath: "darwin/Ferryx.app.tar.gz.sig",
        targets: ["windows-x86_64"],
      },
    ],
  });
  assert.throws(() => parseReceipt(invalidUpdater, plan), /invalid target 'windows-x86_64' for kind 'macos-updater'/i);
});

test("parseReceipt rejects artifact names not matching allowed extensions (e.g. .AppImage.tar.gz and .nsis.zip)", () => {
  const plan = makeValidPlan();

  // omaki appimage with .AppImage.tar.gz instead of .AppImage
  const invalidAppImageReceipt = makeValidReceipt("omaki", plan, {
    artifacts: [
      {
        kind: "appimage",
        name: "Ferryx_amd64.AppImage.tar.gz",
        relPath: "linux/Ferryx_amd64.AppImage.tar.gz",
        bytes: 45123456,
        sha256: "1123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        signatureRelPath: "linux/Ferryx_amd64.AppImage.tar.gz.sig",
        targets: ["linux-x86_64"],
      },
      {
        kind: "deb",
        name: "Ferryx_amd64.deb",
        relPath: "linux/Ferryx_amd64.deb",
        bytes: 40123456,
        sha256: "2223456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        signatureRelPath: null,
        targets: [],
      },
    ],
  });
  assert.throws(
    () => parseReceipt(invalidAppImageReceipt, plan),
    /does not match allowed extensions/i,
  );

  // maho-win nsis with .nsis.zip instead of -setup.exe
  const planWithNsis = makeValidPlan({ channels: { store: true, nsisMigration: true } });
  const invalidNsisReceipt = makeValidReceipt("maho-win", planWithNsis, {
    artifacts: [
      {
        kind: "msix",
        name: "Ferryx_x64.msix",
        relPath: "windows/Ferryx_x64.msix",
        bytes: 55123456,
        sha256: "3323456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        signatureRelPath: null,
        targets: [],
      },
      {
        kind: "nsis",
        name: "Ferryx_x64.nsis.zip",
        relPath: "windows/Ferryx_x64.nsis.zip",
        bytes: 48123456,
        sha256: "4423456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        signatureRelPath: "windows/Ferryx_x64.nsis.zip.sig",
        targets: ["windows-x86_64"],
      },
    ],
  });
  assert.throws(
    () => parseReceipt(invalidNsisReceipt, planWithNsis),
    /does not match allowed extensions/i,
  );
});

test("parseReceipt rejects unsafe relative paths and path traversal", () => {
  const plan = makeValidPlan();

  // Traversal in relPath
  const traversalReceipt = makeValidReceipt("macbook", plan, {
    artifacts: [
      {
        kind: "macos-updater",
        name: "Ferryx.app.tar.gz",
        relPath: "../etc/passwd",
        bytes: 1234,
        sha256: "1123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        signatureRelPath: "darwin/Ferryx.app.tar.gz.sig",
        targets: ["darwin-aarch64"],
      },
    ],
  });
  assert.throws(() => parseReceipt(traversalReceipt, plan), /relPath must be a safe relative path/i);

  // Absolute path
  const absoluteReceipt = makeValidReceipt("macbook", plan, {
    artifacts: [
      {
        kind: "macos-updater",
        name: "Ferryx.app.tar.gz",
        relPath: "/tmp/Ferryx.app.tar.gz",
        bytes: 1234,
        sha256: "1123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        signatureRelPath: "darwin/Ferryx.app.tar.gz.sig",
        targets: ["darwin-aarch64"],
      },
    ],
  });
  assert.throws(() => parseReceipt(absoluteReceipt, plan), /relPath must be a safe relative path/i);
});

test("parseReceipt requires signatureRelPath for updater kinds and permits null for installers", () => {
  const plan = makeValidPlan();

  // updater kind missing signatureRelPath
  const missingSigReceipt = makeValidReceipt("macbook", plan, {
    artifacts: [
      {
        kind: "macos-updater",
        name: "Ferryx.app.tar.gz",
        relPath: "darwin/Ferryx.app.tar.gz",
        bytes: 1234,
        sha256: "1123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        signatureRelPath: null,
        targets: ["darwin-aarch64"],
      },
    ],
  });
  assert.throws(() => parseReceipt(missingSigReceipt, plan), /signatureRelPath is required for updater kind 'macos-updater'/i);
});

test("parseReceipt rejects duplicate artifact kinds within a receipt", () => {
  const plan = makeValidPlan();
  const dupReceipt = makeValidReceipt("macbook", plan, {
    artifacts: [
      {
        kind: "macos-updater",
        name: "Ferryx.app.tar.gz",
        relPath: "darwin/Ferryx.app.tar.gz",
        bytes: 1234,
        sha256: "1123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        signatureRelPath: "darwin/Ferryx.app.tar.gz.sig",
        targets: ["darwin-aarch64"],
      },
      {
        kind: "macos-updater",
        name: "Ferryx2.app.tar.gz",
        relPath: "darwin/Ferryx2.app.tar.gz",
        bytes: 1234,
        sha256: "1123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        signatureRelPath: "darwin/Ferryx2.app.tar.gz.sig",
        targets: ["darwin-aarch64"],
      },
    ],
  });
  assert.throws(() => parseReceipt(dupReceipt, plan), /duplicate artifact kind 'macos-updater'/i);
});

test("parseReceipt accepts optional valid toolchains in receipt", () => {
  const plan = makeValidPlan();
  const receipt = parseReceipt(
    makeValidReceipt("macbook", plan, {
      toolchains: {
        node: "22.22.0",
        bun: "1.4.0",
        zig: "0.14.0",
        rust: "1.82.0",
        tauri: "2.3.0",
      },
    }),
    plan,
  );
  assert.equal(receipt.toolchains.node, "22.22.0");
  assert.equal(receipt.toolchains.rust, "1.82.0");
});

test("parseReceipt rejects unknown toolchains property or credentials in receipt", () => {
  const plan = makeValidPlan();
  assert.throws(
    () =>
      parseReceipt(
        makeValidReceipt("macbook", plan, {
          toolchains: {
            node: "22.22.0",
            apiToken: "secret_12345",
          },
        }),
        plan,
      ),
    /unexpected toolchain property: apiToken/i,
  );
});

test("parseReceipt rejects invalid toolchain field types in receipt", () => {
  const plan = makeValidPlan();
  assert.throws(
    () =>
      parseReceipt(
        makeValidReceipt("macbook", plan, {
          toolchains: {
            node: 1234,
          },
        }),
        plan,
      ),
    /toolchains\.node must be a non-empty string/i,
  );
});

test("parseReceipt rejects legacy compressed wrappers (.AppImage.tar.gz, .nsis.zip)", () => {
  const plan = makeValidPlan({
    channels: { store: true, nsisMigration: true },
    requiredTargets: [
      "darwin-aarch64",
      "linux-x86_64",
      "windows-x86_64",
    ],
  });

  // 1. appimage named .AppImage.tar.gz
  const invalidAppImageReceipt = makeValidReceipt("omaki", plan);
  invalidAppImageReceipt.artifacts[0].name = "Ferryx_amd64.AppImage.tar.gz";
  invalidAppImageReceipt.artifacts[0].relPath = "linux/Ferryx_amd64.AppImage.tar.gz";
  assert.throws(
    () => parseReceipt(invalidAppImageReceipt, plan),
    /does not match allowed extensions/i,
  );

  // 2. nsis named .nsis.zip
  const invalidNsisZipReceipt = makeValidReceipt("maho-win", plan);
  invalidNsisZipReceipt.artifacts.push({
    kind: "nsis",
    name: "Ferryx_x64.nsis.zip",
    relPath: "windows/Ferryx_x64.nsis.zip",
    bytes: 55123456,
    sha256: "3323456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
    signatureRelPath: "windows/Ferryx_x64.nsis.zip.sig",
    targets: ["windows-x86_64"],
  });
  assert.throws(
    () => parseReceipt(invalidNsisZipReceipt, plan),
    /does not match allowed extensions/i,
  );

  // 3. nsis named without -setup.exe (e.g. Ferryx_x64.exe)
  const invalidNsisExeReceipt = makeValidReceipt("maho-win", plan);
  invalidNsisExeReceipt.artifacts.push({
    kind: "nsis",
    name: "Ferryx_x64.exe",
    relPath: "windows/Ferryx_x64.exe",
    bytes: 55123456,
    sha256: "3323456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
    signatureRelPath: "windows/Ferryx_x64.exe.sig",
    targets: ["windows-x86_64"],
  });
  assert.throws(
    () => parseReceipt(invalidNsisExeReceipt, plan),
    /does not match allowed extensions/i,
  );
});

test("parseReceipt accepts receipts containing cli-linux-amd64 from host omaki", () => {
  const plan = makeValidPlan();
  const omakiReceipt = makeValidReceipt("omaki", plan);
  omakiReceipt.artifacts.push({
    kind: "cli-linux-amd64",
    name: "ferryx-cli-linux-amd64",
    relPath: "linux/ferryx-cli-linux-amd64",
    bytes: 12345678,
    sha256: "4423456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
    signatureRelPath: null,
    targets: [],
  });

  const parsed = parseReceipt(omakiReceipt, plan);
  assert.equal(parsed.host, "omaki");
  const cliArtifact = parsed.artifacts.find((a) => a.kind === "cli-linux-amd64");
  assert.ok(cliArtifact);
  assert.equal(cliArtifact.name, "ferryx-cli-linux-amd64");
  assert.equal(cliArtifact.relPath, "linux/ferryx-cli-linux-amd64");
  assert.deepEqual(cliArtifact.targets, []);

  // Also accept alternate extension name "ferryx-cli"
  const altReceipt = makeValidReceipt("omaki", plan, {
    artifacts: [
      {
        kind: "cli-linux-amd64",
        name: "ferryx-cli",
        relPath: "linux/ferryx-cli",
        bytes: 12345678,
        sha256: "4423456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        signatureRelPath: null,
        targets: [],
      },
    ],
  });
  const parsedAlt = parseReceipt(altReceipt, plan);
  assert.equal(parsedAlt.artifacts[0].name, "ferryx-cli");
});

test("parseReceipt accepts receipts containing cli-darwin-arm64 from host macbook", () => {
  const plan = makeValidPlan();
  const macReceipt = makeValidReceipt("macbook", plan);
  macReceipt.artifacts.push({
    kind: "cli-darwin-arm64",
    name: "ferryx-cli-darwin-arm64",
    relPath: "darwin/ferryx-cli-darwin-arm64",
    bytes: 23456789,
    sha256: "5523456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
    signatureRelPath: null,
    targets: [],
  });

  const parsed = parseReceipt(macReceipt, plan);
  assert.equal(parsed.host, "macbook");
  const cliArtifact = parsed.artifacts.find((a) => a.kind === "cli-darwin-arm64");
  assert.ok(cliArtifact);
  assert.equal(cliArtifact.name, "ferryx-cli-darwin-arm64");
  assert.equal(cliArtifact.relPath, "darwin/ferryx-cli-darwin-arm64");
  assert.deepEqual(cliArtifact.targets, []);

  // Also accept alternate extension name "ferryx-cli"
  const altReceipt = makeValidReceipt("macbook", plan, {
    artifacts: [
      {
        kind: "cli-darwin-arm64",
        name: "ferryx-cli",
        relPath: "darwin/ferryx-cli",
        bytes: 23456789,
        sha256: "5523456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        signatureRelPath: null,
        targets: [],
      },
    ],
  });
  const parsedAlt = parseReceipt(altReceipt, plan);
  assert.equal(parsedAlt.artifacts[0].name, "ferryx-cli");
});

test("parseReceipt accepts cli-bundle-linux-amd64 from omaki and cli-bundle-darwin-arm64 from macbook", () => {
  const plan = makeValidPlan();
  const linuxBundle = parseReceipt(
    makeValidReceipt("omaki", plan, {
      artifacts: [
        {
          kind: "cli-bundle-linux-amd64",
          name: "ferryx-cli-linux-amd64.tar.gz",
          relPath: "linux/ferryx-cli-linux-amd64.tar.gz",
          bytes: 23456789,
          sha256: "6623456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
          signatureRelPath: null,
          targets: [],
        },
      ],
    }),
    plan,
  );
  assert.equal(linuxBundle.artifacts[0].kind, "cli-bundle-linux-amd64");

  const macBundle = parseReceipt(
    makeValidReceipt("macbook", plan, {
      artifacts: [
        {
          kind: "cli-bundle-darwin-arm64",
          name: "ferryx-cli-darwin-arm64.tar.gz",
          relPath: "darwin/ferryx-cli-darwin-arm64.tar.gz",
          bytes: 23456789,
          sha256: "7723456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
          signatureRelPath: null,
          targets: [],
        },
        {
          kind: "cli-bundle-darwin-amd64",
          name: "ferryx-cli-darwin-amd64.tar.gz",
          relPath: "darwin/ferryx-cli-darwin-amd64.tar.gz",
          bytes: 12345678,
          sha256: "8823456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
          signatureRelPath: null,
          targets: [],
        },
      ],
    }),
    plan,
  );
  assert.equal(macBundle.artifacts[0].kind, "cli-bundle-darwin-arm64");
  assert.equal(macBundle.artifacts[1].kind, "cli-bundle-darwin-amd64");
});

test("parseReceipt enforces permitted hosts and targets for cli artifacts", () => {
  const plan = makeValidPlan();

  // macbook trying to claim cli-linux-amd64
  const invalidMacReceipt = makeValidReceipt("macbook", plan, {
    artifacts: [
      {
        kind: "cli-linux-amd64",
        name: "ferryx-cli-linux-amd64",
        relPath: "darwin/ferryx-cli-linux-amd64",
        bytes: 1234,
        sha256: "4423456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        signatureRelPath: null,
        targets: [],
      },
    ],
  });
  assert.throws(
    () => parseReceipt(invalidMacReceipt, plan),
    /kind 'cli-linux-amd64' not permitted for host 'macbook'/i,
  );

  // omaki trying to claim cli-darwin-arm64
  const invalidOmakiReceipt = makeValidReceipt("omaki", plan, {
    artifacts: [
      {
        kind: "cli-darwin-arm64",
        name: "ferryx-cli-darwin-arm64",
        relPath: "linux/ferryx-cli-darwin-arm64",
        bytes: 1234,
        sha256: "5523456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        signatureRelPath: null,
        targets: [],
      },
    ],
  });
  assert.throws(
    () => parseReceipt(invalidOmakiReceipt, plan),
    /kind 'cli-darwin-arm64' not permitted for host 'omaki'/i,
  );

  // non-empty targets rejected for cli artifacts (not updater)
  const invalidTargetsReceipt = makeValidReceipt("omaki", plan, {
    artifacts: [
      {
        kind: "cli-linux-amd64",
        name: "ferryx-cli-linux-amd64",
        relPath: "linux/ferryx-cli-linux-amd64",
        bytes: 1234,
        sha256: "4423456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        signatureRelPath: null,
        targets: ["linux-x86_64"],
      },
    ],
  });
  assert.throws(
    () => parseReceipt(invalidTargetsReceipt, plan),
    /targets for kind 'cli-linux-amd64' must be empty/i,
  );
});



// ------------------- Windows RD client zip contract -------------------
//
// The Windows client links FFmpeg dynamically: beside it on disk it needs avcodec/avutil/
// swscale/swresample, or Windows refuses to start it with 0xC0000135 (STATUS_DLL_NOT_FOUND),
// measured 2026-11-10. One release asset cannot carry several files, so the artifact is a zip
// whose members the contract pins.

test("the Windows RD client artifact is a zip that must carry the client and its FFmpeg DLLs", () => {
  const def = KIND_DEFINITIONS["rd-client-windows-amd64"];
  assert.equal(def.stableAlias, "ferryx-rd-client-windows-amd64.zip");
  assert.deepEqual(def.allowedExtensions, ["-windows-amd64.zip"]);
  assert.deepEqual(def.zipEntries, [
    "ferryx-rd-client.exe",
    "avcodec-*.dll",
    "avutil-*.dll",
    "swscale-*.dll",
    "swresample-*.dll",
  ]);
  // Every other kind is a single file, so nothing else gains a zip requirement by accident.
  for (const [kind, other] of Object.entries(KIND_DEFINITIONS)) {
    if (kind === "rd-client-windows-amd64") continue;
    assert.equal(other.zipEntries, undefined, `${kind} must not require zip members`);
  }
});

test("a Windows RD client receipt naming a bare .exe is refused", () => {
  const plan = makeValidPlan();
  const receipt = makeValidReceipt("maho-win", plan);
  receipt.artifacts.push({
    kind: "rd-client-windows-amd64",
    name: "ferryx-rd-client-windows-amd64.exe",
    relPath: "windows/ferryx-rd-client-windows-amd64.exe",
    bytes: 11558912,
    sha256: "9123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
    signatureRelPath: null,
    targets: [],
  });
  assert.throws(
    () => parseReceipt(receipt, plan),
    /does not match allowed extensions/i,
  );
});

test("a Windows RD client receipt naming the zip is accepted", () => {
  const plan = makeValidPlan();
  const receipt = makeValidReceipt("maho-win", plan);
  receipt.artifacts.push({
    kind: "rd-client-windows-amd64",
    name: "ferryx-rd-client-windows-amd64.zip",
    relPath: "windows/ferryx-rd-client-windows-amd64.zip",
    bytes: 4558912,
    sha256: "9123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
    signatureRelPath: null,
    targets: [],
  });
  const parsed = parseReceipt(receipt, plan);
  assert.equal(parsed.artifacts.at(-1).kind, "rd-client-windows-amd64");
});

test("missingZipEntries names exactly the members an incomplete client zip lacks", () => {
  const complete = ["ferryx-rd-client.exe", "avcodec-63.dll", "avutil-61.dll", "swscale-10.dll", "swresample-7.dll"];
  assert.deepEqual(missingZipEntries("rd-client-windows-amd64", complete), []);
  assert.deepEqual(
    missingZipEntries("rd-client-windows-amd64", ["ferryx-rd-client.exe"]),
    ["avcodec-*.dll", "avutil-*.dll", "swscale-*.dll", "swresample-*.dll"],
  );
  assert.deepEqual(
    missingZipEntries("rd-client-windows-amd64", ["avcodec-63.dll", "avutil-61.dll", "swscale-10.dll", "swresample-7.dll"]),
    ["ferryx-rd-client.exe"],
  );
  // A DLL parked in a subdirectory does not satisfy a top-level requirement: Windows resolves
  // sidecars next to the executable, not in a nested folder.
  assert.deepEqual(
    missingZipEntries("rd-client-windows-amd64", ["ferryx-rd-client.exe", "dlls/avcodec-63.dll"]),
    ["avcodec-*.dll", "avutil-*.dll", "swscale-*.dll", "swresample-*.dll"],
  );
  // Kinds without a zip contract never report missing members.
  assert.deepEqual(missingZipEntries("cli-linux-amd64", []), []);
});

test("listZipEntries reads real archive member names and refuses non-zips", () => {
  const archive = buildZip([
    { name: "ferryx-rd-client.exe", body: "exe" },
    { name: "avcodec-63.dll", body: "avcodec" },
  ]);
  assert.deepEqual(listZipEntries(archive), ["ferryx-rd-client.exe", "avcodec-63.dll"]);
  assert.equal(listZipEntries(Buffer.from("not a zip at all")), null);
  assert.equal(listZipEntries(Buffer.alloc(0)), null);
  // A truncated archive has no readable central directory.
  assert.equal(listZipEntries(archive.subarray(0, 20)), null);
});
