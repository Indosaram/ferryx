#!/usr/bin/env bun
/**
 * The shared tauri beforeBuildCommand: always makes sure the pinned FFmpeg SDK the build links
 * against is present, and stages the pinned Chromium engine payload only for a release/assemble run.
 *
 * The FFmpeg SDK fetch targets the HOST triple on purpose, never TAURI_ENV_TARGET_TRIPLE:
 * src-tauri/resources/ffmpeg/sdk is the local link-time SDK .cargo/config.toml points FFMPEG_DIR
 * at, so it must match the machine that runs cargo. Keying it to the bundle target makes every
 * cross-target `tauri build` wipe the working SDK and drop a foreign-platform one in its place
 * (T18). Release builds never touch this path: they set FFMPEG_DIR (fetch-ffmpeg.mjs is then a
 * no-op) or empty the beforeBuildCommand in their overlay config.
 *
 * Dev builds (`cargo tauri dev`, `cargo tauri build --debug`) run this hook too; staging the
 * ~150-400 MB engine zip there would slow every dev build and no dev bundle needs it, so the
 * stage step runs only when the caller opts in with FERRYX_BUNDLE_ENGINE=1.
 *
 * No release driver sets FERRYX_BUNDLE_ENGINE: every one stages the payload itself before the
 * inner `tauri build` and sets FERRYX_ENGINE_STAGED=1 instead (the remote linux/windows/macos
 * build scripts in scripts/lib/release-platforms.mjs, scripts/release-macos-prebuilt.sh) or runs
 * stage-engine.mjs in its own worktree (build-notarized-local.mjs). FERRYX_BUNDLE_ENGINE=1 is
 * the manual opt-in for a bare `tauri build` that should still ship the engine. In that case the
 * hook stages the payload for TAURI_ENV_TARGET_TRIPLE (or the host triple) and leaves it at
 * src-tauri/resources/browser-engine/payload/<platform>/ for the bundle resources.
 *
 * With FERRYX_ENGINE_STAGED=1 the hook skips the stage entirely, so the beforeBuild path never
 * downloads the same payload twice.
 */
import { spawnSync } from "node:child_process";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const REPO_ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..");

function run(command, args) {
  const result = spawnSync(command, args, { cwd: REPO_ROOT, env: process.env, stdio: "inherit" });
  if (result.error) throw result.error;
  if (result.status !== 0) process.exit(result.status ?? 1);
}

run("bun", ["scripts/fetch-ffmpeg.mjs"]);

// The pinned Bun + fap-drivers the macOS and Linux apps bundle (nothing on Windows).
run("bun", ["scripts/fetch-fap.mjs", "--from-env", "--prune"]);

// The FerryxMic virtual microphone driver: staged only from a verified signed package, otherwise
// the payload is emptied and the bundle carries no driver (never an unsigned one).
run("bun", ["scripts/drivers/stage-mic-drivers.mjs"]);

if (process.env.FERRYX_ENGINE_STAGED === "1") {
  // The release script already staged every platform it packages.
  console.log("before-build: the release pipeline staged the Chromium engine; skipping the hook stage");
} else if (process.env.FERRYX_BUNDLE_ENGINE === "1") {
  run("bun", ["scripts/browser-engine/stage-engine.mjs", "--from-env"]);
} else {
  // A dev bundle carries no engine; first run falls back to the on-demand signed download.
  console.log("before-build: FERRYX_BUNDLE_ENGINE is not 1; the bundle ships without the Chromium engine");
}
