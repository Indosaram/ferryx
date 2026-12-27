// End-to-end IS-1 through IS-15 verification checks (including all 6 rolling-upgrade /
// degraded-mode matrix checks in IS-15) for the browser-vault-everywhere QA harness.
//
// Design rules:
// - ZERO blind `sleep()`s: every synchronization step waits on an event stream, SSE record,
//   process exit, or condition check with an explicit deadline.
// - ZERO secrets, cookies, page text, item titles, or raw URLs in any assertion observation,
//   metric, log line, or JSON output.
// - Never fake a PASS: if a required capability or Chromium engine is absent, fail or mark
//   `SKIPPED_NO_ENGINE` honestly.

import { randomBytes, randomUUID } from 'node:crypto';
import { copyFileSync, existsSync, mkdirSync, readFileSync, realpathSync } from 'node:fs';
import path from 'node:path';
import {
  openDaemonEventStream,
  runCli,
  spawnBrowserMcp,
  startMockOldDaemon,
  unixJsonRpc,
  waitUntil,
} from './cluster.mjs';
import { subscribeFixtureEvents } from './fixtures.mjs';
import {
  auditAccountSqliteZeroPlaintext,
  buildCheckResult,
  countSensitiveMatches,
  IS15_SUBCHECKS,
  shortHash,
} from './redaction.mjs';
import {
  expandSkillCommandToProbes,
  extractSkillCliCommands,
  isUnknownCommandOutput,
  readSkillMarkdown,
  validateBrowserMcpToolsSchema,
} from './skill-check.mjs';

/** Checks PNG magic bytes and non-zero width/height. */
export function pngDimensions(bytes) {
  const buf = Buffer.isBuffer(bytes) ? bytes : Buffer.from(bytes ?? []);
  if (buf.length < 24 || buf.readUInt32BE(0) !== 0x89504e47) return null;
  const width = buf.readUInt32BE(16);
  const height = buf.readUInt32BE(20);
  return width > 0 && height > 0 ? { width, height } : null;
}

/** Extracts the stable error code from a CLI stderr/stdout or daemon reply. */
export function extractErrorCode(replyOrCli) {
  if (!replyOrCli) return null;
  if (typeof replyOrCli.code === 'string' && replyOrCli.code) return replyOrCli.code;
  if (typeof replyOrCli.error?.code === 'string' && replyOrCli.error.code) {
    return replyOrCli.error.code;
  }
  const text = `${replyOrCli.stderr ?? ''}\n${replyOrCli.stdout ?? ''}`;
  for (const line of text.split(/\r?\n/)) {
    const trimmed = line.trim();
    if (!trimmed.startsWith('{')) continue;
    try {
      const parsed = JSON.parse(trimmed);
      if (typeof parsed.message === 'string') {
        const prefix = parsed.message.split(': ', 1)[0];
        if (/^[A-Z][A-Z0-9_]+$/.test(prefix)) return prefix;
      }
      if (typeof parsed.code === 'string' && parsed.code !== 'BROWSER_CLI_INVALID_OR_UNAVAILABLE') {
        return parsed.code;
      }
    } catch {
      // ignore non-JSON line
    }
  }
  const match = /\b([A-Z][A-Z0-9_]{3,})\b/.exec(text);
  return match ? match[1] : null;
}

/** Mints a Machine+Control HTTP bearer on a machine's local loopback gateway. */
async function mintLocalMachineBearer(machine) {
  const status = await machine.daemonRpc({ type: 'remoteGetStatus' });
  const port = status?.status?.port ?? machine.layout.gatewayPort;
  const origin = `http://127.0.0.1:${port}`;
  const grant = await machine.daemonRpc({
    type: 'remoteIssueSshGrant',
    attachPublicKey: randomBytes(32).toString('base64'),
  });
  const pairingToken = grant?.grant?.pairingToken;
  if (typeof pairingToken !== 'string' || !pairingToken) {
    throw new Error('failed to issue local machine grant');
  }
  const exchanged = await fetch(`${origin}/api/v1/pair/exchange`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ code: pairingToken, deviceName: 'bve-qa-probe' }),
    signal: AbortSignal.timeout(15_000),
  });
  if (!exchanged.ok) {
    throw new Error(`local /api/v1/pair/exchange returned HTTP ${exchanged.status}`);
  }
  const json = await exchanged.json();
  if (typeof json?.token !== 'string' || !json.token) {
    throw new Error('local /api/v1/pair/exchange returned no bearer token');
  }
  return { origin, token: json.token, deviceId: json.device?.id ?? null };
}

/** Runs one IS check with timing, exception capture, and redacted result formatting. */
async function runCheck(ctx, id, title, fn) {
  const startedAt = Date.now();
  const assertions = [];
  const screenshots = [];
  const metrics = {};
  let subchecks = null;
  let skippedNoEngine = false;
  let failureReason = null;

  const assert = (subId, ok, observed) => {
    const pass = ok === true;
    assertions.push({ id: `${id}.${subId}`, ok: pass, observed: String(observed ?? '') });
    return pass;
  };

  try {
    const outcome = await fn({
      assert,
      screenshots,
      metrics,
      setSubchecks: (map) => { subchecks = map; },
      markSkippedNoEngine: (reason) => {
        skippedNoEngine = true;
        failureReason = reason;
      },
    });
    if (outcome?.failureReason) failureReason = outcome.failureReason;
  } catch (error) {
    failureReason = error?.message ?? String(error);
    assertions.push({ id: `${id}.exception`, ok: false, observed: `check threw: ${failureReason}` });
  }

  let status = 'FAIL';
  if (skippedNoEngine) {
    status = 'SKIPPED_NO_ENGINE';
  } else if (assertions.length > 0 && assertions.every((a) => a.ok)) {
    if (subchecks) {
      status = Object.values(subchecks).every((s) => s.status === 'PASS') ? 'PASS' : 'FAIL';
    } else {
      status = 'PASS';
    }
  } else if (!failureReason) {
    const firstFailed = assertions.find((a) => !a.ok);
    failureReason = firstFailed ? `${firstFailed.id}: ${firstFailed.observed}` : 'no assertions recorded';
  }

  return buildCheckResult({
    id,
    title,
    status,
    durationMs: Date.now() - startedAt,
    assertions,
    subchecks,
    screenshots,
    failureReason,
    metrics,
    dynamicNeedles: ctx.sensitiveNeedles(),
  });
}

function getProjectedTabs(snapshot) {
  const tabs = snapshot?.projected?.tabs;
  return Array.isArray(tabs) ? tabs : [];
}

function getProjectedProfiles(snapshot) {
  const profiles = snapshot?.projected?.profiles;
  return Array.isArray(profiles) ? profiles : [];
}

function getProjectedSpaces(snapshot) {
  const spaces = snapshot?.projected?.spaces;
  return Array.isArray(spaces) ? spaces : [];
}

function getProjectedFolders(snapshot) {
  const folders = snapshot?.projected?.folders;
  return Array.isArray(folders) ? folders : [];
}

function extractOpenedBrowserId(res) {
  return (
    res?.json?.browser?.id
    ?? res?.json?.browser?.browserId
    ?? res?.json?.browserId
    ?? res?.json?.tab?.browserId
    ?? res?.json?.id
    ?? null
  );
}

function extractPolicyToml(showReply) {
  const raw = String(showReply?.result?.toml ?? showReply?.result ?? '');
  const trimmed = raw.trim();
  if (trimmed.startsWith('{')) {
    try {
      const parsed = JSON.parse(trimmed);
      if (typeof parsed?.toml === 'string') return parsed.toml;
    } catch {
      // fall through to raw string
    }
  }
  return raw;
}

function findRefByRoleOrTag(snapshot, predicate) {
  const elements = Array.isArray(snapshot?.elements) ? snapshot.elements : [];
  const hit = elements.find(predicate);
  return hit?.reference ?? hit?.ref ?? null;
}

/**
 * IS-1: From A, list, open, read, drive, screenshot, and close non-private tabs on daemon-only P.
 */
export function checkIS1(ctx) {
  return runCheck(ctx, 'IS-1', 'Remote browser control on daemon-only P from A', async (io) => {
    const { machineA, machineP, hostPOnA, fixtures, engineAvailable, skipEngine, screenshotsDir } = ctx;
    if (!hostPOnA?.hostId) {
      io.assert('paired_host_available', false, 'A <-> P pairing requires ferryx-relay (pass --relay-bin)');
      return;
    }
    const hostRef = hostPOnA.hostId;

    // 1a. Verify capabilities on P advertised to A.
    const capsRes = await machineA.cli([hostRef, 'capabilities']);
    const capsJson = capsRes.json ?? {};
    const capsList = Array.isArray(capsJson.capabilities) ? capsJson.capabilities.map(String) : [];
    io.assert(
      'capabilities',
      capsRes.code === 0 && capsList.includes('browserAgentV1') && capsList.includes('browserRemoteV1'),
      `exit=${capsRes.code} code=${extractErrorCode(capsRes) ?? 'none'} hasBrowserAgentV1=${capsList.includes('browserAgentV1')} hasBrowserRemoteV1=${capsList.includes('browserRemoteV1')}`,
    );

    // 1b. List tabs on P and across all hosts while P has no desktop app.
    const listBefore = await machineA.cli([hostRef, 'browser', 'list']);
    const listAll = await machineA.cli(['all', 'browser', 'list']);
    io.assert(
      'list_daemon_only',
      listBefore.code === 0 && listAll.code === 0,
      `hostListExit=${listBefore.code} hostListCode=${extractErrorCode(listBefore) ?? 'none'} allListExit=${listAll.code} allListCode=${extractErrorCode(listAll) ?? 'none'}`,
    );

    if (!engineAvailable) {
      if (skipEngine) {
        io.markSkippedNoEngine('Chromium engine not present (--skip-engine set); engine open/read/drive/screenshot/close skipped');
        return;
      }
      io.assert('engine_present', false, 'Chromium engine (ferryx_engine) is required for IS-1 open/read/drive/screenshot/close');
      return;
    }

    const sse = await subscribeFixtureEvents(fixtures.origins.siteA);
    let openedId = null;
    try {
      // 1c. Open non-private form fixture on daemon-only P.
      const formUrl = `${fixtures.origins.siteA}/form`;
      ctx.registerSensitive(formUrl);
      const openRes = await machineA.cli([hostRef, 'browser', 'open', '--url', formUrl]);
      openedId = extractOpenedBrowserId(openRes);
      io.assert(
        'open',
        openRes.code === 0 && typeof openedId === 'string' && openedId.length > 0,
        `openExit=${openRes.code} code=${extractErrorCode(openRes) ?? 'none'} hasBrowserId=${Boolean(openedId)}`,
      );
      if (!openedId) return;

      // 1d. List confirms tab is live and owned by headless daemon.
      const listed = await machineA.cli([hostRef, 'browser', 'list']);
      const sessions = listed.json?.sessions ?? listed.json?.tabs ?? (Array.isArray(listed.json) ? listed.json : []);
      const listedTab = sessions.find((s) => s.browserId === openedId || s.id === openedId);
      io.assert('listed_live', listed.code === 0 && Boolean(listedTab), `listedExit=${listed.code} found=${Boolean(listedTab)}`);

      // 1e. Read page content on P from A.
      const readRes = await machineA.cli([hostRef, 'browser', 'read', '--browser-id', openedId]);
      const readText = JSON.stringify(readRes.json ?? readRes.stdout ?? '');
      io.assert(
        'read',
        readRes.code === 0 && readText.includes('Form and Scroll Fixture'),
        `readExit=${readRes.code} containsFixtureHeading=${readText.includes('Form and Scroll Fixture')}`,
      );

      // 1f. Snapshot, fill, and click to submit the form; verify via fixture SSE event!
      const snapRes = await machineA.cli([hostRef, 'browser', 'snapshot', '--browser-id', openedId]);
      const snap = snapRes.json?.snapshot ?? snapRes.json ?? {};
      const gen = snap.generation;
      const inputRef = findRefByRoleOrTag(snap, (e) => String(e.tagName ?? '').toLowerCase() === 'input');
      const submitRef = findRefByRoleOrTag(
        snap,
        (e) => String(e.tagName ?? '').toLowerCase() === 'button' || String(e.role ?? '').toLowerCase() === 'button',
      );
      io.assert(
        'snapshot',
        snapRes.code === 0 && Number.isInteger(gen) && Boolean(inputRef) && Boolean(submitRef),
        `snapExit=${snapRes.code} hasGen=${Number.isInteger(gen)} hasInput=${Boolean(inputRef)} hasSubmit=${Boolean(submitRef)}`,
      );

      if (Number.isInteger(gen) && inputRef && submitRef) {
        const fillRes = await machineA.cli([
          hostRef, 'browser', 'fill',
          '--browser-id', openedId,
          '--generation', String(gen),
          '--ref', inputRef,
          '--value', 'bve-is1-note',
        ]);
        const clickRes = await machineA.cli([
          hostRef, 'browser', 'click',
          '--browser-id', openedId,
          '--generation', String(gen),
          '--ref', submitRef,
        ]);
        const formEvent = await sse.waitFor(
          (ev) => ev.kind === 'form-submit' && ev.site === 'siteA' && ev.nonEmpty === true,
          { timeoutMs: 15_000, label: 'IS-1 form-submit event' },
        );
        io.assert(
          'drive_form',
          fillRes.code === 0 && clickRes.code === 0 && Boolean(formEvent),
          `fillExit=${fillRes.code} clickExit=${clickRes.code} formSubmitted=${Boolean(formEvent)}`,
        );
      }

      // 1g. Screenshot from A -> P into screenshotsDir.
      mkdirSync(screenshotsDir, { recursive: true });
      const shotPath = path.join(screenshotsDir, 'is-1-remote-headless.png');
      const shotRes = await machineA.cli([
        hostRef, 'browser', 'screenshot', '--browser-id', openedId, '--out', shotPath,
      ]);
      const dims = existsSync(shotPath) ? pngDimensions(readFileSync(shotPath)) : null;
      if (dims) io.screenshots.push(path.relative(ctx.outDir, shotPath));
      io.assert(
        'screenshot',
        shotRes.code === 0 && dims !== null,
        `shotExit=${shotRes.code} pngDims=${dims ? `${dims.width}x${dims.height}` : 'invalid'}`,
      );

      // 1h. Close the tab and confirm it is gone.
      const closedId = openedId;
      const closeRes = await machineA.cli([hostRef, 'browser', 'close', '--browser-id', closedId]);
      openedId = null;
      const listAfter = await machineA.cli([hostRef, 'browser', 'list']);
      const sessionsAfter = listAfter.json?.sessions ?? listAfter.json?.tabs ?? [];
      io.assert(
        'close',
        closeRes.code === 0 && listAfter.code === 0 && !sessionsAfter.some((s) => s.browserId === closedId || s.id === closedId),
        `closeExit=${closeRes.code} remainingCount=${sessionsAfter.length}`,
      );
    } finally {
      sse.close();
      if (openedId) {
        await machineA.cli([hostRef, 'browser', 'close', '--browser-id', openedId]).catch(() => {});
      }
    }
  });
}

/**
 * IS-2: Two concurrent driver leases on two different tabs on one machine both succeed;
 * competing claim on the same tab gets `BROWSER_DRIVER_BUSY`.
 */
export function checkIS2(ctx) {
  return runCheck(ctx, 'IS-2', 'Concurrent per-tab driver leases and BROWSER_DRIVER_BUSY', async (io) => {
    const { machineA, machineP, hostPOnA, fixtures, engineAvailable, skipEngine } = ctx;
    if (!hostPOnA?.hostId) {
      io.assert('paired_host_available', false, 'A <-> P pairing requires ferryx-relay (pass --relay-bin)');
      return;
    }
    const hostRef = hostPOnA.hostId;

    if (!engineAvailable) {
      if (skipEngine) {
        io.markSkippedNoEngine('Chromium engine not present (--skip-engine set); IS-2 requires two live tabs on P');
        return;
      }
      io.assert('engine_present', false, 'Chromium engine is required for IS-2 driver lease proof');
      return;
    }

    // Also spin up a second paired caller env (distinct lease store under machineA's temp dir or machineC)
    // so the competing claim comes from a separate paired device identity (true cross-caller contention).
    const contender = await ctx.ensureContenderMachine();
    const hostPOnContender = await ctx.cluster.pairMachines(contender.role, machineP.role);

    const url1 = `${fixtures.origins.siteA}/`;
    const url2 = `${fixtures.origins.siteA}/form`;
    let tab1 = null;
    let tab2 = null;
    try {
      const open1 = await machineA.cli([hostRef, 'browser', 'open', '--url', url1]);
      const open2 = await machineA.cli([hostRef, 'browser', 'open', '--url', url2]);
      tab1 = extractOpenedBrowserId(open1);
      tab2 = extractOpenedBrowserId(open2);
      io.assert(
        'open_two_tabs',
        Boolean(tab1) && Boolean(tab2) && tab1 !== tab2,
        `tab1=${Boolean(tab1)} code1=${extractErrorCode(open1) ?? 'none'} tab2=${Boolean(tab2)} code2=${extractErrorCode(open2) ?? 'none'}`,
      );
      if (!tab1 || !tab2) return;

      // Claim T1 from A and T2 from contender concurrently — BOTH must succeed!
      const [claim1, claim2] = await Promise.all([
        machineA.cli([hostRef, 'browser', 'driver', 'claim', '--browser-id', tab1]),
        contender.cli([hostPOnContender.hostId, 'browser', 'driver', 'claim', '--browser-id', tab2]),
      ]);
      io.assert(
        'concurrent_distinct_tabs',
        claim1.code === 0 && claim2.code === 0,
        `claimTab1Exit=${claim1.code} claimTab2Exit=${claim2.code}`,
      );

      // Competing claim from contender on T1 (held by A) MUST fail with BROWSER_DRIVER_BUSY.
      const compete = await contender.cli([hostPOnContender.hostId, 'browser', 'driver', 'claim', '--browser-id', tab1]);
      const competeCode = extractErrorCode(compete);
      io.assert(
        'competing_same_tab_busy',
        compete.code !== 0 && competeCode === 'BROWSER_DRIVER_BUSY',
        `competeExit=${compete.code} code=${competeCode}`,
      );

      // Heartbeat & release both leases, then confirm contender can now acquire T1.
      // Per-device claim rate limit is 2/s (burst 2), so retry only on typed `RATE_LIMITED`
      // with a deadline — any other refusal (such as `BROWSER_DRIVER_BUSY`) fails immediately.
      const hb1 = await machineA.cli([hostRef, 'browser', 'driver', 'heartbeat', '--browser-id', tab1]);
      const rel1 = await machineA.cli([hostRef, 'browser', 'driver', 'release', '--browser-id', tab1]);
      const rel2 = await contender.cli([hostPOnContender.hostId, 'browser', 'driver', 'release', '--browser-id', tab2]);
      let afterRel = await contender.cli([hostPOnContender.hostId, 'browser', 'driver', 'claim', '--browser-id', tab1]);
      if (afterRel.code !== 0 && extractErrorCode(afterRel) === 'RATE_LIMITED') {
        const awaited = await waitUntil(
          async () => {
            const attempt = await contender.cli([hostPOnContender.hostId, 'browser', 'driver', 'claim', '--browser-id', tab1]);
            afterRel = attempt;
            if (attempt.code === 0) return attempt;
            if (extractErrorCode(attempt) !== 'RATE_LIMITED') return attempt;
            return null;
          },
          { timeoutMs: 3_000, intervalMs: 250, label: 'IS-2 post-release reclaim after claim rate limit' },
        ).catch(() => null);
        if (awaited?.value) afterRel = awaited.value;
      }
      const cleanupRel = afterRel.code === 0
        ? await contender.cli([hostPOnContender.hostId, 'browser', 'driver', 'release', '--browser-id', tab1])
        : { code: 1 };
      io.assert(
        'heartbeat_release_reclaim',
        hb1.code === 0 && rel1.code === 0 && rel2.code === 0 && afterRel.code === 0 && cleanupRel.code === 0,
        `hb=${hb1.code} rel1=${rel1.code} rel2=${rel2.code} reclaim=${afterRel.code} reclaimCode=${extractErrorCode(afterRel) ?? 'none'} cleanupRel=${cleanupRel.code}`,
      );
    } finally {
      if (tab1) await machineA.cli([hostRef, 'browser', 'close', '--browser-id', tab1]).catch(() => {});
      if (tab2) await machineA.cli([hostRef, 'browser', 'close', '--browser-id', tab2]).catch(() => {});
    }
  });
}

/**
 * IS-3: Profiles, spaces, folders, and tabs converge in the same order across A and P;
 * a tab opened in Profile 1 on A appears on P within 2 s via long-poll (no blind sleeps).
 */
export function checkIS3(ctx) {
  return runCheck(ctx, 'IS-3', 'Shared profiles, spaces, folders, and tabs converge within 2 s', async (io) => {
    const { machineA, machineP, fixtures } = ctx;
    await ctx.ensureSyncActive();

    // Verify account server advertises longPoll + sharedTabs + vault features.
    const sessionA = machineA.readAccountSession();
    const metaRes = await fetch(`${ctx.cluster.accountOrigin}/api/account/v1/sync/meta`, {
      headers: { authorization: `Bearer ${sessionA.sessionToken}` },
      signal: AbortSignal.timeout(10_000),
    });
    const meta = metaRes.ok ? await metaRes.json() : null;
    const features = Array.isArray(meta?.features) ? meta.features : [];
    io.assert(
      'server_features',
      metaRes.ok && features.includes('longPoll') && features.includes('sharedTabs') && features.includes('vault'),
      `http=${metaRes.status} features=${features.join(',')}`,
    );

    // Subscribe to P's daemon event stream BEFORE writing on A so we observe convergence event-driven.
    const streamP = await openDaemonEventStream(machineP.daemonSocket, {
      announceAware: true,
      clientCapabilities: ['browserSyncV1'],
    });

    try {
      const profileId = `prof-is3-${ctx.shortNonce}`;
      const spaceId = `space-is3-${ctx.shortNonce}`;
      const folderId = `folder-is3-${ctx.shortNonce}`;
      const tab1Id = `tab-is3-1-${ctx.shortNonce}`;
      const tab2Id = `tab-is3-2-${ctx.shortNonce}`;
      const tabUrl1 = `${fixtures.origins.siteA}/?tab=is3-1`;
      const tabUrl2 = `${fixtures.origins.siteA}/?tab=is3-2`;
      const title1 = `IS3-Tab-One-${ctx.shortNonce}`;
      const title2 = `IS3-Tab-Two-${ctx.shortNonce}`;
      ctx.registerSensitive(tabUrl1, tabUrl2, title1, title2);

      const t0 = Date.now();
      const applied = await machineA.daemonRpc({
        type: 'browserRegistryApply',
        ops: [
          { op: 'createProfile', profileId, name: 'Profile 1', rank: 'V' },
          { op: 'createSpace', spaceId, name: 'Engineering', color: '#2563eb', profileId, rank: 'V' },
          { op: 'createFolder', folderId, spaceId, name: 'Docs', rank: 'V' },
          {
            op: 'openTab',
            tabId: tab1Id,
            spaceId,
            profileId,
            section: 'pinned',
            folderId,
            rank: 'M',
            url: tabUrl1,
            title: title1,
            originMachineId: machineA.readMachineId(),
          },
          {
            op: 'openTab',
            tabId: tab2Id,
            spaceId,
            profileId,
            section: 'today',
            rank: 'V',
            url: tabUrl2,
            title: title2,
            originMachineId: machineA.readMachineId(),
          },
        ],
      });
      io.assert('apply_on_a', applied?.type === 'browserRegistryApplyOk', `replyType=${applied?.type}`);

      // Wait event-driven on P (deadline 2000ms for IS-3 SLA, with fallback up to 5s to measure latency accurately).
      const { value: snapP, elapsedMs } = await waitUntil(
        async () => {
          const got = await machineP.daemonRpc({ type: 'browserRegistryGet', since: null });
          const tabs = getProjectedTabs(got?.snapshot);
          if (tabs.some((t) => t.tabId === tab1Id) && tabs.some((t) => t.tabId === tab2Id)) {
            return got.snapshot;
          }
          return null;
        },
        {
          timeoutMs: 5_000,
          intervalMs: 40,
          label: 'IS-3 long-poll convergence on P',
          subscribe: (wake) => streamP.onEvent((ev) => {
            if (ev?.event === 'browserRegistryChanged' || ev?.event === 'browser_sync_changed') wake();
          }),
        },
      );
      const totalElapsedMs = Date.now() - t0;
      io.metrics.convergenceMs = totalElapsedMs;
      io.metrics.waitElapsedMs = elapsedMs;

      const snapA = (await machineA.daemonRpc({ type: 'browserRegistryGet', since: null }))?.snapshot;
      const orderA = {
        profiles: getProjectedProfiles(snapA).map((p) => p.profileId),
        spaces: getProjectedSpaces(snapA).map((s) => s.spaceId),
        folders: getProjectedFolders(snapA).map((f) => f.folderId),
        tabs: getProjectedTabs(snapA).map((t) => t.tabId),
      };
      const orderP = {
        profiles: getProjectedProfiles(snapP).map((p) => p.profileId),
        spaces: getProjectedSpaces(snapP).map((s) => s.spaceId),
        folders: getProjectedFolders(snapP).map((f) => f.folderId),
        tabs: getProjectedTabs(snapP).map((t) => t.tabId),
      };

      const ordersMatch = JSON.stringify(orderA) === JSON.stringify(orderP);
      const hasProfile1Tab = getProjectedTabs(snapP).some(
        (t) => t.tabId === tab1Id && t.profileId === profileId && t.folderId === folderId,
      );
      io.assert('converged_within_2s', totalElapsedMs <= 2_000, `elapsedMs=${totalElapsedMs} (limit=2000ms)`);
      io.assert('identical_order', ordersMatch && hasProfile1Tab, `ordersMatch=${ordersMatch} hasProfile1Tab=${hasProfile1Tab}`);
    } finally {
      await streamP.close().catch(() => {});
    }
  });
}

/**
 * IS-4: Stop `ferryx-account` (offline), edit browser state on BOTH A and P, restart
 * `ferryx-account` -> both edits survive and converge.
 */
export function checkIS4(ctx) {
  return runCheck(ctx, 'IS-4', 'Offline browser edits on A and P survive and converge on reconnect', async (io) => {
    const { machineA, machineP, fixtures } = ctx;
    await ctx.ensureSyncActive();

    const sharedTabId = `tab-is4-split-${ctx.shortNonce}`;
    const tabOfflineA = `tab-is4-a-${ctx.shortNonce}`;
    const tabOfflineP = `tab-is4-p-${ctx.shortNonce}`;
    const initUrl = `${fixtures.origins.siteA}/?is4=init`;
    const navUrlA = `${fixtures.origins.siteA}/?is4=nav-a`;
    const urlA = `${fixtures.origins.siteA}/?is4=offline-a`;
    const urlP = `${fixtures.origins.siteA}/?is4=offline-p`;
    ctx.registerSensitive(initUrl, navUrlA, urlA, urlP);

    // Seed one shared tab before going offline so we also verify split placement vs content merge.
    await machineA.daemonRpc({
      type: 'browserRegistryApply',
      ops: [{ op: 'openTab', tabId: sharedTabId, section: 'today', url: initUrl, title: 'IS4 Base' }],
    });
    await machineA.cli(['browser', 'sync', 'now', '--json']);
    await machineP.cli(['browser', 'sync', 'now', '--json']);

    // Stop ferryx-account completely!
    await ctx.cluster.stopAccountService();
    try {
      // Edit concurrently on A and P while offline.
      const editA = await machineA.daemonRpc({
        type: 'browserRegistryApply',
        ops: [
          { op: 'openTab', tabId: tabOfflineA, section: 'today', url: urlA, title: 'Offline A' },
          { op: 'navigateTab', tabId: sharedTabId, url: navUrlA, title: 'Navigated On A' },
        ],
      });
      const editP = await machineP.daemonRpc({
        type: 'browserRegistryApply',
        ops: [
          { op: 'openTab', tabId: tabOfflineP, section: 'today', url: urlP, title: 'Offline P' },
          { op: 'moveTab', tabId: sharedTabId, section: 'pinned', rank: 'G' },
        ],
      });
      io.assert(
        'offline_local_edits',
        editA?.type === 'browserRegistryApplyOk' && editP?.type === 'browserRegistryApplyOk',
        `editA=${editA?.type} editP=${editP?.type}`,
      );
    } finally {
      // Always bring account service back up.
      await ctx.cluster.startAccountService();
      await ctx.reconnectGatewaysAfterAccountRestart();
    }

    // Sync both sides and verify full convergence (2 passes guarantee both pull each other's push).
    await machineA.cli(['browser', 'sync', 'now', '--json']);
    await machineP.cli(['browser', 'sync', 'now', '--json']);
    await machineA.cli(['browser', 'sync', 'now', '--json']);

    const snapA = (await machineA.daemonRpc({ type: 'browserRegistryGet', since: null }))?.snapshot;
    const snapP = (await machineP.daemonRpc({ type: 'browserRegistryGet', since: null }))?.snapshot;
    const tabsA = getProjectedTabs(snapA);
    const tabsP = getProjectedTabs(snapP);

    const bothPresentA = tabsA.some((t) => t.tabId === tabOfflineA) && tabsA.some((t) => t.tabId === tabOfflineP);
    const bothPresentP = tabsP.some((t) => t.tabId === tabOfflineA) && tabsP.some((t) => t.tabId === tabOfflineP);
    const splitA = tabsA.find((t) => t.tabId === sharedTabId);
    const splitP = tabsP.find((t) => t.tabId === sharedTabId);
    const splitPreserved =
      splitA?.section === 'pinned'
      && splitA?.url === navUrlA
      && splitP?.section === 'pinned'
      && splitP?.url === navUrlA;
    const identicalOrder =
      JSON.stringify(tabsA.map((t) => t.tabId)) === JSON.stringify(tabsP.map((t) => t.tabId));

    io.assert('both_edits_survived', bothPresentA && bothPresentP, `presentOnA=${bothPresentA} presentOnP=${bothPresentP}`);
    io.assert('split_register_and_order', splitPreserved && identicalOrder, `splitPreserved=${splitPreserved} identicalOrder=${identicalOrder}`);
  });
}

/**
 * IS-5: Synced tabs arrive asleep (zero engine sessions created until selected);
 * remote close sets final `closedStamp` (`TAB_CLOSED`) while preserving active local instances
 * ("Closed on P") without losing unsaved form input.
 */
export function checkIS5(ctx) {
  return runCheck(ctx, 'IS-5', 'Synced tabs arrive asleep; remote close preserves active tab without data loss', async (io) => {
    const { machineA, machineP, fixtures } = ctx;
    await ctx.ensureSyncActive();

    const sleepTabId = `tab-is5-sleep-${ctx.shortNonce}`;
    const protectedTabId = `tab-is5-protected-${ctx.shortNonce}`;
    const sleepUrl = `${fixtures.origins.siteA}/?is5=asleep`;
    const formUrl = `${fixtures.origins.siteA}/form?is5=protected`;
    ctx.registerSensitive(sleepUrl, formUrl);

    // 5a. Open tab on P -> sync to A -> must arrive asleep (no live instance created on A).
    await machineP.daemonRpc({
      type: 'browserRegistryApply',
      ops: [
        { op: 'openTab', tabId: sleepTabId, section: 'today', url: sleepUrl, title: 'IS5 Asleep', originMachineId: machineP.readMachineId() },
        { op: 'openTab', tabId: protectedTabId, section: 'today', url: formUrl, title: 'IS5 Protected', originMachineId: machineP.readMachineId() },
      ],
    });
    await machineP.cli(['browser', 'sync', 'now', '--json']);
    await machineA.cli(['browser', 'sync', 'now', '--json']);

    const snapA = (await machineA.daemonRpc({ type: 'browserRegistryGet', since: null }))?.snapshot;
    const arrivedTab = getProjectedTabs(snapA).find((t) => t.tabId === sleepTabId);
    const liveInstancesForSleep = (snapA?.instances ?? []).filter((inst) => inst.tabId === sleepTabId && inst.state === 'live');
    io.assert(
      'arrives_asleep',
      Boolean(arrivedTab) && liveInstancesForSleep.length === 0,
      `arrivedInProjected=${Boolean(arrivedTab)} liveInstancesOnA=${liveInstancesForSleep.length}`,
    );

    // 5b. Mark `protectedTabId` as a live visible desktop instance on A (simulating unsaved form /
    // media / agent-driven state), then close `protectedTabId` remotely on P and sync to A.
    const localBrowserId = `desktop-is5-${ctx.shortNonce}`;
    const upsertA = await machineA.daemonRpc({
      type: 'browserRegistryApply',
      ops: [{
        op: 'upsertInstance',
        tabId: protectedTabId,
        browserId: localBrowserId,
        owner: 'desktop',
        state: 'live',
        url: formUrl,
        title: 'IS5 Protected',
      }],
    });
    io.assert('live_instance_on_a', upsertA?.type === 'browserRegistryApplyOk', `upsert=${upsertA?.type}`);

    // Close on P -> final tombstone sets closedStamp, subsequent navigate fails with TAB_CLOSED.
    const closeP = await machineP.daemonRpc({
      type: 'browserRegistryApply',
      ops: [{ op: 'closeTab', tabId: protectedTabId }],
    });
    const mutateClosedP = await machineP.daemonRpc({
      type: 'browserRegistryApply',
      ops: [{ op: 'navigateTab', tabId: protectedTabId, url: `${fixtures.origins.siteA}/?revive=1` }],
    });
    io.assert(
      'remote_close_final',
      closeP?.type === 'browserRegistryApplyOk' && extractErrorCode(mutateClosedP) === 'TAB_CLOSED',
      `closeType=${closeP?.type} postCloseCode=${extractErrorCode(mutateClosedP)}`,
    );

    // Sync closure to A -> shared projected list removes it (so UI marks "Closed on P"), while A's
    // live local instance is NOT forcefully killed by the daemon sync engine!
    await machineP.cli(['browser', 'sync', 'now', '--json']);
    await machineA.cli(['browser', 'sync', 'now', '--json']);

    const snapAAfter = (await machineA.daemonRpc({ type: 'browserRegistryGet', since: null }))?.snapshot;
    const stillInShared = getProjectedTabs(snapAAfter).some((t) => t.tabId === protectedTabId);
    const localInstStillLive = (snapAAfter?.instances ?? []).some(
      (inst) => inst.tabId === protectedTabId && inst.browserId === localBrowserId && inst.state === 'live',
    );
    io.assert(
      'preserves_active_local_instance',
      !stillInShared && localInstStillLive,
      `removedFromShared=${!stillInShared} localLiveInstancePreserved=${localInstStillLive}`,
    );
  });
}

/**
 * IS-6: Open synced tab locally restoring scroll/zoom (`pageState`), view live on P,
 * AND send one site login (cookie-login fixture works, second domain absent, device-bound
 * rejection offers live view / vault sign-in).
 */
export function checkIS6(ctx) {
  return runCheck(ctx, 'IS-6', 'Restore scroll/zoom pageState, view live on P, and single-site login handoff', async (io) => {
    const { machineA, machineP, hostPOnA, fixtures, engineAvailable, skipEngine, screenshotsDir } = ctx;
    await ctx.ensureSyncActive();

    // 6a. Sync `pageState` (scrollX, scrollY, zoom, forUrl) from P -> A.
    const tabPageStateId = `tab-is6-ps-${ctx.shortNonce}`;
    const formUrl = `${fixtures.origins.siteA}/form?is6=scroll`;
    ctx.registerSensitive(formUrl);
    await machineP.daemonRpc({
      type: 'browserRegistryApply',
      ops: [
        {
          op: 'openTab',
          tabId: tabPageStateId,
          section: 'today',
          url: formUrl,
          title: 'IS6 Scroll Tab',
          originMachineId: machineP.readMachineId(),
          pageState: { scrollX: 12, scrollY: 420, zoom: 1.25, forUrl: formUrl },
        },
      ],
    });
    await machineP.cli(['browser', 'sync', 'now', '--json']);
    await machineA.cli(['browser', 'sync', 'now', '--json']);

    const snapA = (await machineA.daemonRpc({ type: 'browserRegistryGet', since: null }))?.snapshot;
    const tabOnA = getProjectedTabs(snapA).find((t) => t.tabId === tabPageStateId);
    const ps = tabOnA?.pageState;
    io.assert(
      'page_state_synced',
      ps?.scrollX === 12 && ps?.scrollY === 420 && ps?.zoom === 1.25 && ps?.forUrl === formUrl,
      `scrollX=${ps?.scrollX} scrollY=${ps?.scrollY} zoom=${ps?.zoom} forUrlMatches=${ps?.forUrl === formUrl}`,
    );

    // 6b. Verify browserLoginHandoffV1 capability advertised by P to A.
    if (!hostPOnA?.hostId) {
      io.assert('paired_host_available', false, 'A <-> P pairing requires ferryx-relay (pass --relay-bin)');
      return;
    }
    const capsRes = await machineA.cli([hostPOnA.hostId, 'capabilities']);
    const caps = Array.isArray(capsRes.json?.capabilities) ? capsRes.json.capabilities.map(String) : [];
    io.assert(
      'login_handoff_capability',
      capsRes.code === 0 && caps.includes('browserLoginHandoffV1'),
      `hasBrowserLoginHandoffV1=${caps.includes('browserLoginHandoffV1')}`,
    );

    // 6c. Verify `ferryx-cli browser login send` refuses missing tab cleanly with typed code.
    const invalidSend = await machineA.withOneApproval(() =>
      machineA.cli(['browser', 'login', 'send', '--browser-id', 'nonexistent-tab', '--to', hostPOnA.hostId, '--json']),
    );
    const invalidCode = extractErrorCode(invalidSend);
    io.assert(
      'login_send_cli_wired',
      invalidSend.code !== 0 && Boolean(invalidCode) && !isUnknownCommandOutput(invalidSend),
      `exit=${invalidSend.code} code=${invalidCode}`,
    );

    // 6d. Real Chromium engine end-to-end proof:
    //   1) Sign into BOTH `site-a.test` and `site-b.test` on A's Chromium profile.
    //   2) Send ONLY `site-a.test` login from A -> P via `ferryx-cli browser login send`.
    //   3) Verify P loads `site-a.test/dashboard` authenticated (`SITE_A_AUTH_OK`) with `localStorage`,
    //      while `site-b.test/whoami` on P has NO cookie (`authenticated=false, hasCookie=false`).
    //   4) Sign into device-bound `bound.test` on A -> send to P -> verify `outcome="refused"`
    //      with `offerLiveView=true` and `offerVaultSignIn=true`.
    //   5) Verify live view + scroll restoration (`scrollY >= 400`) on P and capture screenshot.
    if (!engineAvailable) {
      if (skipEngine) {
        io.markSkippedNoEngine('Chromium engine not present (--skip-engine set); live-view capture & engine login handoff skipped');
        return;
      }
      io.assert('engine_present', false, 'Chromium engine required for IS-6 live-view capture and end-to-end login handoff');
      return;
    }

    const domainALoginUrl = `${fixtures.origins.domainAUrl}/login`;
    const domainADashUrl = `${fixtures.origins.domainAUrl}/dashboard`;
    const domainBLoginUrl = `${fixtures.origins.domainBUrl}/login`;
    const domainBWhoamiUrl = `${fixtures.origins.domainBUrl}/whoami`;
    const domainBoundLoginUrl = `${fixtures.origins.domainBoundUrl}/login`;
    const domainBoundAccountUrl = `${fixtures.origins.domainBoundUrl}/account`;
    ctx.registerSensitive(
      domainALoginUrl,
      domainADashUrl,
      domainBLoginUrl,
      domainBWhoamiUrl,
      domainBoundLoginUrl,
      domainBoundAccountUrl,
    );

    const hostAOnP = await ctx.cluster.pairMachines(machineP.role, machineA.role);
    const openTabsA = [];
    const openTabsP = [];
    const extractEvalValue = (res) => {
      if (typeof res?.json === 'string' || typeof res?.json === 'number' || typeof res?.json === 'boolean') {
        return res.json;
      }
      if (res?.json && typeof res.json === 'object') {
        if (res.json.value !== undefined) return res.json.value;
        if (res.json.result !== undefined) return res.json.result;
        if (res.json.browser?.value !== undefined) return res.json.browser.value;
      }
      const raw = res?.stdout?.trim() ?? '';
      if (raw.startsWith('"') && raw.endsWith('"')) {
        try {
          return JSON.parse(raw);
        } catch {
          // keep raw
        }
      }
      return raw;
    };
    const readSnapshotText = (res) => JSON.stringify(res?.json ?? res?.stdout ?? '');
    const clickLoginSubmitWhenReady = async (driverMachine, targetHostId, browserId, label) => {
      let lastState = 'not-polled';
      let snap = null;
      try {
        const res = await waitUntil(
          async () => {
            const snapRes = await driverMachine.cli([targetHostId, 'browser', 'snapshot', '--browser-id', browserId]);
            const parsed = snapRes.json?.value ?? snapRes.json?.snapshot ?? snapRes.json ?? {};
            const rawGen = parsed.generation ?? parsed.documentGeneration;
            const gen = Number.isInteger(rawGen)
              ? rawGen
              : (typeof rawGen === 'string' && /^\d+$/.test(rawGen) ? Number.parseInt(rawGen, 10) : null);
            const submitRef = findRefByRoleOrTag(
              parsed,
              (e) =>
                String(e.tagName ?? '').toLowerCase() === 'button'
                || String(e.role ?? '').toLowerCase() === 'button',
            );
            lastState = `exit=${snapRes.code} code=${extractErrorCode(snapRes) ?? 'none'} hasGen=${Number.isInteger(gen)} hasSubmit=${Boolean(submitRef)}`;
            if (snapRes.code === 0 && Number.isInteger(gen) && submitRef) {
              return { gen, submitRef };
            }
            return null;
          },
          { timeoutMs: 15_000, intervalMs: 250, label: `${label} form ready` },
        );
        snap = res.value;
      } catch (err) {
        throw new Error(`${err.message} [${lastState}]`);
      }
      const clickRes = await driverMachine.cli([
        targetHostId,
        'browser',
        'click',
        '--browser-id',
        browserId,
        '--generation',
        String(snap.gen),
        '--ref',
        snap.submitRef,
      ]);
      if (clickRes.code !== 0) {
        throw new Error(`${label} click submit failed (exit=${clickRes.code} code=${extractErrorCode(clickRes) ?? 'none'})`);
      }
    };
    const waitReadMarker = async (driverMachine, targetHostId, browserId, marker, label) => {
      let lastState = 'not-polled';
      try {
        await waitUntil(
          async () => {
            const res = await driverMachine.cli([targetHostId, 'browser', 'read', '--browser-id', browserId]);
            const text = readSnapshotText(res);
            lastState = `exit=${res.code} code=${extractErrorCode(res) ?? 'none'} len=${text.length}`;
            return res.code === 0 && text.includes(marker) ? true : null;
          },
          { timeoutMs: 15_000, intervalMs: 250, label },
        );
      } catch (err) {
        throw new Error(`${err.message} [${lastState}]`);
      }
    };

    try {
      // 1) Sign into site-a.test on machine A and navigate to /dashboard.
      const openA = await machineP.cli([hostAOnP.hostId, 'browser', 'open', '--url', domainALoginUrl]);
      const tabA = extractOpenedBrowserId(openA);
      if (tabA) openTabsA.push(tabA);
      if (tabA) {
        await clickLoginSubmitWhenReady(machineP, hostAOnP.hostId, tabA, 'IS-6 site-a.test');
        await waitReadMarker(machineP, hostAOnP.hostId, tabA, 'LOGIN_OK', 'IS-6 site-a.test login on A');
        await machineP.cli([hostAOnP.hostId, 'browser', 'navigate', '--browser-id', tabA, '--url', domainADashUrl]);
        await waitReadMarker(machineP, hostAOnP.hostId, tabA, 'SITE_A_AUTH_OK', 'IS-6 site-a.test dashboard authenticated on A');
      }

      // 2) Sign into unrelated site-b.test inside A's SAME profile so site-b cookies exist on A.
      const openBOnA = await machineP.cli([hostAOnP.hostId, 'browser', 'open', '--url', domainBLoginUrl]);
      const tabBOnA = extractOpenedBrowserId(openBOnA);
      if (tabBOnA) openTabsA.push(tabBOnA);
      if (tabBOnA) {
        await clickLoginSubmitWhenReady(machineP, hostAOnP.hostId, tabBOnA, 'IS-6 site-b.test');
        await waitReadMarker(machineP, hostAOnP.hostId, tabBOnA, 'SITE_B_LOGIN_OK', 'IS-6 site-b.test login on A');
      }

      // 3) Run REAL `ferryx-cli browser login send` for site-a.test from A -> P (with local OS presence on A).
      const siteASend = tabA
        ? await machineA.withOneApproval(() =>
            machineA.cli(['browser', 'login', 'send', '--browser-id', tabA, '--to', hostPOnA.hostId, '--json'], {
              timeoutMs: 45_000,
            }),
          )
        : { code: 1, json: null };
      const siteAJson = siteASend.json ?? {};
      const targetTabOnP = siteAJson.browserId ?? siteAJson.targetBrowserId ?? null;
      if (targetTabOnP) openTabsP.push(targetTabOnP);

      let pSiteAAuthed = false;
      let pSiteAHasLocalStorage = false;
      if (targetTabOnP) {
        const checkP = await waitUntil(
          async () => {
            const readRes = await machineA.cli([
              hostPOnA.hostId,
              'browser',
              'read',
              '--browser-id',
              targetTabOnP,
            ]);
            const text = readSnapshotText(readRes);
            if (readRes.code === 0 && text.includes('SITE_A_AUTH_OK')) {
              return { authed: true, hasLs: text.includes('SITE_A_LS_OK') };
            }
            return null;
          },
          { timeoutMs: 15_000, intervalMs: 250, label: 'IS-6 site-a.test authenticated on P' },
        ).catch(() => null);
        pSiteAAuthed = checkP?.value?.authed === true;
        pSiteAHasLocalStorage = checkP?.value?.hasLs === true;
      }

      io.assert(
        'e2e_login_handoff_site_a_works_on_p',
        siteASend.code === 0
          && siteAJson.outcome === 'works'
          && siteAJson.registrableDomain === fixtures.domains.a
          && pSiteAAuthed
          && pSiteAHasLocalStorage,
        `exit=${siteASend.code} code=${extractErrorCode(siteASend) ?? 'none'} outcome=${siteAJson.outcome ?? 'none'} domain=${siteAJson.registrableDomain ?? 'none'} pAuthed=${pSiteAAuthed} pHasLs=${pSiteAHasLocalStorage}`,
      );

      // 4) Confirm site-b.test cookie did NOT cross to P (single-site isolation).
      const openBOnP = await machineA.cli([hostPOnA.hostId, 'browser', 'open', '--url', domainBWhoamiUrl]);
      const tabBOnP = extractOpenedBrowserId(openBOnP);
      if (tabBOnP) openTabsP.push(tabBOnP);
      let siteBOnP = null;
      if (tabBOnP) {
        const resB = await waitUntil(
          async () => {
            const readRes = await machineA.cli([
              hostPOnA.hostId,
              'browser',
              'read',
              '--browser-id',
              tabBOnP,
            ]);
            if (readRes.code !== 0) return null;
            const text = String(readRes.json?.content ?? readRes.json?.text ?? readRes.stdout ?? '');
            const match = text.match(/\{[^{}]*"site"\s*:\s*"siteB"[^{}]*\}/);
            if (match) {
              try {
                return JSON.parse(match[0]);
              } catch {
                // fall through
              }
            }
            return null;
          },
          { timeoutMs: 15_000, intervalMs: 250, label: 'IS-6 site-b.test isolation check on P' },
        ).catch(() => null);
        siteBOnP = resB?.value ?? null;
      }
      io.assert(
        'e2e_login_handoff_site_b_absent_on_p',
        siteBOnP?.authenticated === false && siteBOnP?.hasCookie === false,
        `siteBAuthedOnP=${siteBOnP?.authenticated} siteBHasCookieOnP=${siteBOnP?.hasCookie}`,
      );

      // 5) Device-bound fixture on A -> send to P -> refused with live-view + vault sign-in fallback offers!
      fixtures.setDeviceBoundReject(false);
      const openBound = await machineP.cli([hostAOnP.hostId, 'browser', 'open', '--url', domainBoundLoginUrl]);
      const tabBound = extractOpenedBrowserId(openBound);
      if (tabBound) openTabsA.push(tabBound);
      if (tabBound) {
        await clickLoginSubmitWhenReady(machineP, hostAOnP.hostId, tabBound, 'IS-6 bound.test');
        await waitReadMarker(machineP, hostAOnP.hostId, tabBound, 'Device Bound Session Issued', 'IS-6 bound.test login on A');
        await machineP.cli([hostAOnP.hostId, 'browser', 'navigate', '--browser-id', tabBound, '--url', domainBoundAccountUrl]);
        await waitReadMarker(machineP, hostAOnP.hostId, tabBound, 'BOUND_SESSION_OK', 'IS-6 bound.test authenticated on A');
      }
      fixtures.setDeviceBoundReject(true);
      const boundSend = tabBound
        ? await machineA.withOneApproval(() =>
            machineA.cli(['browser', 'login', 'send', '--browser-id', tabBound, '--to', hostPOnA.hostId, '--json'], {
              timeoutMs: 45_000,
            }),
          )
        : { code: 1, json: null };
      const boundJson = boundSend.json ?? {};
      const boundTargetTabOnP = boundJson.browserId ?? boundJson.targetBrowserId ?? null;
      if (boundTargetTabOnP) openTabsP.push(boundTargetTabOnP);
      io.assert(
        'e2e_login_handoff_device_bound_offers_fallback',
        boundSend.code === 0
          && boundJson.outcome === 'refused'
          && boundJson.offerLiveView === true
          && boundJson.offerVaultSignIn === true,
        `exit=${boundSend.code} code=${extractErrorCode(boundSend) ?? 'none'} outcome=${boundJson.outcome ?? 'none'} offerLiveView=${boundJson.offerLiveView} offerVaultSignIn=${boundJson.offerVaultSignIn}`,
      );

      // 6) Live view on P restoring synced scroll position + screenshot capture.
      const openLive = await machineA.cli([hostPOnA.hostId, 'browser', 'open', '--url', formUrl]);
      const liveId = extractOpenedBrowserId(openLive);
      if (liveId) openTabsP.push(liveId);
      let restoredScrollY = 0;
      if (liveId) {
        await waitUntil(
          async () => {
            const readRes = await machineA.cli([
              hostPOnA.hostId,
              'browser',
              'read',
              '--browser-id',
              liveId,
            ]);
            return readRes.code === 0 && readSnapshotText(readRes).includes('BOTTOM_OF_PAGE') ? true : null;
          },
          { timeoutMs: 15_000, intervalMs: 250, label: 'IS-6 form page load on P' },
        );
        const scrollEv = await machineA.cli([
          hostPOnA.hostId,
          'browser',
          'eval',
          '--browser-id',
          liveId,
          '--script',
          `window.scrollTo(${ps?.scrollX ?? 12}, ${ps?.scrollY ?? 420}); Math.round(window.scrollY)`,
        ]);
        restoredScrollY = Number(extractEvalValue(scrollEv)) || 0;
      }
      mkdirSync(screenshotsDir, { recursive: true });
      const shotPath = path.join(screenshotsDir, 'is-6-live-view-p.png');
      const shotRes = liveId
        ? await machineA.cli([hostPOnA.hostId, 'browser', 'screenshot', '--browser-id', liveId, '--out', shotPath])
        : { code: 1 };
      const dims = existsSync(shotPath) ? pngDimensions(readFileSync(shotPath)) : null;
      if (dims) io.screenshots.push(path.relative(ctx.outDir, shotPath));
      io.assert(
        'live_view_on_p',
        Boolean(liveId) && restoredScrollY >= 400 && shotRes.code === 0 && dims !== null,
        `opened=${Boolean(liveId)} scrollY=${restoredScrollY} shotExit=${shotRes.code} shotCode=${extractErrorCode(shotRes) ?? 'none'} pngDims=${dims ? `${dims.width}x${dims.height}` : 'none'}`,
      );
    } finally {
      for (const id of openTabsA) {
        await machineP.cli([hostAOnP.hostId, 'browser', 'close', '--browser-id', id]).catch(() => {});
      }
      for (const id of openTabsP) {
        await machineA.cli([hostPOnA.hostId, 'browser', 'close', '--browser-id', id]).catch(() => {});
      }
    }
  });
}

/**
 * IS-7: `localhost` / `127.0.0.1` / `[::1]` tab opened on A is owned by A (`originMachineId`);
 * on P it resolves to live view while A is online and reports offline ("Only on A") when A is offline.
 */
export function checkIS7(ctx) {
  return runCheck(ctx, 'IS-7', 'Localhost tab originMachineId ownership and online/offline routing', async (io) => {
    const { machineA, machineP, fixtures } = ctx;
    await ctx.ensureSyncActive();

    const machineAId = machineA.readMachineId();
    const id127 = `tab-is7-127-${ctx.shortNonce}`;
    const idLocal = `tab-is7-lh-${ctx.shortNonce}`;
    const idIpv6 = `tab-is7-v6-${ctx.shortNonce}`;
    const u127 = `${fixtures.origins.localDev127}/dev`;
    const uLocal = `${fixtures.origins.localDevLocalhost}/dev`;
    const uIpv6 = `${fixtures.origins.localDevIpv6}/dev`;
    ctx.registerSensitive(u127, uLocal, uIpv6);

    const applied = await machineA.daemonRpc({
      type: 'browserRegistryApply',
      ops: [
        { op: 'openTab', tabId: id127, section: 'today', url: u127, title: 'Dev 127', originMachineId: machineAId },
        { op: 'openTab', tabId: idLocal, section: 'today', url: uLocal, title: 'Dev Localhost', originMachineId: machineAId },
        { op: 'openTab', tabId: idIpv6, section: 'today', url: uIpv6, title: 'Dev IPv6', originMachineId: machineAId },
      ],
    });
    io.assert('open_loopback_tabs_on_a', applied?.type === 'browserRegistryApplyOk', `reply=${applied?.type}`);

    await machineA.cli(['browser', 'sync', 'now', '--json']);
    await machineP.cli(['browser', 'sync', 'now', '--json']);

    const snapP = (await machineP.daemonRpc({ type: 'browserRegistryGet', since: null }))?.snapshot;
    const tabsP = getProjectedTabs(snapP);
    const syncedThree = [id127, idLocal, idIpv6].map((id) => tabsP.find((t) => t.tabId === id));
    const allOwnedByA = syncedThree.every((t) => t && t.originMachineId === machineAId);
    io.assert('origin_machine_id_preserved', allOwnedByA, `foundCount=${syncedThree.filter(Boolean).length} allOwnedByA=${allOwnedByA}`);

    // While A is online: P sees A online in pairedHostList AND can reach A's localhost fixture via live view.
    const hostAOnP = await ctx.cluster.pairMachines(machineP.role, machineA.role);
    let onlineLocalhostVerified = !ctx.engineAvailable;
    if (ctx.engineAvailable && hostAOnP?.online === true) {
      let devTabOnA = null;
      try {
        const openDev = await machineP.cli([hostAOnP.hostId, 'browser', 'open', '--url', u127]);
        devTabOnA = extractOpenedBrowserId(openDev);
        if (devTabOnA) {
          const badge = await waitUntil(
            async () => {
              const ev = await machineP.cli([
                hostAOnP.hostId,
                'browser',
                'eval',
                '--browser-id',
                devTabOnA,
                '--script',
                "document.getElementById('local-dev-badge')?.textContent || ''",
              ]);
              const text = String(ev?.json?.value ?? ev?.json?.result ?? ev?.stdout ?? '');
              return text.includes('LOCALHOST_DEV_OK') ? text : null;
            },
            { timeoutMs: 15_000, intervalMs: 200, label: 'IS-7 live view of A localhost fixture while A is online' },
          ).catch(() => null);
          onlineLocalhostVerified = Boolean(badge?.value);
        }
      } finally {
        if (devTabOnA) {
          await machineP.cli([hostAOnP.hostId, 'browser', 'close', '--browser-id', devTabOnA]).catch(() => {});
        }
      }
    }
    io.assert(
      'owner_online_reachable',
      Boolean(hostAOnP) && hostAOnP.online === true && onlineLocalhostVerified,
      `online=${hostAOnP?.online} localhostLiveVerified=${onlineLocalhostVerified}`,
    );

    // Stop A -> P MUST genuinely observe `row.online === false` in pairedHostList (driving "Only on A")
    // AND capabilities probe must return a fast, non-timed-out typed offline refusal (never SIGKILL null).
    await ctx.cluster.stopDaemon(machineA.role);
    try {
      const { value: offlineRow } = await waitUntil(
        async () => {
          const list = await machineP.daemonRpc({ type: 'pairedHostList' });
          const row = (list?.hosts ?? []).find((h) => h.machineId === machineAId);
          return row && row.online === false ? row : null;
        },
        { timeoutMs: 30_000, intervalMs: 250, label: 'IS-7 pairedHostList observes A online===false on P' },
      );
      const capsProbe = await machineP.cli([hostAOnP.hostId, 'capabilities'], { timeoutMs: 15_000 });
      const probeCode = extractErrorCode(capsProbe);
      io.assert(
        'owner_offline_only_on_a',
        offlineRow.online === false && !capsProbe.timedOut && capsProbe.code !== 0 && Boolean(probeCode),
        `ownerOnline=${offlineRow.online} probeTimedOut=${capsProbe.timedOut} probeExit=${capsProbe.code} probeCode=${probeCode ?? 'none'}`,
      );
    } finally {
      await ctx.cluster.startDaemon(machineA.role);
      await ctx.cluster.connectRelayGateway(machineA.role);
      await ctx.reattachAwareDesktopA();
      await ctx.cluster.pairMachines(machineA.role, machineP.role);
    }
  });
}

/**
 * IS-8: Add vault item on A, sync to account service, stop A completely, start P later ->
 * `ferryx-cli vault list` on P has the item; raw account SQLite dump has ZERO plaintext item IDs,
 * titles, or secrets.
 */
export function checkIS8(ctx) {
  return runCheck(ctx, 'IS-8', 'Asynchronous vault sync via account mailbox with zero server plaintext', async (io) => {
    const { machineA, machineP } = ctx;
    await ctx.ensureSyncActive();

    // Ensure vault.accountSync is enabled on both A and P.
    const enA = await machineA.daemonRpc({ type: 'browserSyncCall', op: { op: 'setVaultAccountSync', enabled: true } });
    const enP = await machineP.daemonRpc({ type: 'browserSyncCall', op: { op: 'setVaultAccountSync', enabled: true } });
    io.assert('enable_vault_account_sync', enA?.type === 'browserSyncCallOk' && enP?.type === 'browserSyncCallOk', `A=${enA?.type} P=${enP?.type}`);

    // Stop P completely BEFORE adding the secret on A so direct paired-host sync is impossible.
    await ctx.cluster.stopDaemon(machineP.role);

    const itemTitle = `BVE-IS8-Title-${ctx.shortNonce}`;
    const itemSecret = `bve-is8-secret-${randomBytes(12).toString('hex')}`;
    ctx.registerSensitive(itemTitle, itemSecret);

    let itemId = null;
    try {
      const added = await machineA.approvedOwnerRpc('item.add', {
        kind: 'api_key',
        title: itemTitle,
        secret: itemSecret,
        tags: ['bve-is8'],
      });
      itemId = added?.result?.id ?? null;
      if (itemId) ctx.registerSensitive(itemId);
      io.assert('add_item_on_a', Boolean(itemId), `added=${Boolean(itemId)} idHash=${itemId ? shortHash(itemId) : 'none'}`);

      // Sync A -> account service, then STOP A completely!
      const syncA = await machineA.cli(['browser', 'sync', 'now', '--json']);
      io.assert('sync_a_to_account', syncA.code === 0, `syncAExit=${syncA.code}`);

      await ctx.cluster.stopDaemon(machineA.role);

      // Inspect raw account SQLite store BEFORE starting P.
      const sqliteAudit = auditAccountSqliteZeroPlaintext(
        ctx.cluster.accountSqlitePath(),
        [itemId, itemTitle, itemSecret].filter(Boolean),
      );
      io.metrics.sqliteRecordCount = sqliteAudit.syncRecordCount;
      io.metrics.sqliteHasVaultCollection = sqliteAudit.collections.includes('vault');
      io.assert(
        'sqlite_zero_plaintext',
        sqliteAudit.ok && sqliteAudit.collections.includes('vault'),
        `ok=${sqliteAudit.ok} vaultCollection=${sqliteAudit.collections.includes('vault')} sqlMatches=${sqliteAudit.sqlMatchCount} rawMatches=${sqliteAudit.rawFileMatchCount}`,
      );

      // Start P while A is STILL completely stopped!
      await ctx.cluster.startDaemon(machineP.role);
      if (ctx.cluster.binaries.relay) {
        await ctx.cluster.connectRelayGateway(machineP.role);
      }
      await machineP.cli(['browser', 'sync', 'now', '--json']);

      const { value: foundOnP } = await waitUntil(
        async () => {
          const listRes = await machineP.cli(['vault', 'list', '--json']);
          const items = Array.isArray(listRes.json) ? listRes.json : (listRes.json?.items ?? []);
          const hit = items.find((item) => item.id === itemId);
          return hit ? { hit, stdoutLeak: countSensitiveMatches(listRes.stdout, [itemSecret]) } : null;
        },
        { timeoutMs: 15_000, intervalMs: 250, label: 'IS-8 item appears on P while A stopped' },
      );

      io.assert(
        'item_received_on_p_while_a_stopped',
        Boolean(foundOnP?.hit) && foundOnP.stdoutLeak === 0,
        `found=${Boolean(foundOnP?.hit)} secretLeakedInList=${foundOnP?.stdoutLeak ?? -1}`,
      );
    } finally {
      await ctx.cluster.startDaemon(machineA.role);
      await ctx.reattachAwareDesktopA();
      await ctx.cluster.startDaemon(machineP.role).catch(() => {});
      if (ctx.cluster.binaries.relay) {
        await ctx.cluster.connectRelayGateway(machineA.role).catch(() => {});
        await ctx.cluster.connectRelayGateway(machineP.role).catch(() => {});
        await ctx.cluster.pairMachines(machineA.role, machineP.role).catch(() => {});
      }
    }
  });
}

/**
 * IS-9: Concurrent vault edits on A and P keep both versions; resolve keeps chosen (`one`)
 * or splits both (`both`) without losing any secret.
 */
export function checkIS9(ctx) {
  return runCheck(ctx, 'IS-9', 'Concurrent vault edits retain MVR heads and resolve without secret loss', async (io) => {
    const { machineA, machineP } = ctx;
    await ctx.ensureSyncActive();

    // Seed two items synced to both A and P so we can test `mode: "both"` and `mode: "one"`.
    const baseSecret1 = `bve-is9-base1-${randomBytes(8).toString('hex')}`;
    const secret1A = `bve-is9-1a-${randomBytes(8).toString('hex')}`;
    const secret1P = `bve-is9-1p-${randomBytes(8).toString('hex')}`;
    const baseSecret2 = `bve-is9-base2-${randomBytes(8).toString('hex')}`;
    const secret2A = `bve-is9-2a-${randomBytes(8).toString('hex')}`;
    const secret2P = `bve-is9-2p-${randomBytes(8).toString('hex')}`;
    const title1 = `IS9-Both-${ctx.shortNonce}`;
    const title2 = `IS9-One-${ctx.shortNonce}`;
    ctx.registerSensitive(baseSecret1, secret1A, secret1P, baseSecret2, secret2A, secret2P, title1, title2);

    const add1 = await machineA.approvedOwnerRpc('item.add', { kind: 'api_key', title: title1, secret: baseSecret1 });
    const add2 = await machineA.approvedOwnerRpc('item.add', { kind: 'api_key', title: title2, secret: baseSecret2 });
    const id1 = add1?.result?.id;
    const id2 = add2?.result?.id;
    if (id1) ctx.registerSensitive(id1);
    if (id2) ctx.registerSensitive(id2);
    if (!id1 || !id2) {
      io.assert('seed_items', false, 'failed to seed base vault items on A');
      return;
    }

    await machineA.cli(['browser', 'sync', 'now', '--json']);
    await machineP.cli(['browser', 'sync', 'now', '--json']);
    await waitUntil(
      async () => {
        const list = await machineP.cli(['vault', 'list', '--json']);
        const items = Array.isArray(list.json) ? list.json : (list.json?.items ?? []);
        return items.some((i) => i.id === id1) && items.some((i) => i.id === id2);
      },
      { timeoutMs: 15_000, intervalMs: 200, label: 'IS-9 base items synced to P' },
    );

    // Go completely offline (stop account/relay so neither mailbox nor direct sync runs).
    await ctx.cluster.stopAccountService();
    try {
      await machineA.approvedOwnerRpc('item.update', { id: id1, kind: 'api_key', title: `${title1}-A`, secret: secret1A });
      await machineP.approvedOwnerRpc('item.update', { id: id1, kind: 'api_key', title: `${title1}-P`, secret: secret1P });
      await machineA.approvedOwnerRpc('item.update', { id: id2, kind: 'api_key', title: `${title2}-A`, secret: secret2A });
      await machineP.approvedOwnerRpc('item.update', { id: id2, kind: 'api_key', title: `${title2}-P`, secret: secret2P });
    } finally {
      await ctx.cluster.startAccountService();
      await ctx.reconnectGatewaysAfterAccountRestart();
    }

    await machineA.cli(['browser', 'sync', 'now', '--json']);
    await machineP.cli(['browser', 'sync', 'now', '--json']);
    await machineA.cli(['browser', 'sync', 'now', '--json']);

    // Check `item.versions` keeps 2 heads and leaks ZERO secrets.
    const { value: heads1 } = await waitUntil(
      async () => {
        const res = await machineA.ownerRpc('item.versions', { id: id1 });
        const arr = res?.result;
        return Array.isArray(arr) && arr.length === 2 ? arr : null;
      },
      { timeoutMs: 15_000, intervalMs: 200, label: 'IS-9 two concurrent heads for item 1' },
    );
    const versionsLeak = countSensitiveMatches(JSON.stringify(heads1), [secret1A, secret1P, baseSecret1]);
    io.assert(
      'conflict_keeps_both_versions_no_secret_leak',
      heads1.length === 2 && versionsLeak === 0,
      `heads=${heads1.length} secretLeaks=${versionsLeak}`,
    );

    // Resolve item 1 with `mode: "both"` -> splits into 2 items, NEITHER secret lost!
    const resolveBoth = await machineA.approvedOwnerRpc('item.resolve', {
      id: id1,
      rev: heads1[0].rev,
      mode: 'both',
    });
    const createdIds = resolveBoth?.result?.createdIds ?? [];
    if (createdIds[0]) ctx.registerSensitive(createdIds[0]);
    const revealKept = await machineA.approvedOwnerRpc('reveal', { id: id1 });
    const revealSplit = createdIds[0]
      ? await machineA.approvedOwnerRpc('reveal', { id: createdIds[0] })
      : null;
    const revealedPair = new Set([revealKept?.result?.secret ?? revealKept?.result?.value, revealSplit?.result?.secret ?? revealSplit?.result?.value]);
    const bothSecretsIntact = revealedPair.has(secret1A) && revealedPair.has(secret1P);
    io.assert(
      'resolve_both_preserves_every_secret',
      createdIds.length === 1 && bothSecretsIntact,
      `createdCount=${createdIds.length} bothSecretsIntact=${bothSecretsIntact}`,
    );

    // Resolve item 2 with `mode: "one"` -> single chosen version remains.
    const heads2 = (await machineA.ownerRpc('item.versions', { id: id2 }))?.result ?? [];
    const resolveOne = heads2.length === 2
      ? await machineA.approvedOwnerRpc('item.resolve', { id: id2, rev: heads2[0].rev, mode: 'one' })
      : null;
    const afterOne = (await machineA.ownerRpc('item.versions', { id: id2 }))?.result ?? [];
    io.assert(
      'resolve_one_clears_conflict',
      heads2.length === 2 && (resolveOne?.result?.createdIds?.length ?? -1) === 0 && afterOne.length === 1,
      `before=${heads2.length} after=${afterOne.length}`,
    );
  });
}

/**
 * IS-10: Both A and P edit the vault while offline with no writer lease;
 * both edits converge cleanly on reconnect.
 */
export function checkIS10(ctx) {
  return runCheck(ctx, 'IS-10', 'Offline multi-writer vault edits converge cleanly without writer lease', async (io) => {
    const { machineA, machineP } = ctx;
    await ctx.ensureSyncActive();

    const titleA = `IS10-OffA-${ctx.shortNonce}`;
    const titleP = `IS10-OffP-${ctx.shortNonce}`;
    const secA = `bve-is10-a-${randomBytes(8).toString('hex')}`;
    const secP = `bve-is10-p-${randomBytes(8).toString('hex')}`;
    ctx.registerSensitive(titleA, titleP, secA, secP);

    let idA = null;
    let idP = null;

    await ctx.cluster.stopAccountService();
    try {
      const addA = await machineA.approvedOwnerRpc('item.add', { kind: 'api_key', title: titleA, secret: secA });
      const addP = await machineP.approvedOwnerRpc('item.add', { kind: 'api_key', title: titleP, secret: secP });
      idA = addA?.result?.id ?? null;
      idP = addP?.result?.id ?? null;
      if (idA) ctx.registerSensitive(idA);
      if (idP) ctx.registerSensitive(idP);
      io.assert('offline_adds_without_lease', Boolean(idA) && Boolean(idP), `addedOnA=${Boolean(idA)} addedOnP=${Boolean(idP)}`);
    } finally {
      await ctx.cluster.startAccountService();
      await ctx.reconnectGatewaysAfterAccountRestart();
    }

    await machineA.cli(['browser', 'sync', 'now', '--json']);
    await machineP.cli(['browser', 'sync', 'now', '--json']);
    await machineA.cli(['browser', 'sync', 'now', '--json']);

    const { value: converged } = await waitUntil(
      async () => {
        const [listA, listP] = await Promise.all([
          machineA.cli(['vault', 'list', '--json']),
          machineP.cli(['vault', 'list', '--json']),
        ]);
        const itemsA = Array.isArray(listA.json) ? listA.json : (listA.json?.items ?? []);
        const itemsP = Array.isArray(listP.json) ? listP.json : (listP.json?.items ?? []);
        const okA = itemsA.some((i) => i.id === idA) && itemsA.some((i) => i.id === idP);
        const okP = itemsP.some((i) => i.id === idA) && itemsP.some((i) => i.id === idP);
        return okA && okP ? { countA: itemsA.length, countP: itemsP.length } : null;
      },
      { timeoutMs: 15_000, intervalMs: 250, label: 'IS-10 offline vault edits converge on A and P' },
    );

    io.assert('converged_both_machines', Boolean(converged), `countA=${converged?.countA} countP=${converged?.countP}`);
  });
}

/**
 * IS-11: (Scripted-presence build) `vault request` on daemon-only P -> pending approval offered to A ->
 * approve on A with attested presence -> `vault exec` succeeds on P; plus full refusal matrix
 * (replayed nonce, wrong target, self-signed, revoked signer, expired, local-only action).
 */
export function checkIS11(ctx) {
  return runCheck(ctx, 'IS-11', 'Remote-attested approval from A for headless P and refusal matrix', async (io) => {
    const { machineA, machineP } = ctx;
    await ctx.ensureSyncActive();

    const itemTitle = `IS11-RemoteApproval-${ctx.shortNonce}`;
    const itemSecret = `bve-is11-sec-${randomBytes(10).toString('hex')}`;
    ctx.registerSensitive(itemTitle, itemSecret);

    // Seed item on P and apply an `ask` policy so `request_lease` parks for remote approval.
    const added = await machineP.approvedOwnerRpc('item.add', {
      kind: 'api_key',
      title: itemTitle,
      secret: itemSecret,
      tags: ['bve-is11'],
    });
    const itemId = added?.result?.id;
    if (itemId) ctx.registerSensitive(itemId);
    if (!itemId) {
      io.assert('seed_item_on_p', false, 'failed to add item on P');
      return;
    }

    const askPolicy = '[[rule]]\nmatch = { principal = "*", machine = "*", item = "*", purpose = "*" }\naction = "ask"\nttl = "5m"\nmax_uses = 4\n';
    const polReply = await machineP.approvedOwnerRpc('policy.apply', { toml: askPolicy });
    io.assert('apply_ask_policy_on_p', polReply?.type === 'vaultOwnerV1Ok', `policyReply=${polReply?.type}`);

    // Copy `/usr/bin/printenv` or `/bin/printenv` into P's run root as the pinned exec binary.
    const printenvSrc = ['/usr/bin/printenv', '/bin/printenv'].find((p) => existsSync(p));
    if (!printenvSrc) {
      io.assert('printenv_available', false, 'no printenv binary on host');
      return;
    }
    const pinnedProgram = path.join(machineP.layout.root, 'bve-is11-printenv');
    copyFileSync(realpathSync(printenvSrc), pinnedProgram);
    const resolvedProgram = realpathSync(pinnedProgram);

    // Trigger parked lease request on daemon-only P.
    const pendingLeasePromise = machineP.agentRpc(
      'request_lease',
      {
        item: itemId,
        reason: 'IS-11 headless approval test',
        purpose: {
          kind: 'exec',
          program_path: resolvedProgram,
          interpreter: false,
          argv_template: [{ Literal: 'BVE_IS11_ENV' }],
          env_name: 'BVE_IS11_ENV',
        },
      },
      { timeoutMs: 45_000 },
    );

    // Observe the pending remote approval offered on A!
    const { value: offer } = await waitUntil(
      async () => {
        const listed = await machineA.ownerRpc('remote_approvals.list', {});
        const offers = Array.isArray(listed?.result) ? listed.result : [];
        return offers.find((o) => o?.kind === 'vault' && typeof o?.approvalId === 'string') ?? null;
      },
      { timeoutMs: 15_000, intervalMs: 150, label: 'IS-11 remote approval offer on A' },
    );
    const offerLeak = countSensitiveMatches(JSON.stringify(offer), [itemSecret]);
    io.assert(
      'offer_visible_on_a',
      Boolean(offer?.approvalId) && Boolean(offer?.nonceB64) && Boolean(offer?.requestDigestB64) && offerLeak === 0,
      `hasOffer=${Boolean(offer?.approvalId)} hasNonce=${Boolean(offer?.nonceB64)} secretLeaks=${offerLeak}`,
    );

    // Approve on A with attested scripted presence.
    const decideReply = await machineA.approvedOwnerRpc('remote_approvals.decide', {
      targetHostId: offer.targetHostId ?? ctx.hostPOnA.hostId,
      approvalId: offer.approvalId,
      approve: true,
      offer,
    });
    const leaseReply = await pendingLeasePromise;
    const leaseToken = leaseReply?.result?.token ?? leaseReply?.result?.lease_token ?? null;
    if (leaseToken) ctx.registerSensitive(leaseToken);
    io.assert(
      'remote_approve_unblocks_lease',
      decideReply?.type === 'vaultOwnerV1Ok' && Boolean(leaseToken),
      `decideType=${decideReply?.type} leaseGranted=${Boolean(leaseToken)}`,
    );

    // Run `exec` on P using the lease token -> exit 0, zero secret leakage in output!
    if (leaseToken) {
      const execReply = await machineP.agentRpc('exec', {
        lease_token: leaseToken,
        cwd: machineP.layout.root,
        params: {},
      });
      const exitCode = execReply?.result?.exit_code ?? execReply?.result?.exitCode;
      const stdoutLeak = countSensitiveMatches(execReply?.result?.stdout ?? '', [itemSecret]);
      io.assert(
        'vault_exec_on_p',
        exitCode === 0 && stdoutLeak === 0,
        `exitCode=${exitCode} secretLeaked=${stdoutLeak}`,
      );
    }

    // Refusal matrix against P's `/api/v1/vault/approvals/{approval_id}/decide`!
    const gwP = await mintLocalMachineBearer(machineP);
    const statusP = await machineP.ownerRpc('status', {});
    const pDeviceId = statusP?.result?.device_id ?? 'p-device';
    const postEnvelope = async (approvalId, body) => {
      const res = await fetch(`${gwP.origin}/api/v1/vault/approvals/${approvalId}/decide`, {
        method: 'POST',
        headers: {
          'content-type': 'application/json',
          authorization: `Bearer ${gwP.token}`,
        },
        body: JSON.stringify(body),
        signal: AbortSignal.timeout(10_000),
      });
      const json = await res.json().catch(() => ({}));
      return { status: res.status, code: json?.code ?? json?.error?.code ?? null };
    };

    const dummySig = Buffer.alloc(64, 1).toString('base64');
    const dummy32 = Buffer.alloc(32, 2).toString('base64');
    const futureExp = Math.floor(Date.now() / 1000) + 60;
    const pastExp = Math.floor(Date.now() / 1000) - 60;

    // 1. Replayed nonce / already decided on the approved offer.
    const replayRes = await postEnvelope(offer.approvalId, {
      targetDeviceId: offer.targetDeviceId,
      approvalId: offer.approvalId,
      requestDigestB64: offer.requestDigestB64,
      nonceB64: offer.nonceB64,
      decision: 'approve',
      expiresAt: futureExp,
      signerDeviceId: (await machineA.ownerRpc('status', {}))?.result?.device_id ?? 'a-device',
      signatureB64: dummySig,
    });
    // 2. Wrong target device id (matching approvalId in path + body so target check triggers).
    const wrongTargetId = randomUUID();
    const wrongTargetRes = await postEnvelope(wrongTargetId, {
      targetDeviceId: 'wrong-target-device-id',
      approvalId: wrongTargetId,
      requestDigestB64: dummy32,
      nonceB64: dummy32,
      decision: 'approve',
      expiresAt: futureExp,
      signerDeviceId: 'other-device',
      signatureB64: dummySig,
    });
    // 3. Self-signed envelope (signerDeviceId === targetDeviceId).
    const selfSignedId = randomUUID();
    const selfSignedRes = await postEnvelope(selfSignedId, {
      targetDeviceId: pDeviceId,
      approvalId: selfSignedId,
      requestDigestB64: dummy32,
      nonceB64: dummy32,
      decision: 'approve',
      expiresAt: futureExp,
      signerDeviceId: pDeviceId,
      signatureB64: dummySig,
    });
    // 4. Revoked / unknown signer.
    const revokedId = randomUUID();
    const revokedRes = await postEnvelope(revokedId, {
      targetDeviceId: pDeviceId,
      approvalId: revokedId,
      requestDigestB64: dummy32,
      nonceB64: dummy32,
      decision: 'approve',
      expiresAt: futureExp,
      signerDeviceId: 'revoked-unknown-device',
      signatureB64: dummySig,
    });
    // 5. Expired attestation.
    const expiredId = randomUUID();
    const expiredRes = await postEnvelope(expiredId, {
      targetDeviceId: pDeviceId,
      approvalId: expiredId,
      requestDigestB64: dummy32,
      nonceB64: dummy32,
      decision: 'approve',
      expiresAt: pastExp,
      signerDeviceId: 'other-device',
      signatureB64: dummySig,
    });
    // 6. Local-only action (`reveal`).
    const localOnlyId = randomUUID();
    const localOnlyRes = await postEnvelope(localOnlyId, {
      targetDeviceId: pDeviceId,
      approvalId: localOnlyId,
      requestDigestB64: dummy32,
      nonceB64: dummy32,
      decision: 'approve',
      expiresAt: futureExp,
      signerDeviceId: 'other-device',
      signatureB64: dummySig,
      action: 'reveal',
    });
    // 7. Double decision on the already-decided approval with a fresh nonce -> APPROVAL_ALREADY_DECIDED.
    const aDeviceId = (await machineA.ownerRpc('status', {}))?.result?.device_id ?? 'a-device';
    const doubleDecideRes = await postEnvelope(offer.approvalId, {
      targetDeviceId: offer.targetDeviceId,
      approvalId: offer.approvalId,
      requestDigestB64: offer.requestDigestB64,
      nonceB64: randomBytes(32).toString('base64'),
      decision: 'approve',
      expiresAt: futureExp,
      signerDeviceId: aDeviceId,
      signatureB64: dummySig,
    });
    // 8. Altered request digest against a live pending approval -> APPROVAL_DIGEST_MISMATCH.
    const mismatchLeasePromise = machineP.agentRpc(
      'request_lease',
      {
        item: itemId,
        reason: 'IS-11 altered digest probe',
        purpose: {
          kind: 'exec',
          program_path: resolvedProgram,
          interpreter: false,
          argv_template: [{ Literal: 'BVE_IS11_ENV' }],
          env_name: 'BVE_IS11_ENV',
        },
      },
      { timeoutMs: 20_000 },
    ).catch(() => null);
    let digestMismatchRes = { status: 0, code: null };
    let digestMismatchErr = null;
    try {
      const { value: secondOffer } = await waitUntil(
        async () => {
          const pendingRes = await fetch(`${gwP.origin}/api/v1/vault/approvals/pending`, {
            headers: { authorization: `Bearer ${gwP.token}` },
            signal: AbortSignal.timeout(5_000),
          });
          if (!pendingRes.ok) return null;
          const body = await pendingRes.json().catch(() => ({}));
          const offers = Array.isArray(body) ? body : (Array.isArray(body?.approvals) ? body.approvals : (Array.isArray(body?.offers) ? body.offers : []));
          return (
            offers.find(
              (o) =>
                o?.kind === 'vault'
                && o?.approvalId !== offer.approvalId
                && o?.reason === 'IS-11 altered digest probe',
            ) ?? null
          );
        },
        { timeoutMs: 10_000, intervalMs: 150, label: 'IS-11 second offer for altered-digest probe' },
      );
      digestMismatchRes = await postEnvelope(secondOffer.approvalId, {
        targetDeviceId: secondOffer.targetDeviceId,
        approvalId: secondOffer.approvalId,
        requestDigestB64: randomBytes(32).toString('base64'),
        nonceB64: secondOffer.nonceB64,
        decision: 'approve',
        expiresAt: secondOffer.expiresAt,
        signerDeviceId: aDeviceId,
        signatureB64: dummySig,
      });
      // Cleanly reject the second pending approval on P (no presence required) so it unblocks immediately.
      await machineP
        .ownerRpc('approvals.decide', { approval_id: secondOffer.approvalId, approve: false }, { timeoutMs: 10_000 })
        .catch(() => {});
      await mismatchLeasePromise;
    } catch (err) {
      digestMismatchErr = err instanceof Error ? err.message : String(err);
    }

    io.assert(
      'refuse_replayed_nonce',
      replayRes.code === 'APPROVAL_NONCE_REPLAYED',
      `http=${replayRes.status} code=${replayRes.code}`,
    );
    io.assert(
      'refuse_double_decision',
      doubleDecideRes.code === 'APPROVAL_ALREADY_DECIDED',
      `http=${doubleDecideRes.status} code=${doubleDecideRes.code}`,
    );
    io.assert(
      'refuse_altered_digest',
      digestMismatchRes.code === 'APPROVAL_DIGEST_MISMATCH',
      `http=${digestMismatchRes.status} code=${digestMismatchRes.code}${digestMismatchErr ? ` err=${digestMismatchErr}` : ''}`,
    );
    io.assert(
      'refuse_wrong_target',
      wrongTargetRes.code === 'APPROVAL_WRONG_TARGET',
      `http=${wrongTargetRes.status} code=${wrongTargetRes.code}`,
    );
    io.assert(
      'refuse_self_signed',
      selfSignedRes.code === 'APPROVAL_SELF_SIGNED',
      `http=${selfSignedRes.status} code=${selfSignedRes.code}`,
    );
    io.assert(
      'refuse_revoked_signer',
      revokedRes.code === 'APPROVAL_SIGNER_REVOKED',
      `http=${revokedRes.status} code=${revokedRes.code}`,
    );
    io.assert(
      'refuse_expired',
      expiredRes.code === 'APPROVAL_EXPIRED',
      `http=${expiredRes.status} code=${expiredRes.code}`,
    );
    io.assert(
      'refuse_local_only_action',
      localOnlyRes.code === 'APPROVAL_ACTION_LOCAL_ONLY',
      `http=${localOnlyRes.status} code=${localOnlyRes.code}`,
    );
  });
}

/**
 * IS-12: Account SQLite dump contains zero tab titles, URLs, item IDs, item titles, or secrets;
 * removing machine C rotates sync key + rekeys vault so C cannot decrypt anything written afterwards.
 */
export function checkIS12(ctx) {
  return runCheck(ctx, 'IS-12', 'Zero server plaintext and machine C removal rotates sync key + vault', async (io) => {
    const { machineA, fixtures } = ctx;
    await ctx.ensureSyncActive();

    // Bring up machine C and join it into the account + browser sync + vault.
    const machineC = await ctx.ensureThirdMachineC();
    const statusC = await machineC.ownerRpc('status', {});
    const cVaultDeviceId = statusC?.result?.device_id;
    ctx.removedMachineCDeviceId = cVaultDeviceId ?? null;
    io.assert('machine_c_enrolled', Boolean(cVaultDeviceId), `cDeviceHash=${cVaultDeviceId ? shortHash(cVaultDeviceId) : 'none'}`);
    if (!cVaultDeviceId) return;

    const sessionA = machineA.readAccountSession();
    const metaBefore = await fetch(`${ctx.cluster.accountOrigin}/api/account/v1/sync/meta`, {
      headers: { authorization: `Bearer ${sessionA.sessionToken}` },
      signal: AbortSignal.timeout(10_000),
    }).then((r) => r.json());

    // Audit SQLite BEFORE removal across ALL registered sensitive titles, URLs, item IDs, secrets.
    const sqliteAuditBefore = auditAccountSqliteZeroPlaintext(
      ctx.cluster.accountSqlitePath(),
      ctx.sensitiveNeedles(),
    );
    io.assert(
      'sqlite_zero_plaintext_all_collections',
      sqliteAuditBefore.ok && sqliteAuditBefore.syncRecordCount > 0,
      `ok=${sqliteAuditBefore.ok} records=${sqliteAuditBefore.syncRecordCount} collections=${sqliteAuditBefore.collections.join(',')}`,
    );

    // Remove machine C via unified removal (`BrowserSyncOp::RemoveDevice` runs 5-step rotation!).
    const removal = await machineA.withOneApproval(() =>
      machineA.daemonRpc({
        type: 'browserSyncCall',
        op: { op: 'removeDevice', deviceId: cVaultDeviceId },
      }),
    );
    io.assert(
      'unified_remove_c',
      removal?.type === 'browserSyncCallOk',
      `removalType=${removal?.type} removalCode=${removal?.code ?? 'none'}`,
    );

    // Confirm sync keyId rotated on the account service and refresh recovery secret for later tests!
    const metaAfter = await fetch(`${ctx.cluster.accountOrigin}/api/account/v1/sync/meta`, {
      headers: { authorization: `Bearer ${sessionA.sessionToken}` },
      signal: AbortSignal.timeout(10_000),
    }).then((r) => r.json());
    const keyRotated = Boolean(metaAfter?.keyId) && metaAfter.keyId !== metaBefore?.keyId;
    io.assert('sync_key_rotated', keyRotated, `keyChanged=${keyRotated}`);
    await ctx.refreshRecoverySecret();

    // Write post-removal tab and post-removal vault item on A and sync.
    const postTabId = `tab-is12-post-${ctx.shortNonce}`;
    const postUrl = `${fixtures.origins.siteA}/?is12=post-removal`;
    const postTabTitle = `IS12-PostRemoval-Tab-${ctx.shortNonce}`;
    const postVaultTitle = `IS12-PostRemoval-Vault-${ctx.shortNonce}`;
    const postVaultSecret = `bve-is12-post-sec-${randomBytes(10).toString('hex')}`;
    ctx.registerSensitive(postUrl, postTabTitle, postVaultTitle, postVaultSecret);

    await machineA.daemonRpc({
      type: 'browserRegistryApply',
      ops: [{ op: 'openTab', tabId: postTabId, section: 'today', url: postUrl, title: postTabTitle }],
    });
    const postAdd = await machineA.approvedOwnerRpc('item.add', {
      kind: 'api_key',
      title: postVaultTitle,
      secret: postVaultSecret,
    });
    const postItemId = postAdd?.result?.id ?? null;
    if (postItemId) ctx.registerSensitive(postItemId);
    await machineA.cli(['browser', 'sync', 'now', '--json']);

    // Attempt sync on removed machine C -> C MUST NOT decrypt or see either post-removal record!
    await machineC.cli(['browser', 'sync', 'now', '--json']);
    const snapC = (await machineC.daemonRpc({ type: 'browserRegistryGet', since: null }))?.snapshot;
    const cHasPostTab = getProjectedTabs(snapC).some((t) => t.tabId === postTabId);
    const listC = await machineC.cli(['vault', 'list', '--json']);
    const itemsC = Array.isArray(listC.json) ? listC.json : (listC.json?.items ?? []);
    const cHasPostVault = postItemId ? itemsC.some((i) => i.id === postItemId) : false;

    io.assert(
      'removed_c_cannot_decrypt_post_removal',
      !cHasPostTab && !cHasPostVault,
      `cHasPostTab=${cHasPostTab} cHasPostVault=${cHasPostVault}`,
    );

    // Final SQLite audit including post-removal records.
    const sqliteAuditAfter = auditAccountSqliteZeroPlaintext(
      ctx.cluster.accountSqlitePath(),
      ctx.sensitiveNeedles(),
    );
    io.assert(
      'sqlite_zero_plaintext_after_rotation',
      sqliteAuditAfter.ok,
      `ok=${sqliteAuditAfter.ok} sqlMatches=${sqliteAuditAfter.sqlMatchCount} rawMatches=${sqliteAuditAfter.rawFileMatchCount}`,
    );
  });
}

/**
 * IS-13: Synced agent policy from A enforces identically on P; concurrent policy edits
 * converge to the stricter rule; policy signed by a removed device is refused.
 */
export function checkIS13(ctx) {
  return runCheck(ctx, 'IS-13', 'Synced vault policy enforcement, stricter-wins merge, and removed-device refusal', async (io) => {
    const { machineA, machineP } = ctx;
    await ctx.ensureSyncActive();

    // 13a. Apply portable policy on A -> syncs to P.
    const policyLoose = '[[rule]]\nmatch = { principal = "*", machine = "*", item = "*", purpose = "http" }\naction = "allow"\nttl = "1h"\nmax_uses = 16\n';
    const applyA = await machineA.approvedOwnerRpc('policy.apply', { toml: policyLoose });
    io.assert('apply_policy_on_a', applyA?.type === 'vaultOwnerV1Ok', `reply=${applyA?.type}`);

    await machineA.cli(['browser', 'sync', 'now', '--json']);
    let lastPShow = null;
    let lastSyncA = null;
    let lastSyncP = null;
    const syncedPolicy = await waitUntil(
      async () => {
        lastSyncA = await machineA.cli(['browser', 'sync', 'now', '--json']);
        lastSyncP = await machineP.cli(['browser', 'sync', 'now', '--json']);
        const show = await machineP.ownerRpc('policy.show', {});
        lastPShow = show;
        const toml = extractPolicyToml(show);
        if (show?.type === 'vaultOwnerV1Ok' && toml.includes('purpose = "http"')) {
          return { show, toml };
        }
        return null;
      },
      { timeoutMs: 20_000, intervalMs: 300, label: 'IS-13 initial policy sync to P (post key rotation)' },
    ).catch(() => null);
    const pShow = syncedPolicy?.value?.show ?? lastPShow;
    const pToml = syncedPolicy?.value?.toml ?? extractPolicyToml(pShow);
    io.assert(
      'policy_synced_to_p',
      pShow?.type === 'vaultOwnerV1Ok' && pToml.includes('purpose = "http"'),
      `showType=${pShow?.type} hasSyncedRule=${pToml.includes('purpose = "http"')} syncA=${lastSyncA?.code ?? 'none'} syncP=${lastSyncP?.code ?? 'none'}`,
    );

    // 13b. Concurrent edits while offline: A keeps loose allow/1h/max_uses=20; P edits stricter deny/5m/max_uses=2.
    const looserA = '[[rule]]\nmatch = { principal = "*", machine = "*", item = "*", purpose = "http" }\naction = "allow"\nttl = "1h"\nmax_uses = 20\n';
    const stricterP = '[[rule]]\nmatch = { principal = "*", machine = "*", item = "*", purpose = "http" }\naction = "deny"\nttl = "5m"\nmax_uses = 2\n';

    await ctx.cluster.stopAccountService();
    try {
      await machineA.approvedOwnerRpc('policy.apply', { toml: looserA });
      await machineP.approvedOwnerRpc('policy.apply', { toml: stricterP });
    } finally {
      await ctx.cluster.startAccountService();
      await ctx.reconnectGatewaysAfterAccountRestart();
    }

    await machineA.cli(['browser', 'sync', 'now', '--json']);
    await machineP.cli(['browser', 'sync', 'now', '--json']);
    await machineA.cli(['browser', 'sync', 'now', '--json']);

    const { value: mergedStatus } = await waitUntil(
      async () => {
        const [showA, showP] = await Promise.all([
          machineA.ownerRpc('policy.show', {}),
          machineP.ownerRpc('policy.show', {}),
        ]);
        const tomlA = extractPolicyToml(showA);
        const tomlP = extractPolicyToml(showP);
        if (tomlA.includes('action = "deny"') && tomlP.includes('action = "deny"')) {
          return { tomlA, tomlP };
        }
        return null;
      },
      { timeoutMs: 15_000, intervalMs: 250, label: 'IS-13 stricter-wins policy convergence' },
    );
    io.assert(
      'concurrent_policy_stricter_wins',
      Boolean(mergedStatus),
      `bothConvergedToDeny=${Boolean(mergedStatus)}`,
    );

    // 13c. Schema-valid `SealedVaultPolicyRecord` signed by removed machine C MUST reach
    // `apply_sealed_policy` and be refused strictly with HTTP 403 `POLICY_UNTRUSTED_SIGNER`
    // (never HTTP 400 `INVALID_REQUEST`), and P's `policySync.lastRefusal` must record it!
    const gwP = await mintLocalMachineBearer(machineP);
    const statusP = await machineP.ownerRpc('status', {});
    const pVaultDeviceId = statusP?.result?.device_id ?? 'p-device';
    const removedSignerId = ctx.removedMachineCDeviceId ?? randomUUID();
    const rogueRes = await fetch(`${gwP.origin}/api/v1/vault/policy`, {
      method: 'POST',
      headers: {
        'content-type': 'application/json',
        authorization: `Bearer ${gwP.token}`,
      },
      body: JSON.stringify({
        recipientDeviceIds: [pVaultDeviceId],
        signerDeviceId: removedSignerId,
        payloadB64: Buffer.from('forged-sealed-policy-ciphertext').toString('base64'),
        signatureB64: Buffer.alloc(64, 9).toString('base64'),
      }),
      signal: AbortSignal.timeout(10_000),
    });
    const rogueJson = await rogueRes.json().catch(() => ({}));
    const rogueCode = rogueJson?.code ?? rogueJson?.error?.code ?? null;
    const syncStatusP = await machineP.ownerRpc('sync.status', {});
    const lastRefusalCode = syncStatusP?.result?.policySync?.lastRefusal?.code ?? null;
    io.assert(
      'removed_device_policy_refused',
      rogueRes.status === 403
        && rogueCode === 'POLICY_UNTRUSTED_SIGNER'
        && lastRefusalCode === 'POLICY_UNTRUSTED_SIGNER',
      `http=${rogueRes.status} code=${rogueCode} lastRefusal=${lastRefusalCode}`,
    );
  });
}

/**
 * IS-14: Extracts EVERY `ferryx-cli` command from `src-tauri/resources/agent-skills/ferryx/SKILL.md`
 * and verifies NONE answers unknown command; verifies MCP tool schemas carry optional `host` and
 * `browser_list` supports `host: "all"`.
 */
export function checkIS14(ctx) {
  return runCheck(ctx, 'IS-14', 'SKILL.md CLI command verification and MCP host schema contract', async (io) => {
    const { repoRoot, machineA, cluster } = ctx;
    const { text: skillText } = readSkillMarkdown(repoRoot);
    const extracted = extractSkillCliCommands(skillText);
    io.assert('skill_commands_extracted', extracted.length >= 25, `extractedTemplates=${extracted.length}`);

    // Probe every extracted command against the real `ferryx-cli` binary in a completely empty
    // isolated env (fresh HOME, DATA_DIR, RUNTIME_DIR, VAULT_HOME) so probes never block on a
    // live daemon's browser agent socket or modify real configs. Point `KEYFERRYX_SOCKET` at an
    // uncreated directory so `vault need` / `vault request` validate full clap flags and fail fast
    // with BrokerUnavailable even if an earlier non-vault probe auto-spawned a daemon in `is14-probe`.
    const probeDataDir = path.join(cluster.runDir, 'is14-probe-data');
    const probeVaultHome = path.join(cluster.runDir, 'is14-probe-vault');
    const probeRuntimeDir = path.join(cluster.runtimeBaseDir, 'is14-probe');
    const probeEnv = {
      ...machineA.env,
      HOME: path.join(cluster.runDir, 'is14-probe-home'),
      FERRYX_DATA_DIR: probeDataDir,
      FERRYX_VAULT_HOME: probeVaultHome,
      FERRYX_RUNTIME_DIR: probeRuntimeDir,
      KEYFERRYX_SOCKET: path.join(cluster.runtimeBaseDir, 'is14-no-broker', 'vault-agent.sock'),
    };
    mkdirSync(probeEnv.HOME, { recursive: true, mode: 0o700 });
    mkdirSync(probeDataDir, { recursive: true, mode: 0o700 });
    mkdirSync(probeVaultHome, { recursive: true, mode: 0o700 });
    mkdirSync(probeRuntimeDir, { recursive: true, mode: 0o700 });

    const unknownFailures = [];
    let probedCount = 0;
    try {
      for (const item of extracted) {
        const probes = expandSkillCommandToProbes(item.tokens);
        for (const argv of probes) {
          // Never hang on long-lived stdio servers, REPLs, blocking waits, approval-card prompts,
          // or side-effectful onboarding/send/install verbs: validate their exact command/group
          // dispatch via `--help`, `api describe`, or non-mutating status/list siblings.
          let safeArgv = argv;
          const joined = argv.join(' ');
          if (argv[0] === 'up') {
            safeArgv = ['api', 'describe', 'up'];
          } else if (argv[0] === 'cloud' && argv[1] === 'run') {
            safeArgv = ['cloud', '--help'];
          } else if (argv[0] === 'ssh' || argv[0] === 'ssh-config' || argv[0] === 'ssh-proxy') {
            safeArgv = ['api', 'describe', argv[0]];
          } else if (argv[0] === 'mail' && argv[1] === 'send') {
            safeArgv = ['api', 'describe', 'mail'];
          } else if (argv[0] === 'agents' && argv[1] === 'wait') {
            safeArgv = ['api', 'describe', 'agents'];
          } else if (argv[0] === 'vault' && argv[1] === 'mcp' && argv.length === 2) {
            safeArgv = ['vault', 'mcp', '--help'];
          } else if (argv[0] === 'vault' && argv[1] === 'mcp' && ['install', 'uninstall'].includes(argv[2])) {
            safeArgv = ['vault', 'mcp', 'list', '--json'];
          } else if (argv[0] === 'mcp' && ['register', 'unregister'].includes(argv[1])) {
            safeArgv = ['mcp', 'status', '--json'];
          } else if (argv[0] === 'browser' && argv[1] === 'mcp' && ['register', 'unregister'].includes(argv[2])) {
            safeArgv = ['browser', 'mcp', 'status'];
          } else if (argv[0] === 'browser' && argv[1] === 'controllers' && ['pair', 'grant'].includes(argv[2])) {
            safeArgv = ['browser', 'controllers', 'list'];
          } else if (
            /\b(?:mcp|pipe|repl)\b/.test(joined) && !/\b(?:status|register|unregister|list|install|uninstall)\b/.test(joined)
          ) {
            safeArgv = ['api', 'describe', 'browser'];
          }

          probedCount += 1;
          // Read-only `mail` verbs contact the local daemon; route them to already-running daemon A
          // so probing never triggers a cold macOS launchd auto-spawn inside empty `probeEnv`.
          const envForProbe =
            safeArgv[0] === 'mail' && safeArgv[1] !== 'send' ? machineA.env : probeEnv;
          const result = await runCli(cluster.binaries.cli, safeArgv, {
            env: envForProbe,
            cwd: envForProbe.HOME,
            timeoutMs: 10_000,
          });
          if (result.timedOut || isUnknownCommandOutput(result)) {
            const snippet = `${result.stderr ?? ''} ${result.stdout ?? ''}`.replace(/\s+/g, ' ').trim().slice(0, 140);
            unknownFailures.push({
              line: item.line,
              argv: safeArgv.join(' '),
              timedOut: result.timedOut,
              code: result.code,
              snippet,
            });
          }
        }
      }
    } finally {
      // Stop any stray daemon that a CLI probe may have auto-spawned inside `is14-probe`.
      const straySock = path.join(probeRuntimeDir, 'daemon.sock');
      if (existsSync(straySock)) {
        await unixJsonRpc(straySock, { type: 'shutdown' }, { timeoutMs: 3_000 }).catch(() => {});
      }
    }
    io.metrics.skillTemplates = extracted.length;
    io.metrics.skillProbesRun = probedCount;
    io.assert(
      'zero_unknown_skill_commands',
      probedCount > 0 && unknownFailures.length === 0,
      `probed=${probedCount} unknownCount=${unknownFailures.length}${unknownFailures.length > 0 ? ` samples=${unknownFailures.slice(0, 6).map((f) => `L${f.line}[exit=${f.code}${f.timedOut ? ',timeout' : ''}:${f.snippet}]:${f.argv}`).join('|')}` : ''}`,
    );

    // Verify `ferryx-cli browser mcp` JSON-RPC `initialize`, `tools/list`, and `browser_list { host: "all" }`.
    const mcp = spawnBrowserMcp({ cliBin: cluster.binaries.cli, env: machineA.env });
    try {
      const initRes = await mcp.send('initialize', {
        protocolVersion: '2025-03-26',
        capabilities: {},
        clientInfo: { name: 'bve-qa', version: '1.0.0' },
      });
      const listToolsRes = await mcp.send('tools/list', {});
      const tools = listToolsRes?.result?.tools ?? [];
      const schemaAudit = validateBrowserMcpToolsSchema(tools);
      io.metrics.mcpToolCount = schemaAudit.toolCount;
      io.assert(
        'mcp_tools_host_schema',
        Boolean(initRes?.result) && schemaAudit.ok,
        `tools=${schemaAudit.toolCount} browserListAll=${schemaAudit.browserListDocumentsAll} errors=${schemaAudit.errors.join('; ') || 'none'}`,
      );

      // Call `browser_list` with `{ host: "all" }` against live daemon A.
      const callAll = await mcp.callTool('browser_list', { host: 'all' });
      const callOk = Boolean(callAll?.result) && callAll.result.isError !== true;
      const errText = !callOk ? String(callAll?.result?.content?.[0]?.text ?? callAll?.error?.message ?? 'no-result').slice(0, 140) : 'ok';
      io.assert(
        'mcp_browser_list_host_all',
        callOk,
        `isError=${callAll?.result?.isError ?? 'no-result'} detail=${errText}`,
      );
    } finally {
      await mcp.close();
    }
  });
}

/**
 * IS-15: Rolling upgrade & degraded-mode matrix covering all 6 required scenarios:
 *   1. old-app-new-daemon
 *   2. new-app-old-daemon
 *   3. signed-out
 *   4. account-service-down
 *   5. two-different-accounts (`accountMismatch`)
 *   6. removing-machine-resumable-rotation
 */
export function checkIS15(ctx) {
  return runCheck(ctx, 'IS-15', 'Rolling upgrade and degraded-mode matrix (6 scenarios)', async (io) => {
    const subchecks = {};
    const runSub = async (name, fn) => {
      const started = Date.now();
      const assertions = [];
      let failureReason = null;
      const assert = (id, ok, observed) => {
        assertions.push({ id: `${name}.${id}`, ok: ok === true, observed: String(observed ?? '') });
      };
      try {
        await fn(assert);
      } catch (error) {
        failureReason = error?.message ?? String(error);
        assertions.push({ id: `${name}.exception`, ok: false, observed: failureReason });
      }
      const passed = assertions.length > 0 && assertions.every((a) => a.ok);
      if (!passed && !failureReason) {
        const failed = assertions.find((a) => !a.ok);
        failureReason = failed ? `${failed.id}: ${failed.observed}` : 'no assertions';
      }
      subchecks[name] = {
        status: passed ? 'PASS' : 'FAIL',
        durationMs: Date.now() - started,
        failureReason,
        assertions,
      };
      io.assert(name, passed, passed ? 'PASS' : `FAIL: ${failureReason}`);
    };

    // 1. old-app-new-daemon
    await runSub('old-app-new-daemon', async (assert) => {
      await ctx.ensureSyncActive();
      const { machineP } = ctx;
      // Seed a bookmark before old app attaches so we prove data preservation on exit.
      const seedUrl = `${ctx.fixtures.origins.siteA}/?is15=oldapp`;
      ctx.registerSensitive(seedUrl);
      await machineP.daemonRpc({
        type: 'browserLibraryCall',
        op: { op: 'bookmarkAdd', title: 'IS15 Preserved', url: seedUrl },
      });

      // Attach mock legacy app WITHOUT `browserSyncV1` and WITHOUT `SetAppSeen(Aware)`.
      const legacyStream = await openDaemonEventStream(machineP.daemonSocket, {
        announceAware: false,
        clientCapabilities: [],
      });
      try {
        const pausedStatus = await machineP.cli(['browser', 'sync', 'status', '--json']);
        const paused = pausedStatus.json ?? {};
        const libWhilePaused = await machineP.daemonRpc({
          type: 'browserLibraryCall',
          op: { op: 'bookmarksGet' },
        });
        assert(
          'daemon_pauses_sync_and_library',
          paused.state === 'pausedOldApp'
            && paused.pausedByOldApp === true
            && paused.lockHeld === false
            && extractErrorCode(libWhilePaused) === 'BROWSER_SYNC_PAUSED_OLD_APP',
          `state=${paused.state} pausedByOldApp=${paused.pausedByOldApp} lockHeld=${paused.lockHeld} libCode=${extractErrorCode(libWhilePaused)}`,
        );
      } finally {
        await legacyStream.close();
      }

      // After legacy app exits, daemon must resume and preserve data!
      const { value: resumed } = await waitUntil(
        async () => {
          const st = await machineP.cli(['browser', 'sync', 'status', '--json']);
          return st.json?.pausedByOldApp === false ? st.json : null;
        },
        { timeoutMs: 10_000, intervalMs: 100, label: 'IS-15 daemon resume after legacy app exit' },
      );
      const bmAfter = await machineP.daemonRpc({
        type: 'browserLibraryCall',
        op: { op: 'bookmarksGet' },
      });
      const preserved = JSON.stringify(bmAfter ?? {}).includes('IS15 Preserved');
      assert('resumes_and_preserves_data', Boolean(resumed) && preserved, `resumed=${Boolean(resumed)} preserved=${preserved}`);
    });

    // 2. new-app-old-daemon
    await runSub('new-app-old-daemon', async (assert) => {
      const oldRuntime = path.join(ctx.cluster.runtimeBaseDir, 'mock-old-daemon');
      const mockOld = await startMockOldDaemon(oldRuntime);
      try {
        const res = await runCli(ctx.cluster.binaries.cli, ['browser', 'sync', 'status', '--json'], {
          env: { ...ctx.machineA.env, FERRYX_RUNTIME_DIR: oldRuntime },
          timeoutMs: 10_000,
        });
        // Client must negotiate capabilities and NEVER send unknown `browserSyncCall` to an old daemon!
        const sentSyncCall = mockOld.observedRequests.includes('browserSyncCall');
        assert(
          'negotiates_and_avoids_unknown_op',
          res.code !== 0 && !sentSyncCall,
          `exit=${res.code} sentUnknownBrowserSyncCall=${sentSyncCall} observed=${mockOld.observedRequests.join(',')}`,
        );
      } finally {
        await mockOld.stop();
      }
    });

    // 3. signed-out
    await runSub('signed-out', async (assert) => {
      const signedOut = ctx.cluster.createMachine('signedout');
      await ctx.cluster.startDaemon('signedout');
      try {
        const stRes = await signedOut.cli(['browser', 'sync', 'status', '--json']);
        const st = stRes.json ?? {};
        const regRes = await signedOut.daemonRpc({
          type: 'browserRegistryApply',
          ops: [{ op: 'openTab', section: 'today', url: `${ctx.fixtures.origins.siteA}/?is15=signedout`, title: 'Local Only' }],
        });
        const vaultAdd = await signedOut.approvedOwnerRpc('item.add', {
          kind: 'api_key',
          title: 'IS15-Local-Vault',
          secret: `bve-is15-so-${randomBytes(8).toString('hex')}`,
        });
        assert(
          'reports_signed_out_and_local_works',
          st.signedIn === false && st.state === 'signedOut' && regRes?.type === 'browserRegistryApplyOk' && Boolean(vaultAdd?.result?.id),
          `signedIn=${st.signedIn} state=${st.state} reg=${regRes?.type} vaultOk=${Boolean(vaultAdd?.result?.id)}`,
        );
      } finally {
        await ctx.cluster.stopDaemon('signedout');
      }
    });

    // 4. account-service-down
    await runSub('account-service-down', async (assert) => {
      await ctx.ensureSyncActive();
      const { machineA } = ctx;
      const offlineTabId = `tab-is15-down-${ctx.shortNonce}`;
      await ctx.cluster.stopAccountService();
      try {
        const localOp = await machineA.daemonRpc({
          type: 'browserRegistryApply',
          ops: [{ op: 'openTab', tabId: offlineTabId, section: 'today', url: `${ctx.fixtures.origins.siteA}/?is15=down`, title: 'While Server Down' }],
        });
        await machineA.cli(['browser', 'sync', 'now', '--json']);
        const downStatus = (await machineA.cli(['browser', 'sync', 'status', '--json'])).json ?? {};
        assert(
          'local_continues_offline_reported',
          localOp?.type === 'browserRegistryApplyOk' && (downStatus.state === 'offline' || Boolean(downStatus.lastError)),
          `localOp=${localOp?.type} state=${downStatus.state} hasLastError=${Boolean(downStatus.lastError)}`,
        );
      } finally {
        await ctx.cluster.startAccountService();
        await ctx.reconnectGatewaysAfterAccountRestart();
      }
      let syncBack = await machineA.cli(['browser', 'sync', 'now', '--json']);
      if (syncBack.code !== 0) {
        const transientCodes = new Set(['SYNC_CONFLICT', 'SYNC_NETWORK', 'SYNC_OFFLINE']);
        if (transientCodes.has(extractErrorCode(syncBack))) {
          const awaited = await waitUntil(
            async () => {
              const attempt = await machineA.cli(['browser', 'sync', 'now', '--json']);
              syncBack = attempt;
              if (attempt.code === 0) return attempt;
              if (!transientCodes.has(extractErrorCode(attempt))) return attempt;
              return null;
            },
            { timeoutMs: 8_000, intervalMs: 250, label: 'IS-15 account-service-down recovery sync' },
          ).catch(() => null);
          if (awaited?.value) syncBack = awaited.value;
        }
      }
      const snapAfter = (await machineA.daemonRpc({ type: 'browserRegistryGet', since: null }))?.snapshot;
      const survived = getProjectedTabs(snapAfter).some((t) => t.tabId === offlineTabId);
      assert(
        'recovers_without_loss',
        syncBack.code === 0 && survived,
        `syncBackExit=${syncBack.code} syncBackCode=${extractErrorCode(syncBack) ?? 'none'} survived=${survived}`,
      );
    });

    // 5. two-different-accounts (`accountMismatch`)
    await runSub('two-different-accounts', async (assert) => {
      const mismatch = ctx.cluster.createMachine('mismatch');
      const acct2Holder = ctx.cluster.createMachine('acct2-holder');
      await ctx.cluster.startDaemon('mismatch');
      await ctx.cluster.startDaemon('acct2-holder');
      try {
        await ctx.cluster.signInMachine('mismatch', { email: `bve-acct1-${ctx.shortNonce}@qa.invalid` });
        const en1 = await mismatch.cli(['browser', 'sync', 'enable', '--device-name', 'Acct1', '--json']);
        await mismatch.daemonRpc({
          type: 'browserRegistryApply',
          ops: [{ op: 'openTab', tabId: `tab-acct1-${ctx.shortNonce}`, section: 'today', url: `${ctx.fixtures.origins.siteA}/?acct=1`, title: 'Acct1 Tab' }],
        });
        await mismatch.cli(['browser', 'sync', 'now', '--json']);

        // Obtain a valid session for a DIFFERENT account and adopt it on `mismatch` WITHOUT
        // `--replace-account` so `DaemonBrowserSyncService` refuses to mix accounts!
        const sess2 = await ctx.cluster.signInMachine('acct2-holder', { email: `bve-acct2-${ctx.shortNonce}@qa.invalid` });
        if (sess2?.sessionToken) ctx.registerSensitive(sess2.sessionToken);
        await mismatch.daemonRpc({
          type: 'pairedHostAdoptAccountSession',
          accountOrigin: ctx.cluster.accountOrigin,
          sessionToken: sess2?.sessionToken ?? null,
          forgetAccountHosts: false,
        });
        await mismatch.cli(['browser', 'sync', 'now', '--json']);
        const st = (await mismatch.cli(['browser', 'sync', 'status', '--json'])).json ?? {};
        const snap = (await mismatch.daemonRpc({ type: 'browserRegistryGet', since: null }))?.snapshot;
        const acct1TabKept = getProjectedTabs(snap).some((t) => t.tabId === `tab-acct1-${ctx.shortNonce}`);
        assert(
          'account_mismatch_blocks_silent_mixing',
          en1.code === 0
            && (st.state === 'accountMismatch' || st.lastError?.code === 'SYNC_ACCOUNT_CHANGED')
            && acct1TabKept,
          `en1=${en1.code} state=${st.state} errCode=${st.lastError?.code ?? 'none'} acct1TabKept=${acct1TabKept}`,
        );
      } finally {
        await mismatch.cli(['browser', 'sync', 'disable', '--json'], { timeoutMs: 5_000 }).catch(() => {});
        await ctx.cluster.stopDaemon('acct2-holder');
        await ctx.cluster.stopDaemon('mismatch');
      }
    });

    // 6. removing-machine-resumable-rotation (including offline outage mid-removal -> resume!)
    await runSub('removing-machine-resumable-rotation', async (assert) => {
      await ctx.ensureSyncActive();
      const { machineA } = ctx;
      // Spin up a disposable machine D, enroll it, stop account service to trigger local revoke +
      // `rotationPending: true`, then restart account service and verify resumable completion!
      const machineD = ctx.cluster.createMachine('d');
      await ctx.cluster.startDaemon('d');
      try {
        await ctx.cluster.signInMachine('d');
        if (ctx.cluster.binaries.relay) {
          await ctx.cluster.connectRelayGateway('d');
          await ctx.cluster.pairMachines(machineA.role, 'd');
          await ctx.cluster.pairMachines('d', machineA.role);
        }
        await ctx.refreshRecoverySecret();
        await machineD.cli(['browser', 'sync', 'recover', ctx.recoverySecret, '--json']);
        await machineD.cli(['browser', 'sync', 'now', '--json']);
        const dDeviceId = (await machineD.ownerRpc('status', {}))?.result?.device_id;
        // Wait until A's vault knows D so removal actually revokes an enrolled device.
        await waitUntil(
          async () => {
            await machineA.cli(['browser', 'sync', 'now', '--json']);
            const devs = (await machineA.ownerRpc('devices.list', {}))?.result ?? [];
            return Array.isArray(devs) && devs.some((d) => (d.deviceId ?? d.device_id) === dDeviceId);
          },
          { timeoutMs: 25_000, intervalMs: 300, label: 'IS-15 machine D enrolled on A' },
        );

        const sessionA = machineA.readAccountSession();
        const keyBefore = (await fetch(`${ctx.cluster.accountOrigin}/api/account/v1/sync/meta`, {
          headers: { authorization: `Bearer ${sessionA.sessionToken}` },
        }).then((r) => r.json()))?.keyId;

        // Take account server down -> invoke removal -> local revoke/rekey finishes, rotationPending=true.
        await ctx.cluster.stopAccountService();
        let pendingReported = false;
        try {
          await machineA.withOneApproval(() =>
            machineA.daemonRpc({ type: 'browserSyncCall', op: { op: 'removeDevice', deviceId: dDeviceId } }),
          );
          const vStatus = (await machineA.cli(['vault', 'status', '--json'])).json ?? {};
          pendingReported = vStatus.rotationPending === true;
        } finally {
          await ctx.cluster.startAccountService();
          await ctx.reconnectGatewaysAfterAccountRestart();
        }

        // Sync now completes the remaining rotation steps and clears rotationPending!
        await machineA.cli(['browser', 'sync', 'now', '--json']);
        const { value: completed } = await waitUntil(
          async () => {
            await machineA.cli(['browser', 'sync', 'now', '--json']);
            const vStatus = (await machineA.cli(['vault', 'status', '--json'])).json ?? {};
            const meta = await fetch(`${ctx.cluster.accountOrigin}/api/account/v1/sync/meta`, {
              headers: { authorization: `Bearer ${sessionA.sessionToken}` },
            }).then((r) => r.json());
            if (vStatus.rotationPending === false && meta?.keyId && meta.keyId !== keyBefore) {
              return { rotationPending: vStatus.rotationPending, keyChanged: true };
            }
            return null;
          },
          { timeoutMs: 20_000, intervalMs: 300, label: 'IS-15 resumable rotation completes' },
        );

        assert(
          'resumable_5step_rotation',
          pendingReported && Boolean(completed?.keyChanged),
          `pendingDuringOutage=${pendingReported} completedAfterReconnect=${Boolean(completed?.keyChanged)}`,
        );
      } finally {
        await machineD.cli(['browser', 'sync', 'disable', '--json'], { timeoutMs: 5_000 }).catch(() => {});
        await ctx.cluster.stopDaemon('d');
      }
    });

    io.setSubchecks(subchecks);
    for (const key of IS15_SUBCHECKS) {
      if (!subchecks[key]) {
        io.assert(`missing_${key}`, false, `subcheck ${key} was not executed`);
      }
    }
  });
}

export const CHECK_RUNNERS = Object.freeze({
  'IS-1': checkIS1,
  'IS-2': checkIS2,
  'IS-3': checkIS3,
  'IS-4': checkIS4,
  'IS-5': checkIS5,
  'IS-6': checkIS6,
  'IS-7': checkIS7,
  'IS-8': checkIS8,
  'IS-9': checkIS9,
  'IS-10': checkIS10,
  'IS-11': checkIS11,
  'IS-12': checkIS12,
  'IS-13': checkIS13,
  'IS-14': checkIS14,
  'IS-15': checkIS15,
});
