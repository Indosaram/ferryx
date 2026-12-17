import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { daemonControlTransport } from './herdr-reference-fixtures.mjs';
import {
  CHAT_SCENARIOS, FIXTURE_CARD, SCENARIOS, UsageError, WIRE,
  accountMachine, agentCommand, causeOf, claudeProjectSlug, claudeTranscriptLines, configProblems, createFixtureInput,
  daemonProtocolVersionFromSource, historyTurns, insideRoot, isolatedEnv, mentionPath, newRunId,
  pairedHostRow, parseArgs, pidGone, profileLayout, promptHandle, redact, refusalOf, sessionTargetFrom,
  sshPrecondition, summarize, transcriptTurns, vtmpRunRoot,
} from './remote-pane-chat.mjs';

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '..', '..');

const goodConfig = () => ({
  relayOrigin: 'https://o.example.ts.net:8448',
  relayFront: { kind: 'tailscale-serve', publicPort: 8448, backendPort: 18448 },
  ownerEmail: 'qa@example.com',
  structuredProvider: 'claude',
  hosts: {
    lnx: { platform: 'linux', sshDestination: 'lnx', bun: '/b/bun', checkout: '/c', binary: '/c/ferryx', cli: '/c/ferryx-cli', relay: '/c/ferryx-relay' },
    win: { platform: 'win32', sshDestination: 'win', bun: 'C:\\b\\bun.exe', checkout: 'C:\\c', binary: 'C:\\c\\ferryx.exe', cli: 'C:\\c\\ferryx-cli.exe' },
  },
});

test('parseArgs takes the four required flags and refuses the rest', () => {
  assert.deepEqual(parseArgs(['--config', 'h.json', '--owner', 'lnx', '--viewer', 'win', '--evidence', 'out']),
    { config: 'h.json', owner: 'lnx', viewer: 'win', evidence: 'out' });
  assert.equal(parseArgs(['--config', 'h', '--owner', 'a', '--viewer', 'b', '--evidence', 'e', '--run-id', 'abc123']).runId, 'abc123');
  assert.throws(() => parseArgs(['--config', 'h', '--owner', 'a', '--viewer', 'b']), UsageError);
  assert.throws(() => parseArgs(['--config', 'h', '--owner', 'a', '--viewer', 'a', '--evidence', 'e']), /two different machines/);
  assert.throws(() => parseArgs(['--config', 'h', '--owner', 'a', '--viewer', 'b', '--evidence', 'e', '--live']), /unknown argument/);
  assert.throws(() => parseArgs(['--config', '--owner']), /needs a value/);
  assert.throws(() => parseArgs(['--config', 'h', '--owner', 'a', '--viewer', 'b', '--evidence', 'e', '--run-id', 'NO/']), /run-id/);
});

test('a run id is short enough for every socket path and only [a-z0-9]', () => {
  const id = newRunId(new Date('2026-12-17T05:06:07Z'), 'a1b2c3d4');
  assert.equal(id, '26121705a1b2');
  assert.match(id, /^[a-z0-9]{12}$/);
});

test('configProblems accepts a linux owner and a windows viewer', () => {
  assert.deepEqual(configProblems(goodConfig(), 'lnx', 'win'), []);
});

test('configProblems refuses a windows owner, an http origin and a mismatched serve port', () => {
  const config = goodConfig();
  config.hosts.win.relay = 'C:\\c\\ferryx-relay.exe';
  assert.ok(configProblems(config, 'win', 'lnx').some((p) => p.includes('owner must be linux or darwin')));
  assert.ok(configProblems({ ...goodConfig(), relayOrigin: 'http://o.example:8448' }, 'lnx', 'win').some((p) => p.includes('must be https')));
  assert.ok(configProblems({ ...goodConfig(), relayOrigin: 'https://o.example:9000' }, 'lnx', 'win').some((p) => p.includes('publicPort')));
  assert.ok(configProblems(goodConfig(), 'lnx', 'missing').some((p) => p.includes('hosts.missing')));
  const noRelay = goodConfig();
  delete noRelay.hosts.lnx.relay;
  assert.ok(configProblems(noRelay, 'lnx', 'win').some((p) => p.includes('relay is required')));
});

test('the run root lives under ~/.cache/vtmp and never under a temp dir', () => {
  assert.equal(vtmpRunRoot('/home/u', 'abc123', 'linux'), '/home/u/.cache/vtmp/remote-pane-chat-abc123');
  assert.equal(vtmpRunRoot('C:\\Users\\sook\\', 'abc123', 'win32'), 'C:\\Users\\sook\\.cache\\vtmp\\remote-pane-chat-abc123');
  assert.throws(() => vtmpRunRoot('home/u', 'abc123', 'linux'), /not absolute/);
  assert.throws(() => vtmpRunRoot('Users\\sook', 'abc123', 'win32'), /not absolute/);
});

test('insideRoot refuses siblings and parents', () => {
  assert.equal(insideRoot('/r/run', '/r/run/o/data'), true);
  assert.equal(insideRoot('/r/run', '/r/run'), true);
  assert.equal(insideRoot('/r/run', '/r/run2/x'), false);
  assert.equal(insideRoot('/r/run', '/r/run/../other'), false);
});

test('a profile layout is what daemonControlTransport dials, isolated in every dir', () => {
  const layout = profileLayout('/home/u/.cache/vtmp/remote-pane-chat-26121705a1b2', 'o', 'linux');
  const transport = daemonControlTransport(layout, { platform: 'linux' });
  assert.equal(transport.socketPath, '/home/u/.cache/vtmp/remote-pane-chat-26121705a1b2/o/runtime/daemon.sock');
  assert.ok(Buffer.byteLength(transport.socketPath) < 104, 'the socket path fits sun_path');
  const windows = daemonControlTransport(layout, { platform: 'win32' });
  assert.equal(windows.requiresToken, true);
  const env = isolatedEnv(layout, { HOME: '/home/u', PATH: '/bin' }, { FERRYX_MACHINE_TOKEN: 't' });
  assert.equal(env.HOME, layout.paths.home);
  assert.equal(env.USERPROFILE, layout.paths.home);
  assert.equal(env.FERRYX_DATA_DIR, layout.paths.data);
  assert.equal(env.FERRYX_RUNTIME_DIR, layout.paths.runtime);
  assert.equal(env.PATH, '/bin');
  assert.throws(() => profileLayout('/r', 'x'), /not o or v/);
});

test('the protocol revision is the default arm of the source constant', () => {
  const text = '#[cfg(not(any(feature = "a")))]\npub const DAEMON_PROTOCOL_VERSION: u32 = 6;\n#[cfg(feature = "a")]\npub const DAEMON_PROTOCOL_VERSION: u32 = 7;\n';
  assert.equal(daemonProtocolVersionFromSource(text), 6);
  assert.throws(() => daemonProtocolVersionFromSource('nothing'), /not found/);
  const real = daemonProtocolVersionFromSource(readFileSync(join(ROOT, ...WIRE.protocolSource), 'utf8'));
  assert.ok(Number.isInteger(real) && real > 0);
});

test('accountMachine picks exactly one machine and stringifies its epoch', () => {
  const list = [{ machineId: 'm-o', machineRecordId: 42, enrollmentEpoch: 3, displayName: 'owner box' }, { machineId: 'm-v', machineRecordId: 'r2', enrollmentEpoch: '1' }];
  assert.deepEqual(accountMachine(list, 'm-o'), { machineRecordId: '42', enrollmentEpoch: '3', displayName: 'owner box' });
  assert.equal(accountMachine(list, 'm-v').displayName, 'm-v');
  assert.throws(() => accountMachine(list, 'nope'), /0 account machines/);
  assert.throws(() => accountMachine([{ machineId: 'x' }], 'x'), /no machineRecordId/);
});

test('redact hides every credential-shaped key at any depth', () => {
  const value = redact({ request: { pairingToken: 'p', accountSessionToken: 's', machineId: 'm', nested: [{ deviceToken: 'd', privateKey: 'k' }] } });
  assert.deepEqual(value, { request: { pairingToken: '[REDACTED]', accountSessionToken: '[REDACTED]', machineId: 'm', nested: [{ deviceToken: '[REDACTED]', privateKey: '[REDACTED]' }] } });
});

test('pairedHostRow needs machine scope, a paired row and a non-null attach', () => {
  const row = { relayOrigin: 'https://o', machineId: 'm-o', displayLabel: 'o', grantScope: 'machine', deviceToken: 'secret', generation: '2', authStatus: 'paired', attach: { publicKey: 'k', epoch: '1' } };
  const good = pairedHostRow({ version: 1, hosts: { 'host-1': row }, generations: {} }, 'm-o');
  assert.equal(good.hostId, 'host-1');
  assert.deepEqual(good.problems, []);
  assert.equal(good.row.deviceToken, '[REDACTED]');
  assert.deepEqual(pairedHostRow({ hosts: { h: { ...row, grantScope: 'mirror' } } }, 'm-o').problems, ['grantScope is "mirror", not machine']);
  assert.deepEqual(pairedHostRow({ hosts: { h: { ...row, attach: undefined } } }, 'm-o').problems, ['attach is null']);
  assert.deepEqual(pairedHostRow({ hosts: { a: row, b: row } }, 'm-o').problems, ['2 inventory rows for machine m-o']);
  assert.deepEqual(pairedHostRow(null, 'm-o').problems, ['inventory has no hosts map']);
});

test('sessionTargetFrom returns the owner-published target of one session', () => {
  const target = { machineId: 'm-o', daemonEpoch: '7', sessionId: 's-1' };
  const reply = { type: 'pairedHostOperationOk', response: { hostId: 'h', generation: '1', result: { kind: 'sessions', data: { revision: '1', sessions: [{ target }, { target: { ...target, sessionId: 's-2' } }] } } } };
  assert.deepEqual(sessionTargetFrom(reply, 's-1'), target);
  assert.throws(() => sessionTargetFrom(reply, 's-9'), /0 published sessions/);
  assert.throws(() => sessionTargetFrom({ type: 'error' }, 's-1'), /SESSIONS_REPLY/);
});

test('a fixture transcript reads back as the same user and assistant turns', () => {
  assert.equal(claudeProjectSlug('/home/u/.cache/vtmp/r/o/repo/panes/chat'), '-home-u--cache-vtmp-r-o-repo-panes-chat');
  const turns = [{ role: 'user', text: 'seed question' }, { role: 'assistant', text: 'seed answer' }, { role: 'user', text: 'second' }];
  const lines = claudeTranscriptLines({ sessionId: 'sid', cwd: '/w', turns });
  const parsed = lines.map((line) => JSON.parse(line));
  assert.equal(parsed[0].parentUuid, null);
  assert.equal(parsed[1].parentUuid, parsed[0].uuid);
  assert.equal(parsed[2].parentUuid, parsed[1].uuid);
  assert.ok(parsed.every((entry) => entry.sessionId === 'sid' && entry.cwd === '/w'));
  const withNoise = ['{"type":"summary","summary":"x"}', ...lines, JSON.stringify({ type: 'assistant', isSidechain: true, message: { content: [{ type: 'text', text: 'side' }] } })].join('\n');
  assert.deepEqual(transcriptTurns(withNoise), turns.map((turn) => ({ role: turn.role === 'user' ? 'user' : 'assistant', text: turn.text })));
});

test('historyTurns reads the turns of a history page wherever the page nests them', () => {
  const body = { requestId: 'r', ok: true, data: { page: { source: 'claude', turns: [
    { id: 't1', role: 'user', parts: [{ kind: 'text', text: 'seed question' }] },
    { id: 't2', role: 'assistant', parts: [{ kind: 'thinking', text: 'hmm' }, { kind: 'text', text: 'seed ' }, { kind: 'text', text: 'answer' }] },
    { id: 't3', role: 'system', parts: [{ kind: 'text', text: 'ignored' }] },
  ] } } };
  assert.deepEqual(historyTurns(body), [{ role: 'user', text: 'seed question' }, { role: 'assistant', text: 'seed answer' }]);
  assert.deepEqual(historyTurns({}), []);
});

test('refusalOf reads every lane envelope and passes a success as null', () => {
  assert.equal(refusalOf({ type: 'referenceChatOk', reply: { status: 200, body: { turns: [] } } }), null);
  assert.equal(refusalOf({ type: 'structuredChatForwardOk', hostId: 'h', status: 200, body: { parts: [] } }), null);
  assert.equal(refusalOf({ type: 'referenceChatFileOk', reply: { status: 204, body: null } }), null);
  const expired = refusalOf({ type: 'referenceChatOk', reply: { status: 410, body: { error: { code: 'TARGET_EXPIRED', message: 'gone', details: { hostId: 'h', hostLabel: 'Owner', cause: 'expired' } } } } });
  assert.equal(expired.code, 'TARGET_EXPIRED');
  assert.equal(causeOf(expired), WIRE.cause.expired);
  assert.deepEqual(refusalOf({ type: 'error', code: 'X', message: 'm' }), { status: null, code: 'X', message: 'm', details: null });
  assert.equal(refusalOf({ type: 'structuredChatForwardOk', status: 502, body: {} }).code, 'HTTP_502');
  assert.equal(causeOf(refusalOf({ type: 'referenceChatOk', reply: { status: 404, body: { error: { code: 'NOT_FOUND' } } } })), null);
  // A submit the link dropped after dispatch names its host but no cause: it may have landed.
  const dropped = refusalOf({ type: 'referenceChatOk', reply: { status: 409, body: { error: { code: WIRE.code.outcomeUnknown, message: 'm', details: { hostId: 'h', hostLabel: 'Owner' } } } } });
  assert.equal(dropped.code, 'OPERATION_OUTCOME_UNKNOWN');
  assert.equal(causeOf(dropped), null);
  assert.equal(refusalOf(undefined).code, 'NO_REPLY');
});

test('promptHandle finds the card id and the screen revision', () => {
  const body = { data: { prompt: { id: 'p-1', agent: 'claude', kind: 'menu', title: 'Choose an option', question: 'Do you want to proceed?', options: [] }, screenRevision: 'rev-9' } };
  assert.deepEqual(promptHandle(body), { promptId: 'p-1', screenRevision: 'rev-9' });
  assert.equal(promptHandle({ data: { prompt: null } }), null);
});

test('mentionPath reads the "@path " mention a staged file carries', () => {
  assert.equal(mentionPath('@.ferryx/chat-files/a1/rpc.txt '), '.ferryx/chat-files/a1/rpc.txt');
  assert.throws(() => mentionPath('rpc.txt'), /MENTION_SHAPE/);
});

test('pidGone is true only for ESRCH', () => {
  const thrower = (code) => () => { throw Object.assign(new Error(code), { code }); };
  assert.equal(pidGone(1, thrower('ESRCH')), true);
  assert.equal(pidGone(1, thrower('EPERM')), false);
  assert.equal(pidGone(1, () => true), false);
  assert.throws(() => pidGone(1, thrower('EINVAL')), /EINVAL/);
  assert.equal(pidGone(process.pid), false);
});

test('the SSH precondition holds only on exit 0 and keeps the git output', () => {
  assert.deepEqual(sshPrecondition({ code: 0 }), { holds: true, command: 'git merge-base --is-ancestor 353166e2d origin/main', exitCode: 0, output: '' });
  const pending = sshPrecondition({ code: 1, stdout: '', stderr: '' });
  assert.equal(pending.holds, false);
  assert.equal(sshPrecondition({ code: 128, stderr: 'fatal: Not a valid commit name 353166e2d\n' }).output, 'fatal: Not a valid commit name 353166e2d');
});

test('the fixture input reads lines, pastes, an interrupt and the card answer', () => {
  const input = createFixtureInput();
  assert.deepEqual(input.feed('hel'), []);
  assert.deepEqual(input.feed('lo\r'), [{ event: 'rx', text: 'hello' }]);
  assert.deepEqual(input.feed('\x1b[200~pasted text\x1b[201~\r'), [{ event: 'rx', text: 'pasted text' }]);
  assert.deepEqual(input.feed('ab\x7fc\n'), [{ event: 'rx', text: 'ac' }]);
  input.showCard();
  assert.equal(input.state, 'card');
  assert.deepEqual(input.feed('x\r'), [{ event: 'answer', choice: 'yes' }]);
  input.showCard();
  assert.deepEqual(input.feed('2'), [{ event: 'answer', choice: 'no' }]);
  assert.deepEqual(input.feed('\x1b'), [{ event: 'interrupt' }]);
  assert.equal(input.state, 'idle');
  assert.ok(FIXTURE_CARD.includes('Do you want to proceed?') && FIXTURE_CARD.includes('Enter to confirm \u00b7 Esc to cancel'));
});

test('summarize passes only with every scenario PASS, SSH PENDING allowed, pids gone and teardown held', () => {
  const pass = (id) => ({ id, status: 'PASS' });
  const paired = SCENARIOS.filter((id) => !id.startsWith('SSH-')).map(pass);
  const ssh = SCENARIOS.filter((id) => id.startsWith('SSH-')).map((id) => ({ id, status: 'PENDING' }));
  const pids = [{ host: 'o', pid: 10, role: 'o-daemon', observedExit: 'ESRCH' }];
  const base = { runId: 'r', owner: 'o', viewer: 'v', pids, teardown: [{ resource: 'x', ok: true }], sshCheck: null, startedAt: 's', endedAt: 'e' };
  assert.equal(summarize({ ...base, scenarios: [...paired, ...ssh] }).exitCode, 0);
  assert.equal(summarize({ ...base, scenarios: [...paired.slice(1), ...ssh] }).scenarios[0].status, 'NOT_RUN');
  assert.equal(summarize({ ...base, scenarios: [...paired.slice(1), ...ssh] }).exitCode, 1);
  assert.equal(summarize({ ...base, scenarios: [...paired.slice(0, -1), { id: paired.at(-1).id, status: 'PENDING' }, ...ssh] }).exitCode, 1);
  assert.equal(summarize({ ...base, scenarios: [...paired, ...ssh], pids: [{ ...pids[0], observedExit: 'alive' }] }).exitCode, 1);
  assert.equal(summarize({ ...base, scenarios: [...paired, ...ssh], pids: [] }).exitCode, 1);
  assert.equal(summarize({ ...base, scenarios: [...paired, ...ssh], teardown: [{ resource: 'x', ok: false }] }).exitCode, 1);
  assert.equal(CHAT_SCENARIOS.length * 2 + 9, SCENARIOS.length);
});

test('agentCommand starts this file with --agent, never the --rpc native-remote-agent also answers', () => {
  assert.deepEqual(agentCommand({ sshDestination: 'local', bun: '/b/bun' }, '/c/scripts/qa/remote-pane-chat.mjs'), ['/b/bun', ['/c/scripts/qa/remote-pane-chat.mjs', '--agent']]);
  const [ssh, unix] = agentCommand({ sshDestination: 'lnx', platform: 'linux', bun: '/b/bun' }, '/c/x.mjs');
  assert.equal(ssh, 'ssh');
  assert.equal(unix.at(-1), "'/b/bun' '/c/x.mjs' --agent");
  const [, win] = agentCommand({ sshDestination: 'win', platform: 'win32', bun: 'C:\\b\\bun.exe' }, 'C:\\c\\x.mjs');
  assert.ok(win.at(-1).endsWith(' --agent"'));
  assert.ok(!win.at(-1).includes('--rpc'));
});

test('the wire block builds the daemon frames the product round-trips', () => {
  // daemon/protocol.rs (rpcv/w2-t3) StructuredChatForward round-trip fixture.
  assert.deepEqual(WIRE.request.structuredChatForward(WIRE.structuredRoute.pane('daemon-session:abc'), WIRE.structuredOp.openForPane('codex')),
    { type: 'structuredChatForward', route: { pane: { backendSessionId: 'daemon-session:abc' } }, request: { op: 'openForPane', body: { provider: 'codex' } } });
  assert.deepEqual(WIRE.request.structuredChatForward(WIRE.structuredRoute.host('host-1'), WIRE.structuredOp.turn('sc-1', 'hi')),
    { type: 'structuredChatForward', route: { host: { hostId: 'host-1' } }, request: { op: 'turn', sessionId: 'sc-1', body: { text: 'hi' } } });
  assert.deepEqual(WIRE.request.referenceChatFile('daemon-session:abc', WIRE.fileOp.remove('a-1')), { type: 'referenceChatFile', sessionId: 'daemon-session:abc', op: { kind: 'remove', attachmentId: 'a-1' } });
  const stage = WIRE.fileOp.stage({ name: 'n.txt', bytes: Buffer.from('abc') });
  assert.deepEqual(stage, { kind: 'stage', params: { name: 'n.txt', mediaType: 'text/plain', sizeBytes: 3, contentBase64: 'YWJj' } });
  const chat = WIRE.request.referenceChat({ kind: 'submit', target: { hostId: 'h', ownerId: 'o', epoch: '3', backendSessionId: 'daemon-session:abc' }, providerSessionId: 'p', registryId: 'claude', params: WIRE.referenceParams.submit('t') });
  assert.equal(chat.type, 'referenceChat');
  assert.match(chat.request.requestId, /^[0-9a-f-]{36}$/);
  assert.deepEqual(chat.request.target, { target: { hostId: 'h', ownerId: 'o', epoch: '3', backendSessionId: 'daemon-session:abc' }, providerSessionId: 'p' });
  assert.deepEqual(chat.request.params, { text: 't', origin: 'chat' });
  assert.deepEqual(Object.keys(WIRE.account.redeemRequest({ grant: { relayOrigin: 'r', machineId: 'm', pairingToken: 'p', machineAttachPublicKey: 'k' }, displayLabel: 'd', enrollmentEpoch: '1', accountSessionToken: 's' })).sort(),
    ['accountSessionToken', 'displayLabel', 'enrollmentEpoch', 'machineAttachPublicKey', 'machineId', 'pairingToken', 'relayOrigin']);
  assert.equal(WIRE.account.grantRequest({ machineRecordId: 'r', enrollmentEpoch: '1', deviceLabel: 'v', installationId: 'i', attachPublicKey: 'k' }).grantScope, 'machine');
  assert.equal(WIRE.sshSpawn, null);
});
