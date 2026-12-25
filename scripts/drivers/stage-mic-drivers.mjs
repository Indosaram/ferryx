#!/usr/bin/env bun
/**
 * Stages the signed FerryxMic virtual microphone driver into the bundle payload, or omits it.
 *
 * The bundle never carries an unsigned driver. The signing scripts write the only accepted input:
 *   Windows: scripts/drivers/sign-windows-mic.ps1 -> src-tauri/resources/drivers/windows/signed/
 *            {x64,arm64}/{FerryxMic.inf,ferryxmic.sys,FerryxMic.cat} (Microsoft attestation-signed)
 *   macOS:   scripts/drivers/build-macos-mic.sh -> src-tauri/resources/drivers/macos/signed/
 *            FerryxMic.driver (Developer ID, hardened runtime, notarized and stapled)
 * each with a ferryxmic-signed.json manifest (sha256 of every file, the git tree of the driver
 * source it was built from). This script empties the payload directory the platform's tauri
 * config bundles (tauri.windows.conf.json / tauri.macos.conf.json), then copies the package in
 * only when the manifest matches the files byte for byte, the source tree matches HEAD in
 * everything the driver is built from (MACOS_NOT_BUILD_INPUT lists the rest), and the OS signature
 * checks pass (on Windows: the .sys and .cat are Microsoft-signed, and the .inf and
 * .sys are both members of that signed catalog):
 *   Windows: <resources>/drivers/windows/{FerryxMic.inf,ferryxmic.sys,FerryxMic.cat} for the
 *            target architecture (NSIS/MSI; the MSIX build never copies it)
 *   macOS:   <resources>/drivers/macos/FerryxMic.driver
 * On macOS the signature must also meet the requirement the app's installer enforces
 * (remote_desktop_host_mic.sh verify).
 * No signed package means the payload stays empty (only .gitkeep), the bundle has no driver and
 * the host reports the virtual microphone as unavailable; a Developer ID macOS release is refused
 * later by finalizeMacosBundle (scripts/lib/release-platforms.mjs). A package that is present but
 * fails a check stops the build. Linux has no driver: the host publishes a PipeWire source instead.
 *
 * Usage: bun scripts/drivers/stage-mic-drivers.mjs [--target <rust triple>]
 *          [--signed-dir <dir>] [--payload-dir <dir>]
 * The target defaults to TAURI_ENV_TARGET_TRIPLE, then the host triple.
 *        bun scripts/drivers/stage-mic-drivers.mjs --macos-build-inputs <git tree of drivers/macos>
 * prints the build input id the macOS signing script records.
 */
import { execFileSync, spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { cpSync, existsSync, mkdirSync, readFileSync, readdirSync, rmSync } from "node:fs";
import { dirname, join, relative, resolve, sep } from "node:path";
import { fileURLToPath } from "node:url";

export const REPO_ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "../..");
export const SIGNED_MANIFEST = "ferryxmic-signed.json";
export const WINDOWS_DRIVER_FILES = ["FerryxMic.cat", "FerryxMic.inf", "ferryxmic.sys"];
export const MICROSOFT_SIGNER = "CN=Microsoft Windows Hardware Compatibility Publisher";
/** The app's installer; its `verify` mode is the signature requirement an Install must pass. */
export const MACOS_DRIVER_INSTALLER = join(REPO_ROOT, "src-tauri/src/ipc/remote_desktop_host_mic.sh");
const KEEP = ".gitkeep";

/** The git paths of the driver sources a signed package is built from. */
export const DRIVER_SOURCE = {
  windows: "drivers/windows/FerryxMic",
  macos: "drivers/macos",
};

/**
 * Paths under drivers/macos that FerryxMic.driver is not built from: a change to only these keeps
 * the signed driver valid. Anything not matched here needs a new signing round.
 */
const MACOS_NOT_BUILD_INPUT = [/^FerryxMic\/(?:un)?install\.sh$/, /^FerryxMic\/tests\//];

/** Which driver a rust target triple bundles. */
export function driverTarget(triple) {
  if (/-pc-windows-/.test(triple)) {
    if (triple.startsWith("x86_64-")) return { platform: "windows", arch: "x64" };
    if (triple.startsWith("aarch64-")) return { platform: "windows", arch: "arm64" };
    throw new Error(`no FerryxMic driver build for ${triple} (x64 and ARM64 only)`);
  }
  if (/-apple-darwin$/.test(triple)) {
    if (!triple.startsWith("aarch64-")) throw new Error(`macOS is arm64 only; refusing ${triple}`);
    return { platform: "macos" };
  }
  return { platform: "none" };
}

export function hostTriple(platform = process.platform, arch = process.arch) {
  const cpu = arch === "arm64" ? "aarch64" : "x86_64";
  if (platform === "darwin") return `${cpu}-apple-darwin`;
  if (platform === "win32") return `${cpu}-pc-windows-msvc`;
  return `${cpu}-unknown-linux-gnu`;
}

function sha256(path) {
  return createHash("sha256").update(readFileSync(path)).digest("hex");
}

/** Every regular file under `dir`, as `/`-separated paths relative to it. */
function listFiles(dir) {
  const out = [];
  const walk = (current) => {
    for (const entry of readdirSync(current, { withFileTypes: true })) {
      const full = join(current, entry.name);
      if (entry.isDirectory()) walk(full);
      else if (entry.isSymbolicLink()) throw new Error(`symbolic link in signed package: ${full}`);
      else out.push(relative(dir, full).split(sep).join("/"));
    }
  };
  walk(dir);
  return out.sort();
}

function clearPayload(payloadDir) {
  mkdirSync(payloadDir, { recursive: true });
  for (const name of readdirSync(payloadDir)) {
    if (name !== KEEP) rmSync(join(payloadDir, name), { recursive: true, force: true });
  }
}

export function gitSourceTree(repoRoot, path) {
  return execFileSync("git", ["-C", repoRoot, "rev-parse", `HEAD:${path}`], { encoding: "utf8" }).trim();
}

/**
 * Id of everything in the git tree `tree` of drivers/macos that FerryxMic.driver is built from: the
 * sha256 of its `git ls-tree -r` lines without MACOS_NOT_BUILD_INPUT. The signing script records it,
 * so comparing needs no older git objects and works in a shallow clone.
 */
export function macosBuildInputs(repoRoot, tree) {
  const listing = execFileSync("git", ["-C", repoRoot, "ls-tree", "-r", "-z", tree], { encoding: "utf8" });
  const hash = createHash("sha256");
  for (const line of listing.split("\0").filter(Boolean)) {
    const path = line.slice(line.indexOf("\t") + 1);
    if (!MACOS_NOT_BUILD_INPUT.some((pattern) => pattern.test(path))) hash.update(`${line}\n`);
  }
  return hash.digest("hex");
}

/** Throws unless the signed package was built from the driver source `current`, HEAD's tree. */
function checkSource({ manifest, repoRoot, current }) {
  const { platform, sourceTree, buildInputs } = manifest;
  if (sourceTree === current) return;
  if (platform === "macos" && buildInputs && buildInputs === macosBuildInputs(repoRoot, current)) return;
  throw new Error(
    `the signed ${platform} package was built from ${DRIVER_SOURCE[platform]} tree ${sourceTree}, ` +
      `but HEAD has ${current}, which builds another driver; sign the current driver again`,
  );
}

/** Default signature checks; each throws with the reason the file is not acceptable. */
export const defaultVerifiers = {
  windows(path) {
    if (process.platform !== "win32") {
      throw new Error(`the Microsoft signature of ${path} can only be checked on Windows; build Windows bundles on Windows`);
    }
    const script =
      "$s = Get-AuthenticodeSignature -LiteralPath $env:FERRYXMIC_VERIFY_PATH; " +
      "[pscustomobject]@{ status = [string]$s.Status; subject = if ($s.SignerCertificate) { $s.SignerCertificate.Subject } else { '' } } | ConvertTo-Json -Compress";
    const result = spawnSync("powershell", ["-NoProfile", "-NonInteractive", "-Command", script], {
      encoding: "utf8",
      env: { ...process.env, FERRYXMIC_VERIFY_PATH: path },
    });
    if (result.error) throw result.error;
    if (result.status !== 0) throw new Error(`Get-AuthenticodeSignature failed for ${path}: ${result.stderr.trim()}`);
    const { status, subject } = JSON.parse(result.stdout.trim());
    if (status !== "Valid") throw new Error(`${path} is not Microsoft-signed (signature status ${status})`);
    if (!subject.startsWith(MICROSOFT_SIGNER)) {
      throw new Error(`${path} is signed by '${subject}', not '${MICROSOFT_SIGNER}'`);
    }
  },
  /**
   * `file` must be listed in the signed driver catalog `catalog`. A driver package is installed
   * from its INF, and PnP checks the INF and every file it copies against the catalog hashes, so an
   * INF that is not in the catalog could never install. `signtool verify /pa /c` looks the file's
   * hash up in the catalog and validates the catalog's signature chain with the default Authenticode
   * policy (the Microsoft signer itself is checked by `windows` above).
   */
  windowsCatalog(catalog, file) {
    if (process.platform !== "win32") {
      throw new Error(`catalog membership of ${file} can only be checked on Windows; build Windows bundles on Windows`);
    }
    const script =
      "$kits = (Get-ItemProperty 'HKLM:\\SOFTWARE\\Microsoft\\Windows Kits\\Installed Roots' -ErrorAction SilentlyContinue).KitsRoot10; " +
      "if (-not $kits) { [Console]::Error.WriteLine('Windows Kits 10 is not installed: signtool.exe is needed'); exit 3 }; " +
      "$tool = Get-ChildItem (Join-Path $kits 'bin') -Recurse -Filter signtool.exe -ErrorAction SilentlyContinue | " +
      "Where-Object { $_.FullName -match '\\\\x64\\\\' } | Sort-Object FullName -Descending | Select-Object -First 1; " +
      "if (-not $tool) { [Console]::Error.WriteLine(\"signtool.exe not found under $kits\"); exit 3 }; " +
      "& $tool.FullName verify /pa /c $env:FERRYXMIC_CATALOG $env:FERRYXMIC_MEMBER 2>&1 | Out-String | Write-Output; exit $LASTEXITCODE";
    const result = spawnSync("powershell", ["-NoProfile", "-NonInteractive", "-Command", script], {
      encoding: "utf8",
      env: { ...process.env, FERRYXMIC_CATALOG: catalog, FERRYXMIC_MEMBER: file },
    });
    if (result.error) throw result.error;
    const output = `${result.stdout}${result.stderr}`.trim();
    if (result.status === 3) throw new Error(`cannot check catalog membership of ${file}: ${output}`);
    if (result.status !== 0) throw new Error(`${file} is not covered by the signed catalog ${catalog}: ${output}`);
  },
  macos(path, run = (cmd, args) => spawnSync(cmd, args, { encoding: "utf8" })) {
    if (process.platform !== "darwin") {
      throw new Error(`the Developer ID signature of ${path} can only be checked on macOS; build macOS bundles on macOS`);
    }
    const verify = run("codesign", ["--verify", "--strict", "--deep", path]);
    if (verify.status !== 0) throw new Error(`codesign --verify rejected ${path}: ${verify.stderr.trim()}`);
    const details = run("codesign", ["-dv", "--verbose=4", path]);
    const text = `${details.stdout}${details.stderr}`;
    if (!/^Authority=Developer ID Application: /m.test(text)) throw new Error(`${path} is not signed with a Developer ID Application identity`);
    if (!/^CodeDirectory .*flags=0x[0-9a-f]+\([^)]*runtime[^)]*\)/m.test(text)) throw new Error(`${path} is not signed with the hardened runtime`);
    // The installer's own check (identifier and team), so a driver it would refuse never ships.
    const installer = run("/bin/bash", ["-p", MACOS_DRIVER_INSTALLER, "verify", path]);
    if (installer.status !== 0) {
      throw new Error(`${path} does not meet the signature requirement of ${MACOS_DRIVER_INSTALLER}, so Install would fail: ${installer.stderr.trim()}`);
    }
    const staple = run("xcrun", ["stapler", "validate", path]);
    if (staple.status !== 0) throw new Error(`${path} has no valid stapled notarization ticket: ${`${staple.stdout}${staple.stderr}`.trim()}`);
  },
};

/**
 * Empties `payloadDir` and stages the verified signed package into it.
 * Returns `{ staged, reason }`; throws when a signed package is present but not acceptable.
 */
export function stageMicDrivers({
  target,
  repoRoot = REPO_ROOT,
  signedDir,
  payloadDir,
  verifiers = defaultVerifiers,
  sourceTree = (path) => gitSourceTree(repoRoot, path),
  log = (line) => console.log(`stage-mic-drivers: ${line}`),
}) {
  const driver = driverTarget(target);
  if (driver.platform === "none") {
    log(`${target} bundles no virtual microphone driver (Linux publishes a PipeWire source)`);
    return { staged: false, reason: "no-driver-platform" };
  }
  const base = join(repoRoot, "src-tauri/resources/drivers", driver.platform);
  signedDir ??= join(base, "signed");
  payloadDir ??= join(base, "payload");
  clearPayload(payloadDir);
  try {
    return stageSigned({ driver, repoRoot, signedDir, payloadDir, verifiers, sourceTree, log });
  } catch (error) {
    clearPayload(payloadDir);
    throw error;
  }
}

function stageSigned({ driver, repoRoot, signedDir, payloadDir, verifiers, sourceTree, log }) {
  const manifestPath = join(signedDir, SIGNED_MANIFEST);
  if (!existsSync(manifestPath)) {
    if (existsSync(signedDir) && readdirSync(signedDir).some((name) => name !== KEEP)) {
      throw new Error(`${signedDir} holds files but no ${SIGNED_MANIFEST}; only the signing script may write there`);
    }
    log(`no signed ${driver.platform} package in ${signedDir}: the bundle omits the virtual microphone driver`);
    return { staged: false, reason: "no-signed-package" };
  }

  const manifest = JSON.parse(readFileSync(manifestPath, "utf8"));
  if (manifest.schema !== 1 || manifest.platform !== driver.platform) {
    throw new Error(`${manifestPath} is not a schema 1 ${driver.platform} manifest`);
  }
  checkSource({ manifest, repoRoot, current: sourceTree(DRIVER_SOURCE[driver.platform]) });
  const listed = Object.keys(manifest.files ?? {}).sort();
  const present = listFiles(signedDir).filter((name) => name !== SIGNED_MANIFEST && name !== KEEP);
  if (JSON.stringify(listed) !== JSON.stringify(present)) {
    throw new Error(`${signedDir} does not match its manifest: listed [${listed.join(", ")}], present [${present.join(", ")}]`);
  }
  for (const name of listed) {
    const actual = sha256(join(signedDir, name));
    if (actual !== manifest.files[name]) throw new Error(`${name} sha256 ${actual} does not match the manifest (${manifest.files[name]})`);
  }

  if (driver.platform === "windows") {
    const sources = WINDOWS_DRIVER_FILES.map((name) => join(signedDir, driver.arch, name));
    for (const file of sources) {
      if (!existsSync(file)) throw new Error(`the signed package has no ${driver.arch}/${file.split(sep).pop()}`);
    }
    const checkPackage = (dir) => {
      const at = (name) => join(dir, name);
      for (const name of WINDOWS_DRIVER_FILES.filter((n) => !n.endsWith(".inf"))) verifiers.windows(at(name));
      for (const name of WINDOWS_DRIVER_FILES.filter((n) => !n.endsWith(".cat"))) verifiers.windowsCatalog(at("FerryxMic.cat"), at(name));
    };
    checkPackage(join(signedDir, driver.arch));
    for (const file of sources) cpSync(file, join(payloadDir, file.split(sep).pop()));
    checkPackage(payloadDir);
  } else {
    const bundle = join(signedDir, "FerryxMic.driver");
    if (!existsSync(join(bundle, "Contents/Info.plist"))) throw new Error(`the signed package has no FerryxMic.driver bundle`);
    verifiers.macos(bundle);
    const staged = join(payloadDir, "FerryxMic.driver");
    cpSync(bundle, staged, { recursive: true });
    verifiers.macos(staged);
  }
  log(`staged the signed ${driver.platform}${driver.arch ? ` ${driver.arch}` : ""} driver (source tree ${manifest.sourceTree}) into ${payloadDir}`);
  return { staged: true, reason: "signed" };
}

function parseArgs(argv) {
  const args = {};
  for (let i = 0; i < argv.length; i += 2) {
    const key = { "--target": "target", "--signed-dir": "signedDir", "--payload-dir": "payloadDir" }[argv[i]];
    if (!key || argv[i + 1] === undefined) throw new Error(`usage: stage-mic-drivers.mjs [--target <triple>] [--signed-dir <dir>] [--payload-dir <dir>]`);
    args[key] = key === "target" ? argv[i + 1] : resolve(argv[i + 1]);
  }
  return args;
}

if (import.meta.main) {
  try {
    const argv = process.argv.slice(2);
    if (argv.length === 2 && argv[0] === "--macos-build-inputs") {
      console.log(macosBuildInputs(REPO_ROOT, argv[1]));
    } else {
      const args = parseArgs(argv);
      args.target ??= process.env.TAURI_ENV_TARGET_TRIPLE || hostTriple();
      stageMicDrivers(args);
    }
  } catch (error) {
    console.error(`stage-mic-drivers: ${error.message}`);
    process.exit(1);
  }
}
