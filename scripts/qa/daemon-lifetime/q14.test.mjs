// Q14 (adoption todo 14) pure helpers: pre-boot session seeding, pane classification, and the
// saved-session wait pattern. No daemon, GUI or host is touched.
import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { rebootTarget, preBootSession, classifyPreBootPanes, absentPattern, STANDBY_PREFIX, QA_HOST_BOOT_TIME_ENV, BOOT_OVERRIDE_RECEIPT, describeAttribution } from './scenarios/q14.mjs';
import { seededProjectBootstrap, listRemoteRequests } from './scenarios/q14.mjs';
import { RUNNERS, assertRunnersComplete } from './run.mjs';
import { SCENARIO_IDS, applicable } from './lib/summary.mjs';
import { probeHooks, missingHooksFor } from './lib/hooks.mjs';

const panes = [
  { localSessionId: 'q14-pane-0-r', backendSessionId: 'b-old-0', incarnation: 'i0' },
  { localSessionId: 'q14-pane-1-r', backendSessionId: 'b-old-1', incarnation: 'i1' },
];

test('Q14 is registered on every platform with a runner', () => {
  assert.ok(SCENARIO_IDS.includes('Q14'));
  for (const p of ['mac', 'linux', 'windows']) assert.equal(applicable('Q14', p), true);
  assert.ok(assertRunnersComplete(RUNNERS, ['Q14']));
});

test('the qaHostBootOverride hook is present in this checkout and gates only Q14', () => {
  const repo = new URL('../../../', import.meta.url).pathname;
  for (const platform of ['mac', 'linux', 'windows']) {
    const hooks = probeHooks(repo, platform);
    assert.equal(hooks.qaHostBootOverride.present, true, platform);
    assert.deepEqual(missingHooksFor('Q14', hooks), [], platform);
  }
  const absent = probeHooks('/nowhere', 'linux', () => '', () => false);
  assert.ok(missingHooksFor('Q14', absent).some((h) => h.id === 'qaHostBootOverride'));
});

test('harness env name and receipt match host_boot.rs', () => {
  const src = readFileSync(new URL('../../../crates/ferryx-foundation/src/host_boot.rs', import.meta.url), 'utf8');
  assert.match(src, new RegExp(`QA_HOST_BOOT_TIME_ENV: &str = "${QA_HOST_BOOT_TIME_ENV}"`));
  assert.match(src, /QA_RUN_ID_ENV: &str = "FERRYX_QA_RUN_ID"/);
  assert.ok(src.includes(`"${BOOT_OVERRIDE_RECEIPT}"`));
});

test('rebootTarget reuses the saved active local workspace, else the QA workspace', () => {
  const saved = { activeWorkspaceId: 'home', workspaces: { home: { workspaceId: 'home', repoRoot: '/h', activeWorktreePath: '/h', worktrees: [{ path: '/h' }] } } };
  assert.deepEqual(rebootTarget(saved, { workspaceId: 'qa', repoDir: '/r' }), { workspaceId: 'home', repoRoot: '/h', worktreePath: '/h', worktrees: [{ path: '/h' }], reused: true });
  const ssh = { activeWorkspaceId: 'ssh:x', workspaces: { 'ssh:x': { repoRoot: '/s', target: { kind: 'ssh', hostId: 'h' } } } };
  assert.equal(rebootTarget(ssh, { workspaceId: 'qa', repoDir: '/r' }).workspaceId, 'qa');
  assert.equal(rebootTarget(null, { workspaceId: 'qa', repoDir: '/r' }).repoRoot, '/r');
});

test('preBootSession binds every pane to its pre-boot backend under the pre-boot epoch and keeps other workspaces', () => {
  const existing = { version: 3, workspaces: { other: { workspaceId: 'other' } } };
  const target = rebootTarget(null, { workspaceId: 'qa', repoDir: '/r' });
  const s = preBootSession(existing, { target, panes, daemonEpoch: 1700, seed: 'SEED', now: 5 });
  assert.equal(s.activeWorkspaceId, 'qa');
  assert.ok(s.workspaces.other);
  const ws = s.workspaces.qa;
  assert.equal(ws.qaRebootSeed, 'SEED');
  assert.deepEqual(ws.layout.tabs.map((t) => t.sessionId), panes.map((p) => p.localSessionId));
  for (const p of panes) {
    assert.equal(ws.terminalSessions[p.localSessionId].backendSessionId, p.backendSessionId);
    assert.equal(ws.terminalSessions[p.localSessionId].daemonEpoch, '1700');
  }
});

test('absentPattern matches only a saved session that no longer names any of the texts', () => {
  const re = new RegExp(absentPattern(['b-old-0', 'b-old-1']));
  assert.equal(re.test('{"timestamp":1,"x":"b-old-1"}'), false);
  assert.equal(re.test('{"timestamp":1,"x":"b-new"}'), true);
  assert.equal(re.test(''), false, 'an empty or unwritten file is not a settled session');
  assert.equal(new RegExp(absentPattern(['a.b'])).test('{"timestamp":1,"v":"axb"}'), true, 'texts are literal');
});

test('the restore check keys on the qaRebootSeed marker, not on seeded tab ids the GUI keeps', () => {
  const seed = 'SEED42';
  const target = rebootTarget(null, { workspaceId: 'qa', repoDir: '/r' });
  const seeded = preBootSession(null, { target, panes, daemonEpoch: 1700, seed, now: 5 });
  const restoreCheck = new RegExp(absentPattern([`"qaRebootSeed":"${seed}"`]));
  assert.equal(restoreCheck.test(JSON.stringify(seeded)), false, 'the seeded file still carries the marker');
  const resaved = structuredClone(seeded);
  delete resaved.workspaces.qa.qaRebootSeed;
  resaved.timestamp = 6;
  const text = JSON.stringify(resaved);
  assert.ok(text.includes(`q14-tab-0-${seed}`), 'the GUI re-save keeps the seeded tab ids');
  assert.equal(restoreCheck.test(text), true);
});

test('classifyPreBootPanes counts panes still bound to a pre-boot id as Reconnecting', () => {
  const saved = (bindings) => ({ workspaces: { qa: { terminalSessions: Object.fromEntries(Object.entries(bindings).map(([k, v]) => [k, { backendSessionId: v }])) } } });
  const fixed = classifyPreBootPanes(saved({ 'q14-pane-0-r': null, 'q14-pane-1-r': 'b-new' }), { workspaceId: 'qa', panes, liveIds: ['b-new'] });
  assert.deepEqual(fixed.counts, { preBoot: 2, exited: 1, replaced: 1, reconnecting: 0, other: 0, missing: 0 });
  const standby = classifyPreBootPanes(saved({ 'q14-pane-0-r': `${STANDBY_PREFIX}q14-pane-0-r`, 'q14-pane-1-r': null }), { workspaceId: 'qa', panes, liveIds: [] });
  assert.equal(standby.counts.exited, 2);
  const stuck = classifyPreBootPanes(saved({ 'q14-pane-0-r': 'b-old-0', 'q14-pane-1-r': 'b-old-1' }), { workspaceId: 'qa', panes, liveIds: [] });
  assert.equal(stuck.counts.reconnecting, 2);
  const gone = classifyPreBootPanes(saved({ 'q14-pane-0-r': 'b-zzz' }), { workspaceId: 'qa', panes, liveIds: [] });
  assert.deepEqual([gone.counts.other, gone.counts.missing], [1, 1]);
});

test('seededProjectBootstrap leaves only the reboot target so an earlier scenario project cannot win the restore', () => {
  const target = rebootTarget(null, { workspaceId: 'qa-daemon-lifetime', repoDir: '/r' });
  const out = seededProjectBootstrap(target);
  assert.deepEqual(out.projects.map((p) => p.workspaceId), ['qa-daemon-lifetime']);
  assert.equal(out.activeProjectId, 'qa-daemon-lifetime');
  assert.equal(out.projects[0].repoRoot, '/r');
  assert.deepEqual(out.projects[0].target, { kind: 'local' });
  // The rollout Q11 leaves behind is a second, unrelated project: the reset must not carry it.
  const afterQ11 = [{ workspaceId: 'ssh:9aee', repoRoot: '/s' }, ...out.projects];
  assert.equal(afterQ11.length, 2);
  assert.deepEqual(seededProjectBootstrap(target).projects.map((p) => p.workspaceId), ['qa-daemon-lifetime']);
});


// Run 20261112t072829z on maho-win: Q14 died with `spawn sh ENOENT` because the reset scanned
// sessions/ with `ls remote-request-*.json`. A Windows host ships no sh, so the scan goes through
// the agent's own file methods and must still find the pairing requests on every platform.
test('the remote-request reset lists pairing requests without a shell (Windows has none)', async () => {
  const calls = [];
  const agent = {
    call: async (method, args) => {
      calls.push({ method, args });
      if (method === 'listDir') return ['remote-request-9aee.json', 'session_state.json', 'remote-request-7c1.json', 'remote-projects.json'];
      return null;
    },
  };
  const found = await listRemoteRequests(agent, 'C:\\Users\\sook\\AppData\\Roaming\\ferryx\\sessions');
  assert.deepEqual(found, [
    'C:\\Users\\sook\\AppData\\Roaming\\ferryx\\sessions\\remote-request-9aee.json',
    'C:\\Users\\sook\\AppData\\Roaming\\ferryx\\sessions\\remote-request-7c1.json',
  ]);
  assert.deepEqual(calls.map((c) => c.method), ['listDir'], 'no exec: a shell cannot be assumed');
  assert.equal(calls.some((c) => c.args?.command === 'sh'), false);
  // A missing or unreadable sessions dir is no pending request, not a thrown scenario.
  assert.deepEqual(await listRemoteRequests({ call: async () => { throw new Error('ENOENT'); } }, '/nope'), []);
  assert.deepEqual(await listRemoteRequests({ call: async () => null }, '/nope'), []);
});

const ownerEpoch = 1795028552472;
const ownerPid = 17312;
const handshake = { type: 'handshakeOk', pid: ownerPid, epoch: ownerEpoch };
const emptyReply = { type: 'describeLiveSessionsOk', epoch: ownerEpoch, sessions: [] };

test('an empty describe from the restarted owner retains the identity of the responder', () => {
  const receipt = describeAttribution(emptyReply, { ownerEpoch, ownerPid, handshake });
  assert.deepEqual(receipt, {
    ownerEpoch, ownerPid, responseEpoch: ownerEpoch, responseType: emptyReply.type,
    handshakeEpoch: ownerEpoch, handshakePid: ownerPid, handshakeType: handshake.type, attributed: true,
  });
});

test('a missing or different response cannot authenticate an empty describe', () => {
  for (const reply of [null, { sessions: [] }, { ...emptyReply, type: 'listSessionsOk' },
    { ...emptyReply, sessions: null }, { ...emptyReply, epoch: ownerEpoch - 1 }, { ...emptyReply, epoch: String(ownerEpoch) }]) {
    assert.equal(describeAttribution(reply, { ownerEpoch, ownerPid, handshake }).attributed, false);
  }
});

test('an unverified owner or a different data connection cannot claim the reply', () => {
  for (const peer of [null, { ...handshake, type: 'protocolMismatch' },
    { ...handshake, pid: ownerPid - 1 }, { ...handshake, epoch: ownerEpoch - 1 }, { ...handshake, epoch: null }]) {
    assert.equal(describeAttribution(emptyReply, { ownerEpoch, ownerPid, handshake: peer }).attributed, false);
  }
  assert.equal(describeAttribution(emptyReply, { ownerPid, handshake }).attributed, false);
  assert.equal(describeAttribution(emptyReply, { ownerEpoch, handshake }).attributed, false);
});
