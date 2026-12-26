import { createHash, randomUUID } from "node:crypto";
import { execFileSync, spawnSync } from "node:child_process";
import {
  chmodSync,
  cpSync,
  createReadStream,
  existsSync,
  lstatSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  readdirSync,
  rmSync,
  statSync,
  symlinkSync,
  writeFileSync,
} from "node:fs";
import { basename, dirname, join, resolve, sep } from "node:path";
import { tmpdir } from "node:os";
import { fileURLToPath } from "node:url";

import {
  formatStderrTail,
  redactProcessOutput,
  runHostScript,
  runProcess,
  quoteSh,
  quotePowerShell,
} from "./release-hosts.mjs";
import { downloadRelayFile, runRelayScript, uploadRelayFile } from "./release-relay.mjs";
import { verifyMinisign } from "./minisign-verify.mjs";
import { verifyFapResources } from "../fetch-fap.mjs";
import {
  assertDsymGate,
  isFile,
  produceDsymFromSlices,
  strippedForShipping,
  symbolCounts,
  uuidsOf,
} from "./release-dsym.mjs";
import {
  HELPER_BUNDLE_NAME,
  REQUIRED_APP_ENTITLEMENT_KEYS,
  REQUIRED_DAEMON_ENTITLEMENT_KEYS,
  assembleDaemonBundleFromBinary,
  assembleDaemonHelper,
  assertEmbeddedEntitlements,
  codesignArgs,
  helperBundlePath,
  readEntitlementsXml,
  sameEntitlements,
} from "../macos-daemon-helper.mjs";
import {
  parseReceipt,
  parsePlan,
  validateToolchains,
  KIND_DEFINITIONS,
  requiredKinds,
  VALID_HOSTS,
} from "./release-contract.mjs";

const REPO_ROOT = fileURLToPath(new URL("../..", import.meta.url));

/**
 * What the desktop app's `voice-processing` feature (WebRTC echo cancellation) needs on a compile
 * host: webrtc-audio-processing-sys copies its bundled sources with `cp`, builds them with meson
 * and ninja, and off MSVC renames their symbols with the pinned toolchain's rust-objcopy
 * (llvm-tools). cargo fetches the bindings and their GitLab submodule, and meson fetches abseil.
 * The abseil files are those of the submodule's subprojects/abseil-cpp.wrap: change them with it.
 */
const VOICE_MIN_MESON = "0.63";
const VOICE_ABSEIL = [
  {
    file: "abseil-cpp-20240722.0.tar.gz",
    url: "https://github.com/abseil/abseil-cpp/releases/download/20240722.0/abseil-cpp-20240722.0.tar.gz",
  },
  {
    file: "abseil-cpp_20240722.0-3_patch.zip",
    url: "https://wrapdb.mesonbuild.com/v2/abseil-cpp_20240722.0-3/get_patch",
  },
];
const VOICE_SUBMODULE = "https://gitlab.freedesktop.org/pulseaudio/webrtc-audio-processing.git";
const VOICE_CURL_ARGS = "-fsSL -r 0-0 --connect-timeout 10 --max-time 15";

function voiceBuildPins() {
  const toolchain = /^channel = "([^"]+)"/m.exec(readFileSync(join(REPO_ROOT, "rust-toolchain.toml"), "utf8"));
  const bindings = /^webrtc-audio-processing = \{ git = "([^"]+)", rev = "([0-9a-f]{40})"/m.exec(
    readFileSync(join(REPO_ROOT, "crates/ferryx-rd/ferryx-rd-render/Cargo.toml"), "utf8"),
  );
  if (!toolchain || !bindings) throw new Error("cannot read the pinned Rust toolchain or webrtc-audio-processing revision");
  return {
    toolchain: toolchain[1],
    // cargo's checkout of the pinned revision; with its submodule present cargo downloads nothing.
    checkout: `git/checkouts/webrtc-audio-processing-*/${bindings[2].slice(0, 7)}/webrtc-audio-processing-sys/webrtc-audio-processing/meson.build`,
    gitUrls: [bindings[1], VOICE_SUBMODULE].map((url) => `${url}/info/refs?service=git-upload-pack`),
  };
}

/** Shell lines that print the `voice.<key>=<value>` report voiceBuildReport reads. */
export function voiceBuildProbePosix() {
  const { toolchain, checkout, gitUrls } = voiceBuildPins();
  return `voice_reach() { curl ${VOICE_CURL_ARGS} -o /dev/null "$1" 2>/dev/null || echo "voice.unreachable=$1"; }
echo "voice.cp=$(command -v cp)"
echo "voice.meson=$(meson --version 2>/dev/null)"
echo "voice.ninja=$(ninja --version 2>/dev/null)"
voice_sysroot="$(RUSTUP_AUTO_INSTALL=0 RUSTUP_TOOLCHAIN=${toolchain} rustc --print sysroot 2>/dev/null)"
echo "voice.objcopy=$(ls "$voice_sysroot"/lib/rustlib/*/bin/rust-objcopy 2>/dev/null | head -1)"
${VOICE_ABSEIL.map(({ file, url }) => `[ -f "\${MESON_PACKAGE_CACHE_DIR:-/nonexistent}/${file}" ] || voice_reach '${url}'`).join("\n")}
if ! ls "\${CARGO_HOME:-$HOME/.cargo}"/${checkout} >/dev/null 2>&1; then
${gitUrls.map((url) => `  voice_reach '${url}'`).join("\n")}
fi
`;
}

/**
 * voiceBuildProbePosix for the probeMahoWin script, whose Get-ToolVersion it uses. MSVC builds skip
 * the symbol renaming, so they need no llvm-tools.
 */
function voiceBuildProbePowerShell() {
  const { checkout, gitUrls } = voiceBuildPins();
  return `$voiceUrls = @()
$voiceCache = $env:MESON_PACKAGE_CACHE_DIR
${VOICE_ABSEIL.map(({ file, url }) => `if (-not ($voiceCache -and (Test-Path -LiteralPath (Join-Path $voiceCache '${file}')))) { $voiceUrls += '${url}' }`).join("\n")}
$voiceCargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE '.cargo' }
if (-not (Test-Path -Path (Join-Path $voiceCargoHome '${checkout}'))) { $voiceUrls += ${gitUrls.map((url) => `'${url}'`).join(", ")} }
Write-Output "voice.cp=$((Get-Command cp.exe -ErrorAction SilentlyContinue).Source)"
Write-Output "voice.meson=$(Get-ToolVersion meson '--version')"
Write-Output "voice.ninja=$(Get-ToolVersion ninja '--version')"
Write-Output "voice.objcopy=not-needed"
foreach ($voiceUrl in $voiceUrls) {
    & curl.exe ${VOICE_CURL_ARGS.replaceAll(/(\S+)/g, "'$1'")} -o NUL $voiceUrl 2>$null
    if ($LASTEXITCODE -ne 0) { Write-Output "voice.unreachable=$voiceUrl" }
}
# An unreachable source is a reported failure, not the probe's own exit status.
$global:LASTEXITCODE = 0
`;
}

/** Reads a voice-build probe's output; `failures` says what `where` lacks and how to supply it. */
export function voiceBuildReport(stdout, where) {
  const values = {};
  const unreachable = [];
  for (const [, key, value] of stdout.matchAll(/^voice\.(\w+)=(.*)$/gm)) {
    if (key === "unreachable") unreachable.push(value.trim());
    else values[key] = value.trim();
  }
  const needs = "the WebRTC echo cancellation build (voice-processing) needs";
  const failures = [];
  if (!values.meson) {
    failures.push(`meson is missing on ${where}: ${needs} meson >= ${VOICE_MIN_MESON}`);
  } else {
    const [major, minor] = values.meson.split(".").map(Number);
    const [minMajor, minMinor] = VOICE_MIN_MESON.split(".").map(Number);
    if (!(major > minMajor || (major === minMajor && minor >= minMinor))) {
      failures.push(`meson ${values.meson} on ${where} is too old: ${needs} meson >= ${VOICE_MIN_MESON}`);
    }
  }
  if (!values.ninja) failures.push(`ninja is missing on ${where}: ${needs} it`);
  if (!values.cp) failures.push(`cp is missing on ${where}: ${needs} it (on Windows, a directory with cp.exe on PATH)`);
  if (!values.objcopy) {
    const { toolchain } = voiceBuildPins();
    failures.push(
      `llvm-tools is missing on ${where}: ${needs} rust-objcopy; run 'rustup component add --toolchain ${toolchain} llvm-tools' there`,
    );
  }
  for (const url of unreachable) failures.push(`${where} cannot download ${url}: ${needs} it`);
  return {
    voiceBuild: {
      meson: values.meson || null,
      ninja: values.ninja || null,
      cp: Boolean(values.cp),
      llvmTools: Boolean(values.objcopy),
      unreachable,
      ok: failures.length === 0,
    },
    failures,
  };
}

/**
 * Probes the local macOS host (macbook) for reachability, disk, toolchains, and signing.
 */
export async function probeMacbook(hostConfig, options = {}) {
  const failures = [];
  let reachable = false;
  let disk = { requiredBytes: hostConfig.minFreeBytes, availableBytes: 0, ok: false };
  let os = { platform: "darwin", arch: process.arch, ok: false };
  const tools = {};
  const signing = { hasSigningIdentity: false, hasNotaryProfile: false };
  let buildHost = null;
  let voiceBuild = null;

  try {
    // Reachability and OS/arch check
    const osOut = spawnSync("uname", ["-sm"], { encoding: "utf8" });
    if (osOut.status === 0) {
      reachable = true;
      const [sysName, machine] = osOut.stdout.trim().split(/\s+/);
      os = {
        platform: sysName.toLowerCase() === "darwin" ? "darwin" : sysName,
        arch: machine,
        ok: sysName.toLowerCase() === "darwin",
      };
      if (!os.ok) failures.push(`Expected darwin OS, got ${sysName}`);
    } else {
      failures.push("Failed to query uname on macbook");
    }

    // Disk budget probe (nearest existing parent)
    let checkPath = resolve(hostConfig.root);
    while (!existsSync(checkPath) && checkPath !== "/" && checkPath !== ".") {
      checkPath = dirname(checkPath);
    }
    const dfOut = spawnSync("df", ["-k", "-P", checkPath], { encoding: "utf8" });
    if (dfOut.status === 0) {
      const lines = dfOut.stdout.trim().split("\n");
      if (lines.length >= 2) {
        const parts = lines[1].trim().split(/\s+/);
        const availKb = Number(parts[3]);
        if (!Number.isNaN(availKb)) {
          const availBytes = availKb * 1024;
          const ok = availBytes >= hostConfig.minFreeBytes;
          disk = { requiredBytes: hostConfig.minFreeBytes, availableBytes: availBytes, ok };
          if (!ok) {
            failures.push(
              `Insufficient disk space on macbook: required ${hostConfig.minFreeBytes} bytes, available ${availBytes} bytes`,
            );
          }
        }
      }
    } else {
      failures.push("Failed to check disk space via df on macbook");
    }

    // Tools probe
    const toolQueries = [
      { name: "bun", cmd: "bun", args: ["--version"], regex: /^(\d+\.\d+\.\d+)/ },
      { name: "zig", cmd: "zig", args: ["version"], regex: /^(\d+\.\d+\.\d+)/ },
      { name: "rust", cmd: "rustc", args: ["--version"], regex: /^rustc (\d+\.\d+\.\d+)/ },
      { name: "cargo", cmd: "cargo", args: ["--version"], regex: /^cargo (\d+\.\d+\.\d+)/ },
      { name: "tauri", cmd: "bun", args: ["tauri", "--version"], regex: /tauri-cli (\d+\.\d+\.\d+)/ },
      { name: "node", cmd: "node", args: ["--version"], regex: /^v?(\d+\.\d+\.\d+)/ },
    ];

    // With a build host the compile runs there, so this Mac only needs bun (version stamp).
    for (const tq of hostConfig.buildSsh ? toolQueries.filter((query) => query.name === "bun") : toolQueries) {
      try {
        const res = spawnSync(tq.cmd, tq.args, { encoding: "utf8" });
        if (res.status === 0) {
          const out = (res.stdout || "") + (res.stderr || "");
          const match = out.match(tq.regex);
          const version = match ? match[1] : out.trim().split(/\s+/)[0];
          tools[tq.name] = { version, ok: true };
        } else {
          tools[tq.name] = { version: null, ok: false, error: "nonzero exit" };
          failures.push(`Tool ${tq.name} returned nonzero exit`);
        }
      } catch (err) {
        tools[tq.name] = { version: null, ok: false, error: err.message };
        failures.push(`Tool ${tq.name} not found: ${err.message}`);
      }
    }

    if (hostConfig.buildSsh) {
      buildHost = await probeMacosBuildHost(hostConfig, options);
      failures.push(...buildHost.failures);
    } else {
      const voice = voiceBuildReport(
        spawnSync("bash", ["-s"], { encoding: "utf8", input: voiceBuildProbePosix() }).stdout ?? "",
        "macbook",
      );
      voiceBuild = voice.voiceBuild;
      failures.push(...voice.failures);
    }

    // Check expectedTools if specified (on the build host when there is one)
    if (hostConfig.expectedTools) {
      const compileTools = buildHost ? buildHost.tools : tools;
      for (const [tool, expVer] of Object.entries(hostConfig.expectedTools)) {
        if (!compileTools[tool] || !compileTools[tool].ok) {
          failures.push(`Expected tool ${tool} version ${expVer} is missing`);
        }
      }
    }

    // Signing environment probe (booleans only, never emit secrets)
    if (hostConfig.signingIdentity) {
      const idOut = spawnSync("security", ["find-identity", "-v", "-p", "codesigning"], { encoding: "utf8" });
      if (idOut.status === 0 && idOut.stdout.includes(hostConfig.signingIdentity)) {
        signing.hasSigningIdentity = true;
      } else {
        failures.push(`Signing identity not found in keychain: '${hostConfig.signingIdentity}'`);
      }
    }

    if (hostConfig.notaryProfile) {
      const notOut = spawnSync(
        "xcrun",
        ["notarytool", "history", "--keychain-profile", hostConfig.notaryProfile, "--output-format", "json"],
        { encoding: "utf8" },
      );
      if (notOut.status === 0) {
        signing.hasNotaryProfile = true;
      } else {
        failures.push(
          `Notary profile '${hostConfig.notaryProfile}' invalid or missing via xcrun notarytool: ${(notOut.stderr || notOut.stdout).trim()}`,
        );
      }
    }
  } catch (err) {
    failures.push(`Macbook probe fatal error: ${err.message}`);
  }

  return {
    host: "macbook",
    platform: "darwin",
    reachable,
    disk,
    os,
    tools,
    ...(buildHost ? { buildHost } : { voiceBuild }),
    signing,
    ok: failures.length === 0,
    failures,
  };
}

/**
 * Probes the macbook's Darwin build host (`buildSsh`) over SSH: arm64 Darwin, free space under
 * `buildRoot` (against `minFreeBytes`), the compile toolchain on `path` and the WebRTC build's needs.
 */
export async function probeMacosBuildHost(hostConfig, options = {}) {
  const failures = [];
  const name = hostConfig.buildSsh;
  const result = { destination: name, reachable: false, os: null, disk: null, tools: {}, voiceBuild: null, failures };
  const pathPrefix = hostConfig.path ? `export PATH=${quoteSh(hostConfig.path)}:$PATH\n` : "";
  const script = `set -u
${pathPrefix}echo "os=$(uname -sm)"
p=${quoteSh(hostConfig.buildRoot)}
while [ ! -e "$p" ]; do p=$(dirname "$p"); done
echo "availKb=$(df -k -P "$p" | awk 'NR==2 {print $4}')"
echo "bun=$(bun --version 2>/dev/null)"
echo "zig=$(zig version 2>/dev/null)"
echo "rust=$(rustc --version 2>/dev/null | awk '{print $2}')"
echo "cargo=$(cargo --version 2>/dev/null | awk '{print $2}')"
echo "node=$(node --version 2>/dev/null | sed 's/^v//')"
${voiceBuildProbePosix()}`;
  let stdout;
  try {
    ({ stdout } = await runProcess(
      options.sshCommand || process.env.FERRYX_SSH_COMMAND || "ssh",
      ["-o", "BatchMode=yes", "-o", "ConnectTimeout=10", name, "bash", "-s"],
      { input: script, timeoutMs: options.timeoutMs ?? 60000 },
    ));
  } catch (error) {
    failures.push(`macOS build host '${name}' is unreachable: ${error.message}`);
    return result;
  }
  result.reachable = true;
  const values = Object.fromEntries(
    stdout.split("\n").filter((line) => line.includes("=")).map((line) => [line.slice(0, line.indexOf("=")), line.slice(line.indexOf("=") + 1).trim()]),
  );
  result.os = { value: values.os ?? "", ok: values.os === "Darwin arm64" };
  if (!result.os.ok) failures.push(`macOS build host '${name}' must be Darwin arm64, got '${values.os ?? ""}'`);
  const availableBytes = Number(values.availKb) * 1024;
  result.disk = { requiredBytes: hostConfig.minFreeBytes, availableBytes, ok: availableBytes >= hostConfig.minFreeBytes };
  if (!result.disk.ok) {
    failures.push(`Insufficient disk space on macOS build host '${name}': required ${hostConfig.minFreeBytes} bytes, available ${availableBytes} bytes`);
  }
  for (const tool of ["bun", "zig", "rust", "cargo", "node"]) {
    const version = values[tool] || null;
    result.tools[tool] = { version, ok: Boolean(version) };
    // node is optional there: release-macos-prebuilt.sh records "none" without it.
    if (!version && tool !== "node") failures.push(`Required tool '${tool}' is missing on macOS build host '${name}'`);
  }
  const voice = voiceBuildReport(stdout, `macOS build host '${name}'`);
  result.voiceBuild = voice.voiceBuild;
  failures.push(...voice.failures);
  return result;
}

/**
 * Probes the remote Linux host (omaki) via SSH.
 */
export async function probeOmaki(hostConfig, options = {}) {
  const failures = [];
  let reachable = false;
  let disk = { requiredBytes: hostConfig.minFreeBytes, availableBytes: 0, ok: false };
  let os = { platform: "linux", arch: "x86_64", ok: false };
  let tools = {};
  const signing = {};
  const packages = {};
  let voiceBuild = null;

  const pathPrefix = hostConfig.path ? `export PATH="${hostConfig.path}:$PATH"\n` : "";
  const script = `
set -u
${pathPrefix}
# OS and Arch
OS_SYS="$(uname -s)"
OS_ARCH="$(uname -m)"

# Disk check
CHECK_PATH="${hostConfig.root}"
while [ ! -d "$CHECK_PATH" ] && [ "$CHECK_PATH" != "/" ]; do
  CHECK_PATH="$(dirname "$CHECK_PATH")"
done
DISK_LINE="$(df -k -P "$CHECK_PATH" 2>/dev/null | tail -1)"
AVAIL_KB="$(echo "$DISK_LINE" | awk '{print $4}')"

# Tools
BUN_V="$(bun --version 2>/dev/null || true)"
ZIG_V="$(zig version 2>/dev/null || true)"
RUST_V="$(rustc --version 2>/dev/null | awk '{print $2}' || true)"
CARGO_V="$(cargo --version 2>/dev/null | awk '{print $2}' || true)"
TAURI_V="$(cargo tauri --version 2>/dev/null | awk '{print $2}' || true)"
NODE_V="$(node --version 2>/dev/null || true)"

# Linux Packages
PKG_WEBKIT="$(pkg-config --modversion webkit2gtk-4.1 2>/dev/null || pkg-config --modversion webkit2gtk-4.0 2>/dev/null || true)"
PKG_GTK="$(pkg-config --modversion gtk+-3.0 2>/dev/null || true)"
PKG_ALSA="$(pkg-config --modversion alsa 2>/dev/null || true)"

${voiceBuildProbePosix()}
cat <<EOF
---PROBE_START---
{
  "os": { "sys": "$OS_SYS", "arch": "$OS_ARCH" },
  "availKb": "$AVAIL_KB",
  "tools": {
    "bun": "$BUN_V",
    "zig": "$ZIG_V",
    "rust": "$RUST_V",
    "cargo": "$CARGO_V",
    "tauri": "$TAURI_V",
    "node": "$NODE_V"
  },
  "packages": {
    "webkit2gtk": "$PKG_WEBKIT",
    "gtk3": "$PKG_GTK",
    "alsa": "$PKG_ALSA"
  }
}
---PROBE_END---
EOF
`;

  try {
    const res = await runHostScript(hostConfig, { posix: script }, options);
    reachable = true;
    const match = res.stdout.match(/---PROBE_START---\s*([\s\S]*?)\s*---PROBE_END---/);
    if (!match) {
      throw new Error(`Invalid probe response from omaki: ${res.stdout}`);
    }
    const data = JSON.parse(match[1]);

    // OS check
    os = {
      platform: data.os.sys.toLowerCase() === "linux" ? "linux" : data.os.sys,
      arch: data.os.arch,
      ok: data.os.sys.toLowerCase() === "linux" && data.os.arch === "x86_64",
    };
    if (!os.ok) failures.push(`Expected linux x86_64 on omaki, got ${data.os.sys} ${data.os.arch}`);

    // Disk check
    const availKb = Number(data.availKb);
    if (!Number.isNaN(availKb) && availKb > 0) {
      const availBytes = availKb * 1024;
      const ok = availBytes >= hostConfig.minFreeBytes;
      disk = { requiredBytes: hostConfig.minFreeBytes, availableBytes: availBytes, ok };
      if (!ok) {
        failures.push(
          `Insufficient disk space on omaki: required ${hostConfig.minFreeBytes} bytes, available ${availBytes} bytes`,
        );
      }
    } else {
      failures.push("Failed to parse disk availability on omaki");
    }

    // Tools check
    for (const [tool, ver] of Object.entries(data.tools)) {
      const ok = typeof ver === "string" && ver.trim() !== "";
      tools[tool] = { version: ver ? ver.trim() : null, ok };
      if (!ok) {
        failures.push(`Required tool '${tool}' is missing on omaki`);
      }
    }

    // Packages check
    for (const [pkg, ver] of Object.entries(data.packages)) {
      const ok = typeof ver === "string" && ver.trim() !== "";
      packages[pkg] = { version: ver ? ver.trim() : null, ok };
      if (!ok) {
        failures.push(`Required package '${pkg}' not found via pkg-config on omaki`);
      }
    }

    const voice = voiceBuildReport(res.stdout, "omaki");
    voiceBuild = voice.voiceBuild;
    failures.push(...voice.failures);
  } catch (err) {
    failures.push(`omaki probe error: ${err.message}`);
  }

  return {
    host: "omaki",
    platform: "linux",
    reachable,
    disk,
    os,
    tools,
    packages,
    voiceBuild,
    signing,
    ok: failures.length === 0,
    failures,
  };
}

/**
 * Probes the remote Windows host (maho-win) via SSH and PowerShell.
 */
export async function probeMahoWin(hostConfig, options = {}) {
  const failures = [];
  let reachable = false;
  let disk = { requiredBytes: hostConfig.minFreeBytes, availableBytes: 0, ok: false };
  let os = { platform: "win32", arch: "x64", ok: false };
  let tools = {};
  const signing = {};
  const windowsTools = {};
  let voiceBuild = null;

  const pathPrefix = hostConfig.path ? `$env:PATH = ${quotePowerShell(`${hostConfig.path};`)} + $env:PATH\n` : "";
  const script = `
${pathPrefix}$root = "${hostConfig.root}"
$driveLetter = $root.Substring(0, 1)
$drive = Get-PSDrive -Name $driveLetter -ErrorAction SilentlyContinue
$freeBytes = if ($drive) { $drive.Free } else { 0 }
# The cargo target lives on the system drive (%SystemDrive%/fxt/<hash>), not under the root.
$systemDrive = Get-PSDrive -Name $env:SystemDrive.Substring(0, 1) -ErrorAction SilentlyContinue
$systemFreeBytes = if ($systemDrive) { $systemDrive.Free } else { 0 }

$arch = [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString()

# Tools. The host script runs inside try/catch, where calling a command that does not exist ends
# the probe, so look each one up first.
function Get-ToolVersion([string]$name, [string]$versionArg) {
    if (Get-Command $name -ErrorAction SilentlyContinue) { & $name $versionArg 2>$null }
}
$bunV = Get-ToolVersion bun '--version'
$zigV = Get-ToolVersion zig 'version'
$rustV = ((Get-ToolVersion rustc '--version') -replace '^rustc\\s+', '' -replace '\\s+.*$', '')
$cargoV = ((Get-ToolVersion cargo '--version') -replace '^cargo\\s+', '' -replace '\\s+.*$', '')

# vswhere & link.exe
$vswhere = Join-Path ([Environment]::GetEnvironmentVariable('ProgramFiles(x86)')) "Microsoft Visual Studio/Installer/vswhere.exe"
$hasVswhere = Test-Path $vswhere
$linker = $null
if ($hasVswhere) {
    $inst = & $vswhere -latest -products * -property installationPath
    if ($inst) {
        $toolsDir = Join-Path $inst "VC/Tools/MSVC"
        if (Test-Path $toolsDir) {
            $latest = Get-ChildItem -Path $toolsDir -Directory | Sort-Object Name -Descending | Select-Object -First 1
            if ($latest) {
                $lp = Join-Path $latest.FullName "bin/Hostx64/x64/link.exe"
                if (Test-Path $lp) { $linker = $lp }
            }
        }
    }
}

# MakeAppx.exe
$sdkRoots = @("C:/Program Files (x86)/Windows Kits/10/bin", "C:/Program Files/Windows Kits/10/bin")
$makeAppx = $null
foreach ($r in $sdkRoots) {
    if (Test-Path $r) {
        $f = Get-ChildItem -Path $r -Filter "MakeAppx.exe" -Recurse -ErrorAction SilentlyContinue | Where-Object { $_.FullName -like "*x64*" } | Select-Object -First 1
        if ($f) { $makeAppx = $f.FullName; break }
    }
}

$probe = [PSCustomObject]@{
    arch = $arch
    freeBytes = $freeBytes
    systemFreeBytes = $systemFreeBytes
    tools = [PSCustomObject]@{
        bun = $bunV
        zig = $zigV
        rust = $rustV
        cargo = $cargoV
    }
    windows = [PSCustomObject]@{
        hasVswhere = $hasVswhere
        hasLinker = ($linker -ne $null)
        hasMakeAppx = ($makeAppx -ne $null)
    }
}

Write-Output "---PROBE_START---"
Write-Output ($probe | ConvertTo-Json -Compress)
Write-Output "---PROBE_END---"
${voiceBuildProbePowerShell()}`;

  try {
    const res = await runHostScript(hostConfig, { powershell: script }, options);
    reachable = true;
    const match = res.stdout.match(/---PROBE_START---\s*([\s\S]*?)\s*---PROBE_END---/);
    if (!match) {
      throw new Error(`Invalid probe response from maho-win: ${res.stdout}`);
    }
    const data = JSON.parse(match[1]);

    // OS check
    os = {
      platform: "win32",
      arch: data.arch.toLowerCase() === "x64" ? "x64" : data.arch,
      ok: data.arch.toLowerCase() === "x64",
    };
    if (!os.ok) failures.push(`Expected win32 x64 on maho-win, got ${data.arch}`);

    // Disk check
    const freeBytes = Number(data.freeBytes);
    const systemFreeBytes = Number(data.systemFreeBytes);
    const ok = freeBytes >= hostConfig.minFreeBytes && systemFreeBytes >= hostConfig.minFreeBytes;
    disk = { requiredBytes: hostConfig.minFreeBytes, availableBytes: freeBytes, systemAvailableBytes: systemFreeBytes, ok };
    if (!(freeBytes >= hostConfig.minFreeBytes)) {
      failures.push(
        `Insufficient disk space on maho-win: required ${hostConfig.minFreeBytes} bytes, available ${freeBytes} bytes`,
      );
    }
    if (!(systemFreeBytes >= hostConfig.minFreeBytes)) {
      failures.push(
        `Insufficient disk space on the maho-win system drive, which holds the cargo target: required ${hostConfig.minFreeBytes} bytes, available ${systemFreeBytes} bytes`,
      );
    }

    // Tools check
    for (const [tool, ver] of Object.entries(data.tools)) {
      const tOk = typeof ver === "string" && ver.trim() !== "";
      tools[tool] = { version: ver ? ver.trim() : null, ok: tOk };
      if (!tOk) {
        failures.push(`Required tool '${tool}' is missing on maho-win`);
      }
    }

    // Windows build tools check
    windowsTools.hasVswhere = Boolean(data.windows.hasVswhere);
    windowsTools.hasLinker = Boolean(data.windows.hasLinker);
    windowsTools.hasMakeAppx = Boolean(data.windows.hasMakeAppx);

    if (!windowsTools.hasVswhere) failures.push("vswhere.exe not found on maho-win");
    if (!windowsTools.hasLinker) failures.push("MSVC link.exe not found on maho-win");
    if (!windowsTools.hasMakeAppx) failures.push("Windows SDK MakeAppx.exe not found on maho-win");

    const voice = voiceBuildReport(res.stdout, "maho-win");
    voiceBuild = voice.voiceBuild;
    failures.push(...voice.failures);
  } catch (err) {
    failures.push(`maho-win probe error: ${err.message}`);
  }

  return {
    host: "maho-win",
    platform: "win32",
    reachable,
    disk,
    os,
    tools,
    windowsTools,
    voiceBuild,
    signing,
    ok: failures.length === 0,
    failures,
  };
}

/**
 * Runs preflight probes across all configured hosts.
 */
export async function preflightAll(config, options = {}) {
  const hosts = config.hosts;
  const [macbook, omaki, mahoWin] = await Promise.all([
    probeMacbook(hosts.macbook, options),
    probeOmaki(hosts.omaki, options),
    probeMahoWin(hosts["maho-win"], options),
  ]);

  const allHosts = {
    macbook,
    omaki,
    "maho-win": mahoWin,
  };

  const ok = macbook.ok && omaki.ok && mahoWin.ok;
  return { ok, hosts: allHosts };
}

/**
 * Creates git bundle files for source and ghostty repositories into the target directory.
 */
export function createGitBundles({ repoDir, ghosttyRepoDir, commitSha, ghosttyPin, outDir }) {
  if (!existsSync(repoDir)) throw new Error(`Source repo directory not found: ${repoDir}`);
  if (!existsSync(ghosttyRepoDir)) throw new Error(`Ghostty repo directory not found: ${ghosttyRepoDir}`);

  mkdirSync(outDir, { recursive: true });

  const sourceBundlePath = join(outDir, "source.bundle");
  const ghosttyBundlePath = join(outDir, "ghostty.bundle");

  const uniqueId = randomUUID().replace(/-/g, "").slice(0, 12);
  const tempRefSource = `refs/heads/bundle-release-${commitSha.slice(0, 8)}-${uniqueId}`;
  try {
    execFileSync("git", ["update-ref", tempRefSource, commitSha], { cwd: repoDir, stdio: "pipe" });
    execFileSync("git", ["bundle", "create", sourceBundlePath, "HEAD", tempRefSource], {
      cwd: repoDir,
      stdio: "pipe",
    });
  } finally {
    try {
      execFileSync("git", ["update-ref", "-d", tempRefSource], { cwd: repoDir, stdio: "pipe" });
    } catch {}
  }

  const tempRefGhostty = `refs/heads/bundle-ghostty-${ghosttyPin.slice(0, 8)}-${uniqueId}`;
  try {
    execFileSync("git", ["update-ref", tempRefGhostty, ghosttyPin], { cwd: ghosttyRepoDir, stdio: "pipe" });
    execFileSync("git", ["bundle", "create", ghosttyBundlePath, "HEAD", tempRefGhostty], {
      cwd: ghosttyRepoDir,
      stdio: "pipe",
    });
  } finally {
    try {
      execFileSync("git", ["update-ref", "-d", tempRefGhostty], { cwd: ghosttyRepoDir, stdio: "pipe" });
    } catch {}
  }

  const sourceBytes = readFileSync(sourceBundlePath);
  const ghosttyBytes = readFileSync(ghosttyBundlePath);

  const sourceBundleSha256 = createHash("sha256").update(sourceBytes).digest("hex");
  const ghosttyBundleSha256 = createHash("sha256").update(ghosttyBytes).digest("hex");

  return {
    sourceBundlePath,
    ghosttyBundlePath,
    sourceBundleSha256,
    ghosttyBundleSha256,
  };
}

/**
 * Creates a build receipt conforming to the release contract.
 */
export function createBuildReceipt({ host, runId, commitSha, appVersion, exitCode = 0, artifacts, toolchains }) {
  const receipt = {
    schemaVersion: 1,
    runId,
    host,
    commitSha,
    appVersion,
    completedAt: new Date().toISOString(),
    exitCode,
    artifacts,
    ...(toolchains ? { toolchains } : {}),
  };

  return receipt;
}

/**
 * Identifies the artifact kind from a filename and host.
 */
function identifyKind(filename, hostName) {
  for (const [kind, def] of Object.entries(KIND_DEFINITIONS)) {
    if (def.permittedHost === hostName) {
      for (const ext of def.allowedExtensions) {
        if (filename.endsWith(ext) && !filename.endsWith(".sig")) {
          return kind;
        }
      }
    }
  }
  return null;
}

/**
 * Scans artifacts staged in artifactsOutDir, computes sha256 checksums, and constructs receipt artifact entries.
 */
function scanAndVerifyArtifacts(artifactsOutDir, hostName, plan) {
  const files = readdirSync(artifactsOutDir);
  const artifacts = [];

  for (const file of files) {
    if (file.endsWith(".sig")) continue;
    const kind = identifyKind(file, hostName);
    if (!kind) continue;

    const kindDef = KIND_DEFINITIONS[kind];
    const fullPath = join(artifactsOutDir, file);
    const stat = statSync(fullPath);
    const bytes = stat.size;
    const content = readFileSync(fullPath);
    const sha256 = createHash("sha256").update(content).digest("hex");

    const platformSubdir = hostName === "macbook" ? "darwin" : hostName === "omaki" ? "linux" : "windows";
    const relPath = `${platformSubdir}/${file}`;

    let signatureRelPath = null;
    if (kindDef.isUpdater) {
      const sigFile = `${file}.sig`;
      const fullSigPath = join(artifactsOutDir, sigFile);
      if (existsSync(fullSigPath)) {
        signatureRelPath = `${platformSubdir}/${sigFile}`;
      } else {
        // Look for alternate naming if archive has .tar.gz
        const baseSigFile = file.replace(/\.app\.tar\.gz$/, ".app.tar.gz.sig");
        if (existsSync(join(artifactsOutDir, baseSigFile))) {
          signatureRelPath = `${platformSubdir}/${baseSigFile}`;
        }
      }
    }

    artifacts.push({
      kind,
      name: file,
      relPath,
      bytes,
      sha256,
      signatureRelPath,
      targets: kindDef.expectedTargets,
    });
  }

  return artifacts;
}

function parseBuildResult(stdout) {
  const match = stdout.match(/---BUILD_RESULT---\s*({[^\r\n]+})/);
  if (!match) throw new Error("Remote builder did not return a build result");
  return validateToolchains(JSON.parse(match[1]), { required: ["node", "bun", "zig", "rust"] });
}

/**
 * Every desktop release links FFmpeg through the default `remote-desktop` feature and bundles the
 * LGPL payload staged here. Release hosts build FFmpeg from the pinned tarball and point
 * FFMPEG_DIR at that prefix, which overrides the dev SDK path in .cargo/config.toml.
 */
export const FFMPEG_PAYLOAD_REL = "src-tauri/resources/ffmpeg/payload";
/** License notices tauri.conf.json bundles under `legal/` in the resource directory. */
const LEGAL_NOTICES = ["THIRD_PARTY_NOTICES.md", "abseil-cpp-20240722.0-LICENSE.txt"];

/**
 * Linux FFmpeg prelude: builds (or reuses a cached) LGPL FFmpeg prefix with
 * scripts/build-ffmpeg-lgpl.sh, stages it, and links against it (FFMPEG_DIR). The cache key is the
 * build script's sha256, so any change to the pinned FFmpeg or flags rebuilds.
 */
function linuxFfmpegPrelude(cacheRoot) {
  const triple = "x86_64-unknown-linux-gnu";
  return `ffmpeg_cache=${cacheRoot}
mkdir -p "$ffmpeg_cache"
ffmpeg_key="$(sha256sum "$source_dir/scripts/build-ffmpeg-lgpl.sh" | cut -c1-16)"
ffmpeg_prefix="$ffmpeg_cache/lgpl-$ffmpeg_key-noopenh264-$(uname -m)"
if [ ! -s "$ffmpeg_prefix/build-receipt.txt" ]; then
  rm -rf "$ffmpeg_prefix" "$ffmpeg_prefix.build"
  FERRYX_FFMPEG_OPENH264=0 bash "$source_dir/scripts/build-ffmpeg-lgpl.sh" "$ffmpeg_prefix" "$ffmpeg_prefix.build"
  rm -rf "$ffmpeg_prefix.build"
fi
bun "$source_dir/scripts/stage-ffmpeg.mjs" --target ${triple} --prefix "$ffmpeg_prefix" --prune
bun "$source_dir/scripts/stage-ffmpeg.mjs" --target ${triple} --check
export FFMPEG_DIR="$ffmpeg_prefix"
export LD_LIBRARY_PATH="$ffmpeg_prefix/lib\${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
ffmpeg_overlay="$source_dir/${FFMPEG_PAYLOAD_REL}/${triple}/tauri.ffmpeg.conf.json"
`;
}

export const DEFAULT_FOREIGN_BUILD_WAIT_MINUTES = 60;

/**
 * Minutes a generated release build script waits for another session's cargo/rustc on its host
 * before compiling anyway: FERRYX_RELEASE_FOREIGN_BUILD_WAIT_MINUTES, default 60, 0 turns the wait
 * off. v2026.1214.3's macOS compile shared maho-mac with a foreign `cargo test` (load average 130)
 * and took hours.
 */
export function foreignBuildWaitMinutes(env = process.env) {
  const raw = env?.FERRYX_RELEASE_FOREIGN_BUILD_WAIT_MINUTES;
  if (raw === undefined || raw === "") return DEFAULT_FOREIGN_BUILD_WAIT_MINUTES;
  const minutes = Number(raw);
  if (!Number.isFinite(minutes) || minutes < 0) {
    throw new Error(`FERRYX_RELEASE_FOREIGN_BUILD_WAIT_MINUTES must be a non-negative number of minutes, got '${raw}'`);
  }
  return minutes;
}

/**
 * Bash that blocks while cargo or rustc processes outside this script's own process group compile
 * on the host, for at most `capSeconds`, logging every `logEverySeconds` and naming what it waited
 * for. Past the cap it compiles anyway: a busy host slows the release, it does not stop it.
 *
 * A cargo/rustc counts only while it, or a process under it (build script, cc, linker), is
 * runnable (not stopped or a zombie) and its CPU time advanced by at least `minCpuPercent` of the
 * `sampleSeconds` between two samples. An idle `cargo run`, a suspended pane's build or an
 * orphaned cargo waiting on nothing does not hold the release.
 *
 * CPU time comes from `<procRoot>/<pid>/stat` (utime+stime in clock ticks) where that exists, as on
 * Linux, whose `ps time` has whole-second resolution and would raise a 5% floor over 5 s to 20%;
 * elsewhere from `ps time`, which macOS reports in hundredths of a second.
 */
export function foreignBuildWaitPosix({
  capSeconds,
  pollSeconds = 15,
  logEverySeconds = 300,
  sampleSeconds = 5,
  minCpuPercent = 5,
  procRoot = "/proc",
}) {
  if (!(capSeconds > 0)) return "";
  return `# Do not share cores with another session's build or test: wait while cargo/rustc compile on
# this host outside this script's process group (the release's own processes). One counts only
# while it or a process under it is runnable and used CPU between two samples.
# One line per process: pid ppid pgid state cpu-seconds comm.
ferryx_ps_sample() {
  if [ -r ${quoteSh(procRoot)}/self/stat ]; then
    ferryx_clk_tck=$(getconf CLK_TCK 2>/dev/null || echo 100)
    for ferryx_stat in ${quoteSh(procRoot)}/[0-9]*/stat; do
      if { read -r ferryx_stat_line < "$ferryx_stat"; } 2>/dev/null; then printf '%s\\n' "$ferryx_stat_line"; fi
    done | awk -v hz="$ferryx_clk_tck" '{
      # comm sits in parentheses and may hold spaces or parentheses itself.
      close_at = 0
      for (i = length($0); i > 0; i--) if (substr($0, i, 1) == ")") { close_at = i; break }
      open_at = index($0, "(")
      if (!open_at || close_at <= open_at) next
      if (split(substr($0, close_at + 2), f, " ") < 13) next
      printf "%s %s %s %s %.2f %s\\n", $1, f[2], f[3], f[1], (f[12] + f[13]) / hz, substr($0, open_at + 1, close_at - open_at - 1)
    }'
    return 0
  fi
  LC_ALL=C ps -A -o pid= -o ppid= -o pgid= -o state= -o time= -o comm=
}
ferryx_foreign_builds() {
  own_pgid=$(ps -o pgid= -p $$ | tr -d ' ')
  foreign_sample_before="$(ferryx_ps_sample)"
  sleep ${sampleSeconds}
  { printf '%s\\n--\\n' "$foreign_sample_before"; ferryx_ps_sample; } | awk -v own="$own_pgid" -v window=${sampleSeconds} -v pct=${minCpuPercent} '
    function cpu_seconds(t,   days, parts, n, i, total) {
      days = 0
      if (index(t, "-")) { days = substr(t, 1, index(t, "-") - 1); t = substr(t, index(t, "-") + 1) }
      n = split(t, parts, ":")
      total = 0
      for (i = 1; i <= n; i++) total = total * 60 + parts[i]
      return days * 86400 + total
    }
    $0 == "--" { after = 1; next }
    !after { before[$1] = cpu_seconds($5); next }
    {
      name = $0; sub(/^ *[0-9]+ +[0-9]+ +[0-9]+ +[^ ]+ +[^ ]+ +/, "", name); sub(/.*\\//, "", name)
      count++; order[count] = $1
      ppid[$1] = $2; pgid[$1] = $3; state[$1] = $4; cpu[$1] = cpu_seconds($5); comm[$1] = name
    }
    END {
      for (i = 1; i <= count; i++) {
        pid = order[i]
        used = cpu[pid] - ((pid in before) ? before[pid] : 0)
        if (state[pid] ~ /^[TtZ]/ || used <= 0 || used * 100 < pct * window) continue
        at = pid
        for (depth = 0; depth < 64 && (at in ppid); depth++) {
          if (comm[at] == "cargo" || comm[at] == "rustc") { if (pgid[at] != own) busy[at] = 1; break }
          if (ppid[at] == at) break
          at = ppid[at]
        }
      }
      for (i = 1; i <= count; i++) if (order[i] in busy) printf "%s %s; ", order[i], comm[order[i]]
    }'
}
foreign_wait_cap=${Math.ceil(capSeconds)}
foreign_wait_start=$(date +%s)
foreign_wait_seen=""
foreign_wait_logged=-1
while foreign_builds="$(ferryx_foreign_builds)"; [ -n "$foreign_builds" ]; do
  foreign_waited=$(( $(date +%s) - foreign_wait_start ))
  foreign_wait_seen="$foreign_builds"
  if [ "$foreign_waited" -ge "$foreign_wait_cap" ]; then
    echo "release-build: foreign cargo/rustc still running after $foreign_waited s (cap $foreign_wait_cap s); compiling anyway: $foreign_builds" >&2
    break
  fi
  if [ $(( foreign_waited / ${logEverySeconds} )) -ne "$foreign_wait_logged" ]; then
    foreign_wait_logged=$(( foreign_waited / ${logEverySeconds} ))
    echo "release-build: waiting for foreign cargo/rustc ($foreign_waited s of $foreign_wait_cap s): $foreign_builds" >&2
  fi
  sleep ${pollSeconds}
done
if [ -n "$foreign_wait_seen" ]; then
  echo "release-build: waited $(( $(date +%s) - foreign_wait_start )) s for foreign cargo/rustc: $foreign_wait_seen" >&2
fi
`;
}

const CARGO_TARGET_LOCK_SH = readFileSync(new URL("./cargo-target-lock.sh", import.meta.url), "utf8");

/**
 * Bash that takes the host-wide lock on a shared cargo target (scripts/lib/cargo-target-lock.sh)
 * and releases it when the script exits. `lockPath` is a shell word, already quoted. Another
 * release holding it is waited for at most `capSeconds`, then the build fails: unlike the
 * foreign-build wait, two releases never share one target.
 */
export function cargoTargetLockPosix({ lockPath, capSeconds }) {
  return `${CARGO_TARGET_LOCK_SH}trap ferryx_unlock_cargo_target EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM
ferryx_lock_cargo_target ${lockPath} ${Math.max(0, Math.ceil(capSeconds))}
`;
}

/**
 * PowerShell counterpart of cargoTargetLockPosix: an open handle on `lockPath` (a PowerShell
 * expression) with no sharing, which the OS releases when the process exits however it exits, so
 * a killed build leaves no stale lock. The script's `finally` disposes it.
 */
export function cargoTargetLockPowerShell({ lockPath, capSeconds }) {
  return `# One release at a time owns the cargo target, from its first compile to its last copy-out.
$cargoTargetLockPath = ${lockPath}
New-Item -ItemType Directory -Path (Split-Path -Parent $cargoTargetLockPath) -Force | Out-Null
$cargoTargetLockCap = ${Math.max(0, Math.ceil(capSeconds))}
$cargoTargetLockStart = Get-Date
$cargoTargetLockLogged = -1
$cargoTargetLock = $null
while (-not $cargoTargetLock) {
  try {
    $cargoTargetLock = [System.IO.File]::Open($cargoTargetLockPath, [System.IO.FileMode]::OpenOrCreate, [System.IO.FileAccess]::ReadWrite, [System.IO.FileShare]::None)
  } catch {
    $lockError = $_.Exception
    while ($lockError -and -not ($lockError -is [System.IO.IOException])) { $lockError = $lockError.InnerException }
    if (-not $lockError) { throw }
    $lockWaited = [int]((Get-Date) - $cargoTargetLockStart).TotalSeconds
    if ($lockWaited -ge $cargoTargetLockCap) { throw "Another release still holds $cargoTargetLockPath after $lockWaited s (cap $cargoTargetLockCap s); refusing to share its cargo target" }
    $lockBucket = [math]::Floor($lockWaited / 300)
    if ($lockBucket -ne $cargoTargetLockLogged) {
      $cargoTargetLockLogged = $lockBucket
      [Console]::Error.WriteLine("release-build: waiting for another release's lock $cargoTargetLockPath ($lockWaited s of $cargoTargetLockCap s)")
    }
    Start-Sleep -Seconds 15
  }
}
`;
}

/**
 * PowerShell counterpart of foreignBuildWaitPosix for the Windows build host: a cargo/rustc counts
 * only while its CPU time, or that of a process under it, advanced between two samples.
 */
export function foreignBuildWaitPowerShell({
  capSeconds,
  pollSeconds = 15,
  logEverySeconds = 300,
  sampleSeconds = 5,
  minCpuPercent = 5,
}) {
  if (!(capSeconds > 0)) return "";
  // Win32_Process reports CPU time in 100 ns units.
  const minCpuTicks = Math.ceil(sampleSeconds * minCpuPercent * 1e5);
  return `# Do not share cores with another session's build or test: wait while cargo/rustc compile on
# this host. The script has started no cargo of its own yet, so every one found is foreign. One
# counts only while it or a process under it used CPU between two samples.
function Get-FerryxCpuSample {
  $sample = @{}
  foreach ($process in @(Get-CimInstance -ClassName Win32_Process -ErrorAction SilentlyContinue)) {
    $sample[[int]$process.ProcessId] = [pscustomobject]@{
      Parent = [int]$process.ParentProcessId
      Name = ([string]$process.Name) -replace '\\.exe$', ''
      Cpu = [double]$process.KernelModeTime + [double]$process.UserModeTime
    }
  }
  $sample
}
function Get-FerryxForeignBuilds {
  $before = Get-FerryxCpuSample
  Start-Sleep -Seconds ${sampleSeconds}
  $after = Get-FerryxCpuSample
  $busy = @{}
  foreach ($processId in $after.Keys) {
    $used = $after[$processId].Cpu
    if ($before.ContainsKey($processId)) { $used -= $before[$processId].Cpu }
    if ($used -le 0 -or $used -lt ${minCpuTicks}) { continue }
    $at = $processId
    for ($depth = 0; $depth -lt 64 -and $after.ContainsKey($at); $depth++) {
      $name = $after[$at].Name
      if ($name -eq 'cargo' -or $name -eq 'rustc') { $busy[$at] = "$at $name"; break }
      $parent = $after[$at].Parent
      if ($parent -eq $at) { break }
      $at = $parent
    }
  }
  @($busy.Keys | Sort-Object | ForEach-Object { $busy[$_] }) -join '; '
}
$foreignWaitCap = ${Math.ceil(capSeconds)}
$foreignWaitStart = Get-Date
$foreignWaitSeen = ''
$foreignWaitLogged = -1
while ($true) {
  $foreignBuilds = Get-FerryxForeignBuilds
  if (-not $foreignBuilds) { break }
  $foreignWaitSeen = $foreignBuilds
  $foreignWaited = [int]((Get-Date) - $foreignWaitStart).TotalSeconds
  if ($foreignWaited -ge $foreignWaitCap) {
    [Console]::Error.WriteLine("release-build: foreign cargo/rustc still running after $foreignWaited s (cap $foreignWaitCap s); compiling anyway: $foreignBuilds")
    break
  }
  $foreignWaitBucket = [math]::Floor($foreignWaited / ${logEverySeconds})
  if ($foreignWaitBucket -ne $foreignWaitLogged) {
    $foreignWaitLogged = $foreignWaitBucket
    [Console]::Error.WriteLine("release-build: waiting for foreign cargo/rustc ($foreignWaited s of $foreignWaitCap s): $foreignBuilds")
  }
  Start-Sleep -Seconds ${pollSeconds}
}
if ($foreignWaitSeen) {
  [Console]::Error.WriteLine("release-build: waited $([int]((Get-Date) - $foreignWaitStart).TotalSeconds) s for foreign cargo/rustc: $foreignWaitSeen")
}
`;
}

/**
 * POSIX stage of the bundled Chromium engine: the pinned, ed25519-signed per-platform payload
 * (scripts/browser-engine/stage-engine.mjs), staged for every manifest platform the run packages
 * into `src-tauri/resources/browser-engine/payload/<platform>/`, which tauri.conf.json's bundle
 * resources copy into the app. A stale, corrupted or wrongly signed payload fails the assemble
 * here instead of reaching a shipped bundle.
 */
export function browserEnginePreludePosix() {
  return `export FERRYX_ENGINE_STAGED=1
for engine_platform in linux-x86_64 linux-aarch64 macos-aarch64 windows-x86_64; do
  bun "$source_dir/scripts/browser-engine/stage-engine.mjs" --target "$engine_platform"
done
`;
}

/** PowerShell half of [`browserEnginePreludePosix`], for the Windows build host. */
export function browserEnginePreludePowerShell() {
  return `$env:FERRYX_ENGINE_STAGED = '1'
foreach ($enginePlatform in @('linux-x86_64', 'linux-aarch64', 'macos-aarch64', 'windows-x86_64')) {
  bun (Join-Path $sourceDir 'scripts/browser-engine/stage-engine.mjs') --target $enginePlatform; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
}
`;
}

export function createLinuxBuildScript({ workspaceDir, plan, hostConfig, env = process.env }) {
  const signingKey = process.env.TAURI_SIGNING_PRIVATE_KEY;
  const signingPassword = process.env.TAURI_SIGNING_PRIVATE_KEY_PASSWORD;
  const signingEnv = signingKey
    ? `export TAURI_SIGNING_PRIVATE_KEY=${quoteSh(signingKey)}\nexport TAURI_SIGNING_PRIVATE_KEY_PASSWORD=${quoteSh(signingPassword ?? "")}`
    : "";
  const pathPrefix = hostConfig.path ? `export PATH=${quoteSh(hostConfig.path)}:$PATH\n` : "";
  const targetDir = hostConfig.root ? `${hostConfig.root}/cargo-target` : `"$workspace/cargo-target"`;
  const targetDirCode = hostConfig.root
    ? `export CARGO_TARGET_DIR=${quoteSh(targetDir)}\nmkdir -p "$CARGO_TARGET_DIR"`
    : `export CARGO_TARGET_DIR="$workspace/cargo-target"`;
  const ffmpegPrelude = linuxFfmpegPrelude(
    hostConfig.root ? quoteSh(`${hostConfig.root}/ffmpeg-cache`) : `"$workspace/ffmpeg-cache"`,
  );
  const waitSeconds = foreignBuildWaitMinutes(env) * 60;
  const targetLock = cargoTargetLockPosix({
    lockPath: hostConfig.root ? quoteSh(`${hostConfig.root}/cargo-target.lock`) : `"$workspace/cargo-target.lock"`,
    capSeconds: waitSeconds,
  });
  const foreignWait = foreignBuildWaitPosix({ capSeconds: waitSeconds });
  const enginePrelude = browserEnginePreludePosix();
  const tauriBuild = `bun tauri build --bundles appimage,deb -c "$ffmpeg_overlay"`;
  const ffmpegBundleCheck = `deb_listing="$(dpkg-deb -c "${"${debs[0]}"}")"
grep 'usr/lib/Ferryx/ffmpeg/libavcodec\\.so\\.' <<<"$deb_listing" >/dev/null
grep 'usr/lib/Ferryx/ffmpeg-legal/build-receipt\\.txt' <<<"$deb_listing" >/dev/null
${LEGAL_NOTICES.map((name) => `grep -F 'usr/lib/Ferryx/legal/${name}' <<<"$deb_listing" >/dev/null\n`).join("")}`;
  return `set -euo pipefail
umask 077
${pathPrefix}workspace=${quoteSh(workspaceDir)}
# Compilers, cargo and FFmpeg's configure write their scratch files under TMPDIR. A shared /tmp
# (a quota'd tmpfs on the omarchy hosts) can fill up with other users' files and fail the build
# mid-way, so scratch space lives in the release workspace and goes away with it.
export TMPDIR="$workspace/tmp"
mkdir -p "$TMPDIR"
${signingEnv}
source_dir="$workspace/source"
ghostty_dir="$workspace/ghostty"
out_dir="$workspace/out"
test ! -e "$source_dir" && test ! -e "$ghostty_dir" && test ! -e "$out_dir"
verify_repo="$workspace/.verify-repo"
git init --bare --quiet "$verify_repo"
GIT_DIR="$verify_repo" git bundle verify "$workspace/source.bundle"
GIT_DIR="$verify_repo" git bundle verify "$workspace/ghostty.bundle"
rm -rf "$verify_repo"
git clone "$workspace/source.bundle" "$source_dir"
git -C "$source_dir" checkout --detach ${quoteSh(plan.commitSha)}
test "$(git -C "$source_dir" rev-parse HEAD)" = ${quoteSh(plan.commitSha)}
git clone "$workspace/ghostty.bundle" "$ghostty_dir"
git -C "$ghostty_dir" checkout --detach ${quoteSh(plan.ghosttyPin ?? "HEAD")}
actual_ghostty="$(git -C "$ghostty_dir" rev-parse HEAD)"
expected_ghostty="$(sed -n 's/.*EXPECTED_GHOSTTY_SHA:.*"\\([0-9a-f]\\{40\\}\\)".*/\\1/p' "$source_dir/src-tauri/native_terminal/build_ghostty.rs")"
test "$actual_ghostty" = "$expected_ghostty"
rm -rf "$source_dir/src-tauri/vendor/ghostty"
mkdir -p "$source_dir/src-tauri/vendor"
cp -R "$ghostty_dir" "$source_dir/src-tauri/vendor/ghostty"
node "$source_dir/scripts/sync-version.mjs" --tag ${quoteSh(plan.tag)}
bun install --cwd "$source_dir/ui" --frozen-lockfile
${targetLock}${foreignWait}${ffmpegPrelude}${enginePrelude}mkdir "$out_dir"
${targetDirCode}
export SOURCE_DATE_EPOCH=${quoteSh(String(plan.sourceDateEpoch))}
export NO_STRIP=true
# The AppImage is x86_64; name it so linuxdeploy-plugin-appimage never has to guess.
export ARCH=x86_64
rm -rf "$CARGO_TARGET_DIR/release/bundle"
cd "$source_dir"
# umask 077 above leaves the clone, the cargo outputs and tauri's cached AppRun 0600/0700, and
# the bundler copies them into the AppDir with those modes; linuxdeploy-plugin-appimage then refuses
# to pack an AppImage other users cannot read or execute. Open read/execute on what feeds the
# AppDir only: the release root above them stays 0700, so nothing becomes readable on the host.
chmod -R a+rX "$source_dir"
for dir in "$CARGO_TARGET_DIR" "$HOME/.cache/tauri"; do
  if [ -d "$dir" ]; then chmod -R a+rX "$dir"; fi
done
(umask 022 && ${tauriBuild})
# The desktop artifacts above stay native. The distributable headless CLI is cross-compiled
# against glibc 2.28 with zig so it starts on the oldest supported servers: Ubuntu 24.04 ships
# glibc 2.39, and a native build there died on SLES 15 / RHEL 8-9 / Debian 12 / Ubuntu 22.04
# with "version 'GLIBC_2.39' not found". FFmpeg is built by the same compiler, in its own
# cache prefix so the native payload above is never reused. The glibc-floor runtime prefix
# (libpipewire, libva, libva-drm, libdrm) is named outside the subshell because the bundle step
# below ships it.
cli_runtime_prefix="$ffmpeg_cache/cli-runtime-$(sha256sum "$source_dir/scripts/build-cli-runtime-glibc-floor.sh" | cut -c1-16)-zig-$(zig version)-glibc2.28-x86_64"
(
cli_zig_cc="zig cc -target x86_64-linux-gnu.2.28"
cli_ffmpeg_prefix="$ffmpeg_cache/lgpl-$ffmpeg_key-noopenh264-zig-$(zig version)-glibc2.28-x86_64"
if [ ! -s "$cli_ffmpeg_prefix/build-receipt.txt" ]; then
  rm -rf "$cli_ffmpeg_prefix" "$cli_ffmpeg_prefix.build"
  FERRYX_FFMPEG_CC="$cli_zig_cc" FERRYX_FFMPEG_OPENH264=0 \\
    bash "$source_dir/scripts/build-ffmpeg-lgpl.sh" "$cli_ffmpeg_prefix" "$cli_ffmpeg_prefix.build"
  rm -rf "$cli_ffmpeg_prefix.build"
fi
export FFMPEG_DIR="$cli_ffmpeg_prefix"
export LD_LIBRARY_PATH="$cli_ffmpeg_prefix/lib\${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
bun "$source_dir/scripts/stage-ffmpeg.mjs" --target x86_64-unknown-linux-gnu --prefix "$cli_ffmpeg_prefix" --prune
bun "$source_dir/scripts/stage-ffmpeg.mjs" --target x86_64-unknown-linux-gnu --check
# libpipewire is linked (and shipped below) from a copy built against the same floor: the release
# host's own libpipewire needs glibc 2.34+ symbols, which lld refuses under the 2.28 target.
if [ ! -s "$cli_runtime_prefix/build-receipt.txt" ]; then
  rm -rf "$cli_runtime_prefix" "$cli_runtime_prefix.build"
  # Its meson/ninja output goes to a log, not the SSH pipe: meson's Python gets EAGAIN on a
  # non-blocking pipe partway through thousands of "Installing ..." lines and aborts the install.
  if ! FERRYX_CLI_RUNTIME_GLIBC=2.28 bash "$source_dir/scripts/build-cli-runtime-glibc-floor.sh" "$cli_runtime_prefix" "$cli_runtime_prefix.build" >"$workspace/cli-runtime-build.log" 2>&1 </dev/null; then
    tail -60 "$workspace/cli-runtime-build.log" >&2
    exit 1
  fi
  rm -rf "$cli_runtime_prefix.build"
fi
export RUSTFLAGS="\${RUSTFLAGS:+$RUSTFLAGS }-L native=$cli_runtime_prefix/lib"
export PKG_CONFIG_ALLOW_CROSS=1
cargo zigbuild --target x86_64-unknown-linux-gnu.2.28 --manifest-path "$source_dir/src-tauri/Cargo.toml" --release --no-default-features --features cli-full,remote-desktop --bin ferryx-cli
cp "$CARGO_TARGET_DIR/x86_64-unknown-linux-gnu/release/ferryx-cli" "$out_dir/ferryx-cli-linux-amd64"
)
test -s "$out_dir/ferryx-cli-linux-amd64"
# ferryx-cli-linux-amd64 carries remote-desktop hosting by default (FFmpeg + PipeWire) but must
# never pull in the GUI stack (GTK, WebKitGTK, JavaScriptCore, GDK).
cli_needed="$(objdump -p "$out_dir/ferryx-cli-linux-amd64" | awk '$1 == "NEEDED" { print $2 }')"
cli_extra_needed="$(printf '%s\\n' "$cli_needed" | grep -Ev '^(libc|libm|libgcc_s|libpthread|libdl|librt|libutil|ld-linux-x86-64|libavcodec|libavfilter|libavformat|libavutil|libswscale|libswresample|libpipewire-0\\.3)\\.so(\\.[0-9]+)*$' || true)"
if [ -n "$cli_extra_needed" ]; then
  echo "ferryx-cli-linux-amd64 must link only the C runtime and remote-desktop stack; it also needs: $cli_extra_needed" >&2
  exit 1
fi
# Bundle FFmpeg (rpath $ORIGIN/ffmpeg) plus the glibc-floor runtime libraries. The CLI NEEDs
# libpipewire and FFmpeg NEEDs libva/libva-drm (and through it libdrm): a headless server without
# them, or with a libva older than FFmpeg 9 expects (Debian 10 has no vaMapBuffer2), could not
# even start the binary (ld.so fails before main). The glibc gate below covers every copy.
cli_bundle_dir="$workspace/cli-bundle"
rm -rf "$cli_bundle_dir"
mkdir -p "$cli_bundle_dir/ffmpeg"
cp "$out_dir/ferryx-cli-linux-amd64" "$cli_bundle_dir/ferryx-cli"
if [ -d "$source_dir/${FFMPEG_PAYLOAD_REL}/x86_64-unknown-linux-gnu/runtime" ]; then
  cp -a "$source_dir/${FFMPEG_PAYLOAD_REL}/x86_64-unknown-linux-gnu/runtime/." "$cli_bundle_dir/ffmpeg/"
fi
cp -a "$source_dir/${FFMPEG_PAYLOAD_REL}/x86_64-unknown-linux-gnu/legal" "$cli_bundle_dir/ffmpeg-legal"
for runtime_lib in libpipewire-0.3.so.0 libva.so.2 libva-drm.so.2 libdrm.so.2; do
  if [ ! -r "$cli_runtime_prefix/lib/$runtime_lib" ]; then
    echo "the glibc-floor runtime build has no $runtime_lib at $cli_runtime_prefix/lib" >&2
    exit 1
  fi
  cp -L "$cli_runtime_prefix/lib/$runtime_lib" "$cli_bundle_dir/ffmpeg/$runtime_lib"
  test -s "$cli_bundle_dir/ffmpeg/$runtime_lib"
done
# BEGIN CLI GLIBC GATE: inspect undefined dynamic symbols, fail closed on inspection errors.
# FERRYX_CLI_GLIBC_FLOOR lowers or raises the accepted floor (default 2.28); the CLI and FFmpeg
# are compiled for 2.28, so a lower value is the only way to tighten this into a real check.
cli_glibc_floor="\${FERRYX_CLI_GLIBC_FLOOR:-2.28}"
check_cli_glibc() {
  local elf="$1" symbols max_glibc
  symbols="$(objdump -T "$elf")" || return 1
  max_glibc="$(printf '%s\\n' "$symbols" | awk '/\\*UND\\*/ { print }' | { grep -oE 'GLIBC_[0-9]+(\\.[0-9]+)+' || test "$?" -eq 1; } | sort -V | tail -1)"
  if [ -n "$max_glibc" ] && [ "$(printf '%s\\n' "GLIBC_$cli_glibc_floor" "$max_glibc" | sort -V | tail -1)" != "GLIBC_$cli_glibc_floor" ]; then
    echo "$elf requires $max_glibc; maximum permitted is GLIBC_$cli_glibc_floor" >&2
    return 1
  fi
  if printf '%s\\n' "$symbols" | awk '/\\*UND\\*/ { print }' | grep -q 'GLIBC_PRIVATE'; then
    echo "$elf requires private glibc symbols" >&2
    return 1
  fi
}
check_cli_glibc "$out_dir/ferryx-cli-linux-amd64"
cli_libraries=()
while IFS= read -r -d '' lib; do cli_libraries+=("$lib"); done < <(find "$cli_bundle_dir" -type f -name '*.so*' -print0)
test "${"${#cli_libraries[@]}"}" -gt 0
for lib in "${"${cli_libraries[@]}"}"; do check_cli_glibc "$lib"; done
printf 'GLIBC_FLOOR=%s\\n' "$cli_glibc_floor" > "$cli_bundle_dir/build-receipt.txt"
# END CLI GLIBC GATE
tar -C "$cli_bundle_dir" -czf "$out_dir/ferryx-cli-linux-amd64.tar.gz" ferryx-cli ffmpeg ffmpeg-legal build-receipt.txt
test -s "$out_dir/ferryx-cli-linux-amd64.tar.gz"
# BEGIN CLI STATIC GATE: require zero NEEDED entries and no PT_INTERP; fail closed on inspection errors.
check_cli_static() {
  local elf="$1" dynamic phdrs needed interp
  dynamic="$(objdump -p "$elf")" || return 1
  phdrs="$(readelf -l "$elf")" || return 1
  needed="$(printf '%s\\n' "$dynamic" | awk '$1 == "NEEDED" { print $2 }')"
  if [ -n "$needed" ]; then
    echo "$elf must be statically linked (0 NEEDED); found: $needed" >&2
    return 1
  fi
  interp="$(printf '%s\\n' "$phdrs" | awk '$1 == "INTERP" { print }')"
  if [ -n "$interp" ]; then
    echo "$elf must have no PT_INTERP (static ELF); found: $interp" >&2
    return 1
  fi
}
# END CLI STATIC GATE
# Thin static musl headless daemon/CLI for Linux x86_64 servers and containers (no desktop, hub,
# mail, calendar, cloud-host, or remote-desktop; zero shared library dependencies).
(
export RUSTFLAGS="\${RUSTFLAGS:+$RUSTFLAGS }-C target-feature=+crt-static"
cargo zigbuild --target x86_64-unknown-linux-musl --manifest-path "$source_dir/src-tauri/Cargo.toml" --profile release-headless --no-default-features --bin ferryx-cli
)
cp "$CARGO_TARGET_DIR/x86_64-unknown-linux-musl/release-headless/ferryx-cli" "$out_dir/ferryx-cli-linux-amd64-headless"
test -s "$out_dir/ferryx-cli-linux-amd64-headless"
check_cli_static "$out_dir/ferryx-cli-linux-amd64-headless"
# Static musl thin headless daemon/CLI for aarch64 Linux targets: leaves out remote-desktop and
# optional hub/mail/calendar/cloud-host features, shipping as one self-contained static ELF.
(
export RUSTFLAGS="\${RUSTFLAGS:+$RUSTFLAGS }-C target-feature=+crt-static"
cargo zigbuild --target aarch64-unknown-linux-musl --manifest-path "$source_dir/src-tauri/Cargo.toml" --profile release-headless --no-default-features --bin ferryx-cli
)
cp "$CARGO_TARGET_DIR/aarch64-unknown-linux-musl/release-headless/ferryx-cli" "$out_dir/ferryx-cli-linux-arm64"
test -s "$out_dir/ferryx-cli-linux-arm64"
check_cli_static "$out_dir/ferryx-cli-linux-arm64"
# The remote-desktop client is a separate headless binary (crates/ferryx-rd/ferryx-rd-app,
# required-features "cli"). Without it every remote host answered "no RD client on PATH" and the
# daemon-lifetime Q00/Q11 lanes could not drive the GUI at all, so ship it next to ferryx-cli.
# crates/ferryx-rd is its own workspace, so it needs its own target dir for the copy below.
cargo build --manifest-path "$source_dir/crates/ferryx-rd/Cargo.toml" --release -p ferryx-rd-app --features cli --bin ferryx-rd-client
cp "$CARGO_TARGET_DIR/release/ferryx-rd-client" "$out_dir/ferryx-rd-client-linux-amd64" || cp "$source_dir/crates/ferryx-rd/target/release/ferryx-rd-client" "$out_dir/ferryx-rd-client-linux-amd64"
test -s "$out_dir/ferryx-rd-client-linux-amd64"
appimages=()
while IFS= read -r f; do
  [ -n "$f" ] && appimages+=("$f")
done < <(find "$CARGO_TARGET_DIR/release/bundle/appimage" -maxdepth 1 -type f -name '*.AppImage')
debs=()
while IFS= read -r f; do
  [ -n "$f" ] && debs+=("$f")
done < <(find "$CARGO_TARGET_DIR/release/bundle/deb" -maxdepth 1 -type f -name '*.deb')
test "${"${#appimages[@]}"}" -eq 1 && test "${"${#debs[@]}"}" -eq 1
test -s "${"${appimages[0]}"}" && test -s "${"${debs[0]}"}"
${ffmpegBundleCheck}cp "${"${appimages[0]}"}" "$out_dir/Ferryx_amd64.AppImage"
cp "${"${debs[0]}"}" "$out_dir/Ferryx_amd64.deb"
test -s "$out_dir/Ferryx_amd64.AppImage" && test -s "$out_dir/Ferryx_amd64.deb"
bun "$source_dir/scripts/fetch-fap.mjs" --verify-linux "$out_dir/Ferryx_amd64.AppImage" "$out_dir/Ferryx_amd64.deb"
printf '%s\\n' '---BUILD_RESULT---' "{\\"node\\":\\"$(node --version | sed 's/^v//')\\",\\"bun\\":\\"$(bun --version)\\",\\"zig\\":\\"$(zig version)\\",\\"rust\\":\\"$(rustc --version | awk '{print $2}')\\"}"
`;
}

export function createWindowsBuildScript({ workspaceDir, plan, hostConfig, signingSecretFile = null, env = process.env }) {
  const waitSeconds = foreignBuildWaitMinutes(env) * 60;
  const targetLock = cargoTargetLockPowerShell({
    lockPath: hostConfig.root
      ? `Join-Path ${quotePowerShell(hostConfig.root)} 'cargo-target.lock'`
      : `Join-Path $workspace 'cargo-target.lock'`,
    capSeconds: waitSeconds,
  });
  const foreignWait = foreignBuildWaitPowerShell({ capSeconds: waitSeconds });
  const pathPrefix = hostConfig.path
    ? `$env:PATH = ${quotePowerShell(`${hostConfig.path};`)} + $env:PATH\n`
    : "";
  // MSVC's cl.exe cannot open a source path past MAX_PATH, and the bundled WebRTC/abseil sources the
  // voice-processing feature compiles sit 220 characters below the cargo target directory
  // (crates/ferryx-rd/ferryx-rd-render/build.rs refuses a longer one). A target under the release
  // root or the workspace is too deep, so the target is a short per-root directory on the system
  // drive, kept across releases like the old <root>/cargo-target.
  const shortTargetCode = `$cargoTarget = Join-Path $env:SystemDrive ${quotePowerShell(`fxt\\${createHash("sha256").update(hostConfig.root ?? workspaceDir).digest("hex").slice(0, 8)}`)}\n`;
  const targetDirCode = hostConfig.root
    ? `${shortTargetCode}if (-not (Test-Path $cargoTarget)) { New-Item -ItemType Directory -Path $cargoTarget -Force | Out-Null }\n$env:CARGO_TARGET_DIR = $cargoTarget\n# ffmpeg-sys-next's build script compiles and runs check.exe to probe the FFmpeg API.\n# With the MSVC toolchain it dies with 0xc00000fd (STATUS_STACK_OVERFLOW) before printing\n# anything, which fails the whole build. Raise the stack for the process cargo spawns\n# and tell the MSVC linker to reserve more for the probe binary.\n# PowerShell 5.1 has no inline if-expression, so the flag is appended conditionally.\n$env:RUST_MIN_STACK = '33554432'\nif ($env:RUSTFLAGS) { $env:RUSTFLAGS = $env:RUSTFLAGS + ' -C link-arg=/STACK:33554432' } else { $env:RUSTFLAGS = '-C link-arg=/STACK:33554432' }`
    : `${shortTargetCode}$env:CARGO_TARGET_DIR = $cargoTarget\n$env:RUST_MIN_STACK = '33554432'\nif ($env:RUSTFLAGS) { $env:RUSTFLAGS = $env:RUSTFLAGS + ' -C link-arg=/STACK:33554432' } else { $env:RUSTFLAGS = '-C link-arg=/STACK:33554432' }`;
  // FFmpeg: build it from the pinned source tarball with scripts/build-ffmpeg-lgpl.sh
  // (MSYS2 bash + MSVC toolchain, no OpenH264; cached per script hash), stage it, link against
  // its import libs (FFMPEG_DIR), and pass the payload to NSIS (overlay merged into one -c file)
  // and to build-msix.ps1. MSYS2 is found at $env:FERRYX_MSYS2_ROOT, else C:\\msys64.
  const ffmpegCache = hostConfig.root
    ? `Join-Path ${quotePowerShell(hostConfig.root)} 'ffmpeg-cache'`
    : `Join-Path $workspace 'ffmpeg-cache'`;
  const enginePrelude = browserEnginePreludePowerShell();
  const ffmpegPrelude = `$msysRoot = if ($env:FERRYX_MSYS2_ROOT) { $env:FERRYX_MSYS2_ROOT } else { 'C:\\msys64' }
$msysBash = Join-Path $msysRoot 'usr\\bin\\bash.exe'
if (-not (Test-Path -LiteralPath $msysBash)) { throw "MSYS2 bash not found at $msysBash (set FERRYX_MSYS2_ROOT); required to build FFmpeg" }
$ffmpegCache = ${ffmpegCache}
New-Item -ItemType Directory -Path $ffmpegCache -Force | Out-Null
$ffmpegScript = Join-Path $sourceDir 'scripts/build-ffmpeg-lgpl.sh'
$ffmpegKey = (Get-FileHash -LiteralPath $ffmpegScript -Algorithm SHA256).Hash.ToLowerInvariant().Substring(0, 16)
$ffmpegPrefix = Join-Path $ffmpegCache "lgpl-$ffmpegKey-win64"
# The MSVC x64 developer environment is imported for the whole script, not only when FFmpeg
# has to be rebuilt: bindgen needs the Windows SDK headers and link.exe. The FFmpeg cache lives
# at the host root and survives a workspace cleanup, so on a second run this block is skipped --
# with vcvars inside it, cargo would run without VCINSTALLDIR/WindowsSdkDir and ffmpeg-sys-next
# would die with STATUS_STACK_OVERFLOW. MSYS2 also inherits cl.exe/link.exe from here.
$vswhere = Join-Path ([Environment]::GetEnvironmentVariable('ProgramFiles(x86)')) 'Microsoft Visual Studio/Installer/vswhere.exe'
$vsInstall = & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
if (-not $vsInstall) { throw 'Visual Studio C++ build tools not found (vswhere)' }
$vcvars = Join-Path $vsInstall 'VC/Auxiliary/Build/vcvars64.bat'
# Import the MSVC x64 developer environment into this process so MSYS2 inherits cl.exe/link.exe.
#
# COMSPEC is pwsh.exe on this host. vcvars64.bat re-enters a subshell through COMSPEC, and
# PowerShell cannot run .bat syntax, so the call returned exit code 0 having set nothing:
# VCINSTALLDIR, WindowsSdkDir and the MSVC PATH entries all stayed empty. ffmpeg-sys-next
# died with STATUS_STACK_OVERFLOW, and openssl-src ran 'nmake depend' against a PATH with no
# nmake, failing with exit code 2.
#
# Setting $env:COMSPEC from PowerShell is not enough: the child cmd.exe comes up with the
# machine COMSPEC again, so vcvars still misbehaves. COMSPEC has to be assigned inside the
# generated .bat before the call. Measured on maho-win, this form yields
# VCINSTALLDIR=...\\BuildTools\\VC\\, WindowsSdkDir=...\\Windows Kits\\10\\, and nmake on PATH.
# vswhere is reached through [Environment] instead of the env:ProgramFiles(x86) variable:
# the parenthesised name is not a valid variable literal and expands to nothing on this host.
$realCmd = Join-Path $env:SystemRoot 'System32\\cmd.exe'
$vcImportBat = Join-Path $env:TEMP 'ferryx-vcvars-import.bat'
Set-Content -LiteralPath $vcImportBat -Encoding ASCII -Value @(
  '@echo off',
  ('set "COMSPEC=' + $realCmd + '"'),
  ('call "' + $vcvars + '" >nul 2>&1'),
  'set'
)
foreach ($line in (& $realCmd /d /c $vcImportBat)) {
  if ($line -match '^([^=]+)=(.*)$') { [System.Environment]::SetEnvironmentVariable($Matches[1], $Matches[2]) }
}
Remove-Item -LiteralPath $vcImportBat -Force -ErrorAction SilentlyContinue

if (-not (Test-Path -LiteralPath (Join-Path $ffmpegPrefix 'build-receipt.txt'))) {
  Remove-Item -LiteralPath $ffmpegPrefix, "$ffmpegPrefix.build" -Recurse -Force -ErrorAction SilentlyContinue
  $env:MSYSTEM = 'MINGW64'
  $env:MSYS2_PATH_TYPE = 'inherit'
  $env:CHERE_INVOKING = '1'
  # Windows PowerShell 5.1 drops the inner double quotes of an argument it passes to a native
  # program, so a "bash -lc '<command with quotes>'" string reaches bash truncated ("unexpected
  # end of file while looking for ')'"). Hand bash a script file instead: its arguments are plain
  # paths, and the script itself converts them and puts MSYS2's /usr/bin first for coreutils.
  $ffmpegRunner = Join-Path $workspace 'ffmpeg-run.sh'
  [System.IO.File]::WriteAllLines($ffmpegRunner, [string[]]@(
    'set -euo pipefail',
    'export PATH=/usr/bin:/mingw64/bin:$PATH',
    'exec bash "$(cygpath -u "$1")" "$(cygpath -u "$2")" "$(cygpath -u "$3")"'
  ))
  & $msysBash -l $ffmpegRunner $ffmpegScript $ffmpegPrefix "$ffmpegPrefix.build"; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
  Remove-Item -LiteralPath "$ffmpegPrefix.build" -Recurse -Force -ErrorAction SilentlyContinue
}
bun (Join-Path $sourceDir 'scripts/stage-ffmpeg.mjs') --target x86_64-pc-windows-msvc --prefix $ffmpegPrefix --prune; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
bun (Join-Path $sourceDir 'scripts/stage-ffmpeg.mjs') --target x86_64-pc-windows-msvc --check; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
$ffmpegPayload = Join-Path $sourceDir '${FFMPEG_PAYLOAD_REL}/x86_64-pc-windows-msvc'
$env:FFMPEG_DIR = Join-Path $ffmpegPayload 'sdk'
$nsisConfig = Get-Content -LiteralPath (Join-Path $ffmpegPayload 'tauri.ffmpeg.conf.json') -Raw | ConvertFrom-Json
$nsisConfig | Add-Member -NotePropertyName build -NotePropertyValue ([PSCustomObject]@{ beforeBuildCommand = '' }) -Force
# Windows packages ship the verified mhc + bun (the Microsoft Store forbids downloading executables):
# the same resource tauri.offline-mhc.conf.json adds, merged into the NSIS overlay.
$nsisConfig.bundle.resources | Add-Member -NotePropertyName 'resources/mhc/payload' -NotePropertyValue 'mhc' -Force
$nsisConfigPath = Join-Path $workspace 'tauri.nsis.ffmpeg.conf.json'
[System.IO.File]::WriteAllText($nsisConfigPath, ($nsisConfig | ConvertTo-Json -Depth 10))
# The FerryxMic driver ships only from the verified Microsoft-signed package; without one the
# payload is emptied and the installer carries no driver (scripts/drivers/stage-mic-drivers.mjs).
bun (Join-Path $sourceDir 'scripts/drivers/stage-mic-drivers.mjs') --target x86_64-pc-windows-msvc; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
`;
  const nsisBuild = plan.channels.nsisMigration
    ? `Remove-Item -Path (Join-Path $cargoTarget 'release\\bundle') -Recurse -Force -ErrorAction SilentlyContinue
bun tauri build --bundles nsis -c $nsisConfigPath; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
$nsis = @(Get-ChildItem -Path $cargoTarget -Filter '*-setup.exe' -File -Recurse)
if ($nsis.Count -ne 1) { throw "Expected exactly one NSIS installer, found $($nsis.Count)" }
Copy-Item -LiteralPath $nsis[0].FullName -Destination (Join-Path $outDir 'Ferryx_x64-setup.exe')
`
    : "";
  // ferryx-cli for Windows SSH targets: the one .exe scripts/install.ps1 installs. It leaves out
  // remote-desktop even though FFmpeg is built above: with it the CLI loads the FFmpeg DLLs at
  // start, and a bare .exe exits 0xC0000135 (STATUS_DLL_NOT_FOUND) on a host without them, as the
  // RD client did. Built last, so no default-feature tauri build can replace it before the copy.
  const headlessCli = `cargo build --manifest-path (Join-Path $sourceDir 'src-tauri/Cargo.toml') --release --no-default-features --features cli-full --bin ferryx-cli; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
$cliExe = Join-Path $cargoTarget 'release\\ferryx-cli.exe'
if (-not (Test-Path -LiteralPath $cliExe)) { throw "ferryx-cli.exe was not built at $cliExe" }
$cliOut = Join-Path $outDir 'ferryx-cli-windows-amd64.exe'
Copy-Item -LiteralPath $cliExe -Destination $cliOut
if ((Get-Item -LiteralPath $cliOut).Length -le 0) { throw 'ferryx-cli-windows-amd64.exe is empty' }
`;
  return `$ErrorActionPreference = 'Stop'
${pathPrefix}$workspace = ${quotePowerShell(workspaceDir)}
$signingSecretFile = ${signingSecretFile ? `Join-Path $workspace ${quotePowerShell(signingSecretFile)}` : "$null"}
try {
if ($signingSecretFile -and (Test-Path $signingSecretFile)) {
  $signingSecret = Get-Content -LiteralPath $signingSecretFile -Raw | ConvertFrom-Json
  $env:TAURI_SIGNING_PRIVATE_KEY = $signingSecret.key
  $env:TAURI_SIGNING_PRIVATE_KEY_PASSWORD = $signingSecret.password
}
$sourceDir = Join-Path $workspace 'source'
$ghosttyDir = Join-Path $workspace 'ghostty'
$outDir = Join-Path $workspace 'out'
if ((Test-Path $sourceDir) -or (Test-Path $ghosttyDir) -or (Test-Path $outDir)) { throw 'Remote output collision' }
$verifyRepo = Join-Path $workspace '.verify-repo'
git init --bare --quiet $verifyRepo; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
$env:GIT_DIR = $verifyRepo
git bundle verify (Join-Path $workspace 'source.bundle'); if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
git bundle verify (Join-Path $workspace 'ghostty.bundle'); if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
Remove-Item env:GIT_DIR -ErrorAction SilentlyContinue
Remove-Item -LiteralPath $verifyRepo -Recurse -Force
git clone (Join-Path $workspace 'source.bundle') $sourceDir; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
git -C $sourceDir checkout --detach ${quotePowerShell(plan.commitSha)}; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
if ((git -C $sourceDir rev-parse HEAD).Trim() -ne ${quotePowerShell(plan.commitSha)}) { throw 'Source checkout SHA mismatch' }
git clone (Join-Path $workspace 'ghostty.bundle') $ghosttyDir; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
$pinLine = Select-String -Path (Join-Path $sourceDir 'src-tauri/native_terminal/build_ghostty.rs') -Pattern 'EXPECTED_GHOSTTY_SHA:.*"([0-9a-f]{40})"'
$ghosttyPin = $pinLine.Matches[0].Groups[1].Value
git -C $ghosttyDir checkout --detach $ghosttyPin; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
if ((git -C $ghosttyDir rev-parse HEAD).Trim() -ne $ghosttyPin) { throw 'Ghostty checkout SHA mismatch' }
Remove-Item -LiteralPath (Join-Path $sourceDir 'src-tauri/vendor/ghostty') -Recurse -Force
Copy-Item -LiteralPath $ghosttyDir -Destination (Join-Path $sourceDir 'src-tauri/vendor/ghostty') -Recurse
node (Join-Path $sourceDir 'scripts/sync-version.mjs') --tag ${quotePowerShell(plan.tag)}; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
bun install --cwd (Join-Path $sourceDir 'ui') --frozen-lockfile; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
bun (Join-Path $sourceDir 'scripts/fetch-mhc.mjs') --target x86_64-pc-windows-msvc --prune; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
${enginePrelude}${targetLock}${foreignWait}${ffmpegPrelude}New-Item -ItemType Directory -Path $outDir | Out-Null
${targetDirCode}
$env:SOURCE_DATE_EPOCH = ${quotePowerShell(String(plan.sourceDateEpoch))}
Push-Location $sourceDir
bun tauri build --no-bundle; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
$executables = @(Get-ChildItem -Path (Join-Path $cargoTarget 'release') -Filter 'ferryx.exe' -File)
if ($executables.Count -ne 1) { throw "Expected exactly one Ferryx executable, found $($executables.Count)" }
# The remote-desktop client is its own workspace (crates/ferryx-rd) and needs the "cli" feature.
# It links FFmpeg dynamically, so the client ships next to the same DLLs the daemon stages.
# crates/ferryx-rd resolves openssl-src to a different build-script hash than src-tauri does, so
# sharing CARGO_TARGET_DIR makes the two workspaces fight over the same openssl-sys output and
# nmake depend fails with exit code 2. Give it the workspace's own target dir, as the Linux script
# already does.
$rdTargetDir = Join-Path $sourceDir 'crates/ferryx-rd/target'
$savedTargetDir = $env:CARGO_TARGET_DIR
$env:CARGO_TARGET_DIR = $rdTargetDir
cargo build --manifest-path (Join-Path $sourceDir 'crates/ferryx-rd/Cargo.toml') --release -p ferryx-rd-app --features cli --bin ferryx-rd-client; $rdExit = $LASTEXITCODE
$env:CARGO_TARGET_DIR = $savedTargetDir
if ($rdExit -ne 0) { exit $rdExit }
$rdClient = @(Get-ChildItem -Path (Join-Path $rdTargetDir 'release') -Filter 'ferryx-rd-client.exe' -File)
if ($rdClient.Count -ne 1) { throw "Expected exactly one ferryx-rd-client.exe, found $($rdClient.Count)" }
# The client links FFmpeg dynamically, so it only starts with its DLL sidecars beside it: a bare
# .exe exits 0xC0000135 (STATUS_DLL_NOT_FOUND) in about 0 ms on any machine without a system
# FFmpeg (measured on maho-win, 2026-11-10). A release asset cannot carry two files, so the
# published artifact is one zip holding the exe and exactly the DLLs it needs. Those DLLs live in
# the staged payload's runtime/ directory, not at its root (scripts/stage-ffmpeg.mjs), which is why
# the previous root-level glob shipped no DLLs at all.
$rdStageDir = Join-Path $workspace 'rd-client-zip'
if (Test-Path $rdStageDir) { throw 'Remote output collision' }
New-Item -ItemType Directory -Path $rdStageDir | Out-Null
Copy-Item -LiteralPath $rdClient[0].FullName -Destination (Join-Path $rdStageDir 'ferryx-rd-client.exe')
$rdRuntimeDir = Join-Path $ffmpegPayload 'runtime'
if (-not (Test-Path $rdRuntimeDir)) { throw "FFmpeg payload runtime directory is missing: $rdRuntimeDir" }
foreach ($pattern in @('avcodec-*.dll', 'avutil-*.dll', 'swscale-*.dll', 'swresample-*.dll')) {
  $dlls = @(Get-ChildItem -Path $rdRuntimeDir -Filter $pattern -File -ErrorAction SilentlyContinue)
  if ($dlls.Count -ne 1) { throw "Expected exactly one $pattern in the FFmpeg payload runtime directory, found $($dlls.Count)" }
  Copy-Item -LiteralPath $dlls[0].FullName -Destination (Join-Path $rdStageDir $dlls[0].Name)
}
$rdZip = Join-Path $outDir 'ferryx-rd-client-windows-amd64.zip'
if (Test-Path $rdZip) { Remove-Item -LiteralPath $rdZip -Force }
Compress-Archive -Path (Join-Path $rdStageDir '*') -DestinationPath $rdZip -CompressionLevel Optimal
# Verify the archive instead of trusting the packer: every staged file must be an entry, and the
# client itself must be there under the name its DLL lookup needs.
Add-Type -AssemblyName System.IO.Compression.FileSystem
$rdArchive = [System.IO.Compression.ZipFile]::OpenRead($rdZip)
try { $rdEntries = @($rdArchive.Entries | ForEach-Object { $_.FullName }) } finally { $rdArchive.Dispose() }
$rdStaged = @(Get-ChildItem -Path $rdStageDir -File | ForEach-Object { $_.Name })
if ($rdStaged -notcontains 'ferryx-rd-client.exe') { throw 'The RD client zip has no ferryx-rd-client.exe' }
$rdMissing = @($rdStaged | Where-Object { $rdEntries -notcontains $_ })
if ($rdMissing.Count -gt 0) { throw "The RD client zip is missing: $($rdMissing -join ', ')" }
if ($rdEntries.Count -ne $rdStaged.Count) { throw "The RD client zip carries $($rdEntries.Count) entries, expected $($rdStaged.Count)" }
if ((Get-Item -LiteralPath $rdZip).Length -le 0) { throw 'The RD client zip is empty' }
& (Join-Path $sourceDir 'scripts/build-msix.ps1') -ExePath $executables[0].FullName -Version ${quotePowerShell(plan.msixVersion)} -OutputDir $outDir -SkipSigning -FfmpegPayloadDir $ffmpegPayload -BundleMhc
if ($LASTEXITCODE -ne $null -and $LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
${nsisBuild}${headlessCli}Pop-Location
$msix = @(Get-ChildItem -Path $outDir -Filter '*.msix' -File)
if ($msix.Count -ne 1 -or $msix[0].Length -le 0) { throw 'Expected exactly one non-empty MSIX' }
if ($msix[0].Name -ne 'Ferryx_x64.msix') { Move-Item $msix[0].FullName (Join-Path $outDir 'Ferryx_x64.msix') }
$versions = [ordered]@{ node = ((node --version) -replace '^v',''); bun = (bun --version); zig = (zig version); rust = ((rustc --version) -split ' ')[1] }
Write-Output '---BUILD_RESULT---'
Write-Output ($versions | ConvertTo-Json -Compress)
} finally {
  if ($cargoTargetLock) { $cargoTargetLock.Dispose() }
  if ($signingSecretFile) { Remove-Item -LiteralPath $signingSecretFile -Force -ErrorAction SilentlyContinue }
  Remove-Item Env:TAURI_SIGNING_PRIVATE_KEY -ErrorAction SilentlyContinue
  Remove-Item Env:TAURI_SIGNING_PRIVATE_KEY_PASSWORD -ErrorAction SilentlyContinue
${hostConfig.root ? "" : "  if ($cargoTarget) { Remove-Item -LiteralPath $cargoTarget -Recurse -Force -ErrorAction SilentlyContinue }\n"}}
`;
}

/**
 * Signs an updater artifact using the local tauri signer and verifies the signature
 * against the repository's updater public key.
 */
export async function signUpdaterArtifact({ artifactPath, repoDir }) {
  const privKey = process.env.TAURI_SIGNING_PRIVATE_KEY;
  const privKeyPath = process.env.TAURI_SIGNING_PRIVATE_KEY_PATH;
  if (!privKey && !privKeyPath) {
    throw new Error(
      `Updater signing failed: TAURI_SIGNING_PRIVATE_KEY or TAURI_SIGNING_PRIVATE_KEY_PATH required to sign updater artifact '${basename(artifactPath)}'`,
    );
  }

  const tauriBin = process.env.FERRYX_TAURI_BIN || "cargo";
  const tauriArgs = ["tauri", "signer", "sign", artifactPath];
  await runProcess(tauriBin, tauriArgs, { cwd: repoDir, timeoutMs: 60000 });

  const sigPath = `${artifactPath}.sig`;
  if (!existsSync(sigPath) || statSync(sigPath).size === 0) {
    throw new Error(`Signature file was not created or is empty: ${sigPath}`);
  }

  const tauriConfPath = join(repoDir, "src-tauri", "tauri.conf.json");
  if (existsSync(tauriConfPath)) {
    const tauriConf = JSON.parse(readFileSync(tauriConfPath, "utf8"));
    const pubkey = tauriConf?.plugins?.updater?.pubkey;
    if (pubkey) {
      const data = readFileSync(artifactPath);
      const signature = readFileSync(sigPath, "utf8");
      verifyMinisign({ data, signature, publicKey: pubkey });
    }
  }
}

/**
 * Default command executor used by the macOS finalization phase.
 * Returns captured stdio; throws on nonzero exit unless `allowFailure` is set.
 */
export function macExec(command, args, { allowFailure = false, env } = {}) {
  const res = spawnSync(command, args, env ? { encoding: "utf8", env } : { encoding: "utf8" });
  if (res.error) throw res.error;
  const stdout = res.stdout || "";
  const stderr = res.stderr || "";
  if (res.status !== 0 && !allowFailure) {
    throw new Error(
      `Command failed (exit ${res.status}): ${command} ${args.join(" ")}\n${(stderr || stdout).trim()}`,
    );
  }
  return { status: res.status ?? 0, stdout, stderr };
}

/**
 * Submits a path to Apple's notary service and fails closed unless the returned
 * status is "Accepted". `notarytool submit --wait` exits 0 even when the
 * submission comes back Invalid, so the JSON result must be inspected.
 */
export function submitForNotarization({ path, notaryProfile, exec = macExec }) {
  const { stdout, stderr } = exec(
    "xcrun",
    ["notarytool", "submit", path, "--keychain-profile", notaryProfile, "--wait", "--output-format", "json"],
    { allowFailure: true },
  );
  const raw = `${stdout}\n${stderr}`;
  const jsonMatch = raw.match(/\{[\s\S]*\}/);
  if (!jsonMatch) {
    throw new Error(`Notarization returned no JSON result for '${basename(path)}': ${raw.trim()}`);
  }
  let result;
  try {
    result = JSON.parse(jsonMatch[0]);
  } catch (err) {
    throw new Error(`Notarization returned unparsable result for '${basename(path)}': ${err.message}`);
  }
  if (result.status !== "Accepted") {
    throw new Error(
      `Notarization status '${result.status ?? "unknown"}' for '${basename(path)}' (submission ${result.id ?? "unknown"}): ${result.message ?? raw.trim()}`,
    );
  }
  return result;
}

/**
 * Rebuilds the disk image from a specific .app bundle, replacing any image the
 * Tauri bundler produced before the app was re-signed, notarized, and stapled.
 */
export function recreateDmgFromApp({ appPath, dmgPath, stagingDir, exec = macExec }) {
  const appName = "Ferryx.app";
  const volumeName = "Ferryx";
  exec("rm", ["-rf", stagingDir]);
  exec("mkdir", ["-p", stagingDir]);
  exec("ditto", [appPath, join(stagingDir, appName)]);
  exec("ln", ["-s", "/Applications", join(stagingDir, "Applications")]);
  exec("rm", ["-f", dmgPath]);
  exec("hdiutil", [
    "create",
    "-volname",
    volumeName,
    "-srcfolder",
    stagingDir,
    "-fs",
    "HFS+",
    "-format",
    "UDZO",
    "-ov",
    dmgPath,
  ]);
  exec("rm", ["-rf", stagingDir]);
  return { dmgPath, volumeName };
}

/**
 * A bundle that still carries a retired payload is refused: the daemon installs neither a PTY
 * keeper nor SSH remote helpers, so shipping either would only ship dead bytes under a signature.
 */
function assertNoRetiredPayload(appPath) {
  for (const [dir, what] of [
    ["keeper", "the PTY keeper is retired and the daemon installs none"],
    ["helpers", "the SSH remote helper is retired and the daemon installs none"],
  ]) {
    if (existsSync(join(appPath, "Contents", "Resources", dir))) {
      throw new Error(`bundle ${appPath} carries Contents/Resources/${dir}: ${what}, so that payload must not ship`);
    }
  }
  if (existsSync(join(appPath, "Contents", "MacOS", "ferryx-cli"))) {
    throw new Error(
      `bundle ${appPath} carries Contents/MacOS/ferryx-cli: desktop-linked ferryx-cli must be pruned from the macOS app bundle`,
    );
  }
}

/**
 * The notarized FerryxMic HAL plug-in inside the app (scripts/drivers/stage-mic-drivers.mjs puts it
 * there). finalizeMacosBundle leaves its signature alone and only verifies it, and refuses a
 * Developer ID release without it.
 */
const MAC_MIC_DRIVER = "Contents/Resources/drivers/macos/FerryxMic.driver";

/**
 * Re-signs, notarizes, and staples the macOS app bundle, then rebuilds and
 * notarizes the DMG from that final app so the image never ships the bundler's
 * pre-signing copy of the embedded helpers.
 *
 * Signing is inside-out: every loose Mach-O file (the bundled bun with
 * BUN_ENTITLEMENTS, see machoEntitlements, and the main executables), then every
 * nested bundle under Contents/Helpers/*.app (signed as a bundle), and only then
 * the outer app. Nothing in the bundle may change after the outer seal. The outer
 * seal is then deep-verified before anything is zipped for Apple. The FerryxMic
 * driver bundle is the exception to re-signing: it arrives notarized and stapled
 * and keeps that seal (MAC_MIC_DRIVER).
 * No --deep.
 * `entitlements` is the outer-entitlements file recorded by
 * assembleDaemonHelper (scripts/macos-daemon-helper.mjs): when it is non-empty
 * both bundle signatures carry it, and after signing the outer app's
 * entitlements must equal it exactly. An empty file means the app has none.
 */
export function finalizeMacosBundle({
  appPath,
  dmgPath = null,
  workspaceDir,
  signingIdentity = null,
  notaryProfile = null,
  approveNotarization = false,
  entitlements = null,
  daemonEntitlements = null,
  requiredAppEntitlements = null,
  requiredDaemonEntitlements = null,
  exec = macExec,
}) {
  const recordedEntitlements = entitlements === null ? null : readFileSync(entitlements, "utf8");
  const bundleEntitlements = recordedEntitlements && recordedEntitlements.trim() !== "" ? entitlements : null;
  const helperEntitlements = daemonEntitlements && existsSync(daemonEntitlements) ? daemonEntitlements : bundleEntitlements;

  // Prune any accidental desktop-linked ferryx-cli binary copied by tauri-bundler into the app.
  const accidentalBundleCli = join(appPath, "Contents", "MacOS", "ferryx-cli");
  if (existsSync(accidentalBundleCli)) {
    rmSync(accidentalBundleCli, { force: true });
  }

  assertNoRetiredPayload(appPath);

  // Ad-hoc identities ('-' and nothing else) and unsigned builds are never distributed, so only a
  // Developer ID release must carry the driver and a notarization ticket.
  const isDistributable = Boolean(signingIdentity) && signingIdentity !== "-";
  const micDriver = join(appPath, MAC_MIC_DRIVER);
  if (isDistributable && !existsSync(micDriver)) {
    throw new Error(
      `Refusing to produce a macOS release without the virtual microphone driver: ${micDriver} is missing. ` +
        "Put the signed package in src-tauri/resources/drivers/macos/signed (scripts/drivers/build-macos-mic.sh) " +
        "and rebuild the app",
    );
  }
  for (const name of LEGAL_NOTICES) {
    const notice = join(appPath, "Contents", "Resources", "legal", name);
    if (isDistributable && !existsSync(notice)) {
      throw new Error(`Refusing to produce a macOS release without its license notices: ${notice} is missing; rebuild the app`);
    }
  }

  if (isDistributable) verifyFapResources(join(appPath, "Contents", "Resources", "fap"), "aarch64-apple-darwin");

  // Re-sign inside-out: the loose Mach-O files, the nested helper bundles, and finally the outer
  // app, so the seal covers every byte written above (a later write to any file is what
  // invalidated the 2026.11.18 seal).
  const machoFiles = signingIdentity
    ? exec("find", [appPath, "-type", "f"])
        .stdout.trim()
        .split("\n")
        .filter((itemPath) => itemPath && !itemPath.startsWith(`${join(appPath, MAC_MIC_DRIVER)}/`))
        .filter((itemPath) => exec("file", ["-b", itemPath]).stdout.includes("Mach-O"))
    : [];
  const signLooseMachO = (itemPath) =>
    exec("codesign", [...codesignArgs(signingIdentity, machoEntitlements(appPath, itemPath)), itemPath]);
  if (signingIdentity) {
    for (const itemPath of machoFiles) {
      signLooseMachO(itemPath);
    }
    for (const bundlePath of nestedHelperBundles(appPath)) {
      const targetEntitlements =
        basename(bundlePath) === HELPER_BUNDLE_NAME ? helperEntitlements : bundleEntitlements;
      exec("codesign", [...codesignArgs(signingIdentity, targetEntitlements), bundlePath]);
    }
  }

  if (signingIdentity) {
    exec("codesign", [...codesignArgs(signingIdentity, bundleEntitlements), appPath]);
  }

  if (recordedEntitlements !== null) {
    const after = readEntitlementsXml(appPath, exec);
    if (!sameEntitlements(after, recordedEntitlements)) {
      throw new Error(
        `Outer app entitlements changed while signing ${appPath}: recorded ${JSON.stringify(recordedEntitlements.trim())}, now ${JSON.stringify(after)}`,
      );
    }
  }

  if (signingIdentity && requiredAppEntitlements?.length) {
    assertEmbeddedEntitlements(appPath, requiredAppEntitlements, exec);
  }
  const daemonHelperPath = helperBundlePath(appPath);
  if (signingIdentity && requiredDaemonEntitlements?.length && existsSync(daemonHelperPath)) {
    assertEmbeddedEntitlements(daemonHelperPath, requiredDaemonEntitlements, exec);
  }

  // The FerryxMic driver keeps the Developer ID seal and stapled ticket build-macos-mic.sh gave
  // it: install.sh copies it out of the app, where it must verify on its own.
  if (signingIdentity && existsSync(micDriver)) {
    exec("codesign", ["--verify", "--strict", "--deep", micDriver]);
  }

  // Fail loudly on a broken seal: a submission whose inner signature does not
  // verify comes back Invalid minutes later with no useful local trace.
  const sealVerify = exec("codesign", ["--verify", "--deep", "--strict", "--verbose=2", appPath], {
    allowFailure: true,
  });
  if (sealVerify.status !== 0) {
    throw new Error(
      `Sealed app bundle does not verify (${appPath}): ${(sealVerify.stderr || sealVerify.stdout).trim()}`,
    );
  }
  if (signingIdentity) {
    const signInfo = exec("codesign", ["-dv", "--verbose=4", appPath], { allowFailure: true });
    const combined = `${signInfo.stdout}\n${signInfo.stderr}`;
    const signedAsExpected =
      signingIdentity === "-" ? /(^|\n)Signature=adhoc\s*(\n|$)/.test(combined) : combined.includes(signingIdentity);
    if (!signedAsExpected) {
      throw new Error(`App bundle is not signed with expected identity '${signingIdentity}'`);
    }
  }

  // A signed-but-unnotarized macOS build is rejected by Gatekeeper on end-user machines
  // ("Unnotarized Developer ID"), and the updater tar/DMG then ship without a ticket: a green
  // build whose artifacts are unusable. Ad-hoc bundles -- the daemon-lifetime QA harness and the
  // test fixtures -- keep sealing without a submission; a real Developer ID may not.
  if (approveNotarization && !notaryProfile) {
    throw new Error(
      "approveNotarization is set but no notaryProfile is configured for this host; " +
        "add notaryProfile to the host entry in the release hosts config",
    );
  }
  if (isDistributable && !approveNotarization) {
    throw new Error(
      "Refusing to produce an unnotarized macOS release: pass --approve-notarization " +
        "(or set approveNotarization) so the app, DMG and updater tar carry a notarization ticket",
    );
  }
  const notarizations = [];
  if (approveNotarization && notaryProfile) {
    const appZipPath = join(workspaceDir, "Ferryx-notary.zip");
    exec("rm", ["-f", appZipPath]);
    exec("ditto", ["-c", "-k", "--keepParent", appPath, appZipPath]);
    notarizations.push({
      target: "app",
      ...submitForNotarization({ path: appZipPath, notaryProfile, exec }),
    });
    exec("rm", ["-f", appZipPath]);

    exec("xcrun", ["stapler", "staple", appPath]);
    exec("xcrun", ["stapler", "validate", appPath]);

    if (dmgPath) {
      // The bundler built this DMG from the app as it existed before the
      // helper re-sign/notarize/staple pass, so rebuild it from the final app.
      recreateDmgFromApp({ appPath, dmgPath, stagingDir: join(workspaceDir, "dmg-staging"), exec });
      if (signingIdentity) {
        exec("codesign", ["--force", "--timestamp", "--sign", signingIdentity, dmgPath]);
      }
      notarizations.push({
        target: "dmg",
        ...submitForNotarization({ path: dmgPath, notaryProfile, exec }),
      });
      exec("xcrun", ["stapler", "staple", dmgPath]);
      exec("xcrun", ["stapler", "validate", dmgPath]);
    }

    // Validate Gatekeeper assessment with spctl
    const spctlApp = exec("spctl", ["-a", "-vvv", "-t", "install", appPath], { allowFailure: true });
    const spctlAppOut = `${spctlApp.stdout}\n${spctlApp.stderr}`;
    if (spctlApp.status !== 0 || !spctlAppOut.includes("Notarized Developer ID")) {
      throw new Error(`Gatekeeper spctl validation failed for ${appPath}: ${spctlAppOut.trim()}`);
    }

    if (dmgPath) {
      const spctlDmg = exec("spctl", ["-a", "-vvv", "-t", "install", dmgPath], { allowFailure: true });
      const spctlDmgOut = `${spctlDmg.stdout}\n${spctlDmg.stderr}`;
      if (spctlDmg.status !== 0 || !spctlDmgOut.includes("Notarized Developer ID")) {
        throw new Error(`Gatekeeper spctl validation failed for ${dmgPath}: ${spctlDmgOut.trim()}`);
      }
    }
  }

  return {
    appPath,
    dmgPath,
    notarizations,
  };
}

/**
 * Entitlements the committed plist grants a bundled bun runtime (mhc's eval kernel and the fap-drivers host): JavaScriptCore
 * needs JIT and unsigned executable memory under the hardened runtime, the same set Oven signs its
 * own release with. Kept in src-tauri/resources/mhc/bun.entitlements.plist.
 */
export const BUN_ENTITLEMENTS = resolve(
  dirname(fileURLToPath(import.meta.url)),
  "..",
  "..",
  "src-tauri",
  "resources",
  "mhc",
  "bun.entitlements.plist",
);

/**
 * Per-binary entitlements for a loose Mach-O inside the app: a bundled bun
 * (Contents/Resources/{mhc,fap}/<triple>/bun/bun) gets BUN_ENTITLEMENTS; every other
 * file, including the bundled mhc binaries, is signed without entitlements.
 */
export function machoEntitlements(appPath, itemPath) {
  const relative = itemPath.slice(appPath.length).replace(/\\/g, "/");
  return /^\/Contents\/Resources\/(mhc|fap)\/[^/]+\/bun\/bun$/.test(relative) ? BUN_ENTITLEMENTS : null;
}

/** Nested bundles under Contents/Helpers, in a stable order. */
function nestedHelperBundles(appPath) {
  const helpersDir = join(appPath, "Contents", "Helpers");
  if (!existsSync(helpersDir)) return [];
  return readdirSync(helpersDir, { withFileTypes: true })
    .filter((entry) => entry.isDirectory() && entry.name.endsWith(".app"))
    .map((entry) => join(helpersDir, entry.name))
    .sort();
}

/**
 * Rejects non-Mach-O, Intel and multi-architecture release binaries.
 */
export function assertMacosArm64(binaryPath, exec = execFileSync) {
  assertMacosArch(binaryPath, "arm64", exec);
}

/** Requires a thin Mach-O of exactly `arch` (`arm64` or `x86_64`). */
export function assertMacosArch(binaryPath, arch, exec = execFileSync) {
  const other = arch === "arm64" ? "x86_64" : "arm64";
  const description = exec("file", ["-b", binaryPath], { encoding: "utf8" }).trim();
  if (
    !/^Mach-O\b/.test(description) ||
    !new RegExp(`\\b${arch}\\b`).test(description) ||
    new RegExp(`${other}|universal binary`).test(description)
  ) {
    throw new Error(`macOS binary must contain only ${arch}: ${binaryPath} (${description})`);
  }
}

/** Stages the arm64 LGPL FFmpeg prefix and exposes its headers and dylibs as FFMPEG_DIR. */
export function prepareMacosFfmpeg({ sourceDir, cacheRoot, exec = execFileSync }) {
  const script = join(sourceDir, "scripts", "build-ffmpeg-lgpl.sh");
  const key = createHash("sha256").update(readFileSync(script)).digest("hex").slice(0, 16);
  mkdirSync(cacheRoot, { recursive: true });
  const prefixes = {};
  for (const [triple, arch] of [["aarch64-apple-darwin", "arm64"]]) {
    const prefix = join(cacheRoot, `lgpl-${key}-${arch}`);
    if (!existsSync(join(prefix, "build-receipt.txt"))) {
      rmSync(prefix, { recursive: true, force: true });
      rmSync(`${prefix}.build`, { recursive: true, force: true });
      exec("bash", [script, prefix, `${prefix}.build`], {
        env: { ...process.env, FERRYX_FFMPEG_ARCH: arch },
        stdio: "pipe",
      });
      rmSync(`${prefix}.build`, { recursive: true, force: true });
    }
    prefixes[triple] = prefix;
  }
  const stage = join(sourceDir, "scripts", "stage-ffmpeg.mjs");
  exec("bun", [
    stage,
    "--target", "aarch64-apple-darwin",
    "--prefix", `aarch64-apple-darwin=${prefixes["aarch64-apple-darwin"]}`,
    "--prune",
  ], { cwd: sourceDir, stdio: "pipe" });
  exec("bun", [stage, "--target", "aarch64-apple-darwin", "--check"], { cwd: sourceDir, stdio: "pipe" });
  // One -c file: the staged overlay plus the empty beforeBuildCommand of the bundling pass.
  const payloadDir = join(sourceDir, FFMPEG_PAYLOAD_REL, "aarch64-apple-darwin");
  const sdkDir = join(payloadDir, "sdk");
  rmSync(sdkDir, { recursive: true, force: true });
  mkdirSync(join(sdkDir, "lib"), { recursive: true });
  cpSync(join(prefixes["aarch64-apple-darwin"], "include"), join(sdkDir, "include"), { recursive: true });
  const staged = JSON.parse(readFileSync(join(payloadDir, "stage.json"), "utf8"));
  for (const name of Object.keys(staged.runtime)) {
    // libavcodec.63.dylib -> lib/libavcodec.dylib, the name `-lavcodec` resolves.
    symlinkSync(join(payloadDir, "runtime", name), join(sdkDir, "lib", name.replace(/\.\d+\.dylib$/, ".dylib")));
  }
  const env = { FFMPEG_DIR: sdkDir };
  const merged = JSON.parse(readFileSync(join(payloadDir, "tauri.ffmpeg.conf.json"), "utf8"));
  merged.build = { beforeBuildCommand: "" };
  const overlay = join(payloadDir, "tauri.bundle.conf.json");
  writeFileSync(overlay, `${JSON.stringify(merged, null, 2)}\n`);
  return { env, overlay };
}

/**
 * Fails closed unless every staged dylib sits in Contents/Frameworks with an @rpath install name,
 * the legal files are in Contents/Resources/ffmpeg-legal, the app binary carries the Frameworks
 * rpath, and the binary references FFmpeg only through @rpath.
 */
export function verifyMacosFfmpegBundle({ appPath, payloadDir, exec = macExec }) {
  const manifest = JSON.parse(readFileSync(join(payloadDir, "stage.json"), "utf8"));
  const frameworks = join(appPath, "Contents", "Frameworks");
  for (const name of Object.keys(manifest.runtime)) {
    const path = join(frameworks, name);
    if (!existsSync(path)) throw new Error(`FFmpeg dylib missing from the app bundle: Contents/Frameworks/${name}`);
    assertMacosArm64(path, (command, args) => exec(command, args).stdout);
    const id = exec("otool", ["-D", path]).stdout.trim().split("\n").pop().trim();
    if (id !== `@rpath/${name}`) throw new Error(`${name} install name is ${id}, expected @rpath/${name}`);
  }
  for (const name of Object.keys(manifest.legal)) {
    if (!existsSync(join(appPath, "Contents", "Resources", "ffmpeg-legal", name))) {
      throw new Error(`FFmpeg legal file missing from the app bundle: Contents/Resources/ffmpeg-legal/${name}`);
    }
  }
  const binary = join(appPath, "Contents", "MacOS", "ferryx");
  if (!exec("otool", ["-l", binary]).stdout.includes("@executable_path/../Frameworks")) {
    throw new Error("Ferryx binary lacks the @executable_path/../Frameworks rpath (src-tauri/build.rs)");
  }
  let linksFfmpeg = false;
  for (const line of exec("otool", ["-L", binary]).stdout.split("\n").slice(1)) {
    const dep = line.trim().split(" ")[0];
    if (!/lib(avutil|avcodec|avformat|avfilter|avdevice|swscale|swresample)\.\d+\.dylib$/.test(dep)) continue;
    linksFfmpeg = true;
    if (!dep.startsWith("@rpath/")) throw new Error(`Ferryx binary links FFmpeg through a non-@rpath path: ${dep}`);
  }
  if (!linksFfmpeg) throw new Error("Ferryx binary does not link FFmpeg; was the default remote-desktop feature disabled?");
  return Object.keys(manifest.runtime);
}

/**
 * Packages a self-contained macOS `ferryx-cli-darwin-<arch>.tar.gz` bundle containing:
 * - `ferryx-cli` (signed with Hardened Runtime + secure timestamp)
 * - `Ferryx Daemon.app` (signed with the same identity and `CFBundleIdentifier=com.ferryx.app.daemon`
 *   via `assembleDaemonBundleFromBinary`, so launchd-managed bare-CLI daemons keep one bundle-id
 *   TCC identity across upgrades)
 * - optional `ffmpeg/*.dylib` runtime when `ffmpegRuntimeDir` is non-null (arm64 ships FFmpeg;
 *   Intel amd64 builds with `--no-default-features` and passes `ffmpegRuntimeDir: null`)
 *
 * Every bundled dylib, the CLI binary, and `Ferryx Daemon.app` are signed and strictly verified
 * before archiving so dyld Library Validation and macOS TCC attribution succeed on clean hosts.
 */
export function packageMacosCliBundle({
  cliPath,
  ffmpegRuntimeDir = null,
  outArchivePath,
  stageDir,
  signingIdentity = null,
  version,
  daemonEntitlements = null,
  notaryProfile = null,
  approveNotarization = false,
  exec = macExec,
}) {
  if (!existsSync(cliPath)) {
    throw new Error(`macOS ferryx-cli binary not found: ${cliPath}`);
  }
  const hasFfmpeg = ffmpegRuntimeDir !== null && ffmpegRuntimeDir !== undefined;
  if (hasFfmpeg) {
    if (!existsSync(ffmpegRuntimeDir)) {
      throw new Error(`macOS FFmpeg runtime directory not found for CLI bundle: ${ffmpegRuntimeDir}`);
    }
    const dylibEntries = readdirSync(ffmpegRuntimeDir).filter((name) => name.endsWith(".dylib"));
    if (dylibEntries.length === 0) {
      throw new Error(`macOS FFmpeg runtime directory has no dylibs for CLI bundle: ${ffmpegRuntimeDir}`);
    }
  }
  if (!signingIdentity) {
    throw new Error("packageMacosCliBundle requires signingIdentity (\"-\" for ad-hoc)");
  }
  if (!version || typeof version !== "string" || !version.trim()) {
    throw new Error("packageMacosCliBundle requires a non-empty version for Ferryx Daemon.app");
  }
  rmSync(stageDir, { recursive: true, force: true });
  mkdirSync(stageDir, { recursive: true });
  try {
    const stagedCli = join(stageDir, "ferryx-cli");
    cpSync(cliPath, stagedCli);
    chmodSync(stagedCli, 0o755);
    const archiveMembers = ["ferryx-cli"];
    if (hasFfmpeg) {
      const cliFfmpegDir = join(stageDir, "ffmpeg");
      mkdirSync(cliFfmpegDir, { recursive: true });
      cpSync(ffmpegRuntimeDir, cliFfmpegDir, { recursive: true, verbatimSymlinks: true });
      for (const name of readdirSync(cliFfmpegDir).sort()) {
        if (!name.endsWith(".dylib")) continue;
        const item = join(cliFfmpegDir, name);
        if (!lstatSync(item).isFile()) continue;
        exec("codesign", [...codesignArgs(signingIdentity), item]);
      }
      archiveMembers.push("ffmpeg");
    }
    exec("codesign", [...codesignArgs(signingIdentity), stagedCli]);
    exec("codesign", ["--verify", "--strict", stagedCli]);

    const stagedDaemonBundle = join(stageDir, HELPER_BUNDLE_NAME);
    const daemonEntPath = daemonEntitlements && existsSync(daemonEntitlements) ? daemonEntitlements : null;
    assembleDaemonBundleFromBinary({
      executablePath: cliPath,
      bundlePath: stagedDaemonBundle,
      version,
      identity: signingIdentity,
      entitlementsPath: daemonEntPath,
      exec,
    });
    exec("codesign", ["--verify", "--strict", stagedDaemonBundle]);
    archiveMembers.push(HELPER_BUNDLE_NAME);

    if (approveNotarization && notaryProfile && signingIdentity !== "-") {
      const notaryZip = join(stageDir, ".cli-bundle-notary.zip");
      exec("rm", ["-f", notaryZip]);
      exec("ditto", ["-c", "-k", stageDir, notaryZip]);
      submitForNotarization({ path: notaryZip, notaryProfile, exec });
      exec("rm", ["-f", notaryZip]);
      exec("xcrun", ["stapler", "staple", stagedDaemonBundle]);
      exec("xcrun", ["stapler", "validate", stagedDaemonBundle]);
    }

    exec(
      "tar",
      ["--no-xattrs", "-czf", outArchivePath, "-C", stageDir, ...archiveMembers],
      { env: { ...process.env, COPYFILE_DISABLE: "1" } },
    );
  } finally {
    rmSync(stageDir, { recursive: true, force: true });
  }
}

export const DEFAULT_BUILD_TIMEOUT_MS = 3 * 60 * 60 * 1000;
export const DEFAULT_TRANSFER_TIMEOUT_MS = 5 * 60 * 1000;
export const DEFAULT_STAGING_TIMEOUT_MS = 60 * 1000;

/**
 * Timeouts of a host build. The compile budget comes from `timeoutMs`, FERRYX_BUILD_TIMEOUT_MS,
 * the host's `buildTimeoutMinutes` or DEFAULT_BUILD_TIMEOUT_MS; the build step gets that budget
 * plus the longest the generated script may wait before its first compile (the cargo-target lock
 * and the foreign-build wait, each capped at FERRYX_RELEASE_FOREIGN_BUILD_WAIT_MINUTES), so a wait
 * never eats compile time.
 */
export function resolveBuildTimeouts({ hostConfig, timeoutMs, env = process.env } = {}) {
  const envTimeoutMs = Number(env?.FERRYX_BUILD_TIMEOUT_MS);
  const compileTimeoutMs =
    (typeof timeoutMs === "number" && Number.isFinite(timeoutMs) && timeoutMs > 0 ? timeoutMs : null) ??
    (Number.isFinite(envTimeoutMs) && envTimeoutMs > 0 ? envTimeoutMs : null) ??
    (hostConfig?.buildTimeoutMinutes ? hostConfig.buildTimeoutMinutes * 60 * 1000 : DEFAULT_BUILD_TIMEOUT_MS);
  const buildTimeoutMs = compileTimeoutMs + 2 * foreignBuildWaitMinutes(env) * 60 * 1000;
  const transferTimeoutMs = Math.min(compileTimeoutMs, DEFAULT_TRANSFER_TIMEOUT_MS);
  const stagingTimeoutMs = Math.min(compileTimeoutMs, DEFAULT_STAGING_TIMEOUT_MS);
  return { buildTimeoutMs, transferTimeoutMs, stagingTimeoutMs };
}

/** Copies the dSYM the build host extracted for `name` and reads its UUIDs and function table. */
function importPrebuiltDsym({ prebuiltDir, name, outPath }) {
  const from = join(prebuiltDir, "dsyms", `${name}.dSYM`);
  if (!existsSync(from)) throw new Error(`macOS prebuilt dSYM missing: ${from}`);
  rmSync(outPath, { recursive: true, force: true });
  mkdirSync(dirname(outPath), { recursive: true });
  execFileSync("cp", ["-R", from, outPath]);
  return { bundle: outPath, uuids: uuidsOf(outPath), functions: symbolCounts(outPath) };
}

/**
 * Brings a macOS build compiled on a separate Darwin build host into the coordinator's isolated
 * source tree, so the macbook stage can sign, notarize and package it without compiling here.
 *
 * `prebuiltDir` is the unpacked output of scripts/release-macos-prebuilt.sh: `release/` holds the
 * unstripped arm64 executables (ferryx, ferryx-cli, ferryx-rd-client) plus the
 * x86_64 `ferryx-cli-x86_64` for Intel Macs, `dsyms/`
 * their dSYMs (extracted on the build host, where the debug maps' object files exist), `bundle/macos/Ferryx.app` the unsigned app, `ffmpeg-payload/aarch64-apple-darwin` the
 * staged LGPL payload it links, and `prebuilt-receipt.json` the identity it was built from. The
 * receipt must repeat this plan's commit, tag, version and SOURCE_DATE_EPOCH; anything else is
 * refused, because signing another tree's bytes under this release's name is exactly what the plan
 * identity exists to prevent.
 */
export function importMacosPrebuilt({ prebuiltDir, plan, isolatedSource, aarch64Rel, x86_64Rel }) {
  const receiptPath = join(prebuiltDir, "prebuilt-receipt.json");
  if (!existsSync(receiptPath)) throw new Error(`macOS prebuilt receipt missing: ${receiptPath}`);
  const receipt = JSON.parse(readFileSync(receiptPath, "utf8"));
  const expected = {
    commit: plan.commitSha,
    tag: plan.tag,
    appVersion: plan.appVersion,
    sourceDateEpoch: plan.sourceDateEpoch,
  };
  for (const [key, value] of Object.entries(expected)) {
    if (receipt[key] !== value) {
      throw new Error(`macOS prebuilt ${key} is ${JSON.stringify(receipt[key])}, plan expects ${JSON.stringify(value)}`);
    }
  }
  const binaries = [
    ...["ferryx", "ferryx-cli", "ferryx-rd-client"].map((name) => ({
      name,
      arch: "arm64",
      to: join(aarch64Rel, name),
    })),
    { name: "ferryx-cli-x86_64", arch: "x86_64", to: join(x86_64Rel, "ferryx-cli") },
  ];
  for (const { name, arch, to } of binaries) {
    const from = join(prebuiltDir, "release", name);
    if (!isFile(from)) throw new Error(`macOS prebuilt binary missing: ${from}`);
    if (!existsSync(join(prebuiltDir, "dsyms", `${name}.dSYM`))) {
      throw new Error(`macOS prebuilt dSYM missing for ${name}: ${join(prebuiltDir, "dsyms")}`);
    }
    assertMacosArch(from, arch);
    mkdirSync(dirname(to), { recursive: true });
    cpSync(from, to);
  }
  const app = join(prebuiltDir, "bundle", "macos", "Ferryx.app");
  if (!existsSync(join(app, "Contents", "MacOS", "ferryx"))) throw new Error(`macOS prebuilt app missing: ${app}`);
  const macosDir = join(aarch64Rel, "bundle", "macos");
  rmSync(macosDir, { recursive: true, force: true });
  mkdirSync(macosDir, { recursive: true });
  execFileSync("cp", ["-R", app, join(macosDir, "Ferryx.app")]);
  const payloadFrom = join(prebuiltDir, "ffmpeg-payload", "aarch64-apple-darwin");
  if (!existsSync(join(payloadFrom, "stage.json"))) throw new Error(`macOS prebuilt FFmpeg payload missing: ${payloadFrom}`);
  const payloadTo = join(isolatedSource, FFMPEG_PAYLOAD_REL, "aarch64-apple-darwin");
  rmSync(payloadTo, { recursive: true, force: true });
  mkdirSync(dirname(payloadTo), { recursive: true });
  execFileSync("cp", ["-R", payloadFrom, payloadTo]);
  return { receipt };
}

/**
 * The script `buildMacosOnRemoteHost` runs on the Darwin build host: it checks out the plan's
 * commit and ghostty pin from the uploaded bundles, compiles with scripts/release-macos-prebuilt.sh
 * (unsigned; it unsets every signing variable) and packs the output as `prebuilt.tar.gz`.
 * The compile uses the host's persistent `<buildRoot>/cargo-target` and whatever rustc wrapper
 * (sccache) the host configures, so a release reuses the previous release's outputs.
 */
export function createMacosRemoteBuildScript({ remoteDir, plan, hostConfig, env = process.env }) {
  const pathPrefix = hostConfig.path ? `export PATH=${quoteSh(hostConfig.path)}:$PATH\n` : "";
  const waitSeconds = foreignBuildWaitMinutes(env) * 60;
  // The engine payload is staged inside release-macos-prebuilt.sh (it exports
  // FERRYX_ENGINE_STAGED=1), so the tauri beforeBuild hook of the inner `tauri build` does not
  // re-stage the same payload.
  // Taken here, before the foreign-build wait, and handed to release-macos-prebuilt.sh, which
  // recognizes its parent's lock: the target stays this release's until the archive is packed.
  const targetLock = cargoTargetLockPosix({
    lockPath: quoteSh(`${hostConfig.buildRoot}/cargo-target.lock`),
    capSeconds: waitSeconds,
  });
  const foreignWait = foreignBuildWaitPosix({ capSeconds: waitSeconds });
  return `set -euo pipefail
${pathPrefix}workspace=${quoteSh(remoteDir)}
source_dir="$workspace/source"
git clone --quiet "$workspace/source.bundle" "$source_dir"
git -C "$source_dir" checkout --quiet --detach ${quoteSh(plan.commitSha)}
test "$(git -C "$source_dir" rev-parse HEAD)" = ${quoteSh(plan.commitSha)}
rm -rf "$source_dir/src-tauri/vendor/ghostty"
git clone --quiet "$workspace/ghostty.bundle" "$source_dir/src-tauri/vendor/ghostty"
git -C "$source_dir/src-tauri/vendor/ghostty" checkout --quiet --detach ${quoteSh(plan.ghosttyPin ?? "HEAD")}
actual_ghostty="$(git -C "$source_dir/src-tauri/vendor/ghostty" rev-parse HEAD)"
expected_ghostty="$(sed -n 's/.*EXPECTED_GHOSTTY_SHA:.*"\\([0-9a-f]\\{40\\}\\)".*/\\1/p' "$source_dir/src-tauri/native_terminal/build_ghostty.rs")"
test "$actual_ghostty" = "$expected_ghostty"
# Hold the host's build lock (scripts/lib/cargo-host-lock.pl) until this script ends. Unlike the
# foreign-build wait below it never compiles alongside another Ferryx build: past the cap it fails.
if [ -x "$HOME/.local/bin/ferryx-build-lock" ]; then
  FERRYX_BUILD_LOCK_WAIT=${waitSeconds} "$HOME/.local/bin/ferryx-build-lock" hold $$
fi
${targetLock}${foreignWait}cd "$source_dir"
CARGO_TARGET_DIR=${quoteSh(`${hostConfig.buildRoot}/cargo-target`)} FERRYX_FFMPEG_CACHE=${quoteSh(`${hostConfig.buildRoot}/ffmpeg-cache`)} \\
  bash scripts/release-macos-prebuilt.sh ${quoteSh(plan.commitSha)} ${quoteSh(plan.tag)} ${quoteSh(String(plan.sourceDateEpoch))} "$workspace/prebuilt"
COPYFILE_DISABLE=1 tar --no-xattrs -czf "$workspace/prebuilt.tar.gz" -C "$workspace/prebuilt" .
printf '%s\\n' '---PREBUILT_SHA256---'
shasum -a 256 "$workspace/prebuilt.tar.gz" | awk '{print $1}'
`;
}

/**
 * Compiles the macOS release on `hostConfig.buildSsh` and returns the local directory holding its
 * unsigned outputs, in the layout importMacosPrebuilt takes. Only the plan's source and ghostty
 * bundles go to the build host and only unsigned bytes come back: the Developer ID identity,
 * notary profile and updater key never leave this Mac, which signs, notarizes and packages
 * afterwards. The remote workspace `<buildRoot>/<runId>` is removed when this returns or fails;
 * the persistent `<buildRoot>/cargo-target` and FFmpeg cache are never touched.
 *
 * `relayHost` (FERRYX_MACOS_BUILD_RELAY) names a build host paired with the local Ferryx daemon:
 * the same steps then run over release-relay.mjs instead of ssh/scp.
 */
export async function buildMacosOnRemoteHost({
  hostConfig,
  plan,
  sourceBundlePath,
  ghosttyBundlePath,
  localDir,
  buildTimeoutMs,
  transferTimeoutMs,
  logFile,
  sshCommand = process.env.FERRYX_SSH_COMMAND || "ssh",
  scpCommand = process.env.FERRYX_SCP_COMMAND || "scp",
  relayHost = process.env.FERRYX_MACOS_BUILD_RELAY || null,
  relay = { runRelayScript, uploadRelayFile, downloadRelayFile },
}) {
  const destination = relayHost ?? hostConfig.buildSsh;
  const remoteDir = `${hostConfig.buildRoot}/${plan.runId}`;
  const sshOptions = [
    "-o", "BatchMode=yes",
    "-o", "ConnectTimeout=30",
    "-o", "ServerAliveInterval=15",
    "-o", "ServerAliveCountMax=6",
  ];
  const relayTarget = { ssh: relayHost };
  const remote = relayHost
    ? (script, options) => relay.runRelayScript(relayTarget, script, options)
    : (script, options) =>
        runProcess(sshCommand, [...sshOptions, destination, "bash", "-s"], { input: script, ...options });
  const upload = relayHost
    ? (path, name) =>
        relay.uploadRelayFile(relayTarget, path, `${remoteDir}/${name}`, { timeoutMs: transferTimeoutMs })
    : (path, name) =>
        runProcess(scpCommand, [...sshOptions, "-q", path, `${destination}:${remoteDir}/${name}`], {
          timeoutMs: transferTimeoutMs,
        });
  const download = relayHost
    ? (name, to) =>
        relay.downloadRelayFile(relayTarget, `${remoteDir}/${name}`, to, { timeoutMs: transferTimeoutMs })
    : (name, to) =>
        runProcess(scpCommand, [...sshOptions, "-q", `${destination}:${remoteDir}/${name}`, to], {
          timeoutMs: transferTimeoutMs,
        });

  await remote(`set -eu\nmkdir -p ${quoteSh(hostConfig.buildRoot)}\nmkdir ${quoteSh(remoteDir)}\n`, { timeoutMs: 30000 });
  try {
    for (const [path, name] of [[sourceBundlePath, "source.bundle"], [ghosttyBundlePath, "ghostty.bundle"]]) {
      await upload(path, name);
    }
    const result = await remote(createMacosRemoteBuildScript({ remoteDir, plan, hostConfig }), {
      timeoutMs: buildTimeoutMs,
      logFile,
    });
    const expected = result.stdout.match(/---PREBUILT_SHA256---\s*([0-9a-f]{64})/)?.[1];
    if (!expected) throw new Error(`macOS build on '${destination}' reported no prebuilt digest; see ${logFile}`);

    const archive = join(localDir, "prebuilt.tar.gz");
    await download("prebuilt.tar.gz", archive);
    const hash = createHash("sha256");
    for await (const chunk of createReadStream(archive)) hash.update(chunk);
    const actual = hash.digest("hex");
    if (actual !== expected) {
      throw new Error(`macOS prebuilt archive from '${destination}' is corrupt: sha256 ${actual}, host reported ${expected}`);
    }
    const prebuiltDir = join(localDir, "prebuilt");
    mkdirSync(prebuiltDir);
    execFileSync("tar", ["-xzf", archive, "-C", prebuiltDir], { stdio: "pipe" });
    rmSync(archive);
    return prebuiltDir;
  } finally {
    await remote(`rm -rf ${quoteSh(remoteDir)}\n`, { timeoutMs: 120000 }).catch((error) => {
      console.error(`Warning: could not remove ${destination}:${remoteDir}: ${error.message}`);
    });
  }
}

/**
 * Orchestrates an isolated platform build for a specific host.
 */
/**
 * The codesign identity a macOS release signs with. An unsigned run would ship an ad-hoc daemon
 * helper: TCC pins an ad-hoc daemon's grants to its cdhash, so every upgrade would lose them and add
 * new rows, and only a Developer ID keeps one identity across builds. An ad-hoc QA build passes "-"
 * explicitly.
 */
export function requireMacosSigningIdentity(hostName, hostConfig) {
  if (!hostConfig.signingIdentity) {
    throw new Error(
      `Host '${hostName}' has no signingIdentity; set a Developer ID or "-" for an explicit ad-hoc QA build`,
    );
  }
  return hostConfig.signingIdentity;
}

export async function buildHost({
  hostName,
  config,
  runDir,
  approveNotarization = false,
  runner = null,
  timeoutMs,
}) {
  if (!VALID_HOSTS.includes(hostName)) {
    throw new Error(`Unknown host: '${hostName}'. Valid hosts: ${VALID_HOSTS.join(", ")}`);
  }

  const hostConfig = config.hosts[hostName];
  if (!hostConfig) {
    throw new Error(`Host '${hostName}' not defined in config`);
  }

  const { buildTimeoutMs, transferTimeoutMs, stagingTimeoutMs } = resolveBuildTimeouts({
    hostConfig,
    timeoutMs,
  });
  const logsDir = join(runDir, "logs");
  mkdirSync(logsDir, { recursive: true });
  const buildLogPath = join(logsDir, `${hostName}-build.log`);

  const planPath = join(runDir, "plan.json");
  if (!existsSync(planPath)) {
    throw new Error(`Plan file not found in run directory: ${planPath}`);
  }
  const plan = parsePlan(readFileSync(planPath, "utf8"));

  const platformSubdir = hostName === "macbook" ? "darwin" : hostName === "omaki" ? "linux" : "windows";
  const artifactsOutDir = join(runDir, "artifacts", platformSubdir);
  const receiptsDir = join(runDir, "receipts");
  mkdirSync(artifactsOutDir, { recursive: true });
  mkdirSync(receiptsDir, { recursive: true });
  const receiptPath = join(receiptsDir, `build-receipt-${hostName}.json`);
  if (existsSync(receiptPath) || readdirSync(artifactsOutDir).length !== 0) {
    throw new Error(`Build output already exists for host '${hostName}'; refusing to overwrite`);
  }

  const workspaceDir = join(hostConfig.root, plan.runId);

  // Output collision check on host workspace
  if (hostName === "macbook") {
    if (existsSync(workspaceDir)) {
      throw new Error(`Host workspace already exists: refusing to overwrite (${workspaceDir})`);
    }
    mkdirSync(hostConfig.root, { recursive: true });
  } else if (hostConfig.platform === "linux") {
    const checkRes = await runHostScript(
      hostConfig,
      { posix: `if [ -e "${workspaceDir}" ]; then echo "EXISTS"; fi` },
      { timeoutMs: 10000 },
    );
    if (checkRes.stdout.trim() === "EXISTS") {
      throw new Error(`Host workspace already exists: refusing to overwrite (${workspaceDir})`);
    }
  } else if (hostConfig.platform === "win32") {
    const checkRes = await runHostScript(
      hostConfig,
      { powershell: `if (Test-Path "${workspaceDir}") { Write-Output "EXISTS" }` },
      { timeoutMs: 10000 },
    );
    if (checkRes.stdout.trim() === "EXISTS") {
      throw new Error(`Host workspace already exists: refusing to overwrite (${workspaceDir})`);
    }
  }

  // Ensure bundles exist in runDir/bundles
  const bundlesDir = join(runDir, "bundles");
  mkdirSync(bundlesDir, { recursive: true });
  const sharedSourceBundlePath = join(bundlesDir, "source.bundle");
  const sharedGhosttyBundlePath = join(bundlesDir, "ghostty.bundle");
  const hostBundlesDir = join(bundlesDir, hostName);
  const hostSourceBundlePath = join(hostBundlesDir, "source.bundle");
  const hostGhosttyBundlePath = join(hostBundlesDir, "ghostty.bundle");

  let sourceBundlePath;
  let ghosttyBundlePath;

  if (
    existsSync(hostSourceBundlePath) &&
    existsSync(hostGhosttyBundlePath) &&
    !existsSync(`${hostSourceBundlePath}.lock`) &&
    !existsSync(`${hostGhosttyBundlePath}.lock`)
  ) {
    sourceBundlePath = hostSourceBundlePath;
    ghosttyBundlePath = hostGhosttyBundlePath;
  } else if (
    existsSync(sharedSourceBundlePath) &&
    existsSync(sharedGhosttyBundlePath) &&
    !existsSync(`${sharedSourceBundlePath}.lock`) &&
    !existsSync(`${sharedGhosttyBundlePath}.lock`)
  ) {
    sourceBundlePath = sharedSourceBundlePath;
    ghosttyBundlePath = sharedGhosttyBundlePath;
  } else {
    mkdirSync(hostBundlesDir, { recursive: true });
    // Read ghostty pin from build_ghostty.rs in source repo
    const rsContent = execFileSync("git", ["show", `${plan.commitSha}:src-tauri/native_terminal/build_ghostty.rs`], {
      cwd: config.repository,
      encoding: "utf8",
    });
    const pinMatch = rsContent.match(/EXPECTED_GHOSTTY_SHA:\s*&str\s*=\s*"([0-9a-f]{40})"/);
    if (!pinMatch) {
      throw new Error("Could not extract EXPECTED_GHOSTTY_SHA from build_ghostty.rs");
    }
    const ghosttyPin = pinMatch[1];
    const created = createGitBundles({
      repoDir: config.repository,
      ghosttyRepoDir: config.ghosttyRepository,
      commitSha: plan.commitSha,
      ghosttyPin,
      outDir: hostBundlesDir,
    });
    sourceBundlePath = created.sourceBundlePath;
    ghosttyBundlePath = created.ghosttyBundlePath;
  }

  let toolchains = null;
  let exitCode = 0;

  if (runner) {
    mkdirSync(workspaceDir, { recursive: true });
    const runResult = await runner({
      hostName,
      hostConfig,
      workspaceDir,
      artifactsOutDir,
      plan,
      approveNotarization,
    });
    if (!runResult || typeof runResult.exitCode !== "number") {
      throw new Error(`Build runner returned no result for host '${hostName}'`);
    }
    exitCode = runResult.exitCode;
    toolchains = runResult.toolchains ?? null;
  } else {
    // Real build dispatch
    if (hostName === "macbook") {
      const macSigningIdentity = requireMacosSigningIdentity(hostName, hostConfig);
      mkdirSync(workspaceDir, { recursive: true });
      const isolatedSource = join(workspaceDir, "source");
      const isolatedGhostty = join(workspaceDir, "ghostty");
      const macLogSections = [];
      const runMacExec = (cmd, args, opts = {}) => {
        try {
          const out = execFileSync(cmd, args, opts);
          const text = out ? out.toString("utf8") : "";
          macLogSections.push(
            `=== ${cmd} ${args.join(" ")} ===\n${redactProcessOutput(text, opts.env ?? process.env)}`,
          );
          return out;
        } catch (err) {
          const envForRedact = opts.env ?? process.env;
          const stdoutText = redactProcessOutput(err?.stdout ? err.stdout.toString("utf8") : "", envForRedact);
          const stderrText = redactProcessOutput(err?.stderr ? err.stderr.toString("utf8") : "", envForRedact);
          macLogSections.push(
            `=== FAILED: ${cmd} ${args.join(" ")} ===`,
            "--- stdout ---",
            stdoutText,
            "--- stderr ---",
            stderrText,
          );
          try {
            writeFileSync(buildLogPath, `${macLogSections.join("\n")}\n`, "utf8");
          } catch {}
          const stderrTail = formatStderrTail(stderrText);
          err.logFile = buildLogPath;
          err.message = `${err.message}\nFull build log: ${buildLogPath}${stderrTail}`;
          throw err;
        }
      };

      // Clone source & ghostty
      execFileSync("git", ["clone", sourceBundlePath, isolatedSource], { stdio: "pipe" });
      execFileSync("git", ["checkout", plan.commitSha], { cwd: isolatedSource, stdio: "pipe" });
      execFileSync("git", ["clone", ghosttyBundlePath, isolatedGhostty], { stdio: "pipe" });

      const ghosttyTargetDir = join(isolatedSource, "src-tauri", "vendor", "ghostty");
      rmSync(ghosttyTargetDir, { recursive: true, force: true });
      mkdirSync(dirname(ghosttyTargetDir), { recursive: true });
      // -X strips extended attributes. On an APFS volume the cloned ghostty bundle carries
      // com.apple.provenance, and a plain -R copy is refused with EPERM on this host (measured:
      // cp -R -> 3053 EPERM, cp -RX -> 202 MB copied, 0 errors). The ghostty sources are plain
      // files; no xattr in them is meaningful to the build.
      execFileSync("cp", ["-RX", isolatedGhostty, ghosttyTargetDir]);

      // Stamp versions
      execFileSync("bun", ["scripts/sync-version.mjs", "--tag", plan.tag], {
        cwd: isolatedSource,
        stdio: "pipe",
      });

      // Build Darwin arm64. FERRYX_MACOS_PREBUILT names a directory compiled from this same plan on
      // a separate Darwin build host (scripts/release-macos-prebuilt.sh): this host then takes the
      // compiled outputs from there and does everything else -- dSYM gate, signing,
      // notarization and packaging -- exactly as below. The prebuilt receipt must name this plan's
      // commit, tag and version, so outputs of another source tree are refused.
      // `buildSsh` does the same with a Darwin build host reached over SSH: the compile runs there
      // (buildMacosOnRemoteHost) and only its unsigned outputs come back. FERRYX_MACOS_BUILD_RELAY
      // reaches that build host over the Ferryx relay instead, with the same buildRoot.
      let prebuiltDir = process.env.FERRYX_MACOS_PREBUILT ? resolve(process.env.FERRYX_MACOS_PREBUILT) : null;
      if (!prebuiltDir && hostConfig.buildSsh) {
        prebuiltDir = await buildMacosOnRemoteHost({
          hostConfig,
          plan,
          sourceBundlePath,
          ghosttyBundlePath,
          localDir: workspaceDir,
          buildTimeoutMs,
          transferTimeoutMs,
          logFile: join(logsDir, "macbook-remote-build.log"),
        });
      }
      const cargoTargetDir = hostConfig.root
        ? join(hostConfig.root, "cargo-target")
        : join(workspaceDir, "cargo-target");
      const aarch64Rel = join(cargoTargetDir, "aarch64-apple-darwin", "release");
      const x86_64Rel = join(cargoTargetDir, "x86_64-apple-darwin", "release");
      let buildEnv;
      let ffmpeg;
      if (prebuiltDir) {
        importMacosPrebuilt({ prebuiltDir, plan, isolatedSource, aarch64Rel, x86_64Rel });
        buildEnv = { ...process.env, CARGO_TARGET_DIR: cargoTargetDir };
      } else {
        // Frozen UI install
        execFileSync("bun", ["install", "--cwd", "ui", "--frozen-lockfile"], {
          cwd: isolatedSource,
          stdio: "pipe",
        });

        // No mhc payload: macOS packages ship without the supervisor runtime, which
        // `ferryx hub setup` installs on demand (crates/ferryx-hub-runtime/src/mhc_install.rs). Only Windows
        // packages and an offline build bundle it (src-tauri/tauri.offline-mhc.conf.json, LOCAL_RELEASE_RUNBOOK.md).
        mkdirSync(cargoTargetDir, { recursive: true });

        buildEnv = {
          ...process.env,
          CARGO_TARGET_DIR: cargoTargetDir,
          SOURCE_DATE_EPOCH: String(plan.sourceDateEpoch),
          // Phase 0: `profile.release` strips symbols and compiles without debug info, which leaves
          // dsymutil nothing to extract and makes every crash report unsymbolicatable. Emit line
          // tables, archive the dSYM, then strip the shipped Mach-O files once the UUID gate passed.
          CARGO_PROFILE_RELEASE_STRIP: "none",
          CARGO_PROFILE_RELEASE_DEBUG: "1",
        };
        ffmpeg = prepareMacosFfmpeg({
          sourceDir: isolatedSource,
          cacheRoot: join(hostConfig.root ?? workspaceDir, "ffmpeg-cache"),
        });
        Object.assign(buildEnv, ffmpeg.env);
        if (hostConfig.signingIdentity) {
          buildEnv.APPLE_SIGNING_IDENTITY = hostConfig.signingIdentity;
        }
        if (!approveNotarization) {
          delete buildEnv.APPLE_API_KEY;
          delete buildEnv.APPLE_API_KEY_PATH;
          delete buildEnv.APPLE_API_ISSUER;
          delete buildEnv.APPLE_ID;
          delete buildEnv.APPLE_PASSWORD;
        }

        // Build Darwin arm64 binaries first (skip bundle)
        runMacExec(
          "bun",
          ["tauri", "build", "--target", "aarch64-apple-darwin", "--no-bundle"],
          {
            cwd: isolatedSource,
            env: buildEnv,
            stdio: "pipe",
            timeout: buildTimeoutMs,
          },
        );

        // ferryx-cli includes remote-desktop hosting by default (no GUI/Tauri stack); server-only
        // binaries (ferryx-account, ferryx-relay) live in their own crates.
        for (const triple of ["aarch64-apple-darwin"]) {
          runMacExec(
            "cargo",
            [
              "build", "--manifest-path", join(isolatedSource, "src-tauri", "Cargo.toml"), "--release",
              "--no-default-features", "--features", "cli-full,remote-desktop", "--target", triple,
              "--bin", "ferryx-cli",
            ],
            { cwd: isolatedSource, env: buildEnv, stdio: "pipe", timeout: buildTimeoutMs },
          );
          runMacExec(
            "cargo",
            [
              "build", "--manifest-path", join(isolatedSource, "crates", "ferryx-account", "Cargo.toml"), "--release",
              "--target", triple, "--bin", "ferryx-account",
            ],
            { cwd: isolatedSource, env: buildEnv, stdio: "pipe", timeout: buildTimeoutMs },
          );
          runMacExec(
            "cargo",
            [
              "build", "--manifest-path", join(isolatedSource, "crates", "ferryx-relay", "Cargo.toml"), "--release",
              "--target", triple, "--bin", "ferryx-relay",
            ],
            { cwd: isolatedSource, env: buildEnv, stdio: "pipe", timeout: buildTimeoutMs },
          );
          // The remote-desktop client lives in its own workspace (crates/ferryx-rd) and needs the
          // "cli" feature. Remote hosts cannot drive the daemon-lifetime GUI lanes without it.
          runMacExec(
            "cargo",
            [
              "build", "--manifest-path", join(isolatedSource, "crates", "ferryx-rd", "Cargo.toml"),
              "--release", "-p", "ferryx-rd-app", "--features", "cli", "--target", triple,
              "--bin", "ferryx-rd-client",
            ],
            { cwd: isolatedSource, env: buildEnv, stdio: "pipe", timeout: buildTimeoutMs },
          );
        }
        // ferryx-cli for Intel Macs reached over SSH: the one x86_64 macOS artifact (AGENTS.md
        // "macOS Is arm64 Only"). It leaves out remote-desktop, which would need an x86_64 FFmpeg
        // build that the same rule forbids.
        runMacExec(
          "cargo",
          [
            "build", "--manifest-path", join(isolatedSource, "src-tauri", "Cargo.toml"), "--release",
            "--no-default-features", "--features", "cli-full", "--target", "x86_64-apple-darwin", "--bin", "ferryx-cli",
          ],
          { cwd: isolatedSource, env: buildEnv, stdio: "pipe", timeout: buildTimeoutMs },
        );

        // Pre-sign arm64 binaries with hardened runtime so Tauri bundler packages valid signed components
        if (hostConfig.signingIdentity) {
          for (const binName of ["ferryx", "ferryx-cli", "ferryx-account", "ferryx-relay"]) {
            const targetBin = join(aarch64Rel, binName);
            if (existsSync(targetBin)) {
              execFileSync("codesign", [...codesignArgs(hostConfig.signingIdentity), targetBin], {
                stdio: "pipe",
              });
            }
          }
        }

        // The FerryxMic driver ships only from the verified, notarized package
        // (scripts/drivers/stage-mic-drivers.mjs); without one the bundle carries no driver.
        runMacExec(
          "bun",
          [join(isolatedSource, "scripts", "drivers", "stage-mic-drivers.mjs"), "--target", "aarch64-apple-darwin"],
          { cwd: isolatedSource, env: buildEnv, stdio: "pipe" },
        );

        // Run Tauri bundling now that all arm64 binaries exist.
        //
        // Only the .app is requested. finalizeMacosBundle rebuilds the DMG from the
        // app after signing, notarizing and stapling it (recreateDmgFromApp), so the
        // bundler's own DMG would be discarded anyway. Asking for it means running
        // bundle_dmg.sh, which drives Finder over AppleScript to draw the disk-image
        // window and fails outright over SSH with no GUI session:
        //   Error failed to bundle project error running bundle_dmg.sh
        // That killed the whole Darwin build after a 20-minute compile.
        runMacExec(
          "bun",
          [
            "tauri", "build", "--target", "aarch64-apple-darwin", "--bundles", "app",
            "-c", ffmpeg.overlay,
          ],
          {
            cwd: isolatedSource,
            env: buildEnv,
            stdio: "pipe",
            timeout: buildTimeoutMs,
          },
        );
      }
      try {
        writeFileSync(buildLogPath, `${macLogSections.join("\n")}\n`, "utf8");
      } catch {}

      // Collect and verify macOS bundle artifacts
      const bundleDir = join(
        cargoTargetDir,
        "aarch64-apple-darwin",
        "release",
        "bundle",
      );
      const macosDir = join(bundleDir, "macos");
      const appPath = join(macosDir, "Ferryx.app");
      if (!existsSync(appPath)) {
        throw new Error(`Expected macOS app bundle not found at ${appPath}`);
      }

      // 1. Verify the app is a single arm64 slice.
      const binaryPath = join(appPath, "Contents", "MacOS", "ferryx");
      if (!existsSync(binaryPath)) {
        throw new Error(`Executable binary not found at ${binaryPath}`);
      }
      assertMacosArm64(binaryPath);

      // 2. Verify Info.plist
      const plistPath = join(appPath, "Contents", "Info.plist");
      if (!existsSync(plistPath)) {
        throw new Error(`Info.plist not found at ${plistPath}`);
      }
      const plistText = readFileSync(plistPath, "utf8");
      if (!plistText.includes("<string>com.ferryx.app</string>")) {
        throw new Error("Info.plist bundle identifier is not 'com.ferryx.app'");
      }
      if (!plistText.includes(`<string>${plan.appVersion}</string>`)) {
        throw new Error(`Info.plist version does not match plan version '${plan.appVersion}'`);
      }
      verifyMacosFfmpegBundle({
        appPath,
        payloadDir: join(isolatedSource, FFMPEG_PAYLOAD_REL, "aarch64-apple-darwin"),
      });

      // 2b. Phase 0 dSYM gate, on the bytes that will ship. `profile.release` strips symbols and
      // compiles without debug info, which leaves dsymutil nothing to extract and makes every
      // `ferryx +<offset>` crash frame permanently anonymous -- the 2026-11-15 SIGSEGV named no
      // function for exactly this reason. The build above therefore links with
      // CARGO_PROFILE_RELEASE_DEBUG=1 and CARGO_PROFILE_RELEASE_STRIP=none: archive the dSYM keyed
      // by the BUILT binary's UUID here, strip the shipped copies, then assert a dSYM with that same
      // UUID and a non-empty function table exists. A dSYM from a different link fails the release
      // instead of silently symbolicate nothing. Must precede finalizeMacosBundle, which seals the
      // exact bytes that are notarized.
      const dsymDir = join(runDir, "dsyms");
      // One dSYM per shipped executable, built from its single-architecture debug map.
      const shipped = [
        { name: "ferryx", arch: "arm64", slices: [join(aarch64Rel, "ferryx")], binary: join(appPath, "Contents", "MacOS", "ferryx") },
        { name: "ferryx-cli", arch: "arm64", slices: [join(aarch64Rel, "ferryx-cli")], binary: join(aarch64Rel, "ferryx-cli") },
        { name: "ferryx-cli-x86_64", arch: "x86_64", slices: [join(x86_64Rel, "ferryx-cli")], binary: join(x86_64Rel, "ferryx-cli") },
        { name: "ferryx-rd-client", arch: "arm64", slices: [join(aarch64Rel, "ferryx-rd-client")], binary: join(aarch64Rel, "ferryx-rd-client") },
      ].filter((entry) => isFile(entry.binary));
      const archived = shipped.map((entry) => {
        const slices = entry.slices.filter((slice) => isFile(slice));
        const outPath = join(dsymDir, `${entry.name}.dSYM`);
        // A build-host compile carries its dSYMs: the executables' debug maps name object files
        // under that host's target directory, so dsymutil can only extract them there. The gate
        // below still requires each one to carry the shipped binary's UUID and a function table.
        const produced = prebuiltDir
          ? importPrebuiltDsym({ prebuiltDir, name: entry.name, outPath })
          : produceDsymFromSlices({ slices: slices.length > 0 ? slices : [entry.binary], outPath });
        if (produced.uuids.length !== 1) throw new Error(`${entry.name}: expected exactly one dSYM UUID`);
        return { ...entry, ...produced };
      });
      for (const entry of shipped) strippedForShipping(entry.binary);
      // `strip` rewrites the Mach-O, so any earlier signature on a standalone copy is now stale;
      // re-sign after stripping and before the copies leave this block. The app's own binary is
      // re-signed by finalizeMacosBundle below.
      if (hostConfig.signingIdentity) {
        for (const entry of shipped) {
          if (entry.binary.startsWith(`${appPath}${sep}`)) continue;
          execFileSync("codesign", [...codesignArgs(hostConfig.signingIdentity), entry.binary], {
            stdio: "pipe",
          });
        }
      }
      const dsymGate = shipped.map((entry) => {
        assertMacosArch(entry.binary, entry.arch);
        const gate = assertDsymGate({ binaryPath: entry.binary, dsymDir });
        if (gate.binaryUuids.length !== 1) throw new Error(`${entry.name}: expected exactly one ${entry.arch} UUID`);
        return gate;
      });
      const relative = (path) => (path.startsWith(`${runDir}/`) ? path.slice(runDir.length + 1) : path);

      // 3-4. Re-sign all Mach-O binaries, notarize/staple the app, then rebuild
      // and notarize the DMG from that final signed + stapled app.
      // The daemon helper bundle is assembled first so it is signed inside-out
      // and shipped inside the notarized app and the updater archive.
      const outerEntitlements = join(workspaceDir, "outer-entitlements.plist");
      const appEntitlementsSource = join(isolatedSource, "src-tauri", "Entitlements.plist");
      const daemonEntitlementsSource = join(isolatedSource, "src-tauri", "DaemonEntitlements.plist");
      assembleDaemonHelper({
        appPath,
        identity: macSigningIdentity,
        entitlements: outerEntitlements,
        sourceEntitlements: existsSync(appEntitlementsSource) ? appEntitlementsSource : null,
        daemonEntitlements: existsSync(daemonEntitlementsSource) ? daemonEntitlementsSource : null,
      });
      const dmgDir = join(bundleDir, "dmg");
      // The bundler no longer produces a DMG (see the --bundles app note above), so the
      // destination is named here and filled in by recreateDmgFromApp inside
      // finalizeMacosBundle, after the app is signed, notarized and stapled.
      let dmgPath = join(dmgDir, "Ferryx_aarch64.dmg");
      if (existsSync(dmgDir)) {
        for (const file of readdirSync(dmgDir)) {
          if (file.endsWith(".dmg")) {
            dmgPath = join(dmgDir, file);
            break;
          }
        }
      }
      mkdirSync(dmgDir, { recursive: true });

      finalizeMacosBundle({
        appPath,
        dmgPath,
        workspaceDir,
        signingIdentity: macSigningIdentity,
        notaryProfile: hostConfig.notaryProfile ?? null,
        approveNotarization,
        entitlements: outerEntitlements,
        daemonEntitlements: existsSync(daemonEntitlementsSource) ? daemonEntitlementsSource : null,
        requiredAppEntitlements: existsSync(appEntitlementsSource) ? REQUIRED_APP_ENTITLEMENT_KEYS : null,
        requiredDaemonEntitlements: existsSync(daemonEntitlementsSource) ? REQUIRED_DAEMON_ENTITLEMENT_KEYS : null,
      });

      // 4a. dSYM archive manifest. The UUIDs are unchanged by signing (signing appends a signature
      // blob; LC_UUID is untouched), and the gate above already proved they match the built bytes,
      // so the manifest can be finalized after sealing without weakening that check.
      writeFileSync(
        join(dsymDir, "manifest.json"),
        `${JSON.stringify(
          {
            schema: "ferryx-dsym-archive/v1",
            runId: plan.runId,
            tag: plan.tag,
            appVersion: plan.appVersion,
            createdAt: new Date().toISOString(),
            binaries: archived.map((entry) => ({
              binary: entry.binary,
              uuids: entry.uuids,
              functions: entry.functions,
              dsym: relative(entry.bundle),
            })),
            gate: dsymGate.map((entry) => ({ binary: entry.binaryPath, uuids: entry.binaryUuids, dsyms: entry.bundles.map((bundle) => relative(bundle.path)) })),
          },
          null,
          2,
        )}\n`,
      );
      // The archive ships in the release run directory beside artifacts/, not inside it: the
      // receipt contract enumerates artifact kinds, and a dSYM tarball is diagnostics for the
      // release, not an installable. `ferryx daemon crash-report` finds it once unpacked under
      // <data>/dsyms or ~/ferryx-releases/dsyms.
      execFileSync(
        "tar",
        ["--no-xattrs", "-czf", join(runDir, "Ferryx-arm64.dSYM.tar.gz"), "-C", dsymDir, "."],
        { env: { ...process.env, COPYFILE_DISABLE: "1" }, stdio: "pipe" },
      );

      // 5. Create updater tar from verified (and stapled) .app, excluding AppleDouble
      const updaterTarPath = join(artifactsOutDir, "Ferryx_aarch64.app.tar.gz");
      execFileSync(
        "tar",
        ["--no-xattrs", "-czf", updaterTarPath, "-C", macosDir, "Ferryx.app"],
        {
          env: { ...process.env, COPYFILE_DISABLE: "1" },
          stdio: "pipe",
        },
      );
      if (dmgPath && existsSync(dmgPath)) {
        execFileSync("cp", [dmgPath, join(artifactsOutDir, "Ferryx_aarch64.dmg")]);
      }
      const arm64Cli = join(aarch64Rel, "ferryx-cli");
      if (existsSync(arm64Cli)) {
        execFileSync("cp", [arm64Cli, join(artifactsOutDir, "ferryx-cli-darwin-arm64")]);
        packageMacosCliBundle({
          cliPath: arm64Cli,
          ffmpegRuntimeDir: join(isolatedSource, FFMPEG_PAYLOAD_REL, "aarch64-apple-darwin", "runtime"),
          outArchivePath: join(artifactsOutDir, "ferryx-cli-darwin-arm64.tar.gz"),
          stageDir: join(isolatedSource, ".ferryx-cli-bundle-darwin-arm64"),
          signingIdentity: macSigningIdentity,
          version: plan.appVersion,
          daemonEntitlements: existsSync(daemonEntitlementsSource) ? daemonEntitlementsSource : null,
          notaryProfile: hostConfig.notaryProfile ?? null,
          approveNotarization,
        });
      }
      // Signed with the Developer ID above, after its strip, like every standalone executable.
      // Its .tar.gz bundle ships the same x86_64 CLI alongside a signed Ferryx Daemon.app (no
      // FFmpeg) so Intel macOS SSH targets also keep a stable bundle-id TCC identity across upgrades.
      const intelCli = join(x86_64Rel, "ferryx-cli");
      if (existsSync(intelCli)) {
        execFileSync("cp", [intelCli, join(artifactsOutDir, "ferryx-cli-darwin-amd64")]);
        packageMacosCliBundle({
          cliPath: intelCli,
          ffmpegRuntimeDir: null,
          outArchivePath: join(artifactsOutDir, "ferryx-cli-darwin-amd64.tar.gz"),
          stageDir: join(isolatedSource, ".ferryx-cli-bundle-darwin-amd64"),
          signingIdentity: macSigningIdentity,
          version: plan.appVersion,
          daemonEntitlements: existsSync(daemonEntitlementsSource) ? daemonEntitlementsSource : null,
          notaryProfile: hostConfig.notaryProfile ?? null,
          approveNotarization,
        });
      }
      const arm64RdClient = join(aarch64Rel, "ferryx-rd-client");
      if (existsSync(arm64RdClient)) {
        const rdOut = join(artifactsOutDir, "ferryx-rd-client-darwin-arm64");
        execFileSync("cp", [arm64RdClient, rdOut]);
        if (approveNotarization && hostConfig.notaryProfile && macSigningIdentity !== "-") {
          const rdZip = join(workspaceDir, "ferryx-rd-client-notary.zip");
          execFileSync("rm", ["-f", rdZip], { stdio: "pipe" });
          execFileSync("ditto", ["-c", "-k", rdOut, rdZip], { stdio: "pipe" });
          submitForNotarization({ path: rdZip, notaryProfile: hostConfig.notaryProfile });
          execFileSync("rm", ["-f", rdZip], { stdio: "pipe" });
        }
      }
    } else {
      const scpCommand = process.env.FERRYX_SCP_COMMAND || "scp";
      // Bundle transfer and artifact retrieval can be silent for minutes on a
      // busy remote host. Keep the SSH transport alive rather than letting a
      // quiet build look like a dead connection.
      const sshArgs = [
        "-o", "BatchMode=yes",
        "-o", "ConnectTimeout=30",
        "-o", "ServerAliveInterval=15",
        "-o", "ServerAliveCountMax=6",
      ];
      const bundleTarget = hostConfig.platform === "win32"
        ? `${hostConfig.ssh}:${workspaceDir.replaceAll("\\", "/")}/`
        : `${hostConfig.ssh}:${workspaceDir}/`;

      if (hostConfig.platform === "linux") {
        await runHostScript(hostConfig, {
          posix: `set -eu\numask 077\nmkdir -p ${quoteSh(hostConfig.root)}\nmkdir ${quoteSh(workspaceDir)}\n`,
        }, { timeoutMs: 10000 });
      } else {
        await runHostScript(hostConfig, {
          powershell: `$ErrorActionPreference = 'Stop'\nif (-not (Test-Path ${quotePowerShell(hostConfig.root)})) { New-Item -ItemType Directory -Path ${quotePowerShell(hostConfig.root)} -Force | Out-Null }\nNew-Item -ItemType Directory -Path ${quotePowerShell(workspaceDir)} | Out-Null`,
        }, { timeoutMs: 10000 });
      }
      const relay = hostConfig.platform === "linux" && hostConfig.transport === "relay";
      if (relay) {
        for (const bundlePath of [sourceBundlePath, ghosttyBundlePath]) {
          await uploadRelayFile(hostConfig, bundlePath, `${workspaceDir}/${basename(bundlePath)}`, {
            timeoutMs: transferTimeoutMs,
          });
        }
      } else {
        await runProcess(scpCommand, [...sshArgs, sourceBundlePath, ghosttyBundlePath, bundleTarget], {
          timeoutMs: transferTimeoutMs,
        });
      }

      if (hostConfig.platform === "linux") {
        const script = createLinuxBuildScript({ workspaceDir, plan, hostConfig });
        const result = await runHostScript(
          hostConfig,
          { posix: script },
          { timeoutMs: buildTimeoutMs, logFile: buildLogPath },
        );
        toolchains = parseBuildResult(result.stdout);
        for (const name of ["Ferryx_amd64.AppImage", "Ferryx_amd64.deb", "ferryx-cli-linux-amd64", "ferryx-cli-linux-amd64.tar.gz", "ferryx-cli-linux-amd64-headless", "ferryx-cli-linux-arm64", "ferryx-rd-client-linux-amd64"]) {
          if (relay) {
            await downloadRelayFile(hostConfig, `${workspaceDir}/out/${name}`, join(artifactsOutDir, name), {
              timeoutMs: transferTimeoutMs,
            });
            continue;
          }
          await runProcess(scpCommand, [...sshArgs, `${hostConfig.ssh}:${workspaceDir}/out/${name}`, artifactsOutDir], {
            timeoutMs: transferTimeoutMs,
          });
        }
      } else {
        const signingKey = process.env.TAURI_SIGNING_PRIVATE_KEY;
        const signingPassword = process.env.TAURI_SIGNING_PRIVATE_KEY_PASSWORD;
        const secretDir = mkdtempSync(join(tmpdir(), "ferryx-release-secret-"));
        const secretPath = join(secretDir, "tauri-signing-secret.json");
        try {
          if (signingKey) {
            writeFileSync(secretPath, JSON.stringify({ key: signingKey, password: signingPassword ?? "" }), {
              mode: 0o600,
            });
            await runProcess(scpCommand, [...sshArgs, secretPath, `${bundleTarget}tauri-signing-secret.json`], {
              timeoutMs: stagingTimeoutMs,
            });
          }
          const script = createWindowsBuildScript({
            workspaceDir,
            plan,
            hostConfig,
            signingSecretFile: signingKey ? "tauri-signing-secret.json" : null,
          });
          const result = await runHostScript(
            hostConfig,
            { powershell: script },
            { timeoutMs: buildTimeoutMs, stagingTimeoutMs, logFile: buildLogPath },
          );
          toolchains = parseBuildResult(result.stdout);
          const names = ["Ferryx_x64.msix", "ferryx-rd-client-windows-amd64.zip", "ferryx-cli-windows-amd64.exe"];
          if (plan.channels.nsisMigration) names.push("Ferryx_x64-setup.exe");
          for (const name of names) {
            await runProcess(scpCommand, [...sshArgs, `${hostConfig.ssh}:${workspaceDir.replaceAll("\\", "/")}/out/${name}`, artifactsOutDir], {
              timeoutMs: transferTimeoutMs,
            });
          }
        } finally {
          rmSync(secretDir, { recursive: true, force: true });
        }
      }
    }
  }

  if (exitCode !== 0) {
    throw new Error(`Build on host '${hostName}' failed with exit code ${exitCode}`);
  }

  // Sign any updater artifacts that are missing signatures using the coordinator's local key
  for (const file of readdirSync(artifactsOutDir)) {
    if (file.endsWith(".sig")) continue;
    const kind = identifyKind(file, hostName);
    if (!kind) continue;
    const kindDef = KIND_DEFINITIONS[kind];
    if (!kindDef.isUpdater) continue;

    const sigFile = join(artifactsOutDir, `${file}.sig`);
    if (!existsSync(sigFile)) {
      await signUpdaterArtifact({
        artifactPath: join(artifactsOutDir, file),
        repoDir: config.repository,
      });
    }
  }

  // Scan and verify fresh artifacts staged in artifactsOutDir
  const artifacts = scanAndVerifyArtifacts(artifactsOutDir, hostName, plan);
  if (artifacts.length === 0) {
    throw new Error(`No valid build artifacts found in ${artifactsOutDir} for host '${hostName}'`);
  }
  const expectedKinds = requiredKinds(plan).filter((kind) => KIND_DEFINITIONS[kind].permittedHost === hostName);
  const actualKinds = artifacts.map((artifact) => artifact.kind).sort();
  if (actualKinds.join("\n") !== expectedKinds.sort().join("\n")) {
    throw new Error(`Host '${hostName}' produced [${actualKinds.join(", ")}], expected [${expectedKinds.join(", ")}]`);
  }
  for (const artifact of artifacts) {
    if (KIND_DEFINITIONS[artifact.kind].isUpdater && !artifact.signatureRelPath) {
      throw new Error(`Required signature missing for updater artifact '${artifact.name}'`);
    }
  }

  const receipt = createBuildReceipt({
    host: hostName,
    runId: plan.runId,
    commitSha: plan.commitSha,
    appVersion: plan.appVersion,
    exitCode: 0,
    artifacts,
    toolchains,
  });

  // Strict validation against release contract
  const validatedReceipt = parseReceipt(receipt, plan);

  writeFileSync(receiptPath, JSON.stringify(validatedReceipt, null, 2), { flag: "wx" });

  return validatedReceipt;
}
