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
//   (= --sessions), --dag-subs S (0), --gui-serve-dist <dir>, --daemon-bin, --keeper-bin, --helper-bin, --gui-bin (default:
//   siblings of --daemon-bin, else $CARGO_TARGET_DIR/debug or src-tauri/target/debug), --out <dir>
//   (required), --compare <baseline.json>, --max-regress <pct> (5), --gates is|none (is with
//   --compare, else none), --settle-s (10: startup settle before the child baseline and first
//   sample), --sample-ms (1000).
//
// Per-process samplers, every --sample-ms:
//   cpu        macOS `ps -o time=`; Linux /proc/<pid>/stat utime+stime; Windows
//              Get-Process TotalProcessorTime (persistent `powershell -NoProfile` loop).
//   threads    macOS `ps -M` line count; Linux /proc/<pid>/stat num_threads; Windows .Threads.Count.
//   footprint  macOS `footprint -p` phys_footprint; Linux smaps_rollup Pss; Windows PrivateMemorySize64.
//   wakeups    macOS `top -l 0 -s 1 -pid <pid> -stats pid,idlew,csw` idle-wakeup delta over top's own
//              timestamps (idlew counts package idle exits, so a fully loaded host under-reports it;
//              csw is recorded next to it as ctxSwitchesPerSec); Linux voluntary+nonvoluntary
//              context switches of /proc/<pid>/task/*/status, tracked per thread so a thread that
//              exits keeps its count (trackTaskSwitches); Windows mean of
//              `\Thread(<name>*)\Context Switches/sec` from `Get-Counter -Continuous`, summed over
//              the instances whose `ID Process` is the pid (daemon and GUI share a process name).
//   childForks new direct children of the pid that also exited inside the window, polled at 4 Hz
//              (unix `ps -A -o pid=,ppid=,comm=`, Windows Win32_Process ParentProcessId in the same
//              PowerShell loop). Children alive when sampling starts (the session shells) are the
//              baseline; children born in the window and still alive at its end (a helper started
//              once, e.g. Xvfb) are listed in notes, not counted.
//   output     busy/gui with --bytes-per-tick: bytes of the `output` frames the daemon streams to
//              one subscriber connection per session (an attach owns its connection), or of the chunks per-PTY `pty.read` long-polls
//              return from the helper - never write acks. Fewer than 90% of the requested bytes is
//              unverified (exit 4). Windows panes are PowerShell, so the workload is
//              `[Console]::Out.Write('x' * B)` there and `head -c B /dev/zero | tr` elsewhere.
//   tunnelSidecarWrites  changes of <data>/ssh_tunnel_runtimes.json (mtime, inode or size) per tick.
// Every sampler subprocess has a deadline (--sampler-timeout-ms, 3000): a hung `ps`/`footprint`
// yields a null observation and is counted in `samplerTimeouts`, it never stalls the run.
//
// Output: <out>/result.json `{scenario, platform, gitSha, params, processes: {<role>: {cpuPctAvg,
//   cpuSecPerMiBOut, threadsMax, footprintMiBP50, footprintMiBMax, wakeupsPerSec, childForks}},
//   tunnelSidecarWrites}` (plus verdict/exitCode/errors/notes/coverage) and <out>/summary.md.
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
  parsePsTable,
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

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..');
const EXE = process.platform === 'win32' ? '.exe' : '';
const SIGNAL_EXIT = Object.freeze({ SIGHUP: 129, SIGINT: 130, SIGTERM: 143 });
const PS_ENV = { LC_ALL: 'C', LANG: 'C' };
const WORKSPACE_ID = 'perf-gate-workspace';
const HELPER_PROJECT_ID = 'perf-gate';

// ---------------------------------------------------------------------------------------------
// arguments (pure)
// ---------------------------------------------------------------------------------------------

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
    keeper: 'off',
    ptys: null,
    dagSubs: 0,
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
    guiServeDist: null,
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
      case '--keeper': options.keeper = take(++i, flag); break;
      case '--ptys': options.ptys = number(take(++i, flag), flag, { integer: true, min: 1 }); break;
      case '--dag-subs': options.dagSubs = number(take(++i, flag), flag, { integer: true }); break;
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
      case '--gui-restore-timeout-s': options.guiRestoreTimeoutS = number(take(++i, flag), flag, { min: 1 }); break;
      case '--help': case '-h': options.help = true; break;
      default:
        if (!flag.startsWith('--') && options.scenario === null) options.scenario = flag;
        else throw new GuardError(`unknown argument ${flag}`);
    }
  }
  if (options.help) return options;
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

/** The persistent Windows sampler: child pids every 250 ms, one process sample every 4th tick. */
export function windowsSamplerScript(pids) {
  const list = pids.map((pid) => String(Number(pid))).join(',');
  return [
    "$ErrorActionPreference='SilentlyContinue'",
    `$targets=@(${list})`,
    '$tick=0',
    'while ($true) {',
    '  foreach ($t in $targets) {',
    '    $kids=@(Get-CimInstance Win32_Process -Filter "ParentProcessId=$t" | ForEach-Object { [int]$_.ProcessId })',
    "    [Console]::Out.WriteLine((@{k='c';p=[int]$t;kids=$kids} | ConvertTo-Json -Compress))",
    '  }',
    '  if ($tick % 4 -eq 0) {',
    '    $rows=@(foreach ($t in $targets) { $g=Get-Process -Id $t; if ($g) { [pscustomobject]@{Id=[int]$g.Id;Cpu=[double]$g.TotalProcessorTime.TotalSeconds;Th=[int]$g.Threads.Count;Priv=[double]$g.PrivateMemorySize64} } })',
    "    [Console]::Out.WriteLine((@{k='s';p=$rows} | ConvertTo-Json -Compress -Depth 3))",
    '  }',
    '  [Console]::Out.Flush()',
    '  $tick++',
    '  Start-Sleep -Milliseconds 250',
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
class Sampler {
  constructor({ platform, roles, timeoutMs, env }) {
    this.platform = platform;
    this.roles = roles;
    this.timeoutMs = timeoutMs;
    this.env = env;
    this.streams = [];
    this.childPollBusy = false;
    this.childTimer = null;
    this.windowsLatest = new Map();
    this.clkTck = 100;
    for (const state of roles.values()) {
      Object.assign(state, {
        samples: [],
        wake: { kind: platform === 'win32' ? 'rate' : 'cumulative', points: [] },
        topText: '',
        childBaseline: null,
        childSeen: new Set(),
        lastKids: new Set(),
        switches: createSwitchTracker(),
        children: new Map(),
        forks: 0,
        childPolls: 0,
        samplerTimeouts: 0,
      });
    }
  }

  async start() {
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
    } else {
      this.childTimer = setInterval(() => { this.pollChildren(); }, 250);
    }
  }

  onWindowsLine(line) {
    const parsed = parsePowershellLine(line);
    if (!parsed) return;
    if (parsed.kind === 'sample') {
      for (const entry of parsed.processes) this.windowsLatest.set(entry.pid, { ...entry, at: Date.now() });
      return;
    }
    for (const state of this.roles.values()) {
      if (state.pid === parsed.parent) this.recordChildren(state, parsed.children.map((pid) => ({ pid, comm: '' })));
    }
  }

  recordChildren(state, kids) {
    state.childPolls += 1;
    if (state.childBaseline === null) {
      state.childBaseline = new Set(kids.map((kid) => kid.pid));
    } else {
      for (const kid of kids) {
        if (state.childBaseline.has(kid.pid) || state.childSeen.has(kid.pid)) continue;
        state.childSeen.add(kid.pid);
        state.forks += 1;
      }
    }
    for (const kid of kids) state.children.set(kid.pid, kid.comm);
    state.lastKids = new Set(kids.map((kid) => kid.pid));
  }

  /**
   * Children born during the window, split by whether they were still alive at the last poll.
   * `childForks` counts only the ones that came and went: a fork per timer tick (a `ps`, a `git`)
   * exits, while a long-lived helper the process starts once (the Linux daemon's remote-desktop
   * probe launches Xvfb/openbox at a moment that varies run to run) is reported as `persistent`
   * next to the metric, so its timing cannot make the gate flap and it is still visible.
   */
  childSummary(state) {
    const persistent = [];
    let forks = 0;
    for (const pid of state.childSeen) {
      if (state.lastKids.has(pid)) persistent.push(`${state.children.get(pid) || 'pid'}(${pid})`);
      else forks += 1;
    }
    return { forks, persistent };
  }

  async pollChildren() {
    if (this.childPollBusy) return;
    this.childPollBusy = true;
    try {
      const result = await runCommand(['ps', '-A', '-o', 'pid=,ppid=,comm='], { timeoutMs: this.timeoutMs, env: this.env });
      if (result.timedOut || result.status !== 0) {
        for (const state of this.roles.values()) state.samplerTimeouts += result.timedOut ? 1 : 0;
        return;
      }
      const rows = parsePsTable(result.stdout);
      for (const state of this.roles.values()) {
        this.recordChildren(state, rows.filter((row) => row.ppid === state.pid));
      }
    } finally {
      this.childPollBusy = false;
    }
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
    if (this.childTimer) clearInterval(this.childTimer);
    await Promise.all(this.streams.map((stream) => stream.stop()));
    if (this.platform === 'darwin') {
      for (const state of this.roles.values()) {
        const rows = parseTopStream(state.topText, state.pid);
        state.wake.points = rows.map((row) => ({ at: row.at, count: row.idlew }));
        state.cswPoints = rows.map((row) => ({ at: row.at, count: row.csw }));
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

/** Serves a built frontend at the debug GUI's devUrl (127.0.0.1:5173) with SPA fallback. */
function serveDist(dir) {
  const root = path.resolve(dir);
  return Bun.serve({
    hostname: '127.0.0.1',
    port: 5173,
    fetch(request) {
      const pathname = decodeURIComponent(new URL(request.url).pathname);
      const file = path.resolve(root, `.${pathname}`);
      if (isInside(file, root) && existsSync(file) && statSync(file).isFile()) return new Response(Bun.file(file));
      return new Response(Bun.file(path.join(root, 'index.html')));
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
export function guiSessionState({ workspaceId, repoRoot, backendIds, daemonEpoch, seed, now }) {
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
    incarnation: null,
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
        layout: { tabs, activeTabId: tabs[0]?.id ?? null, splitMode: 'none', primaryTabId: tabs[0]?.id ?? null, secondaryTabId: null },
        terminalSessions,
        perfGateSeed: seed,
      },
    },
  };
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

async function gitSha() {
  const result = await runCommand(['git', '-C', REPO_ROOT, 'rev-parse', 'HEAD'], { timeoutMs: 5000 });
  return result.status === 0 ? result.stdout.trim() : null;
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
  const childEnv = isolatedChildEnv(layout, runId, process.env, {
    FERRYX_KEEPER_OWNERSHIP: options.keeper === 'on' ? 'enabled' : 'disabled',
    FERRYX_QA_ISOLATED: '1',
  }, 'perfgate');
  for (const key of ['FERRYX_RUNTIME_DIR', 'FERRYX_DATA_DIR', 'FERRYX_SESSION_DIR', 'HOME', 'TMPDIR']) {
    if (!isInside(childEnv[key], root)) throw new GuardError(`${key} escaped the temp root`);
  }

  const result = {
    schemaVersion: RESULT_SCHEMA_VERSION,
    scenario: options.scenario,
    platform: `${platform}-${process.arch}`,
    gitSha: await gitSha(),
    params: {
      sessions: options.sessions,
      minutes: options.minutes,
      bytesPerTick: options.bytesPerTick,
      keeper: options.keeper,
      ptys: options.scenario === 'helper' ? options.ptys : undefined,
      dagSubs: options.scenario === 'helper' ? options.dagSubs : undefined,
      sampleMs: options.sampleMs,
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
    const entry = { role, child, exitCode: null, exited: false, tail: '', stdout, stderr };
    child.stdout.on('data', (chunk) => {
      if (captureStdout) entry.tail = (entry.tail + chunk.toString('utf8')).slice(-16_384);
      stdout.write(chunk);
    });
    child.stderr.on('data', (chunk) => stderr.write(chunk));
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
  let data = null;
  let helper = null;
  // Output the workload really produced, counted where a GUI would see it: bytes of every
  // `output` frame a daemon subscriber receives, or of every chunk the helper's `pty.read`
  // returns. Write acknowledgements prove only that a command was typed.
  const observed = { bytes: 0, gaps: 0, readerErrors: 0 };
  try {
    // ---- processes -------------------------------------------------------------------------
    if (options.scenario === 'helper') {
      result.params.bins.helper = options.helperBin;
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
      // A project with a DAG runs dir (dag/paths.rs: <project>/.omo/senpi-task/dag/runs).
      const runs = path.join(layout.project, '.omo', 'senpi-task', 'dag', 'runs');
      mkdirSync(runs, { recursive: true });
      writeFileSync(path.join(runs, 'perf-run-1.json'), JSON.stringify({ id: 'perf-run-1', status: 'done' }));
      await helperCall(control, endpoint.token, 'project.register', { id: HELPER_PROJECT_ID, path: layout.project });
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
        const frame = await helperCall(connection, endpoint.token, 'dag.subscribe', { projectId: HELPER_PROJECT_ID });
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
              for (const chunk of page?.chunks ?? []) observed.bytes += Buffer.from(chunk.data ?? '', 'base64').length;
              if (page?.gap) observed.gaps += 1;
              cursor = String(page?.cursor ?? cursor);
            }
          })();
        }
      }
      helper = { control, token: endpoint.token, targets };
      result.params.helperPtys = targets.length;
      result.params.helperDagSubs = options.dagSubs;
      roles.set('helper', { pid: entry.child.pid, name: path.basename(options.helperBin, EXE), entry });
    } else {
      result.params.bins.daemon = options.daemonBin;
      let daemonBin = options.daemonBin;
      if (options.keeper === 'on') {
        result.params.bins.keeper = options.keeperBin;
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
        daemonBin = stageSoakDaemon(layout, options.daemonBin, options.keeperBin, platform);
        roles.set('keeper', { pid: keeperEntry.child.pid, name: path.basename(options.keeperBin, EXE), entry: keeperEntry });
      }
      const daemonEntry = spawnRole('daemon', daemonBin, daemonArgv(), { captureStdout: true });
      const connected = await connectDaemon({
        layout,
        pid: daemonEntry.child.pid,
        readStdout: () => daemonEntry.tail,
        isGone: () => daemonEntry.exited,
      });
      connections.push(connected.control, connected.data);
      data = connected.data;
      await registerWorkspace(data, WORKSPACE_ID, layout.project);
      for (let index = 0; index < options.sessions; index += 1) {
        sessionIds.push(await spawnSession(data, {
          clientRequestId: `${runId}-spawn-${index}`, workspaceId: WORKSPACE_ID, cwd: layout.project, label: `${index + 1}/${options.sessions}`,
        }));
      }
      const described = await data.call({ type: 'describeLiveSessions' });
      const live = (described?.sessions ?? []).filter((session) => sessionIds.includes(session.backendId));
      result.params.liveSessions = live.length;
      if (live.length !== options.sessions) {
        throw new UnverifiedError('SESSIONS_NOT_LIVE', `${live.length}/${options.sessions} spawned sessions are live`);
      }
      if (keeperConnection) {
        const owned = (await keeperOwnership(keeperConnection)).length;
        result.params.keeperOwnedSessions = owned;
        if (owned < options.sessions) {
          throw new UnverifiedError('KEEPER_ROUTING_UNVERIFIED', `keeper owns ${owned}/${options.sessions} sessions`);
        }
      }
      roles.set('daemon', { pid: daemonEntry.child.pid, name: path.basename(daemonBin, EXE), entry: daemonEntry });
      if (options.bytesPerTick > 0) {
        // An attach turns its connection into that one session's output stream (server.rs
        // pump_session_stream), so each session gets its own subscriber, as each GUI pane does.
        for (const sessionId of sessionIds) {
          const subscriber = await connectJsonLines(layout.daemonSocket, 15_000, 30_000, (frame) => {
            if (frame.sessionId !== undefined && frame.sessionId !== sessionId) return;
            if (frame.type === 'output') observed.bytes += Buffer.from(frame.data ?? '', 'base64').length;
            else if (frame.type === 'replayGap' || frame.type === 'gap') observed.gaps += 1;
          });
          connections.push(subscriber);
          await handshakeWith(subscriber, daemonEntry.child.pid);
          const attached = await subscriber.call({ type: 'attach', sessionId, afterSequence: 0 });
          if (attached?.type !== 'attachOk') {
            throw new UnverifiedError('OUTPUT_SUBSCRIBE_FAILED', `attach ${sessionId}: ${JSON.stringify(attached).slice(0, 300)}`);
          }
        }
      }

      if (options.scenario === 'gui') {
        result.params.bins.gui = options.guiBin;
        const seed = `PERFGATESEED${Date.now().toString(36)}`;
        const sessionFile = path.join(layout.sessions, 'session_state.json');
        writeFileSync(sessionFile, JSON.stringify(guiSessionState({
          workspaceId: WORKSPACE_ID, repoRoot: layout.project, backendIds: sessionIds, daemonEpoch: connected.handshake.epoch, seed, now: Date.now(),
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
    };
    for (const [role, state] of roles) {
      const children = sampler.childSummary(state);
      result.processes[role] = summarizeRole({
        samples: state.samples, wakeups: state.wake, childForks: state.childPolls > 1 ? children.forks : null, outBytes: result.outBytes,
      });
      if (children.persistent.length > 0) {
        result.notes.push(`${role} started long-lived children during the window (not counted in childForks): ${children.persistent.join(', ')}`);
      }
      if (state.cswPoints?.length >= 2) {
        const first = state.cswPoints[0];
        const last = state.cswPoints[state.cswPoints.length - 1];
        const seconds = (last.at - first.at) / 1000;
        result.processes[role].ctxSwitchesPerSec = seconds > 0 ? Number(((last.count - first.count) / seconds).toFixed(3)) : null;
      }
      result.processes[role].pid = state.pid;
      result.coverage[role] = {
        samples: state.samples.length,
        cpuObservations: state.samples.filter((sample) => sample.cpuSec !== null).length,
        footprintObservations: state.samples.filter((sample) => sample.footprintBytes !== null).length,
        wakeupObservations: state.wake.points.length,
        childPolls: state.childPolls,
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
    if (platform === 'darwin') result.notes.push('macOS wakeupsPerSec is top idlew (package idle exits); it reads low on a fully loaded host, see ctxSwitchesPerSec');
  } catch (error) {
    if (stopping) return finishing ?? 0; // an interrupt already owns teardown and the exit code
    result.errors.push(String(error?.message ?? error));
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
