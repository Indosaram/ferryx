// Fast unit self-tests for the browser-vault-everywhere QA harness (`bun test`).
//
// Pure & hermetic: runs ONLY in-process fixtures, temporary SQLite files, and static SKILL.md
// parsing — never launches daemons or touches production files.

import { afterAll, describe, expect, test } from 'bun:test';
import { Database } from 'bun:sqlite';
import { mkdtempSync, rmSync } from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import {
  assertMachineIsolation,
  IsolationError,
  makeQaRunId,
  readPresenceScript,
  writePresenceScript,
} from './cluster.mjs';
import {
  startFixtureSuite,
  subscribeFixtureEvents,
  verifyFixturePortsReleased,
} from './fixtures.mjs';
import {
  ALL_IS_IDS,
  auditAccountSqliteZeroPlaintext,
  buildCheckResult,
  buildVerdictReport,
  countSensitiveMatches,
  DEGRADED_IS_IDS,
  HAPPY_IS_IDS,
  IS15_SUBCHECKS,
  needleEncodings,
  redactText,
  redactValue,
  validateVerdictReport,
  VERDICT_SCHEMA,
} from './redaction.mjs';
import { parseArgs, REPO_ROOT, selectScenarios, UsageError } from './run.mjs';
import {
  expandSkillCommandToProbes,
  extractSkillCliCommands,
  isUnknownCommandOutput,
  readSkillMarkdown,
  validateBrowserMcpToolsSchema,
} from './skill-check.mjs';

const tempRoot = mkdtempSync(path.join(os.tmpdir(), 'bve-harness-test-'));
afterAll(() => {
  rmSync(tempRoot, { recursive: true, force: true });
});

describe('fixture HTTP servers (Bun.serve)', () => {
  test('cookie login, second-domain isolation, device-bound rejection, SSE form submit, and port release', async () => {
    const suite = await startFixtureSuite();
    const sse = await subscribeFixtureEvents(suite.origins.siteA);
    try {
      // 1. Standard cookie-login fixture (`siteA`)
      const unauthDash = await fetch(`${suite.origins.siteA}/dashboard`, { redirect: 'manual' });
      expect(unauthDash.status).toBe(302);
      expect(unauthDash.headers.get('location')).toContain('/login');

      const loginA = await fetch(`${suite.origins.siteA}/login`, { method: 'POST', redirect: 'manual' });
      expect(loginA.status).toBe(200);
      const cookieHeaderA = (loginA.headers.get('set-cookie') ?? '').split(';')[0];
      expect(cookieHeaderA).toContain('fx_session=');

      const authDash = await fetch(`${suite.origins.siteA}/dashboard`, {
        headers: { cookie: cookieHeaderA },
        redirect: 'manual',
      });
      expect(authDash.status).toBe(200);
      expect(await authDash.text()).toContain('SITE_A_AUTH_OK');

      const whoamiA = await fetch(`${suite.origins.siteA}/whoami`, {
        headers: { cookie: cookieHeaderA },
      }).then((r) => r.json());
      expect(whoamiA.authenticated).toBe(true);
      expect(JSON.stringify(whoamiA)).not.toContain(suite.tokens.siteACookie);

      // 2. Second unrelated domain (`siteB`) rejects siteA cookie and accepts only its own
      const whoamiBWithA = await fetch(`${suite.origins.siteB}/whoami`, {
        headers: { cookie: cookieHeaderA },
      }).then((r) => r.json());
      expect(whoamiBWithA.authenticated).toBe(false);

      const dashBUnauth = await fetch(`${suite.origins.siteB}/dashboard`, {
        headers: { cookie: cookieHeaderA },
        redirect: 'manual',
      });
      expect(dashBUnauth.status).toBe(302);

      const loginB = await fetch(`${suite.origins.siteB}/login`, { method: 'POST' });
      const cookieHeaderB = (loginB.headers.get('set-cookie') ?? '').split(';')[0];
      const dashBAuth = await fetch(`${suite.origins.siteB}/dashboard`, {
        headers: { cookie: cookieHeaderB },
        redirect: 'manual',
      });
      expect(dashBAuth.status).toBe(200);

      // 3. Device-bound fixture (`deviceBound`): works once on origin, rejects target reload -> /login + password input
      const loginBound = await fetch(`${suite.origins.deviceBound}/login`, { method: 'POST' });
      const boundCookie = (loginBound.headers.get('set-cookie') ?? '').split(';')[0];
      const firstHit = await fetch(`${suite.origins.deviceBound}/account`, {
        headers: { cookie: boundCookie },
        redirect: 'manual',
      });
      expect(firstHit.status).toBe(200);

      const secondHit = await fetch(`${suite.origins.deviceBound}/account`, {
        headers: { cookie: boundCookie },
        redirect: 'manual',
      });
      expect(secondHit.status).toBe(302);
      expect(secondHit.headers.get('location')).toContain('/login?reason=device_bound');

      const boundLoginPage = await fetch(`${suite.origins.deviceBound}/login`).then((r) => r.text());
      expect(boundLoginPage).toContain('type="password"');

      // 4. Form submit triggers SSE event cleanly with zero sleeps
      const formBody = new FormData();
      formBody.set('note', 'hello-bve');
      const formPost = await fetch(`${suite.origins.siteA}/form`, { method: 'POST', body: formBody });
      expect(formPost.status).toBe(200);
      const ev = await sse.waitFor((rec) => rec.kind === 'form-submit' && rec.site === 'siteA');
      expect(ev.nonEmpty).toBe(true);
      expect(ev.noteLength).toBe(9);

      // 5. Localhost dev server and vault HTTP fixture
      const devRes = await fetch(`${suite.origins.localDev127}/dev`);
      expect(devRes.status).toBe(200);
      expect(await devRes.text()).toContain('LOCALHOST_DEV_OK');

      const vaultUnauth = await fetch(`${suite.origins.vaultHttp}/echo-secret`);
      expect(vaultUnauth.status).toBe(401);
      const vaultAuth = await fetch(`${suite.origins.vaultHttp}/echo-secret`, {
        headers: { authorization: `Bearer ${suite.tokens.vaultExpectedHeader}` },
      });
      expect(vaultAuth.status).toBe(200);
    } finally {
      sse.close();
      await suite.stop();
    }

    const released = verifyFixturePortsReleased(suite.ports, suite.host);
    expect(released.every((entry) => entry.released)).toBe(true);
  });
});

describe('CLI argument parsing', () => {
  test('parses valid flags and scenario selectors', () => {
    const defaults = parseArgs([]);
    expect(defaults.scenarios).toEqual([...ALL_IS_IDS]);
    expect(defaults.skipEngine).toBe(false);
    expect(defaults.requireEngine).toBe(false);

    const happy = parseArgs(['--scenario', 'happy', '--skip-engine', '--out-dir', '/tmp/bve-out']);
    expect(happy.scenarios).toEqual([...HAPPY_IS_IDS]);
    expect(happy.skipEngine).toBe(true);
    expect(happy.outDir).toBe(path.resolve('/tmp/bve-out'));

    const degraded = parseArgs(['--scenario=degraded', '--require-engine']);
    expect(degraded.scenarios).toEqual([...DEGRADED_IS_IDS]);
    expect(degraded.requireEngine).toBe(true);

    const subset = parseArgs([
      '--scenario', 'is-1,IS-14,IS-1,is-15',
      '--ferryx-bin', '/tmp/ferryx',
      '--cli-bin', '/tmp/ferryx-cli',
      '--account-bin', '/tmp/ferryx-account',
      '--relay-bin', '/tmp/ferryx-relay',
      '--keep-temp',
    ]);
    expect(subset.scenarios).toEqual(['IS-1', 'IS-14', 'IS-15']);
    expect(subset.keepTemp).toBe(true);
  });

  test('rejects invalid flags, unknown scenarios, missing values, and conflicting engine flags', () => {
    expect(() => parseArgs(['--bogus'])).toThrow(UsageError);
    expect(() => parseArgs(['--out-dir'])).toThrow(UsageError);
    expect(() => parseArgs(['--out-dir', '--skip-engine'])).toThrow(UsageError);
    expect(() => parseArgs(['--scenario', 'IS-99'])).toThrow(UsageError);
    expect(() => parseArgs(['--skip-engine', '--require-engine'])).toThrow(UsageError);
    expect(() => selectScenarios('IS-0')).toThrow(UsageError);
  });
});

describe('isolation and presence script guards', () => {
  test('accepts strictly isolated temp layout and rejects production roots', () => {
    const runId = makeQaRunId(new Date('2026-12-26T13:45:00Z'));
    expect(runId).toBe('20261226t134500z');

    const runDir = path.join(tempRoot, 'iso-ok');
    const rtDir = path.join(tempRoot, 'iso-rt');
    const good = {
      home: path.join(runDir, 'home'),
      dataDir: path.join(runDir, 'data'),
      runtimeDir: path.join(rtDir, 'a'),
      sessionDir: path.join(runDir, 'sessions'),
      vaultHome: path.join(runDir, 'data', 'vault'),
      presenceScript: path.join(runDir, 'qa-presence.json'),
    };
    expect(() => assertMachineIsolation(good, [runDir, rtDir], { platform: 'darwin', home: '/Users/testuser', uid: 501 })).not.toThrow();

    // Production macOS Application Support vault must be refused
    expect(() => assertMachineIsolation(
      { ...good, vaultHome: '/Users/testuser/Library/Application Support/Ferryx/vault' },
      [runDir, rtDir, '/Users/testuser/Library/Application Support/Ferryx'],
      { platform: 'darwin', home: '/Users/testuser', uid: 501 },
    )).toThrow(IsolationError);

    // Production Linux runtime `/tmp/ferryx-1000` must be refused
    expect(() => assertMachineIsolation(
      { ...good, runtimeDir: '/tmp/ferryx-1000' },
      [runDir, '/tmp/ferryx-1000'],
      { platform: 'linux', home: '/home/testuser', uid: 1000 },
    )).toThrow(IsolationError);

    // Presence script inside vaultHome must be refused
    expect(() => assertMachineIsolation(
      { ...good, presenceScript: path.join(good.vaultHome, 'qa-presence.json') },
      [runDir, rtDir],
      { platform: 'darwin', home: '/Users/testuser', uid: 501 },
    )).toThrow(IsolationError);

    const scriptPath = writePresenceScript(good.presenceScript, runId, ['approve']);
    expect(readPresenceScript(scriptPath)).toEqual(['approve']);
  });
});

describe('SKILL.md command extraction and MCP host schema validation (IS-14)', () => {
  test('extracts ferryx-cli commands from real SKILL.md and expands probes cleanly', () => {
    const { text } = readSkillMarkdown(REPO_ROOT);
    const extracted = extractSkillCliCommands(text);
    expect(extracted.length).toBeGreaterThanOrEqual(30);

    const rawList = extracted.map((e) => e.raw);
    expect(rawList.some((r) => r.includes('ferryx-cli all browser list'))).toBe(true);
    expect(rawList.some((r) => r.includes('ferryx-cli browser sync status'))).toBe(true);
    expect(rawList.some((r) => r.includes('ferryx-cli vault list'))).toBe(true);
    expect(rawList.some((r) => r.includes('ferryx-cli mcp status'))).toBe(true);
    expect(rawList.some((r) => r.includes('ferryx-cli browser mcp'))).toBe(true);

    for (const cmd of extracted) {
      const probes = expandSkillCommandToProbes(cmd.tokens);
      expect(probes.length).toBeGreaterThan(0);
      for (const argv of probes) {
        expect(argv.length).toBeGreaterThan(0);
        // No unresolved `<placeholder>` tokens should remain
        expect(argv.some((t) => /^<[^>]+>$/.test(t))).toBe(false);
      }
    }

    expect(isUnknownCommandOutput({ stdout: '', stderr: 'Ferryx CLI is running in headless mode.' })).toBe(true);
    expect(isUnknownCommandOutput({ stdout: '', stderr: 'error: unknown option --wat' })).toBe(true);
    expect(isUnknownCommandOutput({ stdout: '', stderr: 'BROWSER_CONTROLLER_PAIRING_REQUIRED: pair first' })).toBe(false);
  });

  test('validates MCP tool schemas require optional string host and browser_list host=all', () => {
    const validTools = [
      {
        name: 'browser_list',
        inputSchema: {
          type: 'object',
          properties: {
            host: { type: 'string', description: 'Optional host id or "all" to list every online machine' },
          },
          required: [],
        },
      },
      {
        name: 'browser_snapshot',
        inputSchema: {
          type: 'object',
          properties: {
            tab_id: { type: 'string' },
            host: { type: 'string', description: 'Optional paired host id' },
          },
          required: ['tab_id'],
        },
      },
    ];
    expect(validateBrowserMcpToolsSchema(validTools).ok).toBe(true);

    // Reject missing host property
    const missingHost = [{ name: 'browser_list', inputSchema: { type: 'object', properties: {}, required: [] } }];
    expect(validateBrowserMcpToolsSchema(missingHost).ok).toBe(false);

    // Reject required host property
    const requiredHost = [{
      name: 'browser_list',
      inputSchema: {
        type: 'object',
        properties: { host: { type: 'string', description: 'host or all' } },
        required: ['host'],
      },
    }];
    expect(validateBrowserMcpToolsSchema(requiredHost).ok).toBe(false);
  });
});

describe('redaction, zero-plaintext SQLite audit, and JSON verdict schema', () => {
  test('redacts sensitive fields, inline URLs, recovery secrets, cookies, and multi-encoded needles', () => {
    const secret = 'bve-top-secret-998877';
    const encodings = needleEncodings(secret);
    expect(encodings.length).toBeGreaterThanOrEqual(4);
    expect(countSensitiveMatches(`leaked ${Buffer.from(secret).toString('base64')}`, [secret])).toBeGreaterThan(0);

    const redacted = redactText(
      `Bearer tok1234567890 FXS1-ABCDE-12345-FGHIJ http://127.0.0.1:18761/form?k=1 ${secret}`,
      [secret],
    );
    expect(redacted).not.toContain('tok1234567890');
    expect(redacted).not.toContain('FXS1-');
    expect(redacted).not.toContain('http://127.0.0.1');
    expect(redacted).not.toContain(secret);

    const obj = redactValue({
      ok: true,
      secret: 'raw-secret',
      cookie: 'fx_session=abc',
      url: 'https://private.example/secret',
      title: 'My Private Banking Tab',
      safeCount: 3,
    });
    expect(obj.secret).toBe('[REDACTED]');
    expect(obj.cookie).toBe('[REDACTED]');
    expect(obj.url).toBe('[REDACTED]');
    expect(obj.title).toBe('[REDACTED]');
    expect(obj.safeCount).toBe(3);
  });

  test('SQLite zero-plaintext audit passes opaque ciphertext and catches leaked plaintext or base64', () => {
    const dbPath = path.join(tempRoot, 'audit-test.sqlite3');
    const db = new Database(dbPath);
    db.run('CREATE TABLE sync_records (user_id TEXT, collection TEXT, record_id TEXT, version INTEGER, seq INTEGER, ciphertext BLOB)');
    db.run(
      'INSERT INTO sync_records VALUES (?, ?, ?, ?, ?, ?)',
      ['usr_1', 'vault', 'hmac_blind_id_0123456789abcdef', 1, 1, Buffer.from([0xde, 0xad, 0xbe, 0xef, 0x01, 0x02])],
    );
    db.close();

    const secret = 'bve-vault-secret-canary-42';
    const title = 'Production AWS Key';
    const cleanAudit = auditAccountSqliteZeroPlaintext(dbPath, [secret, title]);
    expect(cleanAudit.ok).toBe(true);
    expect(cleanAudit.syncRecordCount).toBe(1);
    expect(cleanAudit.collections).toEqual(['vault']);
    expect(cleanAudit.plaintextLeakDetected).toBe(false);

    // Inject base64-encoded secret into ciphertext column -> auditor MUST catch it!
    const dbDirty = new Database(dbPath);
    dbDirty.run(
      'INSERT INTO sync_records VALUES (?, ?, ?, ?, ?, ?)',
      ['usr_1', 'sharedTabs', 'tab-1', 1, 2, Buffer.from(Buffer.from(secret).toString('base64'), 'utf8')],
    );
    dbDirty.close();

    const dirtyAudit = auditAccountSqliteZeroPlaintext(dbPath, [secret, title]);
    expect(dirtyAudit.ok).toBe(false);
    expect(dirtyAudit.plaintextLeakDetected).toBe(true);
    expect(dirtyAudit.sqlMatchCount).toBeGreaterThan(0);
  });

  test('verdict report requires every IS row + all 6 IS-15 subchecks PASS and zero leaks', () => {
    const makeAllPassingChecks = () => ALL_IS_IDS.map((id) => buildCheckResult({
      id,
      title: id,
      status: 'PASS',
      durationMs: 12,
      assertions: [{ id: `${id}.ok`, ok: true, observed: 'verified' }],
      subchecks: id === 'IS-15'
        ? Object.fromEntries(IS15_SUBCHECKS.map((sub) => [
          sub,
          { status: 'PASS', durationMs: 5, failureReason: null, assertions: [{ id: `${sub}.ok`, ok: true, observed: 'ok' }] },
        ]))
        : null,
    }));

    const passReport = buildVerdictReport({
      runId: '20261226t134500z',
      startedAt: '2026-12-26T13:45:00.000Z',
      durationMs: 250,
      selectedScenarios: ALL_IS_IDS,
      engineMode: 'chromium',
      host: { platform: 'darwin', arch: 'arm64' },
      binaries: { cli: 'ferryx-cli' },
      checks: makeAllPassingChecks(),
      dynamicNeedles: ['never-seen-secret'],
    });
    expect(passReport.schema).toBe(VERDICT_SCHEMA);
    expect(passReport.overall).toBe('PASS');
    expect(passReport.leakScan.clean).toBe(true);
    expect(validateVerdictReport(passReport)).toEqual([]);

    // SKIPPED_NO_ENGINE downgrades overall to FAIL (never fakes PASS)
    const skippedChecks = makeAllPassingChecks();
    skippedChecks[0] = buildCheckResult({
      id: 'IS-1',
      title: 'IS-1',
      status: 'SKIPPED_NO_ENGINE',
      durationMs: 5,
      failureReason: 'no engine',
    });
    const skippedReport = buildVerdictReport({
      runId: '20261226t134500z',
      startedAt: '2026-12-26T13:45:00.000Z',
      durationMs: 100,
      selectedScenarios: ALL_IS_IDS,
      engineMode: 'skipped',
      host: { platform: 'linux', arch: 'x64' },
      binaries: { cli: 'ferryx-cli' },
      checks: skippedChecks,
    });
    expect(skippedReport.overall).toBe('FAIL');
    expect(skippedReport.summary.skippedNoEngine).toBe(1);

    // Failing IS-15 subcheck downgrades overall to FAIL
    const badSubChecks = makeAllPassingChecks();
    badSubChecks[badSubChecks.length - 1].subchecks['signed-out'].status = 'FAIL';
    const badSubReport = buildVerdictReport({
      runId: '20261226t134500z',
      startedAt: '2026-12-26T13:45:00.000Z',
      durationMs: 100,
      selectedScenarios: ALL_IS_IDS,
      engineMode: 'chromium',
      host: { platform: 'darwin', arch: 'arm64' },
      binaries: { cli: 'ferryx-cli' },
      checks: badSubChecks,
    });
    expect(badSubReport.overall).toBe('FAIL');
  });
});
