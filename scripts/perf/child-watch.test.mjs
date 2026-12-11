import { describe, expect, test } from 'bun:test';

import { createForkTracker, forkSummary, observeChildren, startChildWatch } from './child-watch.mjs';
import { Sampler } from './perf-gate.mjs';

const kids = (...pids) => pids.map((pid) => ({ pid, comm: pid >= 100 ? 'ps' : 'zsh' }));

describe('fork tracker', () => {
  test('baseline children are never forks; a child born and gone is one, one still running is long-lived', () => {
    const tracker = createForkTracker();
    observeChildren(tracker, kids(1, 2), 0);
    observeChildren(tracker, kids(1, 2, 100), 2);
    observeChildren(tracker, kids(1, 2), 4);
    observeChildren(tracker, kids(1, 101), 6); // shell 2 exited: a baseline child, not a fork
    observeChildren(tracker, kids(1, 101, 102), 8);
    observeChildren(tracker, kids(1, 102), 10);
    expect(forkSummary(tracker)).toEqual({ forks: 2, longLived: ['ps(102)'], byName: { ps: 3 }, baselineChildren: 2 });
  });

  test('after the window only exits are recorded, so a late short child is a fork and newcomers are ignored', () => {
    const tracker = createForkTracker();
    observeChildren(tracker, kids(1), 0);
    observeChildren(tracker, kids(1, 100), 2);
    observeChildren(tracker, kids(1, 101), 4, { acceptBirths: false });
    expect(forkSummary(tracker)).toMatchObject({ forks: 1, longLived: [] });
  });

  test('a pid that comes back after exiting is a new child', () => {
    const tracker = createForkTracker();
    observeChildren(tracker, [], 0);
    for (let at = 1; at <= 6; at += 1) observeChildren(tracker, at % 2 ? kids(100) : [], at);
    expect(forkSummary(tracker).forks).toBe(3);
  });
});

// A stub that, once told to go, starts a ~5 ms child every 500 ms and waits for it, the shape of the
// daemon's foreground observer running `ps`. The watcher must count at least 90% of them.
const CHILD = process.platform === 'win32' ? ['cmd.exe', '/d', '/c', 'exit'] : ['sleep', '0.005'];
const STUB = `
await new Promise((resolve) => process.stdin.once('data', resolve));
let spawned = 0;
for (let i = 0; i < Number(process.env.STUB_N); i += 1) {
  await Bun.spawn(JSON.parse(process.env.STUB_ARGV), { stdin: 'ignore', stdout: 'ignore', stderr: 'ignore' }).exited;
  spawned += 1;
  await Bun.sleep(500);
}
console.log(spawned);
`;

function startStub(count) {
  return Bun.spawn([process.execPath, '-e', STUB], {
    env: { ...process.env, STUB_N: String(count), STUB_ARGV: JSON.stringify(CHILD) },
    stdin: 'pipe',
    stdout: 'pipe',
    stderr: 'inherit',
  });
}

async function runStub(stub) {
  stub.stdin.write('go\n');
  stub.stdin.end();
  const [out, code] = await Promise.all([new Response(stub.stdout).text(), stub.exited]);
  expect(code).toBe(0);
  return Number(out.trim());
}

describe('child watch on a real process', () => {
  test('counts >= 90% of 5 ms children started every 500 ms, none of them long-lived', async () => {
    const stub = startStub(12);
    const watch = startChildWatch([stub.pid]);
    await watch.ready;
    const spawned = await runStub(stub);
    const entry = (await watch.stop()).get(stub.pid);
    const summary = forkSummary(entry.tracker);
    expect(spawned).toBe(12);
    expect(summary.forks).toBeGreaterThanOrEqual(Math.ceil(spawned * 0.9));
    expect(summary.forks).toBeLessThanOrEqual(spawned);
    expect(summary.longLived).toEqual([]);
    expect(entry.scans).toBeGreaterThan(100);
    // Windows sees 5 ms children only once the watcher runs at a 1 ms timer resolution.
    if (process.platform === 'win32') expect(entry.method).toBe('toolhelp32-snapshot-1ms');
  }, 30_000);

  test('Sampler.childSummary reports the same forks for a sampled role', async () => {
    const stub = startStub(10);
    const roles = new Map([['stub', { pid: stub.pid, name: 'bun' }]]);
    const sampler = new Sampler({ platform: process.platform, roles, timeoutMs: 3000, env: process.env });
    await sampler.start();
    const spawned = await runStub(stub);
    await sampler.stop();
    const state = roles.get('stub');
    const summary = sampler.childSummary(state);
    expect(summary.forks).toBeGreaterThanOrEqual(Math.ceil(spawned * 0.9));
    expect(summary.longLived).toEqual([]);
    expect(Object.keys(summary.byName).length).toBeGreaterThan(0);
    expect(state.children.size).toBe(summary.forks);
  }, 30_000);
});
