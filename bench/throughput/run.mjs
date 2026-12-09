#!/usr/bin/env node
// Throughput benchmark (acard review remediation todo 4): PTY output throughput, ferryx-cli
// latency and GUI cold start, against an isolated QA instance only. Run it with bun:
//
//   bun bench/throughput/run.mjs --platform macos --isolated-daemon --daemon-exe <debug ferryx>
//   bun bench/throughput/run.mjs --platform macos --gui-exe <QA bundle>/Contents/MacOS/ferryx
//
// Isolation is bench/footprint/run.mjs's: the daemon executable is staged into a private
// daemon-runtime/<version>-<sha8>/ dir, run with --daemon under private FERRYX_DATA_DIR /
// RUNTIME_DIR / SESSION_DIR, and its handshake pid must be the process this script launched.
// Nothing outside the run's own temp dirs is read or written and no user daemon is contacted.
//
//   PTY throughput  one session prints a start marker, runs `head -c <payload> /dev/zero | tr '\0' 'a'`
//                   (PowerShell on Windows, through footprint's sessionLine switch) and prints a
//                   done marker. A companion client process (this script with --companion)
//                   attached to the session counts only payload bytes (0x61) between the two
//                   markers on its data connection; a run must count exactly the payload, and a
//                   ring overrun (replayGap) is counted and rejects the run. MiB/s is of the
//                   payload. Median, p95 (fast tail), p5 and min (slow tail) of --runs.
//   CLI latency     `ferryx-cli api list` (process start only: it prints a static catalog and never
//                   contacts the daemon) and `ferryx-cli agents list --json` (one round trip to the
//                   isolated daemon), --cli-runs times each after one untimed warm-up call. p50/p95.
//   GUI cold start  --gui-exe only: spawn to the GUI's first presented terminal frame, which it
//                   reports as FERRYX_BENCH_FIRST_FRAME on stderr when FERRYX_BENCH_MARKERS=1
//                   (src-tauri/src/native_terminal/surface_host.rs). Each launch gets fresh
//                   isolated data dirs, seeded with a saved window session (session_state.json in
//                   FERRYX_SESSION_DIR) holding one terminal tab in the launch repo, so the app
//                   restores that tab and starts its shell on launch, as it does for a user who
//                   quit with a terminal open. In --gui-exe mode the daemon and CLI default to the
//                   GUI's own executable and its sibling ferryx-cli; --daemon-exe overrides that, so
//                   PTY/CLI and cold start can measure different builds in one run.
//
// Provenance: every executable records { source, version, buildProfile, commit, tree, label }.
// Nothing is inferred from this checkout's HEAD: a binary does not say which commit or tree state
// it was built from, so commit is 'unknown' and tree 'unknown' unless the caller states them
// (--commit/--dirty/--clean for the daemon and CLI, --gui-commit/--gui-dirty/--gui-clean for the
// GUI). source is 'installed-app' for an app bundle outside a cargo target dir (its Info.plist
// version) and 'cargo-target' otherwise. The top-level version/commit/buildProfile/tree are the
// daemon's and describe the PTY and CLI numbers; pty.build, cli[].build and coldStart.build carry
// the label of the build each section measured.
//
// Isolation: HOME (and USERPROFILE/APPDATA/LOCALAPPDATA/XDG_*) point at <root>/home, which holds
// an empty shell rc; FERRYX_KEEPER_DIR and FERRYX_PTY_KEEPER_PLIST_PATH point into the run root;
// every inherited FERRYX_/RORCA_/ORCA_ variable and every other variable naming a path under the
// real home is dropped (PATH keeps only its entries outside it). So the keeper root, launchd
// plists and logs, app data and shell rc files of the user are never resolved.
//
// throughput.json (schema ferryx-throughput/v1): { schema, version, commit, platform, date,
// pty: { payloadBytes, runs, medianMiBps, p95MiBps }, cli: [{ argv, runs, p50Ms, p95Ms }],
// coldStart: { runs, medianMs } | null }. coldStart is null only in --isolated-daemon mode; no
// other field may be null.

import { spawn, spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { copyFileSync, existsSync, mkdirSync, readFileSync, readdirSync, realpathSync, rmSync, statSync, writeFileSync } from 'node:fs';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import readline from 'node:readline';
import { fileURLToPath } from 'node:url';

import {
  PLATFORMS, FootprintError, appVersion, assertNoNulls, call, connectWhenReady, hostPlatform,
  isolatedLayout, isolationEnv, killChild, qaPlatform, sessionLine, stageDaemon, waitLine, watchChild,
} from '../footprint/run.mjs';
import { median, percentile } from '../terminal/workloads.ts';
import { data as D, generationKey, DsrResponder, DSR_REPLY, encodeLine, endpoints } from '../../scripts/qa/daemon-lifetime/lib/wire.mjs';
import { withDeadline } from '../../scripts/qa/daemon-lifetime/lib/proc.mjs';

export const THROUGHPUT_SCHEMA = 'ferryx-throughput/v1';
export const DEFAULT_PAYLOAD_BYTES = 256 * 1024 * 1024;
export const DEFAULT_RUNS = 5;
export const DEFAULT_CLI_RUNS = 20;
export const FIRST_FRAME_MARKER = 'FERRYX_BENCH_FIRST_FRAME';
/** Known history the measured session holds before the CLI is timed. */
export const SEED_HISTORY_BYTES = 4096;
/** ferryx-cli invocations timed against the isolated daemon (argv after the executable). */
export const CLI_COMMANDS = Object.freeze([
  Object.freeze(['api', 'list']),
  Object.freeze(['agents', 'list', '--json']),
]);

export const BUILD_PROFILES = Object.freeze(['debug', 'release']);
export const TREE_STATES = Object.freeze(['clean', 'dirty', 'unknown']);
/** What each timed CLI call measures, recorded next to its numbers. */
export const CLI_MEASURES = Object.freeze({
  'api list': 'process start only: prints a static catalog (api_catalog.rs) and never contacts the daemon',
  'agents list --json': 'process start plus one request/response round trip to the isolated daemon',
});
const COMMIT_RE = /^(unknown|[0-9a-f]{7,40})$/;

/** Cargo puts binaries (and tauri bundles) under target/<profile>/; anything else needs the flag. */
export function detectBuildProfile(exe) {
  const parts = path.resolve(String(exe)).split(/[\\/]/);
  return BUILD_PROFILES.find((p) => parts.includes(p)) ?? null;
}

export function sha256File(file) {
  return createHash('sha256').update(readFileSync(file)).digest('hex');
}

/** The app bundle's Info.plist next to Contents/MacOS/<exe>, or null for an unbundled binary. */
export function bundleInfoPlist(exe) {
  const macos = path.dirname(path.resolve(String(exe)));
  if (path.basename(macos) !== 'MacOS' || path.basename(path.dirname(macos)) !== 'Contents') return null;
  return path.join(path.dirname(macos), 'Info.plist');
}

/** CFBundleShortVersionString of an XML Info.plist (what tauri writes), or null. */
export function plistVersion(xml) {
  const m = /<key>CFBundleShortVersionString<\/key>\s*<string>([^<]+)<\/string>/.exec(String(xml));
  return m ? m[1].trim() : null;
}

/** Human label of a provenance record, e.g. "cargo-target 2026.1208.1 debug, dirty tree, commit unknown". */
export function buildLabel({ source, version, buildProfile, tree, commit }) {
  const treeText = tree === 'dirty' ? 'dirty tree' : tree === 'clean' ? 'clean tree' : 'tree state unknown';
  return `${source} ${version} ${buildProfile}, ${treeText}, commit ${commit}`;
}

/**
 * Provenance of one executable. Nothing is read from this checkout's git state: a binary carries
 * no commit, so commit and tree are what the caller states, else 'unknown'. Version is the bundle's
 * Info.plist version when there is one, else tauri.conf.json's (a cargo build of this checkout).
 */
export function exeProvenance(exe, { buildProfile = null, commit = null, tree = null } = {}, deps = {}) {
  const { readPlist = (f) => (existsSync(f) ? readFileSync(f, 'utf8') : null), branchVersion = appVersion } = deps;
  const cargoProfile = detectBuildProfile(exe);
  const plist = bundleInfoPlist(exe);
  const bundled = plist ? plistVersion(readPlist(plist)) : null;
  const source = cargoProfile === null && bundled ? 'installed-app' : 'cargo-target';
  const record = {
    source,
    version: bundled ?? branchVersion(),
    buildProfile: buildProfile ?? cargoProfile,
    commit: commit ?? 'unknown',
    tree: tree ?? 'unknown',
  };
  return { ...record, label: buildLabel(record) };
}

const FFMPEG_STEMS = ['avcodec', 'avformat', 'avutil', 'avdevice', 'avfilter', 'swscale', 'swresample', 'postproc'];

/** Mirrors runtime_stage.rs is_ffmpeg_library. */
export function isFfmpegLibrary(name, platform) {
  if (platform === 'windows') {
    const lower = name.toLowerCase();
    return lower.endsWith('.dll') && FFMPEG_STEMS.some((stem) => lower.startsWith(`${stem}-`) || lower === `${stem}.dll`);
  }
  const lib = platform === 'macos' ? name.endsWith('.dylib') : name.includes('.so');
  return lib && FFMPEG_STEMS.some((stem) => name.startsWith(`lib${stem}.`));
}

/** Mirrors runtime_stage.rs ffmpeg_source_candidates: where an install keeps its FFmpeg libs. */
export function ffmpegSourceCandidates(exe, platform) {
  const dir = path.dirname(path.resolve(String(exe)));
  if (platform === 'macos') return [path.join(dir, '../Frameworks'), path.join(dir, '../../../../Frameworks'), path.join(dir, '../../../ffmpeg')];
  if (platform === 'linux') return [path.join(dir, '../lib/Ferryx/ffmpeg'), path.join(dir, 'ffmpeg')];
  return [dir];
}

/**
 * Copies the source install's FFmpeg libraries into `dest` the way runtime_stage.rs does (the
 * generation's `ffmpeg/` dir, which the staged binary's rpath names; Windows: beside the exe). A
 * bundled release links them through `@rpath` and cannot start without them; a cargo build that
 * links the SDK by absolute path has none to copy. Returns the copied file names.
 */
export function stageFfmpeg(sourceExe, dest, platform) {
  const source = ffmpegSourceCandidates(sourceExe, platform).find((dir) => {
    try { return readdirSync(dir).some((n) => isFfmpegLibrary(n, platform)); } catch { return false; }
  });
  if (!source) return [];
  mkdirSync(dest, { recursive: true });
  const names = readdirSync(source).filter((n) => isFfmpegLibrary(n, platform)).sort();
  for (const name of names) copyFileSync(path.join(source, name), path.join(dest, name));
  return names;
}

export const HELPER_BUNDLE_NAME = 'Ferryx Daemon.app';

/** The signed daemon helper a macOS release ships at Contents/Helpers, or null. */
export function macosHelperBundle(exe) {
  const plist = bundleInfoPlist(exe);
  if (!plist) return null;
  const bundle = path.join(path.dirname(plist), 'Helpers', HELPER_BUNDLE_NAME);
  return existsSync(path.join(bundle, 'Contents', 'MacOS', 'ferryx')) ? bundle : null;
}

/**
 * Stages the daemon into the run's data dir the way runtime_stage.rs does and returns the path to
 * launch with --daemon. A macOS release bundle is staged as a byte-for-byte `ditto` copy of its
 * signed helper bundle at daemon-runtime/<key>/Ferryx Daemon.app (a bare copy of the main
 * executable is killed at exec: its signature seals the bundle's Info.plist), with the FFmpeg
 * libraries at <key>/ffmpeg. Anything else goes through footprint's stageDaemon. The keeper
 * payload is never staged, so the isolated daemon starts no PTY keeper job.
 */
export function stageBenchDaemon(daemonExe, dataDir, version, platform, log = () => {}) {
  const helper = platform === 'macos' ? macosHelperBundle(daemonExe) : null;
  if (!helper) {
    const staged = stageDaemon(path.resolve(daemonExe), dataDir, version);
    const ffmpeg = stageFfmpeg(daemonExe, platform === 'windows' ? path.dirname(staged) : path.join(path.dirname(staged), 'ffmpeg'), platform);
    if (ffmpeg.length) log(`throughput: staged ${ffmpeg.length} FFmpeg libraries beside the daemon`);
    return staged;
  }
  const helperExe = path.join(helper, 'Contents', 'MacOS', 'ferryx');
  const generation = path.join(dataDir, 'daemon-runtime', generationKey(version, sha256File(helperExe)));
  const stagedBundle = path.join(generation, HELPER_BUNDLE_NAME);
  mkdirSync(generation, { recursive: true });
  const r = spawnSync('ditto', [helper, stagedBundle], { encoding: 'utf8' });
  if (r.status !== 0) throw new ThroughputError('THROUGHPUT_STAGE_FAILED', `ditto ${helper}: ${r.stderr}`);
  const verify = spawnSync('codesign', ['--verify', '--strict', stagedBundle], { encoding: 'utf8' });
  if (verify.status !== 0) throw new ThroughputError('THROUGHPUT_STAGE_FAILED', `staged helper fails codesign --verify --strict: ${verify.stderr.trim()}`);
  writeFileSync(path.join(generation, '.staged-at'), String(Date.now()));
  const ffmpeg = stageFfmpeg(daemonExe, path.join(generation, 'ffmpeg'), platform);
  log(`throughput: staged signed helper ${helper} -> ${stagedBundle} (${ffmpeg.length} FFmpeg libraries)`);
  return path.join(stagedBundle, 'Contents', 'MacOS', 'ferryx');
}

/** Typed failure: every code starts with THROUGHPUT_. */
export class ThroughputError extends Error {
  constructor(code, message) {
    super(`${code}: ${message}`);
    this.name = 'ThroughputError';
    this.code = code;
  }
}

const usage = (message) => new ThroughputError('THROUGHPUT_USAGE', message);

export function parseArgs(argv, { host = hostPlatform() } = {}) {
  const out = {
    platform: host, out: 'throughput.json', isolatedDaemon: false, daemonExe: null, cliExe: null, guiExe: null,
    payloadBytes: DEFAULT_PAYLOAD_BYTES, runs: DEFAULT_RUNS, cliRuns: DEFAULT_CLI_RUNS, commit: null, keep: false,
    runDeadlineMs: 300_000, companion: false, runtimeDir: null, buildProfile: null, tree: null,
    guiCommit: null, guiTree: null,
  };
  const value = (i, flag) => {
    if (i >= argv.length || String(argv[i]).startsWith('--')) throw usage(`${flag} needs a value`);
    return argv[i];
  };
  const positive = (raw, flag) => {
    const n = Number(raw);
    if (!Number.isInteger(n) || n < 1) throw usage(`${flag} must be a positive integer`);
    return n;
  };
  for (let i = 0; i < argv.length; i += 1) {
    const a = argv[i];
    if (a === '--platform') out.platform = value(++i, a);
    else if (a === '--out') out.out = value(++i, a);
    else if (a === '--isolated-daemon') out.isolatedDaemon = true;
    else if (a === '--daemon-exe') out.daemonExe = value(++i, a);
    else if (a === '--cli-exe') out.cliExe = value(++i, a);
    else if (a === '--gui-exe') out.guiExe = value(++i, a);
    else if (a === '--payload') out.payloadBytes = positive(value(++i, a), a);
    else if (a === '--runs') out.runs = positive(value(++i, a), a);
    else if (a === '--cli-runs') out.cliRuns = positive(value(++i, a), a);
    else if (a === '--run-deadline-ms') out.runDeadlineMs = positive(value(++i, a), a);
    else if (a === '--commit') out.commit = value(++i, a);
    else if (a === '--dirty' || a === '--clean') out.tree = a.slice(2);
    else if (a === '--gui-commit') out.guiCommit = value(++i, a);
    else if (a === '--gui-dirty' || a === '--gui-clean') out.guiTree = a.slice(6);
    else if (a === '--build-profile') out.buildProfile = value(++i, a);
    else if (a === '--keep') out.keep = true;
    else if (a === '--companion') out.companion = true;
    else if (a === '--runtime-dir') out.runtimeDir = value(++i, a);
    else throw usage(`unknown argument ${a}`);
  }
  if (!PLATFORMS.includes(out.platform)) throw usage(`--platform must be one of ${PLATFORMS.join('|')}`);
  if (out.companion) {
    if (!out.runtimeDir) throw usage('--companion needs --runtime-dir');
    return out;
  }
  if (out.isolatedDaemon === Boolean(out.guiExe)) throw usage('pick exactly one mode: --gui-exe <QA GUI> or --isolated-daemon --daemon-exe <exe>');
  if (out.isolatedDaemon && !out.daemonExe) throw usage('--isolated-daemon needs --daemon-exe');
  for (const [flag, c] of [['--commit', out.commit], ['--gui-commit', out.guiCommit]]) {
    if (c !== null && !COMMIT_RE.test(c)) throw usage(`${flag} must be a hex commit (7-40) or unknown`);
  }
  if (!out.guiExe && (out.guiCommit !== null || out.guiTree !== null)) throw usage('--gui-commit/--gui-dirty/--gui-clean need --gui-exe');
  if (out.platform !== host) throw usage(`--platform ${out.platform} must run on that host (this is ${host})`);
  // The GUI executable also serves --daemon; ferryx-cli ships next to it (and next to a debug build).
  out.daemonExe ??= out.guiExe;
  out.cliExe ??= path.join(path.dirname(out.daemonExe), out.platform === 'windows' ? 'ferryx-cli.exe' : 'ferryx-cli');
  if (out.buildProfile !== null && !BUILD_PROFILES.includes(out.buildProfile)) throw usage(`--build-profile must be one of ${BUILD_PROFILES.join('|')}`);
  out.buildProfile ??= detectBuildProfile(out.daemonExe);
  return out;
}

/** Every executable must exist as a file before anything is launched or written. */
export function assertExecutables(opts) {
  for (const [flag, exe] of [['--daemon-exe', opts.daemonExe], ['--cli-exe', opts.cliExe], ['--gui-exe', opts.guiExe]]) {
    if (exe === null) continue;
    let ok = false;
    try { ok = statSync(exe).isFile(); } catch { ok = false; }
    if (!ok) throw new ThroughputError('THROUGHPUT_EXE_MISSING', `${flag} ${exe} is not an executable file`);
  }
}

// ---- PTY payload and the done marker ----

/** Tokens never contain 'a' (0x61), so neither marker can add a byte to the payload count. */
const TOKEN_RE = /^[b-z0-9]+$/;
function checkToken(token) {
  if (!TOKEN_RE.test(String(token))) throw new ThroughputError('THROUGHPUT_INVALID', `token ${token} must match ${TOKEN_RE}`);
}

/** Printed right before the payload; counting starts after it. The echoed command never contains it. */
export function startMarker(token) {
  checkToken(token);
  return `FXB_${token}_GO`;
}

/** Printed right after the payload; counting stops at it. The echoed command never contains it. */
export function doneMarker(token) {
  checkToken(token);
  return `FXB_${token}_DONE`;
}

export const PAYLOAD_CHUNK = 65536;

/**
 * Line a session runs: the start marker, exactly payloadBytes of 'a', then the done marker, each
 * marker on its own line. The platform switch is footprint's sessionLine (loadCommand's).
 */
export function payloadCommand(platform, payloadBytes, token) {
  checkToken(token);
  return sessionLine(platform, (shell) => {
    if (shell === 'powershell') {
      const full = Math.floor(payloadBytes / PAYLOAD_CHUNK);
      const rest = payloadBytes % PAYLOAD_CHUNK;
      const parts = [`[Console]::Out.WriteLine(('FXB_{0}_GO' -f '${token}'))`];
      // `1..0` enumerates 1 and 0 in PowerShell, so the loop is emitted only for whole chunks.
      if (full > 0) parts.push(`$fxb = 'a' * ${PAYLOAD_CHUNK}; 1..${full} | ForEach-Object { [Console]::Out.Write($fxb) }`);
      if (rest > 0) parts.push(`[Console]::Out.Write('a' * ${rest})`);
      parts.push(`[Console]::Out.WriteLine(('FXB_{0}_DONE' -f '${token}'))`);
      return parts.join('; ');
    }
    // `head -c` takes a plain byte count on both GNU and BSD.
    return `printf 'FXB_%s_GO\\n' '${token}'; head -c ${payloadBytes} /dev/zero | tr '\\0' 'a'; printf 'FXB_%s_DONE\\n' '${token}'`;
  });
}

const PAYLOAD_BYTE = 0x61;
const ALL_A = Buffer.alloc(PAYLOAD_CHUNK * 4, PAYLOAD_BYTE);

/** Number of 0x61 bytes in buf[0, end). A chunk that is all payload is matched by one memcmp. */
export function countPayloadBytes(buf, end = buf.length) {
  let n = 0;
  for (let off = 0; off < end; off += ALL_A.length) {
    const len = Math.min(ALL_A.length, end - off);
    const part = buf.subarray(off, off + len);
    if (part.equals(ALL_A.subarray(0, len))) { n += len; continue; }
    for (let i = 0; i < len; i += 1) if (part[i] === PAYLOAD_BYTE) n += 1;
  }
  return n;
}

/**
 * Counts payload bytes (0x61 only) between startMarker(token) and doneMarker(token), searching the
 * Buffers themselves; markers split across chunks are found through a kept tail. Only 'a' bytes
 * count, so the echoed command line, prompts, a previous run's trailing output and any terminal
 * control sequences (ConPTY re-renders) neither inflate the count nor hide a loss.
 */
export function createPayloadCounter(token) {
  const go = Buffer.from(startMarker(token), 'latin1');
  const done = Buffer.from(doneMarker(token), 'latin1');
  let tail = Buffer.alloc(0);
  const state = { bytes: 0, started: false, found: false };
  const keepTail = (joined, needle) => Buffer.from(joined.subarray(Math.max(0, joined.length - (needle.length - 1))));
  state.feed = (chunk) => {
    if (state.found) return true;
    let buf = Buffer.isBuffer(chunk) ? chunk : Buffer.from(String(chunk), 'latin1');
    if (!state.started) {
      const joined = tail.length ? Buffer.concat([tail, buf]) : buf;
      const at = joined.indexOf(go);
      if (at < 0) { tail = keepTail(joined, go); return false; }
      state.started = true;
      tail = Buffer.alloc(0);
      buf = joined.subarray(at + go.length);
    }
    const joined = tail.length ? Buffer.concat([tail, buf]) : buf;
    const at = joined.indexOf(done);
    if (at >= 0) {
      // Tail bytes were counted with their chunk; the marker itself holds no 0x61.
      state.bytes += countPayloadBytes(buf, Math.max(0, at - tail.length));
      state.found = true;
      return true;
    }
    state.bytes += countPayloadBytes(buf);
    tail = keepTail(joined, done);
    return false;
  };
  return state;
}

// ---- statistics ----

export function calculateMiBps(bytes, ms) {
  if (!(ms > 0)) throw new ThroughputError('THROUGHPUT_INVALID', `elapsed ${ms}ms is not positive`);
  return bytes / (1024 * 1024) / (ms / 1000);
}

const round = (n, digits = 3) => Number(n.toFixed(digits));

/** Per-sample MiB/s as recorded: of the payload, from the rounded ms. */
const sampleMiBps = (payloadBytes, ms) => round(calculateMiBps(payloadBytes, round(ms)));

/** The pty summary fields, recomputed from per-sample MiB/s (the validator uses this too). */
export function ptyStats(mibps) {
  return {
    medianMiBps: round(median(mibps)),
    p95MiBps: round(percentile(mibps, 95)),
    p5MiBps: round(percentile(mibps, 5)),
    minMiBps: round(Math.min(...mibps)),
  };
}

/**
 * samples: [{ payloadBytes, receivedBytes, droppedChunks, ms }]; MiB/s is of the payload. median()
 * is the upper median for an even count; p5 is the slow tail, p95 the fast one.
 */
export function summarizePty(payloadBytes, samples, build = 'unlabelled') {
  const rows = samples.map((s) => ({ ...s, ms: round(s.ms), mibps: sampleMiBps(s.payloadBytes, s.ms) }));
  return { payloadBytes, runs: rows.length, ...ptyStats(rows.map((r) => r.mibps)), build, samples: rows };
}

export function latencyStats(samplesMs) {
  return { p50Ms: round(median(samplesMs)), p95Ms: round(percentile(samplesMs, 95)) };
}

export function summarizeLatency(argv, ms, build = 'unlabelled') {
  const samplesMs = ms.map((v) => round(v));
  return { argv: [...argv], measures: CLI_MEASURES[argv.join(' ')] ?? 'unlabelled', runs: samplesMs.length, ...latencyStats(samplesMs), build, samplesMs };
}

export function summarizeColdStart(ms, build = 'unlabelled') {
  const samplesMs = ms.map((v) => round(v));
  return { runs: samplesMs.length, medianMs: round(median(samplesMs)), build, samplesMs };
}

// ---- validation ----

const positiveNumber = (v) => typeof v === 'number' && Number.isFinite(v) && v > 0;
const positiveInt = (v) => Number.isInteger(v) && v > 0;
const invalid = (message) => new ThroughputError('THROUGHPUT_INVALID', message);

const close = (a, b) => typeof a === 'number' && Math.abs(a - b) <= 0.0015;

function checkProvenance(role, e) {
  if (typeof e !== 'object' || e === null) throw invalid(`executables.${role} must be an object`);
  if (typeof e.path !== 'string' || !e.path || !/^[0-9a-f]{64}$/.test(String(e.sha256))) throw invalid(`executables.${role} needs path and a sha256 hex digest`);
  if (!['installed-app', 'cargo-target'].includes(e.source)) throw invalid(`executables.${role}.source must be installed-app|cargo-target`);
  if (typeof e.version !== 'string' || !e.version) throw invalid(`executables.${role}.version must be a non-empty string`);
  if (!BUILD_PROFILES.includes(e.buildProfile)) throw invalid(`executables.${role}.buildProfile must be one of ${BUILD_PROFILES.join('|')}`);
  if (!COMMIT_RE.test(String(e.commit))) throw invalid(`executables.${role}.commit must be a hex commit or unknown`);
  if (!TREE_STATES.includes(e.tree)) throw invalid(`executables.${role}.tree must be one of ${TREE_STATES.join('|')}`);
  if (e.label !== buildLabel(e)) throw invalid(`executables.${role}.label must be "${buildLabel(e)}"`);
}

/**
 * Validates a throughput document against the contract: required fields and shapes, no null
 * except coldStart (null exactly when no GUI was measured), the two CLI commands each run the
 * requested count, and every summary recomputed from its samples.
 */
export function validateThroughput(doc) {
  if (doc === null || typeof doc !== 'object') throw invalid('document must be an object');
  const { coldStart, ...rest } = doc;
  if (!('coldStart' in doc)) throw invalid('coldStart is missing (null only in --isolated-daemon mode)');
  try {
    assertNoNulls(rest, 'throughput');
    if (coldStart !== null) assertNoNulls(coldStart, 'throughput.coldStart');
  } catch (error) {
    if (error instanceof FootprintError) throw new ThroughputError('THROUGHPUT_NULL_FIELD', error.message.replace(/^FOOTPRINT_NULL_FIELD: /, ''));
    throw error;
  }
  if (doc.schema !== THROUGHPUT_SCHEMA) throw invalid(`schema must be ${THROUGHPUT_SCHEMA}`);
  for (const key of ['version', 'commit', 'platform', 'date']) {
    if (typeof doc[key] !== 'string' || !doc[key]) throw invalid(`${key} must be a non-empty string`);
  }
  if (!PLATFORMS.includes(doc.platform)) throw invalid(`platform must be one of ${PLATFORMS.join('|')}`);
  if (Number.isNaN(Date.parse(doc.date))) throw invalid('date must be an ISO timestamp');
  const exes = doc.executables;
  if (typeof exes !== 'object' || !exes.daemon || !exes.cli) throw invalid('executables needs daemon and cli');
  for (const [role, e] of Object.entries(exes)) {
    if (!['daemon', 'cli', 'gui'].includes(role)) throw invalid(`unknown executables.${role}`);
    checkProvenance(role, e);
  }
  // The top level describes the daemon: the build the PTY and CLI numbers come from.
  for (const key of ['version', 'commit', 'buildProfile', 'tree']) {
    if (doc[key] !== exes.daemon[key]) throw invalid(`${key} must be the daemon's (${exes.daemon[key]})`);
  }
  if (coldStart === null && exes.gui) throw invalid('coldStart is null but executables.gui is present: a GUI run must report coldStart');
  if (coldStart !== null && !exes.gui) throw invalid('coldStart needs executables.gui');
  const req = doc.requested;
  if (typeof req !== 'object' || !positiveInt(req.payloadBytes) || !positiveInt(req.runs) || !positiveInt(req.cliRuns)) throw invalid('requested needs positive payloadBytes, runs and cliRuns');

  const { pty } = doc;
  if (typeof pty !== 'object' || pty.payloadBytes !== req.payloadBytes || pty.runs !== req.runs) {
    throw invalid(`pty must cover the requested ${req.runs} runs of ${req.payloadBytes} bytes: ${JSON.stringify({ payloadBytes: pty?.payloadBytes, runs: pty?.runs })}`);
  }
  if (pty.build !== exes.daemon.label) throw invalid('pty.build must be the daemon label');
  if (!Array.isArray(pty.samples) || pty.samples.length !== pty.runs) throw invalid('pty.samples must hold one entry per run');
  for (const [i, r] of pty.samples.entries()) {
    if (r.payloadBytes !== pty.payloadBytes || !positiveNumber(r.ms) || !Number.isInteger(r.receivedBytes) || !Number.isInteger(r.droppedChunks)) throw invalid(`pty run ${i} needs payloadBytes, receivedBytes, droppedChunks and ms`);
    if (!positiveNumber(r.mibps)) throw invalid(`pty run ${i}: mibps ${r.mibps} must be positive`);
    if (!close(r.mibps, sampleMiBps(r.payloadBytes, r.ms))) throw invalid(`pty run ${i}: mibps ${r.mibps} does not match ${r.payloadBytes} bytes in ${r.ms} ms`);
    // A lossy run measures nothing: the rate would be of bytes the client never got.
    if (r.droppedChunks > 0) throw new ThroughputError('THROUGHPUT_LOSSY', `pty run ${i}: ${r.droppedChunks} output chunks were dropped before delivery`);
    if (r.receivedBytes < r.payloadBytes) throw new ThroughputError('THROUGHPUT_LOSSY', `pty run ${i}: received ${r.receivedBytes} of ${r.payloadBytes} payload bytes`);
    if (r.receivedBytes > r.payloadBytes) throw invalid(`pty run ${i}: counted ${r.receivedBytes} payload bytes, more than the ${r.payloadBytes} written`);
  }
  const stats = ptyStats(pty.samples.map((r) => r.mibps));
  for (const [key, want] of Object.entries(stats)) {
    if (!positiveNumber(pty[key]) || !close(pty[key], want)) throw invalid(`pty.${key} ${pty[key]} does not match the samples (${want})`);
  }

  if (!positiveInt(doc.sessionCount)) throw invalid('sessionCount must be a positive integer');
  const wanted = CLI_COMMANDS.map((a) => a.join(' '));
  if (!Array.isArray(doc.cli) || doc.cli.length !== wanted.length) throw invalid(`cli must hold exactly ${wanted.join(', ')}`);
  for (const [i, c] of doc.cli.entries()) {
    const name = Array.isArray(c.argv) ? c.argv.join(' ') : '';
    if (name !== wanted[i]) throw invalid(`cli[${i}] must be ${wanted[i]}, got ${JSON.stringify(c.argv)}`);
    if (c.measures !== CLI_MEASURES[name]) throw invalid(`cli ${name}.measures must say what it measures`);
    if (c.build !== exes.cli.label) throw invalid(`cli ${name}.build must be the cli label`);
    if (c.runs !== req.cliRuns) throw invalid(`cli ${name} ran ${c.runs} times, requested ${req.cliRuns}`);
    if (!Array.isArray(c.samplesMs) || c.samplesMs.length !== c.runs || !c.samplesMs.every(positiveNumber)) throw invalid(`cli ${name}.samplesMs must hold ${c.runs} positive values`);
    const want = latencyStats(c.samplesMs);
    if (!close(c.p50Ms, want.p50Ms) || !close(c.p95Ms, want.p95Ms)) throw invalid(`cli ${name} p50/p95 ${c.p50Ms}/${c.p95Ms} do not match the samples (${want.p50Ms}/${want.p95Ms})`);
  }
  if (coldStart !== null) {
    if (typeof coldStart !== 'object' || coldStart.runs !== req.runs) throw invalid(`coldStart must cover the requested ${req.runs} launches: ${JSON.stringify(coldStart)}`);
    if (coldStart.build !== exes.gui.label) throw invalid('coldStart.build must be the gui label');
    if (!Array.isArray(coldStart.samplesMs) || coldStart.samplesMs.length !== coldStart.runs || !coldStart.samplesMs.every(positiveNumber)) throw invalid('coldStart.samplesMs must hold one positive value per launch');
    const want = round(median(coldStart.samplesMs));
    if (!positiveNumber(coldStart.medianMs) || !close(coldStart.medianMs, want)) throw invalid(`coldStart.medianMs ${coldStart.medianMs} does not match the samples (${want})`);
  }
  return doc;
}

// ---- runners ----

/** Cleanups for live isolated instances; SIGINT/SIGTERM run them exactly like `finally` does. */
const cleanups = new Set();
let signalled = false;
function onSignal(signal) {
  if (signalled) return;
  signalled = true;
  console.error(`THROUGHPUT_INTERRUPTED: ${signal}; removing isolated dirs and stopping the staged daemon`);
  Promise.allSettled([...cleanups].map((fn) => fn())).then(() => process.exit(signal === 'SIGINT' ? 130 : 143));
}

/** Registers cleanup for the duration of body; it runs once, from finally or from a signal. */
async function withCleanup(cleanup, body) {
  let ran = null;
  const once = () => (ran ??= cleanup());
  cleanups.add(once);
  try { return await body(); } finally { await once(); cleanups.delete(once); }
}

/** True when `p` is `home` or inside it (case-folded on Windows). */
function isUnder(p, home, platform) {
  if (!home) return false;
  const fold = (x) => (platform === 'windows' ? x.replace(/\\/g, '/').toLowerCase() : x).replace(/[\\/]+$/, '');
  const a = fold(String(p));
  const h = fold(String(home));
  return a === h || a.startsWith(`${h}/`);
}

/**
 * Isolation env for a run. Inherited FERRYX_/RORCA_/ORCA_ variables are dropped (run from a Ferryx
 * pane, the parent names the user's session and the user's app's agent-state port and token), and
 * so is every other variable whose value names the real home; PATH keeps only entries outside it.
 * HOME and the platform's home-derived roots then point at <root>/home, and the keeper root and
 * keeper plist into the run root, so nothing resolves to the user's ~/.ferryx/keeper,
 * ~/Library/LaunchAgents, ~/Library/Logs, app data or shell rc files. A legacy runtime dir is never
 * set, so nothing reaches /tmp/rorca-*.
 */
export function benchEnv(layout, platform, base = process.env, realHome = os.homedir()) {
  const clean = {};
  for (const [key, value] of Object.entries(base)) {
    if (/^(FERRYX|RORCA|ORCA)_/i.test(key)) continue;
    if (key === 'PATH' || key === 'Path') {
      clean[key] = String(value).split(path.delimiter).filter((p) => p && !isUnder(p, realHome, platform)).join(path.delimiter);
      continue;
    }
    if (realHome && String(value).includes(realHome)) continue;
    clean[key] = value;
  }
  const env = isolationEnv(layout, platform, clean);
  delete env.FERRYX_LEGACY_RUNTIME_DIR;
  delete env.FERRYX_FORWARDER_SOCKET;
  delete env.ZDOTDIR;
  const home = path.join(layout.root, 'home');
  Object.assign(env, {
    HOME: home,
    FERRYX_KEEPER_DIR: path.join(layout.root, 'keeper'),
    FERRYX_PTY_KEEPER_PLIST_PATH: path.join(layout.root, 'LaunchAgents', 'keeper.plist'),
    XDG_CONFIG_HOME: path.join(home, '.config'),
    XDG_DATA_HOME: path.join(home, '.local', 'share'),
    XDG_STATE_HOME: path.join(home, '.local', 'state'),
    XDG_CACHE_HOME: path.join(home, '.cache'),
  });
  if (platform === 'windows') {
    Object.assign(env, { USERPROFILE: home, APPDATA: path.join(home, 'AppData', 'Roaming'), LOCALAPPDATA: path.join(home, 'AppData', 'Local') });
  }
  return env;
}

/** Creates <root>/home with an empty rc per shell, so an interactive zsh/bash starts plainly (no newuser wizard). */
export function prepareBenchHome(env) {
  mkdirSync(env.HOME, { recursive: true });
  for (const rc of ['.zshrc', '.bashrc', '.bash_profile']) writeFileSync(path.join(env.HOME, rc), '');
}

function timedRun(exe, args, env, deadlineMs) {
  return withDeadline(new Promise((resolve, reject) => {
    const started = performance.now();
    const child = spawn(exe, args, { env, stdio: ['ignore', 'pipe', 'pipe'], windowsHide: true });
    let stdout = '';
    let stderr = '';
    child.stdout.on('data', (d) => { stdout += d; });
    child.stderr.on('data', (d) => { stderr += d; });
    child.once('error', reject);
    child.once('close', (status) => resolve({ status, ms: performance.now() - started, stdout, stderr }));
  }), deadlineMs, `${path.basename(exe)} ${args.join(' ')}`);
}

/** Asks the companion to run one measurement and resolves with its RESULT line. */
function companionMeasure(companion, lines, request, deadlineMs) {
  return withDeadline(new Promise((resolve, reject) => {
    const onLine = (line) => {
      if (line.startsWith(`RESULT ${request.token} `)) {
        lines.off('line', onLine);
        const [, , bytes, ms, dropped] = line.split(' ');
        resolve({ bytes: Number(bytes), ms: Number(ms), droppedChunks: Number(dropped) });
      } else if (line.startsWith(`ERROR ${request.token} `)) {
        lines.off('line', onLine);
        reject(new ThroughputError('THROUGHPUT_PTY_FAILED', line.slice(`ERROR ${request.token} `.length)));
      }
    };
    lines.on('line', onLine);
    companion.child.stdin.write(`${JSON.stringify(request)}\n`);
  }), deadlineMs, `pty run ${request.token}`);
}

async function shutdownDaemon(conn) {
  if (!conn) return;
  if (!conn.closed) {
    try { await conn.call(D.shutdown(), 10_000); } catch { /* the daemon closes the socket as it exits */ }
  }
  conn.close();
}

/** CLI latency, then PTY throughput, against one isolated daemon. */
async function measureDaemon(opts, log) {
  const { platform } = opts;
  const layout = isolatedLayout('ferryx-throughput-');
  const env = benchEnv(layout, platform);
  prepareBenchHome(env);
  const procs = [];
  let daemon = null;
  let companion = null;
  let conn = null;
  const launchDeadline = 120_000;
  const cleanup = async () => {
    for (const p of procs) p.armed = false;
    await shutdownDaemon(conn);
    await killChild(companion);
    await killChild(daemon);
    if (opts.keep) log(`throughput: kept ${layout.root} and ${layout.runtime}`);
    else for (const dir of new Set([layout.root, layout.runtime])) rmSync(dir, { recursive: true, force: true });
  };
  return withCleanup(cleanup, async () => {
    const staged = stageBenchDaemon(opts.daemonExe, layout.data, opts.daemonVersion ?? appVersion(), platform, log);
    daemon = watchChild(spawn(staged, ['--daemon'], { env, cwd: layout.root, stdio: ['ignore', 'pipe', 'inherit'], windowsHide: true }), 'daemon');
    procs.push(daemon);
    await Promise.race([waitLine(daemon.child, 'FERRYX_DAEMON_READY', launchDeadline), daemon.died]);
    const connected = await Promise.race([connectWhenReady(layout, platform, launchDeadline), daemon.died]);
    conn = connected.conn;
    if (connected.handshake.pid !== daemon.pid) {
      throw new ThroughputError('THROUGHPUT_NOT_ISOLATED', `handshake pid ${connected.handshake.pid} is not the launched daemon ${daemon.pid}`);
    }
    const daemonGone = conn.closedPromise.then(() => { throw new ThroughputError('THROUGHPUT_DAEMON_DIED', `daemon pid ${daemon.pid} closed the data connection mid-run`); });
    daemonGone.catch(() => {});
    companion = watchChild(spawn(process.execPath, [fileURLToPath(import.meta.url), '--companion', '--platform', platform, '--runtime-dir', layout.runtime], { env, stdio: ['pipe', 'pipe', 'inherit'], windowsHide: true }), 'companion');
    procs.push(companion);
    await Promise.race([waitLine(companion.child, 'COMPANION_READY', launchDeadline), companion.died]);
    const lines = readline.createInterface({ input: companion.child.stdout });
    const guarded = (promise) => Promise.race([promise, daemonGone, ...procs.map((p) => p.died)]);
    log(`throughput: isolated daemon pid ${daemon.pid}, companion pid ${companion.pid}, data ${layout.data}`);

    const workspaceId = 'qa-throughput';
    await guarded(call(conn, D.registerWorkspace(workspaceId, layout.repo), 'registerWorkspaceOk'));
    const spawned = await guarded(call(conn, D.spawnLocal({ clientRequestId: 'qa-throughput-0', workspaceId, cwd: layout.repo, shell: platform === 'windows' ? 'powershell' : null }), 'spawnOk'));
    const sessionId = spawned.sessionId;
    // A small known history (one shell up, one 4 KiB line printed) before the CLI is timed, so
    // the CLI reads a fresh daemon with exactly one session, not one holding the PTY payloads.
    await guarded(companionMeasure(companion, lines, { sessionId, token: 'seed', command: payloadCommand(platform, SEED_HISTORY_BYTES, 'seed') }, launchDeadline));
    const listed = await guarded(call(conn, D.listSessions(), 'listSessionsOk'));
    const sessionCount = Array.isArray(listed.sessions) ? listed.sessions.length : 0;
    if (sessionCount !== 1) throw new ThroughputError('THROUGHPUT_NOT_ISOLATED', `expected 1 session in the isolated daemon, found ${sessionCount}`);

    const cli = [];
    for (const argv of CLI_COMMANDS) {
      const ms = [];
      // One untimed call first: the first exec of a fresh binary pays macOS's one-time code
      // check (seconds), which is not the command's latency.
      for (let i = -1; i < opts.cliRuns; i += 1) {
        const r = await guarded(timedRun(path.resolve(opts.cliExe), argv, env, 60_000));
        if (r.status !== 0) throw new ThroughputError('THROUGHPUT_CLI_FAILED', `ferryx-cli ${argv.join(' ')} exited ${r.status}: ${(r.stderr || r.stdout).trim().slice(0, 500)}`);
        if (i >= 0) ms.push(r.ms);
      }
      const summary = summarizeLatency(argv, ms, opts.cliLabel);
      cli.push(summary);
      log(`throughput: cli ${JSON.stringify(summary)}`);
    }

    const samples = [];
    for (let i = 0; i < opts.runs; i += 1) {
      const token = `r${i}`;
      const r = await guarded(companionMeasure(companion, lines, { sessionId, token, command: payloadCommand(platform, opts.payloadBytes, token) }, opts.runDeadlineMs));
      // r.bytes counts only payload bytes (0x61) between the run's own markers, so it equals the
      // payload exactly unless output was lost (fewer) or something else was counted (more).
      const sample = { payloadBytes: opts.payloadBytes, receivedBytes: r.bytes, droppedChunks: r.droppedChunks, ms: r.ms };
      samples.push(sample);
      log(`throughput: pty run ${i}: received ${sample.receivedBytes} of ${sample.payloadBytes} bytes, ${sample.droppedChunks} chunks dropped, ${r.ms.toFixed(1)}ms`);
    }
    return { pty: summarizePty(opts.payloadBytes, samples, opts.daemonLabel), cli, sessionCount };
  });
}

/** Mirrors derive_workspace_id (src-tauri/src/ipc/project.rs): the root's folder name as an id. */
export function workspaceIdForRoot(repoRoot) {
  const slug = [...path.basename(String(repoRoot))].map((ch) => (/[\p{L}\p{N}_-]/u.test(ch) ? ch : '-')).join('').replace(/^-+|-+$/g, '');
  return slug || 'project';
}

export const SEED_TAB_ID = 'bench-tab-0';
export const SEED_SESSION_ID = 'bench-session-0';

/**
 * session_state.json (v3, ui/src/lib/sessionPersistence.ts) for a window left with one terminal
 * tab in `repoRoot`. The session has no backend id, so the app restores the tab and, as the active
 * pane under any restore policy, starts a fresh shell in it (TerminalPane's lazy-restore effect);
 * that shell's first presented frame is the cold-start end mark. `repoRoot` must be canonical: the
 * app registers the canonical launch dir under workspaceIdForRoot, and the seed must name the same
 * workspace so it is the one restored.
 */
export function guiSessionSeed(repoRoot, now = Date.now()) {
  const workspaceId = workspaceIdForRoot(repoRoot);
  return {
    version: 3,
    timestamp: now,
    activeWorkspaceId: workspaceId,
    workspaces: {
      [workspaceId]: {
        workspaceId,
        repoRoot,
        target: { kind: 'local' },
        worktrees: [{ path: repoRoot, branch: '', head: '', isMain: true, isLocked: false }],
        activeWorktreePath: repoRoot,
        layout: {
          splitMode: 'none',
          primaryTabId: SEED_TAB_ID,
          secondaryTabId: null,
          activeTabId: SEED_TAB_ID,
          tabs: [{ id: SEED_TAB_ID, label: 'Terminal', kind: 'terminal', sessionId: SEED_SESSION_ID }],
        },
        terminalSessions: {
          [SEED_SESSION_ID]: {
            localSessionId: SEED_SESSION_ID,
            backendSessionId: null,
            processState: 'standby',
            worktreePath: repoRoot,
            cwd: repoRoot,
            createdAt: now,
          },
        },
      },
    },
  };
}

/**
 * Fresh GUI layout: the launch cwd is a git repository with one commit (a real worktree the app
 * opens as its project) and the session dir holds guiSessionSeed for it. Returns the seed.
 */
export function seedGuiLayout(layout) {
  const git = (...args) => {
    const r = spawnSync('git', ['-C', layout.repo, '-c', 'user.name=ferryx-bench', '-c', 'user.email=bench@localhost', '-c', 'commit.gpgsign=false', '-c', 'core.hooksPath=/dev/null', ...args], { encoding: 'utf8', env: { ...process.env, GIT_CONFIG_GLOBAL: os.devNull, GIT_CONFIG_NOSYSTEM: '1' } });
    if (r.status !== 0) throw new ThroughputError('THROUGHPUT_SEED_FAILED', `git ${args.join(' ')} in ${layout.repo}: ${r.stderr}`);
  };
  git('init', '-q');
  git('commit', '-q', '--allow-empty', '-m', 'bench seed');
  const seed = guiSessionSeed(realpathSync.native(layout.repo));
  mkdirSync(layout.sessions, { recursive: true });
  writeFileSync(path.join(layout.sessions, 'session_state.json'), `${JSON.stringify(seed, null, 2)}\n`);
  return seed;
}

/** One GUI launch with fresh isolated dirs: ms from spawn to FERRYX_BENCH_FIRST_FRAME on stderr. */
async function coldStartOnce(opts, i, log) {
  const layout = isolatedLayout('ferryx-throughput-gui-');
  const env = { ...benchEnv(layout, opts.platform), FERRYX_BENCH_MARKERS: '1' };
  prepareBenchHome(env);
  let gui = null;
  let conn = null;
  const cleanup = async () => {
    if (gui) gui.armed = false;
    // The GUI started its own daemon in the run's dirs; stop it before the dirs go.
    if (!conn) conn = (await connectWhenReady(layout, opts.platform, 5_000).catch(() => null))?.conn ?? null;
    await shutdownDaemon(conn);
    await killChild(gui);
    if (!opts.keep) for (const dir of new Set([layout.root, layout.runtime])) rmSync(dir, { recursive: true, force: true });
  };
  return withCleanup(cleanup, async () => {
    seedGuiLayout(layout);
    const started = performance.now();
    gui = watchChild(spawn(path.resolve(opts.guiExe), [], { env, cwd: layout.repo, stdio: ['ignore', 'ignore', 'pipe'] }), 'gui');
    await Promise.race([waitLine(gui.child, FIRST_FRAME_MARKER, opts.runDeadlineMs, gui.child.stderr), gui.died]);
    const ms = performance.now() - started;
    gui.child.stderr.resume();
    log(`throughput: cold start ${i}: first frame after ${ms.toFixed(1)}ms`);
    conn = (await Promise.race([connectWhenReady(layout, opts.platform, 30_000), gui.died])).conn;
    return ms;
  });
}

function exeRecord(exe, provenance) {
  const resolved = path.resolve(exe);
  return { path: resolved, sha256: sha256File(resolved), ...provenance };
}

/** Runs the benchmark; writes and returns the throughput document. Writes nothing on failure. */
export async function runBenchmark(opts, { log = (line) => console.error(line) } = {}) {
  assertExecutables(opts);
  if (!opts.buildProfile) throw new ThroughputError('THROUGHPUT_BUILD_PROFILE', `cannot tell the build profile of ${opts.guiExe ?? opts.daemonExe} (no debug/release path segment); pass --build-profile debug|release`);
  const daemon = exeProvenance(opts.daemonExe, { buildProfile: opts.buildProfile, commit: opts.commit, tree: opts.tree });
  // ferryx-cli ships beside the daemon it is measured against, so it shares the stated provenance
  // unless it lives elsewhere (then nothing is stated for it).
  const cliExe = path.resolve(opts.cliExe);
  const cliProv = path.dirname(cliExe) === path.dirname(path.resolve(opts.daemonExe))
    ? daemon
    : exeProvenance(cliExe, { buildProfile: detectBuildProfile(cliExe) ?? opts.buildProfile });
  // A macOS release runs its daemon from the signed helper bundle, so that binary is the one recorded.
  const helper = opts.platform === 'macos' ? macosHelperBundle(opts.daemonExe) : null;
  const daemonBinary = helper ? path.join(helper, 'Contents', 'MacOS', 'ferryx') : opts.daemonExe;
  const executables = { daemon: exeRecord(daemonBinary, daemon), cli: exeRecord(cliExe, cliProv) };
  if (opts.guiExe) {
    const gui = exeProvenance(opts.guiExe, { commit: opts.guiCommit, tree: opts.guiTree });
    if (!gui.buildProfile) throw new ThroughputError('THROUGHPUT_BUILD_PROFILE', `cannot tell the build profile of --gui-exe ${opts.guiExe}`);
    executables.gui = exeRecord(opts.guiExe, gui);
  }
  for (const [role, e] of Object.entries(executables)) log(`throughput: ${role} ${e.path}: ${e.label}`);
  const { pty, cli, sessionCount } = await measureDaemon({ ...opts, daemonVersion: daemon.version, daemonLabel: daemon.label, cliLabel: cliProv.label }, log);
  let coldStart = null;
  if (opts.guiExe) {
    const ms = [];
    for (let i = 0; i < opts.runs; i += 1) ms.push(await coldStartOnce(opts, i, log));
    coldStart = summarizeColdStart(ms, executables.gui.label);
  }
  const doc = validateThroughput({
    schema: THROUGHPUT_SCHEMA,
    version: daemon.version,
    commit: daemon.commit,
    tree: daemon.tree,
    platform: opts.platform,
    date: new Date().toISOString(),
    buildProfile: daemon.buildProfile,
    requested: { payloadBytes: opts.payloadBytes, runs: opts.runs, cliRuns: opts.cliRuns },
    executables,
    sessionCount,
    pty,
    cli,
    coldStart,
  });
  writeFileSync(opts.out, `${JSON.stringify(doc, null, 2)}\n`);
  return doc;
}

/**
 * Newline-delimited JSON over a socket read as Buffers: chunks are queued and each frame is cut
 * once (no utf8 setEncoding, no re-slicing of a growing string), then JSON.parse'd once.
 */
export class FrameReader {
  constructor(onFrame) { this.onFrame = onFrame; this.parts = []; this.size = 0; }

  push(chunk) {
    let start = 0;
    for (let nl = chunk.indexOf(10); nl !== -1; nl = chunk.indexOf(10, start)) {
      const piece = chunk.subarray(start, nl);
      const line = this.parts.length ? Buffer.concat([...this.parts, piece], this.size + piece.length) : piece;
      this.parts = [];
      this.size = 0;
      if (line.length) this.onFrame(JSON.parse(line.toString('latin1')));
      start = nl + 1;
    }
    if (start < chunk.length) { const rest = chunk.subarray(start); this.parts.push(rest); this.size += rest.length; }
  }
}

/** Opens the data endpoint as a raw Buffer socket; resolves { socket, send, next } after handshake. */
async function openRawData(runtimeDir, platform, onStream) {
  const ep = endpoints(runtimeDir, platform).data;
  let socket;
  let token = null;
  if (ep.kind === 'unix') socket = net.createConnection(ep.path);
  else {
    const port = Number(readFileSync(ep.portFile, 'utf8').trim());
    token = readFileSync(ep.tokenFile, 'utf8').trim();
    socket = net.createConnection({ host: '127.0.0.1', port });
  }
  const waiting = [];
  const reader = new FrameReader((v) => {
    if (v && ['output', 'replayGap', 'agentState', 'event', 'exit'].includes(v.type)) onStream(v);
    else waiting.shift()?.(v);
  });
  socket.on('data', (chunk) => reader.push(chunk));
  await new Promise((resolve, reject) => { socket.once('connect', resolve); socket.once('error', reject); });
  const send = (frame) => new Promise((resolve) => {
    waiting.push(resolve);
    socket.write(encodeLine(token ? { ...frame, token } : frame));
  });
  const hs = await send(D.handshake());
  if (hs?.type !== 'handshakeOk') throw new Error(`handshake: ${JSON.stringify(hs)}`);
  return { socket, send };
}

/**
 * Companion client: one JSON request per stdin line { sessionId, token, command }. It attaches to
 * the session on a dedicated stream connection (once per session; an attached connection only
 * streams), writes the command on its control connection, and counts the output bytes the stream
 * delivers until doneMarker(token): "RESULT <token> <bytes> <ms> <droppedChunks>". A ring overrun
 * (replayGap with a sequence hole) is counted, never hidden; the parent rejects such a run.
 */
async function runCompanion(opts) {
  const platform = qaPlatform(opts.platform);
  const streams = new Map();
  const dsr = opts.platform === 'windows' ? new DsrResponder() : null;
  let active = null;
  let control = null;
  const onStream = (m) => {
    const sessionId = m.sessionId ?? active?.sessionId;
    if (m.type === 'replayGap') {
      if (!active || sessionId !== active.sessionId) return;
      active.dropped += Math.max(0, m.availableFromSequence - m.requestedAfterSequence - 1);
      if (active.counter.feed(Buffer.from(m.history ?? '', 'base64'))) active.done();
      return;
    }
    if (m.type !== 'output') return;
    const bytes = Buffer.from(m.data, 'base64');
    if (dsr) {
      for (let n = dsr.feed(sessionId, bytes.toString('latin1'), m.sequence ?? null); n > 0; n -= 1) control.send(D.write(sessionId, DSR_REPLY));
    }
    if (active && sessionId === active.sessionId && active.counter.feed(bytes)) active.done();
  };
  control = await openRawData(opts.runtimeDir, platform, () => {});
  control.socket.on('close', () => process.exit(0));
  process.stdout.write('COMPANION_READY\n');
  for await (const line of readline.createInterface({ input: process.stdin })) {
    if (!line.trim()) continue;
    const req = JSON.parse(line);
    try {
      if (!streams.has(req.sessionId)) {
        const stream = await openRawData(opts.runtimeDir, platform, onStream);
        const resp = await stream.send(D.attach(req.sessionId, 0));
        if (resp?.type !== 'attachOk') throw new Error(`attach: ${JSON.stringify(resp)}`);
        stream.socket.on('close', () => process.exit(0));
        streams.set(req.sessionId, stream);
      }
      const counter = createPayloadCounter(req.token);
      const finished = new Promise((resolve) => {
        active = { sessionId: req.sessionId, counter, dropped: 0, done: resolve };
      });
      const started = performance.now();
      const written = await control.send(D.write(req.sessionId, req.command));
      if (written?.type !== 'writeOk') throw new Error(`write: ${JSON.stringify(written)}`);
      await finished;
      const ms = performance.now() - started;
      const { dropped } = active;
      active = null;
      process.stdout.write(`RESULT ${req.token} ${counter.bytes} ${ms} ${dropped}\n`);
    } catch (error) {
      active = null;
      process.stdout.write(`ERROR ${req.token} ${String(error?.message ?? error).replace(/\n/g, ' ')}\n`);
    }
  }
  for (const st of streams.values()) st.socket.destroy();
  control.socket.destroy();
  process.exit(0);
}

async function main() {
  let opts;
  try {
    opts = parseArgs(process.argv.slice(2));
  } catch (error) {
    console.error(error.message);
    process.exit(2);
  }
  if (opts.companion) return runCompanion(opts);
  process.once('SIGINT', onSignal);
  process.once('SIGTERM', onSignal);
  try {
    const doc = await runBenchmark(opts);
    console.log(`throughput: wrote ${opts.out} (pty ${doc.pty.medianMiBps} MiB/s median)`);
    process.exit(0);
  } catch (error) {
    console.error(error?.code ? error.message : `THROUGHPUT_FAILED: ${error?.stack ?? error}`);
    process.exit(1);
  }
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) await main();
