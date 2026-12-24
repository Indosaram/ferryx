import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { chmodSync, cpSync, existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";

import { buildMacosOnRemoteHost, createMacosRemoteBuildScript } from "./lib/release-platforms.mjs";

const PLAN = {
  runId: "run-20261209-1",
  commitSha: "0123456789abcdef0123456789abcdef01234567",
  tag: "v2026.1209.1",
  sourceDateEpoch: 1796800000,
  ghosttyPin: "89abcdef0123456789abcdef0123456789abcdef",
};

// Stand-ins for ssh and scp: every call is logged; `ssh host bash -s` runs its script locally,
// except the build script, which is answered with a fake unsigned prebuilt archive.
const FAKE_SSH = `#!/bin/bash
n=$(ls "$FAKE_LOG" | wc -l | tr -d ' ')
printf '%s\\n' "$@" > "$FAKE_LOG/ssh-$n.args"
cat > "$FAKE_LOG/ssh-$n.stdin"
if grep -q release-macos-prebuilt.sh "$FAKE_LOG/ssh-$n.stdin"; then
  ws=$(sed -n "s/^workspace='\\(.*\\)'$/\\1/p" "$FAKE_LOG/ssh-$n.stdin")
  test -f "$ws/source.bundle" && test -f "$ws/ghostty.bundle" || exit 41
  mkdir -p "$ws/prebuilt/release" && echo unsigned > "$ws/prebuilt/release/ferryx"
  tar -czf "$ws/prebuilt.tar.gz" -C "$ws/prebuilt" .
  echo '---PREBUILT_SHA256---'
  { sha256sum "$ws/prebuilt.tar.gz" 2>/dev/null || shasum -a 256 "$ws/prebuilt.tar.gz"; } | awk '{print $1}'
else
  bash "$FAKE_LOG/ssh-$n.stdin"
fi
`;
const FAKE_SCP = `#!/bin/bash
n=$(ls "$FAKE_LOG" | wc -l | tr -d ' ')
printf '%s\\n' "$@" > "$FAKE_LOG/scp-$n.args"
files=()
while [ $# -gt 0 ]; do
  case "$1" in -o) shift 2 ;; -q) shift ;; *) files+=("\${1#*:}"); shift ;; esac
done
cp "\${files[@]}"
dest="\${files[\${#files[@]}-1]}"
if [ -n "\${FAKE_CORRUPT:-}" ] && [ "\${dest##*/}" = prebuilt.tar.gz ]; then printf x >> "$dest"; fi
`;

function setup(t) {
  const dir = mkdtempSync(join(tmpdir(), "ferryx-macos-remote-"));
  const log = join(dir, "log");
  const local = join(dir, "local");
  const bundles = join(dir, "bundles");
  for (const path of [log, local, bundles]) mkdirSync(path);
  for (const [name, body] of [["ssh", FAKE_SSH], ["scp", FAKE_SCP]]) {
    writeFileSync(join(dir, name), body);
    chmodSync(join(dir, name), 0o755);
  }
  writeFileSync(join(bundles, "source.bundle"), "source-bundle-bytes");
  writeFileSync(join(bundles, "ghostty.bundle"), "ghostty-bundle-bytes");
  const saved = { log: process.env.FAKE_LOG, key: process.env.TAURI_SIGNING_PRIVATE_KEY };
  process.env.FAKE_LOG = log;
  process.env.TAURI_SIGNING_PRIVATE_KEY = "updater-secret-key-value";
  t.after(() => {
    for (const [name, value] of [["FAKE_LOG", saved.log], ["TAURI_SIGNING_PRIVATE_KEY", saved.key]]) {
      if (value === undefined) delete process.env[name];
      else process.env[name] = value;
    }
    delete process.env.FAKE_CORRUPT;
    rmSync(dir, { recursive: true, force: true });
  });
  const buildRoot = join(dir, "remote-root");
  return {
    dir,
    log,
    buildRoot,
    args: {
      hostConfig: {
        ssh: null,
        platform: "darwin",
        root: join(dir, "root"),
        minFreeBytes: 1,
        buildSsh: "builder@maho-mac",
        buildRoot,
        path: "/opt/zig:/opt/cargo/bin",
        signingIdentity: "Developer ID Application: Test Signer (TEAMID1234)",
        notaryProfile: "TestNotaryProfile",
      },
      plan: PLAN,
      sourceBundlePath: join(bundles, "source.bundle"),
      ghosttyBundlePath: join(bundles, "ghostty.bundle"),
      localDir: local,
      buildTimeoutMs: 30000,
      transferTimeoutMs: 30000,
      logFile: join(dir, "remote-build.log"),
      sshCommand: join(dir, "ssh"),
      scpCommand: join(dir, "scp"),
      // A FERRYX_MACOS_BUILD_RELAY in the test environment must not route these through a real relay.
      relayHost: null,
    },
  };
}

const logged = (log) => readdirSync(log).map((name) => readFileSync(join(log, name), "utf8")).join("\n");

test("buildMacosOnRemoteHost: compiles on the build host and brings back only unsigned outputs", async (t) => {
  const { log, buildRoot, args } = setup(t);

  const prebuiltDir = await buildMacosOnRemoteHost(args);

  assert.equal(readFileSync(join(prebuiltDir, "release", "ferryx"), "utf8"), "unsigned\n");
  assert.equal(existsSync(join(args.localDir, "prebuilt.tar.gz")), false);
  assert.deepEqual(readdirSync(buildRoot), [], "the remote workspace must be removed");

  // Everything sent to the build host: no signing step, identity, notary profile or key.
  const sent = logged(log);
  assert.match(sent, /release-macos-prebuilt\.sh/);
  for (const forbidden of [/codesign/, /notarytool/, /stapler/, /Developer ID/, /TestNotaryProfile/, /updater-secret-key-value/, /TAURI_SIGNING/, /APPLE_SIGNING_IDENTITY/]) {
    assert.doesNotMatch(sent, forbidden);
  }
  // The only uploads are the two plan bundles.
  const uploads = readdirSync(log)
    .filter((name) => name.startsWith("scp-"))
    .sort((a, b) => Number.parseInt(a.slice(4), 10) - Number.parseInt(b.slice(4), 10))
    .map((name) => readFileSync(join(log, name), "utf8").trim().split("\n"))
    .filter((argv) => argv.at(-1).startsWith("builder@maho-mac:"))
    .map((argv) => argv.at(-2));
  assert.deepEqual(uploads, [args.sourceBundlePath, args.ghosttyBundlePath]);
});

test("buildMacosOnRemoteHost: a corrupt archive download fails and still cleans the build host", async (t) => {
  const { buildRoot, args } = setup(t);
  process.env.FAKE_CORRUPT = "1";

  await assert.rejects(buildMacosOnRemoteHost(args), /macOS prebuilt archive from 'builder@maho-mac' is corrupt/);
  assert.equal(existsSync(join(args.localDir, "prebuilt")), false);
  assert.deepEqual(readdirSync(buildRoot), []);
});

test("buildMacosOnRemoteHost: over the relay, compiles into the persistent cargo target and removes only the run workspace", async (t) => {
  const { log, buildRoot, args } = setup(t);
  // A previous release's outputs in the shared target must survive this release.
  mkdirSync(join(buildRoot, "cargo-target"), { recursive: true });
  writeFileSync(join(buildRoot, "cargo-target", "previous-release.rlib"), "kept");
  const calls = [];
  // Stand-ins for release-relay.mjs: scripts run locally, files are copied; the build script is
  // answered with a fake unsigned prebuilt archive, as FAKE_SSH does.
  const relay = {
    async runRelayScript(host, script) {
      calls.push({ op: "run", host: host.ssh, script });
      if (!script.includes("release-macos-prebuilt.sh")) {
        return { stdout: execFileSync("bash", ["-s"], { input: script, encoding: "utf8" }), stderr: "", exitCode: 0 };
      }
      const ws = script.match(/^workspace='(.*)'$/m)[1];
      assert.ok(existsSync(join(ws, "source.bundle")) && existsSync(join(ws, "ghostty.bundle")));
      mkdirSync(join(ws, "prebuilt", "release"), { recursive: true });
      writeFileSync(join(ws, "prebuilt", "release", "ferryx"), "unsigned\n");
      execFileSync("tar", ["-czf", join(ws, "prebuilt.tar.gz"), "-C", join(ws, "prebuilt"), "."]);
      const sha = createHash("sha256").update(readFileSync(join(ws, "prebuilt.tar.gz"))).digest("hex");
      return { stdout: `---PREBUILT_SHA256---\n${sha}\n`, stderr: "", exitCode: 0 };
    },
    async uploadRelayFile(host, localPath, remotePath) {
      calls.push({ op: "upload", host: host.ssh, localPath, remotePath });
      cpSync(localPath, remotePath);
    },
    async downloadRelayFile(host, remotePath, localPath) {
      calls.push({ op: "download", host: host.ssh, remotePath, localPath });
      cpSync(remotePath, localPath);
    },
  };

  const prebuiltDir = await buildMacosOnRemoteHost({ ...args, relayHost: "maho-mac", relay });

  assert.equal(readFileSync(join(prebuiltDir, "release", "ferryx"), "utf8"), "unsigned\n");
  assert.deepEqual(readdirSync(buildRoot), ["cargo-target"], "only the run workspace is removed");
  assert.equal(readFileSync(join(buildRoot, "cargo-target", "previous-release.rlib"), "utf8"), "kept");
  assert.deepEqual(readdirSync(log), [], "nothing goes through ssh or scp");
  assert.ok(calls.every((call) => call.host === "maho-mac"));
  assert.deepEqual(
    calls.filter((call) => call.op === "upload").map((call) => call.localPath),
    [args.sourceBundlePath, args.ghosttyBundlePath],
  );
  const build = calls.find((call) => call.op === "run" && call.script.includes("release-macos-prebuilt.sh"));
  assert.ok(build.script.includes(`CARGO_TARGET_DIR='${buildRoot}/cargo-target'`), "the persistent per-host target");
  assert.doesNotMatch(build.script, /RUSTC_WRAPPER/, "the host's sccache wrapper stays in effect");
  for (const forbidden of [/codesign/, /notarytool/, /updater-secret-key-value/, /TAURI_SIGNING/]) {
    assert.doesNotMatch(build.script, forbidden);
  }
});

test("createMacosRemoteBuildScript: waits for foreign cargo/rustc before compiling, for a configurable time", () => {
  const args = {
    remoteDir: "/Users/builder/ferryx-releases/run-20261209-1",
    plan: PLAN,
    hostConfig: { buildRoot: "/Users/builder/ferryx-releases" },
  };
  const script = createMacosRemoteBuildScript({ ...args, env: {} });
  assert.match(script, /^foreign_wait_cap=3600$/m);
  assert.ok(script.indexOf("ferryx_foreign_builds") < script.indexOf("bash scripts/release-macos-prebuilt.sh"));
  // The target lock is the build root's, taken before the wait and held until the archive is packed;
  // release-macos-prebuilt.sh finds it held by its parent and does not take it again.
  const lock = script.indexOf("ferryx_lock_cargo_target '/Users/builder/ferryx-releases/cargo-target.lock' 3600\n");
  assert.ok(lock > 0 && lock < script.indexOf("ferryx_foreign_builds"));
  assert.match(script, /^trap ferryx_unlock_cargo_target EXIT$/m);
  // The host's build lock comes first, in the order release-macos-prebuilt.sh takes them too.
  const hostLock = script.indexOf('FERRYX_BUILD_LOCK_WAIT=3600 "$HOME/.local/bin/ferryx-build-lock" hold $$\n');
  assert.ok(hostLock > 0 && hostLock < lock);
  assert.match(
    createMacosRemoteBuildScript({ ...args, env: { FERRYX_RELEASE_FOREIGN_BUILD_WAIT_MINUTES: "90" } }),
    /^foreign_wait_cap=5400$/m,
  );
  assert.doesNotMatch(
    createMacosRemoteBuildScript({ ...args, env: { FERRYX_RELEASE_FOREIGN_BUILD_WAIT_MINUTES: "0" } }),
    /ferryx_foreign_builds/,
  );
});

test("createMacosRemoteBuildScript: checks out the plan identity and builds unsigned with the build host's PATH", () => {
  const script = createMacosRemoteBuildScript({
    remoteDir: "/Users/builder/ferryx-releases/run-20261209-1",
    plan: PLAN,
    hostConfig: { buildRoot: "/Users/builder/ferryx-releases", path: "/opt/zig:/opt/cargo/bin" },
  });
  assert.match(script, /^export PATH='\/opt\/zig:\/opt\/cargo\/bin':\$PATH$/m);
  assert.match(script, new RegExp(`checkout --quiet --detach '${PLAN.commitSha}'`));
  assert.match(script, new RegExp(`vendor/ghostty" checkout --quiet --detach '${PLAN.ghosttyPin}'`));
  assert.match(
    script,
    new RegExp(`bash scripts/release-macos-prebuilt\\.sh '${PLAN.commitSha}' '${PLAN.tag}' '${PLAN.sourceDateEpoch}' "\\$workspace/prebuilt"`),
  );
  assert.match(script, /CARGO_TARGET_DIR='\/Users\/builder\/ferryx-releases\/cargo-target'/);
  assert.doesNotMatch(script, /codesign|notarytool|SIGNING/);
});
