import test from "node:test";
import assert from "node:assert/strict";
import { mkdtempSync, rmSync, writeFileSync, mkdirSync, existsSync, readFileSync, chmodSync, readdirSync, statSync, cpSync, symlinkSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { execFileSync, spawn, spawnSync } from "node:child_process";
import { createHash, generateKeyPairSync, randomBytes, sign } from "node:crypto";

import {
  probeMacbook,
  probeMacosBuildHost,
  probeOmaki,
  probeMahoWin,
  preflightAll,
  createGitBundles,
  createBuildReceipt,
  createLinuxBuildScript,
  createWindowsBuildScript,
  cargoTargetLockPosix,
  foreignBuildWaitPosix,
  foreignBuildWaitPowerShell,
  buildHost,
  resolveBuildTimeouts,
  DEFAULT_BUILD_TIMEOUT_MS,
  DEFAULT_TRANSFER_TIMEOUT_MS,
  DEFAULT_STAGING_TIMEOUT_MS,
  signUpdaterArtifact,
  submitForNotarization,
  recreateDmgFromApp,
  finalizeMacosBundle,
  machoEntitlements,
  BUN_ENTITLEMENTS,
  verifyMacosFfmpegBundle,
  packageMacosCliBundle,
  importMacosPrebuilt,
  requireMacosSigningIdentity,
  assertMacosArm64,
  assertMacosArch,
} from "./lib/release-platforms.mjs";
import { parseReceipt } from "./lib/release-contract.mjs";
import { quoteSh } from "./lib/release-hosts.mjs";
import { REQUIRED_FILES as FAP_REQUIRED_FILES } from "./fetch-fap.mjs";
import { writeRdClientArtifact } from "./fixtures/rd-client-artifact.mjs";
import { writeSshTargetCliArtifact } from "./fixtures/ssh-target-cli-artifact.mjs";

test("macOS architecture gate accepts only a thin arm64 Mach-O", () => {
  const inspect = (text) => () => text;
  assert.doesNotThrow(() => assertMacosArm64("app", inspect("Mach-O 64-bit executable arm64")));
  for (const description of ["Mach-O 64-bit executable x86_64", "Mach-O universal binary with 2 architectures arm64 x86_64", "ASCII text"]) {
    assert.throws(() => assertMacosArm64("app", inspect(description)), /must contain only arm64/);
  }
  assert.doesNotThrow(() => assertMacosArch("cli", "x86_64", inspect("Mach-O 64-bit executable x86_64")));
  for (const description of ["Mach-O 64-bit executable arm64", "Mach-O universal binary with 2 architectures arm64 x86_64", "ASCII text"]) {
    assert.throws(() => assertMacosArch("cli", "x86_64", inspect(description)), /must contain only x86_64/);
  }
});

test("release-platforms: exports required APIs", () => {
  assert.equal(typeof probeMacbook, "function");
  assert.equal(typeof probeOmaki, "function");
  assert.equal(typeof probeMahoWin, "function");
  assert.equal(typeof preflightAll, "function");
  assert.equal(typeof createGitBundles, "function");
  assert.equal(typeof createBuildReceipt, "function");
  assert.equal(typeof createLinuxBuildScript, "function");
  assert.equal(typeof createWindowsBuildScript, "function");
  assert.equal(typeof buildHost, "function");
  assert.equal(typeof submitForNotarization, "function");
  assert.equal(typeof recreateDmgFromApp, "function");
  assert.equal(typeof finalizeMacosBundle, "function");
});

test("buildHost: remote artifact transport uses keepalive options", async () => {
  const source = readFileSync(new URL("./lib/release-platforms.mjs", import.meta.url), "utf8");
  assert.match(source, /ConnectTimeout=30/);
  assert.match(source, /ServerAliveInterval=15/);
  assert.match(source, /ServerAliveCountMax=6/);
});

test("createWindowsBuildScript: reads signing secret from a remote file", () => {
  const script = createWindowsBuildScript({
    workspaceDir: "C:/Users/sook/ferryx-releases/test",
    plan: {
      tag: "v2026.09.20.7",
      msixVersion: "2026.920.7.0",
      channels: { nsisMigration: true },
    },
    hostConfig: { root: "C:/Users/sook/ferryx-releases" },
    signingSecretFile: "tauri-signing-secret.json",
  });
  assert.match(script, /ConvertFrom-Json/);
  assert.match(script, /Remove-Item -LiteralPath \$signingSecretFile/);
  assert.doesNotMatch(script, /TAURI_SIGNING_PRIVATE_KEY\s*=\s*['\"]/);
});

test("createWindowsBuildScript: without a root the signing secret goes first, then a target that exists", () => {
  const script = createWindowsBuildScript({
    workspaceDir: "C:/Users/sook/ferryx-releases/test",
    plan: { tag: "v2026.09.20.7", msixVersion: "2026.920.7.0", channels: { nsisMigration: true } },
    hostConfig: {},
    signingSecretFile: "tauri-signing-secret.json",
  });
  const finallyAt = script.indexOf("} finally {\n  if ($cargoTargetLock)");
  assert.ok(finallyAt > 0, "the build script ends in its cleanup block");
  const cleanup = script.slice(finallyAt);
  const secret = cleanup.indexOf("Remove-Item -LiteralPath $signingSecretFile");
  const env = cleanup.indexOf("Remove-Item Env:TAURI_SIGNING_PRIVATE_KEY_PASSWORD");
  const target = cleanup.indexOf("if ($cargoTarget) { Remove-Item -LiteralPath $cargoTarget -Recurse");
  assert.ok(secret > 0 && env > secret, "secret file and signing env are cleared");
  assert.ok(target > env, "the cargo target is removed only after the secrets, and only when it was set");
  assert.doesNotMatch(cleanup, /^\s*Remove-Item -LiteralPath \$cargoTarget/m);
});

test("probeMacbook: correctly inspects disk budget and detects insufficiency", async () => {
  const hostConfig = {
    platform: "darwin",
    ssh: null,
    root: "/Users/indo/ferryx-release-builds",
    minFreeBytes: 100 * 1024 * 1024 * 1024 * 1024, // 100 TB - impossible to satisfy
    signingIdentity: "Developer ID Application: Indo Yoon (5DUM8WPB4C)",
    notaryProfile: "FerryxNotary",
  };

  const result = await probeMacbook(hostConfig);
  assert.equal(result.host, "macbook");
  assert.equal(result.platform, "darwin");
  assert.equal(result.reachable, true);
  assert.equal(result.disk.ok, false);
  assert.ok(result.disk.availableBytes > 0);
  assert.ok(result.failures.some((f) => f.includes("disk")));
});

test("probeMacbook: passes disk check when budget is conservative", async () => {
  const hostConfig = {
    platform: "darwin",
    ssh: null,
    root: "/Users/indo/ferryx-release-builds",
    minFreeBytes: 1024 * 1024, // 1 MB
    signingIdentity: "Developer ID Application: Indo Yoon (5DUM8WPB4C)",
    notaryProfile: "FerryxNotary",
  };

  const result = await probeMacbook(hostConfig);
  assert.equal(result.host, "macbook");
  assert.equal(result.reachable, true);
  assert.equal(result.disk.ok, true);
  assert.ok(typeof result.signing.hasSigningIdentity === "boolean");
  assert.ok(typeof result.signing.hasNotaryProfile === "boolean");
  // Ensure no secret or credential is leaked in the signing result
  assert.equal(Object.keys(result.signing).length, 2);
});

const VOICE_FAILURE = /voice-processing/;

/** A build host behind a fake ssh that runs the probe here, on PATH stubs for the voice-build tools. */
function voiceHost(t, { meson = "1.9.1", ninja = "1.13.0", llvmTools = true, online = true } = {}) {
  const dir = mkdtempSync(join(tmpdir(), "ferryx-voice-probe-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const bin = join(dir, "bin");
  mkdirSync(bin);
  const objcopyDir = join(dir, "sysroot/lib/rustlib/host/bin");
  mkdirSync(objcopyDir, { recursive: true });
  if (llvmTools) writeFileSync(join(objcopyDir, "rust-objcopy"), "");
  const stub = (path, body) => writeFileSync(path, `#!/bin/sh\n${body}\n`, { mode: 0o755 });
  const tool = (version) => (version ? `echo ${version}` : "exit 127");
  stub(join(bin, "meson"), tool(meson));
  stub(join(bin, "ninja"), tool(ninja));
  stub(join(bin, "rustc"), `[ "$1" = --print ] && echo '${dir}/sysroot' || echo 'rustc 1.100.1 (fixture)'`);
  stub(join(bin, "curl"), `echo "$*" >> '${dir}/curl.log'\n${online ? "exit 0" : "exit 6"}`);
  const packageCache = join(dir, "packagecache");
  const cargoHome = join(dir, "cargo");
  mkdirSync(packageCache);
  stub(join(dir, "ssh"), `export MESON_PACKAGE_CACHE_DIR='${packageCache}' CARGO_HOME='${cargoHome}'\nexec bash -s`);
  return { dir, bin, packageCache, cargoHome, options: { sshCommand: join(dir, "ssh") } };
}

const macosBuildHost = (host) => ({ buildSsh: "mac-build", buildRoot: host.dir, minFreeBytes: 1, path: host.bin });
const linuxHost = (host) => ({ platform: "linux", ssh: "linux-build", root: host.dir, minFreeBytes: 1, path: host.bin });

test("preflight: a host with the WebRTC build tools and sources passes the voice-build check", async (t) => {
  const host = voiceHost(t);
  for (const result of [
    await probeMacosBuildHost(macosBuildHost(host), host.options),
    await probeOmaki(linuxHost(host), host.options),
  ]) {
    assert.deepEqual(result.voiceBuild, { meson: "1.9.1", ninja: "1.13.0", cp: true, llvmTools: true, unreachable: [], ok: true });
    assert.deepEqual(result.failures.filter((failure) => VOICE_FAILURE.test(failure)), []);
  }
});

test("preflight: names each WebRTC build prerequisite a host lacks", async (t) => {
  const host = voiceHost(t, { meson: "", ninja: "", llvmTools: false, online: false });
  for (const [where, result] of [
    ["macOS build host 'mac-build'", await probeMacosBuildHost(macosBuildHost(host), host.options)],
    ["omaki", await probeOmaki(linuxHost(host), host.options)],
  ]) {
    assert.equal(result.voiceBuild.ok, false);
    const failures = result.failures.filter((failure) => VOICE_FAILURE.test(failure));
    assert.ok(failures.some((failure) => failure.startsWith(`meson is missing on ${where}`)));
    assert.ok(failures.some((failure) => failure.startsWith(`ninja is missing on ${where}`)));
    assert.ok(failures.some((failure) => failure.startsWith(`llvm-tools is missing on ${where}`)));
    assert.deepEqual(result.voiceBuild.unreachable.map((url) => new URL(url).hostname).sort(), [
      "github.com",
      "github.com",
      "gitlab.freedesktop.org",
      "wrapdb.mesonbuild.com",
    ]);
    assert.equal(failures.length, 7, failures.join("\n"));
  }
});

test("preflight: requires meson 0.63 or newer", async (t) => {
  for (const [version, ok] of [["0.61.2", false], ["0.62.9", false], ["0.63.0", true], ["1.0.0", true]]) {
    const host = voiceHost(t, { meson: version });
    const result = await probeMacosBuildHost(macosBuildHost(host), host.options);
    assert.equal(result.voiceBuild.ok, ok, version);
    assert.equal(result.failures.some((failure) => failure.startsWith(`meson ${version} on `)), !ok, version);
  }
});

test("preflight: an offline host passes with the sources already in the cargo and meson caches", async (t) => {
  const host = voiceHost(t, { online: false });
  const cargoToml = readFileSync("crates/ferryx-rd/ferryx-rd-render/Cargo.toml", "utf8");
  const rev = /^webrtc-audio-processing = .*rev = "([0-9a-f]{7})/m.exec(cargoToml)[1];
  const submodule = join(
    host.cargoHome,
    "git/checkouts/webrtc-audio-processing-0123456789abcdef",
    rev,
    "webrtc-audio-processing-sys/webrtc-audio-processing",
  );
  mkdirSync(submodule, { recursive: true });
  writeFileSync(join(submodule, "meson.build"), "");
  writeFileSync(join(host.packageCache, "abseil-cpp-20240722.0.tar.gz"), "");
  writeFileSync(join(host.packageCache, "abseil-cpp_20240722.0-3_patch.zip"), "");
  const result = await probeMacosBuildHost(macosBuildHost(host), host.options);
  assert.equal(result.voiceBuild.ok, true, result.failures.join("\n"));
  assert.equal(existsSync(join(host.dir, "curl.log")), false, "nothing is requested when both caches are filled");
});

test("preflight: reports what the Windows host lacks for the WebRTC build", async (t) => {
  const dir = mkdtempSync(join(tmpdir(), "ferryx-voice-win-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const probe = {
    arch: "X64",
    freeBytes: 2048,
    systemFreeBytes: 2048,
    tools: { bun: "1.4.0", zig: "0.17.0", rust: "1.100.1", cargo: "1.100.1" },
    windows: { hasVswhere: true, hasLinker: true, hasMakeAppx: true },
  };
  const answer = (voice) => {
    writeFileSync(join(dir, "out"), ["---PROBE_START---", JSON.stringify(probe), "---PROBE_END---", ...voice, ""].join("\r\n"));
    writeFileSync(join(dir, "ssh"), `#!/bin/sh\ncat '${dir}/out'\n`, { mode: 0o755 });
    writeFileSync(join(dir, "scp"), "#!/bin/sh\nexit 0\n", { mode: 0o755 });
    return probeMahoWin(
      { platform: "win32", ssh: "win-build", root: "C:/releases", minFreeBytes: 1024 },
      { sshCommand: join(dir, "ssh"), scpCommand: join(dir, "scp") },
    );
  };
  const ready = await answer(["voice.cp=C:\\Git\\usr\\bin\\cp.exe", "voice.meson=1.9.1", "voice.ninja=1.12.0", "voice.objcopy=not-needed"]);
  assert.equal(ready.ok, true, ready.failures.join("\n"));
  const lacking = await answer(["voice.cp=", "voice.meson=", "voice.ninja=1.12.0", "voice.objcopy=not-needed", "voice.unreachable=https://wrapdb.mesonbuild.com/x"]);
  assert.equal(lacking.ok, false);
  assert.equal(lacking.failures.length, 3, lacking.failures.join("\n"));
  assert.match(lacking.failures[0], /^meson is missing on maho-win/);
  assert.match(lacking.failures[1], /^cp is missing on maho-win/);
  assert.match(lacking.failures[2], /^maho-win cannot download https:\/\/wrapdb\.mesonbuild\.com\/x/);
});

test("createGitBundles: produces valid standalone git bundles and sha256 digests", () => {
  const tmp = mkdtempSync(join(tmpdir(), "ferryx-bundle-test-"));
  try {
    const repoA = join(tmp, "repo-a");
    mkdirSync(repoA);
    execFileSync("git", ["init"], { cwd: repoA });
    execFileSync("git", ["config", "user.name", "Test"], { cwd: repoA });
    execFileSync("git", ["config", "user.email", "test@test.com"], { cwd: repoA });
    writeFileSync(join(repoA, "README.md"), "Hello");
    execFileSync("git", ["add", "README.md"], { cwd: repoA });
    execFileSync("git", ["commit", "-m", "Initial commit"], { cwd: repoA });
    const shaA = execFileSync("git", ["rev-parse", "HEAD"], { cwd: repoA, encoding: "utf8" }).trim();

    const repoB = join(tmp, "repo-b");
    mkdirSync(repoB);
    execFileSync("git", ["init"], { cwd: repoB });
    execFileSync("git", ["config", "user.name", "Test"], { cwd: repoB });
    execFileSync("git", ["config", "user.email", "test@test.com"], { cwd: repoB });
    writeFileSync(join(repoB, "ghostty.txt"), "GhosttyVT");
    execFileSync("git", ["add", "ghostty.txt"], { cwd: repoB });
    execFileSync("git", ["commit", "-m", "Ghostty pin"], { cwd: repoB });
    const shaB = execFileSync("git", ["rev-parse", "HEAD"], { cwd: repoB, encoding: "utf8" }).trim();

    const bundlesDir = join(tmp, "bundles");
    mkdirSync(bundlesDir);

    const bundleResult = createGitBundles({
      repoDir: repoA,
      ghosttyRepoDir: repoB,
      commitSha: shaA,
      ghosttyPin: shaB,
      outDir: bundlesDir,
    });

    assert.ok(existsSync(bundleResult.sourceBundlePath));
    assert.ok(existsSync(bundleResult.ghosttyBundlePath));
    assert.match(bundleResult.sourceBundleSha256, /^[0-9a-f]{64}$/);
    assert.match(bundleResult.ghosttyBundleSha256, /^[0-9a-f]{64}$/);

    // Verify bundle can be cloned in isolated directory
    const testClone = join(tmp, "clone-test");
    execFileSync("git", ["clone", bundleResult.sourceBundlePath, testClone]);
    const clonedSha = execFileSync("git", ["rev-parse", "HEAD"], { cwd: testClone, encoding: "utf8" }).trim();
    assert.equal(clonedSha, shaA);
  } finally {
    rmSync(tmp, { recursive: true, force: true });
  }
});

test("createGitBundles: concurrent invocations with platform-scoped outDirs do not collide on temp refs or locks", async () => {
  const tmp = mkdtempSync(join(tmpdir(), "ferryx-bundle-concurrency-test-"));
  try {
    const repoA = join(tmp, "repo-a");
    mkdirSync(repoA);
    execFileSync("git", ["init"], { cwd: repoA });
    execFileSync("git", ["config", "user.name", "Test"], { cwd: repoA });
    execFileSync("git", ["config", "user.email", "test@test.com"], { cwd: repoA });
    writeFileSync(join(repoA, "README.md"), "Hello");
    execFileSync("git", ["add", "README.md"], { cwd: repoA });
    execFileSync("git", ["commit", "-m", "Initial commit"], { cwd: repoA });
    const shaA = execFileSync("git", ["rev-parse", "HEAD"], { cwd: repoA, encoding: "utf8" }).trim();

    const repoB = join(tmp, "repo-b");
    mkdirSync(repoB);
    execFileSync("git", ["init"], { cwd: repoB });
    execFileSync("git", ["config", "user.name", "Test"], { cwd: repoB });
    execFileSync("git", ["config", "user.email", "test@test.com"], { cwd: repoB });
    writeFileSync(join(repoB, "ghostty.txt"), "GhosttyVT");
    execFileSync("git", ["add", "ghostty.txt"], { cwd: repoB });
    execFileSync("git", ["commit", "-m", "Ghostty pin"], { cwd: repoB });
    const shaB = execFileSync("git", ["rev-parse", "HEAD"], { cwd: repoB, encoding: "utf8" }).trim();

    const platforms = ["macbook", "omaki", "maho-win"];
    const libPath = resolve("scripts/lib/release-platforms.mjs");
    const workerScript = `
      import { createGitBundles } from ${JSON.stringify(libPath)};
      const [repoDir, ghosttyRepoDir, commitSha, ghosttyPin, outDir] = process.argv.slice(1);
      createGitBundles({ repoDir, ghosttyRepoDir, commitSha, ghosttyPin, outDir });
    `;

    const activeChildren = [];
    const workerPromises = platforms.map((platform) => {
      const outDir = join(tmp, "bundles", platform);
      return new Promise((resolveWorker, rejectWorker) => {
        const child = spawn(process.execPath, [
          "--input-type=module",
          "-e", workerScript,
          repoA, repoB, shaA, shaB, outDir,
        ], { stdio: ["ignore", "pipe", "pipe"] });

        activeChildren.push(child);

        let stderr = "";
        child.stderr.on("data", (chunk) => { stderr += chunk; });

        let timedOut = false;
        const timer = setTimeout(() => {
          timedOut = true;
          child.kill("SIGKILL");
        }, 30000);

        child.on("error", (err) => {
          clearTimeout(timer);
          rejectWorker(err);
        });

        child.on("exit", (code, signal) => {
          clearTimeout(timer);
          if (timedOut) {
            rejectWorker(new Error(`Worker for ${platform} timed out after 30000ms: ${stderr}`));
          } else if (code === 0) {
            resolveWorker({ platform, outDir });
          } else {
            rejectWorker(new Error(`Worker for ${platform} exited with code ${code} (${signal}): ${stderr}`));
          }
        });
      });
    });

    const results = await Promise.allSettled(workerPromises);
    const failures = results.filter((r) => r.status === "rejected");
    if (failures.length > 0) {
      for (const child of activeChildren) {
        try { child.kill("SIGKILL"); } catch {}
      }
      throw new Error(`Concurrent bundle creation failed: ${failures.map((f) => f.reason.message).join("; ")}`);
    }
    const finishedWorkers = results.map((r) => r.value);

    // Assert each platform bundle was created and independently clones matching commit and pin
    for (const { platform, outDir } of finishedWorkers) {
      const sourceBundle = join(outDir, "source.bundle");
      const ghosttyBundle = join(outDir, "ghostty.bundle");
      assert.ok(existsSync(sourceBundle));
      assert.ok(existsSync(ghosttyBundle));

      const cloneSource = join(tmp, `clone-source-${platform}`);
      execFileSync("git", ["clone", sourceBundle, cloneSource], { stdio: "pipe" });
      const clonedSourceSha = execFileSync("git", ["rev-parse", "HEAD"], { cwd: cloneSource, encoding: "utf8" }).trim();
      assert.equal(clonedSourceSha, shaA);

      const cloneGhostty = join(tmp, `clone-ghostty-${platform}`);
      execFileSync("git", ["clone", ghosttyBundle, cloneGhostty], { stdio: "pipe" });
      const clonedGhosttySha = execFileSync("git", ["rev-parse", "HEAD"], { cwd: cloneGhostty, encoding: "utf8" }).trim();
      assert.equal(clonedGhosttySha, shaB);
    }
  } finally {
    rmSync(tmp, { recursive: true, force: true });
  }
});

test("buildHost: reuses existing host-scoped bundles when present", async () => {
  const tmp = mkdtempSync(join(tmpdir(), "ferryx-buildhost-scoped-bundles-"));
  try {
    const runDir = join(tmp, "run");
    mkdirSync(runDir);
    mkdirSync(join(runDir, "artifacts"));
    mkdirSync(join(runDir, "artifacts", "linux"));
    mkdirSync(join(runDir, "receipts"));
    mkdirSync(join(runDir, "bundles"));
    const hostRoot = join(tmp, "host-root");
    mkdirSync(hostRoot);

    // Pre-create host-scoped bundles for macbook, leave shared bundles absent
    const macbookBundlesDir = join(runDir, "bundles", "macbook");
    mkdirSync(macbookBundlesDir, { recursive: true });
    writeFileSync(join(macbookBundlesDir, "source.bundle"), "HOST_SCOPED_SOURCE_BUNDLE");
    writeFileSync(join(macbookBundlesDir, "ghostty.bundle"), "HOST_SCOPED_GHOSTTY_BUNDLE");

    const plan = {
      schemaVersion: 1,
      runId: "rel-run-fixture-host-scoped",
      repo: "Indosaram/ferryx",
      commitSha: "5d5499806a1b207849778f488b4e3e7b821a751b",
      tag: "v2026.09.08.1",
      appVersion: "2026.908.1",
      msixVersion: "2026.908.1.0",
      channels: { store: true, nsisMigration: false },
      requiredTargets: ["darwin-aarch64", "linux-x86_64"],
      toolchains: { node: ">=22.0.0", bun: ">=1.4.0", zig: "0.17.0" },
      sourceDateEpoch: 1788868800,
      createdAt: "2026-09-08T12:00:00.000Z",
    };
    writeFileSync(join(runDir, "plan.json"), JSON.stringify(plan));

    const config = {
      schemaVersion: 1,
      repository: "/Users/indo/code/project/orca-lite",
      ghosttyRepository: "/Users/indo/code/project/orca-lite/src-tauri/vendor/ghostty",
      repo: "Indosaram/ferryx",
      hosts: {
        macbook: {
          platform: "darwin",
          ssh: null,
          root: hostRoot,
          minFreeBytes: 1024,
        },
      },
    };

    let observedHost = null;
    const mockRunner = async ({ hostName, workspaceDir, artifactsOutDir }) => {
      observedHost = hostName;
      const dummyApp = join(artifactsOutDir, "Ferryx.app.tar.gz");
      const dummySig = join(artifactsOutDir, "Ferryx.app.tar.gz.sig");
      const dummyDmg = join(artifactsOutDir, "Ferryx_aarch64.dmg");
      writeFileSync(dummyApp, "MOCK_APP_CONTENT");
      writeFileSync(dummySig, "untrusted comment: mock sig\nMOCK_SIGNATURE\n");
      writeFileSync(dummyDmg, "MOCK_DMG_CONTENT");
      writeFileSync(join(artifactsOutDir, "ferryx-cli-darwin-arm64"), "MOCK_CLI_CONTENT");
      writeFileSync(join(artifactsOutDir, "ferryx-cli-darwin-arm64.tar.gz"), "MOCK_CLI_BUNDLE_CONTENT");
      writeFileSync(join(artifactsOutDir, "ferryx-cli-darwin-amd64.tar.gz"), "MOCK_INTEL_CLI_BUNDLE_CONTENT");
      writeRdClientArtifact(artifactsOutDir, "darwin");
      writeSshTargetCliArtifact(artifactsOutDir, "darwin");
      return {
        exitCode: 0,
        toolchains: { node: "22.22.3", bun: "1.4.0", zig: "0.17.0", rust: "1.92.0" },
      };
    };

    const receipt = await buildHost({
      hostName: "macbook",
      config,
      runDir,
      runner: mockRunner,
    });

    assert.equal(receipt.host, "macbook");
    assert.equal(observedHost, "macbook");
    // Verify shared bundles were never created, existing host-scoped bundles were reused
    assert.ok(!existsSync(join(runDir, "bundles", "source.bundle")));
    assert.ok(existsSync(join(macbookBundlesDir, "source.bundle")));
  } finally {
    rmSync(tmp, { recursive: true, force: true });
  }
});

test("buildHost: creates host-scoped bundles into platform subdirectory when shared bundles are absent", async () => {
  const tmp = mkdtempSync(join(tmpdir(), "ferryx-buildhost-create-scoped-"));
  try {
    const repoA = join(tmp, "source-repo");
    mkdirSync(repoA);
    execFileSync("git", ["init"], { cwd: repoA });
    execFileSync("git", ["config", "user.name", "Test"], { cwd: repoA });
    execFileSync("git", ["config", "user.email", "test@test.com"], { cwd: repoA });
    mkdirSync(join(repoA, "src-tauri", "native_terminal"), { recursive: true });

    const repoB = join(tmp, "ghostty-repo");
    mkdirSync(repoB);
    execFileSync("git", ["init"], { cwd: repoB });
    execFileSync("git", ["config", "user.name", "Test"], { cwd: repoB });
    execFileSync("git", ["config", "user.email", "test@test.com"], { cwd: repoB });
    writeFileSync(join(repoB, "ghostty.txt"), "GhosttyVT");
    execFileSync("git", ["add", "ghostty.txt"], { cwd: repoB });
    execFileSync("git", ["commit", "-m", "ghostty"], { cwd: repoB });
    const ghosttySha = execFileSync("git", ["rev-parse", "HEAD"], { cwd: repoB, encoding: "utf8" }).trim();

    writeFileSync(
      join(repoA, "src-tauri", "native_terminal", "build_ghostty.rs"),
      `pub const EXPECTED_GHOSTTY_SHA: &str = "${ghosttySha}";\n`,
    );
    execFileSync("git", ["add", "."], { cwd: repoA });
    execFileSync("git", ["commit", "-m", "init source"], { cwd: repoA });
    const sourceSha = execFileSync("git", ["rev-parse", "HEAD"], { cwd: repoA, encoding: "utf8" }).trim();

    const runDir = join(tmp, "run");
    mkdirSync(runDir);
    mkdirSync(join(runDir, "artifacts"));
    mkdirSync(join(runDir, "artifacts", "darwin"));
    mkdirSync(join(runDir, "receipts"));
    mkdirSync(join(runDir, "bundles"));
    const hostRoot = join(tmp, "host-root");
    mkdirSync(hostRoot);

    const plan = {
      schemaVersion: 1,
      runId: "rel-run-create-scoped-1",
      repo: "Indosaram/ferryx",
      commitSha: sourceSha,
      tag: "v2026.09.08.1",
      appVersion: "2026.908.1",
      msixVersion: "2026.908.1.0",
      channels: { store: true, nsisMigration: false },
      requiredTargets: ["darwin-aarch64", "linux-x86_64"],
      toolchains: { node: ">=22.0.0", bun: ">=1.4.0", zig: "0.17.0" },
      sourceDateEpoch: 1788868800,
      createdAt: "2026-09-08T12:00:00.000Z",
    };
    writeFileSync(join(runDir, "plan.json"), JSON.stringify(plan));

    const config = {
      schemaVersion: 1,
      repository: repoA,
      ghosttyRepository: repoB,
      repo: "Indosaram/ferryx",
      hosts: {
        macbook: {
          platform: "darwin",
          ssh: null,
          root: hostRoot,
          minFreeBytes: 1024,
        },
      },
    };

    let observedHost = null;
    const mockRunner = async ({ hostName, workspaceDir, artifactsOutDir }) => {
      observedHost = hostName;
      const dummyApp = join(artifactsOutDir, "Ferryx.app.tar.gz");
      const dummySig = join(artifactsOutDir, "Ferryx.app.tar.gz.sig");
      const dummyDmg = join(artifactsOutDir, "Ferryx_aarch64.dmg");
      writeFileSync(dummyApp, "MOCK_APP_CONTENT");
      writeFileSync(dummySig, "untrusted comment: mock sig\nMOCK_SIGNATURE\n");
      writeFileSync(dummyDmg, "MOCK_DMG_CONTENT");
      writeFileSync(join(artifactsOutDir, "ferryx-cli-darwin-arm64"), "MOCK_CLI_CONTENT");
      writeFileSync(join(artifactsOutDir, "ferryx-cli-darwin-arm64.tar.gz"), "MOCK_CLI_BUNDLE_CONTENT");
      writeFileSync(join(artifactsOutDir, "ferryx-cli-darwin-amd64.tar.gz"), "MOCK_INTEL_CLI_BUNDLE_CONTENT");
      writeRdClientArtifact(artifactsOutDir, "darwin");
      writeSshTargetCliArtifact(artifactsOutDir, "darwin");
      return {
        exitCode: 0,
        toolchains: { node: "22.22.3", bun: "1.4.0", zig: "0.17.0", rust: "1.92.0" },
      };
    };

    const receipt = await buildHost({
      hostName: "macbook",
      config,
      runDir,
      runner: mockRunner,
    });

    assert.equal(receipt.host, "macbook");
    assert.equal(observedHost, "macbook");

    // Verify host-scoped bundle was created and shared bundle was NOT written
    const hostSourceBundle = join(runDir, "bundles", "macbook", "source.bundle");
    const hostGhosttyBundle = join(runDir, "bundles", "macbook", "ghostty.bundle");
    assert.ok(existsSync(hostSourceBundle), "host-scoped source.bundle should be created");
    assert.ok(existsSync(hostGhosttyBundle), "host-scoped ghostty.bundle should be created");
    assert.ok(!existsSync(join(runDir, "bundles", "source.bundle")), "shared source.bundle should not be created");

    // Verify created bundle is valid and matches commitSha
    const testClone = join(tmp, "verify-clone");
    execFileSync("git", ["clone", hostSourceBundle, testClone], { stdio: "pipe" });
    const clonedSha = execFileSync("git", ["rev-parse", "HEAD"], { cwd: testClone, encoding: "utf8" }).trim();
    assert.equal(clonedSha, sourceSha);
  } finally {
    rmSync(tmp, { recursive: true, force: true });
  }
});

test("createBuildReceipt: creates valid receipt conforming to release contract", () => {
  const plan = {
    schemaVersion: 1,
    runId: "rel-2026.09.08-1",
    repo: "Indosaram/ferryx",
    commitSha: "5d5499806a1b207849778f488b4e3e7b821a751b",
    tag: "v2026.09.08.1",
    appVersion: "2026.908.1",
    msixVersion: "2026.908.1.0",
    channels: { store: true, nsisMigration: false },
    requiredTargets: ["darwin-aarch64", "linux-x86_64"],
    toolchains: { node: ">=22.0.0", bun: ">=1.4.0", zig: "0.17.0" },
    sourceDateEpoch: 1788868800,
    createdAt: "2026-09-08T12:00:00.000Z",
  };

  const receipt = createBuildReceipt({
    host: "macbook",
    runId: plan.runId,
    commitSha: plan.commitSha,
    appVersion: plan.appVersion,
    exitCode: 0,
    artifacts: [
      {
        kind: "macos-updater",
        name: "Ferryx.app.tar.gz",
        relPath: "darwin/Ferryx.app.tar.gz",
        bytes: 12345,
        sha256: "a".repeat(64),
        signatureRelPath: "darwin/Ferryx.app.tar.gz.sig",
        targets: ["darwin-aarch64"],
      },
      {
        kind: "dmg",
        name: "Ferryx_2026.908.1_aarch64.dmg",
        relPath: "darwin/Ferryx_2026.908.1_aarch64.dmg",
        bytes: 23456,
        sha256: "b".repeat(64),
        signatureRelPath: null,
        targets: [],
      },
    ],
    toolchains: {
      node: "22.22.3",
      bun: "1.4.0",
      zig: "0.17.0",
      rust: "1.92.0",
      tauri: "2.10.1",
    },
  });

  const parsed = parseReceipt(receipt, plan);
  assert.equal(parsed.host, "macbook");
  assert.equal(parsed.runId, plan.runId);
  assert.equal(parsed.artifacts.length, 2);
  assert.equal(parsed.toolchains.bun, "1.4.0");
});

test("remote builders: generated scripts enforce exact isolated build and artifact contracts", () => {
  const plan = {
    commitSha: "5d5499806a1b207849778f488b4e3e7b821a751b",
    tag: "v2026.09.08.1", msixVersion: "2026.908.1.0", sourceDateEpoch: 1788868800,
    channels: { nsisMigration: true },
  };
  const linux = createLinuxBuildScript({
    workspaceDir: "/tmp/release with quote'", plan,
    hostConfig: { path: "/opt/zig bin" },
  });
  assert.match(linux, /git bundle verify/);
  assert.match(linux, /checkout --detach/);
  assert.match(linux, /--frozen-lockfile/);
  assert.match(linux, /appimage,deb/);
  assert.match(linux, /cp .*Ferryx_amd64\.AppImage/);
  assert.doesNotMatch(linux, /AppImage\.tar\.gz/);
  assert.doesNotMatch(linux, /signer sign/);
  assert.doesNotMatch(linux, /signer --help/);
  assert.match(linux, /test -s/);

  const windows = createWindowsBuildScript({
    workspaceDir: "C:/release root/run", plan,
    hostConfig: { path: "C:/zig bin" },
  });
  assert.match(windows, /git bundle verify/);
  assert.match(windows, /--frozen-lockfile/);
  assert.match(windows, /build-msix\.ps1/);
  assert.match(windows, /-ExePath/);
  assert.match(windows, /-SkipSigning/);
  assert.match(windows, /--bundles nsis/);
  assert.match(windows, /--bundles nsis -c \$nsisConfigPath; if \(\$LASTEXITCODE -ne 0\) \{ exit \$LASTEXITCODE \}/);
  assert.doesNotMatch(windows, /signer sign/);
  assert.doesNotMatch(windows, /signer --help/);
  // Linux packages ship without the supervisor runtime (hub setup installs it on demand). Windows
  // packages bundle the verified mhc + bun, since the Microsoft Store forbids downloading
  // executables: fetched before the build, merged into the NSIS overlay and staged into the MSIX.
  assert.doesNotMatch(linux, /fetch-mhc/);
  assert.doesNotMatch(linux, /tauri\.offline-mhc\.conf\.json/);
  assert.match(windows, /bun \(Join-Path \$sourceDir 'scripts\/fetch-mhc\.mjs'\) --target x86_64-pc-windows-msvc --prune; if \(\$LASTEXITCODE -ne 0\) \{ exit \$LASTEXITCODE \}/);
  assert.ok(windows.indexOf("fetch-mhc.mjs") < windows.indexOf("bun tauri build"), "windows fetch precedes the build");
  assert.match(windows, /\$nsisConfig\.bundle\.resources \| Add-Member -NotePropertyName 'resources\/mhc\/payload' -NotePropertyValue 'mhc' -Force/);
  assert.match(windows, /build-msix\.ps1'\) -ExePath .* -BundleMhc\n/);
  // Windows SSH targets get a plain ferryx-cli .exe (cli-full, without remote-desktop), built
  // after the packages so no tauri build replaces it before it is copied out.
  assert.match(windows, /cargo build --manifest-path \(Join-Path \$sourceDir 'src-tauri\/Cargo\.toml'\) --release --no-default-features --features cli-full --bin ferryx-cli; if \(\$LASTEXITCODE -ne 0\)/);
  assert.ok(windows.indexOf("--bundles nsis") < windows.indexOf("--no-default-features --features cli-full --bin ferryx-cli"), "the CLI builds after the NSIS bundle");
  assert.match(windows, /\$cliOut = Join-Path \$outDir 'ferryx-cli-windows-amd64\.exe'/);
});

test("buildHost: fails closed when a custom runner returns no result", async () => {
  const tmp = mkdtempSync(join(tmpdir(), "ferryx-buildhost-runner-result-"));
  try {
    const runDir = join(tmp, "run");
    const hostRoot = join(tmp, "host-root");
    mkdirSync(join(runDir, "bundles"), { recursive: true });
    mkdirSync(hostRoot);
    writeFileSync(join(runDir, "bundles", "source.bundle"), "fixture");
    writeFileSync(join(runDir, "bundles", "ghostty.bundle"), "fixture");
    writeFileSync(join(runDir, "plan.json"), JSON.stringify({
      schemaVersion: 1, runId: "rel-run-result-1", repo: "Indosaram/ferryx",
      commitSha: "5d5499806a1b207849778f488b4e3e7b821a751b", tag: "v2026.09.08.1",
      appVersion: "2026.908.1", msixVersion: "2026.908.1.0",
      channels: { store: true, nsisMigration: false },
      requiredTargets: ["darwin-aarch64", "linux-x86_64"],
      toolchains: { node: ">=22.0.0", bun: ">=1.4.0", zig: "0.17.0" },
      sourceDateEpoch: 1788868800, createdAt: "2026-09-08T12:00:00.000Z",
    }));
    const config = { repository: tmp, ghosttyRepository: tmp, hosts: {
      macbook: { platform: "darwin", ssh: null, root: hostRoot, minFreeBytes: 1 },
    }};

    await assert.rejects(
      () => buildHost({ hostName: "macbook", config, runDir, runner: async () => undefined }),
      /runner returned no result/i,
    );
  } finally {
    rmSync(tmp, { recursive: true, force: true });
  }
});

test("buildHost: rejects unknown host or missing run directory", async () => {
  const config = {
    schemaVersion: 1,
    repository: "/Users/indo/code/project/orca-lite",
    ghosttyRepository: "/Users/indo/code/project/orca-lite/src-tauri/vendor/ghostty",
    repo: "Indosaram/ferryx",
    hosts: {
      macbook: {
        platform: "darwin",
        ssh: null,
        root: "/Users/indo/ferryx-release-builds",
        minFreeBytes: 1024,
      },
    },
  };

  await assert.rejects(
    () => buildHost({ hostName: "invalid-host", config, runDir: "/tmp/nonexistent" }),
    /Unknown host: 'invalid-host'/,
  );
});

test("buildHost: fails closed if workspace already exists on host", async () => {
  const tmp = mkdtempSync(join(tmpdir(), "ferryx-buildhost-clobber-"));
  try {
    const runDir = join(tmp, "run");
    mkdirSync(runDir);
    const hostRoot = join(tmp, "host-root");
    mkdirSync(hostRoot);

    const plan = {
      schemaVersion: 1,
      runId: "rel-run-clobber-1",
      repo: "Indosaram/ferryx",
      commitSha: "5d5499806a1b207849778f488b4e3e7b821a751b",
      tag: "v2026.09.08.1",
      appVersion: "2026.908.1",
      msixVersion: "2026.908.1.0",
      channels: { store: true, nsisMigration: false },
      requiredTargets: ["darwin-aarch64", "linux-x86_64"],
      toolchains: { node: ">=22.0.0", bun: ">=1.4.0", zig: "0.17.0" },
      sourceDateEpoch: 1788868800,
      createdAt: "2026-09-08T12:00:00.000Z",
    };
    writeFileSync(join(runDir, "plan.json"), JSON.stringify(plan));

    // Pre-create the workspace to trigger collision / clobber error
    mkdirSync(join(hostRoot, plan.runId));

    const config = {
      schemaVersion: 1,
      repository: "/Users/indo/code/project/orca-lite",
      ghosttyRepository: "/Users/indo/code/project/orca-lite/src-tauri/vendor/ghostty",
      repo: "Indosaram/ferryx",
      hosts: {
        macbook: {
          platform: "darwin",
          ssh: null,
          root: hostRoot,
          minFreeBytes: 1024,
        },
      },
    };

    await assert.rejects(
      () => buildHost({ hostName: "macbook", config, runDir }),
      /Host workspace already exists: refusing to overwrite/,
    );
  } finally {
    rmSync(tmp, { recursive: true, force: true });
  }
});

test("buildHost: executes builder fixture, stages artifacts, and writes valid receipt", async () => {
  const tmp = mkdtempSync(join(tmpdir(), "ferryx-buildhost-fixture-"));
  try {
    const runDir = join(tmp, "run");
    mkdirSync(runDir);
    mkdirSync(join(runDir, "artifacts"));
    mkdirSync(join(runDir, "artifacts", "darwin"));
    mkdirSync(join(runDir, "receipts"));
    mkdirSync(join(runDir, "bundles"));
    const hostRoot = join(tmp, "host-root");
    mkdirSync(hostRoot);

    // Provide pre-created fixture bundles so unit test doesn't re-bundle whole gigabyte repos
    writeFileSync(join(runDir, "bundles", "source.bundle"), "FIXTURE_SOURCE_BUNDLE");
    writeFileSync(join(runDir, "bundles", "ghostty.bundle"), "FIXTURE_GHOSTTY_BUNDLE");

    const plan = {
      schemaVersion: 1,
      runId: "rel-run-fixture-1",
      repo: "Indosaram/ferryx",
      commitSha: "5d5499806a1b207849778f488b4e3e7b821a751b",
      tag: "v2026.09.08.1",
      appVersion: "2026.908.1",
      msixVersion: "2026.908.1.0",
      channels: { store: true, nsisMigration: false },
      requiredTargets: ["darwin-aarch64", "linux-x86_64"],
      toolchains: { node: ">=22.0.0", bun: ">=1.4.0", zig: "0.17.0" },
      sourceDateEpoch: 1788868800,
      createdAt: "2026-09-08T12:00:00.000Z",
    };
    writeFileSync(join(runDir, "plan.json"), JSON.stringify(plan));

    const config = {
      schemaVersion: 1,
      repository: "/Users/indo/code/project/orca-lite",
      ghosttyRepository: "/Users/indo/code/project/orca-lite/src-tauri/vendor/ghostty",
      repo: "Indosaram/ferryx",
      hosts: {
        macbook: {
          platform: "darwin",
          ssh: null,
          root: hostRoot,
          minFreeBytes: 1024,
        },
      },
    };

    // Custom runner fixture simulating isolated platform build
    const mockRunner = async ({ hostName, workspaceDir, artifactsOutDir }) => {
      assert.equal(hostName, "macbook");
      assert.ok(existsSync(workspaceDir));
      // Simulate build artifact output
      const dummyApp = join(artifactsOutDir, "Ferryx.app.tar.gz");
      const dummySig = join(artifactsOutDir, "Ferryx.app.tar.gz.sig");
      const dummyDmg = join(artifactsOutDir, "Ferryx_aarch64.dmg");
      writeFileSync(dummyApp, "MOCK_APP_CONTENT");
      writeFileSync(dummySig, "untrusted comment: mock sig\nMOCK_SIGNATURE\n");
      writeFileSync(dummyDmg, "MOCK_DMG_CONTENT");
      writeFileSync(join(artifactsOutDir, "ferryx-cli-darwin-arm64"), "MOCK_CLI_CONTENT");
      writeFileSync(join(artifactsOutDir, "ferryx-cli-darwin-arm64.tar.gz"), "MOCK_CLI_BUNDLE_CONTENT");
      writeFileSync(join(artifactsOutDir, "ferryx-cli-darwin-amd64.tar.gz"), "MOCK_INTEL_CLI_BUNDLE_CONTENT");
      writeRdClientArtifact(artifactsOutDir, "darwin");
      writeSshTargetCliArtifact(artifactsOutDir, "darwin");

      return {
        exitCode: 0,
        toolchains: {
          node: "22.22.3",
          bun: "1.4.0",
          zig: "0.17.0",
          rust: "1.92.0",
          tauri: "2.10.1",
        },
      };
    };

    const receipt = await buildHost({
      hostName: "macbook",
      config,
      runDir,
      runner: mockRunner,
    });

    assert.equal(receipt.host, "macbook");
    assert.equal(receipt.exitCode, 0);
    assert.deepEqual(receipt.artifacts.map(({ kind }) => kind).sort(), ["cli-bundle-darwin-amd64", "cli-bundle-darwin-arm64", "cli-darwin-amd64", "cli-darwin-arm64", "dmg", "macos-updater", "rd-client-darwin-arm64"]);

    const receiptPath = join(runDir, "receipts", "build-receipt-macbook.json");
    assert.ok(existsSync(receiptPath));
    const savedReceipt = JSON.parse(readFileSync(receiptPath, "utf8"));
    const validated = parseReceipt(savedReceipt, plan);
    assert.equal(validated.runId, plan.runId);
  } finally {
    rmSync(tmp, { recursive: true, force: true });
  }
});

test("remote builders: wait for foreign cargo/rustc first, keep the host's rustc wrapper and the persistent cargo target", () => {
  const plan = {
    commitSha: "5d5499806a1b207849778f488b4e3e7b821a751b",
    tag: "v2026.09.08.1", msixVersion: "2026.908.1.0", sourceDateEpoch: 1788868800,
    channels: { nsisMigration: false },
  };
  const linux = createLinuxBuildScript({
    workspaceDir: "/srv/rel/rel-1", plan, hostConfig: { root: "/srv/rel", transport: "relay" }, env: {},
  });
  assert.match(linux, /^export CARGO_TARGET_DIR='\/srv\/rel\/cargo-target'$/m);
  assert.doesNotMatch(linux, /\$workspace\/cargo-target/);
  assert.doesNotMatch(linux, /rm -rf "\$CARGO_TARGET_DIR"\s*$/m, "the persistent target is never removed");
  assert.doesNotMatch(linux, /RUSTC_WRAPPER/, "the host's sccache wrapper stays in effect");
  assert.match(linux, /^foreign_wait_cap=3600$/m);
  assert.ok(linux.indexOf("ferryx_foreign_builds") < linux.indexOf("build-ffmpeg-lgpl.sh"), "the wait precedes every compile");
  assert.ok(linux.indexOf("ferryx_foreign_builds") < linux.indexOf("bun tauri build"));
  // The host-wide target lock is taken before the wait and every compile, and held to the end.
  const linuxLock = linux.indexOf("ferryx_lock_cargo_target '/srv/rel/cargo-target.lock' 3600\n");
  assert.ok(linuxLock > 0 && linuxLock < linux.indexOf("ferryx_foreign_builds"));
  assert.match(linux, /^trap ferryx_unlock_cargo_target EXIT$/m);

  const windows = createWindowsBuildScript({
    workspaceDir: "C:/rel/rel-1", plan, hostConfig: { root: "C:/rel" }, env: { FERRYX_RELEASE_FOREIGN_BUILD_WAIT_MINUTES: "5" },
  });
  assert.match(windows, /^\$foreignWaitCap = 300$/m);
  assert.match(windows, /^  \$foreignBuilds = Get-FerryxForeignBuilds$/m);
  assert.match(windows, /Get-CimInstance -ClassName Win32_Process/);
  assert.match(windows, /^\$cargoTargetLockPath = Join-Path 'C:\/rel' 'cargo-target\.lock'$/m);
  // A short target on the system drive keeps the bundled WebRTC sources under MAX_PATH for cl.exe.
  assert.match(windows, /^\$cargoTarget = Join-Path \$env:SystemDrive 'fxt\\[0-9a-f]{8}'$/m);
  assert.doesNotMatch(windows, /Remove-Item -LiteralPath \$cargoTarget/, "the per-root target persists");
  assert.match(windows, /^\$cargoTargetLockCap = 300$/m);
  assert.ok(windows.indexOf("$cargoTargetLockPath") < windows.indexOf("Get-FerryxForeignBuilds"));
  assert.match(windows, /if \(\$cargoTargetLock\) \{ \$cargoTargetLock\.Dispose\(\) \}/);
  assert.doesNotMatch(windows, /Write-Output "release-build:/, "wait logs go to stderr, not the result stream");
  assert.ok(windows.indexOf("Get-FerryxForeignBuilds") < windows.indexOf("build-ffmpeg-lgpl.sh"));
  assert.ok(windows.indexOf("Get-FerryxForeignBuilds") < windows.indexOf("bun tauri build"));
  assert.doesNotMatch(windows, /RUSTC_WRAPPER/);

  const off = { FERRYX_RELEASE_FOREIGN_BUILD_WAIT_MINUTES: "0" };
  assert.doesNotMatch(createLinuxBuildScript({ workspaceDir: "/srv/rel/rel-1", plan, hostConfig: { root: "/srv/rel" }, env: off }), /ferryx_foreign_builds/);
  assert.doesNotMatch(createWindowsBuildScript({ workspaceDir: "C:/rel/rel-1", plan, hostConfig: { root: "C:/rel" }, env: off }), /Get-FerryxForeignBuilds/);
  assert.throws(
    () => createLinuxBuildScript({ workspaceDir: "/srv/rel/rel-1", plan, hostConfig: {}, env: { FERRYX_RELEASE_FOREIGN_BUILD_WAIT_MINUTES: "soon" } }),
    /FERRYX_RELEASE_FOREIGN_BUILD_WAIT_MINUTES must be a non-negative number/,
  );
});

test("cargoTargetLockPosix: one release holds the target at a time and a dead owner's lock is reclaimed", { skip: process.platform === "win32" }, () => {
  const tmp = mkdtempSync(join(tmpdir(), "ferryx-test-target-lock-"));
  try {
    const lock = join(tmp, "cargo-target.lock");
    // A zero cap: a held lock fails at once, so no case here waits on a clock.
    const run = () =>
      spawnSync("bash", ["-c", `set -euo pipefail\n${cargoTargetLockPosix({ lockPath: quoteSh(lock), capSeconds: 0 })}echo "HELD $(cat ${quoteSh(lock)}/pid)"`], {
        encoding: "utf8",
      });

    const free = run();
    assert.equal(free.status, 0, free.stderr);
    assert.match(free.stdout, /^HELD \d+\n$/);
    assert.equal(existsSync(lock), false, "the EXIT trap releases the lock");

    // A live owner (this test process) keeps it, and the waiter refuses to share.
    mkdirSync(lock);
    writeFileSync(join(lock, "pid"), `${process.pid}\n`);
    const held = run();
    assert.notEqual(held.status, 0);
    assert.equal(held.stdout, "");
    assert.match(held.stderr, /refusing to share its cargo target/);
    assert.equal(readFileSync(join(lock, "pid"), "utf8"), `${process.pid}\n`, "another release's lock is left alone");

    // A lock that names no owner yet is one being taken right now: held, not stale.
    rmSync(join(lock, "pid"));
    const fresh = run();
    assert.notEqual(fresh.status, 0);
    assert.ok(existsSync(lock));

    // An owner that has exited is gone: its lock is reclaimed.
    const dead = spawnSync("true");
    writeFileSync(join(lock, "pid"), `${dead.pid}\n`);
    const reclaimed = run();
    assert.equal(reclaimed.status, 0, reclaimed.stderr);
    assert.match(reclaimed.stderr, /reclaimed .* from an owner that is gone/);
    assert.equal(existsSync(lock), false);
    assert.equal(existsSync(`${lock}.reclaim`), false);
  } finally {
    rmSync(tmp, { recursive: true, force: true });
  }
});

test("foreignBuildWaitPosix: waits only for foreign cargo/rustc that it or a child keeps on CPU, skips its own group and stopped, zombie or idle ones, and stops at the cap", { skip: process.platform === "win32" }, () => {
  const tmp = mkdtempSync(join(tmpdir(), "ferryx-test-foreign-wait-"));
  try {
    // `ps -o pgid= -p <pid>` answers this script's group. Each poll takes two `ps -A` samples
    // (pid ppid pgid state time comm); a process whose time grows between them used CPU. Always
    // listed: a busy own cargo (group 4242), a stopped cargo and a zombie rustc whose times grow,
    // an idle cargo, and an idle cargo 700. For the first FOREIGN_POLLS polls also: a busy
    // foreign rustc, a busy sccache server (not a compiler) and a busy linker under cargo 700.
    // Times use both formats: macOS [[h:]m]m:ss.cc and Linux [dd-]hh:mm:ss.
    writeFileSync(
      join(tmp, "ps"),
      `#!/usr/bin/env bash
if [ "$1" = "-o" ] && [ "$2" = "pgid=" ]; then echo " 4242"; exit 0; fi
n=$(cat "$POLLS" 2>/dev/null || echo 0)
echo $((n + 1)) > "$POLLS"
echo "  100     1  4242 R+     0:$n.00 /home/b/.cargo/bin/cargo"
if [ $((n / 2)) -lt "$FOREIGN_POLLS" ]; then
  echo "  200   210   999 R    00:00:$n /opt/rust/bin/rustc"
  echo "  300     1   999 R      0:$n.00 sccache"
  echo "  710   700   780 R  1-00:00:$n ld"
fi
echo "  400     1   777 T      0:$n.00 cargo"
echo "  500     1   778 S     12:00.00 cargo"
echo "  600     1   779 Z      0:$n.50 rustc"
echo "  700     1   780 Ss   1:05:00.00 /usr/bin/cargo"
`,
    );
    chmodSync(join(tmp, "ps"), 0o755);
    const run = (foreignPolls, options) => {
      rmSync(join(tmp, "polls"), { force: true });
      // No proc root: this exercises the `ps` sample on every host, Linux included.
      const script = foreignBuildWaitPosix({ procRoot: join(tmp, "no-proc"), ...options });
      return spawnSync("bash", ["-c", `set -euo pipefail\n${script}echo COMPILE`], {
        env: { ...process.env, PATH: `${tmp}:${process.env.PATH}`, POLLS: join(tmp, "polls"), FOREIGN_POLLS: String(foreignPolls) },
        encoding: "utf8",
      });
    };

    const waited = run(2, { capSeconds: 600, pollSeconds: 0, sampleSeconds: 0 });
    assert.equal(waited.status, 0, waited.stderr);
    assert.equal(waited.stdout, "COMPILE\n");
    assert.match(waited.stderr, /waiting for foreign cargo\/rustc \(\d+ s of 600 s\): 200 rustc; 700 cargo; \n/);
    assert.match(waited.stderr, /waited \d+ s for foreign cargo\/rustc: 200 rustc; 700 cargo; \n/);
    assert.doesNotMatch(waited.stderr, /\b100 cargo|sccache|\bld\b/, "its own group and non-compilers are not foreign");
    assert.doesNotMatch(waited.stderr, /\b(400|500|600) (cargo|rustc)\b/, "stopped, idle and zombie cargo/rustc are not building");
    assert.equal(readFileSync(join(tmp, "polls"), "utf8").trim(), "6", "two samples per poll, three polls");

    const idle = run(0, { capSeconds: 600, pollSeconds: 0, sampleSeconds: 0 });
    assert.equal(idle.status, 0, idle.stderr);
    assert.equal(idle.stderr, "", "a host with only stopped, zombie and idle cargo/rustc compiles at once, silently");
    assert.equal(readFileSync(join(tmp, "polls"), "utf8").trim(), "2");

    const capped = run(1_000_000, { capSeconds: 1, pollSeconds: 1, sampleSeconds: 0 });
    assert.equal(capped.status, 0, capped.stderr);
    assert.equal(capped.stdout, "COMPILE\n");
    assert.match(capped.stderr, /still running after \d+ s \(cap 1 s\); compiling anyway: 200 rustc; 700 cargo; /);

    // The sampling window and CPU floor reach the generated script.
    const script = foreignBuildWaitPosix({ capSeconds: 60 });
    assert.match(script, /^  sleep 5$/m);
    assert.match(script, /-v window=5 -v pct=5 /);

    assert.equal(foreignBuildWaitPosix({ capSeconds: 0 }), "");
  } finally {
    rmSync(tmp, { recursive: true, force: true });
  }
});

/**
 * Runs the generated wait with the default 5 s window and 5% floor (0.25 s of CPU) on a fake host.
 * A fake `sleep` returns at once and advances the host one stage, so the window is the script's
 * own and nothing waits on a clock. `writeHost <stage>` writes the host's processes for a stage.
 */
function runForeignWaitOnFakeHost(tmp, writeHost, options) {
  writeFileSync(
    join(tmp, "sleep"),
    `#!/usr/bin/env bash
stage=$(( $(cat "$STAGE" 2>/dev/null || echo 0) + 1 ))
echo "$stage" > "$STAGE"
"$WRITE_HOST" "$stage"
`,
  );
  writeFileSync(join(tmp, "getconf"), "#!/usr/bin/env bash\necho 100\n");
  writeFileSync(join(tmp, "write-host"), writeHost);
  for (const tool of ["sleep", "getconf", "write-host"]) chmodSync(join(tmp, tool), 0o755);
  writeFileSync(join(tmp, "stage"), "0\n");
  const env = { ...process.env, PATH: `${tmp}:${process.env.PATH}`, STAGE: join(tmp, "stage"), WRITE_HOST: join(tmp, "write-host") };
  execFileSync(join(tmp, "write-host"), ["0"], { env });
  const script = foreignBuildWaitPosix({ capSeconds: 600, pollSeconds: 0, ...options });
  assert.match(script, /^  sleep 5$/m, "the default window");
  const result = spawnSync("bash", ["-c", `set -euo pipefail\n${script}echo COMPILE`], { env, encoding: "utf8" });
  return { ...result, stages: readFileSync(join(tmp, "stage"), "utf8").trim() };
}

test("foreignBuildWaitPosix: the 5% floor over the 5 s window holds with macOS ps times in hundredths of a second", { skip: process.platform === "win32" }, () => {
  const tmp = mkdtempSync(join(tmpdir(), "ferryx-test-foreign-floor-ps-"));
  try {
    // From stage 1 on, a foreign cargo has gained 0.20 s (4%, under the floor) and a foreign rustc
    // 0.30 s (6%, over it), both during the first poll's window only.
    writeFileSync(
      join(tmp, "ps"),
      `#!/usr/bin/env bash
if [ "$1" = "-o" ] && [ "$2" = "pgid=" ]; then echo " 4242"; exit 0; fi
stage=$(cat "$STAGE")
if [ "$stage" -ge 1 ]; then low=20; high=30; else low=0; high=0; fi
printf '  200     1   999 R      0:00.%02d cargo\\n' "$low"
printf '  300     1   999 R      0:00.%02d /opt/rust/bin/rustc\\n' "$high"
`,
    );
    chmodSync(join(tmp, "ps"), 0o755);
    const result = runForeignWaitOnFakeHost(tmp, "#!/usr/bin/env bash\n", { procRoot: join(tmp, "no-proc") });
    assert.equal(result.status, 0, result.stderr);
    assert.equal(result.stdout, "COMPILE\n");
    assert.match(result.stderr, /waiting for foreign cargo\/rustc \(\d+ s of 600 s\): 300 rustc; \n/);
    assert.doesNotMatch(result.stderr, /\b200 cargo/, "4% of the window is under the floor");
    assert.equal(result.stages, "3", "one busy poll (sample and poll sleeps), then one idle poll");
  } finally {
    rmSync(tmp, { recursive: true, force: true });
  }
});

test("foreignBuildWaitPosix: reads Linux CPU time from /proc in clock ticks, so the 5% floor is not rounded to whole seconds", { skip: process.platform === "win32" }, () => {
  const tmp = mkdtempSync(join(tmpdir(), "ferryx-test-foreign-floor-proc-"));
  try {
    const proc = join(tmp, "proc");
    // `ps` only answers this script's process group; every sample comes from the fake /proc.
    writeFileSync(join(tmp, "ps"), `#!/usr/bin/env bash\nif [ "$2" = "pgid=" ]; then echo " 4242"; exit 0; fi\nexit 1\n`);
    chmodSync(join(tmp, "ps"), 0o755);
    // /proc/<pid>/stat: pid (comm) state ppid pgrp session tty tpgid flags minflt cminflt majflt
    // cmajflt utime stime. During the first poll's window (stage 0 -> 1): rustc 300 gains 30 ticks
    // (0.30 s, 6%), cargo 200 gains 20 (0.20 s, 4%), a linker under cargo 400 gains 100, a stopped
    // cargo gains 100, an own-group cargo gains 100, and a process whose comm holds spaces and
    // parentheses gains 100.
    const writeHost = `#!/usr/bin/env bash
set -eu
root=${quoteSh(proc)}
mkdir -p "$root/self"
echo "1 (init) S 0 1 1 0 -1 0 0 0 0 0 0 0" > "$root/self/stat"
t() { if [ "$1" -ge 1 ]; then echo "$2"; else echo 0; fi; }
proc() { mkdir -p "$root/$1"; echo "$1 ($2) $3 $4 $5 1 0 -1 0 0 0 0 0 $6 $7 0 0 20 0 1" > "$root/$1/stat"; }
proc 200 cargo R 1 999 "$(t "$1" 15)" "$(t "$1" 5)"
proc 300 rustc R 1 999 "$(t "$1" 20)" "$(t "$1" 10)"
proc 400 cargo S 1 998 0 0
proc 410 ld R 400 998 "$(t "$1" 100)" 0
proc 500 cargo T 1 997 "$(t "$1" 100)" 0
proc 600 cargo R 1 4242 "$(t "$1" 100)" 0
proc 700 "tokio (rt) worker" R 1 996 "$(t "$1" 100)" 0
`;
    const result = runForeignWaitOnFakeHost(tmp, writeHost, { procRoot: proc });
    assert.equal(result.status, 0, result.stderr);
    assert.equal(result.stdout, "COMPILE\n");
    assert.match(result.stderr, /waiting for foreign cargo\/rustc \(\d+ s of 600 s\): 300 rustc; 400 cargo; \n/);
    assert.doesNotMatch(result.stderr, /\b(200|500|600) cargo|tokio/, "under the floor, stopped, own group, not a compiler");
    assert.equal(result.stages, "3", "one busy poll, then one idle poll");
  } finally {
    rmSync(tmp, { recursive: true, force: true });
  }
});

const POWERSHELL = ["pwsh", "powershell"].find(
  (shell) => spawnSync(shell, ["-NoProfile", "-NonInteractive", "-Command", "exit 0"], { stdio: "ignore" }).status === 0,
);

test("foreignBuildWaitPowerShell: waits only for cargo/rustc that it or a child keeps on CPU, and stops at the cap", { skip: POWERSHELL ? false : "PowerShell is not installed" }, () => {
  const tmp = mkdtempSync(join(tmpdir(), "ferryx-test-foreign-wait-ps-"));
  try {
    // A function named Get-CimInstance shadows the cmdlet. Each poll takes two samples; CPU time is
    // in 100 ns units. Always listed: idle cargo 500 and idle cargo 700. For the first
    // FOREIGN_POLLS polls also: a busy rustc, a busy sccache (not a compiler) and a busy link.exe
    // under cargo 700.
    const mock = `$global:ferryxSamples = 0
function Get-CimInstance {
  [CmdletBinding()]
  param([string]$ClassName)
  $n = $global:ferryxSamples
  $global:ferryxSamples++
  $rows = @(@(500, 4, 'cargo.exe', 1000), @(700, 4, 'cargo.exe', 2000))
  if ([math]::Floor($n / 2) -lt [int]$env:FOREIGN_POLLS) {
    $rows += ,@(200, 210, 'rustc.exe', (1000 + $n * 1000000))
    $rows += ,@(300, 4, 'sccache.exe', ($n * 1000000))
    $rows += ,@(710, 700, 'link.exe', ($n * 1000000))
  }
  foreach ($row in $rows) {
    [pscustomobject]@{ ProcessId = $row[0]; ParentProcessId = $row[1]; Name = $row[2]; KernelModeTime = 0; UserModeTime = $row[3] }
  }
}
`;
    const run = (foreignPolls, options) => {
      const script = join(tmp, "wait.ps1");
      writeFileSync(script, `$ErrorActionPreference = 'Stop'\n${mock}${foreignBuildWaitPowerShell(options)}Write-Output COMPILE\nWrite-Output $global:ferryxSamples\n`);
      const result = spawnSync(POWERSHELL, ["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File", script], {
        env: { ...process.env, FOREIGN_POLLS: String(foreignPolls) },
        encoding: "utf8",
      });
      return { ...result, stdout: result.stdout.replace(/\r/g, ""), stderr: result.stderr.replace(/\r/g, "") };
    };

    const waited = run(2, { capSeconds: 600, pollSeconds: 0, sampleSeconds: 0 });
    assert.equal(waited.status, 0, waited.stderr);
    assert.equal(waited.stdout, "COMPILE\n6\n", "two samples per poll, three polls");
    assert.match(waited.stderr, /waiting for foreign cargo\/rustc \(\d+ s of 600 s\): 200 rustc; 700 cargo\n/);
    assert.match(waited.stderr, /waited \d+ s for foreign cargo\/rustc: 200 rustc; 700 cargo\n/);
    assert.doesNotMatch(waited.stderr, /\b500 |sccache|link/, "idle cargo and non-compilers are not building");

    const idle = run(0, { capSeconds: 600, pollSeconds: 0, sampleSeconds: 0 });
    assert.equal(idle.status, 0, idle.stderr);
    assert.equal(idle.stdout, "COMPILE\n2\n");
    assert.equal(idle.stderr, "", "a host with only idle cargo compiles at once, silently");

    const capped = run(1_000_000, { capSeconds: 1, pollSeconds: 1, sampleSeconds: 0 });
    assert.equal(capped.status, 0, capped.stderr);
    assert.match(capped.stderr, /still running after \d+ s \(cap 1 s\); compiling anyway: 200 rustc; 700 cargo\n/);
  } finally {
    rmSync(tmp, { recursive: true, force: true });
  }
});

test("foreignBuildWaitPowerShell: samples CPU over 5 s with a 5% floor and is empty without a cap", () => {
  const script = foreignBuildWaitPowerShell({ capSeconds: 60 });
  assert.match(script, /^  Start-Sleep -Seconds 5$/m);
  assert.match(script, /-lt 2500000\)/, "5% of 5 s in 100 ns units");
  assert.equal(foreignBuildWaitPowerShell({ capSeconds: 0 }), "");
});

test("createLinuxBuildScript: refuses a ferryx-cli-linux-amd64 that links desktop libraries", () => {
  const linux = createLinuxBuildScript({
    workspaceDir: "/tmp/release",
    plan: { commitSha: "5d5499806a1b207849778f488b4e3e7b821a751b", tag: "v2026.09.08.1", sourceDateEpoch: 1 },
    hostConfig: {},
  });
  const start = linux.indexOf('cli_needed="$(objdump -p');
  const end = linux.indexOf("fi\n", start) + 3;
  assert.ok(start > 0 && end > start, "the linux build script must check the CLI's NEEDED entries");
  const guard = linux.slice(start, end);
  const tmp = mkdtempSync(join(tmpdir(), "ferryx-test-cli-needed-"));
  try {
    const runGuard = (libs) => {
      writeFileSync(
        join(tmp, "objdump"),
        `#!/usr/bin/env bash\nprintf '  NEEDED               %s\\n' ${libs.join(" ")}\n`,
      );
      chmodSync(join(tmp, "objdump"), 0o755);
      return spawnSync("bash", ["-c", `set -euo pipefail\nout_dir=${tmp}\n${guard}`], {
        env: { ...process.env, PATH: `${tmp}:${process.env.PATH}` },
        encoding: "utf8",
      });
    };
    const cliWithRd = runGuard(["libgcc_s.so.1", "libm.so.6", "libc.so.6", "ld-linux-x86-64.so.2", "libpipewire-0.3.so.0", "libavcodec.so.63"]);
    assert.equal(cliWithRd.status, 0, cliWithRd.stderr);
    const desktop = runGuard(["libgtk-3.so.0", "libwebkit2gtk-4.1.so.0", "libc.so.6"]);
    assert.equal(desktop.status, 1);
    assert.match(desktop.stderr, /libgtk-3\.so\.0/);
    assert.match(desktop.stderr, /libwebkit2gtk-4\.1\.so\.0/);
  } finally {
    rmSync(tmp, { recursive: true, force: true });
  }
});

test("createLinuxBuildScript: check_cli_static enforces 0 NEEDED, no PT_INTERP, and fails closed", () => {
  const linux = createLinuxBuildScript({
    workspaceDir: "/tmp/release",
    plan: { commitSha: "5d5499806a1b207849778f488b4e3e7b821a751b", tag: "v2026.09.08.1", sourceDateEpoch: 1 },
    hostConfig: {},
  });
  const start = linux.indexOf("# BEGIN CLI STATIC GATE");
  const end = linux.indexOf("# END CLI STATIC GATE");
  assert.ok(start > 0 && end > start, "the linux build script must carry the CLI STATIC gate");
  const gate = linux.slice(start, end);
  const tmp = mkdtempSync(join(tmpdir(), "ferryx-test-cli-static-"));
  try {
    const elf = join(tmp, "ferryx-cli-linux-amd64-headless");
    writeFileSync(elf, "ELF_MOCK_STATIC");
    const runGate = ({ needed = [], interp = false, objdumpStatus = 0, readelfStatus = 0 }) => {
      const neededCmd = needed.length
        ? `printf '  NEEDED               %s\\n' ${needed.join(" ")}`
        : "printf 'Dynamic Section:\\n'";
      writeFileSync(join(tmp, "objdump"), `#!/usr/bin/env bash\n${neededCmd}\nexit ${objdumpStatus}\n`);
      writeFileSync(
        join(tmp, "readelf"),
        `#!/usr/bin/env bash\n${interp ? "printf '  INTERP         0x000000\\n'" : "printf '  LOAD           0x000000\\n'"}\nexit ${readelfStatus}\n`,
      );
      chmodSync(join(tmp, "objdump"), 0o755);
      chmodSync(join(tmp, "readelf"), 0o755);
      return spawnSync("bash", ["-c", `set -euo pipefail\n${gate}\ncheck_cli_static ${elf}`], {
        env: { ...process.env, PATH: `${tmp}:${process.env.PATH}` },
        encoding: "utf8",
      });
    };
    const pureStatic = runGate({});
    assert.equal(pureStatic.status, 0, pureStatic.stderr);
    const dynamicLib = runGate({ needed: ["libc.so.6"] });
    assert.equal(dynamicLib.status, 1);
    assert.match(dynamicLib.stderr, /libc\.so\.6/);
    const withInterp = runGate({ interp: true });
    assert.equal(withInterp.status, 1);
    assert.match(withInterp.stderr, /PT_INTERP/);
    const unreadableObjdump = runGate({ objdumpStatus: 1 });
    assert.notEqual(unreadableObjdump.status, 0, "failed objdump must fail closed");
    const unreadableReadelf = runGate({ readelfStatus: 1 });
    assert.notEqual(unreadableReadelf.status, 0, "failed readelf must fail closed");
  } finally {
    rmSync(tmp, { recursive: true, force: true });
  }
});

test("createLinuxBuildScript: the CLI GLIBC gate accepts a 2.28 payload and fails closed otherwise", () => {
  const linux = createLinuxBuildScript({
    workspaceDir: "/tmp/release",
    plan: { commitSha: "5d5499806a1b207849778f488b4e3e7b821a751b", tag: "v2026.09.08.1", sourceDateEpoch: 1 },
    hostConfig: {},
  });
  const start = linux.indexOf("# BEGIN CLI GLIBC GATE");
  const end = linux.indexOf("# END CLI GLIBC GATE");
  assert.ok(start > 0 && end > start, "the linux build script must carry the CLI GLIBC gate");
  const gate = linux.slice(start, end);
  const tmp = mkdtempSync(join(tmpdir(), "ferryx-test-cli-glibc-"));
  try {
    const outDir = join(tmp, "out");
    const bundleDir = join(tmp, "bundle");
    mkdirSync(outDir);
    mkdirSync(join(bundleDir, "ffmpeg"), { recursive: true });
    writeFileSync(join(outDir, "ferryx-cli-linux-amd64"), "ELF_MOCK_CLI");
    writeFileSync(join(bundleDir, "ffmpeg", "libavcodec.so.63"), "ELF_MOCK_AVCODEC");

    const undLine = (version, symbol) => `0000000000000000      DF *UND*  0000000000000000 (${version}) ${symbol}`;
    // The mock answers per inspected ELF: the CLI gets `lines`, any bundled library `perLibrary`.
    const runGate = ({ lines, objdumpStatus = 0, perLibrary = null, env = {} }) => {
      const print = (table) => `printf '%s\\n' ${table.map((line) => `'${line}'`).join(" ")}`;
      const body = perLibrary
        ? `case "$2" in\n  *libavcodec*) ${print(perLibrary)} ;;\n  *) ${print(lines)} ;;\nesac`
        : print(lines);
      writeFileSync(join(tmp, "objdump"), `#!/usr/bin/env bash\n${body}\nexit ${objdumpStatus}\n`);
      chmodSync(join(tmp, "objdump"), 0o755);
      return spawnSync("bash", ["-c", `set -euo pipefail\nout_dir=${outDir}\ncli_bundle_dir=${bundleDir}\n${gate}`], {
        env: { ...process.env, PATH: `${tmp}:${process.env.PATH}`, ...env },
        encoding: "utf8",
      });
    };

    const floor = runGate({ lines: [undLine("GLIBC_2.17", "memcpy"), undLine("GLIBC_2.28", "statx")] });
    assert.equal(floor.status, 0, floor.stderr);
    assert.equal(readFileSync(join(bundleDir, "build-receipt.txt"), "utf8"), "GLIBC_FLOOR=2.28\n");

    const tooNew = runGate({ lines: [undLine("GLIBC_2.17", "memcpy"), undLine("GLIBC_2.34", "pthread_kill")] });
    assert.equal(tooNew.status, 1, "a binary needing GLIBC_2.34 must fail the gate");
    assert.match(tooNew.stderr, /GLIBC_2\.34/);

    const privateSymbols = runGate({ lines: [undLine("GLIBC_2.17", "memcpy"), undLine("GLIBC_PRIVATE", "__libc_dlopen_mode")] });
    assert.equal(privateSymbols.status, 1, "GLIBC_PRIVATE must fail the gate");
    assert.match(privateSymbols.stderr, /private glibc/);

    const unreadable = runGate({ lines: [undLine("GLIBC_2.17", "memcpy")], objdumpStatus: 1 });
    assert.equal(unreadable.status, 1, "a failed objdump must fail closed, not pass by default");

    // The gate covers every shared library in the bundle, not just the CLI executable.
    const bundledLibrary = runGate({ lines: [undLine("GLIBC_2.17", "memcpy")], perLibrary: [undLine("GLIBC_2.39", "__isoc23_strtol")] });
    assert.equal(bundledLibrary.status, 1, "a bundled library newer than the floor must fail the gate");
    assert.match(bundledLibrary.stderr, /libavcodec\.so\.63/);
    assert.match(bundledLibrary.stderr, /GLIBC_2\.39/);

    // The floor is configurable so the same gate can hold a stricter line.
    const tightened = runGate({ lines: [undLine("GLIBC_2.28", "statx")], env: { FERRYX_CLI_GLIBC_FLOOR: "2.17" } });
    assert.equal(tightened.status, 1, "FERRYX_CLI_GLIBC_FLOOR must replace the default 2.28 floor");
    assert.match(tightened.stderr, /GLIBC_2\.17/);
  } finally {
    rmSync(tmp, { recursive: true, force: true });
  }
});

test("createLinuxBuildScript: executes end-to-end against isolated git bundles and produces raw AppImage", () => {
  const tmp = mkdtempSync(join(tmpdir(), "ferryx-test-linux-script-"));
  try {
    const repoA = join(tmp, "source-repo");
    mkdirSync(repoA);
    execFileSync("git", ["init"], { cwd: repoA });
    execFileSync("git", ["config", "user.name", "Test"], { cwd: repoA });
    execFileSync("git", ["config", "user.email", "test@test.com"], { cwd: repoA });

    const repoB = join(tmp, "ghostty-repo");
    mkdirSync(repoB);
    execFileSync("git", ["init"], { cwd: repoB });
    execFileSync("git", ["config", "user.name", "Test"], { cwd: repoB });
    execFileSync("git", ["config", "user.email", "test@test.com"], { cwd: repoB });
    writeFileSync(join(repoB, "ghostty.txt"), "ghostty");
    execFileSync("git", ["add", "ghostty.txt"], { cwd: repoB });
    execFileSync("git", ["commit", "-m", "ghostty pin"], { cwd: repoB });
    const ghosttySha = execFileSync("git", ["rev-parse", "HEAD"], { cwd: repoB, encoding: "utf8" }).trim();

    // Create expected files in source-repo
    mkdirSync(join(repoA, "src-tauri", "native_terminal"), { recursive: true });
    writeFileSync(
      join(repoA, "src-tauri", "native_terminal", "build_ghostty.rs"),
      `pub const EXPECTED_GHOSTTY_SHA: &str = "${ghosttySha}";\n`,
    );
    mkdirSync(join(repoA, "scripts"));
    writeFileSync(
      join(repoA, "scripts", "sync-version.mjs"),
      "console.log('stamped');\n",
    );
    // Every release builds FFmpeg first; the stub records the env it was given and writes a
    // receipt. Two prefixes get built: the native one for the desktop bundles and the zig one
    // for the glibc-2.28 CLI, so the declared compiler is part of the recorded receipt.
    writeFileSync(
      join(repoA, "scripts", "build-ffmpeg-lgpl.sh"),
      'mkdir -p "$1" && printf "OPENH264=%s\\nFFMPEG_CC=%s\\n" "$FERRYX_FFMPEG_OPENH264" "${FERRYX_FFMPEG_CC:-}" > "$1/build-receipt.txt"\n',
    );
    // The CLI links and ships libpipewire, libva, libva-drm and libdrm built against the same glibc floor.
    writeFileSync(
      join(repoA, "scripts", "build-cli-runtime-glibc-floor.sh"),
      'mkdir -p "$1/lib" && for l in libpipewire-0.3.so.0 libva.so.2 libva-drm.so.2 libdrm.so.2; do printf "ELF_MOCK_%s" "$l" > "$1/lib/$l"; done && printf "GLIBC_FLOOR=%s\\n" "$FERRYX_CLI_RUNTIME_GLIBC" > "$1/build-receipt.txt"\n',
    );
    mkdirSync(join(repoA, "ui"));
    writeFileSync(join(repoA, "ui", "package.json"), "{}");
    execFileSync("git", ["add", "."], { cwd: repoA });
    execFileSync("git", ["commit", "-m", "init"], { cwd: repoA });
    const sourceSha = execFileSync("git", ["rev-parse", "HEAD"], { cwd: repoA, encoding: "utf8" }).trim();

    const workspaceDir = join(tmp, "workspace");
    mkdirSync(workspaceDir);

    createGitBundles({
      repoDir: repoA,
      ghosttyRepoDir: repoB,
      commitSha: sourceSha,
      ghosttyPin: ghosttySha,
      outDir: workspaceDir,
    });

    // Mock bin directory
    const binDir = join(tmp, "bin");
    mkdirSync(binDir);

    // Mock bun. stage-ffmpeg.mjs is stubbed by staging the payload the CLI bundle copies: the
    // runtime .so is what the CLII GLIBC gate must accept, legal/ is what the tarball ships.
    const bunScript = `#!/usr/bin/env bash
case "$*" in
  *stage-ffmpeg.mjs*)
    source_dir="$(cd "$(dirname "$1")/.." && pwd)"
    triple=""
    for arg in "$@"; do
      case "\${prev:-}" in --target) triple="$arg" ;; esac
      prev="$arg"
    done
    payload="$source_dir/src-tauri/resources/ffmpeg/payload/$triple"
    mkdir -p "$payload/runtime" "$payload/legal"
    printf 'ELF_MOCK_AVCODEC' > "$payload/runtime/libavcodec.so.63"
    printf 'MOCK_FFMPEG_LEGAL' > "$payload/legal/build-receipt.txt"
    exit 0
    ;;
esac
if [ "$1" = "--version" ]; then
  echo "1.4.0"
elif [ "$1" = "install" ]; then
  exit 0
elif [ "$1" = "tauri" ] && [ "$2" = "build" ]; then
  mkdir -p "$CARGO_TARGET_DIR/release/bundle/appimage"
  mkdir -p "$CARGO_TARGET_DIR/release/bundle/deb"
  printf "ELF_MOCK_APPIMAGE_BYTES" > "$CARGO_TARGET_DIR/release/bundle/appimage/Ferryx_1.0.0_amd64.AppImage"
  printf "DEB_MOCK_BYTES" > "$CARGO_TARGET_DIR/release/bundle/deb/Ferryx_1.0.0_amd64.deb"
  exit 0
fi
`;
    writeFileSync(join(binDir, "bun"), bunScript);
    chmodSync(join(binDir, "bun"), 0o755);

    // Mock zig
    writeFileSync(join(binDir, "zig"), "#!/usr/bin/env bash\necho '0.17.0'\n");
    chmodSync(join(binDir, "zig"), 0o755);

    // Mock rustc
    writeFileSync(join(binDir, "rustc"), "#!/usr/bin/env bash\necho 'rustc 1.92.0 (mock)'\n");
    chmodSync(join(binDir, "rustc"), 0o755);

    // Mock sha256sum (FFmpeg cache key) and dpkg-deb (bundled-library check of the .deb)
    writeFileSync(join(binDir, "sha256sum"), "#!/usr/bin/env bash\necho '0123456789abcdef0123  $1'\n");
    chmodSync(join(binDir, "sha256sum"), 0o755);
    writeFileSync(
      join(binDir, "dpkg-deb"),
      "#!/usr/bin/env bash\nprintf '%s\\n' './usr/lib/Ferryx/ffmpeg/libavcodec.so.63' './usr/lib/Ferryx/ffmpeg-legal/build-receipt.txt' './usr/lib/Ferryx/legal/THIRD_PARTY_NOTICES.md' './usr/lib/Ferryx/legal/abseil-cpp-20240722.0-LICENSE.txt'\n",
    );
    chmodSync(join(binDir, "dpkg-deb"), 0o755);

    // Mock objdump and readelf: the glibc RD CLI links C runtime + PipeWire, while the static
    // musl CLIs (ferryx-cli-linux-amd64-headless, ferryx-cli-linux-arm64) have 0 NEEDED and no INTERP.
    writeFileSync(
      join(binDir, "objdump"),
      `#!/usr/bin/env bash
case "$1:$2" in
  -p:*-headless|-p:*-arm64) printf 'Dynamic Section:\\n' ;;
  -p:*) printf '  NEEDED               %s\\n' libgcc_s.so.1 libm.so.6 libc.so.6 ld-linux-x86-64.so.2 libpipewire-0.3.so.0 ;;
  -T:*) printf '0000000000000000      DF *UND*  0000000000000000 (GLIBC_2.17) memcpy\\n' ;;
  *) exit 1 ;;
esac
`,
    );
    chmodSync(join(binDir, "objdump"), 0o755);
    writeFileSync(
      join(binDir, "readelf"),
      "#!/usr/bin/env bash\nprintf '  LOAD           0x000000\\n'\n",
    );
    chmodSync(join(binDir, "readelf"), 0o755);

    // Mock cargo, including zigbuild for both the glibc-2.28 RD CLI and static musl headless CLIs.
    const cargoScript = `#!/usr/bin/env bash
if [ "$1" = "--version" ]; then
  echo "cargo 1.92.0 (mock)"
elif [ "$1" = "zigbuild" ] || [ "$1" = "build" ]; then
  printf "%s [RUSTFLAGS=%s]\n" "$*" "\${RUSTFLAGS:-}" >> "$CARGO_TARGET_DIR/cargo-build-args.log"
  if [ "$1" = "zigbuild" ]; then
    triple="\${3%.2.28}"
    profile="release"
    case "$*" in *'--profile release-headless'*) profile="release-headless" ;; esac
    mkdir -p "$CARGO_TARGET_DIR/$triple/$profile"
    printf 'ELF_MOCK_CLI_BYTES_%s' "$triple" > "$CARGO_TARGET_DIR/$triple/$profile/ferryx-cli"
    exit 0
  fi
  mkdir -p "$CARGO_TARGET_DIR/release"
  case "$*" in
    *'--bin ferryx-cli') printf 'ELF_MOCK_CLI_BYTES' > "$CARGO_TARGET_DIR/release/ferryx-cli" ;;
    *'--bin ferryx-rd-client') printf 'ELF_MOCK_RD_BYTES' > "$CARGO_TARGET_DIR/release/ferryx-rd-client" ;;
    *) exit 1 ;;
  esac
  exit 0
fi
`;
    writeFileSync(join(binDir, "cargo"), cargoScript);
    chmodSync(join(binDir, "cargo"), 0o755);

    const plan = {
      commitSha: sourceSha,
      ghosttyPin: ghosttySha,
      tag: "v2026.09.08.1",
      sourceDateEpoch: 1788868800,
    };

    const script = createLinuxBuildScript({
      workspaceDir,
      plan,
      hostConfig: { path: binDir },
      // The test host's own cargo/rustc must not make this run wait.
      env: { FERRYX_RELEASE_FOREIGN_BUILD_WAIT_MINUTES: "0" },
    });

    const runRes = execFileSync("bash", ["-s"], {
      input: script,
      encoding: "utf8",
    });

    const appImageFile = join(workspaceDir, "out", "Ferryx_amd64.AppImage");
    const debFile = join(workspaceDir, "out", "Ferryx_amd64.deb");
    const cliFile = join(workspaceDir, "out", "ferryx-cli-linux-amd64");
    const tarGzFile = join(workspaceDir, "out", "Ferryx_amd64.AppImage.tar.gz");

    assert.ok(existsSync(appImageFile), "Raw AppImage must exist in output directory");
    assert.equal(readFileSync(appImageFile, "utf8"), "ELF_MOCK_APPIMAGE_BYTES");
    assert.ok(existsSync(debFile), "Deb package must exist in output directory");
    assert.equal(readFileSync(debFile, "utf8"), "DEB_MOCK_BYTES");
    assert.ok(existsSync(cliFile), "Standalone CLI binary must exist in output directory");
    assert.equal(readFileSync(cliFile, "utf8"), "ELF_MOCK_CLI_BYTES_x86_64-unknown-linux-gnu");
    // Both thin headless Linux CLIs (x86_64 and aarch64) are static musl binaries with no bundle.
    assert.equal(readFileSync(join(workspaceDir, "out", "ferryx-cli-linux-amd64-headless"), "utf8"), "ELF_MOCK_CLI_BYTES_x86_64-unknown-linux-musl");
    assert.equal(existsSync(join(workspaceDir, "out", "ferryx-cli-linux-amd64-headless.tar.gz")), false);
    assert.equal(readFileSync(join(workspaceDir, "out", "ferryx-cli-linux-arm64"), "utf8"), "ELF_MOCK_CLI_BYTES_aarch64-unknown-linux-musl");
    assert.equal(existsSync(join(workspaceDir, "out", "ferryx-cli-linux-arm64.tar.gz")), false);
    assert.equal(readFileSync(join(workspaceDir, "out", "ferryx-rd-client-linux-amd64"), "utf8"), "ELF_MOCK_RD_BYTES");
    assert.equal(existsSync(tarGzFile), false, "AppImage.tar.gz must NOT be created");
    // The Linux RD CLI keeps cli-full + remote-desktop against glibc 2.28, while the headless
    // x86_64 and aarch64 CLIs build statically against musl with release-headless and no default features.
    const cargoBuildArgs = readFileSync(join(workspaceDir, "cargo-target", "cargo-build-args.log"), "utf8");
    assert.match(cargoBuildArgs, /--release --no-default-features --features cli-full,remote-desktop --bin ferryx-cli/);
    assert.match(cargoBuildArgs, /^zigbuild --target x86_64-unknown-linux-gnu\.2\.28 /m);
    assert.match(cargoBuildArgs, /^zigbuild --target x86_64-unknown-linux-musl --manifest-path \S+ --profile release-headless --no-default-features --bin ferryx-cli \[RUSTFLAGS=.*-C target-feature=\+crt-static\]$/m);
    assert.match(cargoBuildArgs, /^zigbuild --target aarch64-unknown-linux-musl --manifest-path \S+ --profile release-headless --no-default-features --bin ferryx-cli \[RUSTFLAGS=.*-C target-feature=\+crt-static\]$/m);
    // Two FFmpeg prefixes: the native one for the desktop bundles and a zig/glibc-2.28 one for the CLI.
    const uname = execFileSync("uname", ["-m"], { encoding: "utf8" }).trim();
    const nativeReceipt = readFileSync(join(workspaceDir, "ffmpeg-cache", `lgpl-0123456789abcdef-noopenh264-${uname}`, "build-receipt.txt"), "utf8");
    assert.equal(nativeReceipt, "OPENH264=0\nFFMPEG_CC=\n");
    const cliReceipt = readFileSync(join(workspaceDir, "ffmpeg-cache", "lgpl-0123456789abcdef-noopenh264-zig-0.17.0-glibc2.28-x86_64", "build-receipt.txt"), "utf8");
    assert.equal(cliReceipt, "OPENH264=0\nFFMPEG_CC=zig cc -target x86_64-linux-gnu.2.28\n");
    // The published CLI bundle carries the binary, FFmpeg, the glibc-floor runtime libraries and the floor receipt.
    const cliBundle = join(workspaceDir, "out", "ferryx-cli-linux-amd64.tar.gz");
    assert.ok(existsSync(cliBundle), "the CLI bundle tarball must be published");
    const bundleEntries = execFileSync("tar", ["-tzf", cliBundle], { encoding: "utf8" });
    for (const entry of ["ferryx-cli", "ffmpeg/libavcodec.so.63", "ffmpeg/libpipewire-0.3.so.0", "ffmpeg/libva.so.2", "ffmpeg/libva-drm.so.2", "ffmpeg/libdrm.so.2", "ffmpeg-legal/build-receipt.txt", "build-receipt.txt"]) {
      assert.match(bundleEntries, new RegExp(`^${entry.replace(/\./g, "\\.")}$`, "m"), `the CLI bundle must contain ${entry}`);
    }
    assert.equal(
      execFileSync("tar", ["-xzOf", cliBundle, "build-receipt.txt"], { encoding: "utf8" }),
      "GLIBC_FLOOR=2.28\n",
    );
    assert.equal(execFileSync("tar", ["-xzOf", cliBundle, "ffmpeg/libva.so.2"], { encoding: "utf8" }), "ELF_MOCK_libva.so.2");
    assert.match(runRes, /---BUILD_RESULT---/);
  } finally {
    rmSync(tmp, { recursive: true, force: true });
  }
});

/**
 * Builds a fixture .app tree plus a stale bundler DMG, and a fake exec that
 * models the real commands (codesign mutates file contents, ditto copies,
 * hdiutil snapshots the staging folder) so DMG contents can be inspected.
 */
function createMacFinalizeFixture(tmp, { notaryStatus = "Accepted", micDriver = true } = {}) {
  const macosDir = join(tmp, "bundle", "macos");
  const appPath = join(macosDir, "Ferryx.app");
  const payloadDir = join(appPath, "Contents", "Resources", "mhc", "aarch64-apple-darwin", "mhc");
  mkdirSync(join(appPath, "Contents", "MacOS"), { recursive: true });
  mkdirSync(payloadDir, { recursive: true });
  writeFileSync(join(appPath, "Contents", "MacOS", "ferryx"), "macho:main");
  writeFileSync(join(payloadDir, "mhc"), "macho:mhc");
  writeFileSync(join(payloadDir, "README"), "text:readme");
  const fapDir = join(appPath, "Contents", "Resources", "fap", "aarch64-apple-darwin");
  for (const file of FAP_REQUIRED_FILES) {
    mkdirSync(dirname(join(fapDir, file)), { recursive: true });
    writeFileSync(join(fapDir, file), file === "bun/bun" ? "macho:fap-bun" : "text:fap");
  }
  if (micDriver) {
    const driver = join(appPath, "Contents", "Resources", "drivers", "macos", "FerryxMic.driver", "Contents", "MacOS");
    mkdirSync(driver, { recursive: true });
    writeFileSync(join(driver, "FerryxMic"), "macho:mic");
  }
  const legalDir = join(appPath, "Contents", "Resources", "legal");
  mkdirSync(legalDir, { recursive: true });
  for (const name of ["THIRD_PARTY_NOTICES.md", "abseil-cpp-20240722.0-LICENSE.txt"]) writeFileSync(join(legalDir, name), "text:notice");

  const dmgDir = join(tmp, "bundle", "dmg");
  mkdirSync(dmgDir, { recursive: true });
  const dmgPath = join(dmgDir, "Ferryx_2026.920.3_aarch64.dmg");
  // Simulates the Tauri bundler's DMG: a snapshot of the app taken before the
  // coordinator's re-sign pass, so its bundled binaries are unsigned.
  writeFileSync(dmgPath, JSON.stringify(snapshotTree(appPath)));

  const workspaceDir = join(tmp, "workspace");
  mkdirSync(workspaceDir, { recursive: true });

  const calls = [];
  const exec = (command, args) => {
    calls.push([command, ...args].join(" "));
    if (command === "find") {
      return { status: 0, stdout: listFiles(args[0]).join("\n") + "\n", stderr: "" };
    }
    if (command === "file") {
      // Real `file` reports a Mach-O only for the executables; the README next to
      // them is text, so it is never signed.
      const target = args[args.length - 1];
      const isMachO = existsSync(target) && readFileSync(target, "utf8").startsWith("macho:");
      return { status: 0, stdout: `${isMachO ? "Mach-O 64-bit executable" : "JSON data"}\n`, stderr: "" };
    }
    if (command === "codesign") {
      const target = args[args.length - 1];
      // Model codesign mutating the Mach-O it seals, so a DMG built from a
      // pre-signing copy of the app is distinguishable from one built after.
      // Sealing the DMG itself leaves its payload readable for assertions.
      if (
        args[0] === "--force" &&
        !target.endsWith(".dmg") &&
        existsSync(target) &&
        !statSync(target).isDirectory()
      ) {
        writeFileSync(target, `${readFileSync(target, "utf8")}+signed`);
      }
      return { status: 0, stdout: "", stderr: "Authority=Developer ID Application: Indo Yoon (5DUM8WPB4C)\n" };
    }
    if (command === "rm") {
      rmSync(args[args.length - 1], { recursive: true, force: true });
      return { status: 0, stdout: "", stderr: "" };
    }
    if (command === "mkdir") {
      mkdirSync(args[args.length - 1], { recursive: true });
      return { status: 0, stdout: "", stderr: "" };
    }
    if (command === "ln") {
      writeFileSync(args[args.length - 1], "symlink:/Applications");
      return { status: 0, stdout: "", stderr: "" };
    }
    if (command === "ditto") {
      const src = args[args.length - 2];
      const dst = args[args.length - 1];
      if (args.includes("-c")) {
        writeFileSync(dst, JSON.stringify(snapshotTree(src)));
      } else {
        cpSync(src, dst, { recursive: true });
      }
      return { status: 0, stdout: "", stderr: "" };
    }
    if (command === "hdiutil") {
      const srcFolder = args[args.indexOf("-srcfolder") + 1];
      writeFileSync(args[args.length - 1], JSON.stringify(snapshotTree(srcFolder)));
      return { status: 0, stdout: "", stderr: "" };
    }
    if (command === "xcrun" && args[0] === "notarytool") {
      return {
        status: 0,
        stdout: JSON.stringify({ id: "87be4dc7-95e6-460a-a8bf-7e9e4360935d", status: notaryStatus, message: "Processing complete" }),
        stderr: "",
      };
    }
    if (command === "spctl") {
      return { status: 0, stdout: "", stderr: "source=Notarized Developer ID\n" };
    }
    return { status: 0, stdout: "", stderr: "" };
  };

  return { appPath, dmgPath, workspaceDir, calls, exec };
}

function listFiles(root) {
  const out = [];
  const walk = (dir) => {
    for (const entry of readdirSync(dir, { withFileTypes: true })) {
      const full = join(dir, entry.name);
      if (entry.isDirectory()) walk(full);
      else out.push(full);
    }
  };
  walk(root);
  return out;
}

function snapshotTree(root) {
  const snapshot = {};
  for (const file of listFiles(root)) {
    snapshot[file.slice(root.length + 1)] = readFileSync(file, "utf8");
  }
  return snapshot;
}

test("finalizeMacosBundle: DMG is rebuilt from the signed+stapled app, so binaries inside it are signed", () => {
  const tmp = mkdtempSync(join(tmpdir(), "ferryx-dmg-order-"));
  try {
    const fixture = createMacFinalizeFixture(tmp);
    const staleDmg = JSON.parse(readFileSync(fixture.dmgPath, "utf8"));
    assert.equal(
      staleDmg["Contents/Resources/mhc/aarch64-apple-darwin/mhc/mhc"],
      "macho:mhc",
      "fixture precondition: bundler DMG starts with unsigned binaries",
    );

    finalizeMacosBundle({
      appPath: fixture.appPath,
      dmgPath: fixture.dmgPath,
      workspaceDir: fixture.workspaceDir,
      signingIdentity: "Developer ID Application: Indo Yoon (5DUM8WPB4C)",
      notaryProfile: "FerryxNotary",
      approveNotarization: true,
      exec: fixture.exec,
    });

    const shippedDmg = JSON.parse(readFileSync(fixture.dmgPath, "utf8"));
    const key = "Ferryx.app/Contents/Resources/mhc/aarch64-apple-darwin/mhc/mhc";
    assert.ok(key in shippedDmg, "DMG must contain the bundled mhc");
    assert.match(shippedDmg[key], /\+signed$/, "the bundled mhc inside the DMG must come from the re-signed app");
    assert.equal(shippedDmg["Ferryx.app/Contents/Resources/mhc/aarch64-apple-darwin/mhc/README"], "text:readme");
    assert.match(shippedDmg["Ferryx.app/Contents/MacOS/ferryx"], /\+signed$/);
    assert.ok("Applications" in shippedDmg, "DMG must keep the /Applications drop target");
  } finally {
    rmSync(tmp, { recursive: true, force: true });
  }
});

test("finalizeMacosBundle: orders DMG creation after app staple and before DMG notarization", () => {
  const tmp = mkdtempSync(join(tmpdir(), "ferryx-dmg-sequence-"));
  try {
    const fixture = createMacFinalizeFixture(tmp);
    finalizeMacosBundle({
      appPath: fixture.appPath,
      dmgPath: fixture.dmgPath,
      workspaceDir: fixture.workspaceDir,
      signingIdentity: "Developer ID Application: Indo Yoon (5DUM8WPB4C)",
      notaryProfile: "FerryxNotary",
      approveNotarization: true,
      exec: fixture.exec,
    });

    const calls = fixture.calls;
    const indexOf = (predicate, label) => {
      const idx = calls.findIndex(predicate);
      assert.notEqual(idx, -1, `expected command not issued: ${label}`);
      return idx;
    };

    const looseSign = indexOf(
      (c) => c.startsWith("codesign --force") && c.includes("--timestamp") && c.endsWith("/mhc/mhc"),
      "codesign of the bundled mhc with --timestamp",
    );
    const appStaple = indexOf((c) => c.startsWith("xcrun stapler staple") && c.endsWith(".app"), "stapler staple app");
    const dmgCreate = indexOf((c) => c.startsWith("hdiutil create"), "hdiutil create for DMG");
    const dmgSubmit = indexOf(
      (c) => c.startsWith("xcrun notarytool submit") && c.includes(".dmg"),
      "notarytool submit for DMG",
    );
    const dmgStaple = indexOf((c) => c.startsWith("xcrun stapler staple") && c.includes(".dmg"), "stapler staple DMG");

    assert.ok(looseSign < appStaple, "bundled binaries must be re-signed before the app is stapled");
    assert.ok(appStaple < dmgCreate, "DMG must be created after the app is notarized and stapled");
    assert.ok(dmgCreate < dmgSubmit, "DMG must be recreated before it is submitted for notarization");
    assert.ok(dmgSubmit < dmgStaple, "DMG staple must follow its notarization");

    const dittoIntoStaging = indexOf(
      (c) => c.startsWith("ditto ") && !c.includes(" -c ") && c.includes("dmg-staging"),
      "ditto of final app into DMG staging",
    );
    assert.ok(appStaple < dittoIntoStaging, "staging copy must be taken from the stapled app");
    assert.ok(dittoIntoStaging < dmgCreate, "staging copy must precede hdiutil create");
  } finally {
    rmSync(tmp, { recursive: true, force: true });
  }
});

test("finalizeMacosBundle: signs the nested daemon helper bundle before the outer app, both with the recorded entitlements", () => {
  const tmp = mkdtempSync(join(tmpdir(), "ferryx-nested-helper-order-"));
  try {
    const fixture = createMacFinalizeFixture(tmp);
    const helperApp = join(fixture.appPath, "Contents", "Helpers", "Ferryx Daemon.app");
    mkdirSync(join(helperApp, "Contents", "MacOS"), { recursive: true });
    writeFileSync(join(helperApp, "Contents", "MacOS", "ferryx"), "macho:main");
    const recorded = "<plist><dict><key>com.apple.security.cs.allow-jit</key><true/></dict></plist>";
    const entitlements = join(fixture.workspaceDir, "outer-entitlements.plist");
    writeFileSync(entitlements, `${recorded}\n`);
    // codesign -d --entitlements reports what the outer app was signed with.
    const exec = (command, args, opts) => {
      if (command === "codesign" && args[0] === "-d" && args.includes("--entitlements")) {
        fixture.calls.push([command, ...args].join(" "));
        return { status: 0, stdout: recorded, stderr: "" };
      }
      return fixture.exec(command, args, opts);
    };

    finalizeMacosBundle({
      appPath: fixture.appPath,
      dmgPath: fixture.dmgPath,
      workspaceDir: fixture.workspaceDir,
      signingIdentity: "Developer ID Application: Indo Yoon (5DUM8WPB4C)",
      notaryProfile: "FerryxNotary",
      approveNotarization: true,
      entitlements,
      exec,
    });

    const calls = fixture.calls;
    const signs = calls.filter((c) => c.startsWith("codesign --force"));
    const looseHelperExe = signs.findIndex((c) => c.endsWith("Ferryx Daemon.app/Contents/MacOS/ferryx"));
    const nestedBundle = signs.findIndex((c) => c.endsWith("Contents/Helpers/Ferryx Daemon.app"));
    const outerApp = signs.findIndex((c) => c.endsWith(fixture.appPath));
    assert.notEqual(looseHelperExe, -1, "the helper's Mach-O is signed as a loose file first");
    assert.notEqual(nestedBundle, -1, "the nested helper bundle is signed as a bundle");
    assert.notEqual(outerApp, -1, "the outer app is signed");
    assert.ok(looseHelperExe < nestedBundle, "loose Mach-O files precede the nested bundle");
    assert.ok(nestedBundle < outerApp, "the nested bundle signature precedes the outer app signature");
    for (const idx of [nestedBundle, outerApp]) {
      assert.ok(signs[idx].includes(`--entitlements ${entitlements}`), `bundle signature carries the recorded entitlements: ${signs[idx]}`);
      assert.ok(signs[idx].includes("--timestamp"), "Developer ID signatures keep a secure timestamp");
      assert.ok(!signs[idx].includes("--deep"), "bundles are signed without --deep");
    }
    assert.ok(!signs[looseHelperExe].includes("--entitlements"), "loose Mach-O files carry no entitlements");

    const entitlementCheck = calls.findIndex((c) => c.startsWith("codesign -d --entitlements"));
    const verify = calls.findIndex((c) => c.startsWith("codesign --verify --deep --strict"));
    assert.ok(calls.indexOf(signs[outerApp]) < entitlementCheck, "entitlements are compared after the outer signature");
    assert.ok(entitlementCheck < verify, "entitlements are compared before the deep verify");
  } finally {
    rmSync(tmp, { recursive: true, force: true });
  }
});

test("finalizeMacosBundle: fails loudly when the sealed bundle does not deep-verify", () => {
  const tmp = mkdtempSync(join(tmpdir(), "ferryx-seal-verify-fail-"));
  try {
    const fixture = createMacFinalizeFixture(tmp);
    // The failure Apple reported for 2026.1118.2: a file inside the bundle
    // changed after the seal.
    const exec = (command, args, opts) => {
      if (command === "codesign" && args[0] === "--verify" && args.includes("--deep")) {
        fixture.calls.push([command, ...args].join(" "));
        return {
          status: 1,
          stdout: "",
          stderr: `${args[args.length - 1]}: a sealed resource is missing or invalid\nIn subcomponent: /tmp/Ferryx.app/Contents/MacOS/ferryx\nfile modified: Contents/Resources/mhc/aarch64-apple-darwin/mhc/README\n`,
        };
      }
      return fixture.exec(command, args, opts);
    };

    assert.throws(
      () =>
        finalizeMacosBundle({
          appPath: fixture.appPath,
          dmgPath: fixture.dmgPath,
          workspaceDir: fixture.workspaceDir,
          signingIdentity: "Developer ID Application: Indo Yoon (5DUM8WPB4C)",
          notaryProfile: "FerryxNotary",
          approveNotarization: true,
          exec,
        }),
      /Sealed app bundle does not verify.*file modified: Contents\/Resources\/mhc\/aarch64-apple-darwin\/mhc\/README/s,
    );
    assert.equal(
      fixture.calls.some((c) => c.startsWith("xcrun notarytool submit")),
      false,
      "a bundle whose seal does not verify is never submitted for notarization",
    );
    assert.equal(
      fixture.calls.some((c) => c.startsWith("ditto -c -k --keepParent")),
      false,
      "a bundle whose seal does not verify is never zipped",
    );
  } finally {
    rmSync(tmp, { recursive: true, force: true });
  }
});

test("finalizeMacosBundle: fails when signing changed the outer app's recorded entitlements", () => {
  const tmp = mkdtempSync(join(tmpdir(), "ferryx-entitlement-drift-"));
  try {
    const fixture = createMacFinalizeFixture(tmp);
    const entitlements = join(fixture.workspaceDir, "outer-entitlements.plist");
    writeFileSync(entitlements, "<plist><dict><key>com.apple.security.cs.allow-jit</key><true/></dict></plist>\n");
    // The fixture's codesign -d prints no entitlements: the recorded one was lost.
    assert.throws(
      () =>
        finalizeMacosBundle({
          appPath: fixture.appPath,
          dmgPath: null,
          workspaceDir: fixture.workspaceDir,
          signingIdentity: "Developer ID Application: Indo Yoon (5DUM8WPB4C)",
          notaryProfile: "FerryxNotary",
          approveNotarization: true,
          entitlements,
          exec: fixture.exec,
        }),
      /Outer app entitlements changed/,
    );
    assert.equal(
      fixture.calls.some((c) => c.startsWith("xcrun notarytool submit")),
      false,
      "nothing is submitted for notarization after an entitlement drift",
    );
  } finally {
    rmSync(tmp, { recursive: true, force: true });
  }
});

test("submitForNotarization: fails closed on an Invalid submission instead of proceeding to staple", () => {
  const tmp = mkdtempSync(join(tmpdir(), "ferryx-notary-invalid-"));
  try {
    const fixture = createMacFinalizeFixture(tmp, { notaryStatus: "Invalid" });
    assert.throws(
      () =>
        finalizeMacosBundle({
          appPath: fixture.appPath,
          dmgPath: fixture.dmgPath,
          workspaceDir: fixture.workspaceDir,
          signingIdentity: "Developer ID Application: Indo Yoon (5DUM8WPB4C)",
          notaryProfile: "FerryxNotary",
          approveNotarization: true,
          exec: fixture.exec,
        }),
      /Notarization status 'Invalid'.*87be4dc7-95e6-460a-a8bf-7e9e4360935d/s,
    );
    assert.equal(
      fixture.calls.some((c) => c.startsWith("xcrun stapler staple")),
      false,
      "no artifact may be stapled after an Invalid notarization result",
    );
  } finally {
    rmSync(tmp, { recursive: true, force: true });
  }
});

test("submitForNotarization: returns the parsed Accepted result and requests JSON output", () => {
  const calls = [];
  const result = submitForNotarization({
    path: "/tmp/Ferryx-notary.zip",
    notaryProfile: "FerryxNotary",
    exec: (command, args) => {
      calls.push([command, ...args].join(" "));
      return {
        status: 0,
        stdout: `Submission ID received\n${JSON.stringify({ id: "abc", status: "Accepted" })}\n`,
        stderr: "",
      };
    },
  });
  assert.equal(result.status, "Accepted");
  assert.equal(result.id, "abc");
  assert.match(calls[0], /--output-format json/);
  assert.match(calls[0], /--wait/);
});

for (const appName of ["Ferryx.app", "Ferryx-2026.1003.1.app"]) {
test(`recreateDmgFromApp: packages ${appName} as Ferryx.app`, () => {
  const tmp = mkdtempSync(join(tmpdir(), "ferryx-dmg-recreate-"));
  try {
    const fixture = createMacFinalizeFixture(tmp);
    writeFileSync(join(fixture.appPath, "Contents", "MacOS", "ferryx"), "macho:main+signed");
    const appPath = join(tmp, appName);
    cpSync(fixture.appPath, appPath, { recursive: true });
    const stagingDir = join(fixture.workspaceDir, "dmg-staging");

    const { volumeName } = recreateDmgFromApp({
      appPath,
      dmgPath: fixture.dmgPath,
      stagingDir,
      exec: fixture.exec,
    });

    assert.equal(volumeName, "Ferryx");
    const snapshot = JSON.parse(readFileSync(fixture.dmgPath, "utf8"));
    assert.equal(snapshot["Ferryx.app/Contents/MacOS/ferryx"], "macho:main+signed");
    assert.deepEqual([...new Set(Object.keys(snapshot).map((entry) => entry.split(/[\\/]/)[0]))].sort(), ["Applications", "Ferryx.app"]);
    assert.equal(readFileSync(join(appPath, "Contents", "MacOS", "ferryx"), "utf8"), "macho:main+signed");
    assert.equal(existsSync(stagingDir), false, "staging directory must be cleaned up");
    assert.match(
      fixture.calls.find((c) => c.startsWith("hdiutil create")),
      /-volname Ferryx .*-srcfolder .*dmg-staging/,
    );
  } finally {
    rmSync(tmp, { recursive: true, force: true });
  }
});
}

test("signUpdaterArtifact: fails closed when signing keys are absent from environment", async () => {
  const tmp = mkdtempSync(join(tmpdir(), "ferryx-test-sign-fail-"));
  try {
    const dummyFile = join(tmp, "artifact.AppImage");
    writeFileSync(dummyFile, "MOCK_APPIMAGE");

    const savedKey = process.env.TAURI_SIGNING_PRIVATE_KEY;
    const savedPath = process.env.TAURI_SIGNING_PRIVATE_KEY_PATH;
    delete process.env.TAURI_SIGNING_PRIVATE_KEY;
    delete process.env.TAURI_SIGNING_PRIVATE_KEY_PATH;

    try {
      await assert.rejects(
        () => signUpdaterArtifact({ artifactPath: dummyFile, repoDir: tmp }),
        /TAURI_SIGNING_PRIVATE_KEY or TAURI_SIGNING_PRIVATE_KEY_PATH required/,
      );
    } finally {
      if (savedKey !== undefined) process.env.TAURI_SIGNING_PRIVATE_KEY = savedKey;
      if (savedPath !== undefined) process.env.TAURI_SIGNING_PRIVATE_KEY_PATH = savedPath;
    }
  } finally {
    rmSync(tmp, { recursive: true, force: true });
  }
});

test("signUpdaterArtifact: signs artifact and validates signature against updater public key", async () => {
  function createMinisignTestKeys() {
    const { publicKey, privateKey } = generateKeyPairSync("ed25519");
    const rawPub = publicKey.export({ format: "der", type: "spki" }).subarray(12);
    const keyId = randomBytes(8);
    const keyIdHex = Buffer.from(keyId).reverse().toString("hex").toUpperCase();

    const pubBin = Buffer.concat([Buffer.from("Ed", "utf8"), keyId, rawPub]);
    const pubB64 = pubBin.toString("base64");
    const pubText = `untrusted comment: minisign public key ${keyIdHex}\n${pubB64}\n`;
    const pubWrapped = Buffer.from(pubText, "utf8").toString("base64");

    function signPayload(data, comment = "test trusted comment") {
      const dataBuf = Buffer.isBuffer(data) ? data : Buffer.from(data);
      const blakeHash = createHash("blake2b512").update(dataBuf).digest();
      const payloadSig = sign(null, blakeHash, privateKey);
      const sigBin = Buffer.concat([Buffer.from("ED", "utf8"), keyId, payloadSig]);
      const sigB64 = sigBin.toString("base64");

      const globalMsg = Buffer.concat([payloadSig, Buffer.from(comment, "utf8")]);
      const globalSig = sign(null, globalMsg, privateKey);
      const globalSigB64 = globalSig.toString("base64");

      return [
        "untrusted comment: signature from test key",
        sigB64,
        `trusted comment: ${comment}`,
        globalSigB64,
        "",
      ].join("\n");
    }

    return { pubWrapped, signPayload };
  }

  const tmp = mkdtempSync(join(tmpdir(), "ferryx-test-signer-"));
  try {
    mkdirSync(join(tmp, "src-tauri"), { recursive: true });
    const keys = createMinisignTestKeys();
    writeFileSync(
      join(tmp, "src-tauri", "tauri.conf.json"),
      JSON.stringify({ plugins: { updater: { pubkey: keys.pubWrapped } } }),
    );

    const artifactFile = join(tmp, "Ferryx_amd64.AppImage");
    writeFileSync(artifactFile, "REAL_APPIMAGE_BYTES");

    const mockSigner = join(tmp, "mock-tauri.mjs");
    writeFileSync(
      mockSigner,
      `#!/usr/bin/env node
import { writeFileSync, readFileSync } from "node:fs";
const target = process.argv[process.argv.length - 1];
const data = readFileSync(target);
const sig = ${JSON.stringify(keys.signPayload(Buffer.from("REAL_APPIMAGE_BYTES")))};
writeFileSync(target + ".sig", sig);
`,
    );
    chmodSync(mockSigner, 0o755);

    process.env.TAURI_SIGNING_PRIVATE_KEY = "MOCK_KEY";
    process.env.FERRYX_TAURI_BIN = mockSigner;

    await signUpdaterArtifact({
      artifactPath: artifactFile,
      repoDir: tmp,
    });

    const sigFile = `${artifactFile}.sig`;
    assert.ok(existsSync(sigFile), "Signature file must be created alongside artifact");
  } finally {
    delete process.env.TAURI_SIGNING_PRIVATE_KEY;
    delete process.env.FERRYX_TAURI_BIN;
    rmSync(tmp, { recursive: true, force: true });
  }
});


test("finalizeMacosBundle: bundled mhc binaries get the Developer ID signature, bun also gets its JIT entitlements", () => {
  const tmp = mkdtempSync(join(tmpdir(), "ferryx-mhc-sign-"));
  try {
    const fixture = createMacFinalizeFixture(tmp);
    const payload = join(fixture.appPath, "Contents", "Resources", "mhc", "aarch64-apple-darwin");
    const mhcFiles = ["mhc", "mhc-launcher", "lsp-daemon", "ast-grep-mcp", "omo-git-bash", "senpi-desktop-engine"];
    mkdirSync(join(payload, "mhc"), { recursive: true });
    mkdirSync(join(payload, "bun"), { recursive: true });
    for (const name of mhcFiles) writeFileSync(join(payload, "mhc", name), `macho:${name}`);
    writeFileSync(join(payload, "bun", "bun"), "macho:bun");

    finalizeMacosBundle({
      appPath: fixture.appPath,
      dmgPath: null,
      workspaceDir: fixture.workspaceDir,
      signingIdentity: "Developer ID Application: Indo Yoon (5DUM8WPB4C)",
      notaryProfile: "FerryxNotary",
      approveNotarization: true,
      exec: fixture.exec,
    });

    const signs = fixture.calls.filter((c) => c.startsWith("codesign --force"));
    const signFor = (file) => signs.find((c) => c.endsWith(file));
    for (const name of mhcFiles) {
      const call = signFor(join(payload, "mhc", name));
      assert.ok(call, `bundled ${name} is in the signed set`);
      assert.match(call, /--options runtime --timestamp --sign Developer ID Application: Indo Yoon \(5DUM8WPB4C\)/);
      assert.doesNotMatch(call, /--entitlements/, `${name} gets no entitlements`);
    }
    const fapBun = signFor(join(fixture.appPath, "Contents", "Resources", "fap", "aarch64-apple-darwin", "bun", "bun"));
    assert.ok(fapBun?.includes(`--entitlements ${BUN_ENTITLEMENTS}`), "the fap bun is signed with the JIT entitlements");
    const bun = signFor(join(payload, "bun", "bun"));
    assert.ok(bun, "bundled bun is in the signed set");
    assert.ok(bun.includes(`--entitlements ${BUN_ENTITLEMENTS}`), bun);
    assert.match(bun, /--options runtime --timestamp/);
    const outer = signs.find((c) => c.endsWith(fixture.appPath));
    assert.doesNotMatch(outer, /--entitlements/, "the outer app does not inherit bun's entitlements");
    const signedOrder = (file) => signs.findIndex((c) => c.endsWith(file));
    assert.ok(signedOrder(join(payload, "bun", "bun")) < signedOrder(fixture.appPath), "bun is sealed before the outer app");
  } finally {
    rmSync(tmp, { recursive: true, force: true });
  }
});

test("machoEntitlements: only Contents/Resources/mhc/<triple>/bun/bun gets the bun entitlements", () => {
  const app = "/b/Ferryx.app";
  assert.equal(machoEntitlements(app, `${app}/Contents/Resources/mhc/aarch64-apple-darwin/bun/bun`), BUN_ENTITLEMENTS);
  for (const other of [
    "/Contents/MacOS/ferryx",
    "/Contents/Resources/mhc/aarch64-apple-darwin/mhc/mhc",
    "/Contents/Resources/mhc/aarch64-apple-darwin/mhc/bun",
    "/Contents/Helpers/Ferryx Daemon.app/Contents/MacOS/ferryx",
  ]) {
    assert.equal(machoEntitlements(app, `${app}${other}`), null, other);
  }
  const plist = readFileSync(BUN_ENTITLEMENTS, "utf8");
  for (const key of [
    "com.apple.security.cs.allow-jit",
    "com.apple.security.cs.allow-unsigned-executable-memory",
    "com.apple.security.cs.disable-executable-page-protection",
    "com.apple.security.cs.disable-library-validation",
    "com.apple.security.cs.allow-dyld-environment-variables",
  ]) {
    assert.ok(plist.includes(`<key>${key}</key>`), key);
  }
});

test("remote builders: every release builds, stages and checks the LGPL FFmpeg payload first", () => {
  const plan = {
    commitSha: "5d5499806a1b207849778f488b4e3e7b821a751b",
    tag: "v2026.09.08.1", msixVersion: "2026.908.1.0", sourceDateEpoch: 1788868800,
    channels: { nsisMigration: true },
  };
  const args = { workspaceDir: "/tmp/run", plan, hostConfig: { root: "/srv/rel" } };
  const linux = createLinuxBuildScript(args);
  assert.match(linux, /FERRYX_FFMPEG_OPENH264=0 bash "\$source_dir\/scripts\/build-ffmpeg-lgpl\.sh"/);
  assert.match(linux, /stage-ffmpeg\.mjs" --target x86_64-unknown-linux-gnu --check/);
  assert.match(linux, /export FFMPEG_DIR="\$ffmpeg_prefix"/);
  assert.match(linux, /bun tauri build --bundles appimage,deb -c "\$ffmpeg_overlay"/);
  assert.doesNotMatch(linux, /^.*bun tauri build[^\n]*--features/m);
  assert.match(linux, /--features cli --bin ferryx-rd-client/);
  assert.ok(linux.indexOf("--check") < linux.indexOf("bun tauri build"), "payload check precedes the build");
  assert.match(linux, /dpkg-deb -c /);
  assert.match(linux, /grep 'usr\/lib\/Ferryx\/ffmpeg\/libavcodec/);
  for (const name of ["THIRD_PARTY_NOTICES.md", "abseil-cpp-20240722.0-LICENSE.txt"]) {
    assert.ok(linux.includes(`grep -F 'usr/lib/Ferryx/legal/${name}' <<<"$deb_listing" >/dev/null\n`), `the .deb must carry ${name}`);
  }
  assert.match(linux, /'\/srv\/rel\/ffmpeg-cache'/);

  const windows = createWindowsBuildScript(args);
  assert.match(windows, /\$ffmpegScript = Join-Path \$sourceDir 'scripts\/build-ffmpeg-lgpl\.sh'/);
  assert.match(windows, /& \$msysBash -l \$ffmpegRunner \$ffmpegScript \$ffmpegPrefix/);
  assert.doesNotMatch(windows, /msysBash -lc/, "a quoted bash -lc string loses its inner quotes in PowerShell 5.1");
  assert.match(windows, /vcvars64\.bat/);
  assert.match(windows, /stage-ffmpeg\.mjs'\) --target x86_64-pc-windows-msvc --prefix \$ffmpegPrefix --prune;/);
  assert.doesNotMatch(windows, /BtbN|openh264/i, "Windows FFmpeg comes from the pinned source build only");
  assert.ok(windows.indexOf("build-ffmpeg-lgpl.sh") < windows.indexOf("stage-ffmpeg.mjs"), "build precedes staging");
  assert.match(windows, /stage-ffmpeg\.mjs'\) --target x86_64-pc-windows-msvc --check; if \(\$LASTEXITCODE -ne 0\)/);
  assert.match(windows, /\$env:FFMPEG_DIR = Join-Path \$ffmpegPayload 'sdk'/);
  assert.match(windows, /bun tauri build --no-bundle;/);
  assert.match(windows, /-SkipSigning -FfmpegPayloadDir \$ffmpegPayload/);
  assert.match(windows, /bun tauri build --bundles nsis -c \$nsisConfigPath;/);
  assert.doesNotMatch(windows, /^.*bun tauri build[^\n]*--features/m);
  assert.match(windows, /--features cli --bin ferryx-rd-client/);
  assert.ok(windows.indexOf("--check") < windows.indexOf("tauri build"), "payload check precedes the build");
  // The Windows client cannot start without its FFmpeg DLLs beside it (0xC0000135 on a host with
  // no system FFmpeg), so the published artifact is a zip that must contain both.
  assert.match(windows, /\$rdStageDir = Join-Path \$workspace 'rd-client-zip'/);
  assert.match(windows, /Copy-Item -LiteralPath \$rdClient\[0\]\.FullName -Destination \(Join-Path \$rdStageDir 'ferryx-rd-client\.exe'\)/);
  assert.match(windows, /\$rdRuntimeDir = Join-Path \$ffmpegPayload 'runtime'/);
  assert.match(windows, /Get-ChildItem -Path \$rdRuntimeDir -Filter \$pattern -File/);
  assert.match(windows, /Compress-Archive -Path \(Join-Path \$rdStageDir '\*'\) -DestinationPath \$rdZip/);
  assert.match(windows, /ferryx-rd-client-windows-amd64\.zip/);
  // The archive is verified by reading it back, not by trusting the packer.
  assert.match(windows, /\[System\.IO\.Compression\.ZipFile\]::OpenRead\(\$rdZip\)/);
  assert.ok(windows.indexOf("Compress-Archive") < windows.indexOf("ZipFile]::OpenRead"), "the zip is read back after packing");
  // The DLLs live in the staged payload's runtime/ dir; a root-level glob shipped none of them.
  assert.doesNotMatch(windows, /Get-ChildItem -Path \$ffmpegPayload -Filter \$pattern/);
});

test("verifyMacosFfmpegBundle: fails closed on missing dylib, absolute install name or missing rpath", () => {
  const tmp = mkdtempSync(join(tmpdir(), "ferryx-mac-ffmpeg-"));
  try {
    const appPath = join(tmp, "Ferryx.app");
    const payloadDir = join(tmp, "payload");
    mkdirSync(join(appPath, "Contents", "Frameworks"), { recursive: true });
    mkdirSync(join(appPath, "Contents", "Resources", "ffmpeg-legal"), { recursive: true });
    mkdirSync(join(appPath, "Contents", "MacOS"), { recursive: true });
    mkdirSync(payloadDir, { recursive: true });
    writeFileSync(join(payloadDir, "stage.json"), JSON.stringify({
      runtime: { "libavutil.61.dylib": "a".repeat(64) },
      legal: { "SOURCE.txt": "b".repeat(64) },
    }));
    writeFileSync(join(appPath, "Contents", "Frameworks", "libavutil.61.dylib"), "dylib");
    writeFileSync(join(appPath, "Contents", "Resources", "ffmpeg-legal", "SOURCE.txt"), "src");
    const otool = ({ id = "@rpath/libavutil.61.dylib", rpath = "@executable_path/../Frameworks", dep = "@rpath/libavutil.61.dylib" } = {}) =>
      (command, args) => {
        if (command === "file") return { stdout: "Mach-O 64-bit dynamically linked shared library arm64" };
        assert.equal(command, "otool");
        if (args[0] === "-D") return { stdout: `${args[1]}:\n${id}\n` };
        if (args[0] === "-l") return { stdout: `cmd LC_RPATH\n path ${rpath} (offset 12)\n` };
        return { stdout: `${args[1]}:\n\t${dep} (compatibility version 61.0.0)\n` };
      };
    assert.deepEqual(verifyMacosFfmpegBundle({ appPath, payloadDir, exec: otool() }), ["libavutil.61.dylib"]);
    assert.throws(() => verifyMacosFfmpegBundle({ appPath, payloadDir, exec: otool({ id: "/opt/ffmpeg/lib/libavutil.61.dylib" }) }), /install name/);
    assert.throws(() => verifyMacosFfmpegBundle({ appPath, payloadDir, exec: otool({ rpath: "/usr/lib" }) }), /rpath/);
    assert.throws(() => verifyMacosFfmpegBundle({ appPath, payloadDir, exec: otool({ dep: "/opt/ffmpeg/lib/libavutil.61.dylib" }) }), /non-@rpath/);
    assert.throws(() => verifyMacosFfmpegBundle({ appPath, payloadDir, exec: otool({ dep: "/usr/lib/libSystem.B.dylib" }) }), /does not link FFmpeg/);
    rmSync(join(appPath, "Contents", "Frameworks", "libavutil.61.dylib"));
    assert.throws(() => verifyMacosFfmpegBundle({ appPath, payloadDir, exec: otool() }), /missing from the app bundle/);
  } finally {
    rmSync(tmp, { recursive: true, force: true });
  }
});

for (const [dir, file, message] of [
  ["keeper", "ferryx-ptykeeper", /carries Contents\/Resources\/keeper: the PTY keeper is retired/],
  ["helpers", "manifest.json", /carries Contents\/Resources\/helpers: the SSH remote helper is retired/],
]) {
  test(`finalizeMacosBundle: refuses a bundle that still carries the retired ${dir} payload`, () => {
    const tmp = mkdtempSync(join(tmpdir(), `ferryx-${dir}-retired-`));
    try {
      const fixture = createMacFinalizeFixture(tmp);
      const retiredDir = join(fixture.appPath, "Contents", "Resources", dir);
      mkdirSync(retiredDir, { recursive: true });
      writeFileSync(join(retiredDir, file), "retired-bytes");

      assert.throws(
        () =>
          finalizeMacosBundle({
            appPath: fixture.appPath,
            dmgPath: null,
            workspaceDir: fixture.workspaceDir,
            signingIdentity: "Developer ID Application: Indo Yoon (5DUM8WPB4C)",
            notaryProfile: "FerryxNotary",
            approveNotarization: true,
            exec: fixture.exec,
          }),
        message,
      );
      assert.equal(
        fixture.calls.some((c) => c.startsWith("codesign --force")),
        false,
        "a retired payload is refused before anything is signed",
      );
    } finally {
      rmSync(tmp, { recursive: true, force: true });
    }
  });
}

test("finalizeMacosBundle: a Developer ID release without the mic driver fails before signing; ad-hoc builds do not", () => {
  const tmp = mkdtempSync(join(tmpdir(), "ferryx-mic-required-"));
  try {
    const fixture = createMacFinalizeFixture(tmp, { micDriver: false });
    const args = { appPath: fixture.appPath, dmgPath: null, workspaceDir: fixture.workspaceDir, exec: fixture.exec };
    assert.throws(
      () =>
        finalizeMacosBundle({
          ...args,
          signingIdentity: "Developer ID Application: Indo Yoon (5DUM8WPB4C)",
          notaryProfile: "FerryxNotary",
          approveNotarization: true,
        }),
      /Refusing to produce a macOS release without the virtual microphone driver.*drivers\/macos\/signed/s,
    );
    assert.deepEqual(fixture.calls, [], "nothing is signed or submitted");

    // The fixture reports a Developer ID signature; an ad-hoc bundle reports Signature=adhoc.
    const adhocExec = (command, commandArgs, opts) =>
      command === "codesign" && commandArgs[0] === "-dv"
        ? { status: 0, stdout: "", stderr: "Signature=adhoc\n" }
        : fixture.exec(command, commandArgs, opts);
    finalizeMacosBundle({ ...args, signingIdentity: "-", exec: adhocExec });
    finalizeMacosBundle({ ...args, signingIdentity: null });
  } finally {
    rmSync(tmp, { recursive: true, force: true });
  }
});

test("finalizeMacosBundle: a Developer ID release without a license notice fails before signing", () => {
  for (const name of ["THIRD_PARTY_NOTICES.md", "abseil-cpp-20240722.0-LICENSE.txt"]) {
    const tmp = mkdtempSync(join(tmpdir(), "ferryx-notices-required-"));
    try {
      const fixture = createMacFinalizeFixture(tmp);
      rmSync(join(fixture.appPath, "Contents", "Resources", "legal", name));
      assert.throws(
        () =>
          finalizeMacosBundle({
            appPath: fixture.appPath,
            dmgPath: null,
            workspaceDir: fixture.workspaceDir,
            signingIdentity: "Developer ID Application: Indo Yoon (5DUM8WPB4C)",
            notaryProfile: "FerryxNotary",
            approveNotarization: true,
            exec: fixture.exec,
          }),
        (error) => error.message.includes("without its license notices") && error.message.includes(name),
      );
      assert.deepEqual(fixture.calls, [], "nothing is signed or submitted");
    } finally {
      rmSync(tmp, { recursive: true, force: true });
    }
  }
});

test("finalizeMacosBundle: refuses a signed release that skips notarization", () => {
  // A Developer ID build without a notarization ticket is rejected by Gatekeeper on end-user
  // machines, so shipping one is a green build whose artifacts nobody can open. Ad-hoc bundles
  // (identity '-') are never distributed and must keep sealing without a submission.
  const tmp = mkdtempSync(join(tmpdir(), "ferryx-notarize-required-"));
  try {
    const fixture = createMacFinalizeFixture(tmp);
    assert.throws(
      () =>
        finalizeMacosBundle({
          appPath: fixture.appPath,
          dmgPath: null,
          workspaceDir: fixture.workspaceDir,
          signingIdentity: "Developer ID Application: Indo Yoon (5DUM8WPB4C)",
          approveNotarization: false,
          exec: fixture.exec,
        }),
      /Refusing to produce an unnotarized macOS release/,
    );
    assert.throws(
      () =>
        finalizeMacosBundle({
          appPath: fixture.appPath,
          dmgPath: null,
          workspaceDir: fixture.workspaceDir,
          signingIdentity: "Developer ID Application: Indo Yoon (5DUM8WPB4C)",
          approveNotarization: true,
          exec: fixture.exec,
        }),
      /no notaryProfile is configured/,
    );
  } finally {
    rmSync(tmp, { recursive: true, force: true });
  }
});

test("packageMacosCliBundle: signs bundled FFmpeg dylibs, ferryx-cli, and Ferryx Daemon.app before archiving and supports Intel amd64 without FFmpeg", () => {
  const tmp = mkdtempSync(join(tmpdir(), "ferryx-mac-cli-bundle-"));
  try {
    const cliPath = join(tmp, "ferryx-cli");
    const runtimeDir = join(tmp, "runtime");
    const stageDir = join(tmp, "stage");
    const outArchivePath = join(tmp, "ferryx-cli-darwin-arm64.tar.gz");
    writeFileSync(cliPath, "MAC_CLI_BIN");
    mkdirSync(runtimeDir, { recursive: true });
    writeFileSync(join(runtimeDir, "libavcodec.63.dylib"), "AVCODEC");
    writeFileSync(join(runtimeDir, "libavutil.61.dylib"), "AVUTIL");
    symlinkSync("libavcodec.63.dylib", join(runtimeDir, "libavcodec.dylib"));

    const calls = [];
    let plistInsideStage = null;
    const mockExec = (command, args) => {
      calls.push({ command, args });
      if (command === "tar") {
        plistInsideStage = readFileSync(join(stageDir, "Ferryx Daemon.app", "Contents", "Info.plist"), "utf8");
        writeFileSync(outArchivePath, "TAR_BYTES");
      }
      return { status: 0, stdout: "", stderr: "" };
    };

    packageMacosCliBundle({
      cliPath,
      ffmpegRuntimeDir: runtimeDir,
      outArchivePath,
      stageDir,
      signingIdentity: "Developer ID Application: Indo Yoon (5DUM8WPB4C)",
      version: "2026.1216.1",
      exec: mockExec,
    });

    const signedTargets = calls
      .filter((c) => c.command === "codesign" && c.args.includes("--sign"))
      .map((c) => {
        assert.ok(c.args.includes("--options") && c.args.includes("runtime"), "must use hardened runtime");
        assert.ok(c.args.includes("--timestamp"), "Developer ID signing must include secure timestamp");
        return c.args[c.args.length - 1];
      });
    assert.equal(signedTargets.length, 4, "must sign both real dylibs, ferryx-cli, and Ferryx Daemon.app");
    assert.ok(signedTargets[0].endsWith("ffmpeg/libavcodec.63.dylib"));
    assert.ok(signedTargets[1].endsWith("ffmpeg/libavutil.61.dylib"));
    assert.ok(signedTargets[2].endsWith("/ferryx-cli"));
    assert.ok(signedTargets[3].endsWith("/Ferryx Daemon.app"));

    const verifyCalls = calls.filter((c) => c.command === "codesign" && c.args.includes("--verify"));
    assert.equal(verifyCalls.length, 2, "must strictly verify both ferryx-cli and Ferryx Daemon.app");
    assert.ok(verifyCalls[0].args.at(-1).endsWith("/ferryx-cli"));
    assert.ok(verifyCalls[1].args.at(-1).endsWith("/Ferryx Daemon.app"));
    const lastVerifyIdx = calls.findLastIndex((c) => c.command === "codesign" && c.args.includes("--verify"));
    const tarIdx = calls.findIndex((c) => c.command === "tar");
    assert.ok(lastVerifyIdx > 0 && tarIdx > lastVerifyIdx, "codesign --verify must run before tar");
    assert.deepEqual(calls[tarIdx].args.slice(-3), ["ferryx-cli", "ffmpeg", "Ferryx Daemon.app"]);
    assert.match(plistInsideStage, /<key>CFBundleIdentifier<\/key>\s*<string>com\.ferryx\.app\.daemon<\/string>/);
    assert.match(plistInsideStage, /<key>CFBundleShortVersionString<\/key>\s*<string>2026\.1216\.1<\/string>/);
    assert.equal(existsSync(stageDir), false, "temporary stage dir must be cleaned up");

    // Intel darwin-amd64 builds without FFmpeg (`ffmpegRuntimeDir: null`) still ship signed Ferryx Daemon.app.
    const intelCalls = [];
    const intelArchive = join(tmp, "ferryx-cli-darwin-amd64.tar.gz");
    packageMacosCliBundle({
      cliPath,
      ffmpegRuntimeDir: null,
      outArchivePath: intelArchive,
      stageDir,
      signingIdentity: "Developer ID Application: Indo Yoon (5DUM8WPB4C)",
      version: "2026.1216.1",
      exec: (command, args) => {
        intelCalls.push({ command, args });
        if (command === "tar") writeFileSync(intelArchive, "INTEL_TAR");
        return { status: 0, stdout: "", stderr: "" };
      },
    });
    const intelSigned = intelCalls
      .filter((c) => c.command === "codesign" && c.args.includes("--sign"))
      .map((c) => c.args.at(-1));
    assert.equal(intelSigned.length, 2, "Intel bundle signs ferryx-cli and Ferryx Daemon.app only");
    assert.ok(intelSigned[0].endsWith("/ferryx-cli"));
    assert.ok(intelSigned[1].endsWith("/Ferryx Daemon.app"));
    const intelTar = intelCalls.find((c) => c.command === "tar");
    assert.deepEqual(intelTar.args.slice(-2), ["ferryx-cli", "Ferryx Daemon.app"]);
    assert.ok(!intelTar.args.includes("ffmpeg"), "Intel bundle must not archive ffmpeg");

    const emptyRuntime = join(tmp, "empty-runtime");
    mkdirSync(emptyRuntime, { recursive: true });
    assert.throws(
      () =>
        packageMacosCliBundle({
          cliPath,
          ffmpegRuntimeDir: emptyRuntime,
          outArchivePath,
          stageDir,
          signingIdentity: "-",
          version: "2026.1216.1",
          exec: mockExec,
        }),
      /has no dylibs/,
    );
    assert.throws(
      () =>
        packageMacosCliBundle({
          cliPath,
          ffmpegRuntimeDir: null,
          outArchivePath,
          stageDir,
          signingIdentity: null,
          version: "2026.1216.1",
          exec: mockExec,
        }),
      /requires signingIdentity/,
    );
    assert.throws(
      () =>
        packageMacosCliBundle({
          cliPath,
          ffmpegRuntimeDir: null,
          outArchivePath,
          stageDir,
          signingIdentity: "-",
          version: "",
          exec: mockExec,
        }),
      /requires a non-empty version/,
    );
  } finally {
    rmSync(tmp, { recursive: true, force: true });
  }
});

test("resolveBuildTimeouts: defaults build timeout to 3 hours, honours host buildTimeoutMinutes and env override, and keeps transfer/staging short", () => {
  const noWait = { FERRYX_RELEASE_FOREIGN_BUILD_WAIT_MINUTES: "0" };
  assert.equal(DEFAULT_BUILD_TIMEOUT_MS, 3 * 60 * 60 * 1000);
  assert.equal(DEFAULT_TRANSFER_TIMEOUT_MS, 5 * 60 * 1000);
  assert.equal(DEFAULT_STAGING_TIMEOUT_MS, 60 * 1000);

  assert.deepEqual(
    resolveBuildTimeouts({ hostConfig: { platform: "win32" }, env: noWait }),
    {
      buildTimeoutMs: 10800000,
      transferTimeoutMs: 300000,
      stagingTimeoutMs: 60000,
    }
  );

  assert.deepEqual(
    resolveBuildTimeouts({ hostConfig: { platform: "win32", buildTimeoutMinutes: 240 }, env: noWait }),
    {
      buildTimeoutMs: 14400000,
      transferTimeoutMs: 300000,
      stagingTimeoutMs: 60000,
    }
  );

  assert.deepEqual(
    resolveBuildTimeouts({
      hostConfig: { platform: "win32", buildTimeoutMinutes: 240 },
      env: { ...noWait, FERRYX_BUILD_TIMEOUT_MS: "5400000" },
    }),
    {
      buildTimeoutMs: 5400000,
      transferTimeoutMs: 300000,
      stagingTimeoutMs: 60000,
    }
  );

  assert.deepEqual(
    resolveBuildTimeouts({
      hostConfig: { platform: "win32", buildTimeoutMinutes: 240 },
      timeoutMs: 15000,
      env: { ...noWait, FERRYX_BUILD_TIMEOUT_MS: "5400000" },
    }),
    {
      buildTimeoutMs: 15000,
      transferTimeoutMs: 15000,
      stagingTimeoutMs: 15000,
    }
  );
});

test("resolveBuildTimeouts: extends only the build timeout by both pre-compile waits so waiting never eats compile time", () => {
  // The generated script may wait up to the cap for another release's cargo-target lock and then
  // up to the cap again for foreign cargo/rustc before its first compile.
  assert.deepEqual(resolveBuildTimeouts({ hostConfig: { platform: "darwin" }, env: {} }), {
    buildTimeoutMs: DEFAULT_BUILD_TIMEOUT_MS + 2 * 60 * 60 * 1000,
    transferTimeoutMs: DEFAULT_TRANSFER_TIMEOUT_MS,
    stagingTimeoutMs: DEFAULT_STAGING_TIMEOUT_MS,
  });
  assert.deepEqual(
    resolveBuildTimeouts({
      hostConfig: { platform: "linux", buildTimeoutMinutes: 240 },
      env: { FERRYX_RELEASE_FOREIGN_BUILD_WAIT_MINUTES: "90", FERRYX_BUILD_TIMEOUT_MS: "5400000" },
    }),
    { buildTimeoutMs: 5400000 + 2 * 90 * 60 * 1000, transferTimeoutMs: 300000, stagingTimeoutMs: 60000 },
  );
  assert.deepEqual(
    resolveBuildTimeouts({ hostConfig: {}, timeoutMs: 15000, env: { FERRYX_RELEASE_FOREIGN_BUILD_WAIT_MINUTES: "1" } }),
    { buildTimeoutMs: 15000 + 2 * 60 * 1000, transferTimeoutMs: 15000, stagingTimeoutMs: 15000 },
    "transfers and staging keep the compile budget's bound",
  );
  assert.throws(
    () => resolveBuildTimeouts({ hostConfig: {}, env: { FERRYX_RELEASE_FOREIGN_BUILD_WAIT_MINUTES: "soon" } }),
    /FERRYX_RELEASE_FOREIGN_BUILD_WAIT_MINUTES must be a non-negative number/,
  );
});

test("buildHost: writes $RUN/logs/maho-win-build.log and keeps remote stderr tail when maho-win build fails", async () => {
  const tmp = mkdtempSync(join(tmpdir(), "ferryx-buildhost-win-log-"));
  const savedSsh = process.env.FERRYX_SSH_COMMAND;
  const savedScp = process.env.FERRYX_SCP_COMMAND;
  try {
    const runDir = join(tmp, "run");
    mkdirSync(join(runDir, "bundles"), { recursive: true });
    writeFileSync(join(runDir, "bundles", "source.bundle"), "FIXTURE_SOURCE");
    writeFileSync(join(runDir, "bundles", "ghostty.bundle"), "FIXTURE_GHOSTTY");
    writeFileSync(
      join(runDir, "plan.json"),
      JSON.stringify({
        schemaVersion: 1,
        runId: "rel-run-win-log-1",
        repo: "Indosaram/ferryx",
        commitSha: "5d5499806a1b207849778f488b4e3e7b821a751b",
        tag: "v2026.09.08.1",
        appVersion: "2026.908.1",
        msixVersion: "2026.908.1.0",
        channels: { store: true, nsisMigration: false },
        requiredTargets: ["darwin-aarch64", "linux-x86_64"],
        toolchains: { node: ">=22.0.0", bun: ">=1.4.0", zig: "0.17.0" },
        sourceDateEpoch: 1788868800,
        createdAt: "2026-09-08T12:00:00.000Z",
      })
    );

    const countFile = join(tmp, "ssh-count.txt");
    const fakeScp = join(tmp, "scp");
    const fakeSsh = join(tmp, "ssh");
    writeFileSync(fakeScp, "#!/usr/bin/env node\nprocess.exit(0);\n", "utf8");
    chmodSync(fakeScp, 0o755);
    writeFileSync(
      fakeSsh,
      `#!/usr/bin/env node
const fs = require("node:fs");
const countFile = ${JSON.stringify(countFile)};
const count = fs.existsSync(countFile) ? Number(fs.readFileSync(countFile, "utf8")) + 1 : 1;
fs.writeFileSync(countFile, String(count));
// Call 1: workspace existence check; Call 2: mkdir workspace; Call 3: build script
if (count < 3) process.exit(0);
process.stdout.write("WIN_BUILD_STDOUT_MARKER\\n");
process.stderr.write("error[E0308]: mismatched types in windows build\\n");
process.exit(1);
`,
      "utf8"
    );
    chmodSync(fakeSsh, 0o755);

    process.env.FERRYX_SSH_COMMAND = fakeSsh;
    process.env.FERRYX_SCP_COMMAND = fakeScp;

    const config = {
      schemaVersion: 1,
      repository: tmp,
      ghosttyRepository: tmp,
      repo: "Indosaram/ferryx",
      hosts: {
        "maho-win": {
          platform: "win32",
          ssh: "maho-win",
          root: "C:/Users/sook/ferryx-releases",
          minFreeBytes: 1024,
          buildTimeoutMinutes: 180,
        },
      },
    };

    let caught = null;
    try {
      await buildHost({ hostName: "maho-win", config, runDir });
    } catch (err) {
      caught = err;
    }

    assert.ok(caught, "Expected maho-win build failure to reject");
    assert.equal(caught.name, "ProcessExecutionError");
    assert.doesNotMatch(caught.message, /Failed to stage the host script/);
    assert.match(caught.message, /error\[E0308\]: mismatched types in windows build/);
    const expectedLog = join(runDir, "logs", "maho-win-build.log");
    assert.ok(caught.message.includes(expectedLog));
    assert.ok(existsSync(expectedLog), "build log file must exist under $RUN/logs/");
    const logText = readFileSync(expectedLog, "utf8");
    assert.match(logText, /WIN_BUILD_STDOUT_MARKER/);
    assert.match(logText, /error\[E0308\]: mismatched types in windows build/);
  } finally {
    if (savedSsh === undefined) delete process.env.FERRYX_SSH_COMMAND;
    else process.env.FERRYX_SSH_COMMAND = savedSsh;
    if (savedScp === undefined) delete process.env.FERRYX_SCP_COMMAND;
    else process.env.FERRYX_SCP_COMMAND = savedScp;
    rmSync(tmp, { recursive: true, force: true });
  }
});

test("importMacosPrebuilt: takes a build-host compile for this plan and refuses any other identity", { skip: process.platform !== "darwin" }, () => {
  const tmp = mkdtempSync(join(tmpdir(), "ferryx-macos-prebuilt-"));
  try {
    const plan = { commitSha: "a".repeat(40), tag: "v2026.1203.1", appVersion: "2026.1203.1", sourceDateEpoch: 1796274505 };
    const prebuilt = join(tmp, "prebuilt");
    mkdirSync(join(prebuilt, "release"), { recursive: true });
    // A real single-slice arm64 Mach-O: system binaries such as /usr/bin/true are arm64e.
    const main = join(tmp, "main.c");
    writeFileSync(main, "int main(void) { return 0; }\n");
    for (const name of ["ferryx", "ferryx-cli", "ferryx-rd-client"]) {
      execFileSync("cc", ["-arch", "arm64", main, "-o", join(prebuilt, "release", name)]);
      mkdirSync(join(prebuilt, "dsyms", `${name}.dSYM`), { recursive: true });
    }
    execFileSync("cc", ["-arch", "x86_64", main, "-o", join(prebuilt, "release", "ferryx-cli-x86_64")]);
    mkdirSync(join(prebuilt, "dsyms", "ferryx-cli-x86_64.dSYM"), { recursive: true });
    mkdirSync(join(prebuilt, "bundle", "macos", "Ferryx.app", "Contents", "MacOS"), { recursive: true });
    writeFileSync(join(prebuilt, "bundle", "macos", "Ferryx.app", "Contents", "MacOS", "ferryx"), "app");
    mkdirSync(join(prebuilt, "ffmpeg-payload", "aarch64-apple-darwin", "runtime"), { recursive: true });
    writeFileSync(join(prebuilt, "ffmpeg-payload", "aarch64-apple-darwin", "stage.json"), "{}");
    const receipt = { commit: plan.commitSha, tag: plan.tag, appVersion: plan.appVersion, sourceDateEpoch: plan.sourceDateEpoch, toolchains: { rust: "1.92.0", bun: "1.4.2", zig: "0.17.0", node: "26.0.0" } };
    const writeReceipt = (value) => writeFileSync(join(prebuilt, "prebuilt-receipt.json"), JSON.stringify(value));
    const source = join(tmp, "source");
    const rel = join(tmp, "target", "aarch64-apple-darwin", "release");
    const intelRel = join(tmp, "target", "x86_64-apple-darwin", "release");

    writeReceipt(receipt);
    importMacosPrebuilt({ prebuiltDir: prebuilt, plan, isolatedSource: source, aarch64Rel: rel, x86_64Rel: intelRel });
    for (const name of ["ferryx", "ferryx-cli", "ferryx-rd-client"]) {
      assert.ok(existsSync(join(rel, name)), `${name} is staged where the macbook stage reads it`);
    }
    assert.ok(existsSync(join(intelRel, "ferryx-cli")), "the Intel ferryx-cli is staged where the macbook stage reads it");
    assert.equal(readFileSync(join(rel, "bundle", "macos", "Ferryx.app", "Contents", "MacOS", "ferryx"), "utf8"), "app");
    assert.ok(existsSync(join(source, "src-tauri", "resources", "ffmpeg", "payload", "aarch64-apple-darwin", "stage.json")));

    for (const [key, value] of [["commit", "b".repeat(40)], ["tag", "v2026.1203.2"], ["appVersion", "2026.1203.2"], ["sourceDateEpoch", 1]]) {
      writeReceipt({ ...receipt, [key]: value });
      assert.throws(
        () => importMacosPrebuilt({ prebuiltDir: prebuilt, plan, isolatedSource: source, aarch64Rel: rel, x86_64Rel: intelRel }),
        new RegExp(`macOS prebuilt ${key} is`),
      );
    }
    writeReceipt(receipt);
    rmSync(join(prebuilt, "dsyms", "ferryx-cli.dSYM"), { recursive: true });
    assert.throws(
      () => importMacosPrebuilt({ prebuiltDir: prebuilt, plan, isolatedSource: source, aarch64Rel: rel, x86_64Rel: intelRel }),
      /dSYM missing for ferryx-cli/,
    );
    mkdirSync(join(prebuilt, "dsyms", "ferryx-cli.dSYM"), { recursive: true });
    // An arm64 build in the Intel slot is refused rather than shipped as ferryx-cli-darwin-amd64.
    cpSync(join(prebuilt, "release", "ferryx-cli"), join(prebuilt, "release", "ferryx-cli-x86_64"));
    assert.throws(
      () => importMacosPrebuilt({ prebuiltDir: prebuilt, plan, isolatedSource: source, aarch64Rel: rel, x86_64Rel: intelRel }),
      /must contain only x86_64/,
    );
    execFileSync("cc", ["-arch", "x86_64", main, "-o", join(prebuilt, "release", "ferryx-cli-x86_64")]);
    rmSync(join(prebuilt, "ffmpeg-payload"), { recursive: true });
    assert.throws(
      () => importMacosPrebuilt({ prebuiltDir: prebuilt, plan, isolatedSource: source, aarch64Rel: rel, x86_64Rel: intelRel }),
      /FFmpeg payload missing/,
    );
  } finally {
    rmSync(tmp, { recursive: true, force: true });
  }
});

test("requireMacosSigningIdentity: a macOS release without a signing identity fails instead of signing ad-hoc", () => {
  for (const hostConfig of [{ platform: "darwin" }, { platform: "darwin", signingIdentity: null }, { platform: "darwin", signingIdentity: "" }]) {
    assert.throws(() => requireMacosSigningIdentity("macbook", hostConfig), /Host 'macbook' has no signingIdentity/);
  }
  const developerId = "Developer ID Application: Indo Yoon (5DUM8WPB4C)";
  assert.equal(requireMacosSigningIdentity("macbook", { platform: "darwin", signingIdentity: developerId }), developerId);
  // An explicit ad-hoc QA build still works.
  assert.equal(requireMacosSigningIdentity("macbook", { platform: "darwin", signingIdentity: "-" }), "-");
});

test("buildHost: the real macOS dispatch takes its identity from requireMacosSigningIdentity, with no ad-hoc fallback", () => {
  const source = readFileSync(new URL("./lib/release-platforms.mjs", import.meta.url), "utf8");
  const dispatch = source.slice(source.indexOf("// Real build dispatch"));
  assert.match(dispatch, /if \(hostName === "macbook"\) \{\s*const macSigningIdentity = requireMacosSigningIdentity\(hostName, hostConfig\);/);
  assert.doesNotMatch(source, /signingIdentity \?\? "-"/);
});

test("macOS release build commands compile ferryx-account and ferryx-relay from their standalone crates", () => {
  const platformsSource = readFileSync(new URL("./lib/release-platforms.mjs", import.meta.url), "utf8");
  const prebuiltSource = readFileSync(new URL("./release-macos-prebuilt.sh", import.meta.url), "utf8");
  assert.match(platformsSource, /join\(isolatedSource, "crates", "ferryx-account", "Cargo\.toml"\)/);
  assert.match(platformsSource, /join\(isolatedSource, "crates", "ferryx-relay", "Cargo\.toml"\)/);
  assert.doesNotMatch(platformsSource, /"--features",\s*"server"/);
  assert.match(prebuiltSource, /cargo build --manifest-path crates\/ferryx-account\/Cargo\.toml --release --target "\$triple" --bin ferryx-account/);
  assert.match(prebuiltSource, /cargo build --manifest-path crates\/ferryx-relay\/Cargo\.toml --release --target "\$triple" --bin ferryx-relay/);
  assert.doesNotMatch(prebuiltSource, /--features\s+server/);
});
