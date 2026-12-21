import { afterAll, describe, expect, test } from 'bun:test';
import { chmodSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import os from 'node:os';
import path from 'node:path';

import net from 'node:net';

import { descendantsOf, parsePowershellLine, summarizeWebview } from './perf-metrics.mjs';
import {
  CURSOR_POSITION_QUERY,
  CURSOR_POSITION_REPORT,
  GuardError,
  connectJsonLines,
  cursorQueryScanner,
  daemonEndpoint,
  makeLayout,
  settlePanes,
  takeBinaryFrames,
} from '../lib/perf-fixture.mjs';
import {
  HIBERNATE_DELAY_ENV,
  HIBERNATE_SETTLE_BUFFER_S,
  Sampler,
  defaultBin,
  desktopEntryScripts,
  guiChildEnv,
  hibernatedCountFromReceipt,
  initialDesktopChunk,
  linuxProcessTable,
  seedPerfGateStorage,
  shownOutputLine,
  guiPanesHeld,
  guiRestoreProven,
  liveSessionCount,
  main,
  guiSessionState,
  parseGateArgs,
  runCommand,
  windowsSurvivors,
  windowsCounterScript,
  windowsSamplerScript,
  windowsWebviewScript,
  workloadShortfall,
} from './perf-gate.mjs';

const EXE = process.platform === 'win32' ? '.exe' : '';

function fakeBins() {
  const dir = mkdtempSync(path.join(os.tmpdir(), 'perf-gate-test-'));
  for (const name of ['ferryx']) {
    writeFileSync(path.join(dir, name + EXE), '#!/bin/sh\n');
    chmodSync(path.join(dir, name + EXE), 0o755);
  }
  return dir;
}

describe('parseGateArgs', () => {
  const dir = fakeBins();
  const daemon = path.join(dir, `ferryx${EXE}`);

  test('defaults per scenario; the GUI binary defaults to --daemon-bin', () => {
    const idle = parseGateArgs(['idle', '--daemon-bin', daemon, '--out', '/tmp/o'], {});
    expect(idle).toMatchObject({ scenario: 'idle', sessions: 20, minutes: 10, bytesPerTick: 0, maxRegress: 5, gates: 'none', settleS: 10 });
    expect(idle.guiBin).toBe(daemon);
    const busy = parseGateArgs(['busy', '--daemon-bin', daemon, '--out', '/tmp/o', '--sessions', '50'], {});
    expect(busy.bytesPerTick).toBe(12288);
    expect(() => parseGateArgs(['helper', '--daemon-bin', daemon, '--out', '/tmp/o'], {})).toThrow(/scenario must be one of idle\|busy\|gui/);
    const gated = parseGateArgs(['idle', '--daemon-bin', daemon, '--out', '/tmp/o', '--gates', 'is', '--compare', 'b.json', '--max-regress', '10'], {});
    expect(gated).toMatchObject({ gates: 'is', compare: 'b.json', maxRegress: 10 });
  });

  test('--compare evaluates the Success-criteria gates unless --gates none opts out', () => {
    const base = ['idle', '--daemon-bin', daemon, '--out', '/tmp/o'];
    expect(parseGateArgs([...base, '--compare', 'b.json'], {}).gates).toBe('is');
    expect(parseGateArgs([...base, '--compare', 'b.json', '--gates', 'none'], {}).gates).toBe('none');
    expect(parseGateArgs([...base, '--gates', 'is'], {}).gates).toBe('is');
    expect(parseGateArgs(base, {}).gates).toBe('none');
    expect(parseGateArgs([...base, '--settle-s', '0'], {}).settleS).toBe(0);
    expect(() => parseGateArgs([...base, '--settle-s', '-1'], {})).toThrow(GuardError);
  });

  test('the measured binaries\' commit comes from --bin-git-sha or FERRYX_PERF_BIN_GIT_SHA', () => {
    const base = ['idle', '--daemon-bin', daemon, '--out', '/tmp/o'];
    expect(parseGateArgs(base, {}).binGitSha).toBeNull();
    expect(parseGateArgs([...base, '--bin-git-sha', 'abc1234'], {}).binGitSha).toBe('abc1234');
    expect(parseGateArgs(base, { FERRYX_PERF_BIN_GIT_SHA: '2399406fd27bf809cabb3b45b08fb96d4bd6500e' }).binGitSha).toHaveLength(40);
    expect(() => parseGateArgs([...base, '--bin-git-sha', 'HEAD'], {})).toThrow(GuardError);
  });

  test('the binaries\' source tree comes from --bin-source-dir or FERRYX_PERF_BIN_SOURCE_DIR', () => {
    const base = ['idle', '--daemon-bin', daemon, '--out', '/tmp/o'];
    const repoRoot = path.resolve(import.meta.dir, '..', '..');
    expect(parseGateArgs(base, {}).binSourceDir).toBe(repoRoot);
    expect(parseGateArgs([...base, '--bin-source-dir', repoRoot + '/'], {}).binSourceDir).toBe(repoRoot);
    expect(parseGateArgs(base, { FERRYX_PERF_BIN_SOURCE_DIR: repoRoot }).binSourceDir).toBe(repoRoot);
    expect(() => parseGateArgs([...base, '--bin-source-dir', dir], {})).toThrow(/src-tauri\/Cargo.toml/);
  });

  test('refuses what cannot be measured honestly', () => {
    const base = ['--daemon-bin', daemon, '--out', '/tmp/o'];
    expect(() => parseGateArgs(['nope', ...base], {})).toThrow(GuardError);
    // Every PTY is daemon-owned, so there is no keeper to run.
    expect(() => parseGateArgs(['idle', ...base, '--keeper', 'on'], {})).toThrow(/unknown argument --keeper/);
    expect(() => parseGateArgs(['idle', ...base, '--bytes-per-tick', '10'], {})).toThrow(GuardError);
    expect(() => parseGateArgs(['busy', ...base, '--bytes-per-tick', '0'], {})).toThrow(GuardError);
    expect(() => parseGateArgs(['idle', '--daemon-bin', daemon], {})).toThrow(/--out/);
    expect(() => parseGateArgs(['idle', ...base, '--gates', 'all'], {})).toThrow(GuardError);
    expect(() => parseGateArgs(['idle', ...base, '--sessions', '1.5'], {})).toThrow(GuardError);
    expect(() => parseGateArgs(['idle', '--daemon-bin', path.join(dir, 'missing'), '--out', '/tmp/o'], {})).toThrow(/not found/);
  });

  test('without --daemon-bin the cargo debug dir is used, never PATH', () => {
    expect(defaultBin('ferryx', { env: { CARGO_TARGET_DIR: '/x/target' } })).toBe(path.join(path.resolve('/x/target'), 'debug', `ferryx${EXE}`));
  });

  test('--gui-hibernate-delay-s: unset by default, an integer >= 0 for the gui scenario only', () => {
    const base = ['gui', '--daemon-bin', daemon, '--out', '/tmp/o'];
    const plain = parseGateArgs(base, {});
    expect(plain).toMatchObject({ guiHibernateDelayS: null, guiHiddenSettleS: 75, sessions: 20, minutes: 10, gates: 'none', settleS: 10, sampleMs: 1000 });
    expect(parseGateArgs([...base, '--gui-hibernate-delay-s', '120'], {}).guiHibernateDelayS).toBe(120);
    expect(parseGateArgs([...base, '--gui-hibernate-delay-s', '0'], {}).guiHibernateDelayS).toBe(0);
    for (const bad of ['-1', 'abc', '1.5', 'NaN', 'Infinity', '', '1e2', ' 5']) {
      expect(() => parseGateArgs([...base, '--gui-hibernate-delay-s', bad], {})).toThrow(/--gui-hibernate-delay-s must be an integer >= 0/);
    }
    expect(() => parseGateArgs([...base, '--gui-hibernate-delay-s'], {})).toThrow(/needs a value/);
    expect(() => parseGateArgs([...base, '--gui-hibernate-delay-s', '--gui-show-check'], {})).toThrow(/needs a value/);
    expect(() => parseGateArgs([...base, '--gui-hibernate-delay-s=-1'], {})).toThrow(/unknown argument --gui-hibernate-delay-s=-1/);
    expect(() => parseGateArgs(['idle', '--daemon-bin', daemon, '--out', '/tmp/o', '--gui-hibernate-delay-s', '30'], {})).toThrow(/needs the gui scenario/);
  });

  test('a malformed --gui-hibernate-delay-s exits 2 from the CLI before anything is spawned', async () => {
    for (const [args, message] of [
      [['--gui-hibernate-delay-s=-1'], 'GUARD unknown argument --gui-hibernate-delay-s=-1'],
      [['--gui-hibernate-delay-s', '-1'], 'GUARD --gui-hibernate-delay-s must be an integer >= 0, got -1'],
      [['--gui-hibernate-delay-s', 'soon'], 'GUARD --gui-hibernate-delay-s must be an integer >= 0, got soon'],
    ]) {
      const cli = Bun.spawn([process.execPath, path.join(import.meta.dir, 'perf-gate.mjs'), 'gui', '--daemon-bin', daemon, '--out', path.join(dir, 'out'), ...args], { stdout: 'pipe', stderr: 'pipe' });
      const [stderr, code] = await Promise.all([new Response(cli.stderr).text(), cli.exited]);
      expect(code).toBe(2);
      expect(stderr).toContain(message);
    }
  });

  test('an incomparable --compare baseline is refused before anything is spawned, exit 2 from the CLI', async () => {
    const baselineFile = path.join(dir, 'baseline.json');
    writeFileSync(baselineFile, JSON.stringify({ scenario: 'idle', platform: 'plan9-mips', params: { sessions: 20, minutes: 10, bytesPerTick: 0, keeper: 'off' } }));
    const argv = ['idle', '--daemon-bin', daemon, '--out', path.join(dir, 'out'), '--compare', baselineFile];
    await expect(main(argv)).rejects.toThrow(/not comparable.*platform plan9-mips/);
    const cli = Bun.spawn([process.execPath, path.join(import.meta.dir, 'perf-gate.mjs'), ...argv], { stdout: 'pipe', stderr: 'pipe' });
    const [stderr, code] = await Promise.all([new Response(cli.stderr).text(), cli.exited]);
    expect(code).toBe(2);
    expect(stderr).toContain('GUARD --compare baseline is not comparable');
  });

  test('--gates wave2: accepted for every scenario; idle and busy need the post-Wave-1 baseline', () => {
    const base = (scenario) => [scenario, '--daemon-bin', daemon, '--out', '/tmp/o', '--gates', 'wave2'];
    expect(parseGateArgs([...base('gui'), '--sessions', '12', '--minutes', '3'], {})).toMatchObject({ gates: 'wave2', sessions: 12, minutes: 3, compare: null });
    expect(parseGateArgs([...base('gui'), '--compare', 'b.json'], {}).gates).toBe('wave2');
    for (const scenario of ['idle', 'busy']) {
      expect(() => parseGateArgs(base(scenario), {})).toThrow(new RegExp(`--gates wave2 ${scenario} needs --compare`));
      expect(parseGateArgs([...base(scenario), '--compare', 'b.json'], {}).gates).toBe('wave2');
    }
    // The Wave-1 default is unchanged: --compare alone still means --gates is.
    expect(parseGateArgs(['busy', '--daemon-bin', daemon, '--out', '/tmp/o', '--compare', 'b.json'], {}).gates).toBe('is');
    expect(() => parseGateArgs(['gui', '--daemon-bin', daemon, '--out', '/tmp/o', '--gates', 'wave3'], {})).toThrow(/--gates accepts "is", "wave2" or "none"/);
  });

  test('--gui-cycle-tabs: the hidden settle outlasts --gui-hibernate-delay-s by the 15 s buffer', () => {
    const base = ['gui', '--daemon-bin', daemon, '--out', '/tmp/o', '--gui-cycle-tabs'];
    expect(HIBERNATE_SETTLE_BUFFER_S).toBe(15);
    // A defaulted settle is raised to delay + 15 when the default is too short, and noted.
    expect(parseGateArgs([...base, '--gui-hibernate-delay-s', '120'], {})).toMatchObject({ guiHiddenSettleS: 135, guiHiddenSettleRaisedFrom: 75 });
    expect(parseGateArgs([...base, '--gui-hibernate-delay-s', '60'], {})).toMatchObject({ guiHiddenSettleS: 75, guiHiddenSettleRaisedFrom: null });
    expect(parseGateArgs([...base, '--gui-hibernate-delay-s', '61'], {})).toMatchObject({ guiHiddenSettleS: 76, guiHiddenSettleRaisedFrom: 75 });
    expect(parseGateArgs([...base, '--gui-hibernate-delay-s', '0'], {}).guiHiddenSettleS).toBe(75);
    // An explicit settle long enough is kept as given; a shorter one is refused, never raised behind the caller's back.
    expect(parseGateArgs([...base, '--gui-hibernate-delay-s', '120', '--gui-hidden-settle-s', '135'], {})).toMatchObject({ guiHiddenSettleS: 135, guiHiddenSettleRaisedFrom: null });
    expect(parseGateArgs([...base, '--gui-hidden-settle-s', '200', '--gui-hibernate-delay-s', '30'], {}).guiHiddenSettleS).toBe(200);
    expect(() => parseGateArgs([...base, '--gui-hibernate-delay-s', '120', '--gui-hidden-settle-s', '134'], {}))
      .toThrow(/--gui-hidden-settle-s 134 must be >= --gui-hibernate-delay-s 120 \+ 15/);
    expect(() => parseGateArgs([...base, '--gui-hidden-settle-s', '10', '--gui-hibernate-delay-s', '0'], {})).toThrow(GuardError);
    // Without a delay, or without --gui-cycle-tabs (no hidden settle runs), nothing changes.
    expect(parseGateArgs([...base, '--gui-hidden-settle-s', '10'], {}).guiHiddenSettleS).toBe(10);
    expect(parseGateArgs(['gui', '--daemon-bin', daemon, '--out', '/tmp/o', '--gui-hibernate-delay-s', '120'], {}))
      .toMatchObject({ guiHiddenSettleS: 75, guiHiddenSettleRaisedFrom: null });
  });

  test('a hidden settle shorter than the hibernation delay exits 2 from the CLI before anything is spawned', async () => {
    const cli = Bun.spawn([
      process.execPath, path.join(import.meta.dir, 'perf-gate.mjs'), 'gui', '--daemon-bin', daemon, '--out', path.join(dir, 'out'),
      '--gui-cycle-tabs', '--gui-hibernate-delay-s', '90', '--gui-hidden-settle-s', '60',
    ], { stdout: 'pipe', stderr: 'pipe' });
    const [stderr, code] = await Promise.all([new Response(cli.stderr).text(), cli.exited]);
    expect(code).toBe(2);
    expect(stderr).toContain('GUARD --gui-hidden-settle-s 60 must be >= --gui-hibernate-delay-s 90 + 15');
  });

  test('--gui-stream-hidden-only: only a busy gui run with --gui-cycle-tabs has hidden tabs to stream into', () => {
    const base = ['gui', '--daemon-bin', daemon, '--out', '/tmp/o', '--sessions', '24'];
    expect(parseGateArgs(base, {}).guiStreamHiddenOnly).toBe(false);
    expect(parseGateArgs([...base, '--gui-cycle-tabs', '--bytes-per-tick', '4096', '--gui-stream-hidden-only'], {}))
      .toMatchObject({ guiStreamHiddenOnly: true, bytesPerTick: 4096, guiCycleTabs: true });
    const refused = /--gui-stream-hidden-only needs gui --gui-cycle-tabs --bytes-per-tick > 0 and --sessions > 2/;
    expect(() => parseGateArgs([...base, '--bytes-per-tick', '4096', '--gui-stream-hidden-only'], {})).toThrow(refused);
    expect(() => parseGateArgs([...base, '--gui-cycle-tabs', '--gui-stream-hidden-only'], {})).toThrow(refused);
    expect(() => parseGateArgs(['gui', '--daemon-bin', daemon, '--out', '/tmp/o', '--sessions', '2', '--gui-cycle-tabs', '--bytes-per-tick', '4096', '--gui-stream-hidden-only'], {})).toThrow(refused);
    expect(() => parseGateArgs(['busy', '--daemon-bin', daemon, '--out', '/tmp/o', '--gui-cycle-tabs', '--gui-stream-hidden-only'], {})).toThrow(refused);
  });

  test('a gui baseline with another hidden-tab load is refused before anything is spawned', async () => {
    const baselineFile = path.join(dir, 'gui-baseline.json');
    writeFileSync(baselineFile, JSON.stringify({
      scenario: 'gui', platform: `${process.platform}-${process.arch}`,
      params: { sessions: 24, minutes: 3, bytesPerTick: 4096, keeper: 'off', guiShownOutputLines: 500 },
    }));
    const argv = ['gui', '--daemon-bin', daemon, '--out', path.join(dir, 'out'), '--sessions', '24', '--minutes', '3', '--bytes-per-tick', '4096',
      '--gui-cycle-tabs', '--gui-shown-output-lines', '5000', '--gui-stream-hidden-only', '--compare', baselineFile, '--gates', 'wave2'];
    await expect(main(argv)).rejects.toThrow(/not comparable.*params\.guiShownOutputLines 500 != 5000; params\.guiStreamHiddenOnly false != true/);
  });

  afterAll(() => rmSync(dir, { recursive: true, force: true }));
});

describe('runCommand', () => {
  test('a hung sampler command is killed at its deadline and reported, not awaited', async () => {
    const started = Date.now();
    const result = await runCommand(['sleep', '30'], { timeoutMs: 200 });
    expect(result.timedOut).toBe(true);
    expect(Date.now() - started).toBeLessThan(5000);
  });

  test('a finished command returns its stdout and status', async () => {
    const result = await runCommand(['sh', '-c', 'printf ok; exit 3'], { timeoutMs: 5000 });
    expect(result).toMatchObject({ stdout: 'ok', status: 3, timedOut: false });
  });

  test('a missing executable is a failed result, not a throw', async () => {
    const result = await runCommand(['/nonexistent/perf-gate-binary'], { timeoutMs: 1000 });
    expect(result.status === null || result.status !== 0).toBe(true);
  });
});

describe('windows sampler scripts', () => {
  test('pids are embedded as integers and the loop samples once a second', () => {
    const script = windowsSamplerScript([10, '20; Remove-Item x']);
    expect(script).toContain('$targets=@(10,NaN)');
    expect(script).toContain('Start-Sleep -Milliseconds 1000');
    expect(script).not.toContain('$pid=');
  });

  test('both loops report the private working set (Pws) next to the commit charge (Priv)', () => {
    for (const script of [windowsSamplerScript([10]), windowsWebviewScript()]) {
      expect(script).toContain('PrivateWorkingSetSize');
      expect(script).toContain('Pws=(fxPws');
      expect(script).toContain('Priv=[double]');
    }
  });

  test('a role sample takes its footprint from the private working set and keeps the commit charge apart', async () => {
    const state = { pid: 10, name: 'ferryx', samples: [], samplerTimeouts: 0 };
    const sampler = new Sampler({ platform: 'win32', roles: new Map([['daemon', state]]), timeoutMs: 3000, env: {} });
    sampler.onWindowsLine(JSON.stringify({ k: 's', p: { Id: 10, Cpu: 1, Th: 4, Priv: 300, Pws: 100 } }));
    await sampler.sampleRole(state);
    expect(state.samples[0]).toMatchObject({ cpuSec: 1, threads: 4, footprintBytes: 100, commitBytes: 300 });
  });

  test.skipIf(process.platform !== 'win32')('windows: the real sampler reports a private working set for a live pid', async () => {
    const proc = Bun.spawn(['powershell', '-NoProfile', '-NonInteractive', '-Command', windowsSamplerScript([process.pid])], { stdout: 'pipe', stderr: 'ignore' });
    try {
      const decoder = new TextDecoder();
      let text = '';
      for await (const chunk of proc.stdout) {
        text += decoder.decode(chunk, { stream: true });
        if (text.includes('\n')) break;
      }
      const parsed = parsePowershellLine(text.split('\n')[0]);
      expect(parsed?.kind).toBe('sample');
      const [entry] = parsed.processes;
      expect(entry.pid).toBe(process.pid);
      expect(entry.privateWorkingSetBytes).toBeGreaterThan(0);
      expect(entry.privateBytes).toBeGreaterThan(0);
    } finally {
      proc.kill();
      await proc.exited;
    }
  }, 60_000);

  test('the counter process name is sanitised', () => {
    const script = windowsCounterScript("ferryx'; rm");
    expect(script).toContain('\\Thread(ferryxrm*)\\Context Switches/sec');
  });
});

describe('windows teardown sweep', () => {
  test('a snapshot row survives only while the same process (pid and creation time) is still there', () => {
    const snapshot = [{ pid: 11, comm: 'conhost.exe', created: '1' }, { pid: 12, comm: 'pwsh.exe', created: '2' }, { pid: 13, comm: 'git.exe', created: '3' }];
    const table = [{ pid: 11, comm: 'conhost.exe', created: '1' }, { pid: 12, comm: 'notepad.exe', created: '9' }];
    expect(windowsSurvivors(snapshot, table).map((row) => row.pid)).toEqual([11]);
    expect(windowsSurvivors(snapshot, [])).toEqual([]);
  });
});

describe('gui hibernation and bundle telemetry', () => {
  test('the hibernation delay reaches the GUI child env only when given', () => {
    const childEnv = { HOME: '/r/home', FERRYX_DATA_DIR: '/r/data' };
    expect(guiChildEnv(childEnv, { guiHibernateDelayS: null })).toEqual(childEnv);
    expect(guiChildEnv(childEnv, { guiHibernateDelayS: 0 })).toEqual({ ...childEnv, [HIBERNATE_DELAY_ENV]: '0' });
    expect(guiChildEnv(childEnv, { guiHibernateDelayS: 120 })[HIBERNATE_DELAY_ENV]).toBe('120');
    expect(childEnv[HIBERNATE_DELAY_ENV]).toBeUndefined();
    expect(HIBERNATE_DELAY_ENV).toBe('FERRYX_HIDDEN_HIBERNATE_DELAY_SECS');
  });

  test('the GUI never gets a QA run id without the QA barrier dir (lib.rs refuses half a QA launch)', () => {
    const daemonEnv = { HOME: '/r/home', FERRYX_QA_RUN_ID: 'pg-1' };
    const gui = guiChildEnv(daemonEnv);
    expect(gui.FERRYX_QA_RUN_ID).toBeUndefined();
    expect(gui.FERRYX_QA_OPERATION_ID).toBeUndefined();
    expect(daemonEnv.FERRYX_QA_RUN_ID).toBe('pg-1');
    const qa = { ...daemonEnv, FERRYX_QA_BARRIER_DIR: '/r/pg-1/barriers', FERRYX_QA_OPERATION_ID: 'pg-1-gui' };
    expect(guiChildEnv(qa)).toMatchObject({ FERRYX_QA_BARRIER_DIR: '/r/pg-1/barriers', FERRYX_QA_RUN_ID: 'pg-1', FERRYX_QA_OPERATION_ID: 'pg-1-gui' });
  });

  test('the GUI temp dir is the run tmp dir on every platform (TMP/TEMP follow TMPDIR)', () => {
    const gui = guiChildEnv({ TMPDIR: '/r/tmp', TMP: 'C:\\Users\\x\\Temp', TEMP: 'C:\\Users\\x\\Temp' });
    expect(gui.TMP).toBe('/r/tmp');
    expect(gui.TEMP).toBe('/r/tmp');
  });

  test('hibernatedCount comes only from the receipt\'s own integer, never a guessed 0', () => {
    expect(hibernatedCountFromReceipt({ hibernatedCount: 3, memory: [] })).toBe(3);
    expect(hibernatedCountFromReceipt({ hibernatedCount: 0 })).toBe(0);
    expect(hibernatedCountFromReceipt({ memory: [{ session: 'a', usage: {} }] })).toBeNull();
    for (const bad of [-1, '3', 1.5, null]) expect(hibernatedCountFromReceipt({ hibernatedCount: bad })).toBeNull();
    expect(hibernatedCountFromReceipt(null)).toBeNull();
  });

  test('the desktop entry chunk is the module script(s) of index.html, sized raw and gzipped', () => {
    const html = '<html><head><script>inline()</script><script src="/legacy.js"></script>'
      + '<script type="module" crossorigin src="/assets/index-abc.js"></script>'
      + '<link rel="modulepreload" crossorigin href="/assets/vendor-def.js"></head></html>';
    expect(desktopEntryScripts(html)).toEqual(['/assets/index-abc.js']);
    expect(desktopEntryScripts("<script src='/a.js' type=module></script>")).toEqual(['/a.js']);
    expect(desktopEntryScripts('')).toEqual([]);
    const dist = mkdtempSync(path.join(os.tmpdir(), 'perf-gate-dist-'));
    try {
      mkdirSync(path.join(dist, 'assets'));
      const body = 'export const x = 1;\n'.repeat(500);
      writeFileSync(path.join(dist, 'assets', 'index-abc.js'), body);
      writeFileSync(path.join(dist, 'index.html'), html);
      const chunk = initialDesktopChunk(dist);
      expect(chunk.files).toEqual(['/assets/index-abc.js']);
      expect(chunk.rawBytes).toBe(Buffer.byteLength(body));
      expect(chunk.gzipBytes).toBeGreaterThan(0);
      expect(chunk.gzipBytes).toBeLessThan(chunk.rawBytes);
      writeFileSync(path.join(dist, 'index.html'), '<script type="module" src="/assets/missing.js"></script>');
      expect(initialDesktopChunk(dist)).toBeNull();
      writeFileSync(path.join(dist, 'index.html'), '<p>no scripts</p>');
      expect(initialDesktopChunk(dist)).toBeNull();
    } finally {
      rmSync(dist, { recursive: true, force: true });
    }
  });
});

describe('webview sampling', () => {
  const roles = (gui = true) => new Map([['daemon', { pid: 10, name: 'ferryx' }], ...(gui ? [['gui', { pid: 500, name: 'ferryx' }]] : [])]);
  const tableLine = (rows) => JSON.stringify({ k: 't', t: rows.map(([pid, ppid, name]) => ({ ProcessId: pid, ParentProcessId: ppid, Name: name })) });
  // Pws (private working set) is the footprint; Priv, the commit charge, is deliberately larger so
  // a footprint that read it would show.
  const helper = (pid, cpu, mib) => ({ Id: pid, Cpu: cpu, Th: 10, Pws: mib * 1024 * 1024, Priv: 3 * mib * 1024 * 1024, Ws: 2 * mib * 1024 * 1024 });

  test('the Windows webview loop lists msedgewebview2 each second and the process tree every 5 s', () => {
    const script = windowsWebviewScript();
    expect(script).toContain('Get-Process -Name msedgewebview2');
    expect(script).toContain('$i % 5 -eq 0');
    expect(script).toContain('Win32_Process');
    expect(windowsWebviewScript('2; Remove-Item x')).toContain('$i % 1 -eq 0');
  });

  test('windows: only the GUI\'s msedgewebview2 descendants are summed; a stranger of the same name is not', async () => {
    const sampler = new Sampler({ platform: 'win32', roles: roles(), timeoutMs: 3000, env: {} });
    sampler.onWebviewLine(tableLine([
      [500, 400, 'ferryx.exe'], [501, 500, 'msedgewebview2.exe'], [502, 501, 'msedgewebview2.exe'], [504, 500, 'conhost.exe'],
      [800, 4, 'ms-teams.exe'], [900, 800, 'msedgewebview2.exe'], [950, 4, 'msedgewebview2.exe'],
    ]), 1000);
    expect(sampler.webview.pids).toEqual([501, 502]);
    sampler.onWebviewLine(JSON.stringify({ k: 'w', p: [helper(501, 2, 100), helper(502, 1, 50), helper(900, 99, 900), helper(950, 50, 500)] }), 1000);
    await sampler.sampleWebview(1500);
    expect(sampler.webview.samples[0]).toEqual({ at: 1500, cpuSec: 0, threads: 20, footprintBytes: 150 * 1024 * 1024, rssBytes: 300 * 1024 * 1024, processCount: 2 });
    sampler.onWebviewLine(JSON.stringify({ k: 'w', p: [helper(501, 3, 110), helper(502, 2, 50), helper(900, 199, 900)] }), 2400);
    await sampler.sampleWebview(2500);
    const metrics = sampler.webviewSummary(0);
    expect(metrics).toMatchObject({ cpuPctAvg: 200, threadsMax: 20, footprintMiBP50: 150, footprintMiBMax: 160, rssBytes: 320 * 1024 * 1024, processCount: 2 });
    expect([...sampler.webview.seen].sort()).toEqual([501, 502]);
  });

  test('windows: a stale helper sample or process table is a null observation, never the last numbers', async () => {
    const sampler = new Sampler({ platform: 'win32', roles: roles(), timeoutMs: 3000, env: {} });
    await sampler.sampleWebview(1000); // nothing streamed yet
    sampler.onWebviewLine(tableLine([[500, 400, 'ferryx.exe'], [501, 500, 'msedgewebview2.exe']]), 1000);
    sampler.onWebviewLine(JSON.stringify({ k: 'w', p: [helper(501, 2, 100)] }), 1000);
    await sampler.sampleWebview(1000 + 3500); // sample older than 3 s
    sampler.onWebviewLine(JSON.stringify({ k: 'w', p: [helper(501, 2, 100)] }), 20_000);
    await sampler.sampleWebview(20_500); // table older than 15 s
    expect(sampler.webview.samples.every((sample) => sample.footprintBytes === null && sample.processCount === null)).toBe(true);
    expect(sampler.webview.samplerTimeouts).toBe(3);
    expect(Object.values(sampler.webviewSummary(0)).every((value) => value === null)).toBe(true);
  });

  test('macOS: the webview role is the explicit macos-xpc exemption; no gui role means no webview role', () => {
    const mac = new Sampler({ platform: 'darwin', roles: roles(), timeoutMs: 3000, env: {} });
    expect(mac.webview).toBeNull();
    expect(mac.webviewSummary(0)).toMatchObject({ rssBytes: null, footprintMiBP50: null, platformUnsupported: 'macos-xpc' });
    expect(new Sampler({ platform: 'linux', roles: roles(false), timeoutMs: 3000, env: {} }).webviewSummary(0)).toBeNull();
  });

  test('linux: helpers are found from /proc stat rows, through bwrap, by their 15-byte comm', async () => {
    const proc = mkdtempSync(path.join(os.tmpdir(), 'perf-gate-proc-'));
    try {
      const rows = [[1, 0, 'systemd'], [500, 400, 'ferryx'], [501, 500, 'bwrap'], [502, 501, 'WebKitWebProces'], [503, 500, 'WebKitNetworkPr'],
        [504, 500, 'Xvfb'], [600, 1, 'WebKitWebProces'], [700, 1, 'epiphany'], [701, 700, 'WebKitWebProces']];
      for (const [pid, ppid, comm] of rows) {
        mkdirSync(path.join(proc, String(pid)));
        writeFileSync(path.join(proc, String(pid), 'stat'), `${pid} (${comm}) S ${ppid} ${pid} ${pid} 0 -1 4194560 0 0 0 0 1 2 0 0 20 0 1 0 1 0 0`);
      }
      mkdirSync(path.join(proc, 'self'));
      expect((await linuxProcessTable(proc)).length).toBe(rows.length);
      const sampler = new Sampler({ platform: 'linux', roles: roles(), timeoutMs: 3000, env: {} });
      await sampler.refreshLinuxWebview(proc, 1000);
      expect(sampler.webview.pids).toEqual([502, 503]);
      expect(sampler.webview.refreshedAt).toBe(1000);
    } finally {
      rmSync(proc, { recursive: true, force: true });
    }
  });

  test.skipIf(process.platform !== 'linux')('linux: real WebKit-named descendants are sampled from /proc; an unrelated one is not', async () => {
    const dir = mkdtempSync(path.join(os.tmpdir(), 'perf-gate-webkit-'));
    const spawned = [];
    try {
      // A helper announces itself once it runs under its own name (comm is set at exec), then idles.
      for (const name of ['WebKitWebProcess', 'WebKitNetworkProcess']) {
        writeFileSync(path.join(dir, name), '#!/bin/sh\necho ready\nsleep 30\n:\n');
        chmodSync(path.join(dir, name), 0o755);
      }
      const web = path.join(dir, 'WebKitWebProcess');
      const net2 = path.join(dir, 'WebKitNetworkProcess');
      // The GUI stand-in: two direct helpers, one behind an intermediate shell (as bwrap), a non-helper.
      const gui = Bun.spawn(['sh', '-c', `"${web}" & "${net2}" & sh -c '"$1"; :' sandbox "${web}" & sleep 30 & wait`], { stdout: 'pipe', stderr: 'ignore' });
      const stranger = Bun.spawn([web], { stdout: 'pipe', stderr: 'ignore' });
      spawned.push(gui, stranger);
      const readyLines = async (proc, want) => {
        const decoder = new TextDecoder();
        let text = '';
        for await (const chunk of proc.stdout) {
          text += decoder.decode(chunk, { stream: true });
          if ((text.match(/ready\n/g) ?? []).length >= want) return;
        }
        throw new Error(`stdout closed after ${JSON.stringify(text)}`);
      };
      await Promise.all([readyLines(gui, 3), readyLines(stranger, 1)]);

      const sampler = new Sampler({ platform: 'linux', roles: new Map([['gui', { pid: gui.pid, name: 'sh' }]]), timeoutMs: 3000, env: {} });
      await sampler.refreshLinuxWebview();
      expect(sampler.webview.pids).toHaveLength(3);
      expect(sampler.webview.pids).not.toContain(stranger.pid);
      await sampler.sampleWebview();
      await sampler.sampleWebview(Date.now() + 1);
      const [first] = sampler.webview.samples;
      expect(first.processCount).toBe(3);
      expect(first.footprintBytes).toBeGreaterThan(0);
      expect(first.rssBytes).toBeGreaterThanOrEqual(first.footprintBytes);
      expect(first.threads).toBe(3);
      const metrics = summarizeWebview({ samples: sampler.webview.samples });
      expect(metrics.processCount).toBe(3);
      expect(metrics.footprintMiBP50).toBeGreaterThan(0);
      expect(metrics.cpuPctAvg).not.toBeNull();
      // The aggregation reads the same pids the table names as descendants of the GUI.
      const tree = descendantsOf(await linuxProcessTable(), [gui.pid]).map((row) => row.pid);
      for (const pid of sampler.webview.pids) expect(tree).toContain(pid);
    } finally {
      const tree = descendantsOf(await linuxProcessTable(), spawned.map((proc) => proc.pid));
      for (const row of tree) { try { process.kill(row.pid, 'SIGKILL'); } catch { /* gone */ } }
      for (const proc of spawned) proc.kill('SIGKILL');
      rmSync(dir, { recursive: true, force: true });
    }
  }, 20_000);
});

describe('gui seeding', () => {
  const seeded = guiSessionState({ workspaceId: 'ws', repoRoot: '/r', backendIds: ['b1', 'b2'], daemonEpoch: 7, seed: 'SEED1', now: 1, incarnations: new Map([['b1', 'i1']]) });

  test('one shell tab per backend session, bound to the daemon epoch', () => {
    const workspace = seeded.workspaces.ws;
    expect(seeded.activeWorkspaceId).toBe('ws');
    expect(workspace.layout.tabs).toHaveLength(2);
    expect(Object.values(workspace.terminalSessions).map((session) => [session.backendSessionId, session.daemonEpoch, session.incarnation])).toEqual([['b1', '7', 'i1'], ['b2', '7', null]]);
    expect(workspace.perfGateSeed).toBe('SEED1');
  });

  test('restore is proven only by a re-save without the marker and with every backend id', () => {
    expect(guiRestoreProven(JSON.stringify(seeded), ['b1', 'b2'], 'SEED1')).toBe(false);
    const resaved = JSON.parse(JSON.stringify(seeded));
    delete resaved.workspaces.ws.perfGateSeed;
    expect(guiRestoreProven(JSON.stringify(resaved), ['b1', 'b2'], 'SEED1')).toBe(true);
    expect(guiRestoreProven(JSON.stringify(resaved), ['b1', 'b3'], 'SEED1')).toBe(false);
    expect(guiRestoreProven(null, ['b1'], 'SEED1')).toBe(false);
  });
});

describe('gui frontend seeding', () => {
  test('the served index drops stored project lists and tips before the app script runs', () => {
    const html = seedPerfGateStorage('<html><head><script type="module" src="/app.js"></script></head></html>');
    const removal = html.indexOf('localStorage.removeItem');
    expect(removal).toBeGreaterThan(html.indexOf('<head>'));
    expect(removal).toBeLessThan(html.indexOf('/app.js'));
    for (const key of ['ferryx.projects', 'ferryx.active-project', 'rorca.projects', 'orca.active-project']) {
      expect(html).toContain(JSON.stringify(key));
    }
    expect(html).toContain('featureTipsEnabled:false');
    expect(html.indexOf('featureTipsEnabled')).toBeLessThan(html.indexOf('/app.js'));
  });

  test('shown output lines are fixed-width, so the first and last line each match once', () => {
    expect(shownOutputLine(1)).toBe(`perf-gate shown line 0000001 ${'y'.repeat(40)}`);
    expect(shownOutputLine(40000).startsWith('perf-gate shown line 0040000 ')).toBe(true);
  });
});

describe('end-of-window workload check', () => {
  const described = {
    sessions: [
      { backendId: 'a', localChildPid: 11, readerOpen: true },
      { backendId: 'b', localChildPid: 12, readerOpen: false },
      { backendId: 'c', localChildPid: 13, readerOpen: true },
      { backendId: 'd', localChildPid: null, readerOpen: true },
      { backendId: 'zz', localChildPid: 14, readerOpen: true },
    ],
  };

  test('a session counts only while listed, its reader is open and its shell is alive', () => {
    expect(liveSessionCount(described, ['a', 'b', 'c', 'd'])).toBe(3);
    expect(liveSessionCount(described, ['a', 'b', 'c', 'd'], (pid) => pid !== 13)).toBe(2);
    expect(liveSessionCount(null, ['a'])).toBe(0);
  });

  test('GUI panes still held in session_state.json', () => {
    expect(guiPanesHeld('{"x":"a","y":"c"}', ['a', 'b', 'c'])).toBe(2);
    expect(guiPanesHeld(null, ['a'])).toBe(0);
  });

  test('anything short of what was set up is named; a full workload is empty', () => {
    const expected = { liveSessions: 4, keeperOwned: 4, guiPanes: 4 };
    expect(workloadShortfall(expected, { liveSessions: 4, keeperOwned: 4, guiPanes: 4 })).toEqual([]);
    expect(workloadShortfall(expected, { liveSessions: 3, keeperOwned: 4 })).toEqual(['liveSessions 3/4', 'guiPanes unknown/4']);
  });
});

function binaryFrame(kind, payload, { sequence = 0n, readMicros = null } = {}) {
  const header = Buffer.alloc(20);
  header[0] = kind;
  header[1] = readMicros === null ? 0 : 1;
  header.writeBigUInt64LE(sequence, 4);
  header.writeUInt32LE(payload.length, 12);
  const extension = readMicros === null ? Buffer.alloc(0) : Buffer.alloc(8);
  if (readMicros !== null) extension.writeBigUInt64LE(readMicros);
  return Buffer.concat([header, extension, payload]);
}

describe('binary attach stream (binaryStreamV1)', () => {
  test('takeBinaryFrames splits output and JSON frames and keeps a partial tail', () => {
    const output = binaryFrame(1, Buffer.from('hello\n\x00'), { sequence: 7n, readMicros: 5n });
    const exit = binaryFrame(2, Buffer.from(JSON.stringify({ type: 'exit', sessionId: 's', exitCode: 3 })));
    const wire = Buffer.concat([output, exit]);
    const { frames, rest } = takeBinaryFrames(wire.subarray(0, wire.length - 1));
    expect(frames).toEqual([{ type: 'output', sequence: 7, byteLength: 7, payload: Buffer.from('hello\n\x00') }]);
    expect(rest.length).toBe(exit.length - 1);
    expect(takeBinaryFrames(wire).frames[1]).toEqual({ type: 'exit', sessionId: 's', exitCode: 3 });
  });

  test('an acknowledged attach switches the connection to binary; an unacknowledged one stays JSON', async () => {
    const dir = mkdtempSync(path.join(os.tmpdir(), 'perf-binary-'));
    const socketPath = path.join(dir, 's.sock');
    let acknowledge = false;
    const server = net.createServer((socket) => {
      let text = '';
      socket.on('data', (chunk) => {
        text += chunk.toString();
        for (let index = text.indexOf('\n'); index !== -1; index = text.indexOf('\n')) {
          const request = JSON.parse(text.slice(0, index));
          text = text.slice(index + 1);
          if (request.type === 'handshake') socket.write(`${JSON.stringify({ type: 'handshakeOk', version: 6, pid: 1, epoch: 1 })}\n`);
          if (request.type !== 'attach') continue;
          expect(request.binaryOutput).toBe(true);
          const answer = Buffer.from(`${JSON.stringify({ type: 'attachOk', sessionId: 's', binaryOutput: acknowledge || undefined })}\n`);
          const exit = { type: 'exit', sessionId: 's', exitCode: 0 };
          const stream = acknowledge
            ? Buffer.concat([binaryFrame(1, Buffer.alloc(1000, 0x0a)), binaryFrame(2, Buffer.from(JSON.stringify(exit)))])
            : Buffer.from(`${JSON.stringify({ type: 'output', sessionId: 's', sequence: 1, data: Buffer.alloc(1000, 0x0a).toString('base64') })}\n${JSON.stringify(exit)}\n`);
          socket.write(Buffer.concat([answer, stream]));
        }
      });
    });
    await new Promise((resolve) => server.listen(socketPath, resolve));
    try {
      for (const ack of [false, true]) {
        acknowledge = ack;
        let bytes = 0;
        let exited;
        const exitSeen = new Promise((resolve) => { exited = resolve; });
        const connection = await connectJsonLines(socketPath, 5_000, 5_000, (frame) => {
          if (frame.type === 'output') bytes += frame.byteLength ?? Buffer.from(frame.data, 'base64').length;
          if (frame.type === 'exit') exited(frame);
        });
        expect((await connection.call({ type: 'handshake', version: 6 })).type).toBe('handshakeOk');
        const attached = await connection.call({ type: 'attach', sessionId: 's', afterSequence: 0, binaryOutput: true });
        expect(attached.binaryOutput === true).toBe(ack);
        expect((await exitSeen).exitCode).toBe(0);
        expect(bytes).toBe(1000);
        connection.close();
      }
    } finally {
      server.close();
      rmSync(dir, { recursive: true, force: true });
    }
  });
});

describe('daemon endpoints', () => {
  test('unix uses the sockets; Windows reads the published loopback ports and per-boot tokens', () => {
    const root = mkdtempSync(path.join(os.tmpdir(), 'perf-gate-endpoint-'));
    try {
      const layout = makeLayout(root);
      expect(daemonEndpoint(layout, 'data', 'linux')).toEqual({ path: layout.daemonSocket });
      expect(daemonEndpoint(layout, 'control', 'darwin')).toEqual({ path: layout.controlSocket });
      mkdirSync(layout.runtime, { recursive: true });
      expect(daemonEndpoint(layout, 'data', 'win32')).toBeNull();
      writeFileSync(path.join(layout.runtime, 'daemon.port'), '51234');
      writeFileSync(path.join(layout.runtime, 'daemon.token'), 'data-token\n');
      writeFileSync(path.join(layout.runtime, 'control.port'), '51235\n');
      expect(daemonEndpoint(layout, 'control', 'win32')).toBeNull();
      writeFileSync(path.join(layout.runtime, 'control.token'), 'control-token');
      expect(daemonEndpoint(layout, 'data', 'win32')).toEqual({ host: '127.0.0.1', port: 51234, token: 'data-token' });
      expect(daemonEndpoint(layout, 'control', 'win32')).toEqual({ host: '127.0.0.1', port: 51235, token: 'control-token' });
      writeFileSync(path.join(layout.runtime, 'daemon.port'), 'not a port');
      expect(daemonEndpoint(layout, 'data', 'win32')).toBeNull();
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  });

  test('a token endpoint sends its token on the first frame only', async () => {
    const lines = [];
    const server = net.createServer((socket) => {
      let buffer = '';
      socket.on('data', (chunk) => {
        buffer += chunk.toString('utf8');
        let index;
        while ((index = buffer.indexOf('\n')) !== -1) {
          lines.push(JSON.parse(buffer.slice(0, index)));
          buffer = buffer.slice(index + 1);
          socket.write('{"type":"ok"}\n');
        }
      });
    });
    await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
    try {
      const connection = await connectJsonLines({ host: '127.0.0.1', port: server.address().port, token: 'boot-token' });
      await connection.call({ type: 'handshake', version: 6 });
      await connection.call({ type: 'listSessions' });
      connection.close();
      expect(lines).toEqual([{ type: 'handshake', version: 6, token: 'boot-token' }, { type: 'listSessions' }]);
    } finally {
      server.close();
    }
  });
});

describe('cursor position queries', () => {
  test('a query is counted once, also when it is split across chunks', () => {
    const scan = cursorQueryScanner();
    // The only bytes a maho-win ConPTY pane produced before it was answered.
    expect(scan(Buffer.from('G1s2bg==', 'base64'))).toBe(1);
    expect(scan(Buffer.from('prompt> \x1b['))).toBe(0);
    expect(scan(Buffer.from('6nxx'))).toBe(1);
    expect(scan(Buffer.from(`${CURSOR_POSITION_QUERY}a${CURSOR_POSITION_QUERY}`))).toBe(2);
    expect(scan(Buffer.from('x'.repeat(4096)))).toBe(0);
  });

  // A fake daemon whose one pane has sent only a query (the maho-win ConPTY case) and prints its
  // prompt once `printsAfterAnswer` and the answer arrives.
  async function settleAgainstFakePane({ printsAfterAnswer, timeoutMs }) {
    let subscriber = null;
    const server = net.createServer((socket) => {
      subscriber = socket;
      let buffer = '';
      socket.on('data', (chunk) => {
        buffer += chunk.toString('utf8');
        let index;
        while ((index = buffer.indexOf('\n')) !== -1) {
          const frame = JSON.parse(buffer.slice(0, index));
          buffer = buffer.slice(index + 1);
          if (frame.type === 'handshake') socket.write('{"type":"handshakeOk","pid":4242}\n');
          if (frame.type === 'attach') {
            socket.write(`${JSON.stringify({ type: 'attachOk', history: Buffer.from(CURSOR_POSITION_QUERY).toString('base64') })}\n`);
          }
        }
      });
    });
    await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
    const writes = [];
    const data = {
      call: async (request) => {
        writes.push(request);
        if (printsAfterAnswer) {
          subscriber.write(`${JSON.stringify({ type: 'output', sessionId: 's1', data: Buffer.from('PS C:\\> ').toString('base64') })}\n`);
        }
        return { type: 'writeOk' };
      },
    };
    try {
      const answered = await settlePanes({
        endpoint: { host: '127.0.0.1', port: server.address().port }, pid: 4242, data, sessionIds: ['s1'], timeoutMs,
      }).catch((error) => error);
      return { answered, writes };
    } finally {
      server.close();
    }
  }

  test('settlePanes answers a pane\'s query and returns once it prints its prompt', async () => {
    const { answered, writes } = await settleAgainstFakePane({ printsAfterAnswer: true, timeoutMs: 10_000 });
    expect(answered).toBe(1);
    expect(writes).toEqual([{ type: 'write', sessionId: 's1', data: Buffer.from(CURSOR_POSITION_REPORT).toString('base64') }]);
  });

  test('settlePanes fails a pane that prints nothing besides its query', async () => {
    const { answered, writes } = await settleAgainstFakePane({ printsAfterAnswer: false, timeoutMs: 300 });
    expect(answered.code).toBe('PANE_SILENT');
    expect(writes.length).toBe(1);
  });
});
