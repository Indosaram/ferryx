import { describe, expect, test } from 'bun:test';

import {
  METRICS,
  compareResults,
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
  percentile,
  requiredMetrics,
  summarizeRole,
  sumThreadContextSwitches,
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

  test('ps -A table with and without comm', () => {
    const rows = parsePsTable('  10     1 /bin/zsh\n  11    10 -zsh\nbad line\n  12 11\n');
    expect(rows).toEqual([
      { pid: 10, ppid: 1, comm: '/bin/zsh' },
      { pid: 11, ppid: 10, comm: '-zsh' },
      { pid: 12, ppid: 11, comm: '' },
    ]);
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
    const fields = ['S', '1', '4242', '4242', '0', '-1', '4194560', '100', '0', '0', '0', '250', '75', '0', '0', '20', '0', '9', '0'];
    const stat = `4243 (ferryx (daemon) x) ${fields.join(' ')} 12345 6789`;
    expect(parseProcStat(stat)).toEqual({ ppid: 1, utimeTicks: 250, stimeTicks: 75, threads: 9 });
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
    expect(parsePowershellLine('{"k":"c","p":10,"kids":[11,12]}')).toEqual({ kind: 'children', parent: 10, children: [11, 12] });
    expect(parsePowershellLine('{"k":"c","p":10,"kids":11}').children).toEqual([11]);
    expect(parsePowershellLine('{"k":"c","p":10,"kids":null}').children).toEqual([]);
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
    cpuPctAvg: 1, cpuSecPerMiBOut: null, threadsMax: 30, footprintMiBP50: 50, footprintMiBMax: 60, wakeupsPerSec: 8, childForks: 0,
  };
  return {
    scenario: 'idle',
    platform: 'darwin-arm64',
    gitSha: 'abc',
    params: {},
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
    worse.processes.daemon.threadsMax = 32;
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
    expect(statuses(evaluateIsGates(result({ scenario: 'gui' })))).toEqual({ 'IS-8 per-pane': 'skipped' });
  });
});
