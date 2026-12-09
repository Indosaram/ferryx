import assert from "node:assert/strict";
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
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
