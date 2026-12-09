import { afterAll, describe, expect, test } from 'bun:test';
import { chmodSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import os from 'node:os';
import path from 'node:path';

import { GuardError } from '../lib/perf-fixture.mjs';
import {
  defaultBin,
  guiRestoreProven,
  guiSessionState,
  parseGateArgs,
  runCommand,
  windowsCounterScript,
  windowsSamplerScript,
} from './perf-gate.mjs';

function fakeBins() {
  const dir = mkdtempSync(path.join(os.tmpdir(), 'perf-gate-test-'));
  for (const name of ['ferryx', 'ferryx-ptykeeper', 'ferryx-remote-helper']) {
    writeFileSync(path.join(dir, name), '#!/bin/sh\n');
    chmodSync(path.join(dir, name), 0o755);
  }
  return dir;
}

describe('parseGateArgs', () => {
  const dir = fakeBins();
  const daemon = path.join(dir, 'ferryx');

  test('defaults per scenario and sibling binaries of --daemon-bin', () => {
    const idle = parseGateArgs(['idle', '--daemon-bin', daemon, '--out', '/tmp/o'], {}, 'linux');
    expect(idle).toMatchObject({ scenario: 'idle', sessions: 20, minutes: 10, bytesPerTick: 0, keeper: 'off', maxRegress: 5, gates: null });
    expect(idle.keeperBin).toBe(path.join(dir, 'ferryx-ptykeeper'));
    expect(idle.helperBin).toBe(path.join(dir, 'ferryx-remote-helper'));
    expect(idle.guiBin).toBe(daemon);
    const busy = parseGateArgs(['busy', '--daemon-bin', daemon, '--out', '/tmp/o', '--sessions', '50'], {}, 'linux');
    expect(busy.bytesPerTick).toBe(12288);
    const helper = parseGateArgs(['helper', '--daemon-bin', daemon, '--out', '/tmp/o', '--sessions', '4', '--dag-subs', '2'], {}, 'linux');
    expect(helper).toMatchObject({ ptys: 4, dagSubs: 2 });
    const gated = parseGateArgs(['idle', '--daemon-bin', daemon, '--out', '/tmp/o', '--gates', 'is', '--compare', 'b.json', '--max-regress', '10'], {}, 'linux');
    expect(gated).toMatchObject({ gates: 'is', compare: 'b.json', maxRegress: 10 });
  });

  test('refuses what cannot be measured honestly', () => {
    const base = ['--daemon-bin', daemon, '--out', '/tmp/o'];
    expect(() => parseGateArgs(['nope', ...base], {}, 'linux')).toThrow(GuardError);
    expect(() => parseGateArgs(['idle', ...base, '--keeper', 'on'], {}, 'linux')).toThrow(/macOS-only/);
    expect(() => parseGateArgs(['idle', ...base, '--keeper', 'on'], {}, 'darwin')).not.toThrow();
    expect(() => parseGateArgs(['idle', ...base, '--bytes-per-tick', '10'], {}, 'linux')).toThrow(GuardError);
    expect(() => parseGateArgs(['busy', ...base, '--bytes-per-tick', '0'], {}, 'linux')).toThrow(GuardError);
    expect(() => parseGateArgs(['idle', '--daemon-bin', daemon], {}, 'linux')).toThrow(/--out/);
    expect(() => parseGateArgs(['idle', ...base, '--gates', 'all'], {}, 'linux')).toThrow(GuardError);
    expect(() => parseGateArgs(['idle', ...base, '--sessions', '1.5'], {}, 'linux')).toThrow(GuardError);
    expect(() => parseGateArgs(['idle', '--daemon-bin', path.join(dir, 'missing'), '--out', '/tmp/o'], {}, 'linux')).toThrow(/not found/);
  });

  test('without --daemon-bin the cargo debug dir is used, never PATH', () => {
    expect(defaultBin('ferryx', { env: { CARGO_TARGET_DIR: '/x/target' } })).toBe(path.join('/x/target', 'debug', `ferryx${process.platform === 'win32' ? '.exe' : ''}`));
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
  test('pids are embedded as integers and the loop polls children at 4 Hz', () => {
    const script = windowsSamplerScript([10, '20; Remove-Item x']);
    expect(script).toContain('$targets=@(10,NaN)');
    expect(script).toContain('Start-Sleep -Milliseconds 250');
    expect(script).not.toContain('$pid=');
  });

  test('the counter process name is sanitised', () => {
    const script = windowsCounterScript("ferryx'; rm");
    expect(script).toContain('\\Thread(ferryxrm*)\\Context Switches/sec');
  });
});

describe('gui seeding', () => {
  const seeded = guiSessionState({ workspaceId: 'ws', repoRoot: '/r', backendIds: ['b1', 'b2'], daemonEpoch: 7, seed: 'SEED1', now: 1 });

  test('one shell tab per backend session, bound to the daemon epoch', () => {
    const workspace = seeded.workspaces.ws;
    expect(seeded.activeWorkspaceId).toBe('ws');
    expect(workspace.layout.tabs).toHaveLength(2);
    expect(Object.values(workspace.terminalSessions).map((session) => [session.backendSessionId, session.daemonEpoch])).toEqual([['b1', '7'], ['b2', '7']]);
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
