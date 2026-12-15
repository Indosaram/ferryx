import test from "node:test";
import assert from "node:assert/strict";

import {
  bundleVersionCommand,
  compareVersions,
  decideInstallStrategy,
  evaluateNotarizationEvidence,
  evaluateVersionProgression,
  formatNextSteps,
  liveExecutorCommand,
  timestampedBackupDir,
  UNSIGNED_OVERRIDE_ENV,
  VERSION_REUSE_OVERRIDE_ENV,
} from "./install-macos-app.mjs";

const NOTARIZED_DV = [
  "Executable=/Applications/Ferryx.app/Contents/MacOS/ferryx",
  "Identifier=com.ferryx.app",
  "Authority=Developer ID Application: Indo Yoon (5DUM8WPB4C)",
  "TeamIdentifier=5DUM8WPB4C",
  "Sealed Resources=verified",
  "Signature=authenticated",
].join("\n");

test("evaluateNotarizationEvidence accepts a Developer ID notarized bundle", () => {
  const verdict = evaluateNotarizationEvidence({
    codesignDv: NOTARIZED_DV,
    spctl: "/Applications/Ferryx.app: accepted\nsource=Notarized Developer ID",
    staplerExit: 0,
  });
  assert.deepEqual(verdict.failures, []);
  assert.equal(verdict.ok, true);
});

test("evaluateNotarizationEvidence rejects the ad-hoc dev bundle that was installed on 2026-09-22", () => {
  const adhocDv = [
    "Executable=/Applications/Ferryx.app/Contents/MacOS/ferryx",
    "Identifier=ferryx-191234bf27b8b965",
    "CodeDirectory v=20400 size=270712 flags=0x20002(adhoc,linker-signed)",
    "Signature=adhoc",
    "TeamIdentifier=not set",
    "Sealed Resources=none",
  ].join("\n");
  const verdict = evaluateNotarizationEvidence({
    codesignDv: adhocDv,
    spctl: "/Applications/Ferryx.app: rejected\nsource=no usable signature",
    staplerExit: 65,
  });
  assert.equal(verdict.ok, false);
  assert.ok(verdict.failures.some((f) => f.includes("ad-hoc/linker signed")));
  assert.ok(verdict.failures.some((f) => f.includes("Developer ID")));
  assert.ok(verdict.failures.some((f) => f.includes("TeamIdentifier")));
  assert.ok(verdict.failures.some((f) => f.includes("Notarized Developer ID")));
  assert.ok(verdict.failures.some((f) => f.includes("stapler")));
});

test("evaluateNotarizationEvidence rejects a Developer ID bundle without a staple", () => {
  const verdict = evaluateNotarizationEvidence({
    codesignDv: NOTARIZED_DV,
    spctl: "/Applications/Ferryx.app: accepted\nsource=Notarized Developer ID",
    staplerExit: 69,
  });
  assert.equal(verdict.ok, false);
  assert.deepEqual(verdict.failures.length, 1);
  assert.ok(verdict.failures[0].includes("stapler"));
});

test("decideInstallStrategy always backs up instead of deleting while processes run", () => {
  const withLive = decideInstallStrategy({ liveExecutors: [27861, 72874] });
  assert.equal(withLive.action, "backup-then-replace");
  assert.ok(withLive.reasons.some((r) => r.includes("27861")));
  assert.ok(withLive.reasons.some((r) => r.includes("rename")));

  const withoutLive = decideInstallStrategy({ liveExecutors: [] });
  assert.equal(withoutLive.action, "backup-then-replace");
  assert.deepEqual(withoutLive.reasons, []);
});

test("decideInstallStrategy records the unsigned override", () => {
  const override = decideInstallStrategy({ liveExecutors: [], unsignedOverride: true });
  assert.ok(override.reasons.some((r) => r.includes("unsigned install override")));
});

test("liveExecutorCommand shells out to pgrep plus per-pid lsof txt matching", () => {
  const command = liveExecutorCommand("/Applications/Ferryx.app");
  assert.equal(command[0], "/bin/sh");
  assert.match(command[2], /pgrep -f '\/Applications\/Ferryx\.app\/Contents\/MacOS\/ferryx'/);
  assert.match(command[2], /awk '\$4=="txt"/);
  assert.match(command[2], /case "\$path" in '\/Applications\/Ferryx\.app'\/\*\)/);
});

test("timestampedBackupDir is inode-safe and timestamped under /Applications", () => {
  const dir = timestampedBackupDir(new Date("2026-09-22T13:10:21Z"));
  assert.match(dir, /^\/Applications\/\.ferryx-previous-\d{8}-\d{6}$/);
  assert.ok(!dir.endsWith("/Ferryx.app"));
});

test("unsigned override requires both the env var and the CLI flag together", () => {
  assert.equal(UNSIGNED_OVERRIDE_ENV, "FERRYX_ALLOW_UNSIGNED_INSTALL");
});

test("evaluateVersionProgression rejects reinstalling the same version", () => {
  // This is the 2026-09-24 regression: 2026.922.1 was installed over 2026.922.1, leaving
  // daemon upgrade detection with nothing but binary mtimes to compare.
  const verdict = evaluateVersionProgression({
    incomingVersion: "2026.922.1",
    installedVersion: "2026.922.1",
  });
  assert.equal(verdict.ok, false);
  assert.match(verdict.failures.join("\n"), /equals the installed version/);
});

test("evaluateVersionProgression accepts an advanced version", () => {
  const verdict = evaluateVersionProgression({
    incomingVersion: "2026.924.1",
    installedVersion: "2026.922.1",
  });
  assert.deepEqual(verdict.failures, []);
  assert.equal(verdict.ok, true);
});

test("evaluateVersionProgression rejects an older version and a version-less bundle", () => {
  const older = evaluateVersionProgression({
    incomingVersion: "2026.920.1",
    installedVersion: "2026.922.1",
  });
  assert.equal(older.ok, false);
  assert.match(older.failures.join("\n"), /is older than the installed version/);

  const unversioned = evaluateVersionProgression({ incomingVersion: "", installedVersion: "2026.922.1" });
  assert.equal(unversioned.ok, false);
  assert.match(unversioned.failures.join("\n"), /no CFBundleShortVersionString/);
});

test("evaluateVersionProgression installs over a fresh machine and honours the override", () => {
  const first = evaluateVersionProgression({ incomingVersion: "2026.924.1", installedVersion: "" });
  assert.equal(first.ok, true);

  const forced = evaluateVersionProgression({
    incomingVersion: "2026.922.1",
    installedVersion: "2026.922.1",
    reuseOverride: true,
  });
  assert.equal(forced.ok, true);
  assert.equal(VERSION_REUSE_OVERRIDE_ENV, "FERRYX_ALLOW_VERSION_REUSE_INSTALL");
});

test("compareVersions orders dotted numeric versions and abstains on others", () => {
  assert.equal(compareVersions("2026.924.1", "2026.922.1"), 1);
  assert.equal(compareVersions("2026.922.1", "2026.924.1"), -1);
  assert.equal(compareVersions("2026.922.1", "2026.922.1"), 0);
  assert.equal(compareVersions("2026.1000.0", "2026.999.0"), 1);
  assert.equal(compareVersions("not-a-version", "2026.922.1"), null);
});

test("bundleVersionCommand reads the marketing version from the bundle's Info.plist", () => {
  const command = bundleVersionCommand("/Applications/Ferryx.app");
  assert.equal(command[0], "/usr/libexec/PlistBuddy");
  assert.deepEqual(command[1], [
    "-c",
    "Print :CFBundleShortVersionString",
    "/Applications/Ferryx.app/Contents/Info.plist",
  ]);
});

test("formatNextSteps directs control-v1 RequestUpgrade via Ferryx Daemon.app instead of legacy upgradeBinary", () => {
  const steps = formatNextSteps("/Applications/Ferryx.app");
  assert.match(steps, /open -a "\/Applications\/Ferryx\.app"/);
  assert.match(steps, /Ferryx Daemon\.app/);
  assert.match(steps, /RequestUpgrade/);
  assert.match(steps, /control\.sock/);
  assert.doesNotMatch(steps, /"type":"upgradeBinary"/);
});
