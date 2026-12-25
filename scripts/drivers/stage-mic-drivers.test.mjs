import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import test from "node:test";
import { pathToFileURL } from "node:url";
import { MACOS_DRIVER_INSTALLER, REPO_ROOT, SIGNED_MANIFEST, defaultVerifiers, driverTarget, macosBuildInputs, stageMicDrivers } from "./stage-mic-drivers.mjs";

const STAGE_BIN = join(REPO_ROOT, "scripts/drivers/stage-mic-drivers.mjs");
const TREE = "1111111111111111111111111111111111111111";
const accept = { windows() {}, windowsCatalog() {}, macos() {} };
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

function gitIn(repo, ...args) {
  const res = spawnSync("git", ["-C", repo, "-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false", ...args], { encoding: "utf8" });
  assert.equal(res.status, 0, res.stderr);
  return res.stdout.trim();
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
  const members = [];
  const verifiers = {
    windows: (p) => checked.push(p),
    windowsCatalog: (cat, file) => members.push([cat, file]),
    macos() {},
  };
  const result = stage(root, "aarch64-pc-windows-msvc", { verifiers });
  assert.deepEqual(result, { staged: true, reason: "signed" });
  assert.deepEqual(readdirSync(payload).sort(), [".gitkeep", "FerryxMic.cat", "FerryxMic.inf", "ferryxmic.sys"]);
  assert.equal(readFileSync(join(payload, "ferryxmic.sys"), "utf8"), "sys-arm64");
  // .cat and .sys are checked in the signed package and again after the copy.
  assert.equal(checked.length, 4);
  // The .inf and .sys must be members of the catalog next to them, in both places.
  const signedArm64 = join(root, "signed/arm64");
  assert.deepEqual(members, [
    [join(signedArm64, "FerryxMic.cat"), join(signedArm64, "FerryxMic.inf")],
    [join(signedArm64, "FerryxMic.cat"), join(signedArm64, "ferryxmic.sys")],
    [join(payload, "FerryxMic.cat"), join(payload, "FerryxMic.inf")],
    [join(payload, "FerryxMic.cat"), join(payload, "ferryxmic.sys")],
  ]);
});

test("an INF the signed catalog does not cover is never staged", (t) => {
  const root = tempDir(t);
  const payload = payloadWithStale(root);
  signedPackage(join(root, "signed"), "windows", windowsFiles);
  const verifiers = {
    windows() {},
    windowsCatalog(cat, file) {
      if (file.endsWith(".inf")) throw new Error(`${file} is not covered by the signed catalog ${cat}`);
    },
    macos() {},
  };
  assert.throws(() => stage(root, "x86_64-pc-windows-msvc", { verifiers }), /FerryxMic\.inf is not covered by the signed catalog/);
  assert.deepEqual(readdirSync(payload), [".gitkeep"]);
});

test("an unsigned driver is never staged: a failing signature check stops the build", (t) => {
  const root = tempDir(t);
  const payload = payloadWithStale(root);
  signedPackage(join(root, "signed"), "windows", windowsFiles);
  const reject = {
    windows(p) {
      throw new Error(`${p} is not Microsoft-signed (signature status NotSigned)`);
    },
    windowsCatalog() {},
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

/**
 * Stages a package signed from the first commit of a driver repository whose second commit writes
 * `changed` under `source`. It stages in a shallow clone, which has no object of the signed source.
 */
function stageAfterChange(t, { platform, source, target, files, changed }) {
  const root = tempDir(t);
  const repo = join(root, "repo");
  for (const path of ["FerryxMic/src/driver.cpp", "FerryxMic/install.sh", "FerryxMic/uninstall.sh", "FerryxMic/tests/checkpoint/run.sh", "install.sh"]) {
    writeFile(join(repo, source, path), "signed");
  }
  gitIn(repo, "init", "--quiet");
  gitIn(repo, "add", ".");
  gitIn(repo, "commit", "--quiet", "-m", "driver");
  const sourceTree = gitIn(repo, "rev-parse", `HEAD:${source}`);
  const buildInputs = platform === "macos" ? macosBuildInputs(repo, sourceTree) : undefined;
  signedPackage(join(root, "signed"), platform, files, { sourceTree, buildInputs });
  for (const path of changed) writeFile(join(repo, source, path), "changed after signing");
  gitIn(repo, "add", ".");
  gitIn(repo, "commit", "--quiet", "-m", "change");
  const clone = join(root, "clone");
  gitIn(repo, "clone", "--quiet", "--depth", "1", pathToFileURL(repo).href, clone);
  return stage(root, target, { repoRoot: clone, sourceTree: undefined });
}

const macosDriver = {
  platform: "macos",
  source: "drivers/macos",
  target: "aarch64-apple-darwin",
  files: { "FerryxMic.driver/Contents/Info.plist": "<plist/>" },
};

test("a macOS driver stays valid when only its test scripts changed after signing", (t) => {
  const changed = ["FerryxMic/install.sh", "FerryxMic/uninstall.sh", "FerryxMic/tests/checkpoint/run.sh", "FerryxMic/tests/new.sh"];
  assert.equal(stageAfterChange(t, { ...macosDriver, changed }).staged, true);
});

test("a macOS driver is rejected when anything else changed after signing", (t) => {
  for (const path of ["FerryxMic/src/driver.cpp", "FerryxMic/build.sh", "third_party/libASPL/src/Device.cpp", "FerryxMic/src/install.sh", "install.sh"]) {
    assert.throws(
      () => stageAfterChange(t, { ...macosDriver, changed: ["FerryxMic/install.sh", path] }),
      /sign the current driver again/,
      path,
    );
  }
});

test("a macOS driver without a build input id is valid only for the very tree it was signed from", (t) => {
  const root = tempDir(t);
  signedPackage(join(root, "signed"), "macos", macosDriver.files, { sourceTree: "2".repeat(40) });
  assert.throws(() => stage(root, "aarch64-apple-darwin"), /sign the current driver again/);
});

test("CLI: prints the build input id the macOS signing script records", () => {
  const tree = gitIn(REPO_ROOT, "rev-parse", "HEAD:drivers/macos");
  const res = spawnSync("bun", [STAGE_BIN, "--macos-build-inputs", tree], { encoding: "utf8" });
  assert.equal(res.status, 0, res.stderr);
  assert.equal(res.stdout.trim(), macosBuildInputs(REPO_ROOT, tree));
});

test("a Windows driver is rejected when any source file changed after signing", (t) => {
  const windowsDriver = { platform: "windows", source: "drivers/windows/FerryxMic", target: "x86_64-pc-windows-msvc", files: windowsFiles };
  assert.throws(() => stageAfterChange(t, { ...windowsDriver, changed: ["install.sh"] }), /sign the current driver again/);
});

test("a manifest for the other platform is rejected", (t) => {
  const root = tempDir(t);
  signedPackage(join(root, "signed"), "macos", windowsFiles);
  assert.throws(() => stage(root, "x86_64-pc-windows-msvc"), /not a schema 1 windows manifest/);
});

test("a verified macOS driver is staged", (t) => {
  const root = tempDir(t);
  const payload = payloadWithStale(root);
  signedPackage(join(root, "signed"), "macos", {
    "FerryxMic.driver/Contents/Info.plist": "<plist/>",
    "FerryxMic.driver/Contents/MacOS/FerryxMic": "mach-o",
    "FerryxMic.driver/Contents/_CodeSignature/CodeResources": "seal",
  });
  const checked = [];
  const result = stage(root, "aarch64-apple-darwin", { verifiers: { windows() {}, windowsCatalog() {}, macos: (p) => checked.push(p) } });
  assert.equal(result.staged, true);
  assert.deepEqual(readdirSync(payload).sort(), [".gitkeep", "FerryxMic.driver"]);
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

// A driver catalog made with makecat and signed by a throwaway code-signing certificate that is
// trusted as a root only for this test. Trusting a root changes the machine, so this runs only on a
// GitHub Actions runner (an ephemeral VM).
const CATALOG_FIXTURE = String.raw`
$ErrorActionPreference = 'Stop'
$dir = $env:FERRYXMIC_FIXTURE
$kits = (Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows Kits\Installed Roots').KitsRoot10
$bin = Get-ChildItem (Join-Path $kits 'bin') -Directory | Where-Object { Test-Path (Join-Path $_.FullName 'x64\makecat.exe') } |
  Sort-Object Name -Descending | Select-Object -First 1
if (-not $bin) { throw "makecat.exe not found under $kits" }
$cdf = @('[CatalogHeader]', 'Name=FerryxMic.cat', 'PublicVersion=0x0000001', 'EncodingType=0x00010001',
  'CATATTR1=0x10010001:OSAttr:2:10.0', '[CatalogFiles]', '<hash>FerryxMic.inf=FerryxMic.inf')
Set-Content -LiteralPath (Join-Path $dir 'FerryxMic.cdf') -Value $cdf -Encoding Ascii
Push-Location $dir
try {
  & (Join-Path $bin.FullName 'x64\makecat.exe') FerryxMic.cdf | Out-Null
  if ($LASTEXITCODE -ne 0) { throw "makecat failed: $LASTEXITCODE" }
} finally { Pop-Location }
$cert = New-SelfSignedCertificate -Type CodeSigningCert -Subject 'CN=Ferryx catalog test signer' -CertStoreLocation 'Cert:\CurrentUser\My' -NotAfter (Get-Date).AddDays(1)
$rootStore = New-Object System.Security.Cryptography.X509Certificates.X509Store('Root', 'LocalMachine')
$rootStore.Open('ReadWrite')
$rootStore.Add([System.Security.Cryptography.X509Certificates.X509Certificate2]::new($cert.RawData))
$rootStore.Close()
Write-Output $cert.Thumbprint
& (Join-Path $bin.FullName 'x64\signtool.exe') sign /sha1 $cert.Thumbprint /s My /fd sha256 (Join-Path $dir 'FerryxMic.cat') | Out-Null
if ($LASTEXITCODE -ne 0) { throw "signtool sign failed: $LASTEXITCODE" }
`;

const REMOVE_TEST_CERT = String.raw`
$ErrorActionPreference = 'Stop'
foreach ($location in @(@('My', 'CurrentUser'), @('Root', 'LocalMachine'))) {
  $store = New-Object System.Security.Cryptography.X509Certificates.X509Store($location[0], $location[1])
  $store.Open('ReadWrite')
  foreach ($found in @($store.Certificates.Find('FindByThumbprint', $env:FERRYXMIC_THUMBPRINT, $false))) { $store.Remove($found) }
  $store.Close()
}
`;

test(
  "Windows: catalog membership is checked with signtool against a real signed catalog",
  { skip: process.platform !== "win32" || process.env.GITHUB_ACTIONS !== "true" },
  (t) => {
    const dir = tempDir(t);
    writeFile(join(dir, "FerryxMic.inf"), "[Version]\r\nSignature=\"$WINDOWS NT$\"\r\nCatalogFile=FerryxMic.cat\r\n");
    const fixture = spawnSync("powershell", ["-NoProfile", "-NonInteractive", "-Command", CATALOG_FIXTURE], {
      encoding: "utf8",
      env: { ...process.env, FERRYXMIC_FIXTURE: dir },
    });
    const thumbprint = fixture.stdout.trim().split(/\r?\n/)[0] ?? "";
    if (/^[0-9A-F]{40}$/.test(thumbprint)) {
      t.after(() => {
        const removed = spawnSync("powershell", ["-NoProfile", "-NonInteractive", "-Command", REMOVE_TEST_CERT], {
          encoding: "utf8",
          env: { ...process.env, FERRYXMIC_THUMBPRINT: thumbprint },
        });
        assert.equal(removed.status, 0, removed.stderr);
      });
    }
    assert.equal(fixture.status, 0, fixture.stderr);
    const catalog = join(dir, "FerryxMic.cat");

    defaultVerifiers.windowsCatalog(catalog, join(dir, "FerryxMic.inf"));

    const mismatched = join(dir, "mismatched", "FerryxMic.inf");
    writeFile(mismatched, "[Version]\r\nSignature=\"$WINDOWS NT$\"\r\n; edited after signing\r\n");
    assert.throws(() => defaultVerifiers.windowsCatalog(catalog, mismatched), /FerryxMic\.inf is not covered by the signed catalog/);
  },
);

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

test("macOS: a Developer ID driver the installer refuses is rejected", { skip: process.platform !== "darwin" }, () => {
  const calls = [];
  // Every generic check passes, as it does for another team's Developer ID; the installer says no.
  const run = (cmd, args) => {
    calls.push([cmd, ...args]);
    if (args[0] === "-dv") {
      return { status: 0, stdout: "", stderr: "Authority=Developer ID Application: Someone Else (AAAAAAAAAA)\nCodeDirectory v=20500 flags=0x10000(runtime) hashes=1\n" };
    }
    return { status: args.includes(MACOS_DRIVER_INSTALLER) ? 30 : 0, stdout: "", stderr: "" };
  };
  assert.throws(() => defaultVerifiers.macos("/x/FerryxMic.driver", run), /Install would fail/);
  assert.deepEqual(calls.at(-1), ["/bin/bash", "-p", MACOS_DRIVER_INSTALLER, "verify", "/x/FerryxMic.driver"]);
});

test("macOS: the committed signed driver passes the gate, installer requirement included", { skip: process.platform !== "darwin" }, () => {
  defaultVerifiers.macos(join(REPO_ROOT, "src-tauri/resources/drivers/macos/signed/FerryxMic.driver"));
});

test("the runbook's macOS signing script is committed executable", () => {
  const listed = spawnSync("git", ["-C", REPO_ROOT, "ls-files", "-s", "scripts/drivers/build-macos-mic.sh"], { encoding: "utf8" });
  assert.equal(listed.status, 0, listed.stderr);
  assert.match(listed.stdout, /^100755 /);
});

test("the macOS signing script refuses a prebuilt bundle not built from HEAD's driver source", { skip: process.platform === "win32" }, (t) => {
  const root = tempDir(t);
  const repo = join(root, "repo");
  const env = { ...process.env };
  for (const name of ["CI", "GITHUB_ACTIONS", "FERRYX_MAC_SIGNING_IDENTITY", "FERRYX_NOTARY_PROFILE"]) delete env[name];
  const git = (...args) => gitIn(repo, ...args);
  const script = join(repo, "scripts/drivers/build-macos-mic.sh");
  const run = (...args) => spawnSync("bash", [script, ...args], { encoding: "utf8", env });
  mkdirSync(dirname(script), { recursive: true });
  copyFileSync(join(REPO_ROOT, "scripts/drivers/build-macos-mic.sh"), script);
  writeFile(join(repo, "drivers/macos/FerryxMic/build.sh"), 'mkdir -p "$FERRYXMIC_BUILD_DIR/FerryxMic.driver"\n');
  const library = join(root, "libASPL");
  writeFile(join(library, "src/Driver.cpp"), "library");
  gitIn(library, "init", "--quiet");
  gitIn(library, "add", ".");
  gitIn(library, "commit", "--quiet", "-m", "library");
  git("init", "--quiet");
  git("-c", "protocol.file.allow=always", "submodule", "--quiet", "add", library, "drivers/macos/third_party/libASPL");
  git("add", ".");
  git("commit", "--quiet", "-m", "driver");

  // CMake globs the submodule's sources, so an untracked one would be compiled in unrecorded.
  const stray = join(repo, "drivers/macos/third_party/libASPL/src/Stray.cpp");
  writeFile(stray, "stray");
  const dirty = run("--build-only", join(root, "build"));
  assert.equal(dirty.status, 1);
  assert.match(dirty.stderr, /drivers\/macos has uncommitted changes/);
  assert.ok(!existsSync(join(root, "build")), "nothing is built or recorded");
  rmSync(stray);

  const built = run("--build-only", join(root, "build"));
  assert.equal(built.status, 0, built.stderr);
  const bundle = join(root, "build/FerryxMic.driver");
  const record = `${bundle}.source-tree.txt`;
  assert.equal(readFileSync(record, "utf8").trim(), git("rev-parse", "HEAD:drivers/macos"));

  // A bundle of the current source gets past the check, to the missing platform or identity.
  const current = run("--bundle", bundle);
  assert.equal(current.status, 1);
  assert.match(current.stderr, /needs macOS|no signing identity/);

  writeFile(join(repo, "drivers/macos/FerryxMic/src/driver.cpp"), "changed");
  git("add", ".");
  git("commit", "--quiet", "-m", "change the driver");
  const stale = run("--bundle", bundle);
  assert.equal(stale.status, 1);
  assert.match(stale.stderr, /was built from drivers\/macos tree/);

  rmSync(record);
  const unrecorded = run("--bundle", bundle);
  assert.equal(unrecorded.status, 1);
  assert.match(unrecorded.stderr, /no record of the driver source/);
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
