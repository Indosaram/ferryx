#!/usr/bin/env node
// Isolated debug-bundle daemon lifecycle QA (plan daemon-independent-lifetime-20261017, todo 12).
//
//   node scripts/qa/daemon-lifetime/run.mjs --platform mac|linux|windows --all
//   node scripts/qa/daemon-lifetime/run.mjs --platform linux --only Q01,Q08
//   node scripts/qa/daemon-lifetime/run.mjs --platform mac --self-check     (no build, no QA: guards + hooks)
//   node scripts/qa/daemon-lifetime/run.mjs --platform mac --only Q03b --fault kill-adopted
//       (adoption todo 15 failure case: FERRYX_QA_FAULT=kill-adopted reaches every QA process;
//        Q03b must FAIL with per-pid evidence and the run exits non-zero)
//   node scripts/qa/daemon-lifetime/run.mjs --platform mac --self-test-reload
//       (harness failure self-test: builds a throwaway worktree with self-test-reload.patch, which
//        re-adds supervisor::reload in the client, runs Q00+Q04, and exits 0 only if Q04 FAILS)
//
// For separate native build and scenario invocations see ARTIFACTS.md. Only the producer compiles.
// The combined mode builds only the plan's QA debug
// bundles (cargo tauri build --debug --features local-split-qa --config <runDir>/tauri.qa.json,
// CARGO_TARGET_DIR private), never a release build, never the installed app, never the live
// daemon. Teardown kills only pids it recorded (re-checked by executable path and start time),
// removes only jobs named ferryx-qa-<runId>*, and only its own run dir.

import { existsSync, mkdirSync, readdirSync, writeFileSync } from 'node:fs';
import { copyFile, mkdtemp, rm, rmdir } from 'node:fs/promises';
import { spawnSync } from 'node:child_process';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { makeRunId, tauriQaConfig, isolationLayout, isolationEnv, assertIsolatedEnv, forbiddenRoots, assertQaExecutable, qaSupervisorName, GuardError } from './lib/guards.mjs';
import { newSummary, selectScenarios, settle, block, applyQ00Gate, computeExitCode, validateSummary, scenarioById } from './lib/summary.mjs';
import { hostFor, buildPlan, assertQaBuild, worktreePaths } from './lib/hosts.mjs';
import { artifactIdentity, assertIdleArtifactRun, claimFreshDirectories, requireNativeArtifactHost, resolveProductRoot, separateArtifactPaths, validateArtifactOptions } from './lib/artifact-mode.mjs';
import { sealArtifactSet, stageArtifactSet } from './lib/artifact-set.mjs';
import { stageLinuxQaLibraries } from './lib/linux-artifact-runtime.mjs';
import { probeHooks, missingHooksFor, QA_FAULT_ENV, QA_FAULTS } from './lib/hooks.mjs';
import { generationKey, assertDistinctKeys } from './lib/wire.mjs';
import { startAgent, fetchHostFile } from './lib/remote.mjs';
import { createJobs, macHubIsolationVerdict } from './lib/jobs.mjs';
import { createGuiDriver, macGuiExecutable } from './lib/gui.mjs';
import { assembleDaemonHelper } from '../../macos-daemon-helper.mjs';
import { finalizeMacosBundle } from '../../lib/release-platforms.mjs';
import { connectMahord, createMacLocalInput } from './lib/mahord.mjs';
import { createAppReplacer } from './lib/replace.mjs';
import { sshHostId } from './lib/sshd.mjs';
import { run } from './lib/proc.mjs';
import * as g1 from './scenarios/q00-q03.mjs';
import { Q03b } from './scenarios/q03b.mjs';
import * as g2 from './scenarios/q04-q06.mjs';
import * as g3 from './scenarios/q07-q09.mjs';
import * as g4 from './scenarios/q10-q13.mjs';
import * as g5 from './scenarios/q14.mjs';
import { recoverOwnerAfterException, invalidateOwnerState } from './scenarios/common.mjs';

const HERE = path.dirname(fileURLToPath(import.meta.url));
// The checkout this code lives in. A driver checkout may instead point at a separate product
// checkout whose sealed artifacts it consumes (FERRYX_QA_REUSE_PRODUCT_ROOT, see resolveProductRoot).
const REPO = path.resolve(HERE, '../../..');
/**
 * Where evidence lands. Kept separate from HOSTS.mac so the mac lane can target a remote Mac.
 * When the lane runs inside its target host (transport: local), the controller path does not exist
 * there, so FERRYX_QA_EVIDENCE_ROOT overrides it with a host-local directory to copy back from.
 */
const CONTROLLER_EVIDENCE_ROOT = process.env.FERRYX_QA_EVIDENCE_ROOT
  ?? '/Volumes/T9-Mac/project/ferryx-wt/.evidence/daemon-independent-lifetime-20261017';
export const RUNNERS = Object.freeze({ ...g1, Q03b, ...g2, ...g3, ...g4, Q14: g5.Q14 });

const syncExec = (cmd, args) => {
  const r = spawnSync(cmd, args, { encoding: 'utf8' });
  const out = { status: r.status === null ? -1 : r.status, stdout: r.stdout ?? '', stderr: r.stderr ?? '' };
  if (out.status !== 0) throw new Error(`${cmd} ${args.join(' ')} exited ${out.status}: ${out.stderr}`);
  return out;
};

/** todo 13 on a QA bundle: nested signed helper, then inside-out ad-hoc re-seal, no notarization. */
/**
 * Entitlements for the ad-hoc QA bundle. A QA build signs with identity '-' and therefore has no Team ID,
 * while Contents/Frameworks carries the FFmpeg dylibs. Under the hardened runtime the library-validation
 * check then rejects them at dyld time ("mapping process and mapped file have different Team IDs").
 * A release signs every Mach-O with one Developer ID, so it never needs this; the QA bundle does.
 */
function writeMacQaEntitlements(entitlements, workspaceDir) {
  const text = `<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>com.apple.security.cs.disable-library-validation</key>
  <true/>
</dict>
</plist>
`;
  const target = entitlements ?? joinFor('mac', workspaceDir, 'qa-entitlements.plist');
  mkdirSync(path.dirname(target), { recursive: true });
  writeFileSync(target, text);
  return target;
}

export function signMacQaBundle({ appPath, entitlements, workspaceDir, exec = syncExec }) {
  // bundle.macOS.frameworks copies the FFmpeg dylibs into Contents/Frameworks, but the ad-hoc QA build
  // does not sign them. Sealing the app while they are unsigned fails with
  // "code object is not signed at all / In subcomponent: .../Frameworks/libavutil.61.dylib",
  // so sign the frameworks before any nested bundle is sealed (inside-out order).
  const qaEntitlements = writeMacQaEntitlements(entitlements, workspaceDir);
  const frameworksDir = joinFor('mac', appPath, 'Contents', 'Frameworks');
  if (existsSync(frameworksDir)) {
    for (const name of readdirSync(frameworksDir).sort()) {
      const dylib = joinFor('mac', frameworksDir, name);
      exec('codesign', ['--force', '--options', 'runtime', '--sign', '-', '--entitlements', qaEntitlements, dylib]);
    }
  }
  const helper = assembleDaemonHelper({ appPath, identity: '-', entitlements: qaEntitlements, exec });
  const sealed = finalizeMacosBundle({ appPath, workspaceDir, signingIdentity: '-', approveNotarization: false, entitlements: qaEntitlements, exec });
  // finalizeMacosBundle signs with '--options runtime'. This bundle is ad-hoc signed (identity '-', no Team ID)
  // and is never distributed, so hardened runtime only buys a dyld rejection:
  // "mapping process and mapped file have different Team IDs" for the copied FFmpeg dylibs.
  // Re-seal inside-out without the hardened-runtime flag; library validation is not applied then.
  const stripRuntime = (target) => exec('codesign', ['--force', '--sign', '-', target]);
  if (existsSync(frameworksDir)) {
    for (const name of readdirSync(frameworksDir).sort()) stripRuntime(joinFor('mac', frameworksDir, name));
  }
  // Contents/Helpers holds the daemon helper .app and MUST stay signed, or launchd refuses to exec it.
  // The SSH remote-helper that IS integrity-checked (sha256 + byte_length against
  // resources/helpers/manifest.json) lives in Contents/Resources/helpers/<triple>/ and is left untouched
  // by this function: re-signing it changed its length (measured 1590640 -> 1581520) and broke Q08.
  const helpersDir = joinFor('mac', appPath, 'Contents', 'Helpers');
  if (existsSync(helpersDir)) {
    for (const name of readdirSync(helpersDir).sort()) {
      if (!name.endsWith('.app')) continue;
      const nested = joinFor('mac', helpersDir, name);
      const nestedMacos = joinFor('mac', nested, 'Contents', 'MacOS');
      if (existsSync(nestedMacos)) {
        for (const exe of readdirSync(nestedMacos).sort()) stripRuntime(joinFor('mac', nestedMacos, exe));
      }
      stripRuntime(nested);
    }
  }
  // The main executable name comes from Info.plist (CFBundleExecutable), not from the .app directory name.
  const macosDir = joinFor('mac', appPath, 'Contents', 'MacOS');
  if (existsSync(macosDir)) {
    const plist = exec('plutil', ['-extract', 'CFBundleExecutable', 'raw', joinFor('mac', appPath, 'Contents', 'Info.plist')]);
    const exeName = String(plist.stdout ?? '').trim();
    if (exeName) {
      const mainExe = joinFor('mac', macosDir, exeName);
      if (existsSync(mainExe)) stripRuntime(mainExe);
    }
  }
  stripRuntime(appPath);
  return { helper, sealed };
}

/** QA worktree under the host's worktree root (AGENTS.md); --worktree-slug picks another one. */
export const DEFAULT_WORKTREE_SLUG = 'daemon-lifetime-w5-t12-20261018';

export function parseArgs(argv) {
  const out = { platform: null, all: false, only: [], selfCheck: false, selfTestReload: false, evidenceDir: null, runId: null, keepRunDir: false, v1Worktree: null, baselineWorktree: null, worktreeSlug: DEFAULT_WORKTREE_SLUG, fault: null, buildOnly: null, reuseArtifacts: null, manifestSha256: null, v1Rev: null, baselineRev: null };
  const artifactArgs = { '--build-only': 'buildOnly', '--reuse-artifacts': 'reuseArtifacts', '--manifest-sha256': 'manifestSha256', '--v1-rev': 'v1Rev', '--baseline-rev': 'baselineRev' };
  for (let i = 0; i < argv.length; i += 1) {
    const a = argv[i];
    if (a === '--platform') out.platform = argv[++i];
    else if (a === '--all') out.all = true;
    else if (a === '--only') out.only = argv[++i].split(',').map((s) => s.trim()).filter(Boolean);
    else if (a === '--self-check') out.selfCheck = true;
    else if (a === '--self-test-reload') out.selfTestReload = true;
    else if (a === '--evidence-dir') out.evidenceDir = argv[++i];
    else if (a === '--run-id') out.runId = argv[++i];
    else if (a === '--v1-worktree') out.v1Worktree = argv[++i];
    else if (a === '--baseline-worktree') out.baselineWorktree = argv[++i];
    else if (a === '--worktree-slug') out.worktreeSlug = argv[++i];
    else if (a === '--fault') out.fault = argv[++i];
    else if (a === '--keep-run-dir') out.keepRunDir = true;
    else if (Object.hasOwn(artifactArgs, a)) {
      const value = argv[++i];
      if (!value || value.startsWith('--') || out[artifactArgs[a]] !== null) throw new GuardError('QA_ARTIFACT_OPTIONS', `${a} requires one value`);
      out[artifactArgs[a]] = value;
    }
    else throw new Error(`unknown argument ${a}`);
  }
  if (!['mac', 'linux', 'windows'].includes(out.platform)) throw new Error('--platform mac|linux|windows is required');
  if (!/^[a-z0-9][a-z0-9-]*$/.test(out.worktreeSlug ?? '')) throw new Error('--worktree-slug must be lowercase letters, digits and -');
  validateArtifactOptions(out);
  if (out.buildOnly) return out;
  if (out.fault !== null) {
    // A fault is a harness self-test of one scenario: it must never leak into an --all run.
    const only = QA_FAULTS[out.fault];
    if (!only) throw new Error(`--fault must be one of ${Object.keys(QA_FAULTS).join(', ')}`);
    if (out.all || out.selfCheck || out.selfTestReload || out.only.length !== 1 || out.only[0] !== only) throw new Error(`--fault ${out.fault} runs with --only ${only} alone`);
  }
  if (out.selfTestReload) {
    if (out.selfCheck || out.all || out.only.length) throw new Error('--self-test-reload runs Q04 only; it takes no --all, --only or --self-check');
    out.only = ['Q04'];
    return out;
  }
  if (!out.selfCheck && !out.all && out.only.length === 0) throw new Error('--all or --only Qxx,... is required');
  return out;
}

/** The patch that re-adds supervisor::reload in the client (plan todo 12 failure scenario). */
export const SELF_TEST_PATCH = 'self-test-reload.patch';

/** Exit code of a --self-test-reload run: 0 only when Q04 ran and FAILED against the patched build. */
export function selfTestExitCode(summary) {
  const q04 = summary.scenarios.find((s) => s.id === 'Q04');
  return q04?.status === 'FAIL' ? 0 : 1;
}

/**
 * Runs on a fresh worktree: the ghostty submodule and ui/node_modules. Build steps assume both
 * (tauri's beforeBuildCommand is `bun run --cwd ui build`), and neither exists in a new worktree -
 * a gate failed on maho-win because the worktree was created by hand and deps were missing.
 */
async function prepareWorktreeDeps({ host, agent, worktree }) {
  const git = async (args) => {
    const r = await agent.call('exec', { command: 'git', args, deadlineMs: 900_000 });
    if (r.status !== 0) throw new GuardError('WORKTREE_SETUP_FAILED', `git ${args.join(' ')} exited ${r.status}: ${r.stderr}`);
  };
  // The ghostty submodule is cloned from the canonical clone's local module dir (file transport).
  await git(['-C', worktree, '-c', 'protocol.file.allow=always', 'submodule', 'update', '--init', '--recursive']);
  const deps = await agent.call('exec', { command: 'bun', args: ['install', '--cwd', joinFor(host.platform, worktree, 'ui'), '--frozen-lockfile'], deadlineMs: 900_000 });
  if (deps.status !== 0) throw new GuardError('WORKTREE_SETUP_FAILED', `bun install exited ${deps.status}: ${deps.stderr}`);
  return true;
}

/**
 * Files a build tree must carry before tauri's beforeBuildCommand (`bun run --cwd ui build` =
 * `tsc && vite build`) and build_ghostty.rs can run. Both are probed as FILES, never as a shell
 * test and never as a bare directory.
 */
export const BUILD_DEPS = Object.freeze({
  // npm ships this file on every platform; node_modules/.bin holds a POSIX symlink or, on Windows,
  // a tsc.cmd shim, neither of which is a stable host-independent marker.
  tsc: ['ui', 'node_modules', 'typescript', 'bin', 'tsc'],
  // build_ghostty.rs treats a missing build.zig as an uninitialized submodule
  // ('Ghostty source at ... appears uninitialized'), and an uninitialized gitlink is an EMPTY
  // directory: a directory existence probe passes on a tree that cannot build. The submodule is
  // src-tauri/vendor/ghostty (.gitmodules), not the retired src-tauri/ghostty path.
  ghostty: ['src-tauri', 'vendor', 'ghostty', 'build.zig'],
});

/**
 * Names in BUILD_DEPS that `worktree` does not carry, probed through the agent's own `exists`
 * primitive: a `sh -c` probe dies on a Windows lane with 'spawn sh ENOENT' (run surv-win-1117g),
 * because cmd/PowerShell hosts ship no POSIX shell.
 */
export async function missingBuildDeps({ host, agent, worktree }) {
  const missing = [];
  for (const [name, parts] of Object.entries(BUILD_DEPS)) {
    const present = await agent.call('exists', { file: joinFor(host.platform, worktree, ...parts) });
    if (!present) missing.push(name);
  }
  return missing;
}

/**
 * A lane builds from a checkout the harness did not prepare itself, which may be a hand-made
 * worktree carrying no ui/node_modules and no ghostty submodule. Their absence surfaced only as an
 * opaque 'error: Script not found "tsc"' BUILD_FAILED (run surv-mac-1117h). Only install when a
 * marker is missing, so a prepared tree never pays a relink on every run.
 */
async function ensureBuildDeps({ host, agent, worktree }) {
  const missing = await missingBuildDeps({ host, agent, worktree });
  if (missing.length === 0) return true;
  return prepareWorktreeDeps({ host, agent, worktree });
}

/**
 * The gate's build tree. A remote worktree must exist and carry its deps before build A; creating it
 * here (and removing it at teardown) is what lets a gate run on a host that has no checkout yet -
 * run 20261112t072829z only built after ui/node_modules and the ghostty submodule were added by hand,
 * and a fresh host failed build A in tauri's beforeBuildCommand.
 */
async function prepareGateWorktree({ host, agent, worktree, live, summary, writeSummary = () => {} }) {
  const exists = await agent.call('exists', { file: worktree });
  if (!exists) {
    const head = (await agent.call('exec', { command: 'git', args: ['-C', host.canonical, 'rev-parse', 'HEAD'] })).stdout.trim();
    const added = await agent.call('exec', { command: 'git', args: ['-C', host.canonical, 'worktree', 'add', '--detach', worktree, head], deadlineMs: 900_000 });
    if (added.status !== 0) throw new GuardError('WORKTREE_SETUP_FAILED', `git worktree add exited ${added.status}: ${added.stderr}`);
    const handle = {
      worktree,
      head,
      remove: async () => {
        for (const args of [['-C', host.canonical, 'worktree', 'remove', '--force', worktree], ['-C', host.canonical, 'worktree', 'prune']]) {
          const r = await agent.call('exec', { command: 'git', args, deadlineMs: 900_000 });
          if (r.status !== 0) throw new Error(`git ${args.join(' ')} exited ${r.status}: ${r.stderr}`);
        }
      },
    };
    live.createdWorktree = handle;
    summary.createdWorktree = { worktree, head, removed: false };
    writeSummary();
  }
  return prepareWorktreeDeps({ host, agent, worktree });
}

/**
 * Throwaway worktree for the self-test: `git worktree add` of this checkout's HEAD under the
 * host's worktree root, then `git apply` of the patch. Returns the worktree path and a remover.
 * The handle goes to `register` as soon as the worktree exists, so a later setup failure (submodule,
 * apply, bun install) still leaves the caller's teardown a worktree to remove.
 */
export async function prepareSelfTestWorktree({ host, agent, runId, source, register }) {
  const slug = `selftest-reload-${runId.toLowerCase().replace(/[^a-z0-9-]/g, '-')}`;
  const worktree = worktreePaths(host, slug).worktree;
  const head = (await agent.call('exec', { command: 'git', args: ['-C', source, 'rev-parse', 'HEAD'] })).stdout.trim();
  const git = async (args) => {
    const r = await agent.call('exec', { command: 'git', args, deadlineMs: 900_000 });
    if (r.status !== 0) throw new GuardError('SELF_TEST_SETUP_FAILED', `git ${args.join(' ')} exited ${r.status}: ${r.stderr}`);
  };
  await git(['-C', host.canonical, 'worktree', 'add', '--detach', worktree, head]);
  const handle = {
    worktree,
    head,
    remove: async () => {
      for (const args of [['-C', host.canonical, 'worktree', 'remove', '--force', worktree], ['-C', host.canonical, 'worktree', 'prune']]) {
        const r = await agent.call('exec', { command: 'git', args, deadlineMs: 900_000 });
        if (r.status !== 0) throw new Error(`git ${args.join(' ')} exited ${r.status}: ${r.stderr}`);
      }
    },
  };
  register(handle);
  // The ghostty submodule is cloned from the canonical clone's local module dir (file transport).
  await git(['-C', worktree, '-c', 'protocol.file.allow=always', 'submodule', 'update', '--init', '--recursive']);
  await git(['-C', worktree, 'apply', joinFor(host.platform, worktree, 'scripts', 'qa', 'daemon-lifetime', SELF_TEST_PATCH)]);
  await prepareWorktreeDeps({ host, agent, worktree });
  return handle;
}

/** Every runner must exist for every scenario id, and the summary must list them all. */
export function assertRunnersComplete(runners = RUNNERS, ids) {
  const missing = ids.filter((id) => typeof runners[id] !== 'function');
  if (missing.length) throw new Error(`no runner for ${missing.join(', ')}`);
  return true;
}

export function joinFor(platform, ...parts) {
  return platform === 'windows' ? path.win32.join(...parts) : path.posix.join(...parts);
}

/**
 * The baseline step is a plain cargo build (no tauri beforeBuildCommand), but tauri_build still
 * requires frontendDist (../ui/dist) to exist. The daemon-only baseline binary needs no real UI,
 * so create an empty, gitignored <worktree>/ui/dist on the host (mkdir -p: idempotent, never
 * touches tracked files or an existing dist). Runs through exec because the agent's mkdir is
 * confined to the run dir.
 */
export async function prepareBaselineDist({ host, agent, worktree }) {
  const dir = joinFor(host.platform, worktree, 'ui', 'dist');
  const r = await agent.call('exec', { command: 'node', args: ['-e', 'require("fs").mkdirSync(process.argv[1],{recursive:true})', dir] });
  if (r.status !== 0) throw new GuardError('BASELINE_DIST_FAILED', `mkdir ${dir} exited ${r.status}: ${r.stderr}`);
  return dir;
}

/**
 * One QA build. Output never crosses the agent channel: the agent writes stdout+stderr to
 * <runDir>/build-logs/build-<name>.log on the host and the real exit (status, signal, timedOut) to
 * build-<name>.status.json beside it, and returns only that exit and a bounded tail. Both files
 * are then copied to the evidence dir as files (build-<name>.log keeps its name). A failed copy
 * leaves the returned tail in build-<name>.log instead, marked as such, and is recorded on the
 * result; the build outcome is still decided by the recorded exit.
 */
export async function runBuildStep({ host, agent, name, step, runDir, localEvidence, fetch = fetchHostFile }) {
  const logFile = joinFor(host.platform, runDir, 'build-logs', `build-${name}.log`);
  const statusFile = joinFor(host.platform, runDir, 'build-logs', `build-${name}.status.json`);
  const built = await agent.call('execLogged', { command: step.command, args: step.args, cwd: step.cwd, env: step.env, logFile, statusFile, deadlineMs: 4 * 3_600_000 });
  const localLog = path.join(localEvidence, `build-${name}.log`);
  const localStatus = path.join(localEvidence, `build-${name}.status.json`);
  const fetchErrors = [];
  try { await fetch(host, logFile, localLog); } catch (error) {
    fetchErrors.push(`log: ${error?.message ?? error}`);
    writeFileSync(localLog, `[full log copy failed: ${error?.message ?? error}; last lines returned by the agent follow]\n${built.tail}\n`);
  }
  try { await fetch(host, statusFile, localStatus); } catch (error) {
    fetchErrors.push(`status: ${error?.message ?? error}`);
    writeFileSync(localStatus, `${JSON.stringify({ ...built, tail: undefined, copyFailed: true }, null, 2)}\n`);
  }
  const ok = built.status === 0 && !built.signal && !built.timedOut && !built.error;
  return { ...built, ok, localLog, localStatus, fetchErrors };
}

/** BUILD_FAILED detail: the recorded exit code, signal, timeout or spawn error. */
export function buildFailureDetail(name, built) {
  const parts = [`exit=${built.status}`, `signal=${built.signal ?? 'none'}`];
  if (built.timedOut) parts.push('timedOut');
  if (built.error) parts.push(`error=${built.error}`);
  return `${name} ${parts.join(' ')}`;
}

/** Artifact descriptor for a built QA bundle (per platform layout of cargo tauri build --debug). */
export function artifactPaths({ platform, targetDir, productName, name }) {
  const dbg = joinFor(platform, targetDir, 'debug');
  if (platform === 'mac') {
    const appPath = joinFor(platform, dbg, 'bundle', 'macos', `${productName}.app`);
    return { name, appPath, guiExecutable: macGuiExecutable(appPath), cliExecutable: joinFor(platform, dbg, 'ferryx-cli'), daemonSource: macGuiExecutable(appPath) };
  }
  const exe = platform === 'windows' ? 'ferryx.exe' : 'ferryx';
  const cli = platform === 'windows' ? 'ferryx-cli.exe' : 'ferryx-cli';
  return { name, appPath: null, guiExecutable: joinFor(platform, dbg, exe), cliExecutable: joinFor(platform, dbg, cli), daemonSource: joinFor(platform, dbg, exe) };
}

/**
 * Windows debug executables load the staged FFmpeg DLLs from their own directory at runtime, so the
 * artifact copy must carry every DLL of the build output too. Copying `*.dll` (not a name list) keeps
 * the staging correct across an FFmpeg major bump: a hardcoded avcodec-63.dll fails the whole run
 * with 0xC0000135 (STATUS_DLL_NOT_FOUND) the moment the pinned SDK moves to 64.
 */
export function windowsArtifactCopyCommand(guiExecutable, cliExecutable, destRoot) {
  const dir = path.win32.dirname(guiExecutable);
  const literal = (s) => `'${s.replaceAll("'", "''")}'`;
  return {
    command: 'powershell.exe',
    args: ['-NoProfile', '-Command', `$ErrorActionPreference='Stop'; Copy-Item -LiteralPath ${literal(guiExecutable)},${literal(cliExecutable)} -Destination ${literal(destRoot)}; Get-ChildItem -LiteralPath ${literal(dir)} -File -Filter '*.dll' | Copy-Item -Destination ${literal(destRoot)}`],
  };
}

/**
 * The remote helper assets an installed Windows or Linux app carries next to its executable
 * (tauri.conf.json bundle.resources maps resources/helpers to helpers). A debug --no-bundle build
 * does not copy resources, so without this copy runtime_stage finds no assets near the QA GUI, the
 * staged daemon generation has no helpers dir, and every SSH spawn fails with
 * CLI_EXECUTABLE_NOT_FOUND (run 20261210t010626z Q11). macOS bundles already hold them.
 */
export function helperAssetsCopyCommand(platform, worktree, destRoot) {
  const source = joinFor(platform, worktree, 'src-tauri', 'resources', 'helpers');
  const destination = joinFor(platform, destRoot, 'helpers');
  if (platform !== 'windows') return { command: 'cp', args: ['-R', source, destination] };
  const literal = (s) => `'${s.replaceAll("'", "''")}'`;
  return {
    command: 'powershell.exe',
    args: ['-NoProfile', '-Command', `$ErrorActionPreference='Stop'; Copy-Item -LiteralPath ${literal(source)} -Destination ${literal(destination)} -Recurse`],
  };
}

/**
 * Windows Defender Firewall asks "allow this app on public and private networks?" the first time
 * an executable it has no rule for listens beyond loopback, and the QA daemon does (the paired-host
 * direct socket binds 0.0.0.0, paired_host/direct/bind.rs). Every run stages its daemon under a new
 * path, so every run raised a new topmost "Windows Security" prompt that took the foreground, ate
 * the Q11 pane click and every typed key (run 20261210t054608z Q11 screenshot; the prompt from run
 * 20261210t010626z was still up). A rule for the program suppresses the prompt, so the run blocks
 * inbound traffic for its own executables (the QA lanes talk over loopback only, which the firewall
 * does not filter) under one group, removed by group at teardown.
 */
export function windowsFirewallGroup(runId) {
  return `ferryx-qa-${runId}`;
}

export function windowsFirewallQuietCommand(runId, programs) {
  const literal = (s) => `'${s.replaceAll("'", "''")}'`;
  const group = literal(windowsFirewallGroup(runId));
  const rules = [...new Set(programs)].map((p) => `New-NetFirewallRule -DisplayName ${group} -Group ${group} -Direction Inbound -Action Block -Profile Any -Program ${literal(p)} | Out-Null`);
  return { command: 'powershell.exe', args: ['-NoProfile', '-Command', `$ErrorActionPreference='Stop'; ${rules.join('; ')}`] };
}

export function windowsFirewallRemoveCommand(runId) {
  return { command: 'powershell.exe', args: ['-NoProfile', '-Command', `Get-NetFirewallRule -Group '${windowsFirewallGroup(runId)}' -ErrorAction SilentlyContinue | Remove-NetFirewallRule`] };
}

/**
 * The owner record a release daemon writes: server.rs get_runtime_dir() of a release build
 * (/tmp/ferryx-<uid>, or %LOCALAPPDATA%\Ferryx\runtime with the product's TEMP fallback) + owner.json.
 */
export function releaseOwnerFile(platform, { uid, localAppData }) {
  if (platform !== 'windows') return `/tmp/ferryx-${uid}/owner.json`;
  if (!localAppData) throw new GuardError('RELEASE_OWNER_PATH', 'the host reported no LOCALAPPDATA/TEMP directory');
  return path.win32.join(localAppData, 'Ferryx', 'runtime', 'owner.json');
}

/**
 * Release receipt from the owner record read before and after the run: absent (no release owner
 * either time; nothing to compare), continuous (the same record), or changed.
 */
export function releaseContinuity(before, after) {
  if (before === null && after === null) return { state: 'absent', unchanged: true };
  if (before === after) return { state: 'continuous', unchanged: true };
  return { state: 'changed', unchanged: false };
}

/** Teardown steps for the run's optional resources, read when teardown runs (they may appear mid-setup). */
export function teardownExtras(live, summary) {
  return [
    ['self-test-worktree', async () => {
      if (!live.selfTest) return;
      await live.selfTest.remove();
      if (summary.selfTestReload) summary.selfTestReload.removed = true;
    }],
    ['created-worktree', async () => {
      if (!live.createdWorktree) return;
      await live.createdWorktree.remove();
      summary.createdWorktree.removed = true;
    }],
    ['mahord', async () => { if (live.mahord) await live.mahord.close(); }],
  ];
}

/**
 * After a scenario threw, its owner state is unknown (run-9a5db442: Q08b's exception left the
 * v1bump owner running and Q10 adopted it). The failed scenario's owner is retired and a fresh A
 * owner started before the next scenario; the outcome is its own assertion and evidence file of
 * the failed scenario, and a failed recovery never replaces the original exception.
 */
export async function recoverAfterScenarioException(ctx, result, { writeFileSync: write, localEvidence, recover = recoverOwnerAfterException }) {
  const recovery = await recover(ctx, ctx.artifacts.A);
  if (!recovery.ok) {
    // No confirmed owner: later scenarios block on requireOwner (OWNER_UNAVAILABLE) instead of
    // dereferencing a half-restored state.
    await invalidateOwnerState(ctx);
    ctx.state.ownerLost = `${result.id} threw and owner recovery failed: ${recovery.code ?? recovery.error ?? 'unknown'}`;
  }
  const file = path.join(localEvidence, `${result.id}-exception-recovery.json`);
  write(file, `${JSON.stringify(recovery, null, 2)}\n`);
  result.evidence.push(file);
  result.assertions.push({ name: 'owner of the failed scenario retired and a fresh QA owner started', ok: recovery.ok === true, detail: recovery });
  return recovery;
}

/** Recorded pids of this run's GUIs (registry roles gui-<tag>). */
export async function recordedGuiPids(agent) {
  return new Set((await agent.call('recorded')).filter((e) => String(e.role).startsWith('gui-')).map((e) => e.pid));
}

/**
 * Per-scenario cleanup, on every exit path: each GUI the scenario recorded that is still alive and
 * is not the run's current GUI (ctx.state.gui) ends through the agent's identity-checked registry
 * kill of its recorded pid. A leftover is evidence, never a silent kill (run-q00fix-all: g1 from
 * Q01 was still running at Q10b).
 */
export async function endScenarioGuis(ctx, result, before, { writeFileSync: write, localEvidence }) {
  const keep = ctx.state.gui?.pid ?? null;
  const ended = [];
  for (const e of await ctx.agent.call('recorded')) {
    if (!String(e.role).startsWith('gui-') || before.has(e.pid) || e.pid === keep) continue;
    if ((await ctx.agent.call('check', { pid: e.pid })) !== 'match') continue;
    const exit = ctx.agent.call('waitExit', { pid: e.pid, deadlineMs: 30_000 });
    const killed = await ctx.agent.call('kill', { pid: e.pid, signal: 'SIGKILL' }).catch((error) => ({ error: String(error?.message ?? error) }));
    ended.push({ pid: e.pid, role: e.role, killed, exit: await exit });
  }
  if (ended.length) {
    const file = path.join(localEvidence, `${result.id}-leftover-guis.json`);
    write(file, `${JSON.stringify(ended, null, 2)}\n`);
    result.evidence.push(file);
  }
  return ended;
}

/**
 * Runs `work`, then `teardown` and `stop` on every exit path. A work failure is kept in
 * summary.error and rethrown after teardown with exit code 2; a failing teardown or stop is recorded
 * beside it and never replaces it.
 */
export async function runWithTeardown({ summary, work, teardown, stop, writeSummary, log = () => {} }) {
  let runError = null;
  try {
    await work();
  } catch (error) {
    runError = error;
    summary.error = String(error?.stack ?? error);
    writeSummary();
    log({ runError: String(error?.message ?? error) });
  }
  for (const [key, fn] of [['teardownError', teardown], ['stopError', stop]]) {
    try {
      await fn();
    } catch (error) {
      if (!runError) throw error;
      summary[key] = String(error?.stack ?? error);
    }
  }
  if (runError) {
    summary.finishedAt = new Date().toISOString();
    summary.exitCode = 2;
    writeSummary();
    throw runError;
  }
}

/** The QA daemons' own log: FERRYX_DATA_DIR (layout.data, guards.mjs isolationEnv) + logs/daemon.log. */
export function daemonLogFile(platform, layout) {
  return joinFor(platform, layout.data, 'logs', 'daemon.log');
}

/**
 * Teardown for every exit path of a run, including a build or setup failure before any scenario.
 * Recorded pids only, QA-named jobs only, the run's own dirs only. A failing step is recorded in
 * teardown.errors (and as a leftover, so the run is never clean) and does not stop later steps;
 * the run dirs are removed only when nothing is left behind and no step failed.
 */
export async function teardownRun({ summary, agent, jobs, host, layout, runDirs, qaRoots, localEvidence, prodSnapshot, extra = [], keepRunDir = false }) {
  const errors = [];
  const step = async (name, fn) => {
    try { await fn(); } catch (error) { errors.push({ step: name, error: String(error?.message ?? error) }); }
  };
  // The run dir (and its logs/) is removed below: copy every log into the evidence first, so a
  // FAIL keeps the GUI and daemon logs that explain it (r3 Q00 lost gui-g1.log this way).
  // A log its live writer holds exclusively (Windows sshd -E: EBUSY) is copied after the kill.
  const locked = [];
  const copyLog = async (name) => {
    const text = await agent.call('readFile', { file: joinFor(host.platform, layout.logs, name) });
    if (text !== null) writeFileSync(path.join(localEvidence, `runlog-${name}`), text);
  };
  await step('copy-logs', async () => {
    const listed = await agent.call('exec', { command: 'node', args: ['-e', 'try{console.log(JSON.stringify(require("fs").readdirSync(process.argv[1])))}catch{console.log("[]")}', layout.logs] });
    for (const name of JSON.parse(listed.stdout || '[]')) {
      try { await copyLog(name); } catch (error) { if (/EBUSY/.test(String(error?.message ?? error))) locked.push(name); else throw error; }
    }
  });
  // Every QA daemon writes <FERRYX_DATA_DIR>/logs/daemon.log (daemon/logging.rs open_log), outside
  // layout.logs: run-int1 and run-q08 lost the only record of the Q08 handover aborts this way.
  await step('copy-daemon-log', async () => {
    // A layout without a data dir (no isolation layout yet) has no daemon log to copy.
    if (!layout.data) return;
    const file = daemonLogFile(host.platform, layout);
    const text = await agent.call('readFile', { file });
    if (text !== null) writeFileSync(path.join(localEvidence, 'runlog-daemon.log'), text);
  });
  // The private sshd's remote-helper daemon outlives the session that started it (it daemonises
  // outside the run dirs): record any not yet recorded before the kill, remove its root after.
  await step('record-ssh-helper', async () => {
    await agent.call('recordSshHelper', { hostId: sshHostId(summary.runId) });
  });
  const removeJobs = async () => {
    for (const name of await jobs.listQaJobs()) {
      await jobs.remove(name);
      summary.teardown.jobsRemoved.push(name);
    }
    if (host.platform === 'linux') await agent.call('exec', { command: 'systemctl', args: ['--user', 'daemon-reload'] });
  };
  // Windows: end and delete the QA tasks first. A task's watchdog respawns a killed daemon, and
  // that child was never recorded (only-q11 leftover pid 27232).
  if (host.platform === 'windows') await step('remove-jobs', removeJobs);
  if (host.platform === 'windows') await step('remove-firewall-rules', async () => {
    const r = await agent.call('exec', windowsFirewallRemoveCommand(summary.runId));
    if (r.status !== 0) throw new Error(`Remove-NetFirewallRule exited ${r.status}: ${r.stderr || r.stdout}`);
  });
  await step('kill-recorded', async () => {
    const t = await agent.call('teardownRecorded');
    summary.teardown.killed = t.killed.map((e) => ({ pid: e.pid, role: e.role }));
    summary.teardown.refused = t.refused;
    summary.teardown.gone = (t.gone ?? []).map((e) => ({ pid: e.pid, role: e.role }));
    // macOS: a refused kill leaves a process the run may not signal. Record what is still there and
    // which images it mapped, so the refusal is diagnosable without re-running the scenario.
    if (host.platform === 'mac') for (const entry of t.refused) {
      entry.observedAfterRefusal = await agent.call('probe', { pid: entry.pid });
      entry.textMappings = await agent.call('exec', { command: '/usr/sbin/lsof', args: ['-nP', '-a', '-p', String(entry.pid), '-d', 'txt', '-Fn'], deadlineMs: 5000 });
    }
  });
  if (locked.length) await step('copy-locked-logs', async () => { for (const name of locked) await copyLog(name); });
  // Windows: a GUI still alive during the first pass re-registers its missing generation task
  // before the kill (only4: task file rewritten at 09:05:49, after remove-jobs, kept as a
  // leftover). Sweep again once every recorded pid is gone; the leftover check below still runs.
  if (host.platform === 'windows') await step('remove-jobs-after-kill', removeJobs);
  await step('remove-ssh-helper-roots', async () => {
    const r = await agent.call('removeSshHelperRoots');
    summary.teardown.dirsRemoved.push(...(r?.removed ?? []).map((h) => h.root));
    summary.teardown.leftovers.push(...(r?.kept ?? []).map((h) => ({ kind: 'ssh-helper-root', ...h })));
  });
  if (host.platform !== 'windows') await step('remove-jobs', removeJobs);
  await step('leftovers', async () => {
    summary.teardown.leftovers = [
      ...(await jobs.listQaJobs()).map((j) => ({ kind: 'job', name: j })),
      // Windows: a task-definition record of this run left in the real supervisor dir.
      ...(jobs.listQaTaskXml ? await jobs.listQaTaskXml() : []).map((file) => ({ kind: 'task-xml', file })),
      ...(await agent.call('table')).filter((r) => r.executable && qaRoots.some((root) => r.executable.toLowerCase().startsWith(root.toLowerCase()))).map((r) => ({ kind: 'process', pid: r.pid, executable: r.executable })),
    ];
  });
  // A run kept for inspection (--keep-run-dir) leaves its directory: the failing GUI's data dir,
  // its logs and its seeded session files are the only record of what the product did.
  if (!keepRunDir && summary.teardown.leftovers.length === 0 && errors.length === 0) {
    await step('remove-run-dirs', async () => {
      for (const dir of runDirs) {
        await agent.call('remove', { target: dir });
        summary.teardown.dirsRemoved.push(dir);
        if (await agent.call('exists', { file: dir })) summary.teardown.leftovers.push({ kind: 'dir', path: dir });
      }
    });
  }
  summary.releaseDaemon.state = 'unverified';
  summary.releaseDaemon.unchanged = null;
  await step('release-daemon-snapshot', async () => {
    summary.releaseDaemon.after = await prodSnapshot();
    Object.assign(summary.releaseDaemon, releaseContinuity(summary.releaseDaemon.before, summary.releaseDaemon.after));
  });
  for (const [name, fn] of extra) await step(name, fn);
  summary.teardown.errors = errors;
  summary.teardown.leftovers.push(...errors.map((e) => ({ kind: 'teardown-error', ...e })));
  return summary.teardown;
}

// Both the combined run and the build-only producer use exactly the same build plan and signing path.
async function buildVariants({ opts, host, agent, worktree, runId, runDir, localEvidence, live, summary, writeSummary }) {
  const selfTest = opts.selfTestReload ? await prepareSelfTestWorktree({ host, agent, runId, source: worktree, register: (h) => {
    live.selfTest = h;
    summary.selfTestReload = { worktree: h.worktree, head: h.head, patch: SELF_TEST_PATCH, expect: 'Q04 FAIL', removed: false };
  } }) : null;
  const buildFrom = selfTest ? selfTest.worktree : worktree;
  // A remote worktree the harness did not prepare itself (deps: ghostty submodule, ui/node_modules)
  // fails build A in tauri's beforeBuildCommand. Preparing here is idempotent when it is already done.
  if (host.transport.kind !== 'local' && !selfTest) await prepareGateWorktree({ host, agent, worktree: buildFrom, live, summary, writeSummary });
  // The same beforeBuildCommand runs on a local lane, where buildFrom is whatever checkout the run
  // was launched from. A fresh worktree there has no ui/node_modules, so tauri's
  // 'bun --bun tsc && vite build' died with 'error: Script not found "tsc"' and the whole gate
  // reported BUILD_FAILED before the first scenario (run surv-mac-1117h, 2026-11-18). Check first
  // and only pay the install when a dep is actually missing, so warm trees are untouched.
  if (host.transport.kind === 'local' && !selfTest) await ensureBuildDeps({ host, agent, worktree: buildFrom });
  // The v1 build is a plain tauri build too, from a worktree the harness never prepares: without
  // these deps its beforeBuildCommand dies with 'error: Script not found "tsc"' and Q08b blocks
  // on ARTIFACT_MISSING (run surv-linux-om5: BUILD_FAILED v1bump exit=1, bun run build exit 127).
  if (opts.v1Worktree) await ensureBuildDeps({ host, agent, worktree: opts.v1Worktree });
  const plan = buildPlan({ host, runDir, worktree: buildFrom, v1Worktree: opts.v1Worktree, baselineWorktree: opts.baselineWorktree });
  const productName = tauriQaConfig(runId, host.platform).productName;
  const artifacts = {};
  const keys = {};
  const savedClis = new Map();
  const version = (await agent.call('exec', { command: 'git', args: ['-C', buildFrom, 'show', 'HEAD:src-tauri/Cargo.toml'] })).stdout.match(/^version = "([^"]+)"/m)?.[1];
  for (const name of ['A', 'B', 'C', 'bump', 'v1bump', 'baseline']) {
    const step = plan[name];
    if (!step) continue;
    assertQaBuild(step);
    if (name === 'baseline') await prepareBaselineDist({ host, agent, worktree: step.cwd });
    const built = await runBuildStep({ host, agent, name, step, runDir, localEvidence });
    summary.builds = { ...(summary.builds ?? {}), [name]: { status: built.status, signal: built.signal, timedOut: built.timedOut, error: built.error, bytes: built.bytes, log: built.localLog, statusFile: built.localStatus, fetchErrors: built.fetchErrors } };
    writeSummary();
    if (!built.ok) throw new GuardError('BUILD_FAILED', buildFailureDetail(name, built));
    if (name === 'baseline') {
      artifacts.baseline = { name, daemonExecutable: joinFor(host.platform, step.env.CARGO_TARGET_DIR, 'debug', host.platform === 'windows' ? 'ferryx.exe' : 'ferryx') };
      continue;
    }
    // Each build overwrites the same bundle path: move it to a per-artifact dir under the run dir.
    const fresh = artifactPaths({ platform: host.platform, targetDir: host.cargoTarget, productName, name });
    // A clean Tauri target is not a receipt for the standalone headless CLI. Build it
    // once per source checkout and copy the immutable result into each reusable variant.
    if (opts.buildOnly) {
      if (!savedClis.has(step.cwd)) {
        const cliTarget = path.join(host.cargoTarget, 'headless', name);
        const cliStep = { cwd: step.cwd, command: 'cargo', args: ['build', '--manifest-path', 'src-tauri/Cargo.toml', '--no-default-features', '--bin', 'ferryx-cli'], env: { ...step.env, CARGO_TARGET_DIR: cliTarget } };
        assertQaBuild(cliStep);
        const cli = await runBuildStep({ host, agent, name: `cli-${name}`, step: cliStep, runDir, localEvidence });
        if (!cli.ok) throw new GuardError('BUILD_FAILED', buildFailureDetail(`cli-${name}`, cli));
        savedClis.set(step.cwd, path.join(cliTarget, 'debug', path.basename(fresh.cliExecutable)));
      }
      fresh.cliExecutable = savedClis.get(step.cwd);
    }
    const destRoot = joinFor(host.platform, runDir, 'artifacts', name);
    await agent.call('mkdir', { dir: destRoot });
    // Host paths are parsed with the host's path flavour: posix basename/dirname do not split C:\ paths.
    const hostPath = host.platform === 'windows' ? path.win32 : path.posix;
    const src = fresh.appPath ?? hostPath.dirname(fresh.guiExecutable);
    const copy = async (command) => {
      const r = await agent.call('exec', command);
      if (r.status !== 0) throw new GuardError('ARTIFACT_COPY_FAILED', `${name}: ${r.stderr}`);
    };
    if (host.platform === 'mac') {
      await copy({ command: 'ditto', args: [src, joinFor(host.platform, destRoot, path.basename(src))] });
      await copy({ command: 'cp', args: [fresh.cliExecutable, destRoot] });
    }
    else await copy(host.platform === 'windows'
      ? windowsArtifactCopyCommand(fresh.guiExecutable, fresh.cliExecutable, destRoot)
      : { command: 'cp', args: [fresh.guiExecutable, fresh.cliExecutable, destRoot] });
    if (host.platform !== 'mac') await copy(helperAssetsCopyCommand(host.platform, step.cwd, destRoot));
    const art = host.platform === 'mac'
      ? { name, appPath: joinFor(host.platform, destRoot, path.basename(src)), guiExecutable: macGuiExecutable(joinFor(host.platform, destRoot, path.basename(src))), cliExecutable: joinFor(host.platform, destRoot, path.basename(fresh.cliExecutable)) }
      : { name, appPath: null, guiExecutable: joinFor(host.platform, destRoot, hostPath.basename(fresh.guiExecutable)), cliExecutable: joinFor(host.platform, destRoot, hostPath.basename(fresh.cliExecutable)) };
    if (host.platform === 'mac') {
      // todo 13: each QA artifact carries its own signed helper and a re-sealed outer signature.
      // mac artifacts live on this Mac: assemble + ad-hoc re-seal in-process (scripts/build-notarized-local.mjs order).
      const helper = signMacQaBundle({ appPath: art.appPath, entitlements: joinFor(host.platform, destRoot, 'outer-entitlements.plist'), workspaceDir: destRoot });
      writeFileSync(path.join(localEvidence, `helper-${name}.log`), `${JSON.stringify(helper, null, 2)}\n`);
      for (const target of [art.appPath, joinFor(host.platform, art.appPath, 'Contents', 'Helpers', 'Ferryx Daemon.app')]) {
        const v = await run('codesign', ['--verify', '--deep', '--strict', '--verbose=2', target]);
        writeFileSync(path.join(localEvidence, `codesign-${name}-${path.basename(target)}.log`), `exit ${v.status}\n${v.stderr}`);
        if (v.status !== 0) throw new GuardError('CODESIGN_FAILED', target);
      }
      art.daemonSource = joinFor(host.platform, art.appPath, 'Contents', 'Helpers', 'Ferryx Daemon.app', 'Contents', 'MacOS', 'ferryx');
    } else {
      art.daemonSource = art.guiExecutable;
    }
    if (opts.buildOnly && host.platform === 'linux') {
      await stageLinuxQaLibraries({ executable: art.guiExecutable, worktree: step.cwd, required: name !== 'v1bump' });
    }
    art.sha256 = await agent.call('sha256', { file: art.daemonSource });
    keys[name] = generationKey(version, art.sha256);
    artifacts[name] = art;
  }
  assertDistinctKeys({ A: keys.A, B: keys.B, C: keys.C });
  return { artifacts, keys };
}

async function buildArtifactSet({ opts, host, identity, directory, log, repo }) {
  await claimFreshDirectories([directory]);
  const { runId } = identity;
  const localEvidence = path.join(directory, 'receipts');
  mkdirSync(localEvidence, { mode: 0o700 });
  const summary = { mode: 'build-only', identity, guiLaunched: false, complete: false };
  const writeSummary = () => writeFileSync(path.join(localEvidence, 'build.json'), `${JSON.stringify(summary, null, 2)}\n`);
  writeSummary();
  const agent = await startAgent(host, { agentPath: path.join(HERE, 'lib', 'agent.mjs'), runId, runDir: directory }, { log });
  // The shared debug target can be overwritten between Cargo's exit and the copy. All variants
  // of this set share a private cache, which is not part of the sealed or transferred output.
  const cargoTarget = path.join(directory, 'build-target');
  try {
    await agent.call('writeFile', { file: path.join(directory, 'tauri.qa.json'), content: JSON.stringify(tauriQaConfig(runId, host.platform)) });
    const { artifacts } = await buildVariants({ opts, host: { ...host, cargoTarget }, agent, worktree: repo, runId, runDir: directory, localEvidence, live: {}, summary, writeSummary });
    if (artifacts.baseline) {
      const baseline = path.join(directory, 'artifacts', 'baseline');
      mkdirSync(baseline, { mode: 0o700 });
      const executable = path.join(baseline, path.basename(artifacts.baseline.daemonExecutable));
      await copyFile(artifacts.baseline.daemonExecutable, executable);
      if (host.platform === 'linux') await stageLinuxQaLibraries({ executable, worktree: opts.baselineWorktree, required: false });
    }
    const after = await artifactIdentity({ ...opts, repo, runId });
    if (JSON.stringify(after) !== JSON.stringify(identity)) throw new GuardError('QA_ARTIFACT_REVISION', 'source checkout changed during build');
    const sealed = await sealArtifactSet({ identity, directory });
    summary.manifestSha256 = sealed.sha256;
    summary.complete = true;
    writeSummary();
    log({ mode: summary.mode, directory, runId, manifestSha256: sealed.sha256 });
    return 0;
  } finally {
    // No GUI, job manager, device connection, or scenario teardown on a builder.
    await agent.stop();
    await rm(cargoTarget, { recursive: true, force: true });
    if (identity.baselineHead) await rm(`${cargoTarget}-baseline`, { recursive: true, force: true });
  }
}

// Used only before the first scenario, after this attempt exclusively claimed every run root.
// A foreign entry arriving during verification must keep its directory, not be deleted with it.
async function discardStagedRun(runDirs) {
  await rm(path.join(runDirs[0], 'artifacts'), { recursive: true, force: true });
  for (const dir of runDirs) await rmdir(dir);
}

async function main() {
  const opts = parseArgs(process.argv.slice(2));
  const productRoot = resolveProductRoot({ defaultRoot: REPO, overrideRoot: process.env.FERRYX_QA_REUSE_PRODUCT_ROOT, opts });
  const host = hostFor(opts.platform);
  const runId = opts.runId ?? makeRunId();
  const log = (o) => console.log(JSON.stringify({ t: new Date().toISOString(), ...o }));
  const selected = opts.selfCheck || opts.buildOnly ? [] : selectScenarios({ all: opts.all, only: opts.only }, host.platform);
  assertRunnersComplete(RUNNERS, selected);
  // Sockets stay under runRoot (short path); bulk storage goes under storageRoot when the host sets one.
  const runtimeRunDir = joinFor(host.platform, host.runRoot, runId);
  const runDir = host.storageRoot ? joinFor(host.platform, host.storageRoot, runId) : runtimeRunDir;
  const runDirs = [...new Set([runDir, runtimeRunDir])];
  const layout = isolationLayout(runDir, host.platform, runDir === runtimeRunDir ? {} : { runtimeDir: joinFor(host.platform, runtimeRunDir, 'run') });
  // Evidence always lands on this Mac: <evidenceRoot>/q12-<platform>/<runId>.
  const localEvidence = path.resolve(opts.evidenceDir ?? path.join(CONTROLLER_EVIDENCE_ROOT, `q12-${host.platform}`, runId));
  let identity, artifactSource;
  if (opts.buildOnly || opts.reuseArtifacts) {
    requireNativeArtifactHost(host);
    const protectedPaths = [...new Set([REPO, productRoot])].concat([opts.v1Worktree, opts.baselineWorktree, host.cargoTarget, `${host.cargoTarget}-baseline`, host.runRoot, host.storageRoot, path.join(os.homedir(), '.ferryx'),
      ...forbiddenRoots({ platform: host.platform, home: os.homedir(), uid: process.getuid?.() ?? null, localAppData: process.env.LOCALAPPDATA })]);
    artifactSource = path.resolve(opts.buildOnly ?? opts.reuseArtifacts);
    separateArtifactPaths(artifactSource, protectedPaths, host.platform);
    identity = await artifactIdentity({ ...opts, repo: productRoot, runId });
    if (opts.buildOnly) return buildArtifactSet({ opts, host, identity, directory: artifactSource, log, repo: productRoot });
    separateArtifactPaths(localEvidence, [artifactSource, ...protectedPaths], host.platform);
    if ((selected.includes('Q08b') && !identity.v1Head) || (selected.includes('Q13') && !identity.baselineHead)) {
      throw new GuardError('QA_ARTIFACT_OPTIONS', 'Q08b needs --v1-rev; Q13 needs --baseline-rev');
    }
    // A new evidence directory per attempt: retain the preceding run's raw summary even on refusal.
    await claimFreshDirectories([localEvidence]);
  } else {
    mkdirSync(localEvidence, { recursive: true });
  }
  const summary = newSummary({ runId, platform: host.platform, host: host.name });
  const summaryPath = path.join(localEvidence, 'summary.json');
  const writeSummary = () => writeFileSync(summaryPath, `${JSON.stringify(summary, null, 2)}\n`);

  summary.revisions.head = identity?.head ?? (await run('git', ['-C', productRoot, 'rev-parse', 'HEAD'])).stdout.trim();
  summary.commit = summary.revisions.head;
  summary.revisions.tree = identity?.tree ?? (await run('git', ['-C', productRoot, 'rev-parse', 'HEAD^{tree}'])).stdout.trim();
  summary.revisions.dirty = identity ? [] : (await run('git', ['-C', productRoot, 'status', '--porcelain', '--untracked-files=no'])).stdout.trim().split('\n').filter(Boolean);
  summary.hooks = probeHooks(productRoot, host.platform);
  writeSummary();

  if (host.platform === 'mac') {
    let account;
    try { account = os.userInfo(); } catch { account = null; }
    const verdict = process.platform === 'darwin' && host.transport.kind === 'local'
      ? macHubIsolationVerdict({ account, runnerHome: os.homedir(), dedicatedAccount: process.env.FERRYX_QA_MAC_ACCOUNT })
      : { blocked: true, reason: 'not-local-darwin' };
    summary.macHubIsolation = { ...verdict, hostname: os.hostname(), account: account?.username ?? null, accountHome: account?.homedir ?? null };
    if (!opts.selfCheck && verdict.blocked) {
      block(summary.scenarios.find((s) => s.id === 'Q00'), 'MAC_QA_JOB_HUB_NOT_ISOLATED', summary.macHubIsolation);
      for (const row of summary.scenarios) {
        if (row.id !== 'Q00' && row.applicable && selected.includes(row.id)) block(row, 'Q00_PRECONDITION', 'Q00 is BLOCKED');
      }
      summary.exitCode = computeExitCode(summary, selected);
      summary.finishedAt = new Date().toISOString();
      writeSummary();
      log({ blocked: verdict.reason, summary: summaryPath, exitCode: summary.exitCode });
      return summary.exitCode;
    }
  }

  let staged;
  if (opts.reuseArtifacts) {
    summary.artifactReuse = { manifestSha256: opts.manifestSha256, verified: false, identity };
    const scratch = opts.selfCheck ? await mkdtemp(path.join(localEvidence, 'verify-')) : null;
    let claimed = false;
    try {
      if (!scratch) { await claimFreshDirectories(runDirs); claimed = true; }
      staged = await stageArtifactSet({ directory: artifactSource, sha256: opts.manifestSha256, identity, destination: path.join(scratch ?? runDir, 'artifacts') });
      summary.artifactReuse.verified = true;
      summary.revisions.handoverV1Rev = identity.v1Head;
      summary.revisions.baselineRev = identity.baselineHead;
      if (opts.selfCheck) {
        summary.selfCheck = { artifactVerificationOnly: true };
        summary.finishedAt = new Date().toISOString();
        summary.exitCode = 0;
      }
      writeSummary();
    } catch (error) {
      summary.error = String(error?.message ?? error);
      summary.exitCode = 2;
      summary.finishedAt = new Date().toISOString();
      writeSummary();
      if (claimed) await discardStagedRun(runDirs);
      throw error;
    } finally {
      if (scratch) await rm(scratch, { recursive: true, force: true });
    }
    if (opts.selfCheck) { log({ summary: summaryPath, verified: true, scenariosRun: 0 }); return 0; }
  }

  const agentPath = joinFor(host.platform, host.transport.kind === 'local' ? HERE : '', 'lib', 'agent.mjs');
  const remoteHarness = host.transport.kind === 'local' ? HERE : joinFor(host.platform, worktreePaths(host, opts.worktreeSlug).worktree, 'scripts', 'qa', 'daemon-lifetime');
  let agent, uid, forbidden, env, prodSnapshot, jobs;
  try {
    agent = await startAgent(host, { agentPath: host.transport.kind === 'local' ? agentPath : joinFor(host.platform, remoteHarness, 'lib', 'agent.mjs'), runId, runDir, allowRoots: staged ? runDirs.slice(1) : [...runDirs.slice(1), host.cargoTarget, `${host.cargoTarget}-baseline`] }, { log });
    uid = host.platform === 'windows' ? null : Number((await agent.call('exec', { command: 'id', args: ['-u'] })).stdout.trim());
    const home = host.transport.kind === 'local' ? os.homedir() : (await agent.call('exec', host.platform === 'windows' ? { command: 'powershell.exe', args: ['-NoProfile', '-Command', '$env:USERPROFILE'] } : { command: 'sh', args: ['-c', 'printf %s "$HOME"'] })).stdout.trim();
    forbidden = forbiddenRoots({ platform: host.platform, home, uid });
    env = isolationEnv({ runId, layout, platform: host.platform });
    // adoption todo 15: the selected fault reaches the GUI and, through the QA job's forwarded env
    // (launchd.rs QA_JOB_BARRIER_ENV, supervisor_linux.rs QA_BARRIER_KEYS), every QA daemon.
    if (opts.fault) {
      env[QA_FAULT_ENV] = opts.fault;
      summary.fault = { env: QA_FAULT_ENV, value: opts.fault, expect: `${QA_FAULTS[opts.fault]} FAIL` };
    }
    assertIsolatedEnv(env, { runId, forbidden, platform: host.platform });

    // Release daemon owner record: recorded, compared at the end, never touched. readFile returns
    // null only for an absent file; an unreadable one throws instead of passing for absent.
    const localAppData = host.platform === 'windows' ? (await agent.call('exec', { command: 'powershell.exe', args: ['-NoProfile', '-Command', "if ($env:LOCALAPPDATA) { $env:LOCALAPPDATA } elseif ($env:TEMP) { $env:TEMP } else { 'C:\\ProgramData' }"] })).stdout.trim() : null;
    summary.releaseDaemon.path = releaseOwnerFile(host.platform, { uid, localAppData });
    prodSnapshot = () => agent.call('readFile', { file: summary.releaseDaemon.path });
    summary.releaseDaemon.before = await prodSnapshot();
    jobs = createJobs({ host, agent, runId, layout, uid });
    if (staged) await assertIdleArtifactRun({ jobs, agent, runDirs, platform: host.platform, runId });
  } catch (error) {
    summary.error = String(error?.message ?? error);
    summary.exitCode = 2;
    summary.finishedAt = new Date().toISOString();
    writeSummary();
    try { await agent?.stop(); } finally {
      if (staged) await discardStagedRun(runDirs);
    }
    throw error;
  }

  if (opts.selfCheck) {
    summary.selfCheck = { env, forbidden, layout, supervisor: qaSupervisorName(runId), hooks: summary.hooks };
    summary.exitCode = 0;
    summary.finishedAt = new Date().toISOString();
    writeSummary();
    await agent.stop();
    log({ selfCheck: summaryPath });
    return 0;
  }

  // Everything from here on can leave QA processes, jobs or dirs behind, so every exit path - a
  // build or setup failure before any scenario included - runs the same teardown below. The
  // original error is kept in summary.error and rethrown after teardown (exit 2), never masked.
  const qaRoots = staged ? runDirs : [...runDirs, host.cargoTarget, `${host.cargoTarget}-baseline`];
  const live = { selfTest: null, mahord: null, createdWorktree: null };
  const work = async () => {
    for (const dir of Object.values(layout)) await agent.call('mkdir', { dir, mode: 0o700 });
    await agent.call('writeFile', { file: joinFor(host.platform, runDir, 'tauri.qa.json'), content: JSON.stringify(tauriQaConfig(runId, host.platform), null, 2) });
    const worktree = host.transport.kind === 'local' ? productRoot : worktreePaths(host, opts.worktreeSlug).worktree;
    const remoteGit = async (dir) => ({ dir, head: (await agent.call('exec', { command: 'git', args: ['-C', dir, 'rev-parse', 'HEAD'] })).stdout.trim(), dirty: (await agent.call('exec', { command: 'git', args: ['-C', dir, 'status', '--porcelain', '--untracked-files=no'] })).stdout.trim().split('\n').filter(Boolean) });
    summary.revisions.buildTree = await remoteGit(worktree);
    if (opts.v1Worktree) summary.revisions.handoverV1Rev = await remoteGit(opts.v1Worktree);
    if (opts.baselineWorktree) summary.revisions.baselineRev = await remoteGit(opts.baselineWorktree);
    writeSummary();
    const { artifacts, keys } = staged ?? await buildVariants({ opts, host, agent, worktree, runId, runDir, localEvidence, live, summary, writeSummary });
    summary.artifacts = Object.fromEntries(Object.entries(artifacts).map(([k, v]) => [k, { ...v, key: keys[k] ?? null }]));
    writeSummary();

    const allowedRoots = staged ? [runDir] : [runDir, host.cargoTarget, `${host.cargoTarget}-baseline`];
    for (const art of Object.values(artifacts)) {
      for (const exe of [art.guiExecutable, art.daemonExecutable].filter(Boolean)) assertQaExecutable(exe, { allowedRoots, forbidden, platform: host.platform });
    }
    const mahord = live.mahord = host.gui.kind === 'mahord'
      ? await connectMahord(host.gui, { log })
      : (host.gui.kind === 'mac-local' ? createMacLocalInput({ exec: run }) : null);
    const gui = createGuiDriver({ host, agent, runId, layout, allowedRoots, forbidden, mahord, guiEnv: { ...(host.guiEnv ?? {}), ...env } });
    if (host.platform === 'windows') {
      // Before any QA executable can listen: no firewall prompt may steal the desktop's input.
      const stagedDaemons = Object.values(keys).map((key) => joinFor(host.platform, layout.data, 'daemon-runtime', key, 'ferryx-daemon.exe'));
      const programs = [...Object.values(artifacts).flatMap((a) => [a.guiExecutable, a.cliExecutable]).filter(Boolean), ...stagedDaemons];
      const quiet = await agent.call('exec', windowsFirewallQuietCommand(runId, programs));
      summary.firewall = { group: windowsFirewallGroup(runId), programs, status: quiet.status, stderr: quiet.stderr || null };
      if (quiet.status !== 0) throw new Error(`firewall rules for the QA executables were not created: ${quiet.stderr || quiet.stdout}`);
      writeSummary();
      const launcher = await import('node:fs').then((fs) => fs.readFileSync(path.join(HERE, 'fixtures', 'windows-gui-launcher.ps1'), 'utf8'));
      await agent.call('writeFile', { file: joinFor(host.platform, runDir, 'launcher.ps1'), content: launcher });
      // Preflight before the first Win+R: leftover explorer Run dialogs / error boxes would hold the
      // foreground (run-r6). The receipt is kept as run evidence; a failed sweep is recorded, never fatal.
      summary.dialogSweep = await gui.sweepExplorerDialogs();
      writeFileSync(path.join(localEvidence, 'dialog-sweep.json'), `${JSON.stringify(summary.dialogSweep, null, 2)}\n`);
      log({ dialogSweep: { selected: summary.dialogSweep.selected.length, kept: summary.dialogSweep.kept.length, error: summary.dialogSweep.error } });
    }
    const repoDir = joinFor(host.platform, runDir, 'repo');
    await agent.call('mkdir', { dir: repoDir });
    await agent.call('exec', { command: 'git', args: ['init', '-q', repoDir] });

    const ctx = {
      platform: host.platform, runId, host, agent, jobs, gui, mahord, layout, uid, artifacts, keys, hooks: summary.hooks,
      revisions: summary.revisions, isolationEnv: env, repoDir, workspaceId: 'qa-daemon-lifetime', workspaceRegistered: false,
      stagedRoot: joinFor(host.platform, layout.data, 'daemon-runtime'),
      qaRoots, guiExecutables: Object.values(artifacts).map((a) => a.guiExecutable).filter(Boolean),
      hostUser: host.transport.user ?? os.userInfo().username, sshPort: 20000 + (Number(runId.slice(-5, -1)) % 20000),
      evidenceDir: localEvidence.split(path.sep).join('/'), state: {}, carry: [], sshd: null,
      writeEvidence: async (file, content) => { mkdirSync(path.dirname(file), { recursive: true }); writeFileSync(file, content); },
      // The on-disk app at A's path is replaced by B's bytes (same version, different build); A's
      // original is kept under artifacts/pristine so Q07 can put A back (lib/replace.mjs).
      replaceAppOnDisk: createAppReplacer({ platform: host.platform, agent, pristineRoot: joinFor(host.platform, runDir, 'artifacts', 'pristine') }),
    };

    const ordered = summary.scenarios.filter((s) => selected.includes(s.id));
    for (const result of ordered) {
      if (!result.applicable) continue;
      if (result.id !== 'Q00' && applyQ00Gate(summary)) break;
      const missing = missingHooksFor(result.id, summary.hooks);
      if (missing.length) {
        block(result, 'HOOK_MISSING', missing.map((m) => `${m.id}: ${m.owner}`).join('; '));
        writeSummary();
        continue;
      }
      result.startedAt = new Date().toISOString();
      const t0 = Date.now();
      log({ scenario: result.id, title: scenarioById(result.id).title });
      const guisBefore = await recordedGuiPids(agent);
      try {
        await RUNNERS[result.id](ctx, result);
      } catch (error) {
        result.assertions.push({ name: 'scenario completed without an exception', ok: false, detail: String(error?.stack ?? error) });
        writeFileSync(path.join(localEvidence, `${result.id}-exception.log`), String(error?.stack ?? error));
        result.evidence.push(path.join(localEvidence, `${result.id}-exception.log`));
        await recoverAfterScenarioException(ctx, result, { writeFileSync, localEvidence });
      } finally {
        await endScenarioGuis(ctx, result, guisBefore, { writeFileSync, localEvidence }).catch((error) => {
          result.assertions.push({ name: 'scenario GUIs ended', ok: false, detail: String(error?.stack ?? error) });
        });
      }
      result.durationMs = Date.now() - t0;
      settle(result);
      writeSummary();
      if (result.id === 'Q00') applyQ00Gate(summary);
    }
    summary.carryover = ctx.carry;
  };

  await runWithTeardown({
    summary, work, writeSummary, log, stop: () => agent.stop(),
    teardown: () => teardownRun({ summary, agent, jobs, host, layout, runDirs, qaRoots, localEvidence, prodSnapshot, keepRunDir: opts.keepRunDir, extra: teardownExtras(live, summary) }),
  });
  summary.finishedAt = new Date().toISOString();
  summary.exitCode = computeExitCode(summary, selected);
  // The self-test inverts the verdict: a FAIL of Q04 against the reload build is the pass, as long
  // as teardown was clean and the release daemon untouched.
  if (live.selfTest && summary.teardown.leftovers.length === 0 && summary.releaseDaemon.unchanged) summary.exitCode = selfTestExitCode(summary);
  const problems = validateSummary(summary);
  if (problems.length) { summary.schemaProblems = problems; summary.exitCode = 2; }
  writeSummary();
  log({ summary: summaryPath, exitCode: summary.exitCode });
  return summary.exitCode;
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  main().then((code) => process.exit(code), (error) => {
    console.error(error?.stack ?? error);
    process.exit(2);
  });
}
