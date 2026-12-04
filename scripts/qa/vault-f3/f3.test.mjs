// Unit tests for the F3 harness: scenario table, canary scanning, receipt validation, isolation,
// presence script writing, and the broker_host hunks. These are pure — no daemon, no app, no CLI,
// no build. They exist so a wrong PASS cannot be manufactured by a harness bug.
//
//   bun test scripts/qa/vault-f3/f3.test.mjs

import test from 'node:test';
import assert from 'node:assert/strict';
import { mkdtempSync, readFileSync, writeFileSync, rmSync } from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

import {
  SCENARIOS, SCENARIO_IDS, GATES, appliesTo, missingGates, requiredAssertionIds, runnableScenarios,
  scenarioById, verdict,
} from './lib/scenarios.mjs';
import {
  CANARY, RECEIPT_SCHEMA, canaryForms, countCanary, newReceipt, validateReceipt, assertReceiptShape, writeReceipt,
} from './lib/receipt.mjs';
import {
  PRESENCE_SCRIPT_FILE, VAULT_ENV, assertFreshRunRoot, assertVaultIsolation, vaultEnv, vaultLayout,
} from './lib/isolation.mjs';
import { FORMAT, appendPresenceOutcomes, readPresenceScript, writePresenceScript } from './lib/presence.mjs';
import { BROKER_HOST_HUNKS, applyHunks, inspectBrokerHost } from './lib/broker-hunks.mjs';
import { parseArgs, UsageError, planRun } from './run.mjs';
import { containsLeaseToken, epochIncrementedOnce, httpObservations, replyCode, sasDigits, enrollmentAudited } from './lib/security-scenarios.mjs';

test('SAS screen parsing requires exactly six digits with optional middle hyphen', () => {
  assert.equal(sasDigits('001-234\n'), '001234');
  assert.equal(sasDigits('001234'), '001234');
  for (const input of [null, '', '12345', '1234567', 'code: 123-456', '123-456\n123-456', 'abc-def']) {
    assert.equal(sasDigits(input), null);
  }
});

test('enrollment audit requires the enrolled device and actual scripted approver', () => {
  const entry = { event: 'device_added', purpose_kind: 'device-b', approver: 'scripted' };
  assert.equal(enrollmentAudited([entry], 'device-b'), true);
  for (const entries of [[], null, [{ ...entry, event: 'rejected' }],
    [{ ...entry, purpose_kind: 'other' }], [{ ...entry, approver: undefined }],
    [{ ...entry, approver: 'polkit' }]]) {
    assert.equal(enrollmentAudited(entries, 'device-b'), false);
  }
});

test('security reply codes preserve agent and owner stable codes', () => {
  assert.equal(replyCode({ error: { code: 'METHOD_NOT_AVAILABLE' } }), 'METHOD_NOT_AVAILABLE');
  assert.equal(replyCode({ type: 'error', code: 'PRESENCE_DENIED' }), 'PRESENCE_DENIED');
  assert.equal(replyCode({ result: {} }), null);
});

test('lease-token detection catches nested issued tokens but not metadata', () => {
  assert.equal(containsLeaseToken({ result: { token: 'signed' } }), true);
  assert.equal(containsLeaseToken([{ result: { lease_token: 'signed' } }]), true);
  assert.equal(containsLeaseToken({ result: { lease_id: 'id', token: '' } }), false);
  assert.equal(containsLeaseToken(null), false);
  assert.equal(containsLeaseToken({ error: { code: 'REJECTED' } }), false);
});

test('handover epoch accepts only one increment of a nonzero integer', () => {
  assert.equal(epochIncrementedOnce(7, 8), true);
  for (const [before, after] of [[7, 7], [7, 9], [0, 1], [null, 1], ['7', 8], [7.5, 8.5], [Infinity, Infinity]]) {
    assert.equal(epochIncrementedOnce(before, after), false);
  }
});

test('HTTP observations require delivery, literal bytes, a landed redirect, and redaction', () => {
  const secret = 'fixture-secret';
  const a = [
    { url: '/echo', headers: { authorization: secret }, body: '{{secret}}' },
    { url: '/redirect', headers: { authorization: secret }, body: '' },
  ];
  const b = [{ url: '/landed', headers: {}, body: '' }];
  const redacted = { body: '[REDACTED:item]' };
  assert.deepEqual(httpObservations(a, b, redacted, secret), { header: true, literal: true, redirect: true, redacted: true });
  assert.equal(httpObservations(a, [], redacted, secret).redirect, false);
  assert.equal(httpObservations(a, [{ ...b[0], headers: { Authorization: secret } }], redacted, secret).redirect, false);
  assert.equal(httpObservations([{ ...a[0], body: secret }], b, redacted, secret).literal, false);
  assert.equal(httpObservations(a, b, { body: `[REDACTED:item] ${secret}` }, secret).redacted, false);
  assert.deepEqual(httpObservations([], [], null, secret), { header: false, literal: false, redirect: false, redacted: false });
});

const MAC = { platform: 'mac', home: '/Users/qa' };
const LINUX = { platform: 'linux', home: '/home/qa', uid: 1000 };

function tmp() {
  return mkdtempSync(path.join(os.tmpdir(), 'f3-test-'));
}

test('every scenario id is F3-nn, unique, and carries a gate and a surface', () => {
  assert.equal(new Set(SCENARIO_IDS).size, SCENARIO_IDS.length);
  for (const scenario of SCENARIOS) {
    assert.match(scenario.id, /^F3-\d{2}$/);
    assert.ok(scenario.assertions.length > 0, `${scenario.id} has no assertions`);
    assert.ok(scenario.surface.length > 0, `${scenario.id} has no surface`);
    for (const gate of scenario.gates) assert.ok(GATES[gate], `${scenario.id} names unknown gate ${gate}`);
    for (const lane of scenario.lanes) assert.ok(['mac-darwin', 'linux-unix', 'windows-win32'].includes(lane));
  }
});

test('assertion ids are unique across the whole matrix', () => {
  const ids = SCENARIOS.flatMap((scenario) => scenario.assertions.map((assertion) => assertion.id));
  assert.equal(new Set(ids).size, ids.length);
});

test('gates decide runnability rather than the driver guessing', () => {
  assert.deepEqual(runnableScenarios([]).map((s) => s.id), []);
  const g1 = runnableScenarios(['G1']).map((s) => s.id);
  assert.ok(g1.includes('F3-01'));
  assert.ok(g1.includes('F3-02'));
  assert.ok(!g1.includes('F3-05'), 'F3-05 also needs the session capability from G2');
  assert.deepEqual(missingGates('F3-11', ['G2']), ['G4']);
  assert.deepEqual(missingGates('F3-12', []), ['G2', 'G5']);
});

test('lanes are per scenario, and windows is deliberately absent', () => {
  assert.ok(appliesTo('F3-01', 'mac-darwin'));
  assert.ok(!appliesTo('F3-01', 'windows-win32'));
  assert.ok(!SCENARIOS.some((scenario) => scenario.lanes.includes('windows-win32')));
});

test('verdict refuses a pass with no assertions, a failing one, or a canary hit', () => {
  const scenario = { ...scenarioById('F3-01'), lane: 'mac-darwin' };
  assert.equal(verdict({ scenario, assertions: [], canaryHits: 0 }), 'FAIL');
  assert.equal(verdict({ scenario, assertions: [{ id: 'a', ok: false }], canaryHits: 0 }), 'FAIL');
  assert.equal(verdict({ scenario, assertions: [{ id: 'a', ok: true }], canaryHits: 1 }), 'FAIL');
  assert.equal(verdict({ scenario, assertions: [{ id: 'a', ok: true }], canaryHits: 0 }), 'PASS');
  assert.equal(verdict({ scenario, assertions: [{ id: 'a', ok: true }], canaryHits: 0, blockedReason: 'x' }), 'BLOCKED');
});

test('a blocked scenario is BLOCKED even with passing assertions', () => {
  const scenario = { ...scenarioById('F3-11'), lane: 'linux-unix' };
  assert.equal(
    verdict({ scenario, assertions: [{ id: 'F3-11.a', ok: true }], canaryHits: 0, blockedReason: 'G4 unwired' }),
    'BLOCKED',
  );
});

test('canary scanning covers every encoding the plan names', () => {
  assert.equal(canaryForms().length, 5);
  assert.ok(countCanary(CANARY) >= 1);
  const base64 = Buffer.from(CANARY, 'utf8').toString('base64');
  assert.ok(countCanary(`leak ${base64} here`) >= 1);
  const hex = Buffer.from(CANARY, 'utf8').toString('hex');
  assert.ok(countCanary(`leak ${hex} here`) >= 1);
  assert.equal(countCanary('nothing to see'), 0);
});

test('a receipt that omits a required assertion is downgraded from PASS', () => {
  const receipt = newReceipt({
    runId: '20261201t101500z',
    scenario: 'F3-01',
    lane: 'mac-darwin',
    host: { rosterName: 'maho-mac', hostname: 'CQFQ4P2LXK', uname: 'Darwin 27.2.1 arm64' },
    commit: { ferryx: 'dac1d857a00bc89832b0a4e8fc2fae419075a781', dirty: true },
    startedAt: new Date('2026-12-01T01:15:00Z').toISOString(),
    durationMs: 10,
    build: { profile: 'debug', features: ['vault-scripted-presence'], presence: 'scripted' },
    assertions: [{ id: 'F3-01.a', statement: 'ready', ok: true, observed: 'ready=true' }],
    isolation: { dataDir: '/r/data', runtimeDir: '/r/run', sessionDir: '/r/s', vaultHome: '/r/data/vault' },
  });
  const validated = validateReceipt(receipt);
  assert.equal(validated.status, 'FAIL', 'four assertions were required, one was recorded');
  assert.match(validated.notes, /missing assertions: F3-01\.b/);
});

test('a complete receipt with zero canary hits is a PASS', () => {
  const assertions = requiredAssertionIds('F3-01').map((id) => ({ id, statement: id, ok: true, observed: 'ok' }));
  const receipt = newReceipt({
    runId: '20261201t101500z',
    scenario: 'F3-01',
    lane: 'mac-darwin',
    host: { rosterName: 'maho-mac', hostname: 'CQFQ4P2LXK', uname: 'Darwin 27.2.1 arm64' },
    commit: { ferryx: 'dac1d857a00bc89832b0a4e8fc2fae419075a781', dirty: false },
    startedAt: new Date('2026-12-01T01:15:00Z').toISOString(),
    durationMs: 10,
    build: { profile: 'debug', features: [], presence: 'real-os' },
    assertions,
    isolation: { dataDir: '/r/data', runtimeDir: '/r/run', sessionDir: '/r/s', vaultHome: '/r/data/vault' },
  });
  const validated = validateReceipt(receipt);
  assert.equal(validated.status, 'PASS');
  assertReceiptShape(validated);
});

test('a canary in any observed value fails the receipt', () => {
  const assertions = requiredAssertionIds('F3-01').map((id, index) => ({
    id, statement: id, ok: true, observed: index === 0 ? `secret ${CANARY}` : 'ok',
  }));
  const receipt = newReceipt({
    runId: '20261201t101500z',
    scenario: 'F3-01',
    lane: 'mac-darwin',
    host: { rosterName: 'maho-mac', hostname: 'h', uname: 'u' },
    commit: { ferryx: 'dac1d857a00bc89832b0a4e8fc2fae419075a781', dirty: false },
    startedAt: new Date().toISOString(),
    durationMs: 1,
    build: { profile: 'debug', features: [], presence: 'real-os' },
    assertions,
    isolation: { dataDir: '/d', runtimeDir: '/r', sessionDir: '/s', vaultHome: '/d/v' },
  });
  assert.ok(receipt.canaryHits >= 1);
  assert.equal(validateReceipt(receipt).status, 'FAIL');
});

test('assertReceiptShape rejects a PASS with no assertions and a BLOCKED with no reason', () => {
  const base = {
    schema: RECEIPT_SCHEMA, runId: '20261201t101500z', scenario: 'F3-01', status: 'PASS',
    assertions: [], canaryHits: 0,
  };
  assert.throws(() => assertReceiptShape(base), /PASS without assertions/);
  assert.throws(() => assertReceiptShape({ ...base, status: 'BLOCKED' }), /BLOCKED without reason/);
});

test('writeReceipt stores the validated receipt under the attempt dir', () => {
  const dir = tmp();
  try {
    const assertions = requiredAssertionIds('F3-02').map((id) => ({ id, statement: id, ok: true, observed: 'ok' }));
    const receipt = newReceipt({
      runId: '20261201t101500z',
      scenario: 'F3-02',
      lane: 'linux-unix',
      host: { rosterName: 'omarchy2', hostname: 'indo', uname: 'Linux 7.2.15 x86_64', observedMismatch: true },
      commit: { ferryx: 'dac1d857a00bc89832b0a4e8fc2fae419075a781', dirty: true },
      startedAt: new Date().toISOString(),
      durationMs: 5,
      build: { profile: 'debug', features: [], presence: 'real-os' },
      assertions,
      isolation: { dataDir: '/d', runtimeDir: '/r', sessionDir: '/s', vaultHome: '/d/v' },
    });
    const { file, receipt: validated } = writeReceipt(path.join(dir, 'F3-02', 'attempt-1'), receipt);
    assert.equal(validated.status, 'PASS');
    assert.ok(file.endsWith(path.join('F3-02', 'attempt-1', 'receipt.json')));
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test('vaultLayout keeps the vault home and presence script inside the run root', () => {
  const layout = vaultLayout({ runDir: '/runs/20261201t101500z', runId: '20261201t101500z', platform: 'posix' });
  assert.equal(layout.vaultHome, path.join(layout.data, 'vault'));
  assert.equal(layout.presenceScript, path.join(layout.root, PRESENCE_SCRIPT_FILE));
  assert.ok(layout.vaultHome.startsWith(layout.root));
  assert.ok(layout.presenceScript.startsWith(layout.root));
});

test('a presence script is never placed inside the vault home', () => {
  const layout = {
    root: '/runs/r1',
    vaultHome: '/runs/r1/data/vault',
    data: '/runs/r1/data',
  };
  assert.throws(
    () => writePresenceScript({ layout: { ...layout, root: '/runs/r1/data/vault' }, runId: '20261201t101500z', outcomes: ['approve'] }),
    /inside the vault home/,
  );
});

test('isolation refuses a vault home inside the real Ferryx data dir', () => {
  const layout = {
    root: '/tmp/r1',
    data: '/tmp/r1/data',
    runtime: '/tmp/r1/run',
    sessions: '/tmp/r1/sessions',
    vaultHome: '/Users/qa/Library/Application Support/Ferryx/vault',
    presenceScript: '/tmp/r1/qa-presence.json',
  };
  assert.throws(() => assertVaultIsolation({ runId: 'r', layout, ...MAC }), /inside/);
});

test('isolation accepts a fully private run root', () => {
  const layout = {
    root: '/tmp/f3-r1',
    data: '/tmp/f3-r1/data',
    runtime: '/tmp/f3-r1/run',
    sessions: '/tmp/f3-r1/sessions',
    vaultHome: '/tmp/f3-r1/data/vault',
    presenceScript: '/tmp/f3-r1/qa-presence.json',
  };
  assert.doesNotThrow(() => assertVaultIsolation({ runId: '20261201t101500z', layout, ...LINUX }));
});

test('a populated run root is refused so two runs never share evidence', () => {
  const dir = tmp();
  try {
    const layout = { root: dir };
    assert.doesNotThrow(() => assertFreshRunRoot(layout));
    writeFileSync(path.join(dir, 'keep'), 'x');
    assert.throws(() => assertFreshRunRoot(layout), /already holds a run/);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test('vaultEnv sets the vault roots and hides the script unless scripted presence is chosen', () => {
  const layout = vaultLayout({ runDir: '/tmp/f3', runId: '20261201t101500z', platform: 'posix' });
  const realOs = vaultEnv({ runId: '20261201t101500z', layout, platform: 'linux', presence: 'real-os' });
  assert.equal(realOs[VAULT_ENV.VAULT_HOME], layout.vaultHome);
  assert.equal(realOs[VAULT_ENV.PRESENCE_SCRIPT], undefined);
  assert.equal(realOs[VAULT_ENV.FILE_IDENTITY], '1');

  const scripted = vaultEnv({ runId: '20261201t101500z', layout, platform: 'linux', presence: 'scripted' });
  assert.equal(scripted[VAULT_ENV.PRESENCE_SCRIPT], layout.presenceScript);
});

test('the presence script round-trips, appends, and rejects a foreign run id', () => {
  const dir = tmp();
  try {
    const layout = { root: dir, vaultHome: path.join(dir, 'data', 'vault') };
    const file = writePresenceScript({ layout, runId: '20261201t101500z', outcomes: ['approve', 'deny'] });
    assert.deepEqual(readPresenceScript(file), { runId: '20261201t101500z', outcomes: ['approve', 'deny'] });
    assert.equal(JSON.parse(readFileSync(file, 'utf8')).format, FORMAT);
    appendPresenceOutcomes({ layout, runId: '20261201t101500z', outcomes: ['timeout'] });
    assert.deepEqual(readPresenceScript(file).outcomes, ['approve', 'deny', 'timeout']);
    assert.throws(
      () => appendPresenceOutcomes({ layout, runId: '20260101t000000z', outcomes: ['approve'] }),
      /belongs to run/,
    );
    assert.throws(() => writePresenceScript({ layout, runId: '20261201t101500z', outcomes: ['yes'] }), /unknown presence outcome/);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test('the broker_host hunks apply exactly once and are idempotent afterwards', () => {
  const source = [
    'use keyferryx_core::presence::{OsPresence, Presence};',
    '',
    '        Self::start_in_with_browser_fill(',
    '            home,',
    '            runtime,',
    '            Arc::new(OsPresence),',
    '            BROKER_ACQUIRE_TIMEOUT,',
    '            browser_fill_handler,',
    '        )',
  ].join('\n');
  const { text, report } = applyHunks(source);
  assert.deepEqual(report.map((entry) => entry.applied), [true, true]);
  assert.ok(!text.includes('OsPresence'), text);
  assert.ok(text.includes('super::broker_presence()'));
  // A second run finds nothing to apply.
  assert.deepEqual(applyHunks(text).report.map((entry) => entry.applied), [false, false]);
  assert.equal(BROKER_HOST_HUNKS.length, 2);
});

test('the hunk inspector reports pending hunks against this checkout', () => {
  const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../../..');
  const { report } = inspectBrokerHost(repoRoot);
  assert.equal(report.length, 2);
  for (const entry of report) {
    assert.equal(typeof entry.pending, 'boolean');
    assert.equal(typeof entry.already, 'boolean');
    assert.ok(!(entry.pending && entry.already), `${entry.id} is both pending and applied`);
  }
});

test('parseArgs rejects an unknown lane and accepts a gate list', () => {
  assert.throws(() => parseArgs(['--lane', 'solaris']), UsageError);
  assert.deepEqual(parseArgs(['--gates', 'G1,G2']).gates, ['G1', 'G2']);
  assert.throws(() => parseArgs(['--gates', 'G9']), UsageError);
  assert.throws(() => parseArgs(['--only', 'F3-99']), UsageError);
  assert.equal(parseArgs(['--plan']).mode, 'plan');
  assert.equal(parseArgs(['--dry-run']).mode, 'dry-run');
});

test('planRun resolves a private root without launching anything', () => {
  const plan = planRun({ runId: '20261201t101500z', lane: 'linux-unix', home: '/home/qa', uid: 1000 });
  assert.equal(plan.platform, 'linux');
  assert.equal(plan.runId, '20261201t101500z');
  assert.ok(plan.layout.vaultHome.includes('20261201t101500z'));
  assert.ok(!plan.layout.vaultHome.includes('.local/share/Ferryx'));
});
