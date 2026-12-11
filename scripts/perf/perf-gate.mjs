#!/usr/bin/env bun
// Cross-platform CPU / memory / wakeup gate for the daemon, PTY keeper, remote helper and GUI.
//
//   bun scripts/perf/perf-gate.mjs <idle|busy|helper|gui> [flags]
//
// Scenarios (every process runs inside one private temp root; nothing outside it is touched):
//   idle    N daemon sessions, no output, D minutes.
//   busy    N daemon sessions; every second each session's child prints B bytes.
//   helper  `ferryx-remote-helper daemon --root <tmp>/helper` started locally; P PTYs and S DAG
//           subscriptions (each held on its own connection, long-polling `dag.next` as the GUI
//           bridge does) over its socket. With --bytes-per-tick > 0 each PTY prints B bytes/s.
//   gui     the isolated daemon with N sessions, a `session_state.json` seeded with one native
//           shell tab per session (the shape scripts/qa/daemon-lifetime/scenarios/q14.mjs seeds and
//           ui/src/lib/sessionPersistence.ts restores), then the GUI binary launched on that profile
//           (modeled on scripts/qa/pane-chat-native-launch.mjs). Busy when --bytes-per-tick > 0.
//
// Flags: --sessions N (20), --minutes D (10), --bytes-per-tick B (busy 12288, else 0),
//   --keeper on|off (off; on is macOS-only: the keeper module is gated to macOS), --ptys P
//   (= --sessions), --dag-subs S (0), --dag-dirs K (1: S subscriptions spread round-robin over K
//   project runs dirs), --gui-serve-dist <dir>, --daemon-bin, --keeper-bin, --helper-bin, --gui-bin (default:
//   siblings of --daemon-bin, else $CARGO_TARGET_DIR/debug or src-tauri/target/debug), --out <dir>
//   (required), --compare <baseline.json>, --max-regress <pct> (5), --gates is|none (is with
//   --compare, else none), --settle-s (10: startup settle before the child baseline and first
//   sample), --sample-ms (1000).
//   gui with a local-split-qa GUI: --gui-cycle-tabs (show every tab once, then split tabs 0|1 so
//   the rest are hidden), --gui-prefill-lines L, --gui-shown-output-lines L (each hidden-to-be pane
//   prints L lines while shown), --gui-hidden-settle-s S (75), --gui-show-check (after the window,
//   show tab 2 again; its first and last shown lines must each be found once by the pane search).
//
// Per-process samplers, every --sample-ms:
//   cpu        macOS `ps -o time=`; Linux /proc/<pid>/stat utime+stime; Windows
//              Get-Process TotalProcessorTime (persistent `powershell -NoProfile` loop).
//   threads    macOS `ps -M` line count; Linux /proc/<pid>/stat num_threads; Windows .Threads.Count.
//   footprint  macOS `footprint -p` phys_footprint; Linux smaps_rollup Pss; Windows PrivateMemorySize64.
//   wakeups    context switches per second on every platform. macOS `top -l 0 -s 1 -pid <pid>
//              -stats pid,idlew,csw` csw delta over top's own timestamps (idlew, package idle exits,
//              reads 0 on a daemon with a 250 ms timer whenever the host is busy, so it is only kept
//              as idleWakeupsPerSec); Linux voluntary+nonvoluntary
//              context switches of /proc/<pid>/task/*/status, tracked per thread so a thread that
//              exits keeps its count (trackTaskSwitches); Windows mean of
//              `\Thread(<name>*)\Context Switches/sec` from `Get-Counter -Continuous`, summed over
//              the instances whose `ID Process` is the pid (daemon and GUI share a process name).
//   childForks direct children of the pid born and exited inside the window, counted by a watcher
//              thread that lists the pid's children every 2-5 ms without spawning anything
//              (child-watch.mjs: Linux /proc task children, macOS proc_listchildpids, Windows
//              Toolhelp32), so a 5 ms `ps` is seen. Children alive when sampling starts (session
//              shells) are the baseline. Children born in the window and still running at its end
//              (a helper started once, e.g. Xvfb) are childSpawnsLongLived, a metric of its own.
//              On Linux a role whose cutime+cstime grew while no fork was seen is unverified.
//   workload   at the end of the window every session is still live (describeLiveSessions, reader
//              open, shell alive), the keeper still owns all of them, the helper still lists every
//              PTY and the GUI session_state.json still holds every pane; anything less is exit 4.
//   output     busy/gui with --bytes-per-tick: bytes of the `output` frames the daemon streams to
//              one subscriber connection per session (an attach owns its connection), or of the chunks per-PTY `pty.read` long-polls
//              return from the helper - never write acks. Fewer than 90% of the requested bytes is
//              unverified (exit 4). Windows panes are PowerShell, so the workload is
//              `[Console]::Out.Write('x' * B)` there and `head -c B /dev/zero | tr` elsewhere.
//              Outside the gui scenario the reader answers a pane's cursor position query
//              (ESC[6n) as a terminal would: a Windows ConPTY pane prints nothing until it is
//              answered. A run that keeps no reader (idle, helper without --bytes-per-tick)
//              settles each pane once before sampling instead (settlePanes): it answers the
//              query and waits for the prompt, then detaches. output.cursorReports counts the
//              answers either way.
//   tunnelSidecarWrites  changes of <data>/ssh_tunnel_runtimes.json (mtime, inode or size) per tick.
// Every sampler subprocess has a deadline (--sampler-timeout-ms, 3000): a hung `ps`/`footprint`
// yields a null observation and is counted in `samplerTimeouts`, it never stalls the run.
//
// Output: <out>/result.json `{scenario, platform, gitSha, harnessGitSha, params (bins: {<role>:
//   {path, sha256}}), processes: {<role>: {cpuPctAvg, cpuSecPerMiBOut, threadsMax, footprintMiBP50,
//   footprintMiBMax, wakeupsPerSec, childForks, childSpawnsLongLived}}, childWatch,
//   tunnelSidecarWrites}` (plus verdict/exitCode/errors/notes/coverage) and <out>/summary.md.
//   gitSha is the commit the measured binaries were built from (--bin-git-sha <sha> or
//   FERRYX_PERF_BIN_GIT_SHA; null when not given), harnessGitSha the checkout running this script.
//   --bin-source-dir <dir> (FERRYX_PERF_BIN_SOURCE_DIR, default this checkout) is the tree the
//   binaries were built from; --keeper on stages the keeper generation under its src-tauri version.
//
// --compare: refused (exit 2) unless the baseline has this run's platform, scenario and workload
//   params. Exit 1 when any metric of any role in the baseline is worse than the baseline by more
//   than --max-regress percent and by more than its REGRESS_FLOORS slack (all metrics are
//   lower-is-better; a role or metric the run lost counts as a regression). Each one prints a
//   `REGRESS <role>.<metric> ...` line. --compare also enforces the plan's `## Success criteria`
//   rows (evaluateIsGates; `--gates none` opts out for intermediate per-wave checks): a failing
//   gate exits 1, a gate whose row needs a bigger run (e.g. idle 20 sessions x 10 min) is
//   UNVERIFIED (exit 4), one that does not apply is SKIPPED; never a pass by default.
//
// Exit codes: 0 pass; 1 regression or failed gate; 2 usage/guard/incomparable baseline; 3 a
//   measured process exited mid-run; 4 unverified (a required metric is null, the output was not
//   observed, a gate's row was not met, setup, pane restore or teardown could not be proven).
//   On SIGINT/SIGTERM/SIGHUP every process this run spawned is stopped, the temp root is removed
//   and the exit is 128+signal.
//
// Known gap (gui): a plain `cargo build` debug GUI loads its frontend from the devUrl
//   (http://127.0.0.1:5173, src-tauri/tauri.conf.json), so the gui scenario needs a bundle with the
//   frontend embedded, `bun run --cwd ui dev` running, or --gui-serve-dist <ui/dist>, which serves a
//   built frontend on 127.0.0.1:5173 from this process for the run (refused when the port is taken). Pane restore is proven only by the
//   GUI re-saving session_state.json with every seeded backend id and without the seed marker
//   (the q14 proof); when that does not happen within --gui-restore-timeout-s the run exits 4
//   (`gui-panes-unverified`) instead of measuring a GUI with no panes. The proof shows the panes
//   were restored, not that each native surface rendered.
//   The `gui` role is the Tauri host process only: on macOS the WKWebView content/GPU processes are
//   XPC services (not children of the GUI) and are not sampled, so GUI numbers exclude webview cost.

import { spawn } from 'node:child_process';
import {
  copyFileSync,
  createWriteStream,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  realpathSync,
  rmSync,
  statSync,
  writeFileSync,
} from 'node:fs';
import { readFile, readdir } from 'node:fs/promises';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

import {
  GuardError,
  ProcessGoneError,
  UnverifiedError,
  assertIsolated,
  connectDaemon,
  connectJsonLines,
  daemonEndpoint,
  handshakeWith,
  connectKeeper,
  daemonArgv,
  ensureLayout,
  isInside,
  isolatedChildEnv,
  keeperArgv,
  keeperHello,
  keeperOwnership,
  makeLayout,
  parseMacFootprint,
  registerWorkspace,
  requestKeeperShutdown,
  sleep,
  spawnSession,
  stageSoakDaemon,
  writeOutputCommand,
  outputCommand,
  CURSOR_POSITION_QUERY,
  CURSOR_POSITION_REPORT,
  cursorQueryScanner,
  settlePanes,
} from '../lib/perf-fixture.mjs';
import {
  DEFAULT_MAX_REGRESS_PCT,
  EXIT,
  RESULT_SCHEMA_VERSION,
  SCENARIOS,
  baselineMismatches,
  compareResults,
  createSwitchTracker,
  decideVerdict,
  descendantsOf,
  evaluateIsGates,
  formatRegression,
  parsePowershellLine,
  parseProcStat,
  parseProcStatus,
  parsePsCpuTime,
  parsePsThreadCount,
  parseSmapsRollupPss,
  parseTopStream,
  parseWindowsProcessTable,
  renderSummary,
  requiredMetrics,
  summarizeRole,
  sumThreadContextSwitches,
  trackTaskSwitches,
  validateResult,
} from './perf-metrics.mjs';
import { forkSummary, startChildWatch } from './child-watch.mjs';
import { seedFirstRunState } from '../lib/qa-scenarios/frontend-server.mjs';

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..');
const EXE = process.platform === 'win32' ? '.exe' : '';
const SIGNAL_EXIT = Object.freeze({ SIGHUP: 129, SIGINT: 130, SIGTERM: 143 });
const PS_ENV = { LC_ALL: 'C', LANG: 'C' };
const WORKSPACE_ID = 'perf-gate-workspace';
const HELPER_PROJECT_ID = 'perf-gate';

// ---------------------------------------------------------------------------------------------
// arguments (pure)
// ---------------------------------------------------------------------------------------------

function freeLoopbackPort() {
  const probe = Bun.serve({ hostname: '127.0.0.1', port: 0, fetch: () => new Response() });
  const { port } = probe;
  probe.stop(true);
  return port;
}

/** The binary next to `--daemon-bin`, else in the cargo debug dir. Never a PATH lookup. */
export function defaultBin(name, { daemonBin = null, env = process.env } = {}) {
  if (daemonBin) return path.join(path.dirname(path.resolve(daemonBin)), `${name}${EXE}`);
  const target = env.CARGO_TARGET_DIR ? path.resolve(env.CARGO_TARGET_DIR) : path.join(REPO_ROOT, 'src-tauri', 'target');
  return path.join(target, 'debug', `${name}${EXE}`);
}

export function parseGateArgs(argv, env = process.env, platform = process.platform) {
  const options = {
    scenario: null,
    sessions: 20,
    minutes: 10,
    bytesPerTick: null,
    gridViewers: 0,
    keeper: 'off',
    ptys: null,
    dagSubs: 0,
    dagDirs: 1,
    daemonBin: null,
    keeperBin: null,
    helperBin: null,
    guiBin: null,
    out: null,
    compare: null,
    maxRegress: DEFAULT_MAX_REGRESS_PCT,
    gates: null,
    settleS: 10,
    sampleMs: 1000,
    samplerTimeoutMs: 3000,
    guiRestoreTimeoutS: 120,
    guiCycleTabs: false,
    guiHiddenSettleS: 75,
    guiPrefillLines: 0,
    guiShownOutputLines: 0,
    guiShowCheck: false,
    guiServeDist: null,
    binGitSha: env.FERRYX_PERF_BIN_GIT_SHA ?? null,
    binSourceDir: env.FERRYX_PERF_BIN_SOURCE_DIR ?? null,
    help: false,
  };
  const take = (index, flag) => {
    const value = argv[index];
    if (value === undefined || value.startsWith('--')) throw new GuardError(`${flag} needs a value`);
    return value;
  };
  const number = (value, flag, { integer = false, min = 0 } = {}) => {
    const parsed = Number(value);
    if (!Number.isFinite(parsed) || parsed < min || (integer && !Number.isInteger(parsed))) {
      throw new GuardError(`${flag} must be ${integer ? 'an integer' : 'a number'} >= ${min}, got ${value}`);
    }
    return parsed;
  };
  for (let i = 0; i < argv.length; i += 1) {
    const flag = argv[i];
    switch (flag) {
      case '--sessions': options.sessions = number(take(++i, flag), flag, { integer: true, min: 1 }); break;
      case '--minutes': options.minutes = number(take(++i, flag), flag); break;
      case '--bytes-per-tick': options.bytesPerTick = number(take(++i, flag), flag, { integer: true }); break;
      case '--grid-viewers': options.gridViewers = number(take(++i, flag), flag, { integer: true }); break;
      case '--keeper': options.keeper = take(++i, flag); break;
      case '--ptys': options.ptys = number(take(++i, flag), flag, { integer: true, min: 1 }); break;
      case '--dag-subs': options.dagSubs = number(take(++i, flag), flag, { integer: true }); break;
      case '--dag-dirs': options.dagDirs = number(take(++i, flag), flag, { integer: true, min: 1 }); break;
      case '--daemon-bin': options.daemonBin = take(++i, flag); break;
      case '--keeper-bin': options.keeperBin = take(++i, flag); break;
      case '--helper-bin': options.helperBin = take(++i, flag); break;
      case '--gui-bin': options.guiBin = take(++i, flag); break;
      case '--out': options.out = take(++i, flag); break;
      case '--compare': options.compare = take(++i, flag); break;
      case '--max-regress': options.maxRegress = number(take(++i, flag), flag); break;
      case '--gates': options.gates = take(++i, flag); break;
      case '--settle-s': options.settleS = number(take(++i, flag), flag); break;
      case '--sample-ms': options.sampleMs = number(take(++i, flag), flag, { integer: true, min: 250 }); break;
      case '--sampler-timeout-ms': options.samplerTimeoutMs = number(take(++i, flag), flag, { integer: true, min: 100 }); break;
      case '--gui-serve-dist': options.guiServeDist = path.resolve(take(++i, flag)); break;
      case '--bin-git-sha': options.binGitSha = take(++i, flag); break;
      case '--bin-source-dir': options.binSourceDir = take(++i, flag); break;
      case '--gui-cycle-tabs': options.guiCycleTabs = true; break;
      case '--gui-hidden-settle-s': options.guiHiddenSettleS = number(take(++i, flag), flag, { min: 0 }); break;
      case '--gui-shown-output-lines': options.guiShownOutputLines = number(take(++i, flag), flag, { integer: true, min: 0 }); break;
      case '--gui-show-check': options.guiShowCheck = true; break;
      case '--gui-prefill-lines': options.guiPrefillLines = number(take(++i, flag), flag, { integer: true, min: 0 }); break;
      case '--gui-restore-timeout-s': options.guiRestoreTimeoutS = number(take(++i, flag), flag, { min: 1 }); break;
      case '--help': case '-h': options.help = true; break;
      default:
        if (!flag.startsWith('--') && options.scenario === null) options.scenario = flag;
        else throw new GuardError(`unknown argument ${flag}`);
    }
  }
  if (options.help) return options;
  if (options.binGitSha !== null && !/^[0-9a-f]{7,40}$/.test(options.binGitSha)) {
    throw new GuardError(`--bin-git-sha must be a git commit id, got ${options.binGitSha}`);
  }
  options.binSourceDir = path.resolve(options.binSourceDir ?? REPO_ROOT);
  if (!existsSync(path.join(options.binSourceDir, 'src-tauri', 'Cargo.toml'))) {
    throw new GuardError(`--bin-source-dir has no src-tauri/Cargo.toml: ${options.binSourceDir}`);
  }
  if (!SCENARIOS.includes(options.scenario)) {
    throw new GuardError(`scenario must be one of ${SCENARIOS.join('|')}, got ${options.scenario}`);
  }
  if (!['on', 'off'].includes(options.keeper)) throw new GuardError('--keeper must be on or off');
  if (options.keeper === 'on' && platform !== 'darwin') {
    throw new GuardError('--keeper on is macOS-only (the daemon keeper module is gated to macOS)');
  }
  if (options.keeper === 'on' && options.scenario === 'helper') {
    throw new GuardError('--keeper does not apply to the helper scenario');
  }
  // --compare evaluates the Success-criteria gates too (the todo's contract); `--gates none` is the
  // explicit opt-out for intermediate per-wave regression checks, `--gates is` without a baseline
  // evaluates the absolute rows only.
  if (options.gates !== null && options.gates !== 'is' && options.gates !== 'none') {
    throw new GuardError('--gates accepts "is" or "none"');
  }
  if (options.gates === null) options.gates = options.compare ? 'is' : 'none';
  if (!options.out) throw new GuardError('--out <dir> is required');
  if (!(options.minutes > 0)) throw new GuardError('--minutes must be > 0');
  if (options.bytesPerTick === null) options.bytesPerTick = options.scenario === 'busy' ? 12288 : 0;
  if (options.scenario === 'busy' && options.bytesPerTick <= 0) {
    throw new GuardError('busy needs --bytes-per-tick > 0');
  }
  if (options.scenario === 'idle' && options.bytesPerTick > 0) {
    throw new GuardError('idle produces no output; use busy for --bytes-per-tick');
  }
  if (options.ptys === null) options.ptys = options.sessions;
  options.daemonBin = options.daemonBin ? path.resolve(options.daemonBin) : defaultBin('ferryx', { env });
  options.keeperBin = path.resolve(options.keeperBin ?? defaultBin('ferryx-ptykeeper', { daemonBin: options.daemonBin }));
  options.helperBin = path.resolve(options.helperBin ?? defaultBin('ferryx-remote-helper', { daemonBin: options.daemonBin }));
  options.guiBin = path.resolve(options.guiBin ?? options.daemonBin);
  const needed = options.scenario === 'helper'
    ? ['helperBin']
    : ['daemonBin', ...(options.keeper === 'on' ? ['keeperBin'] : []), ...(options.scenario === 'gui' ? ['guiBin'] : [])];
  for (const key of needed) {
    if (!existsSync(options[key])) throw new GuardError(`${key} not found: ${options[key]}`);
  }
  if (options.guiServeDist && !existsSync(path.join(options.guiServeDist, 'index.html'))) {
    throw new GuardError(`--gui-serve-dist has no index.html: ${options.guiServeDist}`);
  }
  return options;
}

// ---------------------------------------------------------------------------------------------
// subprocesses with deadlines
// ---------------------------------------------------------------------------------------------

/**
 * Runs one sampler command with a hard deadline. A command still running at `timeoutMs` is
 * SIGKILLed and reported as `timedOut`, so a hung `ps`/`footprint`/`powershell` costs one null
 * observation instead of the run.
 */
export async function runCommand(argv, { timeoutMs = 3000, env = process.env } = {}) {
  let proc;
  try {
    proc = Bun.spawn(argv, { env: { ...env, ...PS_ENV }, stdin: 'ignore', stdout: 'pipe', stderr: 'pipe' });
  } catch (error) {
    return { status: null, stdout: '', stderr: String(error?.message ?? error), timedOut: false };
  }
  let timedOut = false;
  const timer = setTimeout(() => {
    timedOut = true;
    proc.kill('SIGKILL');
  }, timeoutMs);
  try {
    const [stdout, stderr, status] = await Promise.all([
      new Response(proc.stdout).text(),
      new Response(proc.stderr).text(),
      proc.exited,
    ]);
    return { status, stdout, stderr, timedOut };
  } finally {
    clearTimeout(timer);
  }
}

/** A long-lived line-streaming subprocess (top, powershell). `stop()` kills it. */
function startStream(argv, onText, env = process.env) {
  const proc = Bun.spawn(argv, { env: { ...env, ...PS_ENV }, stdin: 'ignore', stdout: 'pipe', stderr: 'ignore' });
  const decoder = new TextDecoder();
  const done = (async () => {
    for await (const chunk of proc.stdout) onText(decoder.decode(chunk, { stream: true }));
  })().catch(() => {});
  return {
    proc,
    stop: async () => {
      proc.kill('SIGKILL');
      await Promise.race([proc.exited, sleep(2000)]);
      await Promise.race([done, sleep(500)]);
    },
  };
}

/** The persistent Windows sampler: one cpu/threads/private-bytes sample of every pid per second. */
export function windowsSamplerScript(pids) {
  const list = pids.map((pid) => String(Number(pid))).join(',');
  return [
    "$ErrorActionPreference='SilentlyContinue'",
    `$targets=@(${list})`,
    'while ($true) {',
    '  $rows=@(foreach ($t in $targets) { $g=Get-Process -Id $t; if ($g) { [pscustomobject]@{Id=[int]$g.Id;Cpu=[double]$g.TotalProcessorTime.TotalSeconds;Th=[int]$g.Threads.Count;Priv=[double]$g.PrivateMemorySize64} } })',
    "  [Console]::Out.WriteLine((@{k='s';p=$rows} | ConvertTo-Json -Compress -Depth 3))",
    '  [Console]::Out.Flush()',
    '  Start-Sleep -Milliseconds 1000',
    '}',
  ].join('\n');
}

/** Every process as `{ pid, ppid, comm, created }` (Win32_Process, creation time as FILETIME). */
export const WINDOWS_PROCESS_TABLE_SCRIPT = [
  "$ErrorActionPreference='SilentlyContinue'",
  "@(Get-CimInstance Win32_Process | ForEach-Object { [pscustomobject]@{ProcessId=[int]$_.ProcessId;ParentProcessId=[int]$_.ParentProcessId;Name=[string]$_.Name;Created=[string]$_.CreationDate.ToFileTimeUtc()} }) | ConvertTo-Json -Compress",
].join('\n');

async function windowsProcessTable() {
  const result = await runCommand(['powershell', '-NoProfile', '-NonInteractive', '-Command', WINDOWS_PROCESS_TABLE_SCRIPT], { timeoutMs: 30_000 });
  return parseWindowsProcessTable(result.stdout);
}

/** Rows of `snapshot` still present in `table` as the same process (same pid and creation time). */
export function windowsSurvivors(snapshot, table) {
  const now = new Map(table.map((row) => [row.pid, row]));
  return snapshot.filter((row) => now.has(row.pid) && now.get(row.pid).created === row.created);
}

/** `Get-Counter -Continuous` for one process name; each sample is one JSON line of CounterSamples. */
export function windowsCounterScript(processName) {
  const name = String(processName).replace(/[^A-Za-z0-9_.-]/g, '');
  return [
    "$ErrorActionPreference='SilentlyContinue'",
    `Get-Counter -Counter '\\Thread(${name}*)\\Context Switches/sec','\\Thread(${name}*)\\ID Process' -SampleInterval 1 -Continuous | ForEach-Object {`,
    '  [Console]::Out.WriteLine((@($_.CounterSamples | Select-Object Path,InstanceName,CookedValue) | ConvertTo-Json -Compress))',
    '  [Console]::Out.Flush()',
    '}',
  ].join('\n');
}

// ---------------------------------------------------------------------------------------------
// samplers
// ---------------------------------------------------------------------------------------------

/**
 * Samples every role on one platform. `roles` is a Map role -> { pid, name }. Observations are
 * pushed into each role's state object; nothing here decides a verdict.
 */
export class Sampler {
  constructor({ platform, roles, timeoutMs, env }) {
    this.platform = platform;
    this.roles = roles;
    this.timeoutMs = timeoutMs;
    this.env = env;
    this.streams = [];
    this.watch = null;
    this.windowsLatest = new Map();
    this.clkTck = 100;
    for (const state of roles.values()) {
      Object.assign(state, {
        samples: [],
        wake: { kind: platform === 'win32' ? 'rate' : 'cumulative', points: [] },
        topText: '',
        switches: createSwitchTracker(),
        children: new Map(),
        forkResult: null,
        childTicks: [],
        samplerTimeouts: 0,
      });
    }
  }

  async start() {
    // Children that exist now (session shells, helper PTYs) are the baseline, never forks.
    this.watch = startChildWatch([...this.roles.values()].map((state) => state.pid), { platform: this.platform });
    await this.watch.ready;
    if (this.platform === 'linux') {
      const tick = await runCommand(['getconf', 'CLK_TCK'], { timeoutMs: this.timeoutMs, env: this.env });
      const value = Number(tick.stdout.trim());
      if (Number.isInteger(value) && value > 0) this.clkTck = value;
    }
    if (this.platform === 'darwin') {
      for (const state of this.roles.values()) {
        this.streams.push(startStream(
          ['top', '-l', '0', '-s', '1', '-pid', String(state.pid), '-stats', 'pid,idlew,csw'],
          (text) => { state.topText += text; },
          this.env,
        ));
      }
    }
    if (this.platform === 'win32') {
      const pids = [...this.roles.values()].map((state) => state.pid);
      let pending = '';
      this.streams.push(startStream(
        ['powershell', '-NoProfile', '-NonInteractive', '-Command', windowsSamplerScript(pids)],
        (text) => {
          pending += text;
          let index = pending.indexOf('\n');
          while (index !== -1) {
            this.onWindowsLine(pending.slice(0, index));
            pending = pending.slice(index + 1);
            index = pending.indexOf('\n');
          }
        },
        this.env,
      ));
      for (const state of this.roles.values()) {
        let counterPending = '';
        this.streams.push(startStream(
          ['powershell', '-NoProfile', '-NonInteractive', '-Command', windowsCounterScript(state.name)],
          (text) => {
            counterPending += text;
            let index = counterPending.indexOf('\n');
            while (index !== -1) {
              const line = counterPending.slice(0, index).trim();
              counterPending = counterPending.slice(index + 1);
              index = counterPending.indexOf('\n');
              try {
                const rate = sumThreadContextSwitches(JSON.parse(line), state.pid);
                if (rate !== null) state.wake.points.push({ at: Date.now(), rate });
              } catch { /* a partial line is not a sample */ }
            }
          },
          this.env,
        ));
      }
    }
  }

  onWindowsLine(line) {
    const parsed = parsePowershellLine(line);
    if (parsed?.kind === 'sample') {
      for (const entry of parsed.processes) this.windowsLatest.set(entry.pid, { ...entry, at: Date.now() });
    }
  }

  /**
   * The role's children over the window (see child-watch.mjs): `forks` born and exited,
   * `longLived` born and still running at the end, `byName` births per executable, plus how the
   * watcher listed them. Null until stop().
   */
  childSummary(state) {
    return state.forkResult;
  }

  async sampleAll() {
    await Promise.all([...this.roles.values()].map((state) => this.sampleRole(state)));
  }

  async sampleRole(state) {
    const at = Date.now();
    const sample = { at, cpuSec: null, threads: null, footprintBytes: null };
    const run = async (argv) => {
      const result = await runCommand(argv, { timeoutMs: this.timeoutMs, env: this.env });
      if (result.timedOut) state.samplerTimeouts += 1;
      return result.timedOut || result.status !== 0 ? null : result.stdout;
    };
    if (this.platform === 'darwin') {
      const pid = String(state.pid);
      const [time, threads, footprint] = await Promise.all([
        run(['ps', '-o', 'time=', '-p', pid]),
        run(['ps', '-M', '-p', pid]),
        run(['/usr/bin/footprint', '-p', pid]),
      ]);
      sample.cpuSec = time === null ? null : parsePsCpuTime(time);
      sample.threads = threads === null ? null : parsePsThreadCount(threads);
      sample.footprintBytes = footprint === null ? null : parseMacFootprint(footprint);
    } else if (this.platform === 'linux') {
      const base = `/proc/${state.pid}`;
      const read = (file) => readFile(file, 'utf8').catch(() => null);
      const [stat, rollup] = await Promise.all([read(`${base}/stat`), read(`${base}/smaps_rollup`)]);
      const parsed = stat === null ? null : parseProcStat(stat);
      if (parsed) {
        sample.cpuSec = (parsed.utimeTicks + parsed.stimeTicks) / this.clkTck;
        sample.threads = parsed.threads;
        state.childTicks.push(parsed.childTicks);
      }
      sample.footprintBytes = rollup === null ? null : parseSmapsRollupPss(rollup);
      const tasks = await readdir(`${base}/task`).catch(() => null);
      if (tasks) {
        const statuses = await Promise.all(tasks.map(async (task) => [task, await read(`${base}/task/${task}/status`)]));
        const counts = [];
        for (const [task, text] of statuses) {
          if (text === null) continue; // a thread that exited between readdir and read
          const status = parseProcStatus(text);
          if (status.voluntary !== null && status.nonvoluntary !== null) counts.push([task, status.voluntary + status.nonvoluntary]);
        }
        // Per-thread counters, so a thread that exits mid-window keeps the switches it made.
        if (counts.length > 0) state.wake.points.push({ at, count: trackTaskSwitches(state.switches, counts) });
      }
    } else {
      const latest = this.windowsLatest.get(state.pid);
      if (latest && at - latest.at <= Math.max(3000, this.timeoutMs)) {
        sample.cpuSec = latest.cpuSec;
        sample.threads = latest.threads;
        sample.footprintBytes = latest.privateBytes;
      } else {
        state.samplerTimeouts += 1;
      }
    }
    state.samples.push(sample);
  }

  async stop() {
    const watch = this.watch;
    this.watch = null;
    const [watched] = await Promise.all([
      watch ? watch.stop() : null,
      ...this.streams.map((stream) => stream.stop()),
    ]);
    for (const state of this.roles.values()) {
      const entry = watched?.get(state.pid);
      if (!entry) continue;
      state.forkResult = { ...forkSummary(entry.tracker), scans: entry.scans, maxGapMs: entry.maxGapMs, method: entry.method };
      for (const pid of entry.tracker.baseline ?? []) state.children.set(pid, entry.tracker.comms.get(pid) ?? '');
      for (const birth of entry.tracker.births) state.children.set(birth.pid, entry.tracker.comms.get(birth.pid) ?? '');
    }
    if (this.platform === 'darwin') {
      // wakeupsPerSec is the context-switch rate on every platform (Linux task switches, Windows
      // Context Switches/sec, macOS top csw): top's idlew counts package idle exits, which read 0 on
      // a daemon with a 250 ms timer whenever the host is busy, so it is kept only as a side metric.
      for (const state of this.roles.values()) {
        const rows = parseTopStream(state.topText, state.pid);
        state.wake.points = rows.map((row) => ({ at: row.at, count: row.csw }));
        state.idlewPoints = rows.map((row) => ({ at: row.at, count: row.idlew }));
        state.topText = '';
      }
    }
  }
}

// ---------------------------------------------------------------------------------------------
// remote helper wire: 4-byte big-endian length + JSON (src-tauri/src/ferryx_scope/ssh/helper.rs)
// ---------------------------------------------------------------------------------------------

function connectFramed(address, timeoutMs = 15_000) {
  return new Promise((resolve, reject) => {
    const tcp = /^(.+):(\d+)$/.exec(address);
    const socket = tcp && !address.startsWith('/')
      ? net.connect({ host: tcp[1], port: Number(tcp[2]) })
      : net.connect({ path: address });
    let buffer = Buffer.alloc(0);
    const pending = [];
    const failAll = (error) => { while (pending.length) pending.shift().reject(error); };
    const timer = setTimeout(() => { socket.destroy(); reject(new Error(`timed out connecting to ${address}`)); }, timeoutMs);
    socket.on('data', (chunk) => {
      buffer = Buffer.concat([buffer, chunk]);
      while (buffer.length >= 4) {
        const length = buffer.readUInt32BE(0);
        if (buffer.length < 4 + length) break;
        const body = buffer.subarray(4, 4 + length).toString('utf8');
        buffer = buffer.subarray(4 + length);
        const waiter = pending.shift();
        if (!waiter) continue;
        clearTimeout(waiter.watchdog);
        try { waiter.resolve(JSON.parse(body)); } catch (error) { waiter.reject(error); }
      }
    });
    socket.on('error', (error) => { clearTimeout(timer); reject(error); failAll(error); });
    socket.on('close', () => failAll(new Error(`helper connection ${address} closed`)));
    socket.once('connect', () => {
      clearTimeout(timer);
      resolve({
        call: (request, callTimeoutMs = 30_000) => new Promise((resolveCall, rejectCall) => {
          if (socket.destroyed) { rejectCall(new Error(`helper connection ${address} is closed`)); return; }
          const watchdog = setTimeout(() => {
            const index = pending.findIndex((entry) => entry.watchdog === watchdog);
            if (index !== -1) pending.splice(index, 1);
            rejectCall(new Error(`no reply to ${request.op} within ${callTimeoutMs} ms`));
          }, callTimeoutMs);
          pending.push({ resolve: resolveCall, reject: rejectCall, watchdog });
          const body = Buffer.from(JSON.stringify(request), 'utf8');
          const header = Buffer.alloc(4);
          header.writeUInt32BE(body.length, 0);
          socket.write(Buffer.concat([header, body]));
        }),
        close: () => socket.destroy(),
      });
    });
  });
}

async function helperCall(connection, token, op, params = {}, timeoutMs) {
  const reply = await connection.call({ protocol: 1, token, op, params }, timeoutMs);
  if (!reply || reply.ok !== true) {
    throw new UnverifiedError('HELPER_REQUEST_FAILED', `${op}: ${JSON.stringify(reply?.error ?? reply)}`);
  }
  return reply.data;
}

/**
 * The helper half of settlePanes: reads one PTY from its start until it has printed anything besides
 * cursor position queries, answering each query. For runs that keep no reader on their PTYs.
 */
async function settleHelperPty(connection, token, target, timeoutMs = 30_000) {
  const scan = cursorQueryScanner();
  const report = Buffer.from(CURSOR_POSITION_REPORT, 'utf8').toString('base64');
  const deadline = Date.now() + timeoutMs;
  let cursor = '0';
  let bytes = 0;
  let queries = 0;
  while (bytes <= queries * CURSOR_POSITION_QUERY.length) {
    if (Date.now() >= deadline) {
      throw new UnverifiedError('PANE_SILENT', `pty ${target} printed ${bytes} B (${queries} cursor queries) and nothing else within ${timeoutMs} ms`);
    }
    const page = await helperCall(connection, token, 'pty.read', { target, cursor, waitMs: 1000 }, 15_000);
    for (const chunk of page?.chunks ?? []) {
      const chunkBytes = Buffer.from(chunk.data ?? '', 'base64');
      bytes += chunkBytes.length;
      const found = scan(chunkBytes);
      queries += found;
      for (let query = 0; query < found; query += 1) await helperCall(connection, token, 'pty.write', { target, data: report });
    }
    cursor = String(page?.cursor ?? cursor);
  }
  return queries;
}

/**
 * WKWebView keeps the devUrl origin's localStorage per user, not per HOME, so on macOS a debug GUI
 * inherits what any earlier debug run stored there. Two of those break the scenario: a stored
 * project list wins over the seeded session_state.json (App.tsx mergeRecoveredProjectBootstrap),
 * and a feature tip dialog that native panes yield to hides every pane. The served index drops the
 * stored projects (and their pre-rename keys) and turns feature tips off, as a fresh profile that
 * never schedules a tip would behave.
 */
export function seedPerfGateStorage(html) {
  const keys = ['projects', 'active-project'].flatMap((key) => ['ferryx', 'rorca', 'orca'].map((prefix) => `${prefix}.${key}`));
  const settings = 'ferryx.settings.general';
  const script = '<script>try{'
    + `for(const k of ${JSON.stringify(keys)})localStorage.removeItem(k);`
    + `let g={};try{g=JSON.parse(localStorage.getItem(${JSON.stringify(settings)})||'{}')||{}}catch(e){}`
    + `localStorage.setItem(${JSON.stringify(settings)},JSON.stringify({...g,featureTipsEnabled:false}))`
    + '}catch(e){}</script>';
  const head = html.indexOf('<head>');
  return head === -1 ? script + html : html.slice(0, head + 6) + script + html.slice(head + 6);
}

/**
 * Serves a built frontend at the debug GUI's devUrl (127.0.0.1:5173) with SPA fallback. The index
 * carries the dismissed first-run state, as in every native QA run: off macOS the auto-opened
 * welcome wizard is a yielding dialog, so no restored pane would ever attach a native surface.
 */
function serveDist(dir) {
  const root = path.resolve(dir);
  const index = path.join(root, 'index.html');
  const seededIndex = seedPerfGateStorage(seedFirstRunState(readFileSync(index, 'utf8')));
  return Bun.serve({
    hostname: '127.0.0.1',
    port: 5173,
    fetch(request) {
      const pathname = decodeURIComponent(new URL(request.url).pathname);
      const file = path.resolve(root, `.${pathname}`);
      if (file !== index && isInside(file, root) && existsSync(file) && statSync(file).isFile()) return new Response(Bun.file(file));
      return new Response(seededIndex, { headers: { 'content-type': 'text/html; charset=utf-8' } });
    },
  });
}

// ---------------------------------------------------------------------------------------------
// gui seeding
// ---------------------------------------------------------------------------------------------

/**
 * session_state.json with one shell tab per backend session, bound to the daemon epoch, exactly the
 * shape scripts/qa/daemon-lifetime/scenarios/q14.mjs seeds. `perfGateSeed` is a marker the GUI's
 * serializer never writes, so a re-save without it (and with every backend id) proves the GUI
 * restored this workspace.
 */
export function guiSessionState({ workspaceId, repoRoot, backendIds, daemonEpoch, seed, now, split = false, incarnations = new Map() }) {
  const panes = backendIds.map((backendSessionId, index) => ({ localSessionId: `perf-pane-${index}`, backendSessionId }));
  const tabs = panes.map((pane, index) => ({ id: `perf-tab-${index}`, label: 'shell', sessionId: pane.localSessionId }));
  const terminalSessions = Object.fromEntries(panes.map((pane) => [pane.localSessionId, {
    sessionId: pane.localSessionId,
    localSessionId: pane.localSessionId,
    backendSessionId: pane.backendSessionId,
    cwd: repoRoot,
    worktreePath: repoRoot,
    createdAt: now,
    daemonEpoch: String(daemonEpoch),
    // Without the live incarnation the GUI restores the pane as "reconnecting" and never admits
    // its native attach (sessionPersistence.ts), so no pane would ever render.
    incarnation: incarnations.get(pane.backendSessionId) ?? null,
    processState: 'running',
  }]));
  return {
    version: 2,
    timestamp: now,
    activeWorkspaceId: workspaceId,
    workspaces: {
      [workspaceId]: {
        workspaceId,
        repoRoot,
        target: { kind: 'local' },
        worktrees: [{ path: repoRoot, branch: '', head: '', isMain: true, isLocked: false }],
        activeWorktreePath: repoRoot,
        layout: split && tabs.length > 1
          // Two tabs side by side stay visible; every other tab is hidden behind them.
          ? { tabs, activeTabId: tabs[0].id, splitMode: 'horizontal', primaryTabId: tabs[0].id, secondaryTabId: tabs[1].id }
          : { tabs, activeTabId: tabs[0]?.id ?? null, splitMode: 'none', primaryTabId: tabs[0]?.id ?? null, secondaryTabId: null },
        terminalSessions,
        perfGateSeed: seed,
      },
    },
  };
}

/**
 * Shows tab `index` through the QA `activate-tab` control and waits for the product's receipt
 * that the tab's pane attached a native surface. `search` queries are answered in the receipt;
 * `memory` adds every native terminal's memory as it stood before the tab was shown.
 */
export async function activateGuiTab({ dir, runId, operationId, index, sessionIds, guiEntry, search, memory = false, timeoutMs = 30_000 }) {
  const receipts = path.join(dir, 'activate-tab.receipt.jsonl');
  writeFileSync(path.join(dir, 'activate-tab.request.json'), JSON.stringify({
    runId, operationId, tabId: `perf-tab-${index}`, backendSessionId: sessionIds[index], ...(search ? { search } : {}), ...(memory ? { memory } : {}),
  }));
  const deadline = Date.now() + timeoutMs;
  let receipt = null;
  while (!receipt && Date.now() < deadline) {
    if (guiEntry.exited) throw new ProcessGoneError(`gui exited while activating tabs (${guiEntry.exitCode})`);
    let text = '';
    try { text = readFileSync(receipts, 'utf8'); } catch { /* not written yet */ }
    receipt = text.split('\n').filter(Boolean).map((line) => JSON.parse(line)).find((line) => line.operationId === operationId) ?? null;
    if (!receipt) await sleep(100);
  }
  if (!receipt?.attached) {
    throw new UnverifiedError('GUI_TAB_NOT_ATTACHED', `tab perf-tab-${index} did not attach: ${JSON.stringify(receipt)}`);
  }
  return receipt;
}

/**
 * Activates every seeded tab in turn and then returns to the split of tabs 0 and 1. `onShown(index)`
 * runs while each tab that ends up hidden (all but 0 and 1) is the shown one. Returns the number of
 * tabs shown and then hidden again.
 */
export async function cycleGuiTabs({ dir, runId, sessionIds, guiEntry, onShown = null, timeoutMs = 30_000 }) {
  const order = [...sessionIds.keys(), 0, 1];
  for (const [step, index] of order.entries()) {
    await activateGuiTab({ dir, runId, operationId: `${runId}-activate-${step}`, index, sessionIds, guiEntry, timeoutMs });
    if (onShown && step === index && index >= 2) await onShown(index);
  }
  return Math.max(0, sessionIds.length - 2);
}

/** The line `seq` prints as line `n` of a pane's shown output (see printWhileShown). */
export function shownOutputLine(n) {
  return `perf-gate shown line ${String(n).padStart(7, '0')} ${'y'.repeat(40)}`;
}

/**
 * Makes one pane print `lines` numbered lines and resolves once the daemon's replay history of
 * that pane holds the end marker, so the output went through the pane while it was the shown tab.
 * The marker is printed by printf from a format, so the echoed command line never contains it.
 */
async function printWhileShown({ endpoint, pid, data, sessionId, lines, timeoutMs = 120_000 }) {
  const marker = `PERFGATE_SHOWN_DONE_${sessionId.slice(0, 8)}`;
  const format = shownOutputLine(0).replace(/0+ /, '%07g ');
  const command = `seq -f '${format}' 1 ${lines}; printf 'PERFGATE_SHOWN_%s_%s\\n' DONE ${sessionId.slice(0, 8)}\r`;
  const reply = await data.call({ type: 'write', sessionId, data: Buffer.from(command).toString('base64') });
  if (reply?.type !== 'writeOk') throw new UnverifiedError('OUTPUT_WRITE_FAILED', `write ${sessionId}: ${JSON.stringify(reply).slice(0, 200)}`);
  const deadline = Date.now() + timeoutMs;
  let tail = '';
  while (Date.now() < deadline) {
    const reader = await connectJsonLines(endpoint, 15_000, 30_000);
    try {
      await handshakeWith(reader, pid);
      const attached = await reader.call({ type: 'attach', sessionId, afterSequence: 0 });
      if (attached?.type !== 'attachOk') throw new UnverifiedError('OUTPUT_SUBSCRIBE_FAILED', `attach ${sessionId}: ${JSON.stringify(attached).slice(0, 300)}`);
      tail = Buffer.from(attached.history ?? '', 'base64').toString('latin1').slice(-4096);
    } finally {
      reader.close();
    }
    if (tail.includes(marker)) return;
    await sleep(500);
  }
  throw new UnverifiedError('SHOWN_OUTPUT_UNSEEN', `${sessionId} did not print ${lines} lines within ${timeoutMs} ms; history ends ${JSON.stringify(tail.slice(-300))}`);
}

/** True once the GUI has re-saved the seeded workspace: marker gone, every backend id present. */
export function guiRestoreProven(text, backendIds, seed) {
  if (typeof text !== 'string' || !text.includes('"timestamp"') || text.includes(seed)) return false;
  return backendIds.every((id) => text.includes(id));
}

// ---------------------------------------------------------------------------------------------
// run
// ---------------------------------------------------------------------------------------------

function tunnelSidecarKey(file) {
  try {
    const stat = statSync(file);
    return `${stat.mtimeMs}:${stat.ino}:${stat.size}`;
  } catch {
    return null;
  }
}

async function harnessGitSha() {
  const result = await runCommand(['git', '-C', REPO_ROOT, 'rev-parse', 'HEAD'], { timeoutMs: 5000 });
  return result.status === 0 ? result.stdout.trim() : null;
}

/** The measured binary as `{ path, sha256 }`: identifies exactly what a baseline measured. */
async function binInfo(file) {
  const hasher = new Bun.CryptoHasher('sha256');
  for await (const chunk of Bun.file(file).stream()) hasher.update(chunk);
  return { path: file, sha256: hasher.digest('hex') };
}

/**
 * Sessions of `ids` that are still a running PTY: listed by describeLiveSessions, reader open, and
 * (where it can be probed) the child shell alive. A session whose shell died costs nothing, so an
 * idle run that lost it would look cheaper than the workload it claims.
 */
export function liveSessionCount(described, ids, isAlive = () => true) {
  return (described?.sessions ?? []).filter((session) => ids.includes(session.backendId)
    && session.readerOpen !== false
    && (session.localChildPid === null || session.localChildPid === undefined || isAlive(session.localChildPid))).length;
}

/**
 * PTYs of `targets` that the helper's `pty.list` still reports as running. A target is a TargetRef
 * object (`{hostId, ownerId, ...}`), so it is matched by value: a fresh reply never holds the same
 * object the spawn reply did.
 */
export function helperPtysHeld(listed, targets) {
  const key = (target) => JSON.stringify(Object.entries(target ?? {}).sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0)));
  const wanted = new Set(targets.map(key));
  return (Array.isArray(listed) ? listed : []).filter((pty) => wanted.has(key(pty?.target)) && pty.exited !== true).length;
}

/** Backend ids of `ids` that a GUI session_state.json still holds as panes. */
export function guiPanesHeld(text, ids) {
  return typeof text === 'string' ? ids.filter((id) => text.includes(id)).length : 0;
}

/**
 * What the workload lost between setup and the end of the window, as readable strings (empty = all
 * there). `expected` and `got` share keys: liveSessions, keeperOwned, helperPtys, guiPanes; a key
 * missing from `expected` is not part of this scenario.
 */
export function workloadShortfall(expected, got) {
  const short = [];
  for (const [key, want] of Object.entries(expected)) {
    const have = got?.[key];
    if (!(Number.isInteger(have) && have >= want)) short.push(`${key} ${have ?? 'unknown'}/${want}`);
  }
  return short;
}

function pidAlive(pid) {
  try {
    process.kill(pid, 0);
    return true;
  } catch (error) {
    return error?.code === 'EPERM';
  }
}

async function main(argv = process.argv.slice(2)) {
  const options = parseGateArgs(argv);
  if (options.help) {
    const text = readFileSync(fileURLToPath(import.meta.url), 'utf8').split('\n');
    console.log(text.slice(1, text.findIndex((line) => line.startsWith('import'))).map((line) => line.replace(/^\/\/ ?/, '')).join('\n'));
    return 0;
  }
  const platform = process.platform;
  const baseline = options.compare ? JSON.parse(readFileSync(path.resolve(options.compare), 'utf8')) : null;
  if (baseline) {
    const mismatches = baselineMismatches(baseline, {
      platform: `${platform}-${process.arch}`,
      scenario: options.scenario,
      params: {
        sessions: options.sessions,
        minutes: options.minutes,
        bytesPerTick: options.bytesPerTick,
        gridViewers: options.gridViewers,
        keeper: options.keeper,
        ptys: options.scenario === 'helper' ? options.ptys : undefined,
        dagSubs: options.scenario === 'helper' ? options.dagSubs : undefined,
      },
    });
    if (mismatches.length > 0) {
      throw new GuardError(`--compare baseline is not comparable with this run: ${mismatches.join('; ')}`);
    }
  }
  const runId = `pg-${Date.now().toString(36)}-${process.pid}`;
  // Short root: unix socket paths are capped at 103 bytes and macOS os.tmpdir() is long.
  // Elsewhere os.tmpdir() stays, so a host that points TMPDIR away from /tmp is honoured.
  const root = mkdtempSync(path.join(platform === 'darwin' ? '/tmp' : os.tmpdir(), `pg-${options.scenario}-`));
  const layout = ensureLayout(assertIsolated(makeLayout(root)));
  const outDir = path.resolve(options.out);
  if (isInside(outDir, root)) throw new GuardError(`--out ${outDir} is inside the temp root ${root}`);
  mkdirSync(outDir, { recursive: true });
  // Grid viewers need the gateway on a free port: the fixed default can be held by a real
  // Ferryx on the host. Only a local-split-qa daemon honours the override.
  const gridPort = options.gridViewers > 0 ? freeLoopbackPort() : null;
  const childEnv = isolatedChildEnv(layout, runId, process.env, {
    FERRYX_KEEPER_OWNERSHIP: options.keeper === 'on' ? 'enabled' : 'disabled',
    FERRYX_QA_ISOLATED: '1',
    ...(gridPort ? { FERRYX_QA_GATEWAY_PORT: String(gridPort) } : {}),
  }, 'perfgate');
  // --gui-cycle-tabs drives the GUI through the private QA channel (local-split-qa builds only).
  // lib.rs qa_primary_window_profile only accepts an existing `<profile>/<runId>/barriers` dir.
  const qaBarrierDir = options.guiCycleTabs ? path.join(root, runId, 'barriers') : null;
  if (qaBarrierDir) {
    mkdirSync(qaBarrierDir, { recursive: true });
    // With the channel active, every native attach also writes its QA receipts: they need the
    // operation nonce and the profile's receipts dir, or the attach fails with IO_ERROR
    // (qa_barrier.rs append_native_binding_persisted).
    mkdirSync(path.join(root, runId, 'receipts'), { recursive: true });
    childEnv.FERRYX_QA_BARRIER_DIR = qaBarrierDir;
    childEnv.FERRYX_QA_RUN_ID = runId;
    childEnv.FERRYX_QA_OPERATION_ID = `${runId}-gui`;
  }
  for (const key of ['FERRYX_RUNTIME_DIR', 'FERRYX_DATA_DIR', 'FERRYX_SESSION_DIR', 'HOME', 'TMPDIR']) {
    if (!isInside(childEnv[key], root)) throw new GuardError(`${key} escaped the temp root`);
  }

  const result = {
    schemaVersion: RESULT_SCHEMA_VERSION,
    scenario: options.scenario,
    platform: `${platform}-${process.arch}`,
    // The commit the measured binaries were built from (--bin-git-sha); the harness checkout is
    // recorded separately, and params.bins carries each binary's sha256.
    gitSha: options.binGitSha,
    harnessGitSha: await harnessGitSha(),
    params: {
      sessions: options.sessions,
      minutes: options.minutes,
      bytesPerTick: options.bytesPerTick,
      gridViewers: options.gridViewers,
      keeper: options.keeper,
      ptys: options.scenario === 'helper' ? options.ptys : undefined,
      dagSubs: options.scenario === 'helper' ? options.dagSubs : undefined,
      sampleMs: options.sampleMs,
      binSourceDir: options.binSourceDir,
      bins: {},
    },
    processes: {},
    tunnelSidecarWrites: null,
    outBytes: 0,
    coverage: {},
    verdict: null,
    exitCode: null,
    errors: [],
    notes: [],
    startedAt: new Date().toISOString(),
    endedAt: null,
  };

  const spawned = []; // { role, child, exitCode, exited }
  let frontend = null;
  const connections = [];
  let keeperConnection = null;
  let keeperProof = null;
  let sampler = null;
  let stopping = false;
  let tornDown = null;
  const logs = {};

  const spawnRole = (role, file, args, { captureStdout = false } = {}) => {
    const stdout = createWriteStream(path.join(layout.logs, `${role}.stdout.log`), { flags: 'a' });
    const stderr = createWriteStream(path.join(layout.logs, `${role}.stderr.log`), { flags: 'a' });
    const child = spawn(file, args, { env: childEnv, cwd: layout.root, stdio: ['ignore', 'pipe', 'pipe'] });
    const entry = { role, child, exitCode: null, exited: false, tail: '', errTail: '', stdout, stderr };
    child.stdout.on('data', (chunk) => {
      if (captureStdout) entry.tail = (entry.tail + chunk.toString('utf8')).slice(-16_384);
      stdout.write(chunk);
    });
    child.stderr.on('data', (chunk) => {
      // Kept because the root (and its logs) is removed at teardown: a role that dies must say why.
      entry.errTail = (entry.errTail + chunk.toString('utf8')).slice(-4_096);
      stderr.write(chunk);
    });
    child.once('exit', (code, signal) => { entry.exited = true; entry.exitCode = code ?? signal; });
    child.once('error', (error) => { entry.exited = true; entry.exitCode = String(error?.message ?? error); });
    spawned.push(entry);
    if (!child.pid) throw new ProcessGoneError(`${role} could not be started: ${file}`);
    return entry;
  };

  /** Stops everything this run started, sweeps the root's process tree and removes the root. */
  const teardown = async () => {
    if (tornDown) return tornDown;
    tornDown = (async () => {
      stopping = true;
      if (sampler) await sampler.stop().catch(() => {});
      if (frontend) frontend.stop(true);
      for (const connection of connections) { try { connection.close(); } catch { /* closed */ } }
      if (keeperConnection) {
        result.notes.push(`keeper shutdown: ${JSON.stringify(await requestKeeperShutdown(keeperConnection, { proof: keeperProof, layout }))}`);
        keeperConnection.close();
      }
      // Windows never reparents an orphan, so a root's descendants (ConPTY hosts, session shells,
      // their children) are read while the roots are alive, the trees are killed with
      // `taskkill /T /F`, and the snapshot is checked afterwards (pid + creation time).
      let windowsTree = [];
      if (platform === 'win32') {
        const roots = spawned.filter((entry) => !entry.exited).map((entry) => entry.child.pid);
        windowsTree = descendantsOf(await windowsProcessTable(), roots);
        for (const pid of roots) await runCommand(['taskkill', '/PID', String(pid), '/T', '/F'], { timeoutMs: 15_000 });
      }
      const order = ['gui', 'helper', 'daemon', 'keeper'];
      const entries = [...spawned].sort((a, b) => order.indexOf(a.role) - order.indexOf(b.role));
      for (const entry of entries) {
        if (entry.exited) continue;
        entry.child.kill('SIGTERM');
        const deadline = Date.now() + 5000;
        while (!entry.exited && Date.now() < deadline) await sleep(50);
        if (!entry.exited) {
          entry.child.kill('SIGKILL');
          const hard = Date.now() + 2000;
          while (!entry.exited && Date.now() < hard) await sleep(50);
        }
      }
      for (const entry of spawned) { entry.stdout.end(); entry.stderr.end(); }
      if (platform === 'win32' && windowsTree.length > 0) {
        for (let pass = 0; pass < 3; pass += 1) {
          const alive = windowsSurvivors(windowsTree, await windowsProcessTable());
          if (alive.length === 0) break;
          if (pass === 2) {
            result.errors.push(`teardown: processes survived taskkill: ${alive.map((row) => `${row.comm}(${row.pid})`).join(', ')}`);
            break;
          }
          for (const row of alive) await runCommand(['taskkill', '/PID', String(row.pid), '/T', '/F'], { timeoutMs: 15_000 });
          result.notes.push(`teardown pass ${pass}: killed leftover ${alive.map((row) => `${row.comm}(${row.pid})`).join(', ')}`);
          await sleep(500);
        }
        result.notes.push(`teardown: swept ${windowsTree.length} descendant process(es) of the spawned roots`);
      }
      // Direct children the samplers saw (session shells, helper PTYs) and anything whose command
      // line names this run's unique root. Both are ours: the root path is random and private.
      if (platform !== 'win32') {
        const known = new Map();
        for (const state of sampler?.roles.values() ?? []) for (const [pid, comm] of state.children) known.set(pid, comm);
        // A zombie (stat Z) has already exited; it only waits for a parent that reaps. Orphans are
        // reparented to pid 1, and a container whose pid 1 never reaps keeps them forever, so they
        // are noted, never signalled, and never counted as survivors.
        const zombies = new Set();
        for (let pass = 0; pass < 3; pass += 1) {
          const table = await runCommand(['ps', '-A', '-o', 'pid=,ppid=,stat=,comm=,command='], { timeoutMs: 5000 });
          const leftovers = [];
          for (const line of table.stdout.split('\n')) {
            const match = /^\s*(\d+)\s+(\d+)\s+(\S+)\s+(\S+)\s+(.*)$/.exec(line);
            if (!match) continue;
            const pid = Number(match[1]);
            if (pid === process.pid) continue;
            const mine = match[5].includes(root) || (known.has(pid) && known.get(pid) === match[4]);
            if (!mine) continue;
            if (match[3].startsWith('Z')) zombies.add(`${match[4]}(${pid}) ppid ${match[2]}`);
            else leftovers.push({ pid, comm: match[4] });
          }
          if (leftovers.length === 0) break;
          if (pass === 2) {
            result.errors.push(`teardown: processes survived SIGKILL: ${leftovers.map((l) => `${l.comm}(${l.pid})`).join(', ')}`);
            break;
          }
          for (const leftover of leftovers) { try { process.kill(leftover.pid, pass === 0 ? 'SIGHUP' : 'SIGKILL'); } catch { /* gone */ } }
          result.notes.push(`teardown pass ${pass}: signalled leftover ${leftovers.map((l) => `${l.comm}(${l.pid})`).join(', ')}`);
          await sleep(500);
        }
        if (zombies.size > 0) result.notes.push(`teardown: exited but unreaped by their parent (zombie): ${[...zombies].join(', ')}`);
      }
      for (const file of readdirSync(layout.logs)) logs[file] = path.join(layout.logs, file);
      // A GUI whose frontend was built with VITE_SWITCH_DEBUG=1 traces surface attach decisions
      // into its TMPDIR, which is removed with the root below.
      const switchDebugLog = path.join(layout.tmp, 'ferryx-switch-debug.jsonl');
      if (existsSync(switchDebugLog)) logs['gui.switch-debug.jsonl'] = switchDebugLog;
      if (result.exitCode !== 0) {
        mkdirSync(path.join(outDir, 'logs'), { recursive: true });
        for (const [file, from] of Object.entries(logs)) { try { copyFileSync(from, path.join(outDir, 'logs', file)); } catch { /* best effort */ } }
      }
      try { rmSync(root, { recursive: true, force: true }); } catch (error) { result.errors.push(`root not removed: ${error.message}`); }
    })();
    return tornDown;
  };

  // The first verdict wins: an interrupt that lands mid-run must not be rewritten by the sampling
  // loop noticing, a moment later, that teardown stopped the processes it was measuring.
  let finishing = null;
  const finish = (exitCode, verdict) => {
    finishing ??= (async () => {
      result.exitCode = exitCode;
      result.verdict = verdict;
      const errorsBefore = result.errors.length;
      await teardown();
      // A passing run that could not clean up after itself (a survivor, a root it could not remove)
      // did not leave the host as it found it, so it cannot claim a pass.
      if (result.exitCode === 0 && result.errors.length > errorsBefore) {
        result.exitCode = 4;
        result.verdict = 'unverified';
      }
      result.endedAt = new Date().toISOString();
      writeFileSync(path.join(outDir, 'result.json'), `${JSON.stringify(result, null, 2)}\n`);
      return result.exitCode;
    })();
    return finishing;
  };

  const handlers = {};
  for (const signal of Object.keys(SIGNAL_EXIT)) {
    handlers[signal] = () => {
      if (stopping) return;
      result.errors.push(`interrupted by ${signal}`);
      console.log(`INTERRUPTED ${signal}: stopping spawned processes and removing ${root}`);
      finish(SIGNAL_EXIT[signal], 'interrupted').then((code) => process.exit(code), () => process.exit(SIGNAL_EXIT[signal]));
    };
    process.on(signal, handlers[signal]);
  }

  const roles = new Map();
  let sessionIds = [];
  const sessionIncarnations = new Map();
  let data = null;
  let helper = null;
  let guiSessionFile = null;
  // Windows has no signal-0 probe for a ConPTY child; there the reader state is the liveness proof.
  const sessionPidProbe = platform === 'win32' ? () => true : pidAlive;
  // Output the workload really produced, counted where a GUI would see it: bytes of every
  // `output` frame a daemon subscriber receives, or of every chunk the helper's `pty.read`
  // returns. Write acknowledgements prove only that a command was typed.
  const observed = { bytes: 0, gaps: 0, readerErrors: 0, cursorReports: 0 };
  // The GUI is the terminal in the gui scenario and answers its panes itself.
  const answersCursor = options.scenario !== 'gui';
  const cursorReport = Buffer.from(CURSOR_POSITION_REPORT, 'utf8').toString('base64');
  try {
    // ---- processes -------------------------------------------------------------------------
    if (options.scenario === 'helper') {
      result.params.bins.helper = await binInfo(options.helperBin);
      const helperRoot = path.join(layout.root, 'helper');
      const entry = spawnRole('helper', options.helperBin, ['daemon', '--root', helperRoot, '--host-id', 'perf-gate'], { captureStdout: true });
      const deadline = Date.now() + 30_000;
      const endpointFile = path.join(helperRoot, 'endpoint.json');
      while (Date.now() < deadline && !(entry.tail.includes('"ready"') && existsSync(endpointFile))) {
        if (entry.exited) throw new ProcessGoneError(`helper exited before ready (${entry.exitCode})`);
        await sleep(100);
      }
      if (!existsSync(endpointFile)) throw new UnverifiedError('HELPER_NOT_READY', 'no ready event / endpoint.json within 30 s');
      const endpoint = JSON.parse(readFileSync(endpointFile, 'utf8'));
      if (endpoint.pid !== entry.child.pid) {
        throw new UnverifiedError('HELPER_NOT_ISOLATED', `endpoint pid ${endpoint.pid} is not the helper we started (${entry.child.pid})`);
      }
      const control = await connectFramed(endpoint.address);
      connections.push(control);
      await helperCall(control, endpoint.token, 'handshake');
      // --dag-dirs projects, each with a DAG runs dir (dag/paths.rs: <project>/.omo/senpi-task/dag/runs).
      const dagProjects = [];
      for (let index = 0; index < options.dagDirs; index += 1) {
        const id = index === 0 ? HELPER_PROJECT_ID : `${HELPER_PROJECT_ID}-${index + 1}`;
        const projectPath = index === 0 ? layout.project : path.join(layout.root, `project-${index + 1}`);
        const runs = path.join(projectPath, '.omo', 'senpi-task', 'dag', 'runs');
        mkdirSync(runs, { recursive: true });
        writeFileSync(path.join(runs, 'perf-run-1.json'), JSON.stringify({ id: 'perf-run-1', status: 'done' }));
        await helperCall(control, endpoint.token, 'project.register', { id, path: projectPath });
        dagProjects.push(id);
      }
      const targets = [];
      for (let index = 0; index < options.ptys; index += 1) {
        const spawnedPty = await helperCall(control, endpoint.token, 'pty.spawn', {
          projectId: HELPER_PROJECT_ID, cols: 120, rows: 40, clientRequestId: `${runId}-pty-${index}`,
        });
        targets.push(spawnedPty.target);
      }
      for (let index = 0; index < options.dagSubs; index += 1) {
        const connection = await connectFramed(endpoint.address);
        connections.push(connection);
        const frame = await helperCall(connection, endpoint.token, 'dag.subscribe', { projectId: dagProjects[index % dagProjects.length] });
        const subscriptionId = frame?.subscriptionId;
        if (!subscriptionId) throw new UnverifiedError('HELPER_DAG_FAILED', `dag.subscribe frame ${JSON.stringify(frame)}`);
        // The bridge's long-poll: one dag.next in flight per subscription for the whole run.
        (async () => {
          while (!stopping) {
            try { await helperCall(connection, endpoint.token, 'dag.next', { subscriptionId, waitMs: 10_000 }, 20_000); } catch { return; }
          }
        })();
      }
      if (options.bytesPerTick > 0) {
        // One long-polling reader per PTY on its own connection, as the GUI bridge reads.
        for (const target of targets) {
          const reader = await connectFramed(endpoint.address);
          connections.push(reader);
          const cursorQueries = cursorQueryScanner();
          (async () => {
            let cursor = '0';
            while (!stopping) {
              let page;
              try {
                page = await helperCall(reader, endpoint.token, 'pty.read', { target, cursor, waitMs: 1000 }, 15_000);
              } catch {
                if (!stopping) observed.readerErrors += 1;
                return;
              }
              for (const chunk of page?.chunks ?? []) {
                const bytes = Buffer.from(chunk.data ?? '', 'base64');
                observed.bytes += bytes.length;
                for (let query = cursorQueries(bytes); answersCursor && query > 0; query -= 1) {
                  try {
                    await helperCall(control, endpoint.token, 'pty.write', { target, data: cursorReport });
                    observed.cursorReports += 1;
                  } catch {
                    if (!stopping) observed.readerErrors += 1;
                  }
                }
              }
              if (page?.gap) observed.gaps += 1;
              cursor = String(page?.cursor ?? cursor);
            }
          })();
        }
      } else if (answersCursor) {
        for (const target of targets) observed.cursorReports += await settleHelperPty(control, endpoint.token, target);
      }
      helper = { control, token: endpoint.token, targets };
      result.params.helperPtys = targets.length;
      result.params.helperDagSubs = options.dagSubs;
      result.params.helperDagDirs = options.dagDirs;
      roles.set('helper', { pid: entry.child.pid, name: path.basename(options.helperBin, EXE), entry });
    } else {
      result.params.bins.daemon = await binInfo(options.daemonBin);
      let daemonBin = options.daemonBin;
      if (options.keeper === 'on') {
        result.params.bins.keeper = await binInfo(options.keeperBin);
        const keeperEntry = spawnRole('keeper', options.keeperBin, keeperArgv(layout.keeperSocket));
        const deadline = Date.now() + 15_000;
        while (Date.now() < deadline && !keeperProof) {
          if (keeperEntry.exited) throw new ProcessGoneError(`keeper exited before HELLO (${keeperEntry.exitCode})`);
          if (existsSync(layout.keeperSocket)) {
            try {
              keeperConnection = await connectKeeper(layout.keeperSocket);
              const hello = await keeperHello(keeperConnection, keeperEntry.child.pid);
              keeperProof = { pid: hello.pid, spawnedPid: keeperEntry.child.pid, socketPath: layout.keeperSocket };
            } catch (error) {
              if (keeperConnection) { keeperConnection.close(); keeperConnection = null; }
              if (!/timed out connecting|ECONNREFUSED|ENOENT/.test(String(error?.message))) throw error;
            }
          }
          if (!keeperProof) await sleep(100);
        }
        if (!keeperProof) throw new UnverifiedError('KEEPER_UNREACHABLE', 'keeper never answered HELLO with the pid we spawned');
        daemonBin = stageSoakDaemon(layout, options.daemonBin, options.keeperBin, platform, options.binSourceDir);
        roles.set('keeper', { pid: keeperEntry.child.pid, name: path.basename(options.keeperBin, EXE), entry: keeperEntry });
      }
      const daemonEntry = spawnRole('daemon', daemonBin, daemonArgv(), { captureStdout: true });
      const connected = await connectDaemon({
        layout,
        pid: daemonEntry.child.pid,
        readStdout: () => daemonEntry.tail,
        isGone: () => daemonEntry.exited,
        platform,
      });
      connections.push(connected.control, connected.data);
      data = connected.data;
      await registerWorkspace(data, WORKSPACE_ID, layout.project);
      for (let index = 0; index < options.sessions; index += 1) {
        sessionIds.push(await spawnSession(data, {
          clientRequestId: `${runId}-spawn-${index}`, workspaceId: WORKSPACE_ID, cwd: layout.project, label: `${index + 1}/${options.sessions}`,
          incarnations: sessionIncarnations,
        }));
      }
      if (options.guiPrefillLines > 0) {
        // Each shell prints a numbered history first, so every pane holds real scrollback.
        const command = `seq -f 'perf-gate prefill line %06g ${'x'.repeat(40)}' 1 ${options.guiPrefillLines}\r`;
        for (const sessionId of sessionIds) {
          await data.call({ type: 'write', sessionId, data: Buffer.from(command).toString('base64') });
        }
        result.params.guiPrefillLines = options.guiPrefillLines;
      }
      const live = liveSessionCount(await data.call({ type: 'describeLiveSessions' }), sessionIds, sessionPidProbe);
      result.params.liveSessions = live;
      if (live !== options.sessions) {
        throw new UnverifiedError('SESSIONS_NOT_LIVE', `${live}/${options.sessions} spawned sessions are live`);
      }
      if (keeperConnection) {
        const owned = (await keeperOwnership(keeperConnection)).length;
        result.params.keeperOwnedSessions = owned;
        if (owned < options.sessions) {
          throw new UnverifiedError('KEEPER_ROUTING_UNVERIFIED', `keeper owns ${owned}/${options.sessions} sessions`);
        }
      }
      roles.set('daemon', { pid: daemonEntry.child.pid, name: path.basename(daemonBin, EXE), entry: daemonEntry });
      if (options.gridViewers > 0) {
        if (sessionIds.length !== 1 || options.scenario !== 'busy') {
          throw new GuardError('--grid-viewers requires busy --sessions 1');
        }
        const configured = await data.call({ type: 'remoteConfigure', config: { mode: 'localNetwork', port: 0, allowControl: true } });
        if (configured.type !== 'remoteConfigureOk') {
          throw new GuardError(`grid gateway configuration failed: ${JSON.stringify(configured)}`);
        }
        const status = await data.call({ type: 'remoteGetStatus' });
        if (!status.status?.isRunning || !status.status.boundAddress?.startsWith('127.0.0.1:')) {
          throw new GuardError('grid gateway did not bind loopback');
        }
        const base = `http://${status.status.boundAddress}`;
        const selected = await data.call({ type: 'remoteSetActiveSelection', selection: { workspaceId: WORKSPACE_ID, sessionId: sessionIds[0] } });
        if (selected.type !== 'remoteSetActiveSelectionOk') throw new GuardError('grid session selection failed');
        const code = await data.call({ type: 'remoteCreatePairingCode', permission: 'view' });
        const pairedResponse = await fetch(`${base}/api/v1/pair/exchange`, {
          method: 'POST', headers: { 'content-type': 'application/json' },
          body: JSON.stringify({ code: code.code, deviceName: 'L24 perf phone', installationId: runId }),
        });
        if (!pairedResponse.ok) throw new GuardError(`grid pairing failed: ${pairedResponse.status}`);
        const paired = await pairedResponse.json();
        const frames = Array(options.gridViewers).fill(0);
        result.params.gridFrames = frames;
        for (let viewer = 0; viewer < options.gridViewers; viewer += 1) {
          const target = `/api/v1/terminal/${encodeURIComponent(sessionIds[0])}`;
          const ticketResponse = await fetch(`${base}/api/v1/socket-ticket`, {
            method: 'POST', headers: { 'content-type': 'application/json', authorization: `Bearer ${paired.token}` },
            body: JSON.stringify({ target }),
          });
          if (!ticketResponse.ok) throw new GuardError(`grid ticket failed: ${ticketResponse.status}`);
          const ticket = await ticketResponse.json();
          const socket = new WebSocket(`${base.replace(/^http/, 'ws')}${target}?render=grid&ticket=${encodeURIComponent(ticket.ticket)}`);
          connections.push(socket);
          await new Promise((resolve, reject) => {
            const timer = setTimeout(() => reject(new GuardError('grid viewer did not receive initial frame')), 10_000);
            socket.addEventListener('error', () => { clearTimeout(timer); reject(new GuardError('grid socket failed')); }, { once: true });
            socket.addEventListener('message', (event) => {
              const frame = JSON.parse(event.data);
              if (frame.type === 'grid' || frame.type === 'gridDiff') {
                frames[viewer] += 1;
                clearTimeout(timer);
                resolve();
              }
            });
          });
        }
      }
      if (options.bytesPerTick > 0) {
        // An attach turns its connection into that one session's output stream (server.rs
        // pump_session_stream), so each session gets its own subscriber, as each GUI pane does.
        for (const sessionId of sessionIds) {
          const cursorQueries = cursorQueryScanner();
          const answerQueries = (bytes) => {
            for (let query = cursorQueries(bytes); answersCursor && query > 0; query -= 1) {
              data.call({ type: 'write', sessionId, data: cursorReport }).then(
                (reply) => { if (reply?.type === 'writeOk') observed.cursorReports += 1; else observed.readerErrors += 1; },
                () => { if (!stopping) observed.readerErrors += 1; },
              );
            }
          };
          const subscriber = await connectJsonLines(daemonEndpoint(layout, 'data', platform), 15_000, 30_000, (frame) => {
            if (frame.sessionId !== undefined && frame.sessionId !== sessionId) return;
            if (frame.type === 'output') {
              const bytes = frame.payload ?? Buffer.from(frame.data ?? '', 'base64');
              observed.bytes += frame.byteLength ?? bytes.length;
              answerQueries(bytes);
            } else if (frame.type === 'replayGap' || frame.type === 'gap') observed.gaps += 1;
          });
          connections.push(subscriber);
          await handshakeWith(subscriber, daemonEntry.child.pid);
          // As the GUI does: ask for binary frames; a daemon without binaryStreamV1 answers JSON.
          const attached = await subscriber.call({ type: 'attach', sessionId, afterSequence: 0, binaryOutput: true });
          if (attached?.type !== 'attachOk') {
            throw new UnverifiedError('OUTPUT_SUBSCRIBE_FAILED', `attach ${sessionId}: ${JSON.stringify(attached).slice(0, 300)}`);
          }
          // A query the pane sent before this attach is in the replayed history.
          answerQueries(Buffer.from(attached.history ?? '', 'base64'));
        }
      } else if (answersCursor) {
        observed.cursorReports += await settlePanes({
          endpoint: daemonEndpoint(layout, 'data', platform), pid: daemonEntry.child.pid, data, sessionIds,
        });
      }

      if (options.scenario === 'gui') {
        result.params.bins.gui = await binInfo(options.guiBin);
        const seed = `PERFGATESEED${Date.now().toString(36)}`;
        const sessionFile = path.join(layout.sessions, 'session_state.json');
        guiSessionFile = sessionFile;
        // The GUI registers the project by its canonical path (macOS /tmp is /private/tmp); a seeded
        // worktree path that differs makes it detach every restored pane as another worktree's.
        writeFileSync(sessionFile, JSON.stringify(guiSessionState({
          workspaceId: WORKSPACE_ID, repoRoot: realpathSync(layout.project), backendIds: sessionIds, daemonEpoch: connected.handshake.epoch, seed, now: Date.now(),
          incarnations: sessionIncarnations,
          split: options.guiCycleTabs,
        })));
        if (options.guiServeDist) {
          try {
            frontend = serveDist(options.guiServeDist);
          } catch (error) {
            throw new UnverifiedError('GUI_FRONTEND_UNAVAILABLE', `cannot serve ${options.guiServeDist} on 127.0.0.1:5173: ${error?.message ?? error}`);
          }
          result.params.guiServeDist = options.guiServeDist;
        }
        const guiEntry = spawnRole('gui', options.guiBin, []);
        const deadline = Date.now() + options.guiRestoreTimeoutS * 1000;
        let restored = false;
        while (Date.now() < deadline && !restored) {
          if (guiEntry.exited) throw new ProcessGoneError(`gui exited during restore (${guiEntry.exitCode})`);
          let text = null;
          try { text = readFileSync(sessionFile, 'utf8'); } catch { /* mid-rename */ }
          restored = guiRestoreProven(text, sessionIds, seed);
          if (!restored) await sleep(500);
        }
        if (!restored) {
          throw new UnverifiedError('GUI_PANES_UNVERIFIED', `the GUI did not re-save session_state.json with all ${sessionIds.length} seeded panes within ${options.guiRestoreTimeoutS} s`);
        }
        result.params.guiPanesRestored = sessionIds.length;
        if (qaBarrierDir) {
          // --gui-shown-output-lines: each pane that ends up hidden prints that many lines while it is
          // the shown tab, so its row caches and textures are populated before it is hidden.
          const onShown = options.guiShownOutputLines > 0
            ? (index) => printWhileShown({
              endpoint: daemonEndpoint(layout, 'data', platform), pid: daemonEntry.child.pid, data,
              sessionId: sessionIds[index], lines: options.guiShownOutputLines,
            })
            : null;
          result.params.guiShownThenHidden = await cycleGuiTabs({ dir: qaBarrierDir, runId, sessionIds, guiEntry, onShown });
          result.params.guiShownOutputLines = options.guiShownOutputLines;
          // Past HIDDEN_PANE_RELEASE_DELAY (60 s), so hidden panes have released before sampling.
          await sleep(options.guiHiddenSettleS * 1000);
          result.params.guiHiddenSettleS = options.guiHiddenSettleS;
        }
        roles.set('gui', { pid: guiEntry.child.pid, name: path.basename(options.guiBin, EXE), entry: guiEntry });
      }
    }

    // ---- settle ------------------------------------------------------------------------------
    // Startup work (shell init, the daemon's one-off probes and helpers) is not idle cost; the
    // child baseline and the first sample are taken once it is over.
    const settleUntil = Date.now() + options.settleS * 1000;
    while (Date.now() < settleUntil) {
      await sleep(Math.min(250, settleUntil - Date.now()));
      for (const state of roles.values()) {
        if (state.entry.exited) throw new ProcessGoneError(`${state.entry.role} exited while settling (${state.entry.exitCode})`);
      }
    }
    result.params.settleS = options.settleS;

    // ---- sampling window ---------------------------------------------------------------------
    sampler = new Sampler({ platform, roles, timeoutMs: options.samplerTimeoutMs, env: process.env });
    await sampler.start();
    const sidecar = path.join(layout.data, 'ssh_tunnel_runtimes.json');
    let sidecarKey = tunnelSidecarKey(sidecar);
    let sidecarWrites = 0;
    const ticks = Math.max(1, Math.round((options.minutes * 60_000) / options.sampleMs));
    const startedAt = Date.now();
    let writeFailures = 0;
    let writesOk = 0;
    const windowStart = { ...observed };
    let windowEnd = null;
    for (let tick = 0; tick <= ticks; tick += 1) {
      const due = startedAt + tick * options.sampleMs;
      while (Date.now() < due) {
        await sleep(Math.min(250, due - Date.now()));
        for (const state of roles.values()) {
          if (state.entry.exited) throw new ProcessGoneError(`${state.entry.role} exited mid-run (${state.entry.exitCode})`);
        }
      }
      await sampler.sampleAll();
      if (tick === ticks) windowEnd = { ...observed };
      if (options.scenario !== 'helper') {
        const key = tunnelSidecarKey(sidecar);
        if (key !== sidecarKey) sidecarWrites += 1;
        sidecarKey = key;
      }
      // Output is produced between samples, so the last sample closes the measured window.
      if (tick < ticks && options.bytesPerTick > 0) {
        if (helper) {
          const encoded = Buffer.from(`${outputCommand(options.bytesPerTick, platform)}\r`, 'utf8').toString('base64');
          for (const target of helper.targets) {
            try {
              await helperCall(helper.control, helper.token, 'pty.write', { target, data: encoded });
              writesOk += 1;
            } catch { writeFailures += 1; }
          }
        } else {
          for (const sessionId of sessionIds) {
            if (await writeOutputCommand(data, sessionId, options.bytesPerTick)) writesOk += 1;
            else writeFailures += 1;
          }
        }
      }
    }
    for (const state of roles.values()) {
      if (state.entry.exited) throw new ProcessGoneError(`${state.entry.role} exited mid-run (${state.entry.exitCode})`);
    }
    // ---- --gui-show-check: a pane hidden through the window comes back whole -----------------
    // Shows the first hidden tab again and asks the product's search for its first and last shown
    // lines: both must be found once each, so the pane kept its whole scrollback while hidden.
    if (options.guiShowCheck && qaBarrierDir && options.guiShownOutputLines > 0 && sessionIds.length > 2) {
      const queries = [shownOutputLine(1), shownOutputLine(options.guiShownOutputLines)];
      const receipt = await activateGuiTab({
        dir: qaBarrierDir, runId, operationId: `${runId}-show-check`, index: 2, sessionIds,
        guiEntry: roles.get('gui').entry, search: queries, memory: true,
      });
      const found = queries.map((query) => receipt.search?.find((entry) => entry.query === query)?.totalMatches ?? 0);
      result.params.guiShowCheck = { tab: 'perf-tab-2', search: receipt.search ?? null, elapsedMs: receipt.elapsedMs };
      // Each native terminal's memory after the window, before tab 2 is shown again.
      result.params.guiTerminalMemory = receipt.memory ?? null;
      if (found.some((count) => count !== 1)) {
        throw new UnverifiedError('GUI_SHOW_CHECK_FAILED', `shown-again pane search: ${JSON.stringify(receipt.search)}`);
      }
    }
    // ---- the workload is still all there at the end of the window ----------------------------
    // Live processes are not enough: shells that died, PTYs that exited or panes the GUI closed
    // make the run cheaper than the workload it reports, so anything short is unverified.
    const expected = {};
    const atEnd = {};
    if (helper) {
      expected.helperPtys = helper.targets.length;
      const listed = await helperCall(helper.control, helper.token, 'pty.list');
      atEnd.helperPtys = helperPtysHeld(listed, helper.targets);
    } else {
      expected.liveSessions = options.sessions;
      atEnd.liveSessions = liveSessionCount(await data.call({ type: 'describeLiveSessions' }), sessionIds, sessionPidProbe);
      if (keeperConnection) {
        expected.keeperOwned = options.sessions;
        atEnd.keeperOwned = (await keeperOwnership(keeperConnection)).length;
      }
      if (guiSessionFile) {
        expected.guiPanes = sessionIds.length;
        let text = null;
        try { text = readFileSync(guiSessionFile, 'utf8'); } catch { /* unreadable is a shortfall */ }
        atEnd.guiPanes = guiPanesHeld(text, sessionIds);
      }
    }
    result.params.workloadAtEnd = atEnd;
    if (options.gridViewers > 0 && !result.params.gridFrames.every((count) => count >= ticks)) {
      throw new UnverifiedError('GRID_OUTPUT_NOT_OBSERVED', `viewer frames ${JSON.stringify(result.params.gridFrames)}, workload ticks ${ticks}`);
    }
    const shortfall = workloadShortfall(expected, atEnd);
    if (shortfall.length > 0) {
      throw new UnverifiedError('WORKLOAD_SHRANK', `at the end of the window: ${shortfall.join(', ')}`);
    }
    await sampler.stop();
    result.tunnelSidecarWrites = options.scenario === 'helper' ? null : sidecarWrites;
    if (writeFailures > 0) result.errors.push(`${writeFailures} workload writes failed`);
    const requestedBytes = writesOk * options.bytesPerTick;
    result.outBytes = options.bytesPerTick > 0 ? windowEnd.bytes - windowStart.bytes : 0;
    result.output = {
      requestedBytes,
      observedBytes: result.outBytes,
      gaps: windowEnd.gaps - windowStart.gaps,
      readerErrors: observed.readerErrors,
      cursorReports: observed.cursorReports,
    };
    result.childWatch = {};
    for (const [role, state] of roles) {
      const children = sampler.childSummary(state);
      result.processes[role] = summarizeRole({
        samples: state.samples,
        wakeups: state.wake,
        childForks: children ? children.forks : null,
        childSpawnsLongLived: children ? children.longLived.length : null,
        outBytes: result.outBytes,
      });
      if (children) result.childWatch[role] = children;
      if (state.idlewPoints?.length >= 2) {
        const first = state.idlewPoints[0];
        const last = state.idlewPoints[state.idlewPoints.length - 1];
        const seconds = (last.at - first.at) / 1000;
        result.processes[role].idleWakeupsPerSec = seconds > 0 ? Number(((last.count - first.count) / seconds).toFixed(3)) : null;
      }
      // Cross-check (Linux): the kernel adds every reaped child's cpu to cutime+cstime. Child cpu
      // with no fork seen means the watcher missed forks, and a 0 would be a lie.
      const ticks = state.childTicks.filter(Number.isFinite);
      const childTicks = ticks.length >= 2 ? ticks[ticks.length - 1] - ticks[0] : null;
      if (children && childTicks !== null) children.reapedChildCpuTicks = childTicks;
      if (children && children.forks === 0 && childTicks > 0) {
        throw new UnverifiedError('FORK_WATCH_MISSED', `${role} reaped children worth ${childTicks} cpu ticks but the watcher saw no fork`);
      }
      result.processes[role].pid = state.pid;
      result.coverage[role] = {
        samples: state.samples.length,
        cpuObservations: state.samples.filter((sample) => sample.cpuSec !== null).length,
        footprintObservations: state.samples.filter((sample) => sample.footprintBytes !== null).length,
        wakeupObservations: state.wake.points.length,
        forkWatchScans: children?.scans ?? 0,
        forkWatchMaxGapMs: children?.maxGapMs ?? null,
        samplerTimeouts: state.samplerTimeouts,
      };
    }
    if (result.output.gaps > 0) {
      result.notes.push(`the output subscriber saw ${result.output.gaps} replay gap(s); observedBytes under-counts and cpuSecPerMiBOut over-states`);
    }
    // A command the shell did not run (wrong shell, broken pipe) still gets a write ack; only the
    // bytes that arrived make cpuSecPerMiBOut mean anything.
    if (options.bytesPerTick > 0 && !(result.outBytes >= requestedBytes * 0.9)) {
      throw new UnverifiedError(
        'OUTPUT_NOT_OBSERVED',
        `observed ${result.outBytes} output bytes, requested ${requestedBytes} (${writesOk} writes x ${options.bytesPerTick})`,
      );
    }
  } catch (error) {
    if (stopping) return finishing ?? 0; // an interrupt already owns teardown and the exit code
    result.errors.push(String(error?.message ?? error));
    if (error instanceof ProcessGoneError) {
      for (const entry of spawned) {
        if (entry.exited && entry.errTail.trim()) result.errors.push(`${entry.role} stderr tail:\n${entry.errTail.trim().split('\n').slice(-25).join('\n')}`);
      }
    }
    const code = error instanceof ProcessGoneError ? EXIT.processExited : EXIT.unverified;
    const exit = await finish(code, code === EXIT.processExited ? 'process-exited' : 'unverified');
    console.log(`${code === EXIT.processExited ? 'PROCESS-EXITED' : 'UNVERIFIED'}: ${error?.message ?? error}`);
    console.log(`RESULT ${path.join(outDir, 'result.json')}`);
    return exit;
  }

  // ---- verdict -------------------------------------------------------------------------------
  const problems = validateResult(result).filter((problem) => / is null$| missing$|not an integer|no processes/.test(problem));
  const comparison = baseline ? compareResults(result, baseline, options.maxRegress) : null;
  const gates = options.gates === 'is' ? evaluateIsGates(result, baseline, result.platform) : null;
  let { exitCode, verdict } = decideVerdict({ problems, comparison, gates });
  if (problems.length > 0) result.errors.push(...problems.map((problem) => `required metric unavailable: ${problem}`));
  result.comparison = comparison;
  result.gates = gates;
  await finish(exitCode, verdict);
  ({ exitCode, verdict } = result);
  writeFileSync(path.join(outDir, 'summary.md'), renderSummary(result, { comparison, gates }));
  for (const entry of comparison?.regressions ?? []) console.log(formatRegression(entry, comparison.maxRegressPct));
  for (const gate of gates ?? []) console.log(`${gate.status.toUpperCase()} ${gate.gate}: ${gate.detail}`);
  for (const problem of problems) console.log(`UNVERIFIED ${problem}`);
  for (const [role, metrics] of Object.entries(result.processes)) {
    console.log(`${role}: ${requiredMetrics(result.outBytes).map((metric) => `${metric}=${metrics[metric]}`).join(' ')}`);
  }
  console.log(`tunnelSidecarWrites=${result.tunnelSidecarWrites}`);
  if (result.output?.requestedBytes > 0) {
    console.log(`output observed=${result.output.observedBytes} requested=${result.output.requestedBytes} gaps=${result.output.gaps}`);
  }
  console.log(`${verdict.toUpperCase()} exit ${exitCode}`);
  console.log(`RESULT ${path.join(outDir, 'result.json')}`);
  return exitCode;
}

const invokedDirectly =
  process.argv[1] !== undefined && path.resolve(process.argv[1]) === path.resolve(fileURLToPath(import.meta.url));

if (invokedDirectly) {
  main().then(
    (code) => process.exit(code),
    (error) => {
      console.error(error instanceof GuardError ? `GUARD ${error.message}` : error);
      process.exit(2);
    },
  );
}

export { main };
