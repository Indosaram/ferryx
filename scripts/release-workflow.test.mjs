import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import test from "node:test";
import { YAML } from "bun";
import { fileURLToPath } from "node:url";
import { validateChangelog } from "./release-workflow-policy.mjs";

const REPO_ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const parse = YAML.parse;
const POLICY_BIN = join(REPO_ROOT, "scripts/release-workflow-policy.mjs");
const BUILD_TEST_PATH = join(REPO_ROOT, ".github/workflows/build-test.yml");
const RELEASE_WORKFLOW_PATH = join(REPO_ROOT, ".github/workflows/release.yml");

// Helper to run the policy validator via Bun
function runPolicy(args = [], options = {}) {
  return spawnSync("bun", [POLICY_BIN, ...args], {
    encoding: "utf8",
    ...options,
  });
}

// Frozen fixture of the retired hosted producer (.github/workflows/release.yml)
const RETIRED_PRODUCER_FIXTURE = `name: Release Ferryx

'on':
  push:
    tags:
      - 'v[0-9][0-9][0-9][0-9].[0-9][0-9].[0-9][0-9]'
      - 'v[0-9][0-9][0-9][0-9].[0-9][0-9].[0-9][0-9].[0-9]*'
  workflow_dispatch:

permissions:
  contents: write

jobs:
  build-desktop:
    runs-on: macos-latest
    steps:
      - uses: actions/checkout@v4
      - name: Import macOS signing credentials
        env:
          APPLE_CERTIFICATE: \${{ secrets.APPLE_CERTIFICATE }}
          KEYCHAIN_PASSWORD: \${{ secrets.KEYCHAIN_PASSWORD }}
        run: |
          security create-keychain -p "$KEYCHAIN_PASSWORD" build.keychain
          security import cert.p12 -k build.keychain
      - name: Build Tauri Bundle
        env:
          TAURI_SIGNING_PRIVATE_KEY: \${{ secrets.TAURI_SIGNING_PRIVATE_KEY }}
        run: bunx @tauri-apps/cli build --target aarch64-apple-darwin
      - name: Verify updater layout
        run: node scripts/assert-updater-archive-layout.mjs test.tar.gz
  build-msix:
    runs-on: windows-latest
    steps:
      - run: .\\scripts\\build-msix.ps1 -Version "2026.908.1.0"
  publish-release:
    needs: [build-desktop, build-msix]
    runs-on: ubuntu-latest
    permissions:
      contents: write
    steps:
      - run: node scripts/build-latest-json.mjs --version "2026.908.1"
      - uses: softprops/action-gh-release@v2
        with:
          tag_name: \${{ github.ref_name }}
`;

test("actual current producer fixture is rejected by parsed-policy validator", (t) => {
  const tempDir = mkdtempSync(join(tmpdir(), "policy-test-"));
  t.after(() => rmSync(tempDir, { recursive: true, force: true }));

  const fixturePath = join(tempDir, "release.yml");
  writeFileSync(fixturePath, RETIRED_PRODUCER_FIXTURE, "utf8");

  const res = runPolicy([fixturePath]);
  assert.equal(res.status, 1, `Expected exit 1, got ${res.status}. Output: ${res.stderr || res.stdout}`);
  const combined = (res.stderr + res.stdout);
  assert.match(combined, /release\.yml/i);
  assert.match(combined, /contents:\s*write/i);
  assert.match(combined, /TAURI_SIGNING_PRIVATE_KEY/);
  assert.match(combined, /APPLE_CERTIFICATE/);
  assert.match(combined, /tauri.*build/i);
  assert.match(combined, /build-msix\.ps1/);
  assert.match(combined, /action-gh-release/);
  assert.match(combined, /build-latest-json\.mjs/);
});

test("manual release producer fixture (workflow_dispatch) is rejected", (t) => {
  const tempDir = mkdtempSync(join(tmpdir(), "policy-test-"));
  t.after(() => rmSync(tempDir, { recursive: true, force: true }));

  const fixture = `name: Manual Producer Backdoor
on:
  workflow_dispatch:

permissions:
  contents: write

jobs:
  manual-build:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - run: bunx @tauri-apps/cli build
`;
  const fixturePath = join(tempDir, "manual-backdoor.yml");
  writeFileSync(fixturePath, fixture, "utf8");

  const res = runPolicy([fixturePath]);
  assert.equal(res.status, 1, `Expected exit 1, got ${res.status}`);
  const combined = res.stderr + res.stdout;
  assert.match(combined, /contents:\s*write/i);
  assert.match(combined, /tauri.*build/i);
});

test("tag release producer fixture (push.tags) is rejected", (t) => {
  const tempDir = mkdtempSync(join(tmpdir(), "policy-test-"));
  t.after(() => rmSync(tempDir, { recursive: true, force: true }));

  const fixture = `name: Tag Release Producer
on:
  push:
    tags:
      - 'v*'

jobs:
  tag-publish:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - uses: softprops/action-gh-release@v2
        with:
          tag_name: \${{ github.ref_name }}
`;
  const fixturePath = join(tempDir, "tag-producer.yml");
  writeFileSync(fixturePath, fixture, "utf8");

  const res = runPolicy([fixturePath]);
  assert.equal(res.status, 1, `Expected exit 1, got ${res.status}`);
  const combined = res.stderr + res.stdout;
  assert.match(combined, /push\.tags/i);
  assert.match(combined, /action-gh-release/i);
});

test("callable release producer fixture (workflow_call) is rejected", (t) => {
  const tempDir = mkdtempSync(join(tmpdir(), "policy-test-"));
  t.after(() => rmSync(tempDir, { recursive: true, force: true }));

  const fixture = `name: Callable Release Job
on:
  workflow_call:

jobs:
  publish:
    runs-on: ubuntu-latest
    steps:
      - run: gh release create "v2026.09.08" dist/*
`;
  const fixturePath = join(tempDir, "callable-producer.yml");
  writeFileSync(fixturePath, fixture, "utf8");

  const res = runPolicy([fixturePath]);
  assert.equal(res.status, 1, `Expected exit 1, got ${res.status}`);
  const combined = res.stderr + res.stdout;
  assert.match(combined, /gh release/i);
});

test("reusable release producer fixture (workflow_call with release signing secrets) is rejected", (t) => {
  const tempDir = mkdtempSync(join(tmpdir(), "policy-test-"));
  t.after(() => rmSync(tempDir, { recursive: true, force: true }));

  const fixture = `name: Reusable Signer
on:
  workflow_call:
    secrets:
      TAURI_SIGNING_PRIVATE_KEY:
        required: true

jobs:
  sign:
    runs-on: macos-latest
    steps:
      - run: echo "Signing with private key..."
`;
  const fixturePath = join(tempDir, "reusable-signer.yml");
  writeFileSync(fixturePath, fixture, "utf8");

  const res = runPolicy([fixturePath]);
  assert.equal(res.status, 1, `Expected exit 1, got ${res.status}`);
  const combined = res.stderr + res.stdout;
  assert.match(combined, /TAURI_SIGNING_PRIVATE_KEY/);
});

test("rejects 'bun tauri build' release entry point fixture", (t) => {
  const tempDir = mkdtempSync(join(tmpdir(), "policy-test-"));
  t.after(() => rmSync(tempDir, { recursive: true, force: true }));

  const fixture = `name: Bun Tauri Build Backdoor
on:
  pull_request:
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - run: bun tauri build
`;
  const fixturePath = join(tempDir, "bun-tauri-build.yml");
  writeFileSync(fixturePath, fixture, "utf8");

  const res = runPolicy([fixturePath]);
  assert.equal(res.status, 1, `Expected exit 1, got ${res.status}`);
  const combined = res.stderr + res.stdout;
  assert.match(combined, /tauri.*build/i);
});

test("rejects root 'bun run build' delegation fixture while permitting scoped ui/site builds", (t) => {
  const tempDir = mkdtempSync(join(tmpdir(), "policy-test-"));
  t.after(() => rmSync(tempDir, { recursive: true, force: true }));

  const fixture = `name: Root Build Delegation
on:
  pull_request:
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - run: bun run build
`;
  const fixturePath = join(tempDir, "root-build.yml");
  writeFileSync(fixturePath, fixture, "utf8");

  const res = runPolicy([fixturePath]);
  assert.equal(res.status, 1, `Expected exit 1, got ${res.status}`);
  const combined = res.stderr + res.stdout;
  assert.match(combined, /root.*build/i);
});

test("rejects 'tauri-apps/tauri-action' action in step uses", (t) => {
  const tempDir = mkdtempSync(join(tmpdir(), "policy-test-"));
  t.after(() => rmSync(tempDir, { recursive: true, force: true }));

  const fixture = `name: Tauri Action Check
on:
  pull_request:
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - uses: tauri-apps/tauri-action@v0
`;
  const fixturePath = join(tempDir, "tauri-action.yml");
  writeFileSync(fixturePath, fixture, "utf8");

  const res = runPolicy([fixturePath]);
  assert.equal(res.status, 1, `Expected exit 1, got ${res.status}`);
  const combined = res.stderr + res.stdout;
  assert.match(combined, /tauri-action/i);
});

test("rejects 'scripts/release-local.mjs' coordinator invocation in workflow", (t) => {
  const tempDir = mkdtempSync(join(tmpdir(), "policy-test-"));
  t.after(() => rmSync(tempDir, { recursive: true, force: true }));

  const fixture = `name: Local Release Coordinator in CI
on:
  pull_request:
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - run: node scripts/release-local.mjs publish --plan release-plan.json
`;
  const fixturePath = join(tempDir, "release-local.yml");
  writeFileSync(fixturePath, fixture, "utf8");

  const res = runPolicy([fixturePath]);
  assert.equal(res.status, 1, `Expected exit 1, got ${res.status}`);
  const combined = res.stderr + res.stdout;
  assert.match(combined, /release-local\.mjs/i);
});

for (const [label, run, expected] of [
  ["FerryxMic Windows attestation signing", "pwsh -File scripts/drivers/sign-windows-mic.ps1 -CertThumbprint abc", /sign-windows-mic\.ps1/],
  ["FerryxMic macOS notarization", "bash scripts/drivers/build-macos-mic.sh --identity x --notary-profile y", /build-macos-mic\.sh/],
  ["signtool EV signing", "signtool.exe sign /fd sha256 /sha1 ABC FerryxMic-x64.cab", /signtool sign/],
  ["Partner Center hardware submission", "curl -X POST https://manage.devcenter.microsoft.com/v2.0/my/hardware/products", /Partner Center hardware API/],
]) {
  test(`rejects ${label} in a workflow`, (t) => {
    const tempDir = mkdtempSync(join(tmpdir(), "policy-test-"));
    t.after(() => rmSync(tempDir, { recursive: true, force: true }));
    const fixturePath = join(tempDir, "driver-signing.yml");
    writeFileSync(fixturePath, `name: Driver signing\non:\n  pull_request:\njobs:\n  sign:\n    runs-on: windows-latest\n    steps:\n      - run: ${run}\n`, "utf8");
    const res = runPolicy([fixturePath]);
    assert.equal(res.status, 1, `Expected exit 1, got ${res.status}`);
    assert.match(res.stderr + res.stdout, expected);
  });
}

test("allows the failure-path test of the FerryxMic signing script in a workflow", (t) => {
  const tempDir = mkdtempSync(join(tmpdir(), "policy-test-"));
  t.after(() => rmSync(tempDir, { recursive: true, force: true }));
  const fixturePath = join(tempDir, "driver-signing-test.yml");
  writeFileSync(fixturePath, `name: Driver signing test\non:\n  pull_request:\njobs:\n  test:\n    runs-on: windows-latest\n    steps:\n      - run: powershell -NoProfile -File scripts/drivers/test-sign-windows-mic.ps1\n`, "utf8");
  const res = runPolicy([fixturePath]);
  assert.equal(res.status, 0, res.stderr + res.stdout);
});

test("rejects the FerryxMic signing secrets in a workflow", (t) => {
  const tempDir = mkdtempSync(join(tmpdir(), "policy-test-"));
  t.after(() => rmSync(tempDir, { recursive: true, force: true }));
  const fixturePath = join(tempDir, "driver-secrets.yml");
  writeFileSync(fixturePath, `name: Driver secrets\non:\n  pull_request:\njobs:\n  sign:\n    runs-on: windows-latest\n    env:\n      THUMB: \${{ secrets.FERRYX_EV_CERT_THUMBPRINT }}\n      PC: \${{ secrets.FERRYX_PC_CLIENT_SECRET }}\n    steps:\n      - run: echo hi\n`, "utf8");
  const res = runPolicy([fixturePath]);
  assert.equal(res.status, 1, `Expected exit 1, got ${res.status}`);
  assert.match(res.stderr + res.stdout, /FERRYX_EV_CERT_THUMBPRINT/);
  assert.match(res.stderr + res.stdout, /FERRYX_PC_CLIENT_SECRET/);
});

test("rejects reusable job uses of release workflows and secrets: inherit", (t) => {
  const tempDir = mkdtempSync(join(tmpdir(), "policy-test-"));
  t.after(() => rmSync(tempDir, { recursive: true, force: true }));

  const fixture = `name: Reusable Release Job
on:
  pull_request:
jobs:
  reusable-release:
    uses: ./.github/workflows/release-reusable.yml
    secrets: inherit
`;
  const fixturePath = join(tempDir, "reusable-job.yml");
  writeFileSync(fixturePath, fixture, "utf8");

  const res = runPolicy([fixturePath]);
  assert.equal(res.status, 1, `Expected exit 1, got ${res.status}`);
  const combined = res.stderr + res.stdout;
  assert.match(combined, /reusable-release|secrets:\s*inherit/i);
});

test("PR check workflow (.github/workflows/build-test.yml) complies with release policy", () => {
  const res = runPolicy([BUILD_TEST_PATH]);
  assert.equal(
    res.status,
    0,
    `build-test.yml failed policy check: ${res.stderr || res.stdout}`,
  );
});

test("Retired Pages deployment workflow remains permitted by release policy", () => {
  const tmp = mkdtempSync(join(tmpdir(), "pages-policy-"));
  const path = join(tmp, "deploy-pages.yml");
  writeFileSync(path, "name: Pages\non: workflow_dispatch\npermissions:\n  contents: read\n  pages: write\n  id-token: write\njobs:\n  deploy:\n    runs-on: ubuntu-latest\n    steps:\n      - run: bun run --cwd site build\n      - uses: actions/deploy-pages@v4\n");
  const res = runPolicy([path]);
  rmSync(tmp, { recursive: true, force: true });
  assert.equal(
    res.status,
    0,
    `deploy-pages.yml failed policy check: ${res.stderr || res.stdout}`,
  );
});

test("PR check workflow wires the release workflow policy check", () => {
  const content = readFileSync(BUILD_TEST_PATH, "utf8");
  assert.match(
    content,
    /bun\s+scripts\/release-workflow-policy\.mjs/,
    "build-test.yml must execute release-workflow-policy.mjs",
  );
});

test("Windows CI executes isolated nonzero platform-relevant contracts", () => {
  const workflow = parse(readFileSync(BUILD_TEST_PATH, "utf8"));
  const job = workflow.jobs['rust-check'];
  const windows = job.strategy.matrix.include.filter(row => row.os_name === 'windows');
  assert.equal(windows.length, 1);
  assert.equal(windows[0].platform, 'windows-latest');
  assert.equal(windows[0].target, 'x86_64-pc-windows-msvc');
  assert.equal(job['runs-on'], '${{ matrix.platform }}');
  const steps = job.steps.filter(step => step.if === "matrix.os_name == 'windows'" && /cargo test\b/.test(step.run ?? ''));
  assert.ok(steps.length > 0, 'Windows must execute tests, not just check/link');
  const commands = steps.flatMap(step => step.run.split(/\n\s*\n/)).filter(command => /windows_edge_probe_contract::/.test(command)).join('\n');
  assert.doesNotMatch(commands, /--no-run|--list|--lib|daemon_persistence_contract/);
  assert.match(commands, /--test integration\b/);
  for (const target of ['windows_edge_probe_contract', 'windows_window_opacity_contract']) {
    assert.match(commands, new RegExp(`\\b${target}::`));
    const source = readFileSync(join(REPO_ROOT, 'src-tauri/tests', `${target}.rs`), 'utf8');
    assert.match(source, /#\[test\]/);
    assert.doesNotMatch(source, /#!\[cfg\((?:unix|target_os = "linux")\)\]/);
  }
  assert.match(commands, /--target \$\{\{ matrix.target \}\}/);
  assert.match(commands, /--test-threads=1/);
});

test("Windows CI names the MSVC linker before any cargo step", () => {
  const steps = parse(readFileSync(BUILD_TEST_PATH, "utf8")).jobs["rust-check"].steps;
  const environment = steps.findIndex(step => step.uses?.startsWith("ilammy/msvc-dev-cmd@"));
  const linker = steps.findIndex(step => /CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER=.*GITHUB_ENV/.test(step.run ?? ""));
  const cargo = steps.findIndex(step => /^\s*cargo (check|build|test)\b/m.test(step.run ?? ""));
  assert.ok(environment >= 0 && linker > environment && cargo > linker);
  assert.equal(steps[linker].if, "matrix.os_name == 'windows'");
});

test("Windows CI links the native binary before a release tag", () => {
  const content = readFileSync(BUILD_TEST_PATH, "utf8");
  assert.match(content, /name: Cargo Link \(Windows\)/);
  assert.match(
    content,
    /if: matrix\.os_name == 'windows'[\s\S]*cargo build --manifest-path src-tauri\/Cargo\.toml --target \$\{\{ matrix\.target \}\}/,
  );
});

test("hosted release producer .github/workflows/release.yml is absent from disk", () => {
  assert.equal(
    existsSync(RELEASE_WORKFLOW_PATH),
    false,
    ".github/workflows/release.yml must be removed from repository to prevent backdoor release runs",
  );
});

test("a release tag without its own CHANGELOG.md content is refused", () => {
  const changelog = "# Changelog\n\n## v2026.1230.1\n\n## v2026.1229.1\n\n### Bug Fixes\n\n- fix (abc1234)\n";
  assert.deepEqual(validateChangelog(changelog, ["v2026.1229.1"]), { valid: true, violations: [] });

  const stale = validateChangelog(changelog, ["v2026.1231.1", "v2026.1230.1", "v2026.1229.1"]);
  assert.equal(stale.valid, false);
  assert.equal(stale.violations.length, 2);
  assert.match(stale.violations[0], /no entry for release v2026\.1231\.1/);
  assert.match(stale.violations[1], /no entry for release v2026\.1230\.1/);
});

test("--release refuses a release missing from CHANGELOG.md, and the live repository passes", () => {
  const missing = runPolicy(["--release", "v2099.1231.1"]);
  assert.equal(missing.status, 1);
  assert.match(missing.stderr, /CHANGELOG\.md has no entry for release v2099\.1231\.1/);

  const live = runPolicy();
  assert.equal(live.status, 0, live.stderr || live.stdout);
});

test("live repository .github/workflows directory complies fully with policy", () => {
  const workflowsDir = join(REPO_ROOT, ".github/workflows");
  const res = runPolicy([workflowsDir]);
  assert.equal(
    res.status,
    0,
    `.github/workflows directory failed policy check: ${res.stderr || res.stdout}`,
  );
});
