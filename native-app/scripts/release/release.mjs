#!/usr/bin/env bun
// The release command of one platform, run on the owner's machine: builds the pushed HEAD on a build
// host from a clean prebuild and brings the unsigned artifacts and symbols back. No key leaves this
// machine; sign afterwards with sign-android.mjs or ../sign/sign.mjs.
//
//   bun native-app/scripts/release/release.mjs <android | ios | ios-simulator>
//     [--variant development|release] [--app-id-suffix <s>] [--build-number <n>]
//     [--crash-qa] [--out <directory>]
//
// The host is bb0cbcf0d1d3 for Android and maho-mac for iOS, or FERRYX_BUILD_ONLY_HOST. It must be a
// relay line of the build-host roster. Exit status is that of scripts/build-remote.sh (3: busy).
import { execFileSync, spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { homedir } from "node:os";
import path from "node:path";
import { parseArgs } from "node:util";

export const PLATFORMS = { android: "bb0cbcf0d1d3", ios: "maho-mac", "ios-simulator": "maho-mac" };
const ROOT = path.join(import.meta.dir, "../../..");

export function relayHostId(roster, name) {
  const line = roster.split("\n").map(text => text.trim().split(/\s+/)).find(fields => fields[0] === name);
  const id = line?.[1] === "relay" ? /\/host\/([0-9a-f-]+)$/.exec(line[2])?.[1] : undefined;
  if (!id) throw new Error(`${name} is not a relay host of the build-host roster`);
  return id;
}

const CHUNK_MIB = 16;

/**
 * Copies the remote file in pieces, each retried until whole: the relay drops long streams. `exec`
 * runs a script on the host and returns its standard output.
 */
export function fetchFile(exec, remoteFile, { chunkBytes = CHUNK_MIB * 1048576, attempts = 5 } = {}) {
  const [size, digest] = exec(`wc -c < "${remoteFile}"; openssl dgst -sha256 -r "${remoteFile}"`).toString().trim().split(/\s+/);
  const chunks = [];
  for (let offset = 0; offset < Number(size); offset += chunkBytes) {
    const expected = Math.min(chunkBytes, Number(size) - offset);
    for (let attempt = 1; ; attempt++) {
      let chunk;
      try {
        chunk = exec(`dd if="${remoteFile}" bs=${chunkBytes} skip=${offset / chunkBytes} count=1 2>/dev/null`);
      } catch (error) {
        if (attempt === attempts) throw error;
      }
      if (chunk?.length === expected) {
        chunks.push(chunk);
        break;
      }
      if (attempt === attempts) throw new Error(`${remoteFile}: piece at ${offset} never arrived whole`);
    }
  }
  const content = Buffer.concat(chunks);
  if (createHash("sha256").update(content).digest("hex") !== digest) throw new Error(`${remoteFile} arrived with another sha256`);
  return content;
}

const quote = value => `'${String(value).replaceAll("'", `'\\''`)}'`;

export function remoteScript({ platform, commit, ref, worktree, environment }) {
  const exports = Object.entries(environment).map(([name, value]) => `export ${name}=${quote(value)}`);
  return [
    "set -euo pipefail",
    // cargo, cargo-ndk and zig for modules/ferryx-core; Homebrew for CocoaPods' helpers on a Mac.
    'export PATH="$HOME/.bun/bin:$HOME/.cargo/bin:$HOME/.local/bin:$PATH"',
    // A real Node on PATH would hide a step that does not run on Bun.
    `PATH="$(printf %s "$PATH" | tr : '\\n' | while read -r d; do [ -e "$d/node" ] || printf '%s:' "$d"; done)"`,
    'export PATH="${PATH%:}"',
    'if [ -f "$HOME/tools/android-env.sh" ]; then . "$HOME/tools/android-env.sh"; fi',
    'c="$HOME/code/ferryx"',
    `w="$HOME/code/ferryx-wt/${worktree}"`,
    `git -C "$c" fetch -q origin ${quote(ref)}`,
    `if [ -d "$w" ]; then git -C "$w" checkout -q --force --detach ${commit}; else mkdir -p "$(dirname "$w")"; git -C "$c" worktree add -q --detach "$w" ${commit}; fi`,
    'git -C "$w" submodule update --init -q',
    'cd "$w/native-app"',
    `echo "host=$(hostname) rev=$(git rev-parse HEAD) bun=$(bun --version)"`,
    "bun install --frozen-lockfile | tail -3",
    ...exports,
    `bash scripts/build-release.sh ${platform}`,
  ].join("\n");
}

const run = (program, args, options = {}) => spawnSync(program, args, { cwd: ROOT, stdio: "inherit", ...options }).status ?? 1;
const git = (...args) => execFileSync("git", args, { cwd: ROOT, encoding: "utf8" }).trim();

function release() {
  const { values, positionals } = parseArgs({
    allowPositionals: true,
    options: {
      variant: { type: "string", default: "development" },
      "app-id-suffix": { type: "string" },
      "build-number": { type: "string" },
      "crash-qa": { type: "boolean" },
      out: { type: "string" },
    },
  });
  const [platform] = positionals;
  if (positionals.length !== 1 || !Object.hasOwn(PLATFORMS, platform)) {
    console.error("usage: release.mjs <android | ios | ios-simulator> [options]");
    return 2;
  }
  if (values["crash-qa"] && values.variant === "release") {
    console.error("release: --crash-qa is not for the release variant");
    return 2;
  }
  if (git("status", "--porcelain", "--untracked-files=no")) {
    console.error("release: commit first; the build host only sees commits");
    return 2;
  }
  const host = process.env.FERRYX_BUILD_ONLY_HOST ?? PLATFORMS[platform];
  const rosterFile = process.env.FERRYX_BUILD_HOSTS_FILE ?? path.join(homedir(), ".config/ferryx/build-hosts");
  const hostId = relayHostId(readFileSync(rosterFile, "utf8"), host);
  const commit = git("rev-parse", "HEAD");
  const ref = `ci/native-app-release-${commit.slice(0, 10)}-${platform}`;
  const worktree = `native-app-release-${platform}-${commit.slice(0, 10)}`;
  const out = path.resolve(values.out ?? path.join(ROOT, "native-app/dist/release", platform));
  const environment = {
    FERRYX_APP_VARIANT: values.variant,
    ...(values["app-id-suffix"] && { FERRYX_APP_ID_SUFFIX: values["app-id-suffix"] }),
    ...(values["build-number"] && { FERRYX_BUILD_NUMBER: values["build-number"] }),
    ...(values["crash-qa"] && { FERRYX_CRASH_QA: "1" }),
  };

  if (run("git", ["push", "-q", "--force", "origin", `${commit}:refs/heads/${ref}`]) !== 0) return 1;
  const remote = script => ["exec", "--host", hostId, "-n", "--", "bash", "-c", script];
  const exec = script => execFileSync("ferryx-cli", remote(script), { maxBuffer: 64 * 1048576, stdio: ["ignore", "pipe", "inherit"] });
  const directory = `$HOME/code/ferryx-wt/${worktree}`;
  // A build that could not be brought back stays on the host, to be fetched again.
  let keep = false;
  try {
    const script = remoteScript({ platform, commit, ref, worktree, environment });
    const status = run(path.join(ROOT, "scripts/build-remote.sh"),
      [...(platform === "android" ? [] : ["--os", "darwin"]), `native-app-release-${platform}`, "--", "bash", "-c", script],
      { env: { ...process.env, FERRYX_BUILD_ONLY_HOST: host, FERRYX_NO_PREFLIGHT: "1" } });
    if (status !== 0) return status;
    keep = true;
    const archive = `${directory}/native-app/dist/${platform}.tar`;
    exec(`tar -C "${directory}/native-app/dist/release/${platform}" -cf "${archive}" .`);
    mkdirSync(out, { recursive: true });
    const local = path.join(out, "transfer.tar");
    writeFileSync(local, fetchFile(exec, archive));
    execFileSync("tar", ["-xf", local, "-C", out]);
    rmSync(local);
    keep = false;
    console.log(`release: unsigned ${platform} build of ${commit} in ${out}`);
    return 0;
  } finally {
    if (keep) console.error(`release: the build is kept on ${host} in ${directory}`);
    else {
      const remove = `c="$HOME/code/ferryx"; w="${directory}"; if [ -d "$w" ]; then git -C "$c" worktree remove --force "$w"; fi; git -C "$c" worktree prune`;
      run("ferryx-cli", remote(remove));
    }
    run("git", ["push", "-q", "origin", "--delete", ref]);
  }
}

if (import.meta.main) process.exit(release());
