// Pure half of scripts/perf/perf-gate.mjs: the parsers for every platform sampler's output, the
// per-process metric arithmetic, the result schema, `--compare` regression logic and the absolute
// gates from the plan's `## Success criteria` table. Nothing here spawns, reads a clock or touches
// the filesystem, so scripts/perf/perf-metrics.test.mjs can pin all of it with fixture strings.

const MIB = 1024 * 1024;

export const RESULT_SCHEMA_VERSION = 1;
export const SCENARIOS = Object.freeze(['idle', 'busy', 'gui']);
/** Every per-process metric in result.json, in the order summary.md prints them. */
export const METRICS = Object.freeze([
  'cpuPctAvg',
  'cpuSecPerMiBOut',
  'threadsMax',
  'footprintMiBP50',
  'footprintMiBMax',
  'wakeupsPerSec',
  'childForks',
  'childSpawnsLongLived',
]);
/**
 * The `webview` role (gui scenario): the GUI's WebView helper processes summed into one row. It is
 * an aggregate of processes the harness neither forked nor fork-watches, so it carries no
 * wakeups/childForks; `rssBytes` is the largest summed resident set over the window and
 * `processCount` the most helper processes seen in one sample.
 */
export const WEBVIEW_ROLE = 'webview';
export const WEBVIEW_METRICS = Object.freeze([
  'cpuPctAvg',
  'cpuSecPerMiBOut',
  'threadsMax',
  'footprintMiBP50',
  'footprintMiBMax',
  'rssBytes',
  'processCount',
]);
/**
 * WebView helper executables per platform. Linux WebKitGTK runs its web content and network
 * processes as children of the GUI (through bwrap when sandboxed); Windows WebView2 runs one
 * msedgewebview2.exe browser process under the GUI and its renderers/GPU/utility processes under
 * that. macOS WKWebView helpers are XPC services owned by launchd, never descendants of the GUI.
 */
export const WEBVIEW_PROCESS_NAMES = Object.freeze({
  linux: Object.freeze(['WebKitWebProcess', 'WebKitNetworkProcess']),
  win32: Object.freeze(['msedgewebview2.exe']),
});
/** The only platform exemption a `webview` role may carry, and only on macOS. */
export const WEBVIEW_UNSUPPORTED_MACOS = 'macos-xpc';
export const DEFAULT_MAX_REGRESS_PCT = 5;
/**
 * Absolute slack per metric for `--compare`: a metric regresses only when it is worse by more than
 * --max-regress percent AND by more than this amount. Counts and event rates are small integers on
 * an idle run, where a single extra event is +100% (or +inf% over a zero baseline) and the gate
 * would flap on noise; one or two events is within that noise, a timer firing every few seconds is
 * not. Metrics not listed have no slack.
 */
export const REGRESS_FLOORS = Object.freeze({
  childForks: 2,
  childSpawnsLongLived: 2,
  tunnelSidecarWrites: 2,
  threadsMax: 2,
  wakeupsPerSec: 2,
  cpuPctAvg: 0.02,
});
/** Exit codes shared by perf-gate.mjs and its tests. */
export const EXIT = Object.freeze({ pass: 0, regressed: 1, guard: 2, processExited: 3, unverified: 4 });

// ---------------------------------------------------------------------------------------------
// unix: ps
// ---------------------------------------------------------------------------------------------

/**
 * CPU time as printed by `ps -o time=`: macOS `MMM:SS.ss` (minutes may exceed 59), Linux
 * `[DD-]HH:MM:SS`, either with an optional fractional second. Returns seconds, or null when the
 * text is not a time.
 */
export function parsePsCpuTime(text) {
  const raw = String(text ?? '').trim();
  const match = /^(?:(\d+)-)?(\d+(?::\d+){0,2})(?:\.(\d+))?$/.exec(raw);
  if (!match) return null;
  const days = match[1] ? Number(match[1]) : 0;
  const parts = match[2].split(':').map(Number);
  let seconds = 0;
  for (const part of parts) seconds = seconds * 60 + part;
  const fraction = match[3] ? Number(`0.${match[3]}`) : 0;
  return days * 86_400 + seconds + fraction;
}

/** Thread count from `ps -M -p <pid>`: one header line, then one line per thread. */
export function parsePsThreadCount(stdout) {
  const lines = String(stdout ?? '').split('\n').filter((line) => line.trim().length > 0);
  if (lines.length < 2 || !/\bPID\b/.test(lines[0])) return null;
  return lines.length - 1;
}

// ---------------------------------------------------------------------------------------------
// macOS: footprint, top
// ---------------------------------------------------------------------------------------------

/**
 * `top -l 0 -s 1 -pid <pid> -stats pid,idlew,csw` as a stream of samples. Each sample is a header
 * block with a `YYYY/MM/DD HH:MM:SS` line, then the `PID IDLEW CSW` table. The counters are
 * cumulative since process start (top appends `+` when the value grew); the timestamp is top's own,
 * so the elapsed time between samples does not depend on when the pipe delivered them.
 */
export function parseTopStream(text, pid) {
  const samples = [];
  let at = null;
  for (const line of String(text ?? '').split('\n')) {
    const stamp = /^(\d{4})\/(\d{2})\/(\d{2}) (\d{2}):(\d{2}):(\d{2})\s*$/.exec(line.trim());
    if (stamp) {
      const [, y, mo, d, h, mi, s] = stamp.map(Number);
      at = new Date(y, mo - 1, d, h, mi, s).getTime();
      continue;
    }
    const row = /^\s*(\d+)\s+(\d+)\+?\s+(\d+)\+?/.exec(line);
    if (!row || Number(row[1]) !== pid || at === null) continue;
    samples.push({ at, idlew: Number(row[2]), csw: Number(row[3]) });
    at = null;
  }
  return samples;
}

// ---------------------------------------------------------------------------------------------
// Linux: /proc
// ---------------------------------------------------------------------------------------------

/**
 * `/proc/<pid>/stat`. The comm field is parenthesised and may itself contain spaces and `)`, so the
 * fields are counted from the LAST `)`. Returns utime/stime in clock ticks, cutime+cstime (cpu of
 * reaped children) as childTicks, ppid and num_threads.
 */
export function parseProcStat(text) {
  const raw = String(text ?? '');
  const close = raw.lastIndexOf(')');
  if (close < 0) return null;
  // Fields after comm start at field 3 (state).
  const fields = raw.slice(close + 1).trim().split(/\s+/);
  if (fields.length < 18) return null;
  const at = (field) => Number(fields[field - 3]);
  const parsed = { ppid: at(4), utimeTicks: at(14), stimeTicks: at(15), childTicks: at(16) + at(17), threads: at(20) };
  return Object.values(parsed).every(Number.isFinite) ? parsed : null;
}

/** `/proc/<pid>/status` (or a task's status): Threads and the two context-switch counters. */
export function parseProcStatus(text) {
  const value = (key) => {
    const match = new RegExp(`^${key}:\\s+(\\d+)`, 'm').exec(String(text ?? ''));
    return match ? Number(match[1]) : null;
  };
  return {
    threads: value('Threads'),
    voluntary: value('voluntary_ctxt_switches'),
    nonvoluntary: value('nonvoluntary_ctxt_switches'),
  };
}

/**
 * Cumulative context switches of a process across samples, from its per-thread
 * `/proc/<pid>/task/<tid>/status` counters. Summing only the threads alive at each sample loses
 * every switch of a thread that exited, so the delta under-reports; here each tid keeps its last
 * seen count after it exits. Threads alive at the first sample start from their count then, threads
 * born later from 0 (all their switches happened inside the window). A tid whose counter went
 * backwards was reused by a new thread: the old thread's delta is kept and the new one starts at 0.
 * `tasks` is an iterable of [tid, voluntary + nonvoluntary]. Returns the total since the first call.
 */
export function createSwitchTracker() {
  return { started: false, base: new Map(), last: new Map(), retired: 0 };
}

export function trackTaskSwitches(tracker, tasks) {
  for (const [tid, count] of tasks) {
    if (!Number.isFinite(count)) continue;
    const previous = tracker.last.get(tid);
    if (previous !== undefined && count < previous) {
      tracker.retired += previous - tracker.base.get(tid);
      tracker.base.set(tid, 0);
    } else if (!tracker.base.has(tid)) {
      tracker.base.set(tid, tracker.started ? 0 : count);
    }
    tracker.last.set(tid, count);
  }
  tracker.started = true;
  let total = tracker.retired;
  for (const [tid, last] of tracker.last) total += last - tracker.base.get(tid);
  return total;
}

/** `/proc/<pid>/smaps_rollup` Pss in bytes (the kernel prints kB). */
export function parseSmapsRollupPss(text) {
  const match = /^Pss:\s+(\d+)\s+kB/m.exec(String(text ?? ''));
  return match ? Number(match[1]) * 1024 : null;
}

// ---------------------------------------------------------------------------------------------
// Windows: PowerShell sampler lines and Get-Counter
// ---------------------------------------------------------------------------------------------

/**
 * One JSON line from the persistent PowerShell sampler (see `windowsSamplerScript` in
 * perf-gate.mjs): `{ k: 's', p: [{ Id, Cpu, Th, Priv, Pws }] }` (Priv = commit charge, Pws = private
 * working set, null when the host cannot report it). ConvertTo-Json collapses a one-element array to
 * an object, so both shapes are accepted. Returns null for anything else.
 */
export function parsePowershellLine(line) {
  let value;
  try {
    value = JSON.parse(String(line ?? '').trim());
  } catch {
    return null;
  }
  if (!value || typeof value !== 'object') return null;
  const list = (entry) => (entry === null || entry === undefined ? [] : Array.isArray(entry) ? entry : [entry]);
  const processes = () => list(value.p)
    .filter((entry) => entry && Number.isInteger(entry.Id))
    .map((entry) => ({
      pid: entry.Id,
      cpuSec: Number.isFinite(entry.Cpu) ? entry.Cpu : null,
      threads: Number.isFinite(entry.Th) ? entry.Th : null,
      privateBytes: Number.isFinite(entry.Priv) ? entry.Priv : null,
      privateWorkingSetBytes: Number.isFinite(entry.Pws) ? entry.Pws : null,
      ...(value.k === 'w' ? { rssBytes: Number.isFinite(entry.Ws) ? entry.Ws : null } : {}),
    }));
  if (value.k === 's') return { kind: 'sample', processes: processes() };
  // The webview stream (`windowsWebviewScript` in perf-gate.mjs): `w` is one sample of every
  // msedgewebview2 process on the host, `t` the process table used to keep only the GUI's own.
  if (value.k === 'w') return { kind: 'webview', processes: processes() };
  if (value.k === 't') return { kind: 'table', rows: parseWindowsProcessTable(JSON.stringify(list(value.t))) };
  return null;
}

/**
 * `Get-CimInstance Win32_Process | Select ProcessId,ParentProcessId,Name | ConvertTo-Json` as rows
 * `{ pid, ppid, comm, created }` (`Created` is the creation FILETIME as a string, so a reused pid is a
 * different process). A one-process table is a bare object; anything unparsable is no rows.
 */
export function parseWindowsProcessTable(text) {
  let value;
  try {
    value = JSON.parse(String(text ?? '').trim());
  } catch {
    return [];
  }
  const list = Array.isArray(value) ? value : value ? [value] : [];
  return list
    .filter((entry) => entry && Number.isInteger(entry.ProcessId) && Number.isInteger(entry.ParentProcessId))
    .map((entry) => ({ pid: entry.ProcessId, ppid: entry.ParentProcessId, comm: String(entry.Name ?? ''), created: entry.Created ?? null }));
}

/**
 * Every descendant of `roots` in a process table (`[{ pid, ppid, created? }]`), roots excluded.
 * Windows never reparents an orphan, so the tree has to be read while the roots are still alive. A
 * pid that is its own parent (the System Idle Process) cannot loop the walk.
 *
 * An orphan keeps its dead parent's pid as its ppid, and Windows hands that pid out again: csrss,
 * wininit and winlogon all name a long-gone smss instance. When one of the roots is given such a
 * pid, those critical processes look like its children, and killing them bugchecks the host
 * (CRITICAL_PROCESS_DIED). A row created before its parent (`created`, FILETIME) is therefore
 * never a child of it.
 */
export function descendantsOf(rows, roots) {
  const children = new Map();
  const created = new Map();
  for (const row of rows) {
    if (/^\d+$/.test(String(row.created ?? '')) && !created.has(row.pid)) created.set(row.pid, BigInt(row.created));
    if (row.pid === row.ppid) continue;
    if (!children.has(row.ppid)) children.set(row.ppid, []);
    children.get(row.ppid).push(row);
  }
  const rootSet = new Set(roots);
  const found = new Map();
  const queue = [...rootSet];
  while (queue.length > 0) {
    const parent = queue.shift();
    for (const child of children.get(parent) ?? []) {
      if (rootSet.has(child.pid) || found.has(child.pid)) continue;
      if (created.has(child.pid) && created.has(parent) && created.get(child.pid) < created.get(parent)) continue;
      found.set(child.pid, child);
      queue.push(child.pid);
    }
  }
  return [...found.values()];
}

// ---------------------------------------------------------------------------------------------
// webview helper processes
// ---------------------------------------------------------------------------------------------

/**
 * `/proc/<pid>/stat` as a process-table row `{ pid, ppid, comm }`. comm is the text between the
 * first `(` and the last `)` (it may itself contain both), cut by the kernel to 15 bytes.
 */
export function parseLinuxProcRow(pid, text) {
  const raw = String(text ?? '');
  const open = raw.indexOf('(');
  const close = raw.lastIndexOf(')');
  if (open < 0 || close < open) return null;
  const ppid = Number(raw.slice(close + 1).trim().split(/\s+/)[1]);
  return Number.isInteger(pid) && Number.isInteger(ppid) ? { pid, ppid, comm: raw.slice(open + 1, close) } : null;
}

/** `/proc/<pid>/smaps_rollup` Rss in bytes (the kernel prints kB). */
export function parseSmapsRollupRss(text) {
  const match = /^Rss:\s+(\d+)\s+kB/m.exec(String(text ?? ''));
  return match ? Number(match[1]) * 1024 : null;
}

/**
 * True when `comm` names a WebView helper on `platform`. Linux comm is the executable name cut to
 * 15 bytes (TASK_COMM_LEN - 1), so `WebKitWebProcess` reads `WebKitWebProces`; Windows image
 * names compare case-insensitively.
 */
export function isWebviewProcessName(platform, comm) {
  const names = WEBVIEW_PROCESS_NAMES[platform] ?? [];
  const name = String(comm ?? '');
  if (platform === 'win32') return names.some((candidate) => candidate.toLowerCase() === name.toLowerCase());
  return names.some((candidate) => candidate === name || (name.length === 15 && candidate.startsWith(name)));
}

/**
 * Pids of the WebView helpers that descend from `guiPid` in a process table (`[{ pid, ppid, comm }]`),
 * sorted. A helper of the same name that belongs to another application (Edge, Teams, another
 * WebKitGTK app) is not a descendant and is never counted.
 */
export function webviewDescendants(platform, rows, guiPid) {
  return descendantsOf(rows, [guiPid])
    .filter((row) => isWebviewProcessName(platform, row.comm))
    .map((row) => row.pid)
    .sort((a, b) => a - b);
}

/**
 * One `webview` sample from the helpers measured at `at`: `perPid` maps pid -> { cpuSec, threads,
 * footprintBytes, rssBytes } (any field may be null). Each field is the sum over the helpers that
 * reported it, or null when none did - never 0 for "nothing seen". cpuSec is cumulative through
 * `tracker` (createSwitchTracker), so a helper that exits keeps the cpu it used in the window.
 */
export function aggregateWebviewSample({ at, perPid, tracker }) {
  const entries = [...perPid].filter(([, value]) => value);
  const sum = (field) => {
    const values = entries.map(([, value]) => value[field]).filter(Number.isFinite);
    return values.length > 0 ? values.reduce((total, value) => total + value, 0) : null;
  };
  const cpu = entries.filter(([, value]) => Number.isFinite(value.cpuSec)).map(([pid, value]) => [pid, value.cpuSec]);
  return {
    at,
    cpuSec: cpu.length > 0 ? trackTaskSwitches(tracker, cpu) : null,
    threads: sum('threads'),
    footprintBytes: sum('footprintBytes'),
    rssBytes: sum('rssBytes'),
    processCount: entries.length > 0 ? entries.length : null,
  };
}

/** The `webview` role's metrics (WEBVIEW_METRICS) from its aggregated samples. */
export function summarizeWebview({ samples = [], outBytes = 0 }) {
  const base = summarizeRole({ samples, outBytes });
  const rss = samples.map((sample) => sample.rssBytes).filter(Number.isFinite);
  const counts = samples.map((sample) => sample.processCount).filter(Number.isFinite);
  return Object.fromEntries(WEBVIEW_METRICS.map((metric) => {
    if (metric === 'rssBytes') return [metric, rss.length > 0 ? Math.max(...rss) : null];
    if (metric === 'processCount') return [metric, counts.length > 0 ? Math.max(...counts) : null];
    return [metric, base[metric]];
  }));
}

/**
 * The macOS `webview` role: every metric null and an explicit exemption. WKWebView's WebContent,
 * Networking and GPU helpers are XPC services launched by launchd (ppid 1) and shared across apps;
 * neither ancestry nor the process group ties them to one GUI, so a number here would be a guess.
 */
export function webviewUnsupported() {
  return {
    ...Object.fromEntries(WEBVIEW_METRICS.map((metric) => [metric, null])),
    platformUnsupported: WEBVIEW_UNSUPPORTED_MACOS,
    detail: 'WKWebView helpers are launchd XPC services, not descendants of the GUI; not attributable',
  };
}

/** True when `metrics` is a `webview` role carrying the macOS XPC exemption on a macOS result. */
export function isWebviewExempt(platform, metrics) {
  return String(platform ?? '').startsWith('darwin') && metrics?.platformUnsupported === WEBVIEW_UNSUPPORTED_MACOS;
}

/** Every metric key a role reports. */
export function metricsFor(role) {
  return role === WEBVIEW_ROLE ? WEBVIEW_METRICS : METRICS;
}

/**
 * One `Get-Counter` sample (CounterSamples as `[{ Path, InstanceName, CookedValue }]`) holding both
 * `\Thread(<name>*)\Context Switches/sec` and `\Thread(<name>*)\ID Process`. Thread instances are
 * `<process>/<thread index>[#n]` and several processes can share a name (the daemon and the GUI
 * are both `ferryx`), so the rate is summed only over instances whose ID Process is `pid`. The
 * instance is read from the Path: InstanceName is only the thread index (captured on maho-win, both
 * `thread(bun/0)` and `thread(bun/0#1)` report InstanceName "0"), so keying on it mixes processes.
 */
export function sumThreadContextSwitches(samples, pid) {
  const list = Array.isArray(samples) ? samples : samples ? [samples] : [];
  const owner = new Map();
  const rate = new Map();
  for (const sample of list) {
    const path = String(sample?.Path ?? '').toLowerCase();
    const open = path.indexOf('\\thread(');
    const close = path.lastIndexOf(')\\');
    if (open === -1 || close <= open) continue;
    const instance = path.slice(open + '\\thread('.length, close);
    if (path.endsWith('\\id process')) owner.set(instance, sample.CookedValue);
    else if (path.endsWith('\\context switches/sec')) rate.set(instance, sample.CookedValue);
  }
  let total = 0;
  let matched = 0;
  for (const [instance, value] of rate) {
    if (owner.get(instance) !== pid || !Number.isFinite(value)) continue;
    total += value;
    matched += 1;
  }
  return matched > 0 ? total : null;
}

// ---------------------------------------------------------------------------------------------
// metrics
// ---------------------------------------------------------------------------------------------

/** Nearest-rank percentile of the finite values; null when there are none. */
export function percentile(values, p) {
  const finite = values.filter(Number.isFinite).sort((a, b) => a - b);
  if (finite.length === 0) return null;
  const rank = Math.max(1, Math.ceil((p / 100) * finite.length));
  return finite[rank - 1];
}

const round = (value, digits = 4) => (value === null ? null : Number(value.toFixed(digits)));

/**
 * Per-process metrics from one role's observations.
 *
 *   samples: [{ at, cpuSec, threads, footprintBytes }]   (1 Hz; any field may be null)
 *   wakeups: { kind: 'cumulative', points: [{ at, count }] } | { kind: 'rate', points: [{ at, rate }] }
 *   childForks: integer | null          (children born and exited in the window)
 *   childSpawnsLongLived: integer | null (children born in the window, still running at its end)
 *   outBytes: bytes the workload made the session children print during the window (0 = idle)
 *
 * A metric with fewer observations than it needs is null, never a guess: cpu and cumulative
 * wakeups need two points, the rest one.
 */
export function summarizeRole({ samples = [], wakeups = null, childForks = null, childSpawnsLongLived = null, outBytes = 0 }) {
  const cpu = samples.filter((sample) => Number.isFinite(sample.cpuSec) && Number.isFinite(sample.at));
  let cpuPctAvg = null;
  let cpuDelta = null;
  if (cpu.length >= 2) {
    const first = cpu[0];
    const last = cpu[cpu.length - 1];
    const seconds = (last.at - first.at) / 1000;
    cpuDelta = Math.max(0, last.cpuSec - first.cpuSec);
    if (seconds > 0) cpuPctAvg = (cpuDelta / seconds) * 100;
  }
  const threads = samples.map((sample) => sample.threads).filter(Number.isFinite);
  const footprint = samples.map((sample) => sample.footprintBytes).filter(Number.isFinite);
  let wakeupsPerSec = null;
  const points = wakeups?.points ?? [];
  if (wakeups?.kind === 'cumulative' && points.length >= 2) {
    const first = points[0];
    const last = points[points.length - 1];
    const seconds = (last.at - first.at) / 1000;
    if (seconds > 0) wakeupsPerSec = Math.max(0, last.count - first.count) / seconds;
  } else if (wakeups?.kind === 'rate' && points.length >= 1) {
    const rates = points.map((point) => point.rate).filter(Number.isFinite);
    if (rates.length > 0) wakeupsPerSec = rates.reduce((sum, rate) => sum + rate, 0) / rates.length;
  }
  return {
    cpuPctAvg: round(cpuPctAvg),
    cpuSecPerMiBOut: cpuDelta !== null && outBytes > 0 ? round(cpuDelta / (outBytes / MIB), 6) : null,
    threadsMax: threads.length > 0 ? Math.max(...threads) : null,
    footprintMiBP50: footprint.length > 0 ? round(percentile(footprint, 50) / MIB, 2) : null,
    footprintMiBMax: footprint.length > 0 ? round(Math.max(...footprint) / MIB, 2) : null,
    wakeupsPerSec: round(wakeupsPerSec, 3),
    childForks: Number.isInteger(childForks) ? childForks : null,
    childSpawnsLongLived: Number.isInteger(childSpawnsLongLived) ? childSpawnsLongLived : null,
  };
}

/** Metrics a role must report for the run to count; `cpuSecPerMiBOut` only when output was produced. */
export function requiredMetrics(outBytes, role = null) {
  return metricsFor(role).filter((metric) => metric !== 'cpuSecPerMiBOut' || outBytes > 0);
}

/**
 * Schema check for result.json: returns a list of problems (empty = valid). Every role must carry
 * every key of its metric set (null allowed by the schema) and every required metric must be
 * non-null; a scenario with a daemon must report `tunnelSidecarWrites`. A gui result must carry a
 * `webview` role: measured on Linux and Windows, or on macOS the explicit `macos-xpc` exemption,
 * whose metrics must then all be null (an exempt 0 would be a silent fake).
 */
export function validateResult(result) {
  const problems = [];
  if (!result || typeof result !== 'object') return ['result is not an object'];
  for (const key of ['scenario', 'platform', 'params', 'processes']) {
    if (!(key in result)) problems.push(`missing ${key}`);
  }
  if (!SCENARIOS.includes(result.scenario)) problems.push(`unknown scenario ${result.scenario}`);
  if (!('gitSha' in result)) problems.push('missing gitSha');
  if (!('tunnelSidecarWrites' in result)) problems.push('missing tunnelSidecarWrites');
  const roles = Object.entries(result.processes ?? {});
  if (roles.length === 0) problems.push('no processes measured');
  if (result.scenario === 'gui' && roles.length > 0 && !(WEBVIEW_ROLE in (result.processes ?? {}))) {
    problems.push(`processes.${WEBVIEW_ROLE} missing`);
  }
  for (const [role, metrics] of roles) {
    if (role === WEBVIEW_ROLE && metrics?.platformUnsupported !== undefined) {
      if (isWebviewExempt(result.platform, metrics)) {
        for (const metric of WEBVIEW_METRICS) {
          if (metrics[metric] !== null) {
            problems.push(`processes.${role}.${metric} must be null under platformUnsupported (got ${JSON.stringify(metrics[metric])})`);
          }
        }
        continue;
      }
      problems.push(`processes.${role}.platformUnsupported ${JSON.stringify(metrics.platformUnsupported)} is not an exemption on ${result.platform}`);
    }
    for (const metric of metricsFor(role)) {
      if (!(metric in (metrics ?? {}))) problems.push(`processes.${role}.${metric} missing`);
    }
    for (const metric of requiredMetrics(result.outBytes ?? 0, role)) {
      if (metrics?.[metric] === null || metrics?.[metric] === undefined) {
        problems.push(`processes.${role}.${metric} is null`);
      }
    }
  }
  if ('daemon' in (result.processes ?? {}) && !Number.isInteger(result.tunnelSidecarWrites)) {
    problems.push('tunnelSidecarWrites is not an integer');
  }
  return problems;
}

/**
 * The validateResult problems that make a finished run unverified (exit 4): a required metric that
 * is null or missing, a bad sidecar count, no process, or a misused webview exemption.
 */
export function blockingProblems(problems) {
  return problems.filter((problem) => / is null$| missing$|not an integer|no processes|platformUnsupported/.test(problem));
}

// ---------------------------------------------------------------------------------------------
// --compare and --gates is
// ---------------------------------------------------------------------------------------------

/**
 * Relative regression check. Every metric is "lower is better", so a metric regresses when the
 * current value exceeds the baseline by more than `maxRegressPct` percent and by more than its
 * REGRESS_FLOORS slack. Without slack a zero baseline regresses on any positive value. A role or
 * metric the baseline has but the current run lost is a regression too: a gate must not pass by
 * measuring less. The one exception is a macOS `webview` role exempt as `macos-xpc` in the run
 * and unmeasured in the baseline: it is listed in `skipped`, never judged. A baseline that did
 * measure it still regresses as missing.
 */
export function compareResults(current, baseline, maxRegressPct = DEFAULT_MAX_REGRESS_PCT) {
  const regressions = [];
  const checked = [];
  const skipped = [];
  const judge = (name, metric, before, after) => {
    if (before === null || before === undefined) return;
    if (after === null || after === undefined) {
      regressions.push({ name, baseline: before, current: after ?? null, pct: null, reason: 'missing-in-current' });
      return;
    }
    const pct = before === 0 ? (after === 0 ? 0 : Infinity) : ((after - before) / before) * 100;
    const floor = REGRESS_FLOORS[metric] ?? 0;
    checked.push({ name, baseline: before, current: after, pct, floor });
    if (isRegression(metric, before, after, maxRegressPct)) regressions.push({ name, baseline: before, current: after, pct, floor, reason: 'regressed' });
  };
  const baselineWebview = baseline.processes?.[WEBVIEW_ROLE];
  const webviewExempt = isWebviewExempt(current.platform, current.processes?.[WEBVIEW_ROLE])
    && !WEBVIEW_METRICS.some((metric) => Number.isFinite(baselineWebview?.[metric]));
  if (webviewExempt) skipped.push({ name: WEBVIEW_ROLE, reason: `platform-unsupported:${WEBVIEW_UNSUPPORTED_MACOS}` });
  for (const [role, metrics] of Object.entries(baseline.processes ?? {})) {
    if (role === WEBVIEW_ROLE && webviewExempt) continue;
    const now = current.processes?.[role];
    if (!now) {
      regressions.push({ name: `${role}`, baseline: 'present', current: null, pct: null, reason: 'role-missing-in-current' });
      continue;
    }
    for (const metric of metricsFor(role)) judge(`${role}.${metric}`, metric, metrics?.[metric], now[metric]);
  }
  judge('tunnelSidecarWrites', 'tunnelSidecarWrites', baseline.tunnelSidecarWrites, current.tunnelSidecarWrites);
  return { ok: regressions.length === 0, regressions, checked, skipped, maxRegressPct };
}

/**
 * The `--compare` rule for one lower-is-better metric: `after` is worse than `before` by more
 * than `maxRegressPct` percent and by more than the metric's REGRESS_FLOORS slack.
 */
export function isRegression(metric, before, after, maxRegressPct = DEFAULT_MAX_REGRESS_PCT) {
  const floor = REGRESS_FLOORS[metric] ?? 0;
  return (before === 0 ? after > 0 : after > before * (1 + maxRegressPct / 100)) && after - before > floor;
}

/**
 * What `footprintBytes` measures on each platform (result.params.footprintSource): the memory the
 * process holds in RAM. Windows used the commit charge (PrivateMemorySize64) before the private
 * working set; a result without the field is read as its platform's pre-field source, so an old
 * Windows baseline is refused instead of compared across two different quantities.
 */
export const FOOTPRINT_SOURCES = Object.freeze({ darwin: 'phys_footprint', linux: 'pss', win32: 'privateWorkingSet' });
const LEGACY_FOOTPRINT_SOURCES = Object.freeze({ darwin: 'phys_footprint', linux: 'pss', win32: 'privateBytes' });

/** The footprint source a result (or a `{ platform, params }` shape) was measured with; null if unknown. */
export function footprintSourceOf(result) {
  if (typeof result?.params?.footprintSource === 'string') return result.params.footprintSource;
  const os = String(result?.platform ?? '').split('-')[0];
  return LEGACY_FOOTPRINT_SOURCES[os] ?? null;
}

/**
 * Windows commit charge of one role (samples' `commitBytes`) as { commitMiBP50, commitMiBMax }, or
 * {} when no sample carries it (every other platform). Reported only: commit is not physical memory.
 */
export function summarizeCommit(samples = []) {
  const commit = samples.map((sample) => sample.commitBytes).filter(Number.isFinite);
  if (commit.length === 0) return {};
  return { commitMiBP50: round(percentile(commit, 50) / MIB, 2), commitMiBMax: round(Math.max(...commit) / MIB, 2) };
}

/**
 * Why `baseline` cannot be compared with a run of `current` ({ platform, scenario, params }); empty
 * when it can. Numbers from another platform, scenario or workload size say nothing about this
 * change, so perf-gate refuses the comparison (exit 2) instead of reporting a fake pass or fail.
 */
export function baselineMismatches(baseline, current) {
  const problems = [];
  if (baseline?.platform !== current.platform) problems.push(`platform ${baseline?.platform} != ${current.platform}`);
  if (baseline?.scenario !== current.scenario) problems.push(`scenario ${baseline?.scenario} != ${current.scenario}`);
  // Another platform is already refused; on the same one, two footprint sources are two quantities.
  const footprintBefore = footprintSourceOf(baseline);
  const footprintNow = footprintSourceOf(current);
  if (baseline?.platform === current.platform && footprintBefore !== footprintNow) {
    problems.push(`params.footprintSource ${footprintBefore} != ${footprintNow}`);
  }
  for (const key of ['sessions', 'minutes', 'bytesPerTick', 'keeper']) {
    const before = baseline?.params?.[key];
    const now = current.params?.[key];
    if (before !== now) problems.push(`params.${key} ${JSON.stringify(before)} != ${JSON.stringify(now)}`);
  }
  // A gui run's hidden panes carry the scrollback they printed while shown and, with
  // --gui-stream-hidden-only, all of the streamed output: a baseline with another hidden-tab load
  // measured another workload.
  if (current.scenario === 'gui') {
    for (const [key, absent] of [['guiShownOutputLines', 0], ['guiStreamHiddenOnly', false]]) {
      const before = baseline?.params?.[key] ?? absent;
      const now = current.params?.[key] ?? absent;
      if (before !== now) problems.push(`params.${key} ${JSON.stringify(before)} != ${JSON.stringify(now)}`);
    }
  }
  return problems;
}

export function formatRegression(entry, maxRegressPct) {
  if (entry.reason !== 'regressed') return `REGRESS ${entry.name}: ${entry.reason} (baseline ${entry.baseline})`;
  const pct = Number.isFinite(entry.pct) ? `+${entry.pct.toFixed(1)}%` : '+inf%';
  const floor = entry.floor ? ` and > +${entry.floor}` : '';
  return `REGRESS ${entry.name} ${entry.baseline} -> ${entry.current} (${pct} > ${maxRegressPct}%${floor})`;
}

const sumRoles = (result, roles, metric) => {
  let total = 0;
  let seen = 0;
  for (const role of roles) {
    const value = result.processes?.[role]?.[metric];
    if (Number.isFinite(value)) {
      total += value;
      seen += 1;
    }
  }
  return seen > 0 ? total : null;
};

/**
 * The machine-checkable rows of the plan's `## Success criteria` table for one result:
 *   IS-1 idle:  daemon wakeupsPerSec <= 2, daemon childForks == 0, keeper cpuPctAvg <= 0.02,
 *               tunnelSidecarWrites == 0                       (row run: --sessions 20 --minutes 10)
 *   IS-2 busy:  daemon+keeper cpuSecPerMiBOut <= 60% of baseline           (--sessions 50, baseline)
 *   IS-2 gui:   daemon+keeper+gui cpuSecPerMiBOut <= 60% of baseline       (gui --bytes-per-tick, --sessions 50, baseline)
 *   IS-3 busy:  daemon+keeper footprintMiBMax <= 70% of baseline          (--sessions 50 --minutes 10)
 *   IS-8 gui:   per-pane footprint delta needs two pane counts; never evaluable from one run
 * Status: `pass`/`fail`; `skipped` when the row does not apply to this run (no keeper, no
 * baseline, not idle); `unverified` when the run is smaller than the row's own run, because a
 * 4-session 1-minute pass says nothing about 20 sessions over 10 minutes. Never a pass by default.
 */
export const GATE_ROWS = Object.freeze({
  idle: { sessions: 20, minutes: 10 },
  busy: { sessions: 50, minutes: 10 },
  gui: { sessions: 50 },
});

/** The row parameters `params` falls short of, as `key >= need (got n)` strings. */
function shortfall(params, need) {
  const missing = [];
  for (const [key, value] of Object.entries(need)) {
    const got = params?.[key];
    if (!(Number(got) >= value)) missing.push(`${key} >= ${value} (got ${got})`);
  }
  return missing;
}

export function evaluateIsGates(result, baseline = null) {
  const gates = [];
  const params = result.params ?? {};
  const rows = GATE_ROWS[result.scenario] ?? {};
  const add = (gate, ok, detail, need = rows) => {
    const missing = shortfall(params, need);
    if (missing.length > 0) gates.push({ gate, status: 'unverified', detail: `${detail}; run smaller than the row: ${missing.join(', ')}` });
    else gates.push({ gate, status: ok ? 'pass' : 'fail', detail });
  };
  const skip = (gate, detail) => gates.push({ gate, status: 'skipped', detail });
  const metric = (role, name) => result.processes?.[role]?.[name] ?? null;
  if (result.scenario === 'idle') {
    const wake = metric('daemon', 'wakeupsPerSec');
    add('IS-1 daemon.wakeupsPerSec <= 2', wake !== null && wake <= 2, `${wake}`);
    const forks = metric('daemon', 'childForks');
    add('IS-1/IS-5 daemon.childForks == 0', forks === 0, `${forks}`);
    if (result.processes?.keeper) {
      const keeperCpu = metric('keeper', 'cpuPctAvg');
      add('IS-1 keeper.cpuPctAvg <= 0.02', keeperCpu !== null && keeperCpu <= 0.02, `${keeperCpu}`);
    } else {
      skip('IS-1 keeper.cpuPctAvg <= 0.02', 'no keeper in this run (every PTY is daemon-owned)');
    }
    add('IS-1/IS-5 tunnelSidecarWrites == 0', result.tunnelSidecarWrites === 0, `${result.tunnelSidecarWrites}`);
  } else if (result.scenario === 'busy') {
    if (!baseline) {
      skip('IS-2 cpuSecPerMiBOut <= 60% of baseline', 'needs --compare <baseline.json>');
      skip('IS-3 footprintMiBMax <= 70% of baseline', 'needs --compare <baseline.json>');
    } else {
      // busy launches no GUI; the GUI's share of IS-2 is judged by a busy gui run (below).
      const cpuRoles = ['daemon', 'keeper'];
      const now = sumRoles(result, cpuRoles, 'cpuSecPerMiBOut');
      const before = sumRoles(baseline, cpuRoles, 'cpuSecPerMiBOut');
      add('IS-2 daemon+keeper cpuSecPerMiBOut <= 60% of baseline',
        now !== null && before !== null && now <= before * 0.6, `${now} vs baseline ${before}`, { sessions: rows.sessions });
      const memRoles = ['daemon', 'keeper'];
      const mem = sumRoles(result, memRoles, 'footprintMiBMax');
      const memBefore = sumRoles(baseline, memRoles, 'footprintMiBMax');
      add('IS-3 daemon+keeper footprintMiBMax <= 70% of baseline',
        mem !== null && memBefore !== null && mem <= memBefore * 0.7, `${mem} vs baseline ${memBefore}`);
    }
  } else if (result.scenario === 'gui') {
    const gate = 'IS-2 daemon+keeper+gui cpuSecPerMiBOut <= 60% of baseline';
    if (!((params.bytesPerTick ?? 0) > 0)) skip(gate, 'idle gui run (needs --bytes-per-tick)');
    else if (!baseline) skip(gate, 'needs --compare <gui baseline.json>');
    else {
      const cpuRoles = ['daemon', 'keeper', 'gui'];
      const now = sumRoles(result, cpuRoles, 'cpuSecPerMiBOut');
      const before = sumRoles(baseline, cpuRoles, 'cpuSecPerMiBOut');
      const guiMissing = result.processes?.gui?.cpuSecPerMiBOut == null || baseline.processes?.gui?.cpuSecPerMiBOut == null;
      add(gate, !guiMissing && now !== null && before !== null && now <= before * 0.6,
        guiMissing ? 'gui cpuSecPerMiBOut missing in the run or the baseline' : `${now} vs baseline ${before}`, GATE_ROWS.gui);
    }
    skip('IS-8 per-pane footprint delta <= baseline - 6 MiB', 'needs two gui runs with different pane counts');
  }
  return gates;
}

/**
 * The wave-2 rows (`--gates wave2`, plan cpu-mem-optimization-wave2-20261220), judged against a
 * post-Wave-1 baseline measured on the same host and build profile:
 *   W2 busy: daemon footprintMiBP50 <= 75% of baseline (>= 25% less); daemon cpuSecPerMiBOut and
 *            wakeupsPerSec not regressed (isRegression: worse by > max-regress % and its slack)
 *   W2 gui:  hibernatedCount > 0 (--gui-cycle-tabs --gui-show-check: the QA `memory` receipt);
 *            the webview role measured on Linux/Windows (only the metrics it records, never
 *            wakeups/childForks) or the macos-xpc exemption on macOS; initialDesktopChunkBytes
 *            <= the baseline's when both runs carry one (the baseline is the budget); under
 *            hidden-tab load (guiHiddenTabLoad) with a baseline, gui footprintMiBP50 at most
 *            WAVE2_GUI_FOOTPRINT_LOAD_LIMIT and gui cpuPctAvg or wakeupsPerSec at most
 *            WAVE2_GUI_HIDDEN_LOAD_LIMIT of the baseline's, so
 *            hibernating busy or heavy hidden panes has to show up as less GUI memory and cpu
 *            (skipped without hidden-tab load or a baseline, so an idle gui A/B is judged as before)
 *   W2 idle: every role's required metrics present; daemon cpuPctAvg, footprintMiBP50,
 *            wakeupsPerSec and childForks not regressed
 * The targets are relative, so a busy/idle row with no baseline is unverified, never skipped. A
 * vacuous gui run (no pane hibernated, hibernatedCount not reported, webview not measured off
 * macOS) is unverified, never a pass. A run smaller than its row is unverified as in GATE_ROWS.
 * The Wave-1 rows (GATE_ROWS, evaluateIsGates) are separate and unchanged.
 */
export const WAVE2_GATE_ROWS = Object.freeze({
  idle: { sessions: 20, minutes: 3 },
  busy: { sessions: 50, minutes: 3 },
  gui: { sessions: 12, minutes: 3 },
});
/** The busy daemon's P50 footprint must be at most this fraction of the baseline's. */
export const WAVE2_FOOTPRINT_LIMIT = 0.75;
/** Lines each hidden pane prints while shown for a gui run to carry heavy hidden scrollback. */
export const WAVE2_GUI_HEAVY_SHOWN_LINES = 2000;
/**
 * Under hidden-tab load the GUI's cpuPctAvg or wakeupsPerSec must be at most this fraction of the
 * baseline's: 5% is above the run-to-run noise of an idle gui A/B on one host (-0.1% wakeups), so a
 * pass is a measured reduction, not noise.
 */
export const WAVE2_GUI_HIDDEN_LOAD_LIMIT = 0.95;
/**
 * Under hidden-tab load the GUI's P50 footprint must be at most this fraction of the baseline's.
 * Hibernation can release only what the hidden panes' terminals hold: in the heavy Linux A/B
 * (24 sessions, 5000 shown lines, 4096 B/s into every hidden pane) that is 12.7 MB of a 236 MiB
 * process, about 5%, so a 5% bar would demand all of it back with no overhead at all. 3% is still
 * above the footprint noise measured on one host: +1.75% in an idle gui A/B and 0.86% between two
 * runs of the same baseline binary under the heavy load.
 */
export const WAVE2_GUI_FOOTPRINT_LOAD_LIMIT = 0.97;

/**
 * The load a gui run put on its hidden tabs, from its params; null when it put none. Hidden panes
 * exist only with --gui-cycle-tabs (params.guiShownThenHidden > 0); they are loaded when the window
 * streams output into them (bytesPerTick > 0) or when each printed at least
 * WAVE2_GUI_HEAVY_SHOWN_LINES lines of scrollback while it was shown.
 */
export function guiHiddenTabLoad(params = {}) {
  const hiddenPanes = Number(params.guiShownThenHidden) || 0;
  const bytesPerTick = Number(params.bytesPerTick) || 0;
  const shownLines = Number(params.guiShownOutputLines) || 0;
  const streaming = bytesPerTick > 0;
  const heavyScrollback = shownLines >= WAVE2_GUI_HEAVY_SHOWN_LINES;
  if (!(hiddenPanes > 0) || (!streaming && !heavyScrollback)) return null;
  return { hiddenPanes, bytesPerTick, shownLines, streaming, heavyScrollback, streamHiddenOnly: params.guiStreamHiddenOnly === true };
}

export function evaluateWave2Gates(result, baseline = null, { maxRegressPct = DEFAULT_MAX_REGRESS_PCT } = {}) {
  const gates = [];
  const missing = shortfall(result.params ?? {}, WAVE2_GATE_ROWS[result.scenario] ?? {});
  const add = (gate, status, detail) => {
    if (status !== 'skipped' && missing.length > 0) {
      gates.push({ gate, status: 'unverified', detail: `${detail}; run smaller than the row: ${missing.join(', ')}` });
    } else gates.push({ gate, status, detail });
  };
  const value = (run, role, metric) => run?.processes?.[role]?.[metric] ?? null;
  const notRegressed = (role, metric) => {
    const gate = `W2 ${result.scenario} ${role}.${metric} not regressed`;
    if (!baseline) return add(gate, 'unverified', 'needs --compare <post-Wave-1 baseline.json>');
    const before = value(baseline, role, metric);
    const now = value(result, role, metric);
    if (!Number.isFinite(before) || !Number.isFinite(now)) return add(gate, 'unverified', `${now} vs baseline ${before}: not measured in both`);
    add(gate, isRegression(metric, before, now, maxRegressPct) ? 'fail' : 'pass', `${now} vs baseline ${before}`);
  };
  if (result.scenario === 'busy') {
    const gate = `W2 busy daemon.footprintMiBP50 <= ${WAVE2_FOOTPRINT_LIMIT * 100}% of baseline`;
    const before = value(baseline, 'daemon', 'footprintMiBP50');
    const now = value(result, 'daemon', 'footprintMiBP50');
    if (!baseline) add(gate, 'unverified', 'needs --compare <post-Wave-1 busy baseline.json>');
    else if (!Number.isFinite(before) || !Number.isFinite(now)) add(gate, 'unverified', `${now} vs baseline ${before}: not measured in both`);
    else add(gate, now <= before * WAVE2_FOOTPRINT_LIMIT ? 'pass' : 'fail', `${now} vs baseline ${before}`);
    notRegressed('daemon', 'cpuSecPerMiBOut');
    notRegressed('daemon', 'wakeupsPerSec');
  } else if (result.scenario === 'idle') {
    const roles = Object.entries(result.processes ?? {});
    const absent = roles.flatMap(([role, metrics]) => requiredMetrics(result.outBytes ?? 0, role)
      .filter((metric) => !Number.isFinite(metrics?.[metric]))
      .map((metric) => `${role}.${metric}`));
    if (roles.length === 0) add('W2 idle process metrics valid', 'unverified', 'no processes measured');
    else add('W2 idle process metrics valid', absent.length === 0 ? 'pass' : 'unverified', absent.length === 0 ? roles.map(([role]) => role).join(', ') : `null: ${absent.join(', ')}`);
    for (const metric of ['cpuPctAvg', 'footprintMiBP50', 'wakeupsPerSec', 'childForks']) notRegressed('daemon', metric);
  } else if (result.scenario === 'gui') {
    const count = result.hibernatedCount;
    if (Number.isInteger(count) && count > 0) add('W2 gui hibernatedCount > 0', 'pass', `${count}`);
    else if (count === 0) add('W2 gui hibernatedCount > 0', 'unverified', '0: no hidden pane hibernated in the window, the run proves nothing');
    else add('W2 gui hibernatedCount > 0', 'unverified', `${count ?? null}: not reported (needs a local-split-qa GUI with --gui-cycle-tabs --gui-show-check --gui-shown-output-lines N)`);

    const webviewGate = 'W2 gui webview measured (macOS: macos-xpc exemption)';
    const webview = result.processes?.[WEBVIEW_ROLE];
    if (!webview) add(webviewGate, 'unverified', `processes.${WEBVIEW_ROLE} missing`);
    else if (webview.platformUnsupported !== undefined) {
      const exempt = isWebviewExempt(result.platform, webview) && WEBVIEW_METRICS.every((metric) => webview[metric] === null);
      add(webviewGate, exempt ? 'pass' : 'unverified', exempt
        ? `platformUnsupported ${WEBVIEW_UNSUPPORTED_MACOS}`
        : `platformUnsupported ${JSON.stringify(webview.platformUnsupported)} is not an exemption on ${result.platform}`);
    } else {
      const absent = requiredMetrics(result.outBytes ?? 0, WEBVIEW_ROLE).filter((metric) => !Number.isFinite(webview[metric]));
      if (absent.length > 0) add(webviewGate, 'unverified', `null: ${absent.join(', ')}`);
      else if (!(webview.processCount > 0)) add(webviewGate, 'unverified', `processCount ${webview.processCount}`);
      else add(webviewGate, 'pass', `processCount ${webview.processCount}, rssBytes ${webview.rssBytes}, footprintMiBP50 ${webview.footprintMiBP50}`);
    }

    const chunkGate = 'W2 gui initialDesktopChunkBytes <= baseline';
    const chunk = result.initialDesktopChunkBytes;
    const budget = baseline?.initialDesktopChunkBytes;
    if (!Number.isFinite(chunk)) add(chunkGate, 'skipped', 'not measured (needs --gui-serve-dist)');
    else if (!Number.isFinite(budget)) add(chunkGate, 'skipped', `${chunk}: no budget, the baseline carries no initialDesktopChunkBytes`);
    else add(chunkGate, chunk <= budget ? 'pass' : 'fail', `${chunk} vs baseline ${budget}`);

    const footprintPct = Math.round(WAVE2_GUI_FOOTPRINT_LOAD_LIMIT * 100);
    const cpuPct = Math.round(WAVE2_GUI_HIDDEN_LOAD_LIMIT * 100);
    const footprintGate = `W2 gui footprintMiBP50 <= ${footprintPct}% of baseline under hidden-tab load`;
    const cpuGate = `W2 gui cpuPctAvg or wakeupsPerSec <= ${cpuPct}% of baseline under hidden-tab load`;
    const load = guiHiddenTabLoad(result.params);
    if (!load) {
      const detail = `no hidden-tab load (needs --gui-cycle-tabs with --bytes-per-tick > 0 or --gui-shown-output-lines >= ${WAVE2_GUI_HEAVY_SHOWN_LINES})`;
      add(footprintGate, 'skipped', detail);
      add(cpuGate, 'skipped', detail);
    } else if (!baseline) {
      add(footprintGate, 'skipped', 'needs --compare <gui baseline.json> measured under the same hidden-tab load');
      add(cpuGate, 'skipped', 'needs --compare <gui baseline.json> measured under the same hidden-tab load');
    } else {
      const reduced = (metric, limit) => {
        const before = value(baseline, 'gui', metric);
        const now = value(result, 'gui', metric);
        if (!Number.isFinite(before) || !Number.isFinite(now)) return { ok: null, detail: `${metric} ${now} vs baseline ${before}: not measured in both` };
        return { ok: now <= before * limit, detail: `${metric} ${now} vs baseline ${before}` };
      };
      const footprint = reduced('footprintMiBP50', WAVE2_GUI_FOOTPRINT_LOAD_LIMIT);
      add(footprintGate, footprint.ok === null ? 'unverified' : footprint.ok ? 'pass' : 'fail', footprint.detail);
      const cpu = reduced('cpuPctAvg', WAVE2_GUI_HIDDEN_LOAD_LIMIT);
      const wake = reduced('wakeupsPerSec', WAVE2_GUI_HIDDEN_LOAD_LIMIT);
      const detail = `${cpu.detail}; ${wake.detail}`;
      if (cpu.ok === true || wake.ok === true) add(cpuGate, 'pass', detail);
      else if (cpu.ok === null && wake.ok === null) add(cpuGate, 'unverified', detail);
      else add(cpuGate, 'fail', detail);
    }
  }
  return gates;
}

/**
 * Exit code and verdict of a run that completed its sampling window. A null required metric is
 * unverified (4) before anything else; a regression or a failed gate is 1; a gate the run was too
 * small to evaluate is unverified (4); otherwise pass (0). The gates are either profile's
 * (evaluateIsGates or evaluateWave2Gates): a vacuous wave-2 gui row is an unverified gate, so it
 * exits 4 unless something regressed.
 */
export function decideVerdict({ problems = [], comparison = null, gates = null }) {
  if (problems.length > 0) return { exitCode: EXIT.unverified, verdict: 'unverified' };
  if ((comparison && !comparison.ok) || (gates ?? []).some((gate) => gate.status === 'fail')) {
    return { exitCode: EXIT.regressed, verdict: 'regressed' };
  }
  if ((gates ?? []).some((gate) => gate.status === 'unverified')) return { exitCode: EXIT.unverified, verdict: 'unverified' };
  return { exitCode: EXIT.pass, verdict: 'pass' };
}

/** summary.md: the table a human reads next to result.json. */
export function renderSummary(result, { comparison = null, gates = null } = {}) {
  const lines = [];
  lines.push(`# perf gate: ${result.scenario}`);
  lines.push('');
  lines.push(`- platform: ${result.platform}`);
  lines.push(`- git: ${result.gitSha ?? 'unknown'}`);
  lines.push(`- params: \`${JSON.stringify(result.params)}\``);
  lines.push(`- verdict: ${result.verdict} (exit ${result.exitCode})`);
  lines.push(`- tunnelSidecarWrites: ${result.tunnelSidecarWrites}`);
  if (result.outBytes) lines.push(`- output produced: ${(result.outBytes / MIB).toFixed(2)} MiB`);
  lines.push('');
  lines.push(`| process | ${METRICS.join(' | ')} |`);
  lines.push(`| --- | ${METRICS.map(() => '---').join(' | ')} |`);
  for (const [role, metrics] of Object.entries(result.processes ?? {})) {
    const own = metricsFor(role);
    lines.push(`| ${role} | ${METRICS.map((metric) => (own.includes(metric) ? (metrics?.[metric] ?? 'null') : '-')).join(' | ')} |`);
  }
  const webview = result.processes?.[WEBVIEW_ROLE];
  if (webview?.platformUnsupported) lines.push('', `- webview: platformUnsupported ${webview.platformUnsupported} (${webview.detail ?? 'not measured'})`);
  else if (webview) lines.push('', `- webview: rssBytes ${webview.rssBytes ?? 'null'}, processCount ${webview.processCount ?? 'null'}`);
  if ('hibernatedCount' in result) lines.push(`- hibernatedCount: ${result.hibernatedCount ?? 'null'}`);
  if ('initialDesktopChunkBytes' in result) lines.push(`- initialDesktopChunkBytes: ${result.initialDesktopChunkBytes ?? 'null'}`);
  if (result.errors?.length) {
    lines.push('', '## errors', '', ...result.errors.map((error) => `- ${error}`));
  }
  if (result.notes?.length) {
    lines.push('', '## notes', '', ...result.notes.map((note) => `- ${note}`));
  }
  if (comparison) {
    lines.push('', `## compare (max regress ${comparison.maxRegressPct}%)`, '');
    if (comparison.regressions.length === 0) lines.push('- no regressions');
    for (const entry of comparison.regressions) lines.push(`- ${formatRegression(entry, comparison.maxRegressPct)}`);
    for (const entry of comparison.skipped ?? []) lines.push(`- SKIPPED ${entry.name}: ${entry.reason}`);
  }
  if (gates) {
    lines.push('', '## success-criteria gates', '');
    for (const gate of gates) lines.push(`- ${gate.status.toUpperCase()} ${gate.gate}: ${gate.detail}`);
  }
  return `${lines.join('\n')}\n`;
}
