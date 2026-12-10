import { describe, expect, test } from 'bun:test';

import { readFileSync } from 'node:fs';
import path from 'node:path';

import {
  EXIT,
  GATE_ROWS,
  METRICS,
  REGRESS_FLOORS,
  baselineMismatches,
  compareResults,
  createSwitchTracker,
  decideVerdict,
  descendantsOf,
  evaluateIsGates,
  formatRegression,
  parsePowershellLine,
  parseWindowsProcessTable,
  parseProcStat,
  parseProcStatus,
  parsePsCpuTime,
  parsePsThreadCount,
  parseSmapsRollupPss,
  parseTopStream,
  percentile,
  requiredMetrics,
  summarizeRole,
  sumThreadContextSwitches,
  trackTaskSwitches,
  validateResult,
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
      kind: 'sample', processes: [{ pid: 10, cpuSec: 1.5, threads: 12, privateBytes: 1048576 }],
    });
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

  test('helper: cpu and unix thread ceiling; windows skips threads', () => {
    const helper = result({ scenario: 'helper', processes: { helper: { ...result().processes.daemon, cpuPctAvg: 0.04, threadsMax: 13 } } });
    const gates = evaluateIsGates(helper);
    expect(gates.map((gate) => gate.status)).toEqual(['pass', 'fail']);
    expect(evaluateIsGates(helper, null, 'win32-x64').map((gate) => gate.status)).toEqual(['pass', 'skipped']);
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

  test('helper runs compare PTYs and DAG subscriptions, not daemon sessions', () => {
    const helper = (ptys) => ({ platform: 'linux-x64', scenario: 'helper', params: { sessions: 20, minutes: 10, bytesPerTick: 0, ptys, dagSubs: 4 } });
    expect(baselineMismatches({ ...helper(40), params: { ...helper(40).params, sessions: 3 } }, helper(40))).toEqual([]);
    expect(baselineMismatches(helper(4), helper(40))).toEqual(['params.ptys 4 != 40']);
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

  test('rows: idle 20 x 10 min, busy 50 sessions (IS-3 also 10 min), helper 40 PTYs 4 DAG subs 10 min', () => {
    expect(GATE_ROWS).toEqual({
      idle: { sessions: 20, minutes: 10 },
      helper: { ptys: 40, dagSubs: 4, minutes: 10 },
      busy: { sessions: 50, minutes: 10 },
      gui: { sessions: 50 },
    });
    const busy = result({ scenario: 'busy', outBytes: MIB, params: { sessions: 50, minutes: 2, bytesPerTick: 12288, keeper: 'off' } });
    busy.processes.daemon.cpuSecPerMiBOut = 0.5;
    const baseline = result({ scenario: 'busy' });
    baseline.processes.daemon.cpuSecPerMiBOut = 1;
    expect(evaluateIsGates(busy, baseline).map((gate) => gate.status)).toEqual(['pass', 'unverified']);
    const helper = result({ scenario: 'helper', params: { ptys: 40, dagSubs: 4, minutes: 10, bytesPerTick: 4096 }, processes: { helper: { ...result().processes.daemon, threadsMax: 12 } } });
    expect(evaluateIsGates(helper).map((gate) => gate.status)).toEqual(['skipped', 'pass']);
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
      expect(line).toEqual({ kind: 'sample', processes: [{ pid: meta.pid, cpuSec: 0, threads: 3, privateBytes: 58839040 }] });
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
