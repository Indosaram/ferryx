import { describe, expect, test } from 'bun:test';

import { readFileSync } from 'node:fs';
import path from 'node:path';

import {
  EXIT,
  GATE_ROWS,
  METRICS,
  REGRESS_FLOORS,
  WAVE2_GATE_ROWS,
  WAVE2_GUI_HEAVY_SHOWN_LINES,
  WAVE2_GUI_FOOTPRINT_LOAD_LIMIT,
  WAVE2_GUI_HIDDEN_LOAD_LIMIT,
  WEBVIEW_METRICS,
  FOOTPRINT_SOURCES,
  aggregateWebviewSample,
  baselineMismatches,
  blockingProblems,
  compareResults,
  createSwitchTracker,
  decideVerdict,
  descendantsOf,
  evaluateIsGates,
  evaluateWave2Gates,
  footprintSourceOf,
  formatRegression,
  guiHiddenTabLoad,
  isRegression,
  isWebviewExempt,
  isWebviewProcessName,
  parseLinuxProcRow,
  parsePowershellLine,
  parseWindowsProcessTable,
  parseProcStat,
  parseProcStatus,
  parsePsCpuTime,
  parsePsThreadCount,
  parseSmapsRollupPss,
  parseSmapsRollupRss,
  parseTopStream,
  percentile,
  renderSummary,
  requiredMetrics,
  summarizeCommit,
  summarizeRole,
  summarizeWebview,
  sumThreadContextSwitches,
  trackTaskSwitches,
  validateResult,
  webviewDescendants,
  webviewUnsupported,
} from './perf-metrics.mjs';
import { parseMacFootprint } from '../lib/perf-fixture.mjs';

const MIB = 1024 * 1024;

describe('unix ps parsers', () => {
  test('cpu time: macOS minutes past 59, Linux hours and days, fractions', () => {
    expect(parsePsCpuTime('0:01.23')).toBeCloseTo(1.23, 6);
    expect(parsePsCpuTime(' 1745:26.78\n')).toBeCloseTo(1745 * 60 + 26.78, 6);
    expect(parsePsCpuTime('01:02:03')).toBe(3723);
    expect(parsePsCpuTime('2-00:00:01')).toBe(2 * 86_400 + 1);
    expect(parsePsCpuTime('')).toBeNull();
    expect(parsePsCpuTime('n/a')).toBeNull();
  });

  test('thread count from ps -M is lines minus the header', () => {
    const out = [
      'USER            PID   TT   %CPU STAT PRI     STIME     UTIME COMMAND',
      'indo          4242   ??    0.0 S    31T   0:00.01   0:00.02 /tmp/ferryx --daemon',
      '              4242         0.0 S    31T   0:00.00   0:00.00 ',
      '              4242         0.0 S    31T   0:00.00   0:00.00 ',
      '',
    ].join('\n');
    expect(parsePsThreadCount(out)).toBe(3);
    expect(parsePsThreadCount('')).toBeNull();
    expect(parsePsThreadCount('garbage\nline')).toBeNull();
  });
});

describe('macOS parsers', () => {
  test('footprint header in each unit', () => {
    expect(parseMacFootprint('ferryx [123]: 64-bit    Footprint: 1616 KB (16384 bytes per page)')).toBe(1616 * 1024);
    expect(parseMacFootprint('x [1]: 64-bit    Footprint: 12.5 MB (16384 bytes per page)')).toBe(Math.round(12.5 * MIB));
    expect(parseMacFootprint('no header')).toBeNull();
  });

  test('top stream: cumulative idlew/csw keyed to top timestamps, other pids ignored', () => {
    const text = [
      'Processes: 1054 total, 23 running',
      '2026/12/09 19:28:08',
      'Load Avg: 47.66, 45.06, 38.76 ',
      '',
      'PID    IDLEW  CSW',
      '71348  10     792 ',
      'Processes: 1079 total',
      '2026/12/09 19:28:09',
      '',
      'PID    IDLEW  CSW',
      '71348  12+    1383+',
      '2026/12/09 19:28:11',
      'PID    IDLEW  CSW',
      '99     5      5',
      '71348  15+    1938+',
    ].join('\n');
    const rows = parseTopStream(text, 71348);
    expect(rows.map((row) => [row.idlew, row.csw])).toEqual([[10, 792], [12, 1383], [15, 1938]]);
    expect(rows[2].at - rows[0].at).toBe(3000);
    expect(parseTopStream(text, 5)).toEqual([]);
  });
});

describe('linux /proc parsers', () => {
  test('stat counts fields after the last paren, so a comm with spaces and parens parses', () => {
    const fields = ['S', '1', '4242', '4242', '0', '-1', '4194560', '100', '0', '0', '0', '250', '75', '7', '5', '20', '0', '9', '0'];
    const stat = `4243 (ferryx (daemon) x) ${fields.join(' ')} 12345 6789`;
    expect(parseProcStat(stat)).toEqual({ ppid: 1, utimeTicks: 250, stimeTicks: 75, childTicks: 12, threads: 9 });
    expect(parseProcStat('4243 (short) S 1')).toBeNull();
    expect(parseProcStat('no paren')).toBeNull();
  });

  test('status threads and context switches', () => {
    const status = 'Name:\tferryx\nThreads:\t17\nvoluntary_ctxt_switches:\t1200\nnonvoluntary_ctxt_switches:\t34\n';
    expect(parseProcStatus(status)).toEqual({ threads: 17, voluntary: 1200, nonvoluntary: 34 });
    expect(parseProcStatus('')).toEqual({ threads: null, voluntary: null, nonvoluntary: null });
  });

  test('smaps_rollup Pss in bytes, not Rss', () => {
    const rollup = '55d0-7ffe ---p 00000000 00:00 0 [rollup]\nRss:              20480 kB\nPss:              10240 kB\nPss_Anon:          8000 kB\n';
    expect(parseSmapsRollupPss(rollup)).toBe(10240 * 1024);
    expect(parseSmapsRollupPss('Rss: 1 kB')).toBeNull();
  });
});

describe('windows parsers', () => {
  test('sampler lines: array and collapsed single-object shapes', () => {
    expect(parsePowershellLine('{"k":"s","p":[{"Id":10,"Cpu":1.5,"Th":12,"Priv":1048576}]}')).toEqual({
      kind: 'sample', processes: [{ pid: 10, cpuSec: 1.5, threads: 12, privateBytes: 1048576, privateWorkingSetBytes: null }],
    });
    // Pws is the private working set (physical); Priv the commit charge. A host that cannot report
    // Pws sends null, which stays null.
    expect(parsePowershellLine('{"k":"s","p":[{"Id":10,"Cpu":1,"Th":2,"Priv":4194304,"Pws":1048576}]}').processes[0])
      .toMatchObject({ privateBytes: 4194304, privateWorkingSetBytes: 1048576 });
    expect(parsePowershellLine('{"k":"s","p":[{"Id":10,"Cpu":1,"Th":2,"Priv":4194304,"Pws":null}]}').processes[0].privateWorkingSetBytes).toBeNull();
    expect(parsePowershellLine('{"k":"s","p":{"Id":10,"Cpu":2,"Th":3,"Priv":4}}').processes).toHaveLength(1);
    expect(parsePowershellLine('{"k":"c","p":10,"kids":[11,12]}')).toBeNull();
    expect(parsePowershellLine('not json')).toBeNull();
    expect(parsePowershellLine('{"k":"x"}')).toBeNull();
  });

  test('context switches are summed only over thread instances owned by the pid', () => {
    const samples = [
      { Path: '\\\\host\\thread(ferryx/0)\\context switches/sec', InstanceName: 'ferryx/0', CookedValue: 3 },
      { Path: '\\\\host\\thread(ferryx/1)\\context switches/sec', InstanceName: 'ferryx/1', CookedValue: 4 },
      { Path: '\\\\host\\thread(ferryx#1/0)\\context switches/sec', InstanceName: 'ferryx#1/0', CookedValue: 100 },
      { Path: '\\\\host\\thread(ferryx/0)\\id process', InstanceName: 'ferryx/0', CookedValue: 500 },
      { Path: '\\\\host\\thread(ferryx/1)\\id process', InstanceName: 'ferryx/1', CookedValue: 500 },
      { Path: '\\\\host\\thread(ferryx#1/0)\\id process', InstanceName: 'ferryx#1/0', CookedValue: 600 },
    ];
    expect(sumThreadContextSwitches(samples, 500)).toBe(7);
    expect(sumThreadContextSwitches(samples, 600)).toBe(100);
    expect(sumThreadContextSwitches(samples, 700)).toBeNull();
  });
});

describe('metrics', () => {
  const samples = [
    { at: 0, cpuSec: 10, threads: 20, footprintBytes: 100 * MIB },
    { at: 1000, cpuSec: null, threads: 24, footprintBytes: null },
    { at: 2000, cpuSec: 10.5, threads: 22, footprintBytes: 120 * MIB },
    { at: 4000, cpuSec: 11, threads: null, footprintBytes: 110 * MIB },
  ];

  test('cpu average is the delta over wall time; footprint p50/max; threads max', () => {
    const metrics = summarizeRole({
      samples,
      wakeups: { kind: 'cumulative', points: [{ at: 0, count: 100 }, { at: 4000, count: 140 }] },
      childForks: 0,
      childSpawnsLongLived: 1,
      outBytes: 0,
    });
    expect(metrics).toEqual({
      cpuPctAvg: 25,
      cpuSecPerMiBOut: null,
      threadsMax: 24,
      footprintMiBP50: 110,
      footprintMiBMax: 120,
      wakeupsPerSec: 10,
      childForks: 0,
      childSpawnsLongLived: 1,
    });
  });

  test('cpu per MiB only when output was produced; windows wakeups are a mean rate', () => {
    const metrics = summarizeRole({
      samples,
      wakeups: { kind: 'rate', points: [{ at: 0, rate: 2 }, { at: 1, rate: 4 }] },
      childForks: 3,
      outBytes: 2 * MIB,
    });
    expect(metrics.cpuSecPerMiBOut).toBe(0.5);
    expect(metrics.wakeupsPerSec).toBe(3);
    expect(metrics.childForks).toBe(3);
  });

  test('too few observations are null, never zero', () => {
    const metrics = summarizeRole({ samples: [samples[0]], wakeups: { kind: 'cumulative', points: [{ at: 0, count: 1 }] } });
    expect(metrics.cpuPctAvg).toBeNull();
    expect(metrics.wakeupsPerSec).toBeNull();
    expect(metrics.childForks).toBeNull();
    expect(metrics.childSpawnsLongLived).toBeNull();
    expect(summarizeRole({}).footprintMiBP50).toBeNull();
  });

  test('nearest-rank percentile', () => {
    expect(percentile([5, 1, 3], 50)).toBe(3);
    expect(percentile([1, 2, 3, 4], 50)).toBe(2);
    expect(percentile([], 50)).toBeNull();
  });
});

function result(overrides = {}) {
  const role = {
    cpuPctAvg: 1, cpuSecPerMiBOut: null, threadsMax: 30, footprintMiBP50: 50, footprintMiBMax: 60, wakeupsPerSec: 8, childForks: 0, childSpawnsLongLived: 0,
  };
  return {
    scenario: 'idle',
    platform: 'darwin-arm64',
    gitSha: 'abc',
    // Big enough for every Success-criteria row, so the gate tests below test the thresholds.
    params: { sessions: 50, minutes: 10, ptys: 40, dagSubs: 4, bytesPerTick: 0, keeper: 'off' },
    outBytes: 0,
    processes: { daemon: { ...role } },
    tunnelSidecarWrites: 0,
    ...overrides,
  };
}

describe('result schema', () => {
  test('a complete idle result is valid; cpuSecPerMiBOut is only required with output', () => {
    expect(validateResult(result())).toEqual([]);
    expect(requiredMetrics(0)).not.toContain('cpuSecPerMiBOut');
    expect(requiredMetrics(1)).toEqual(METRICS);
    expect(validateResult(result({ outBytes: 10 }))).toContain('processes.daemon.cpuSecPerMiBOut is null');
  });

  test('a null required metric, a missing key or a missing sidecar count is reported', () => {
    const broken = result();
    broken.processes.daemon.wakeupsPerSec = null;
    delete broken.processes.daemon.threadsMax;
    broken.tunnelSidecarWrites = null;
    const problems = validateResult(broken);
    expect(problems).toContain('processes.daemon.wakeupsPerSec is null');
    expect(problems).toContain('processes.daemon.threadsMax missing');
    expect(problems).toContain('tunnelSidecarWrites is not an integer');
    expect(validateResult(result({ processes: {} }))).toContain('no processes measured');
  });
});

describe('--compare', () => {
  test('within tolerance passes; worse by more than max-regress fails with one entry per metric', () => {
    const baseline = result();
    const ok = result();
    ok.processes.daemon.cpuPctAvg = 1.04;
    expect(compareResults(ok, baseline, 5).ok).toBe(true);

    const worse = result();
    worse.processes.daemon.cpuPctAvg = 2;
    worse.processes.daemon.threadsMax = 33;
    const comparison = compareResults(worse, baseline, 5);
    expect(comparison.ok).toBe(false);
    expect(comparison.regressions.map((entry) => entry.name)).toEqual(['daemon.cpuPctAvg', 'daemon.threadsMax']);
    expect(comparison.regressions[0].pct).toBe(100);
    expect(formatRegression(comparison.regressions[0], 5)).toMatch(/^REGRESS daemon\.cpuPctAvg /);
  });

  test('halving the baseline cpu is a regression of the current run', () => {
    const current = result();
    const baseline = result();
    baseline.processes.daemon.cpuPctAvg = current.processes.daemon.cpuPctAvg / 2;
    const comparison = compareResults(current, baseline);
    expect(comparison.ok).toBe(false);
    expect(comparison.regressions[0].name).toBe('daemon.cpuPctAvg');
  });

  test('zero baselines, lost roles and lost metrics all regress; improvements never do', () => {
    const baseline = result({ tunnelSidecarWrites: 0, processes: { daemon: { ...result().processes.daemon }, keeper: { ...result().processes.daemon } } });
    const current = result({ tunnelSidecarWrites: 3 });
    current.processes.daemon.cpuPctAvg = 0.1;
    current.processes.daemon.wakeupsPerSec = null;
    const names = compareResults(current, baseline).regressions.map((entry) => `${entry.name}:${entry.reason}`);
    expect(names).toContain('keeper:role-missing-in-current');
    expect(names).toContain('daemon.wakeupsPerSec:missing-in-current');
    expect(names).toContain('tunnelSidecarWrites:regressed');
    expect(names).not.toContain('daemon.cpuPctAvg:regressed');
  });
});

describe('--gates is', () => {
  const statuses = (gates) => Object.fromEntries(gates.map((gate) => [gate.gate.split(' ')[0] + ' ' + gate.gate.split(' ')[1], gate.status]));

  test('idle: wakeups, forks, sidecar writes; keeper skipped when absent', () => {
    const gates = evaluateIsGates(result());
    expect(gates.filter((gate) => gate.status === 'fail')).toHaveLength(1); // wakeups 8 > 2
    expect(gates.find((gate) => gate.status === 'skipped').gate).toMatch(/keeper/);
    const quiet = result();
    quiet.processes.daemon.wakeupsPerSec = 1.5;
    expect(evaluateIsGates(quiet).every((gate) => gate.status !== 'fail')).toBe(true);
    quiet.tunnelSidecarWrites = 1;
    expect(evaluateIsGates(quiet).some((gate) => gate.status === 'fail')).toBe(true);
  });

  test('busy needs a baseline; with one it compares the summed roles', () => {
    const busy = result({ scenario: 'busy', outBytes: MIB });
    busy.processes.daemon.cpuSecPerMiBOut = 0.5;
    expect(evaluateIsGates(busy).map((gate) => gate.status)).toEqual(['skipped', 'skipped']);
    const baseline = result({ scenario: 'busy' });
    baseline.processes.daemon.cpuSecPerMiBOut = 1;
    baseline.processes.daemon.footprintMiBMax = 100;
    expect(evaluateIsGates(busy, baseline).map((gate) => gate.status)).toEqual(['pass', 'pass']);
    baseline.processes.daemon.footprintMiBMax = 80;
    expect(evaluateIsGates(busy, baseline).map((gate) => gate.status)).toEqual(['pass', 'fail']);
  });

  test('gui: IS-2 judges daemon+keeper+gui cpu per MiB of a busy gui run against a gui baseline', () => {
    expect(statuses(evaluateIsGates(result({ scenario: 'gui' })))).toEqual({ 'IS-2 daemon+keeper+gui': 'skipped', 'IS-8 per-pane': 'skipped' });
    const role = (cpuSecPerMiBOut) => ({ ...result().processes.daemon, cpuSecPerMiBOut });
    const busyGui = (daemon, gui, params = {}) => result({
      scenario: 'gui', outBytes: MIB, params: { sessions: 50, minutes: 2, bytesPerTick: 12288, keeper: 'off', ...params },
      processes: { daemon: role(daemon), gui: role(gui) },
    });
    const is2 = (run, baseline) => evaluateIsGates(run, baseline).find((gate) => gate.gate.startsWith('IS-2'));
    expect(is2(busyGui(0.1, 0.4), null).status).toBe('skipped');
    // the daemon alone got cheaper, the GUI did not: 0.1 + 0.9 = 1.0 > 0.6 * (0.5 + 0.9)
    expect(is2(busyGui(0.1, 0.9), busyGui(0.5, 0.9))).toMatchObject({ status: 'fail', detail: '1 vs baseline 1.4' });
    expect(is2(busyGui(0.1, 0.4), busyGui(0.5, 0.9)).status).toBe('pass');
    const noGui = busyGui(0.1, 0.4);
    noGui.processes.gui.cpuSecPerMiBOut = null;
    expect(is2(noGui, busyGui(0.5, 0.9)).status).toBe('fail');
    expect(is2(busyGui(0.1, 0.4, { sessions: 4 }), busyGui(0.5, 0.9, { sessions: 4 })).status).toBe('unverified');
  });
});

describe('--compare slack for counts and event rates', () => {
  test('one or two extra events over a zero or small baseline are noise, a periodic timer is not', () => {
    const baseline = result();
    const noisy = result({ tunnelSidecarWrites: 2 });
    noisy.processes.daemon.childForks = 2;
    noisy.processes.daemon.threadsMax = 32;
    noisy.processes.daemon.wakeupsPerSec = 10;
    noisy.processes.daemon.cpuPctAvg = 1.015;
    expect(compareResults(noisy, baseline, 1).regressions).toEqual([]);
    const timer = result({ tunnelSidecarWrites: 12 });
    timer.processes.daemon.childForks = 7;
    timer.processes.daemon.wakeupsPerSec = 10.5;
    const names = compareResults(timer, baseline, 5).regressions.map((entry) => entry.name);
    expect(names).toEqual(['daemon.wakeupsPerSec', 'daemon.childForks', 'tunnelSidecarWrites']);
    expect(formatRegression(compareResults(timer, baseline, 5).regressions[1], 5)).toBe('REGRESS daemon.childForks 0 -> 7 (+inf% > 5% and > +2)');
  });

  test('metrics without slack still regress on any rise over a zero baseline', () => {
    expect(REGRESS_FLOORS.footprintMiBMax).toBeUndefined();
    const baseline = result();
    baseline.processes.daemon.footprintMiBMax = 0;
    expect(compareResults(result(), baseline).regressions.map((entry) => entry.name)).toEqual(['daemon.footprintMiBMax']);
  });
});

describe('baseline compatibility', () => {
  const shape = (overrides = {}) => ({ platform: 'linux-x64', scenario: 'idle', params: { sessions: 20, minutes: 10, bytesPerTick: 0, keeper: 'off' }, ...overrides });

  test('a baseline from the same platform, scenario and workload is comparable', () => {
    expect(baselineMismatches(shape(), shape())).toEqual([]);
  });

  test('another platform, scenario or workload size is refused, every difference named', () => {
    const other = shape({ platform: 'darwin-arm64', params: { sessions: 50, minutes: 10, bytesPerTick: 0, keeper: 'on' } });
    expect(baselineMismatches(other, shape())).toEqual([
      'platform darwin-arm64 != linux-x64',
      'params.sessions 50 != 20',
      'params.keeper "on" != "off"',
    ]);
    expect(baselineMismatches(shape({ scenario: 'busy' }), shape())).toEqual(['scenario busy != idle']);
    expect(baselineMismatches(null, shape()).length).toBeGreaterThan(0);
  });

  test('a gui baseline must carry the same hidden-tab load; an absent key is the light default', () => {
    const gui = (params = {}) => shape({ scenario: 'gui', params: { sessions: 24, minutes: 3, bytesPerTick: 4096, keeper: 'off', ...params } });
    expect(baselineMismatches(gui({ guiShownOutputLines: 0 }), gui())).toEqual([]);
    expect(baselineMismatches(gui({ guiStreamHiddenOnly: false }), gui())).toEqual([]);
    expect(baselineMismatches(gui({ guiShownOutputLines: 500 }), gui({ guiShownOutputLines: 5000, guiStreamHiddenOnly: true }))).toEqual([
      'params.guiShownOutputLines 500 != 5000',
      'params.guiStreamHiddenOnly false != true',
    ]);
    // Outside gui the keys do not exist and are never compared.
    expect(baselineMismatches(shape({ params: { sessions: 20, minutes: 10, bytesPerTick: 0, keeper: 'off', guiShownOutputLines: 9 } }), shape())).toEqual([]);
  });

  test('a Windows baseline measured as commit charge is refused against a private-working-set run', () => {
    const win = (footprintSource) => shape({ platform: 'win32-x64', params: { sessions: 20, minutes: 10, bytesPerTick: 0, keeper: 'off', ...(footprintSource ? { footprintSource } : {}) } });
    expect(FOOTPRINT_SOURCES.win32).toBe('privateWorkingSet');
    expect(footprintSourceOf(win(null))).toBe('privateBytes');
    expect(baselineMismatches(win(null), win('privateWorkingSet'))).toEqual(['params.footprintSource privateBytes != privateWorkingSet']);
    expect(baselineMismatches(win('privateWorkingSet'), win('privateWorkingSet'))).toEqual([]);
    // Linux and macOS never changed source, so their older baselines stay comparable.
    expect(baselineMismatches(shape(), shape({ params: { ...shape().params, footprintSource: 'pss' } }))).toEqual([]);
  });

  test('the Windows commit charge is reported per role only when sampled', () => {
    expect(summarizeCommit([{ commitBytes: 100 * MIB }, { commitBytes: null }, { commitBytes: 140 * MIB }, { commitBytes: 120 * MIB }]))
      .toEqual({ commitMiBP50: 120, commitMiBMax: 140 });
    expect(summarizeCommit([{ footprintBytes: MIB }])).toEqual({});
  });
});

describe('Success-criteria gate preconditions', () => {
  test('a run smaller than the row is unverified, never pass or fail', () => {
    const small = result({ params: { sessions: 4, minutes: 1, bytesPerTick: 0, keeper: 'off' } });
    small.processes.daemon.wakeupsPerSec = 0;
    const gates = evaluateIsGates(small);
    expect(gates.filter((gate) => gate.status !== 'skipped').every((gate) => gate.status === 'unverified')).toBe(true);
    expect(gates[0].detail).toContain('sessions >= 20 (got 4)');
    expect(gates[0].detail).toContain('minutes >= 10 (got 1)');
  });

  test('rows: idle 20 x 10 min, busy 50 sessions (IS-3 also 10 min)', () => {
    expect(GATE_ROWS).toEqual({
      idle: { sessions: 20, minutes: 10 },
      busy: { sessions: 50, minutes: 10 },
      gui: { sessions: 50 },
    });
    const busy = result({ scenario: 'busy', outBytes: MIB, params: { sessions: 50, minutes: 2, bytesPerTick: 12288, keeper: 'off' } });
    busy.processes.daemon.cpuSecPerMiBOut = 0.5;
    const baseline = result({ scenario: 'busy' });
    baseline.processes.daemon.cpuSecPerMiBOut = 1;
    expect(evaluateIsGates(busy, baseline).map((gate) => gate.status)).toEqual(['pass', 'unverified']);
  });
});

describe('verdict and exit codes', () => {
  const fail = { gate: 'g', status: 'fail' };
  const pass = { gate: 'g', status: 'pass' };
  const unverified = { gate: 'g', status: 'unverified' };
  const skipped = { gate: 'g', status: 'skipped' };

  test('codes are stable', () => {
    expect(EXIT).toEqual({ pass: 0, regressed: 1, guard: 2, processExited: 3, unverified: 4 });
  });

  test('a passing compare with a failing gate exits 1', () => {
    expect(decideVerdict({ comparison: { ok: true }, gates: [pass, fail] })).toEqual({ exitCode: 1, verdict: 'regressed' });
  });

  test('regression beats an unverified gate; a null metric beats everything', () => {
    expect(decideVerdict({ comparison: { ok: false }, gates: [unverified] }).exitCode).toBe(1);
    expect(decideVerdict({ comparison: { ok: true }, gates: [unverified, skipped] })).toEqual({ exitCode: 4, verdict: 'unverified' });
    expect(decideVerdict({ problems: ['x is null'], comparison: { ok: false }, gates: [fail] }).exitCode).toBe(4);
  });

  test('no compare, no gates or only skipped gates pass', () => {
    expect(decideVerdict({}).exitCode).toBe(0);
    expect(decideVerdict({ comparison: { ok: true }, gates: [pass, skipped] }).exitCode).toBe(0);
  });
});

describe('--gates wave2', () => {
  const host = { ...result().processes.daemon };
  const byGate = (gates) => Object.fromEntries(gates.map((gate) => [gate.gate, gate.status]));
  // The CLI's own verdict path: schema problems, --compare and the wave-2 rows.
  const verdict = (run, baseline = null) => decideVerdict({
    problems: blockingProblems(validateResult(run)),
    comparison: baseline ? compareResults(run, baseline) : null,
    gates: evaluateWave2Gates(run, baseline),
  });

  const busy = (daemon = {}, overrides = {}) => result({
    scenario: 'busy',
    platform: 'linux-x64',
    outBytes: 50 * MIB,
    params: { sessions: 50, minutes: 3, bytesPerTick: 12288, keeper: 'off' },
    processes: { daemon: { ...host, cpuSecPerMiBOut: 0.5, footprintMiBP50: 200, footprintMiBMax: 220, wakeupsPerSec: 50, ...daemon } },
    ...overrides,
  });
  const busyBaseline = busy();

  const webview = (overrides = {}) => ({ cpuPctAvg: 3, cpuSecPerMiBOut: null, threadsMax: 40, footprintMiBP50: 100, footprintMiBMax: 120, rssBytes: 180 * MIB, processCount: 2, ...overrides });
  const gui = (platform, overrides = {}) => result({
    scenario: 'gui',
    platform,
    params: { sessions: 12, minutes: 3, bytesPerTick: 0, keeper: 'off' },
    processes: {
      daemon: { ...host },
      gui: { ...host },
      webview: platform.startsWith('darwin') ? webviewUnsupported() : webview(),
    },
    hibernatedCount: 10,
    ...overrides,
  });
  const hibernationGate = (gates) => gates.find((gate) => gate.gate === 'W2 gui hibernatedCount > 0');
  const webviewGate = (gates) => gates.find((gate) => gate.gate.startsWith('W2 gui webview'));

  test('rows: idle 20 x 3 min, busy 50 x 3 min, gui 12 x 3 min; the Wave-1 rows are untouched', () => {
    expect(WAVE2_GATE_ROWS).toEqual({
      idle: { sessions: 20, minutes: 3 },
      busy: { sessions: 50, minutes: 3 },
      gui: { sessions: 12, minutes: 3 },
    });
    expect(GATE_ROWS).toEqual({ idle: { sessions: 20, minutes: 10 }, busy: { sessions: 50, minutes: 10 }, gui: { sessions: 50 } });
    // A wave-2 sized busy run is still judged by the Wave-1 rows under --gates is, unchanged.
    expect(evaluateIsGates(busy(), busyBaseline).map((gate) => gate.gate)).toEqual([
      'IS-2 daemon+keeper cpuSecPerMiBOut <= 60% of baseline',
      'IS-3 daemon+keeper footprintMiBMax <= 70% of baseline',
    ]);
  });

  test('happy busy: >= 25% less daemon P50 footprint with cheaper cpu and fewer wakeups exits 0', () => {
    const run = busy({ footprintMiBP50: 140, footprintMiBMax: 150, cpuSecPerMiBOut: 0.4, wakeupsPerSec: 40 });
    expect(byGate(evaluateWave2Gates(run, busyBaseline))).toEqual({
      'W2 busy daemon.footprintMiBP50 <= 75% of baseline': 'pass',
      'W2 busy daemon.cpuSecPerMiBOut not regressed': 'pass',
      'W2 busy daemon.wakeupsPerSec not regressed': 'pass',
    });
    expect(verdict(run, busyBaseline)).toEqual({ exitCode: EXIT.pass, verdict: 'pass' });
    // Exactly 25% less is the target, not a miss.
    expect(evaluateWave2Gates(busy({ footprintMiBP50: 150, footprintMiBMax: 150 }), busyBaseline)[0].status).toBe('pass');
  });

  test('failure busy: a P50 footprint reduction under 25% fails the gate (exit 1)', () => {
    const run = busy({ footprintMiBP50: 160, footprintMiBMax: 170, cpuSecPerMiBOut: 0.4, wakeupsPerSec: 40 });
    const [footprint] = evaluateWave2Gates(run, busyBaseline);
    expect(footprint).toMatchObject({ status: 'fail', detail: '160 vs baseline 200' });
    expect(verdict(run, busyBaseline)).toEqual({ exitCode: EXIT.regressed, verdict: 'regressed' });
    // No reduction at all fails too; the Wave-1 compare alone would have passed it.
    expect(compareResults(busy(), busyBaseline).ok).toBe(true);
    expect(verdict(busy(), busyBaseline).exitCode).toBe(EXIT.regressed);
  });

  test('failure busy: a cpu-per-MiB or wakeup regression fails even with the footprint target met', () => {
    const slim = { footprintMiBP50: 140, footprintMiBMax: 150 };
    const cpu = evaluateWave2Gates(busy({ ...slim, cpuSecPerMiBOut: 0.6 }), busyBaseline);
    expect(byGate(cpu)['W2 busy daemon.cpuSecPerMiBOut not regressed']).toBe('fail');
    const wake = evaluateWave2Gates(busy({ ...slim, wakeupsPerSec: 60 }), busyBaseline);
    expect(byGate(wake)['W2 busy daemon.wakeupsPerSec not regressed']).toBe('fail');
    expect(decideVerdict({ gates: wake }).exitCode).toBe(EXIT.regressed);
    // Inside --max-regress and the wakeup slack is noise, not a regression.
    expect(byGate(evaluateWave2Gates(busy({ ...slim, wakeupsPerSec: 51.5 }), busyBaseline))['W2 busy daemon.wakeupsPerSec not regressed']).toBe('pass');
    expect(isRegression('wakeupsPerSec', 50, 51.5)).toBe(false);
    expect(isRegression('cpuSecPerMiBOut', 0.5, 0.6)).toBe(true);
    expect(isRegression('childForks', 0, 2)).toBe(false);
    expect(isRegression('childForks', 0, 3)).toBe(true);
  });

  test('busy without a baseline, or with a baseline missing the metric, is UNVERIFIED (exit 4), never a pass', () => {
    const run = busy({ footprintMiBP50: 140, footprintMiBMax: 150 });
    const gates = evaluateWave2Gates(run, null);
    expect(gates.map((gate) => gate.status)).toEqual(['unverified', 'unverified', 'unverified']);
    expect(gates[0].detail).toContain('needs --compare');
    expect(decideVerdict({ gates }).exitCode).toBe(EXIT.unverified);
    const blind = busy();
    blind.processes.daemon.footprintMiBP50 = null;
    expect(evaluateWave2Gates(run, blind)[0]).toMatchObject({ status: 'unverified', detail: '140 vs baseline null: not measured in both' });
  });

  test('a run smaller than its wave-2 row is unverified, never pass or fail', () => {
    const small = busy({ footprintMiBP50: 160 }, { params: { sessions: 50, minutes: 2, bytesPerTick: 12288, keeper: 'off' } });
    const gates = evaluateWave2Gates(small, busyBaseline);
    expect(gates.every((gate) => gate.status === 'unverified')).toBe(true);
    expect(gates[0].detail).toContain('minutes >= 3 (got 2)');
    const fewPanes = gui('linux-x64', { params: { sessions: 4, minutes: 3, bytesPerTick: 0, keeper: 'off' } });
    expect(hibernationGate(evaluateWave2Gates(fewPanes)).detail).toContain('sessions >= 12 (got 4)');
  });

  test('happy gui: hibernated panes and a measured Linux/Windows webview or the macOS exemption exit 0', () => {
    for (const platform of ['linux-x64', 'win32-x64', 'darwin-arm64']) {
      const run = gui(platform);
      const gates = evaluateWave2Gates(run);
      expect(hibernationGate(gates)).toMatchObject({ status: 'pass', detail: '10' });
      expect(webviewGate(gates).status).toBe('pass');
      expect(verdict(run)).toEqual({ exitCode: EXIT.pass, verdict: 'pass' });
    }
    expect(webviewGate(evaluateWave2Gates(gui('darwin-arm64'))).detail).toBe('platformUnsupported macos-xpc');
  });

  test('gui webview is judged on the metrics it records; it has no wakeups or childForks', () => {
    const run = gui('linux-x64');
    expect(run.processes.webview).not.toHaveProperty('wakeupsPerSec');
    expect(run.processes.webview).not.toHaveProperty('childForks');
    expect(webviewGate(evaluateWave2Gates(run)).status).toBe('pass');
    // A busy gui run must also report the webview's cpu per MiB.
    const busyGui = gui('linux-x64', { outBytes: MIB });
    for (const role of ['daemon', 'gui']) busyGui.processes[role].cpuSecPerMiBOut = 0.2;
    expect(webviewGate(evaluateWave2Gates(busyGui))).toMatchObject({ status: 'unverified', detail: 'null: cpuSecPerMiBOut' });
    busyGui.processes.webview.cpuSecPerMiBOut = 0.3;
    expect(webviewGate(evaluateWave2Gates(busyGui)).status).toBe('pass');
  });

  test('failure gui: hibernatedCount 0, null or missing is UNVERIFIED (exit 4), never a pass', () => {
    for (const platform of ['linux-x64', 'darwin-arm64']) {
      for (const count of [0, null, undefined]) {
        const run = gui(platform, { hibernatedCount: count });
        if (count === undefined) delete run.hibernatedCount;
        const gate = hibernationGate(evaluateWave2Gates(run));
        expect(gate.status).toBe('unverified');
        expect(gate.detail).toMatch(count === 0 ? /^0: no hidden pane hibernated/ : /^null: not reported/);
        expect(verdict(run)).toEqual({ exitCode: EXIT.unverified, verdict: 'unverified' });
      }
    }
    // Wave-1 never asked for hibernation: the same run passes --gates is.
    expect(evaluateIsGates(gui('linux-x64', { hibernatedCount: 0 })).every((gate) => gate.status === 'skipped')).toBe(true);
  });

  test('failure gui: a missing, empty or borrowed-exemption webview off macOS is UNVERIFIED (exit 4)', () => {
    for (const platform of ['linux-x64', 'win32-x64']) {
      const missing = gui(platform);
      delete missing.processes.webview;
      expect(webviewGate(evaluateWave2Gates(missing))).toMatchObject({ status: 'unverified', detail: 'processes.webview missing' });
      expect(verdict(missing).exitCode).toBe(EXIT.unverified);
      // Even with the schema problems out of the way, the gate alone is unverified.
      expect(decideVerdict({ gates: evaluateWave2Gates(missing) }).exitCode).toBe(EXIT.unverified);

      const empty = gui(platform);
      empty.processes.webview = summarizeWebview({ samples: [] });
      expect(webviewGate(evaluateWave2Gates(empty)).status).toBe('unverified');
      expect(decideVerdict({ gates: evaluateWave2Gates(empty) }).exitCode).toBe(EXIT.unverified);

      const none = gui(platform);
      none.processes.webview.processCount = 0;
      expect(webviewGate(evaluateWave2Gates(none))).toMatchObject({ status: 'unverified', detail: 'processCount 0' });

      const borrowed = gui(platform);
      borrowed.processes.webview = webviewUnsupported();
      expect(webviewGate(evaluateWave2Gates(borrowed)).detail).toContain(`is not an exemption on ${platform}`);
      expect(decideVerdict({ gates: evaluateWave2Gates(borrowed) }).exitCode).toBe(EXIT.unverified);
    }
    // macOS without the exemption (or with a silent 0 under it) is unverified as well.
    const bare = gui('darwin-arm64');
    delete bare.processes.webview;
    expect(webviewGate(evaluateWave2Gates(bare)).status).toBe('unverified');
    const silentZero = gui('darwin-arm64');
    silentZero.processes.webview.rssBytes = 0;
    expect(webviewGate(evaluateWave2Gates(silentZero)).status).toBe('unverified');
  });

  test('gui initialDesktopChunkBytes: judged against the baseline when both carry one, else skipped', () => {
    const chunkGate = (run, baseline) => evaluateWave2Gates(run, baseline).find((gate) => gate.gate.includes('initialDesktopChunkBytes'));
    const baseline = gui('linux-x64', { initialDesktopChunkBytes: 900_000 });
    expect(chunkGate(gui('linux-x64'), baseline).status).toBe('skipped');
    expect(chunkGate(gui('linux-x64', { initialDesktopChunkBytes: 400_000 }), null).status).toBe('skipped');
    expect(chunkGate(gui('linux-x64', { initialDesktopChunkBytes: 400_000 }), baseline)).toMatchObject({ status: 'pass', detail: '400000 vs baseline 900000' });
    const heavier = gui('linux-x64', { initialDesktopChunkBytes: 950_000 });
    expect(chunkGate(heavier, baseline).status).toBe('fail');
    expect(verdict(heavier, baseline).exitCode).toBe(EXIT.regressed);
    // A regression outranks a vacuous hibernation row.
    expect(verdict(gui('linux-x64', { initialDesktopChunkBytes: 950_000, hibernatedCount: 0 }), baseline).exitCode).toBe(EXIT.regressed);
  });

  describe('gui under hidden-tab load', () => {
    const heavyGui = (guiMetrics = {}, params = {}) => {
      const run = gui('linux-x64', {
        params: { sessions: 24, minutes: 3, bytesPerTick: 4096, keeper: 'off', guiShownThenHidden: 22, guiShownOutputLines: 5000, guiStreamHiddenOnly: true, ...params },
      });
      run.processes.gui = { ...run.processes.gui, cpuPctAvg: 4, footprintMiBP50: 400, wakeupsPerSec: 1000, ...guiMetrics };
      return run;
    };
    const loadGates = (gates) => {
      const found = gates.filter((gate) => gate.gate.endsWith('under hidden-tab load'));
      expect(found.map((gate) => gate.gate)).toEqual([
        'W2 gui footprintMiBP50 <= 97% of baseline under hidden-tab load',
        'W2 gui cpuPctAvg or wakeupsPerSec <= 95% of baseline under hidden-tab load',
      ]);
      return { footprint: found[0], cpu: found[1] };
    };
    const baseline = heavyGui();

    test('hidden-tab load: hidden panes that stream output or printed heavy scrollback while shown', () => {
      expect(WAVE2_GUI_HEAVY_SHOWN_LINES).toBe(2000);
      expect(WAVE2_GUI_HIDDEN_LOAD_LIMIT).toBe(0.95);
      expect(WAVE2_GUI_FOOTPRINT_LOAD_LIMIT).toBe(0.97);
      expect(guiHiddenTabLoad({})).toBeNull();
      expect(guiHiddenTabLoad(undefined)).toBeNull();
      // No hidden panes (no --gui-cycle-tabs) carry no hidden-tab load, however busy the run.
      expect(guiHiddenTabLoad({ bytesPerTick: 4096, guiShownOutputLines: 5000 })).toBeNull();
      // The Todo 15 workload: idle hidden panes with 500 shown lines each.
      expect(guiHiddenTabLoad({ bytesPerTick: 0, guiShownThenHidden: 10, guiShownOutputLines: 500 })).toBeNull();
      expect(guiHiddenTabLoad({ bytesPerTick: 0, guiShownThenHidden: 10, guiShownOutputLines: 1999 })).toBeNull();
      expect(guiHiddenTabLoad({ bytesPerTick: 0, guiShownThenHidden: 10, guiShownOutputLines: 2000 })).toEqual({
        hiddenPanes: 10, bytesPerTick: 0, shownLines: 2000, streaming: false, heavyScrollback: true, streamHiddenOnly: false,
      });
      expect(guiHiddenTabLoad(heavyGui().params)).toEqual({
        hiddenPanes: 22, bytesPerTick: 4096, shownLines: 5000, streaming: true, heavyScrollback: true, streamHiddenOnly: true,
      });
    });

    test('happy: less GUI footprint and less cpu or fewer wakeups than the baseline exit 0', () => {
      const run = heavyGui({ footprintMiBP50: 300, cpuPctAvg: 3, wakeupsPerSec: 800 });
      const { footprint, cpu } = loadGates(evaluateWave2Gates(run, baseline));
      expect(footprint).toMatchObject({ status: 'pass', detail: 'footprintMiBP50 300 vs baseline 400' });
      expect(cpu).toMatchObject({ status: 'pass', detail: 'cpuPctAvg 3 vs baseline 4; wakeupsPerSec 800 vs baseline 1000' });
      expect(decideVerdict({ gates: evaluateWave2Gates(run, baseline) })).toEqual({ exitCode: EXIT.pass, verdict: 'pass' });
      // Exactly 97% footprint and 95% wakeups are the targets, not misses.
      expect(loadGates(evaluateWave2Gates(heavyGui({ footprintMiBP50: 388, wakeupsPerSec: 950 }), baseline))).toMatchObject({
        footprint: { status: 'pass' }, cpu: { status: 'pass' },
      });
    });

    test('the measured heavy Linux A/B shape passes: -4.3% footprint, -32% cpu, -21% wakeups', () => {
      const before = heavyGui({ footprintMiBP50: 236.15, cpuPctAvg: 2.3889, wakeupsPerSec: 1072.989 });
      const after = heavyGui({ footprintMiBP50: 225.92, cpuPctAvg: 1.6333, wakeupsPerSec: 848.672 });
      const { footprint, cpu } = loadGates(evaluateWave2Gates(after, before));
      expect(footprint).toMatchObject({ status: 'pass', detail: 'footprintMiBP50 225.92 vs baseline 236.15' });
      expect(cpu.status).toBe('pass');
      // Two runs of the same baseline binary differ by 0.86%: noise, not a reduction.
      const rerun = heavyGui({ footprintMiBP50: 238.19, cpuPctAvg: 2.2667, wakeupsPerSec: 1045.389 });
      expect(loadGates(evaluateWave2Gates(before, rerun)).footprint.status).toBe('fail');
    });

    test('either cpu or wakeups dropping by 5% is a measured cpu reduction', () => {
      const slim = { footprintMiBP50: 300 };
      expect(loadGates(evaluateWave2Gates(heavyGui({ ...slim, wakeupsPerSec: 900 }), baseline)).cpu.status).toBe('pass');
      expect(loadGates(evaluateWave2Gates(heavyGui({ ...slim, cpuPctAvg: 3.6 }), baseline)).cpu.status).toBe('pass');
      // Only one measured: that one decides.
      expect(loadGates(evaluateWave2Gates(heavyGui({ ...slim, cpuPctAvg: null, wakeupsPerSec: 900 }), baseline)).cpu.status).toBe('pass');
    });

    test('failure: a flat GUI footprint, or flat cpu and wakeups, under hidden-tab load fails (exit 1)', () => {
      const flatCpu = heavyGui({ footprintMiBP50: 300, cpuPctAvg: 3.9, wakeupsPerSec: 990 });
      expect(loadGates(evaluateWave2Gates(flatCpu, baseline)).cpu).toMatchObject({
        status: 'fail', detail: 'cpuPctAvg 3.9 vs baseline 4; wakeupsPerSec 990 vs baseline 1000',
      });
      expect(decideVerdict({ gates: evaluateWave2Gates(flatCpu, baseline) }).exitCode).toBe(EXIT.regressed);
      // The F4 shape: +1.75% footprint, flat wakeups, though panes hibernated.
      const flat = heavyGui({ footprintMiBP50: 407, cpuPctAvg: 3, wakeupsPerSec: 999 });
      const gates = evaluateWave2Gates(flat, baseline);
      expect(loadGates(gates).footprint).toMatchObject({ status: 'fail', detail: 'footprintMiBP50 407 vs baseline 400' });
      expect(gates.find((gate) => gate.gate === 'W2 gui hibernatedCount > 0').status).toBe('pass');
      expect(decideVerdict({ gates }).exitCode).toBe(EXIT.regressed);
      // Just above 97% is not yet a measured reduction.
      expect(loadGates(evaluateWave2Gates(heavyGui({ footprintMiBP50: 388.5, cpuPctAvg: 3 }), baseline)).footprint.status).toBe('fail');
    });

    test('a metric missing from the run or the baseline is UNVERIFIED (exit 4), never a pass', () => {
      const blind = heavyGui({ footprintMiBP50: null, cpuPctAvg: null, wakeupsPerSec: null });
      const { footprint, cpu } = loadGates(evaluateWave2Gates(heavyGui({ footprintMiBP50: 300, cpuPctAvg: 3 }), blind));
      expect(footprint).toMatchObject({ status: 'unverified', detail: 'footprintMiBP50 300 vs baseline null: not measured in both' });
      expect(cpu.status).toBe('unverified');
      expect(decideVerdict({ gates: evaluateWave2Gates(heavyGui({ footprintMiBP50: 300, cpuPctAvg: 3 }), blind) }).exitCode).toBe(EXIT.unverified);
      // A smaller run than the row stays unverified as every other wave-2 row.
      const small = heavyGui({ footprintMiBP50: 300, cpuPctAvg: 3 }, { minutes: 2 });
      expect(loadGates(evaluateWave2Gates(small, baseline)).footprint.status).toBe('unverified');
    });

    test('without hidden-tab load or without a baseline both rows are skipped, so idle gui A/Bs judge as before', () => {
      // The light Todo 15 fixture: no hidden-tab load, judged exactly as before against a baseline.
      const light = gui('linux-x64');
      const lightGates = loadGates(evaluateWave2Gates(light, gui('linux-x64')));
      expect(lightGates.footprint).toMatchObject({ status: 'skipped' });
      expect(lightGates.cpu.detail).toContain('no hidden-tab load');
      expect(verdict(light, gui('linux-x64'))).toEqual({ exitCode: EXIT.pass, verdict: 'pass' });
      // A loaded run with no --compare: nothing to measure the reduction against.
      const alone = loadGates(evaluateWave2Gates(heavyGui()));
      expect(alone.footprint).toMatchObject({ status: 'skipped', detail: 'needs --compare <gui baseline.json> measured under the same hidden-tab load' });
      expect(decideVerdict({ gates: evaluateWave2Gates(heavyGui()) }).exitCode).toBe(EXIT.pass);
    });
  });

  test('idle: valid metrics and no regression against the baseline exit 0; no baseline is UNVERIFIED', () => {
    const idle = (daemon = {}) => result({
      platform: 'linux-x64', params: { sessions: 20, minutes: 3, bytesPerTick: 0, keeper: 'off' }, processes: { daemon: { ...host, ...daemon } },
    });
    const baseline = idle();
    const gates = evaluateWave2Gates(idle({ wakeupsPerSec: 4, footprintMiBP50: 40 }), baseline);
    expect(byGate(gates)).toEqual({
      'W2 idle process metrics valid': 'pass',
      'W2 idle daemon.cpuPctAvg not regressed': 'pass',
      'W2 idle daemon.footprintMiBP50 not regressed': 'pass',
      'W2 idle daemon.wakeupsPerSec not regressed': 'pass',
      'W2 idle daemon.childForks not regressed': 'pass',
    });
    expect(verdict(idle({ wakeupsPerSec: 4 }), baseline)).toEqual({ exitCode: EXIT.pass, verdict: 'pass' });
    expect(byGate(evaluateWave2Gates(idle({ wakeupsPerSec: 20 }), baseline))['W2 idle daemon.wakeupsPerSec not regressed']).toBe('fail');
    expect(decideVerdict({ gates: evaluateWave2Gates(idle(), null) }).exitCode).toBe(EXIT.unverified);
    const nulled = evaluateWave2Gates(idle({ threadsMax: null }), baseline);
    expect(nulled[0]).toMatchObject({ status: 'unverified', detail: 'null: daemon.threadsMax' });
    expect(evaluateWave2Gates(result({ processes: {} }), baseline)[0]).toMatchObject({ status: 'unverified', detail: 'no processes measured' });
  });
});

describe('linux per-thread context switches', () => {
  test('a thread that exits keeps its switches; a thread born later counts from zero', () => {
    const tracker = createSwitchTracker();
    expect(trackTaskSwitches(tracker, [['100', 1000], ['101', 500]])).toBe(0);
    expect(trackTaskSwitches(tracker, [['100', 1010], ['101', 520], ['102', 7]])).toBe(37);
    // 101 exited: summing the live threads would drop its 20 and go backwards
    expect(trackTaskSwitches(tracker, [['100', 1015], ['102', 9]])).toBe(44);
  });

  test('a reused tid is a new thread, the old one keeps its delta', () => {
    const tracker = createSwitchTracker();
    trackTaskSwitches(tracker, [['5', 100]]);
    trackTaskSwitches(tracker, [['5', 130]]);
    expect(trackTaskSwitches(tracker, [['5', 4]])).toBe(34);
  });
});

describe('windows process tree', () => {
  const rows = [
    { pid: 0, ppid: 0, comm: 'System Idle Process' },
    { pid: 10, ppid: 1, comm: 'ferryx.exe' },
    { pid: 11, ppid: 10, comm: 'conhost.exe' },
    { pid: 12, ppid: 10, comm: 'pwsh.exe' },
    { pid: 13, ppid: 12, comm: 'git.exe' },
    { pid: 20, ppid: 1, comm: 'explorer.exe' },
  ];

  test('every descendant of the roots, roots and strangers excluded, self-parents cannot loop', () => {
    expect(descendantsOf(rows, [10]).map((row) => row.pid).sort()).toEqual([11, 12, 13]);
    expect(descendantsOf(rows, [0])).toEqual([]);
    expect(descendantsOf(rows, [99])).toEqual([]);
  });

  test('a process created before its parent is a stranger whose dead parent had the same pid', () => {
    // Captured shape after a reboot on maho-win: csrss/wininit/winlogon name smss instances (1092,
    // 1216) that exited at boot. A run whose daemon is later handed pid 1092 must not adopt them.
    const table = [
      { pid: 1132, ppid: 1092, comm: 'csrss.exe', created: '134104251990000000' },
      { pid: 1224, ppid: 1092, comm: 'wininit.exe', created: '134104252000000000' },
      { pid: 1308, ppid: 1224, comm: 'services.exe', created: '134104252000000001' },
      { pid: 1092, ppid: 4321, comm: 'ferryx.exe', created: '134104295000000000' },
      { pid: 5000, ppid: 1092, comm: 'OpenConsole.exe', created: '134104295010000000' },
      { pid: 5004, ppid: 5000, comm: 'pwsh.exe', created: '134104295020000000' },
    ];
    expect(descendantsOf(table, [1092]).map((row) => row.comm)).toEqual(['OpenConsole.exe', 'pwsh.exe']);
    // Without creation times (Linux /proc rows) the walk is the plain parent-pid walk.
    expect(descendantsOf(table.map(({ created, ...row }) => row), [1092]).map((row) => row.pid).sort()).toEqual([1132, 1224, 1308, 5000, 5004]);
  });

  test('Get-CimInstance JSON: arrays, a bare object and garbage', () => {
    const text = JSON.stringify([{ ProcessId: 12, ParentProcessId: 10, Name: 'pwsh.exe', Created: '1339' }, { ProcessId: 'x' }]);
    expect(parseWindowsProcessTable(text)).toEqual([{ pid: 12, ppid: 10, comm: 'pwsh.exe', created: '1339' }]);
    expect(parseWindowsProcessTable(JSON.stringify({ ProcessId: 4, ParentProcessId: 0, Name: 'System' }))).toHaveLength(1);
    expect(parseWindowsProcessTable('not json')).toEqual([]);
  });
});

// Captured on a real Linux host (omarchy, x86_64) by the remote gate payload: /proc of a running
// `bun` process and its `ps -o time=`.
describe('captured linux sampler output', () => {
  const fixture = (name) => readFileSync(path.join(import.meta.dir, 'fixtures', name), 'utf8');
  const meta = JSON.parse(fixture('linux-meta.json'));

  test('/proc/<pid>/stat: ppid, cpu ticks and thread count', () => {
    const stat = parseProcStat(fixture('linux-proc-stat.txt'));
    // Fields 14-17 of the captured line are `0 0 0 0`: a 2 s old idle bun has no cpu ticks yet.
    expect(stat).toEqual({ ppid: meta.ppid, utimeTicks: 0, stimeTicks: 0, childTicks: 0, threads: meta.tasks });
  });

  test('/proc/<pid>/status and a task status carry Threads and both switch counters', () => {
    const status = parseProcStatus(fixture('linux-proc-status.txt'));
    expect(status.threads).toBe(meta.tasks);
    const task = parseProcStatus(fixture('linux-proc-task-status.txt'));
    expect(Number.isInteger(task.voluntary) && Number.isInteger(task.nonvoluntary)).toBe(true);
    const tracker = createSwitchTracker();
    trackTaskSwitches(tracker, [[String(meta.tid), task.voluntary + task.nonvoluntary]]);
    expect(trackTaskSwitches(tracker, [[String(meta.tid), task.voluntary + task.nonvoluntary + 3]])).toBe(3);
  });

  test('smaps_rollup Pss in bytes (the captured file says Rss 22120 kB, Pss 6678 kB)', () => {
    expect(parseSmapsRollupPss(fixture('linux-proc-smaps_rollup.txt'))).toBe(6678 * 1024);
  });

  test('ps time', () => {
    expect(parsePsCpuTime(fixture('linux-ps-time.txt'))).toBe(0);
  });
});

// Captured on a real macOS host (maho-mac, arm64) by the todo 2 payload: an idle `bun` process read
// with the exact commands the darwin sampler runs.
describe('captured darwin sampler output', () => {
  const fixture = (name) => readFileSync(path.join(import.meta.dir, 'fixtures', name), 'utf8');
  const meta = JSON.parse(fixture('darwin-meta.json'));

  test('footprint -p: phys_footprint from the header line', () => {
    expect(parseMacFootprint(fixture('darwin-footprint.txt'))).toBe(4273 * 1024);
  });

  test('ps -M: one line per thread under the header', () => {
    expect(parsePsThreadCount(fixture('darwin-ps-M.txt'))).toBe(meta.threads);
  });

  test('ps -o time=', () => {
    expect(parsePsCpuTime(fixture('darwin-ps-time.txt'))).toBeCloseTo(0.01, 6);
  });

  test('top -stats pid,idlew,csw: cumulative csw per sample, one second apart on top\'s clock', () => {
    const samples = parseTopStream(fixture('darwin-top.txt'), meta.pid);
    expect(samples.map((sample) => sample.csw)).toEqual([113, 117, 119]);
    expect(samples.map((sample) => sample.idlew)).toEqual([0, 0, 0]);
    expect(samples[1].at - samples[0].at).toBe(1000);
    expect(samples[2].at - samples[1].at).toBe(1000);
    expect(parseTopStream(fixture('darwin-top.txt'), meta.pid + 1)).toEqual([]);
  });
});

// Captured on a real Windows host (maho-win, x86_64) by the todo 2 payload: an idle `bun` process
// read with windowsSamplerScript, windowsCounterScript and WINDOWS_PROCESS_TABLE_SCRIPT.
describe('captured win32 sampler output', () => {
  const fixture = (name) => readFileSync(path.join(import.meta.dir, 'fixtures', name), 'utf8');
  const meta = JSON.parse(fixture('win32-meta.json'));
  const lines = (name) => fixture(name).split('\n').filter((line) => line.trim().length > 0);

  test('sampler lines: cpu seconds, threads and private bytes of the pid', () => {
    const parsed = lines('win32-sampler.txt').map(parsePowershellLine);
    expect(parsed.length).toBeGreaterThanOrEqual(1);
    for (const line of parsed) {
      // Captured before the sampler reported the private working set: Pws is absent, so null.
      expect(line).toEqual({ kind: 'sample', processes: [{ pid: meta.pid, cpuSec: 0, threads: 3, privateBytes: 58839040, privateWorkingSetBytes: null }] });
    }
  });

  test('Get-Counter: two bun processes share thread InstanceNames, so instances come from the Path', () => {
    const samples = lines('win32-counter.txt').map((line) => JSON.parse(line));
    const expected = [3.9801216802800097, 2.7741700723457314, 3.9270075328840246, 2.948717961319307, 3.9371624928971127];
    expect(samples).toHaveLength(expected.length);
    samples.forEach((sample, index) => expect(sumThreadContextSwitches(sample, meta.pid)).toBeCloseTo(expected[index], 9));
    // The other bun (pid 1924) owns bun/0#1..bun/2#1 plus bun/3..bun/12; keyed on InstanceName it read 0.
    expect(sumThreadContextSwitches(samples[0], 1924)).toBeCloseTo(2.985091260210007, 9);
  });

  test('Win32_Process table: rows, and the pid as a descendant of its parent', () => {
    const rows = parseWindowsProcessTable(fixture('win32-process-table.json'));
    expect(rows).toHaveLength(3);
    const self = rows.find((row) => row.pid === meta.pid);
    expect(self).toMatchObject({ comm: 'bun.exe', created: '134413776872116430' });
    expect(descendantsOf(rows, [self.ppid]).map((row) => row.pid)).toEqual([meta.pid]);
  });
});

describe('webview role', () => {
  const role = { cpuPctAvg: 1, cpuSecPerMiBOut: null, threadsMax: 30, footprintMiBP50: 50, footprintMiBMax: 60, wakeupsPerSec: 1, childForks: 0, childSpawnsLongLived: 0 };
  const measured = (overrides = {}) => ({ cpuPctAvg: 3, cpuSecPerMiBOut: null, threadsMax: 40, footprintMiBP50: 100, footprintMiBMax: 120, rssBytes: 180 * MIB, processCount: 2, ...overrides });
  const gui = (platform, webview, overrides = {}) => ({
    scenario: 'gui',
    platform,
    gitSha: 'abc',
    params: { sessions: 12, minutes: 3, bytesPerTick: 0, keeper: 'off' },
    outBytes: 0,
    processes: { daemon: { ...role }, gui: { ...role }, ...(webview === undefined ? {} : { webview }) },
    tunnelSidecarWrites: 0,
    ...overrides,
  });
  const verdict = (result) => decideVerdict({ problems: blockingProblems(validateResult(result)) });

  // A WebKitGTK GUI (pid 1000) with one helper behind bwrap, an Epiphany with its own helper, and an
  // orphaned helper reparented to init. Linux comm is cut to 15 bytes.
  const linuxTable = [
    { pid: 1, ppid: 0, comm: 'systemd' },
    { pid: 1000, ppid: 900, comm: 'ferryx' },
    { pid: 1001, ppid: 1000, comm: 'bwrap' },
    { pid: 1002, ppid: 1001, comm: 'WebKitWebProces' },
    { pid: 1003, ppid: 1000, comm: 'WebKitNetworkPr' },
    { pid: 1005, ppid: 1000, comm: 'Xvfb' },
    { pid: 1004, ppid: 1, comm: 'WebKitWebProces' },
    { pid: 2000, ppid: 1, comm: 'epiphany' },
    { pid: 2001, ppid: 2000, comm: 'WebKitWebProces' },
  ];
  // A WebView2 GUI (pid 500): browser process under the GUI, renderer/GPU under the browser. Teams
  // runs its own msedgewebview2 tree that is not ours.
  const windowsTable = [
    { pid: 4, ppid: 0, comm: 'System' },
    { pid: 500, ppid: 400, comm: 'ferryx.exe' },
    { pid: 501, ppid: 500, comm: 'msedgewebview2.exe' },
    { pid: 502, ppid: 501, comm: 'msedgewebview2.exe' },
    { pid: 503, ppid: 501, comm: 'MSEdgeWebView2.exe' },
    { pid: 504, ppid: 500, comm: 'conhost.exe' },
    { pid: 800, ppid: 4, comm: 'ms-teams.exe' },
    { pid: 900, ppid: 800, comm: 'msedgewebview2.exe' },
    { pid: 901, ppid: 900, comm: 'msedgewebview2.exe' },
    { pid: 950, ppid: 4, comm: 'msedgewebview2.exe' },
  ];

  test('linux: /proc stat rows and smaps_rollup Rss', () => {
    expect(parseLinuxProcRow(1002, '1002 (WebKitWebProces) S 1001 1002 1002 0 -1 4194560')).toEqual({ pid: 1002, ppid: 1001, comm: 'WebKitWebProces' });
    expect(parseLinuxProcRow(7, '7 (a) (b)) R 3 7 7')).toEqual({ pid: 7, ppid: 3, comm: 'a) (b)' });
    expect(parseLinuxProcRow(7, 'garbage')).toBeNull();
    expect(parseSmapsRollupRss('Rss:               22120 kB\nPss:                6678 kB\n')).toBe(22120 * 1024);
    expect(parseSmapsRollupRss('')).toBeNull();
  });

  test('helper names: Linux comm truncated to 15 bytes, Windows case-insensitive, macOS none', () => {
    expect(isWebviewProcessName('linux', 'WebKitWebProces')).toBe(true);
    expect(isWebviewProcessName('linux', 'WebKitNetworkPr')).toBe(true);
    expect(isWebviewProcessName('linux', 'WebKitWebProcess')).toBe(true);
    expect(isWebviewProcessName('linux', 'WebKitWeb')).toBe(false);
    expect(isWebviewProcessName('linux', 'msedgewebview2.exe')).toBe(false);
    expect(isWebviewProcessName('win32', 'MSEDGEWEBVIEW2.EXE')).toBe(true);
    expect(isWebviewProcessName('win32', 'WebKitWebProcess')).toBe(false);
    expect(isWebviewProcessName('darwin', 'com.apple.WebKit.WebContent')).toBe(false);
  });

  test('linux WebKitGTK: only the GUI\'s descendants count, through bwrap; other apps and orphans do not', () => {
    expect(webviewDescendants('linux', linuxTable, 1000)).toEqual([1002, 1003]);
    expect(webviewDescendants('linux', linuxTable, 31337)).toEqual([]);
  });

  test('windows WebView2: the GUI\'s browser and its children; Teams\' and an orphan msedgewebview2.exe are excluded', () => {
    const pids = webviewDescendants('win32', windowsTable, 500);
    expect(pids).toEqual([501, 502, 503]);
    for (const stranger of [900, 901, 950]) expect(pids).not.toContain(stranger);
  });

  test('windows webview stream lines: helper samples with working set, and the process table', () => {
    expect(parsePowershellLine('{"k":"w","p":[{"Id":501,"Cpu":1.5,"Th":30,"Priv":1048576,"Pws":524288,"Ws":2097152}]}')).toEqual({
      kind: 'webview', processes: [{ pid: 501, cpuSec: 1.5, threads: 30, privateBytes: 1048576, privateWorkingSetBytes: 524288, rssBytes: 2097152 }],
    });
    expect(parsePowershellLine('{"k":"w","p":[]}')).toEqual({ kind: 'webview', processes: [] });
    const table = parsePowershellLine(JSON.stringify({ k: 't', t: { ProcessId: 501, ParentProcessId: 500, Name: 'msedgewebview2.exe' } }));
    expect(table).toEqual({ kind: 'table', rows: [{ pid: 501, ppid: 500, comm: 'msedgewebview2.exe', created: null }] });
  });

  test('aggregation sums the helpers; an exited helper keeps its cpu, a new one counts from zero', () => {
    const tracker = createSwitchTracker();
    const first = aggregateWebviewSample({ at: 0, tracker, perPid: new Map([
      [1002, { cpuSec: 10, threads: 20, footprintBytes: 100 * MIB, rssBytes: 150 * MIB }],
      [1003, { cpuSec: 2, threads: 5, footprintBytes: 20 * MIB, rssBytes: 30 * MIB }],
    ]) });
    expect(first).toEqual({ at: 0, cpuSec: 0, threads: 25, footprintBytes: 120 * MIB, rssBytes: 180 * MIB, processCount: 2 });
    const second = aggregateWebviewSample({ at: 2000, tracker, perPid: new Map([[1002, { cpuSec: 11, threads: 20, footprintBytes: 90 * MIB, rssBytes: 140 * MIB }]]) });
    expect(second).toMatchObject({ cpuSec: 1, threads: 20, processCount: 1 });
    const third = aggregateWebviewSample({ at: 4000, tracker, perPid: new Map([
      [1002, { cpuSec: 12, threads: 21, footprintBytes: 95 * MIB, rssBytes: 145 * MIB }],
      [1006, { cpuSec: 0.5, threads: 4, footprintBytes: 10 * MIB, rssBytes: null }],
    ]) });
    expect(third).toMatchObject({ cpuSec: 2.5, threads: 25, footprintBytes: 105 * MIB, rssBytes: 145 * MIB, processCount: 2 });
    const metrics = summarizeWebview({ samples: [first, second, third] });
    expect(Object.keys(metrics)).toEqual([...WEBVIEW_METRICS]);
    expect(metrics).toEqual({ cpuPctAvg: 62.5, cpuSecPerMiBOut: null, threadsMax: 25, footprintMiBP50: 105, footprintMiBMax: 120, rssBytes: 180 * MIB, processCount: 2 });
  });

  test('no helper seen is null, never 0', () => {
    const tracker = createSwitchTracker();
    const empty = aggregateWebviewSample({ at: 0, tracker, perPid: new Map() });
    expect(empty).toEqual({ at: 0, cpuSec: null, threads: null, footprintBytes: null, rssBytes: null, processCount: null });
    const metrics = summarizeWebview({ samples: [empty, { ...empty, at: 1000 }] });
    expect(Object.values(metrics).every((value) => value === null)).toBe(true);
  });

  test('macOS: an explicit macos-xpc exemption with every metric null', () => {
    const exempt = webviewUnsupported();
    expect(exempt).toMatchObject({ rssBytes: null, platformUnsupported: 'macos-xpc' });
    expect(WEBVIEW_METRICS.every((metric) => exempt[metric] === null)).toBe(true);
    expect(isWebviewExempt('darwin-arm64', exempt)).toBe(true);
    expect(isWebviewExempt('linux-x64', exempt)).toBe(false);
    expect(isWebviewExempt('win32-x64', exempt)).toBe(false);
  });

  test('required metrics: the webview set, without cpuSecPerMiBOut unless output was produced', () => {
    expect(requiredMetrics(0, 'webview')).toEqual(WEBVIEW_METRICS.filter((metric) => metric !== 'cpuSecPerMiBOut'));
    expect(requiredMetrics(1, 'webview')).toEqual([...WEBVIEW_METRICS]);
    expect(requiredMetrics(1)).toEqual(METRICS);
  });

  test('happy: a measured webview on Linux and Windows and the exemption on macOS validate and pass (exit 0)', () => {
    for (const result of [gui('linux-x64', measured()), gui('win32-x64', measured()), gui('darwin-arm64', webviewUnsupported())]) {
      expect(validateResult(result)).toEqual([]);
      expect(verdict(result)).toEqual({ exitCode: EXIT.pass, verdict: 'pass' });
    }
  });

  test('failure: a Linux or Windows gui result without a webview role is UNVERIFIED (exit 4), not 0', () => {
    for (const platform of ['linux-x64', 'win32-x64', 'darwin-arm64']) {
      const result = gui(platform, undefined);
      expect(validateResult(result)).toContain('processes.webview missing');
      expect(verdict(result)).toEqual({ exitCode: EXIT.unverified, verdict: 'unverified' });
    }
    // Wave-1 results of the other scenarios never needed one.
    expect(validateResult(result())).toEqual([]);
  });

  test('failure: an empty, stale or null Linux/Windows webview is UNVERIFIED', () => {
    const empty = summarizeWebview({ samples: [] });
    for (const platform of ['linux-x64', 'win32-x64']) {
      const problems = validateResult(gui(platform, empty));
      expect(problems).toContain('processes.webview.footprintMiBP50 is null');
      expect(problems).toContain('processes.webview.rssBytes is null');
      expect(verdict(gui(platform, empty)).exitCode).toBe(EXIT.unverified);
      expect(verdict(gui(platform, measured({ processCount: null }))).exitCode).toBe(EXIT.unverified);
      const missingKey = measured();
      delete missingKey.rssBytes;
      expect(validateResult(gui(platform, missingKey))).toContain('processes.webview.rssBytes missing');
    }
  });

  test('the exemption is honoured only on macOS, only as macos-xpc, and only with every metric null', () => {
    const borrowed = validateResult(gui('linux-x64', webviewUnsupported()));
    expect(borrowed).toContain('processes.webview.platformUnsupported "macos-xpc" is not an exemption on linux-x64');
    expect(borrowed).toContain('processes.webview.rssBytes is null');
    expect(verdict(gui('win32-x64', webviewUnsupported())).exitCode).toBe(EXIT.unverified);
    expect(verdict(gui('darwin-arm64', { ...webviewUnsupported(), platformUnsupported: 'other' })).exitCode).toBe(EXIT.unverified);
    const silentZero = { ...webviewUnsupported(), rssBytes: 0 };
    expect(validateResult(gui('darwin-arm64', silentZero))).toEqual(['processes.webview.rssBytes must be null under platformUnsupported (got 0)']);
    expect(verdict(gui('darwin-arm64', silentZero)).exitCode).toBe(EXIT.unverified);
  });

  test('--compare: an exempt macOS webview is skipped, never failed for its null metrics', () => {
    const current = gui('darwin-arm64', webviewUnsupported());
    const comparison = compareResults(current, gui('darwin-arm64', webviewUnsupported()));
    expect(comparison).toMatchObject({ ok: true, regressions: [], skipped: [{ name: 'webview', reason: 'platform-unsupported:macos-xpc' }] });
    // A Wave-1 gui baseline has no webview role at all.
    expect(compareResults(current, gui('darwin-arm64', undefined))).toMatchObject({ ok: true, skipped: [{ name: 'webview' }] });
    // A baseline that did measure it: the run measured less, so it regresses.
    const names = compareResults(current, gui('darwin-arm64', measured())).regressions.map((entry) => `${entry.name}:${entry.reason}`);
    expect(names).toContain('webview.footprintMiBP50:missing-in-current');
  });

  test('--compare: Linux/Windows webview metrics are judged; a lost role or null metric regresses', () => {
    for (const platform of ['linux-x64', 'win32-x64']) {
      const baseline = gui(platform, measured());
      expect(compareResults(gui(platform, measured()), baseline)).toMatchObject({ ok: true, skipped: [] });
      const heavier = compareResults(gui(platform, measured({ footprintMiBP50: 130, rssBytes: 250 * MIB })), baseline);
      expect(heavier.regressions.map((entry) => entry.name)).toEqual(['webview.footprintMiBP50', 'webview.rssBytes']);
      expect(compareResults(gui(platform, undefined), baseline).regressions.map((entry) => `${entry.name}:${entry.reason}`)).toEqual(['webview:role-missing-in-current']);
      const nulled = compareResults(gui(platform, summarizeWebview({ samples: [] })), baseline);
      expect(nulled.ok).toBe(false);
      expect(nulled.regressions.every((entry) => entry.reason === 'missing-in-current')).toBe(true);
      // Borrowing the macOS exemption off macOS skips nothing.
      const borrowed = compareResults(gui(platform, webviewUnsupported()), baseline);
      expect(borrowed.skipped).toEqual([]);
      expect(borrowed.ok).toBe(false);
    }
  });

  test('summary rows: webview-only metrics are not printed as null host metrics', () => {
    const summary = renderSummary({ ...gui('darwin-arm64', webviewUnsupported()), verdict: 'pass', exitCode: 0 });
    const row = summary.split('\n').find((line) => line.startsWith('| webview |'));
    expect(row.split('|').map((cell) => cell.trim()).slice(2, -1)).toEqual(METRICS.map((metric) => (WEBVIEW_METRICS.includes(metric) ? 'null' : '-')));
  });
});
