import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import test from "node:test";
import { REPO_ROOT, SIGNED_MANIFEST, driverTarget, stageMicDrivers } from "./stage-mic-drivers.mjs";

const STAGE_BIN = join(REPO_ROOT, "scripts/drivers/stage-mic-drivers.mjs");
const TREE = "1111111111111111111111111111111111111111";
const accept = { windows() {}, macos() {} };
const quiet = () => {};

function tempDir(t) {
  const dir = mkdtempSync(join(tmpdir(), "stage-mic-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  return dir;
}

function writeFile(path, content) {
  mkdirSync(dirname(path), { recursive: true });
  writeFileSync(path, content);
}

/** A signed package laid out like sign-windows-mic.ps1 / build-macos-mic.sh write it. */
function signedPackage(dir, platform, files, overrides = {}) {
  const hashes = {};
  for (const [name, content] of Object.entries(files)) {
    writeFile(join(dir, name), content);
    hashes[name] = createHash("sha256").update(content).digest("hex");
  }
  const manifest = { schema: 1, platform, sourceTree: TREE, files: hashes, ...overrides };
  writeFile(join(dir, SIGNED_MANIFEST), JSON.stringify(manifest));
  return manifest;
}

const windowsFiles = {
  "x64/FerryxMic.cat": "cat-x64",
  "x64/FerryxMic.inf": "inf-x64",
  "x64/ferryxmic.sys": "sys-x64",
  "arm64/FerryxMic.cat": "cat-arm64",
  "arm64/FerryxMic.inf": "inf-arm64",
  "arm64/ferryxmic.sys": "sys-arm64",
};

function payloadWithStale(root) {
  const payload = join(root, "payload");
  writeFile(join(payload, ".gitkeep"), "");
  writeFile(join(payload, "stale.sys"), "unsigned leftover");
  return payload;
}

function stage(root, target, extra = {}) {
  return stageMicDrivers({
    target,
    repoRoot: REPO_ROOT,
    signedDir: join(root, "signed"),
    payloadDir: join(root, "payload"),
    verifiers: accept,
    sourceTree: () => TREE,
    log: quiet,
    ...extra,
  });
}

test("driverTarget maps release triples to the driver they bundle", () => {
  assert.deepEqual(driverTarget("x86_64-pc-windows-msvc"), { platform: "windows", arch: "x64" });
  assert.deepEqual(driverTarget("aarch64-pc-windows-msvc"), { platform: "windows", arch: "arm64" });
  assert.deepEqual(driverTarget("aarch64-apple-darwin"), { platform: "macos" });
  assert.deepEqual(driverTarget("x86_64-unknown-linux-gnu"), { platform: "none" });
  assert.throws(() => driverTarget("x86_64-apple-darwin"), /arm64 only/);
});

test("without a signed package the payload is emptied and the driver omitted", (t) => {
  const root = tempDir(t);
  const payload = payloadWithStale(root);
  const result = stage(root, "x86_64-pc-windows-msvc");
  assert.deepEqual(result, { staged: false, reason: "no-signed-package" });
  assert.deepEqual(readdirSync(payload), [".gitkeep"]);
});

test("a verified Windows package stages only the target architecture, flat", (t) => {
  const root = tempDir(t);
  const payload = payloadWithStale(root);
  signedPackage(join(root, "signed"), "windows", windowsFiles);
  const checked = [];
  const result = stage(root, "aarch64-pc-windows-msvc", { verifiers: { windows: (p) => checked.push(p), macos() {} } });
  assert.deepEqual(result, { staged: true, reason: "signed" });
  assert.deepEqual(readdirSync(payload).sort(), [".gitkeep", "FerryxMic.cat", "FerryxMic.inf", "ferryxmic.sys"]);
  assert.equal(readFileSync(join(payload, "ferryxmic.sys"), "utf8"), "sys-arm64");
  // .cat and .sys are checked in the signed package and again after the copy.
  assert.equal(checked.length, 4);
});

test("an unsigned driver is never staged: a failing signature check stops the build", (t) => {
  const root = tempDir(t);
  const payload = payloadWithStale(root);
  signedPackage(join(root, "signed"), "windows", windowsFiles);
  const reject = {
    windows(p) {
      throw new Error(`${p} is not Microsoft-signed (signature status NotSigned)`);
    },
    macos() {},
  };
  assert.throws(() => stage(root, "x86_64-pc-windows-msvc", { verifiers: reject }), /not Microsoft-signed/);
  assert.deepEqual(readdirSync(payload), [".gitkeep"]);
});

test("a file changed after signing is rejected", (t) => {
  const root = tempDir(t);
  const payload = payloadWithStale(root);
  signedPackage(join(root, "signed"), "windows", windowsFiles);
  writeFileSync(join(root, "signed/x64/ferryxmic.sys"), "rebuilt unsigned driver");
  assert.throws(() => stage(root, "x86_64-pc-windows-msvc"), /sha256 .* does not match the manifest/);
  assert.deepEqual(readdirSync(payload), [".gitkeep"]);
});

test("a file the manifest does not list is rejected", (t) => {
  const root = tempDir(t);
  signedPackage(join(root, "signed"), "windows", windowsFiles);
  writeFile(join(root, "signed/x64/extra.dll"), "smuggled");
  assert.throws(() => stage(root, "x86_64-pc-windows-msvc"), /does not match its manifest/);
});

test("files without a manifest are rejected rather than silently omitted", (t) => {
  const root = tempDir(t);
  writeFile(join(root, "signed/x64/ferryxmic.sys"), "unsigned build output");
  assert.throws(() => stage(root, "x86_64-pc-windows-msvc"), /holds files but no ferryxmic-signed\.json/);
});

test("a package signed from older driver source is rejected", (t) => {
  const root = tempDir(t);
  signedPackage(join(root, "signed"), "windows", windowsFiles, { sourceTree: "2".repeat(40) });
  assert.throws(() => stage(root, "x86_64-pc-windows-msvc"), /sign the current driver again/);
});

test("a manifest for the other platform is rejected", (t) => {
  const root = tempDir(t);
  signedPackage(join(root, "signed"), "macos", windowsFiles);
  assert.throws(() => stage(root, "x86_64-pc-windows-msvc"), /not a schema 1 windows manifest/);
});

test("a verified macOS driver is staged with its install scripts", (t) => {
  const root = tempDir(t);
  const payload = payloadWithStale(root);
  signedPackage(join(root, "signed"), "macos", {
    "FerryxMic.driver/Contents/Info.plist": "<plist/>",
    "FerryxMic.driver/Contents/MacOS/FerryxMic": "mach-o",
    "FerryxMic.driver/Contents/_CodeSignature/CodeResources": "seal",
  });
  const checked = [];
  const result = stage(root, "aarch64-apple-darwin", { verifiers: { windows() {}, macos: (p) => checked.push(p) } });
  assert.equal(result.staged, true);
  assert.deepEqual(readdirSync(payload).sort(), [".gitkeep", "FerryxMic.driver", "install.sh", "uninstall.sh"]);
  assert.ok(existsSync(join(payload, "FerryxMic.driver/Contents/MacOS/FerryxMic")));
  assert.deepEqual(checked, [join(root, "signed/FerryxMic.driver"), join(payload, "FerryxMic.driver")]);
});

test("Linux bundles no driver", (t) => {
  const root = tempDir(t);
  assert.deepEqual(stage(root, "x86_64-unknown-linux-gnu"), { staged: false, reason: "no-driver-platform" });
});

test("CLI: no signed package omits the driver and exits 0", (t) => {
  const root = tempDir(t);
  const payload = payloadWithStale(root);
  const res = spawnSync("bun", [STAGE_BIN, "--target", "x86_64-pc-windows-msvc", "--signed-dir", join(root, "signed"), "--payload-dir", payload], { encoding: "utf8" });
  assert.equal(res.status, 0, res.stderr);
  assert.match(res.stdout, /bundle omits the virtual microphone driver/);
  assert.deepEqual(readdirSync(payload), [".gitkeep"]);
});

test("CLI: a Windows package can only be accepted after a real Authenticode check", { skip: process.platform === "win32" }, (t) => {
  const root = tempDir(t);
  const payload = payloadWithStale(root);
  const tree = spawnSync("git", ["-C", REPO_ROOT, "rev-parse", "HEAD:drivers/windows/FerryxMic"], { encoding: "utf8" }).stdout.trim();
  signedPackage(join(root, "signed"), "windows", windowsFiles, { sourceTree: tree });
  const res = spawnSync("bun", [STAGE_BIN, "--target", "x86_64-pc-windows-msvc", "--signed-dir", join(root, "signed"), "--payload-dir", payload], { encoding: "utf8" });
  assert.equal(res.status, 1);
  assert.match(res.stderr, /can only be checked on Windows/);
  assert.deepEqual(readdirSync(payload), [".gitkeep"]);
});

test("Windows: the real Authenticode check rejects an unsigned package", { skip: process.platform !== "win32" }, (t) => {
  const root = tempDir(t);
  const payload = payloadWithStale(root);
  signedPackage(join(root, "signed"), "windows", windowsFiles);
  assert.throws(() => stage(root, "x86_64-pc-windows-msvc", { verifiers: undefined }), /is not Microsoft-signed \(signature status \w+\)/);
  assert.deepEqual(readdirSync(payload), [".gitkeep"]);
});

test("macOS: the real check rejects an ad-hoc signed driver bundle", { skip: process.platform !== "darwin" }, (t) => {
  const root = tempDir(t);
  const payload = payloadWithStale(root);
  const bundle = join(root, "signed/FerryxMic.driver");
  writeFile(join(bundle, "Contents/Info.plist"), '<?xml version="1.0" encoding="UTF-8"?>\n<plist version="1.0"><dict><key>CFBundleIdentifier</key><string>dev.ferryx.mic.test</string><key>CFBundleExecutable</key><string>FerryxMic</string></dict></plist>\n');
  mkdirSync(join(bundle, "Contents/MacOS"), { recursive: true });
  writeFileSync(join(bundle, "Contents/MacOS/FerryxMic"), readFileSync("/usr/bin/true"));
  const sign = spawnSync("codesign", ["--force", "--sign", "-", bundle], { encoding: "utf8" });
  assert.equal(sign.status, 0, sign.stderr);
  const files = {};
  const walk = (dir, prefix) => {
    for (const entry of readdirSync(dir, { withFileTypes: true })) {
      const rel = `${prefix}${entry.name}`;
      if (entry.isDirectory()) walk(join(dir, entry.name), `${rel}/`);
      else files[rel] = readFileSync(join(dir, entry.name));
    }
  };
  walk(bundle, "FerryxMic.driver/");
  signedPackage(join(root, "signed"), "macos", files);
  assert.throws(() => stage(root, "aarch64-apple-darwin", { verifiers: undefined }), /not signed with a Developer ID Application identity/);
  assert.deepEqual(readdirSync(payload), [".gitkeep"]);
});

test("tauri config bundles each driver payload only on its own platform", () => {
  const read = (name) => JSON.parse(readFileSync(join(REPO_ROOT, "src-tauri", name), "utf8"));
  assert.equal(read("tauri.windows.conf.json").bundle.resources["resources/drivers/windows/payload"], "drivers/windows");
  assert.equal(read("tauri.macos.conf.json").bundle.resources["resources/drivers/macos/payload"], "drivers/macos");
  for (const name of ["tauri.conf.json", "tauri.linux.conf.json"]) {
    const resources = JSON.stringify(read(name).bundle?.resources ?? {});
    assert.doesNotMatch(resources, /drivers/, `${name} must not bundle a driver`);
  }
  for (const platform of ["windows", "macos"]) {
    assert.ok(existsSync(join(REPO_ROOT, `src-tauri/resources/drivers/${platform}/payload/.gitkeep`)));
  }
});

test("the MSIX manifest declares the microphone device capability after the restricted capability", () => {
  const manifest = readFileSync(join(REPO_ROOT, "src-tauri/windows/msix/AppxManifest.xml"), "utf8");
  const capability = manifest.indexOf('<rescap:Capability Name="runFullTrust" />');
  const microphone = manifest.indexOf('<DeviceCapability Name="microphone" />');
  assert.ok(capability > 0 && microphone > capability, "DeviceCapability must follow Capability elements");
});
