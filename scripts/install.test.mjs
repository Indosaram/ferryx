import { afterEach, expect, test } from "bun:test";
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { chmodSync, existsSync, mkdtempSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const INSTALL_SH = join(dirname(fileURLToPath(import.meta.url)), "install.sh");
const ARTIFACT = "ferryx-cli-linux-amd64";

const sandboxes = [];
afterEach(() => {
  while (sandboxes.length) rmSync(sandboxes.pop(), { recursive: true, force: true });
});

// A payload the installer accepts on linux/amd64: its first 20 bytes must be a 64-bit
// little-endian ELF with e_machine 0x3e, and the "--help" self-check must then exit 0. A real
// x86_64 ELF is the only payload that satisfies both on Linux, because bash declines its
// ENOEXEC script fallback for anything carrying ELF magic (exit 126, "cannot execute binary
// file"). So copy the host's own /bin/true when it is one, and fall back to the synthetic
// header-plus-script that only the shells with the ENOEXEC fallback (macOS) can run.
function fakeLinuxAmd64Binary(exitCode = 0) {
  if (exitCode !== 0 && process.platform === "linux") return exitingElf(exitCode);
  for (const candidate of ["/bin/true", "/usr/bin/true"]) {
    let bytes;
    try {
      bytes = readFileSync(candidate);
    } catch {
      continue;
    }
    if (
      bytes.length >= 20 &&
      bytes[0] === 0x7f && bytes.toString("latin1", 1, 4) === "ELF" &&
      bytes[4] === 2 && bytes[5] === 1 &&
      (bytes[16] | (bytes[17] << 8)) >>> 0 >= 2 && (bytes[16] | (bytes[17] << 8)) >>> 0 <= 3 &&
      (bytes[18] | (bytes[19] << 8)) === 0x3e
    ) {
      return bytes;
    }
  }
  const header = Buffer.from([
    0x7f, 0x45, 0x4c, 0x46, 0x02, 0x01, 0x0a, 0x23, 0x23, 0x23, 0x23, 0x23, 0x23, 0x23, 0x23, 0x23,
    0x02, 0x00, 0x3e, 0x00,
  ]);
  return Buffer.concat([header, Buffer.from(`\nexit ${exitCode}\n`)]);
}

// The smallest static x86_64 executable that calls exit(exitCode): one ELF header, one program
// header and three instructions.
function exitingElf(exitCode) {
  const image = Buffer.alloc(132);
  image.set([0x7f, 0x45, 0x4c, 0x46, 2, 1, 1]);
  image.writeUInt16LE(2, 16); // e_type: executable
  image.writeUInt16LE(0x3e, 18); // e_machine: x86_64
  image.writeUInt32LE(1, 20); // e_version
  image.writeBigUInt64LE(0x400078n, 24); // e_entry
  image.writeBigUInt64LE(64n, 32); // e_phoff
  image.writeUInt16LE(64, 52); // e_ehsize
  image.writeUInt16LE(56, 54); // e_phentsize
  image.writeUInt16LE(1, 56); // e_phnum
  image.writeUInt32LE(1, 64); // p_type: load
  image.writeUInt32LE(5, 68); // p_flags: read, execute
  image.writeBigUInt64LE(0x400000n, 80); // p_vaddr
  image.writeBigUInt64LE(0x400000n, 88); // p_paddr
  image.writeBigUInt64LE(132n, 96); // p_filesz
  image.writeBigUInt64LE(132n, 104); // p_memsz
  image.writeBigUInt64LE(0x1000n, 112); // p_align
  // mov edi, exitCode; mov eax, 60 (exit); syscall
  image.set([0xbf, exitCode, 0, 0, 0, 0xb8, 60, 0, 0, 0, 0x0f, 0x05], 120);
  return image;
}

function sha256(bytes) {
  return createHash("sha256").update(bytes).digest("hex");
}

// Builds a sandbox: PATH shims for uname and curl, and a fixture dir served via file:// URLs.
// The curl shim maps every requested URL to file://<fixtures>/<basename>, so the relay and the
// GitHub release resolve to the same fixture bytes.
function sandbox({ arch, binary, sums, os = "Linux", artifact = ARTIFACT }) {
  const root = mkdtempSync(join(tmpdir(), "ferryx-install-test-"));
  sandboxes.push(root);
  const bin = join(root, "shim");
  const fixtures = join(root, "fixtures");
  const installDir = join(root, "prefix", "bin");
  mkdirSync(bin);
  mkdirSync(fixtures);

  writeFileSync(
    join(bin, "uname"),
    `#!/bin/sh\ncase "$1" in\n  -s) echo ${os} ;;\n  -m) echo ${arch} ;;\n  *) echo ${os} ;;\nesac\n`,
  );
  writeFileSync(
    join(bin, "curl"),
    [
      "#!/bin/sh",
      "out=''",
      "url=''",
      "while [ \"$#\" -gt 0 ]; do",
      "  case \"$1\" in",
      "    -o) out=\"$2\"; shift 2 ;;",
      "    -*) shift ;;",
      "    *) url=\"$1\"; shift ;;",
      "  esac",
      "done",
      `printf '%s\\n' "$url" >> "${root}/requests"`,
      'url="${url%%\\?*}"',
      `exec /usr/bin/curl -fsS "file://${fixtures}/\${url##*/}" -o "$out"`,
      "",
    ].join("\n"),
  );
  chmodSync(join(bin, "uname"), 0o755);
  chmodSync(join(bin, "curl"), 0o755);

  if (binary) writeFileSync(join(fixtures, artifact), binary);
  if (sums !== undefined) writeFileSync(join(fixtures, "SHA256SUMS"), sums);

  return { root, bin, installDir };
}

async function runInstaller({ bin, installDir, version, up = false, args = [], extraEnv = {} }) {
  const proc = Bun.spawn(["sh", INSTALL_SH, ...(up ? [] : ["--no-up"]), ...args], {
    env: {
      PATH: `${bin}:/usr/bin:/bin:/usr/sbin:/sbin`,
      HOME: installDir,
      FERRYX_INSTALL_DIR: installDir,
      ...(version ? { FERRYX_VERSION: version } : {}),
      ...extraEnv,
    },
    stdin: "ignore",
    stdout: "pipe",
    stderr: "pipe",
  });
  const [stdout, stderr, code] = await Promise.all([
    new Response(proc.stdout).text(),
    new Response(proc.stderr).text(),
    proc.exited,
  ]);
  return { code, stdout, stderr };
}

for (const [os, arch] of [["Linux", "riscv64"], ["Darwin", "x86_64"]]) {
  test(`${os} ${arch} has no prebuilt ferryx-cli: exits 2 and points to the source build`, async () => {
    const box = sandbox({ os, arch });
    const result = await runInstaller(box);
    expect(result.code).toBe(2);
    expect(result.stderr).toContain(
      `${os} ${arch} has no prebuilt ferryx-cli; build from source: https://github.com/Indosaram/ferryx/blob/main/CONTRIBUTING.md#build-prerequisites`,
    );
    expect(existsSync(join(box.installDir, "ferryx-cli"))).toBe(false);
  });
}

// The first 20 bytes the installer's header gate reads: a 64-bit little-endian ELF executable with
// the given e_machine, or a thin 64-bit Mach-O executable with the given cputype.
const elfHeader = (machine) =>
  Buffer.from([0x7f, 0x45, 0x4c, 0x46, 0x02, 0x01, 0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x02, 0x00, machine, 0x00]);
const machoHeader = (cputype) =>
  Buffer.from([0xcf, 0xfa, 0xed, 0xfe, cputype, 0, 0, 0x01, 0x03, 0, 0, 0, 0x02, 0, 0, 0, 0, 0, 0, 0]);

// These hosts cannot run the target binary, so the cases stop at what the installer decides before
// executing it: which asset it asks for, and whether that asset's header is this platform's.
for (const { os, archs, artifact, native, foreign, platform } of [
  { os: "Linux", archs: ["aarch64", "arm64"], artifact: "ferryx-cli-linux-arm64", native: elfHeader(0xb7), foreign: elfHeader(0x3e), platform: "linux/arm64" },
  { os: "Darwin", archs: ["arm64"], artifact: "ferryx-cli-darwin-arm64", native: machoHeader(0x0c), foreign: machoHeader(0x07), platform: "darwin/arm64" },
]) {
  for (const arch of archs) {
    test(`${os} ${arch} downloads ${artifact} and accepts its header`, async () => {
      const box = sandbox({ os, arch, artifact, binary: native, sums: `${sha256(native)}  ${artifact}\n` });
      const result = await runInstaller(box);
      expect(result.stdout).toContain(`SHA256 verified: ${sha256(native)}`);
      const requests = readFileSync(join(box.root, "requests"), "utf8").trim().split("\n");
      expect(requests).toContain(`https://relay.ferryx.dev/download/${artifact}`);
    });

    test(`${os} ${arch} refuses a ${artifact} built for another architecture`, async () => {
      const box = sandbox({ os, arch, artifact, binary: foreign, sums: `${sha256(foreign)}  ${artifact}\n` });
      const result = await runInstaller(box);
      expect(result.code).toBe(1);
      expect(result.stdout).toContain(`Skipping: artifact is not a ${platform} executable`);
      expect(existsSync(join(box.installDir, "ferryx-cli"))).toBe(false);
    });
  }
}

test("Linux x86_64 with a matching checksum installs the binary", async () => {
  const binary = fakeLinuxAmd64Binary();
  const box = sandbox({
    arch: "x86_64",
    binary,
    sums: `${sha256(Buffer.from("other"))}  ferryx-cli-darwin-arm64\n${sha256(binary)}  ${ARTIFACT}\n`,
  });
  const result = await runInstaller(box);
  expect(result.stderr).toBe("");
  expect(result.code).toBe(0);
  expect(result.stdout).toContain(`SHA256 verified: ${sha256(binary)}`);
  expect(existsSync(join(box.installDir, "ferryx-cli"))).toBe(true);
});

test("Linux x86_64 with a mismatched checksum exits non-zero and installs nothing", async () => {
  const binary = fakeLinuxAmd64Binary();
  const box = sandbox({ arch: "x86_64", binary, sums: `${sha256(Buffer.from("corrupted"))}  ${ARTIFACT}\n` });
  const result = await runInstaller(box);
  expect(result.code).not.toBe(0);
  expect(result.stderr).toContain("matched the SHA256SUMS");
  expect(existsSync(join(box.installDir, "ferryx-cli"))).toBe(false);
});

test("without a terminal or a key the install succeeds and prints every way to link the machine", async () => {
  const binary = fakeLinuxAmd64Binary();
  const box = sandbox({ arch: "x86_64", binary, sums: `${sha256(binary)}  ${ARTIFACT}\n` });
  const result = await runInstaller({ ...box, up: true });
  expect(result.code).toBe(0);
  expect(result.stdout).not.toContain("--> Running: ferryx-cli up");
  const cli = join(box.installDir, "ferryx-cli");
  const origin = "--origin https://relay.ferryx.dev";
  expect(result.stdout).toContain(`${cli} account login --email <your account email> ${origin}`);
  expect(result.stdout).toContain(`${cli} up ${origin}`);
  expect(result.stdout).toContain(`FERRYX_INSTALL_KEY=<key> ${cli} up --key-env ${origin}`);
  expect(result.stdout).toContain("Settings > Remote > Add machine > Approve a machine");
  expect(result.stdout).toContain("Settings > Remote > Add machine > Install command");
});

test("a plan limit keeps exit code 6 and says how to free a slot and rerun", async () => {
  const binary = fakeLinuxAmd64Binary(6);
  const box = sandbox({ arch: "x86_64", binary, sums: `${sha256(binary)}  ${ARTIFACT}\n` });
  const result = await runInstaller({ ...box, up: true, args: ["--key", "fxk_test"] });
  expect(result.code).toBe(6);
  expect(result.stderr).toContain("ferryx-cli account machines remove <id>");
  expect(result.stderr).toContain("https://ferryx.dev/docs/pricing/");
  expect(result.stderr).toContain(
    `FERRYX_INSTALL_KEY=<key> ${join(box.installDir, "ferryx-cli")} up --key-env --origin https://relay.ferryx.dev`,
  );
  expect(result.stdout + result.stderr).not.toContain("fxk_test");
});

test("a release without SHA256SUMS exits non-zero and installs nothing", async () => {
  const box = sandbox({ arch: "x86_64", binary: fakeLinuxAmd64Binary() });
  const result = await runInstaller(box);
  expect(result.code).not.toBe(0);
  expect(result.stderr).toContain("could not download SHA256SUMS");
  expect(existsSync(join(box.installDir, "ferryx-cli"))).toBe(false);
});

test("Linux x86_64 bundle archive installs ferryx-cli together with its ffmpeg runtime directory", async () => {
  const binary = fakeLinuxAmd64Binary();
  const stage = mkdtempSync(join(tmpdir(), "ferryx-install-bundle-stage-"));
  sandboxes.push(stage);
  mkdirSync(join(stage, "ffmpeg"));
  writeFileSync(join(stage, "ferryx-cli"), binary);
  chmodSync(join(stage, "ferryx-cli"), 0o755);
  writeFileSync(join(stage, "ffmpeg", "libavcodec.so.63"), "mock-ffmpeg-so");
  writeFileSync(join(stage, "ffmpeg", "libpipewire-0.3.so.0"), "mock-pipewire-so");
  const tarPath = join(stage, `${ARTIFACT}.tar.gz`);
  execFileSync("tar", ["-C", stage, "-czf", tarPath, "ferryx-cli", "ffmpeg"]);
  const bundleBytes = readFileSync(tarPath);

  const box = sandbox({
    arch: "x86_64",
    sums: `${sha256(bundleBytes)}  ${ARTIFACT}.tar.gz\n`,
  });
  writeFileSync(join(box.root, "fixtures", `${ARTIFACT}.tar.gz`), bundleBytes);

  const result = await runInstaller(box);
  expect(result.stderr).toBe("");
  expect(result.code).toBe(0);
  expect(result.stdout).toContain(`SHA256 verified: ${sha256(bundleBytes)}`);
  expect(existsSync(join(box.installDir, "ferryx-cli"))).toBe(true);
  expect(readFileSync(join(box.installDir, "ffmpeg", "libavcodec.so.63"), "utf8")).toBe("mock-ffmpeg-so");
  expect(readFileSync(join(box.installDir, "ffmpeg", "libpipewire-0.3.so.0"), "utf8")).toBe("mock-pipewire-so");
});

test("bundle archive installs ferryx-cli, Ferryx Daemon.app, and ffmpeg, and bare fallback removes stale bundle", async () => {
  const isDarwin = process.platform === "darwin";
  const os = isDarwin ? "Darwin" : "Linux";
  const arch = isDarwin ? (process.arch === "arm64" ? "arm64" : "x86_64") : "x86_64";
  const platformArtifact = isDarwin
    ? `ferryx-cli-darwin-${arch === "arm64" ? "arm64" : "amd64"}`
    : ARTIFACT;
  const binary = isDarwin ? readFileSync("/usr/bin/true") : fakeLinuxAmd64Binary();
  const stage = mkdtempSync(join(tmpdir(), "ferryx-install-daemon-bundle-stage-"));
  sandboxes.push(stage);
  mkdirSync(join(stage, "ffmpeg"));
  mkdirSync(join(stage, "Ferryx Daemon.app", "Contents", "MacOS"), { recursive: true });
  writeFileSync(join(stage, "ferryx-cli"), binary);
  chmodSync(join(stage, "ferryx-cli"), 0o755);
  writeFileSync(join(stage, "ffmpeg", "libavcodec.63.dylib"), "mock-mac-dylib");
  writeFileSync(join(stage, "Ferryx Daemon.app", "Contents", "MacOS", "ferryx"), binary);
  chmodSync(join(stage, "Ferryx Daemon.app", "Contents", "MacOS", "ferryx"), 0o755);
  writeFileSync(join(stage, "Ferryx Daemon.app", "Contents", "Info.plist"), "<plist>com.ferryx.app.daemon</plist>");
  const tarPath = join(stage, `${platformArtifact}.tar.gz`);
  execFileSync("tar", ["-C", stage, "-czf", tarPath, "ferryx-cli", "ffmpeg", "Ferryx Daemon.app"]);
  const bundleBytes = readFileSync(tarPath);

  const box = sandbox({
    os,
    arch,
    sums: `${sha256(bundleBytes)}  ${platformArtifact}.tar.gz\n`,
  });
  writeFileSync(join(box.root, "fixtures", `${platformArtifact}.tar.gz`), bundleBytes);

  const result = await runInstaller(box);
  expect(result.stderr).toBe("");
  expect(result.code).toBe(0);
  expect(existsSync(join(box.installDir, "ferryx-cli"))).toBe(true);
  expect(readFileSync(join(box.installDir, "ffmpeg", "libavcodec.63.dylib"), "utf8")).toBe("mock-mac-dylib");
  expect(
    readFileSync(join(box.installDir, "Ferryx Daemon.app", "Contents", "Info.plist"), "utf8"),
  ).toContain("com.ferryx.app.daemon");
  expect(existsSync(join(box.installDir, "Ferryx Daemon.app", "Contents", "MacOS", "ferryx"))).toBe(true);

  // Re-running with a legacy bare binary (no Ferryx Daemon.app) removes the stale bundle so a
  // newer CLI cannot accidentally stage an older Ferryx Daemon.app.
  const bareBox = sandbox({
    os,
    arch,
    artifact: platformArtifact,
    binary,
    sums: `${sha256(binary)}  ${platformArtifact}\n`,
  });
  // Point bareBox at the same installDir that already holds Ferryx Daemon.app.
  const bareResult = await runInstaller({ ...bareBox, installDir: box.installDir });
  expect(bareResult.code).toBe(0);
  expect(existsSync(join(box.installDir, "Ferryx Daemon.app"))).toBe(false);
});

test("macOS bundle archive with an incomplete Ferryx Daemon.app is skipped", async () => {
  const binary = machoHeader(0x0c);
  const stage = mkdtempSync(join(tmpdir(), "ferryx-install-mac-broken-bundle-"));
  sandboxes.push(stage);
  mkdirSync(join(stage, "Ferryx Daemon.app", "Contents", "MacOS"), { recursive: true });
  writeFileSync(join(stage, "ferryx-cli"), binary);
  chmodSync(join(stage, "ferryx-cli"), 0o755);
  // Missing Contents/Info.plist and Contents/MacOS/ferryx.
  const tarPath = join(stage, "ferryx-cli-darwin-arm64.tar.gz");
  execFileSync("tar", ["-C", stage, "-czf", tarPath, "ferryx-cli", "Ferryx Daemon.app"]);
  const bundleBytes = readFileSync(tarPath);

  const box = sandbox({
    os: "Darwin",
    arch: "arm64",
    sums: `${sha256(bundleBytes)}  ferryx-cli-darwin-arm64.tar.gz\n`,
  });
  writeFileSync(join(box.root, "fixtures", "ferryx-cli-darwin-arm64.tar.gz"), bundleBytes);

  const result = await runInstaller(box);
  expect(result.code).not.toBe(0);
  expect(result.stdout).toContain("incomplete Ferryx Daemon.app");
  expect(existsSync(join(box.installDir, "Ferryx Daemon.app"))).toBe(false);
});


test("pinned installer gets the binary and sums through the same relay version query", async () => {
  const binary = fakeLinuxAmd64Binary();
  const box = sandbox({ arch: "x86_64", binary, sums: `${sha256(binary)}  ${ARTIFACT}\n` });
  const result = await runInstaller({ ...box, version: "2026.1112.3" });
  expect(result.code).toBe(0);
  const requests = readFileSync(join(box.root, "requests"), "utf8").trim().split("\n");
  expect(requests).toContain("https://relay.ferryx.dev/download/SHA256SUMS?version=2026.1112.3");
  expect(requests).toContain(`https://relay.ferryx.dev/download/${ARTIFACT}?version=2026.1112.3`);
  expect(requests.every((url) => url.startsWith("https://relay.ferryx.dev/download/"))).toBe(true);
});

for (const version of ["v2026.1112.3", "2026..3", "../secret", "2026.3-dev"]) {
  test(`installer rejects invalid pinned version ${version} before network access`, async () => {
    const box = sandbox({ arch: "x86_64" });
    const result = await runInstaller({ ...box, version });
    expect(result.code).not.toBe(0);
    expect(existsSync(join(box.root, "requests"))).toBe(false);
    expect(existsSync(join(box.installDir, "ferryx-cli"))).toBe(false);
  });
}

test("installer retries via stdout redirection when curl -o fails with exit 23", async () => {
  const binary = fakeLinuxAmd64Binary();
  const box = sandbox({
    arch: "x86_64",
    binary,
    sums: `${sha256(binary)}  ${ARTIFACT}\n`,
  });
  // Simulate a snap-confined curl that rejects -o with exit 23 but succeeds writing to stdout.
  writeFileSync(
    join(box.bin, "curl"),
    [
      "#!/bin/sh",
      "out=''",
      "url=''",
      "while [ \"$#\" -gt 0 ]; do",
      "  case \"$1\" in",
      "    -o) out=\"$2\"; shift 2 ;;",
      "    -*) shift ;;",
      "    *) url=\"$1\"; shift ;;",
      "  esac",
      "done",
      'url="${url%%\\?*}"',
      'if [ -n "$out" ]; then',
      "  echo 'curl: (23) Failure writing output to destination' >&2",
      "  exit 23",
      "fi",
      `exec /usr/bin/curl -fsS "file://${join(box.root, "fixtures")}/\${url##*/}"`,
      "",
    ].join("\n"),
  );
  chmodSync(join(box.bin, "curl"), 0o755);

  const result = await runInstaller(box);
  expect(result.code).toBe(0);
  expect(existsSync(join(box.installDir, "ferryx-cli"))).toBe(true);
});

test("installer falls back to $HOME/.ferryx when default mktemp fails", async () => {
  const binary = fakeLinuxAmd64Binary();
  const box = sandbox({
    arch: "x86_64",
    binary,
    sums: `${sha256(binary)}  ${ARTIFACT}\n`,
  });
  const home = join(box.root, "home");
  mkdirSync(home, { recursive: true });
  // Refuse default mktemp -d (as a full/unwritable /tmp would) and allow only templates under $HOME/.ferryx.
  writeFileSync(
    join(box.bin, "mktemp"),
    [
      "#!/bin/sh",
      'for arg in "$@"; do',
      `  case "$arg" in "${home}/.ferryx/"*) exec /usr/bin/mktemp "$@" ;; esac`,
      "done",
      "exit 1",
      "",
    ].join("\n"),
  );
  chmodSync(join(box.bin, "mktemp"), 0o755);

  const proc = Bun.spawn(["sh", INSTALL_SH, "--no-up"], {
    env: {
      PATH: `${box.bin}:/usr/bin:/bin:/usr/sbin:/sbin`,
      HOME: home,
      FERRYX_INSTALL_DIR: box.installDir,
    },
    stdin: "ignore",
    stdout: "pipe",
    stderr: "pipe",
  });
  const [stdout, stderr, code] = await Promise.all([
    new Response(proc.stdout).text(),
    new Response(proc.stderr).text(),
    proc.exited,
  ]);
  expect(code).toBe(0);
  expect(stderr).toBe("");
  expect(stdout).toContain(`SHA256 verified: ${sha256(binary)}`);
  expect(existsSync(join(box.installDir, "ferryx-cli"))).toBe(true);
});

for (const { label, args, extraEnv } of [
  { label: "--headless flag", args: ["--headless"], extraEnv: {} },
  { label: "FERRYX_HEADLESS=1 env", args: [], extraEnv: { FERRYX_HEADLESS: "1" } },
]) {
  test(`Linux x86_64 ${label} installs ferryx-cli-linux-amd64-headless without bundle or generic fallback`, async () => {
    const binary = fakeLinuxAmd64Binary();
    const headlessArtifact = "ferryx-cli-linux-amd64-headless";
    const box = sandbox({
      arch: "x86_64",
      artifact: headlessArtifact,
      binary,
      sums: `${sha256(Buffer.from("rd-bundle"))}  ${ARTIFACT}.tar.gz\n${sha256(binary)}  ${headlessArtifact}\n`,
    });
    const result = await runInstaller({ ...box, args, extraEnv });
    expect(result.stderr).toBe("");
    expect(result.code).toBe(0);
    expect(result.stdout).toContain(`SHA256 verified: ${sha256(binary)}`);
    expect(existsSync(join(box.installDir, "ferryx-cli"))).toBe(true);
    const requests = readFileSync(join(box.root, "requests"), "utf8").trim().split("\n");
    expect(requests).toContain(`https://relay.ferryx.dev/download/${headlessArtifact}`);
    expect(requests.some((url) => url.endsWith("/ferryx-cli"))).toBe(false);
    expect(requests.some((url) => url.includes(".tar.gz"))).toBe(false);
  });
}

test("Linux x86_64 --headless refuses to fall back to /download/ferryx-cli when headless asset is missing", async () => {
  const binary = fakeLinuxAmd64Binary();
  const headlessArtifact = "ferryx-cli-linux-amd64-headless";
  const box = sandbox({
    arch: "x86_64",
    artifact: "ferryx-cli",
    binary,
    sums: `${sha256(binary)}  ${headlessArtifact}\n`,
  });
  const result = await runInstaller({ ...box, args: ["--headless"] });
  expect(result.code).toBe(1);
  expect(existsSync(join(box.installDir, "ferryx-cli"))).toBe(false);
  const requests = readFileSync(join(box.root, "requests"), "utf8").trim().split("\n");
  expect(requests.some((url) => url.endsWith("/ferryx-cli"))).toBe(false);
});

test("install.sh auto-selects ferryx-cli-linux-amd64-headless only on musl-only Linux x86_64", () => {
  const script = readFileSync(INSTALL_SH, "utf8");
  expect(script).toContain("elif [ -e /lib/ld-musl-x86_64.so.1 ] && [ ! -e /lib64/ld-linux-x86-64.so.2 ]; then");
});
