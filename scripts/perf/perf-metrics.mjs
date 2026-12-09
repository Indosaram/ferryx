// Pure half of scripts/perf/perf-gate.mjs: the parsers for every platform sampler's output, the
// per-process metric arithmetic, the result schema, `--compare` regression logic and the absolute
// gates from the plan's `## Success criteria` table. Nothing here spawns, reads a clock or touches
// the filesystem, so scripts/perf/perf-metrics.test.mjs can pin all of it with fixture strings.

const MIB = 1024 * 1024;

export const RESULT_SCHEMA_VERSION = 1;
export const SCENARIOS = Object.freeze(['idle', 'busy', 'helper', 'gui']);
/** Every per-process metric in result.json, in the order summary.md prints them. */
export const METRICS = Object.freeze([
  'cpuPctAvg',
  'cpuSecPerMiBOut',
  'threadsMax',
  'footprintMiBP50',
  'footprintMiBMax',
  'wakeupsPerSec',
  'childForks',
]);
export const DEFAULT_MAX_REGRESS_PCT = 5;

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

/** `ps -A -o pid=,ppid=` (optionally `,comm=`) as rows; lines that do not parse are skipped. */
export function parsePsTable(stdout) {
  const rows = [];
  for (const line of String(stdout ?? '').split('\n')) {
    const match = /^\s*(\d+)\s+(\d+)(?:\s+(.*))?$/.exec(line);
    if (!match) continue;
    rows.push({ pid: Number(match[1]), ppid: Number(match[2]), comm: (match[3] ?? '').trim() });
  }
  return rows;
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
 * fields are counted from the LAST `)`. Returns utime/stime in clock ticks, ppid and num_threads.
 */
export function parseProcStat(text) {
  const raw = String(text ?? '');
  const close = raw.lastIndexOf(')');
  if (close < 0) return null;
  // Fields after comm start at field 3 (state).
  const fields = raw.slice(close + 1).trim().split(/\s+/);
  if (fields.length < 18) return null;
  const at = (field) => Number(fields[field - 3]);
  const parsed = { ppid: at(4), utimeTicks: at(14), stimeTicks: at(15), threads: at(20) };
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
 * perf-gate.mjs). Kinds: `s` = per-process sample `{ p: [{ Id, Cpu, Th, Priv }] }`, `c` = child
 * pids `{ p: <parent>, kids: [...] }`. ConvertTo-Json collapses a one-element array to an object,
 * so both shapes are accepted. Returns null for anything else.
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
  if (value.k === 's') {
    return {
      kind: 'sample',
      processes: list(value.p)
        .filter((entry) => entry && Number.isInteger(entry.Id))
        .map((entry) => ({
          pid: entry.Id,
          cpuSec: Number.isFinite(entry.Cpu) ? entry.Cpu : null,
          threads: Number.isFinite(entry.Th) ? entry.Th : null,
          privateBytes: Number.isFinite(entry.Priv) ? entry.Priv : null,
        })),
    };
  }
  if (value.k === 'c' && Number.isInteger(value.p)) {
    return { kind: 'children', parent: value.p, children: list(value.kids).filter(Number.isInteger) };
  }
  return null;
}

/**
 * One `Get-Counter` sample (CounterSamples as `[{ Path, InstanceName, CookedValue }]`) holding both
 * `\Thread(<name>*)\Context Switches/sec` and `\Thread(<name>*)\ID Process`. Thread instances are
 * named `<process>/<thread index>` and several processes can share a name (the daemon and the GUI
 * are both `ferryx`), so the rate is summed only over instances whose ID Process is `pid`.
 */
export function sumThreadContextSwitches(samples, pid) {
  const list = Array.isArray(samples) ? samples : samples ? [samples] : [];
  const owner = new Map();
  const rate = new Map();
  for (const sample of list) {
    const path = String(sample?.Path ?? '').toLowerCase();
    const instance = String(sample?.InstanceName ?? '');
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
 *   childForks: integer | null
 *   outBytes: bytes the workload made the session children print during the window (0 = idle)
 *
 * A metric with fewer observations than it needs is null, never a guess: cpu and cumulative
 * wakeups need two points, the rest one.
 */
export function summarizeRole({ samples = [], wakeups = null, childForks = null, outBytes = 0 }) {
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
  };
}

/** Metrics a role must report for the run to count; `cpuSecPerMiBOut` only when output was produced. */
export function requiredMetrics(outBytes) {
  return METRICS.filter((metric) => metric !== 'cpuSecPerMiBOut' || outBytes > 0);
}

/**
 * Schema check for result.json: returns a list of problems (empty = valid). Every role must carry
 * every METRICS key (null allowed by the schema) and every required metric must be non-null; a
 * scenario with a daemon must report `tunnelSidecarWrites`.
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
  const required = requiredMetrics(result.outBytes ?? 0);
  for (const [role, metrics] of roles) {
    for (const metric of METRICS) {
      if (!(metric in (metrics ?? {}))) problems.push(`processes.${role}.${metric} missing`);
    }
    for (const metric of required) {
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

// ---------------------------------------------------------------------------------------------
// --compare and --gates is
// ---------------------------------------------------------------------------------------------

/**
 * Relative regression check. Every metric is "lower is better", so a metric regresses when the
 * current value exceeds the baseline by more than `maxRegressPct` percent. A zero baseline
 * regresses on any positive value (there is no percentage of zero). A role or metric the baseline
 * has but the current run lost is a regression too: a gate must not pass by measuring less.
 */
export function compareResults(current, baseline, maxRegressPct = DEFAULT_MAX_REGRESS_PCT) {
  const regressions = [];
  const checked = [];
  const limit = 1 + maxRegressPct / 100;
  const judge = (name, before, after) => {
    if (before === null || before === undefined) return;
    if (after === null || after === undefined) {
      regressions.push({ name, baseline: before, current: after ?? null, pct: null, reason: 'missing-in-current' });
      return;
    }
    const pct = before === 0 ? (after === 0 ? 0 : Infinity) : ((after - before) / before) * 100;
    checked.push({ name, baseline: before, current: after, pct });
    const regressed = before === 0 ? after > 0 : after > before * limit;
    if (regressed) regressions.push({ name, baseline: before, current: after, pct, reason: 'regressed' });
  };
  for (const [role, metrics] of Object.entries(baseline.processes ?? {})) {
    const now = current.processes?.[role];
    if (!now) {
      regressions.push({ name: `${role}`, baseline: 'present', current: null, pct: null, reason: 'role-missing-in-current' });
      continue;
    }
    for (const metric of METRICS) judge(`${role}.${metric}`, metrics?.[metric], now[metric]);
  }
  judge('tunnelSidecarWrites', baseline.tunnelSidecarWrites, current.tunnelSidecarWrites);
  return { ok: regressions.length === 0, regressions, checked, maxRegressPct };
}

export function formatRegression(entry, maxRegressPct) {
  if (entry.reason !== 'regressed') return `REGRESS ${entry.name}: ${entry.reason} (baseline ${entry.baseline})`;
  const pct = Number.isFinite(entry.pct) ? `+${entry.pct.toFixed(1)}%` : '+inf%';
  return `REGRESS ${entry.name} ${entry.baseline} -> ${entry.current} (${pct} > ${maxRegressPct}%)`;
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
 *               tunnelSidecarWrites == 0
 *   IS-1/IS-7 helper: helper cpuPctAvg <= 0.05; helper threadsMax <= 12 on unix
 *   IS-2 busy:  daemon+keeper+gui cpuSecPerMiBOut <= 60% of baseline        (needs --compare)
 *   IS-3 busy:  daemon+keeper footprintMiBMax <= 70% of baseline            (needs --compare)
 *   IS-8 gui:   per-pane footprint delta needs two pane counts; never evaluable from one run
 * A gate that needs data this run does not have is `skipped` with its reason, never `pass`.
 */
export function evaluateIsGates(result, baseline = null, platform = result.platform ?? '') {
  const gates = [];
  const add = (gate, ok, detail) => gates.push({ gate, status: ok ? 'pass' : 'fail', detail });
  const skip = (gate, detail) => gates.push({ gate, status: 'skipped', detail });
  const metric = (role, name) => result.processes?.[role]?.[name] ?? null;
  const unix = !String(platform).startsWith('win32');
  if (result.scenario === 'idle') {
    const wake = metric('daemon', 'wakeupsPerSec');
    add('IS-1 daemon.wakeupsPerSec <= 2', wake !== null && wake <= 2, `${wake}`);
    const forks = metric('daemon', 'childForks');
    add('IS-1/IS-5 daemon.childForks == 0', forks === 0, `${forks}`);
    if (result.processes?.keeper) {
      const keeperCpu = metric('keeper', 'cpuPctAvg');
      add('IS-1 keeper.cpuPctAvg <= 0.02', keeperCpu !== null && keeperCpu <= 0.02, `${keeperCpu}`);
    } else {
      skip('IS-1 keeper.cpuPctAvg <= 0.02', 'no keeper in this run (--keeper off)');
    }
    add('IS-1/IS-5 tunnelSidecarWrites == 0', result.tunnelSidecarWrites === 0, `${result.tunnelSidecarWrites}`);
  } else if (result.scenario === 'helper') {
    const cpu = metric('helper', 'cpuPctAvg');
    add('IS-1/IS-7 helper.cpuPctAvg <= 0.05', cpu !== null && cpu <= 0.05, `${cpu}`);
    if (unix) {
      const threads = metric('helper', 'threadsMax');
      add('IS-7 helper.threadsMax <= 12 (unix)', threads !== null && threads <= 12, `${threads}`);
    } else {
      skip('IS-7 helper.threadsMax <= 12 (unix)', 'Windows keeps one ConPTY reader thread per PTY');
    }
  } else if (result.scenario === 'busy') {
    if (!baseline) {
      skip('IS-2 cpuSecPerMiBOut <= 60% of baseline', 'needs --compare <baseline.json>');
      skip('IS-3 footprintMiBMax <= 70% of baseline', 'needs --compare <baseline.json>');
    } else {
      const cpuRoles = ['daemon', 'keeper', 'gui'];
      const now = sumRoles(result, cpuRoles, 'cpuSecPerMiBOut');
      const before = sumRoles(baseline, cpuRoles, 'cpuSecPerMiBOut');
      add('IS-2 daemon+keeper+gui cpuSecPerMiBOut <= 60% of baseline',
        now !== null && before !== null && now <= before * 0.6, `${now} vs baseline ${before}`);
      const memRoles = ['daemon', 'keeper'];
      const mem = sumRoles(result, memRoles, 'footprintMiBMax');
      const memBefore = sumRoles(baseline, memRoles, 'footprintMiBMax');
      add('IS-3 daemon+keeper footprintMiBMax <= 70% of baseline',
        mem !== null && memBefore !== null && mem <= memBefore * 0.7, `${mem} vs baseline ${memBefore}`);
    }
  } else if (result.scenario === 'gui') {
    skip('IS-8 per-pane footprint delta <= baseline - 6 MiB', 'needs two gui runs with different pane counts');
  }
  return gates;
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
    lines.push(`| ${role} | ${METRICS.map((metric) => (metrics?.[metric] ?? 'null')).join(' | ')} |`);
  }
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
  }
  if (gates) {
    lines.push('', '## success-criteria gates', '');
    for (const gate of gates) lines.push(`- ${gate.status.toUpperCase()} ${gate.gate}: ${gate.detail}`);
  }
  return `${lines.join('\n')}\n`;
}
