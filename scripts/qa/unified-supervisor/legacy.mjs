// Scenario `legacy` (hardening plan B2): an isolated daemon whose hub was upgraded from an omo
// snapshot converts the legacy intake once at startup, keeps unadopted legacy lanes as history,
// and brings their work back only through an explicit adoption.
//
// Fixture: a runner-owned omo database holding historical closed, failed and blocked lanes, one
// safe lane (blocked, no pane), one lane in the device's leftover shape (blocked, the id of a pane
// that no longer runs, no legacy goal), a legacy Slack session with its transcript, and two cron
// jobs. `ferryx-cli hub migrate --from-omo` imports it into the isolated hub database before the
// daemon starts (the upgrade). The hub's mhc engine is a runner-owned wrapper that hides one
// required capability while `drop-capability` names it; only the hub generation restarts
// (`hub stop`/`hub start`), never the daemon, so every PTY survives.
//
// 1. Startup conversion: the hub generation records the legacy stop, then the unified open, once,
//    with the engine missing a capability (the conversion needs no engine). No lane is revived,
//    nothing is admitted and no worker starts. The legacy transcript stays readable.
// 2. Restart: the engine is restored by a hub generation restart; the new generation's
//    conversion records nothing more.
// 3. Adoption: one explicit adoption of the safe lane starts one worker; a retry is the same
//    goal. The stale-pane lane is adopted too: its dead pane is probed and detached, so it is not
//    refused as live. Historical lanes stay as they were.
// Cron jobs keep their row (payload, schedule, enabled) through every step. The hub database is
// only read, read-only. Legacy turns in flight at startup (pending, sent) need a live legacy pane
// and are covered by the hub tests (`supervisor::tests::cutover`).
import { mkdirSync, realpathSync, writeFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { HarnessError, POSIX } from './harness.mjs';

export const LEGACY_REQUIRED_ASSERTIONS = Object.freeze([
  'omo-snapshot-imported', 'setup-created-identity-project-and-host', 'workspace-registered', 'engine-degraded-missing-capability',
  'startup-converted-once', 'conversion-revived-no-lane', 'conversion-started-no-worker', 'conversion-admitted-nothing',
  'old-conversation-readable-without-capability',
  'engine-ready-after-restore', 'restart-converted-nothing-twice',
  'adoption-admitted-one-goal', 'adopted-worker-started-once', 'adoption-retry-is-duplicate', 'adoption-retry-started-nothing',
  'stale-pane-lane-adopted', 'historical-lanes-not-revived', 'old-transcript-not-learned',
  'cron-jobs-untouched',
]);

const SAFE_LANE = 'qa-legacy-safe';
const STALE_LANE = 'qa-legacy-stale-pane';
const STALE_PANE = 'qa-legacy-pane-gone';
const HISTORY = Object.freeze([['qa-legacy-closed', 'closed'], ['qa-legacy-failed', 'failed'], ['qa-legacy-blocked', 'blocked']]);
const SESSION_KEY = 'slack:CQALEGACY:1700000000.000100';
const REQUIREMENTS = Object.freeze([{ id: 'r1', text: 'result.txt contains exactly READY', verifier: 'verify.sh exits 0' }]);
const CONVERTED = Object.freeze(['legacy_intake_stopped', 'unified_intake_enabled']);

/** The runner-owned omo snapshot: legacy lanes, one Slack session with its transcript, cron. */
async function writeOmoSnapshot(path, { cwd, marker, transcriptMarker }) {
  let Database;
  try { ({ Database } = await import('bun:sqlite')); } catch {
    throw new HarnessError('SQLITE_UNAVAILABLE', 'the legacy scenario writes its omo snapshot with bun:sqlite; run the runner with bun');
  }
  mkdirSync(dirname(path), { recursive: true });
  const db = new Database(path, { create: true });
  try {
    db.exec(`CREATE TABLE lanes (key TEXT, title TEXT, lead_session_key TEXT, cwd TEXT, brief_path TEXT, session_key TEXT, omo_thread_id TEXT, status TEXT, done_signals TEXT, claim_evidence TEXT, claim_at TEXT, turns_run INTEGER, last_activity_at TEXT);
      CREATE TABLE sessions (session_key TEXT PRIMARY KEY, platform TEXT, guild_id TEXT, channel_id TEXT, thread_id TEXT, user_id TEXT, state_json TEXT, created_at TEXT, updated_at TEXT);
      CREATE TABLE messages (id TEXT PRIMARY KEY, session_key TEXT, role TEXT, content TEXT, metadata_json TEXT, created_at TEXT, sequence INTEGER);
      CREATE TABLE cron_jobs (id TEXT, session_key TEXT, expression TEXT, payload_json TEXT, enabled INTEGER, next_run_at TEXT, created_at TEXT);`);
    const lane = db.prepare('INSERT INTO lanes VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, NULL, NULL, 3, ?)');
    for (const [key, status] of HISTORY) lane.run(key, `History ${key}`, 'meta', cwd, '', 'meta', null, status, 'file marker', '2026-10-01T00:00:00Z');
    lane.run(SAFE_LANE, `Safe fixture ${marker}`, 'meta', cwd, '', 'meta', null, 'blocked', 'file marker', '2026-10-01T00:00:00Z');
    // The device's real leftover shape: blocked, the id of a pane that no longer runs, no goal.
    lane.run(STALE_LANE, `Stale pane fixture ${marker}`, 'meta', cwd, '', 'meta', STALE_PANE, 'blocked', 'file marker', '2026-10-01T00:00:00Z');
    db.prepare('INSERT INTO sessions VALUES (?, ?, NULL, ?, ?, ?, ?, ?, ?)').run(SESSION_KEY, 'slack', 'CQALEGACY', '1700000000.000100', 'UQAOWNER', '{}', '2026-10-01T00:00:00Z', '2026-10-01T00:00:00Z');
    const message = db.prepare('INSERT INTO messages VALUES (?, ?, ?, ?, ?, ?, ?)');
    message.run('qa-legacy-m1', SESSION_KEY, 'user', `Keep the ledger reconciled. ${transcriptMarker}`, '{}', '2026-10-01T00:00:00Z', 1);
    message.run('qa-legacy-m2', SESSION_KEY, 'assistant', 'Reconciled; three entries matched.', '{}', '2026-10-01T00:00:01Z', 2);
    const cron = db.prepare('INSERT INTO cron_jobs VALUES (?, NULL, ?, ?, ?, ?, ?)');
    // Never due during the run: the scheduler leaves both rows as imported.
    cron.run('qa-cron-brief', '0 9 * * *', JSON.stringify({ command: 'echo qa-cron-brief', deliver: 'local' }), 1, '2099-01-01T00:00:00Z', '2026-10-01T00:00:00Z');
    cron.run('qa-cron-paused', '0 10 * * *', JSON.stringify({ command: 'echo qa-cron-paused', deliver: 'local' }), 0, '2099-01-01T00:00:00Z', '2026-10-01T00:00:00Z');
  } finally {
    db.close();
  }
}

export async function runLegacy(ctx, deps) {
  if (!POSIX) throw new HarnessError('SCENARIO_PLATFORM_UNSUPPORTED', 'legacy needs the POSIX fixture worker shell and the capability-filter wrapper');
  const mhc = await import('./mhc.mjs');
  const { config } = ctx;
  const transcriptLines = [];
  const note = (line) => {
    const stamped = `${new Date().toISOString()} ${line}`;
    transcriptLines.push(stamped);
    ctx.evidence.appendText('b2-conversion.log', `${stamped}\n`);
    ctx.log(line);
  };
  const marker = `QA_LEGACY_SAFE_${ctx.runId}`;
  const transcriptMarker = `QA_LEGACY_TRANSCRIPT_${ctx.runId}`;
  const data = realpathSync(ctx.paths.data);
  const repo = join(data, 'ws', deps.project);
  const snapshot = join(data, 'omo', 'omon_gateway.db');
  await writeOmoSnapshot(snapshot, { cwd: repo, marker, transcriptMarker });
  note(`omo snapshot written at ${snapshot}: lanes ${HISTORY.map(([key, status]) => `${key}=${status}`).join(', ')}, ${SAFE_LANE}=blocked; session ${SESSION_KEY}; 2 cron jobs`);

  // The engine wrapper: the real mhc while drop-capability is empty, the capability filter
  // otherwise. Each engine launch reads the file; a hub restart relaunches the engine.
  const binDir = join(data, 'bin');
  mkdirSync(binDir, { recursive: true });
  const dropFile = join(binDir, 'mhc-drop-capability');
  const frames = join(binDir, 'mhc-filter-frames.jsonl');
  const wrapper = join(binDir, 'mhc-switchable');
  writeFileSync(dropFile, mhc.DROPPED_CAPABILITY);
  writeFileSync(wrapper, [
    '#!/bin/sh',
    `drop=$(cat ${deps.shellQuote(dropFile)} 2>/dev/null)`,
    `[ -z "$drop" ] && exec ${deps.shellQuote(config.mhcBin)} "$@"`,
    `UNIFIED_SUPERVISOR_MHC_REAL=${deps.shellQuote(config.mhcBin)}`,
    'UNIFIED_SUPERVISOR_MHC_DROP_CAPABILITY="$drop"',
    `UNIFIED_SUPERVISOR_MHC_FRAMES=${deps.shellQuote(frames)}`,
    'export UNIFIED_SUPERVISOR_MHC_REAL UNIFIED_SUPERVISOR_MHC_DROP_CAPABILITY UNIFIED_SUPERVISOR_MHC_FRAMES',
    `exec ${deps.shellQuote(process.execPath)} ${deps.shellQuote(mhc.MHC_FILTER)} "$@"`,
    '',
  ].join('\n'), { mode: 0o755 });

  const stub = await mhc.startProviderStub(ctx);
  try {
    let env = null;
    const h = await deps.supervisedHub(ctx, {
      workspaceId: 'qa-legacy',
      label: 'legacy',
      extraEnv: async (isolation) => {
        env = await mhc.prepareEngineEnv(ctx, { baseUrl: stub.baseUrl, mhcBin: wrapper, label: 'legacy', extra: isolation });
        // The upgrade: the omo snapshot is imported before the supervisor is set up and before
        // the daemon (and with it the hub) starts.
        const imported = await ctx.cli(['hub', 'migrate', '--from-omo', snapshot], { label: 'legacy-import', env, deadlineMs: 60_000 });
        const lanes = /^lanes (\d+)$/m.exec(imported.stdout ?? '')?.[1];
        ctx.assert('omo-snapshot-imported', imported.code === 0 && Number(lanes) === HISTORY.length + 2, { code: imported.code, stdout: imported.stdout, stderr: imported.stderr });
        note(`hub migrate --from-omo exited ${imported.code}; lanes ${lanes}`);
        return env;
      },
    });
    const { hub } = h;
    const hubDir = dirname(h.dbPath);
    const cronRows = () => hub.all('SELECT id, expression, payload_json, enabled, next_run_at FROM scheduled_jobs ORDER BY id');
    const laneRows = () => hub.all("SELECT key, status, omo_thread_id FROM lanes WHERE key NOT LIKE 'sv-%' ORDER BY key");
    const cronBefore = cronRows();
    const lanesBefore = laneRows();
    ctx.evidence.writeJson('legacy/imported.json', { cron: cronBefore, lanes: lanesBefore });
    const cronSnapshots = [{ step: 'imported', rows: cronBefore }];
    const conversionLog = () => hub.all('SELECT step FROM supervisor_cutover_log ORDER BY id').map((row) => row.step);
    let requestSeq = 0;
    const request = async (label, envelope) => {
      requestSeq += 1;
      const file = join(data, 'requests', `${String(requestSeq).padStart(2, '0')}-${label}.json`);
      mkdirSync(dirname(file), { recursive: true });
      writeFileSync(file, JSON.stringify(envelope));
      ctx.evidence.appendJsonl('legacy/envelopes.jsonl', { seq: requestSeq, label, envelope, at: new Date().toISOString() });
      const result = await ctx.cli(['supervisor', 'request', '--json', file], { label: `legacy-${label}`, env });
      note(`${label}: exit ${result.code} ${JSON.stringify(result.json?.code ? { code: result.json.code, status: result.json.status } : { outcome: result.json?.receipt?.outcome, goal: result.json?.receipt?.receipt?.goal_id, duplicate: result.json?.receipt?.duplicate })}`);
      return result;
    };
    const projectId = hub.one('SELECT project_id FROM supervisor_projects LIMIT 1')?.project_id ?? null;

    // 1. Startup conversion, with the engine missing a capability.
    const degraded = await mhc.awaitEngine(ctx, env, 'legacy-degraded', (json) => json?.engine?.state === 'degraded' && json?.hubOpen === true, 120_000);
    ctx.assert('engine-degraded-missing-capability', degraded?.engine?.faultCode === 'MHC_CAPABILITY_MISSING', degraded?.engine ?? null);
    const converted = await deps.waitForChange(ctx, 'startup conversion recorded', hubDir, () => {
      const log = conversionLog();
      return { done: log.length >= CONVERTED.length, log };
    }, 120_000);
    ctx.evidence.writeJson('legacy/conversion.json', converted);
    ctx.assert('startup-converted-once', JSON.stringify(converted.log) === JSON.stringify(CONVERTED)
      && hub.count("SELECT COUNT(*) AS n FROM supervisor_cutover WHERE legacy_intake = 'stopped' AND unified_intake = 'open'") === 1, converted);
    note(`startup conversion recorded: ${converted.log.join(', ')}`);
    // Startup reconciliation may clear the stale lane's dead pane id (it detaches, never revives):
    // statuses never change, and no other lane's pane does either.
    const shape = (rows) => JSON.stringify(rows.map((row) => [row.key, row.status, row.key === STALE_LANE ? null : row.omo_thread_id]));
    ctx.assert('conversion-revived-no-lane', shape(laneRows()) === shape(lanesBefore), { before: lanesBefore, after: laneRows() });
    ctx.assert('conversion-admitted-nothing', hub.count('SELECT COUNT(*) AS n FROM supervisor_goals') === 0
      && hub.count('SELECT COUNT(*) AS n FROM supervisor_dispatches') === 0, {});
    ctx.assert('conversion-started-no-worker', deps.readWorkerLogs(h.workerLogs).length === 0, {});
    // The hub's HTTP listener binds asynchronously after the hub opens.
    const bound = await deps.hubStatusUntil(ctx, env, 'legacy-http', { accept: (result) => result.code === 0 && result.json?.http?.bound === true });
    if (!bound.ok) throw new HarnessError('HUB_HTTP_UNBOUND', 'the hub HTTP listener did not bind', bound.result?.json ?? null);
    const addr = env.FERRYX_HUB_TRACKER_ADDR;
    let transcript = null;
    try {
      const response = await fetch(`http://${addr}/api/sessions/${encodeURIComponent(SESSION_KEY)}/messages`, { signal: ctx.signal });
      transcript = { status: response.status, body: await response.json() };
    } catch (error) { transcript = { error: String(error?.message ?? error) }; }
    ctx.evidence.writeJson('legacy/old-conversation.json', transcript);
    ctx.assert('old-conversation-readable-without-capability', transcript?.status === 200 && transcript.body?.total === 2
      && transcript.body.items?.[0]?.content?.includes(transcriptMarker), transcript);
    cronSnapshots.push({ step: 'converted', rows: cronRows() });

    // 2. Engine restored by a hub generation restart; the new generation converts nothing twice.
    writeFileSync(dropFile, '');
    if (!await deps.hubControl(ctx, env, 'stop', 'legacy-restore')) throw new HarnessError('HUB_CONTROL_FAILED', 'hub stop failed');
    if (!await deps.hubControl(ctx, env, 'start', 'legacy-restore')) throw new HarnessError('HUB_CONTROL_FAILED', 'hub start failed');
    const ready = await mhc.awaitEngine(ctx, env, 'legacy-ready', (json) => json?.engine?.state === 'ready' && json?.hubOpen === true, 120_000);
    ctx.assert('engine-ready-after-restore', ready?.engine?.state === 'ready', ready?.engine ?? null);
    ctx.assert('restart-converted-nothing-twice', JSON.stringify(conversionLog()) === JSON.stringify(CONVERTED), { log: conversionLog() });
    cronSnapshots.push({ step: 'restarted', rows: cronRows() });

    // 3. Explicit adoption: the safe lane once, then the stale-pane lane.
    const adoptEnvelope = (requestId, laneKey) => ({ requestId, projectId, action: 'adopt', payload: { laneKey, requirements: REQUIREMENTS } });
    const adopted = await request('adopt', adoptEnvelope(`qa-legacy-adopt-${ctx.runId}`, SAFE_LANE));
    const goalId = adopted.json?.receipt?.receipt?.goal_id ?? null;
    ctx.assert('adoption-admitted-one-goal', adopted.code === 0 && adopted.json?.receipt?.outcome === 'admitted' && adopted.json?.receipt?.duplicate === false
      && typeof goalId === 'string' && hub.count('SELECT COUNT(*) AS n FROM supervisor_goals') === 1, adopted.json);
    if (!goalId) throw new HarnessError('ADMISSION_FAILED', 'the adoption admitted no goal');
    const started = await deps.waitForChange(ctx, 'adopted run started', hubDir, () => {
      const rows = deps.goalRows(hub, goalId);
      return { done: rows.dispatches.some((row) => row.state === 'started') || deps.heldStates.has(rows.goal?.run_state), ...rows };
    }, 120_000);
    ctx.evidence.writeJson('legacy/adopted-goal.json', started);
    const deliveredOnce = deps.inputsWith(h.workerLogs, marker);
    ctx.assert('adopted-worker-started-once', started.goal?.run_state === 'running' && started.dispatches.length === 1
      && deliveredOnce.length === 1, { started, deliveredOnce });
    const retried = await request('adopt-retry', adoptEnvelope(`qa-legacy-adopt-retry-${ctx.runId}`, SAFE_LANE));
    ctx.assert('adoption-retry-is-duplicate', retried.code === 0 && retried.json?.receipt?.duplicate === true
      && retried.json?.receipt?.receipt?.goal_id === goalId, retried.json);
    ctx.assert('adoption-retry-started-nothing', hub.count('SELECT COUNT(*) AS n FROM supervisor_goals') === 1
      && hub.count('SELECT COUNT(*) AS n FROM supervisor_dispatches') === 1 && deps.inputsWith(h.workerLogs, marker).length === 1, {});
    const stale = await request('adopt-stale-pane', adoptEnvelope(`qa-legacy-adopt-stale-${ctx.runId}`, STALE_LANE));
    const staleRow = laneRows().find((row) => row.key === STALE_LANE) ?? null;
    ctx.assert('stale-pane-lane-adopted', stale.code === 0 && stale.json?.receipt?.outcome === 'admitted'
      && hub.count('SELECT COUNT(*) AS n FROM supervisor_goals WHERE lane_key = ?', STALE_LANE) === 1
      && staleRow?.omo_thread_id !== STALE_PANE, { reply: stale.json, lane: staleRow });
    const historical = laneRows().filter((row) => HISTORY.some(([key]) => key === row.key));
    ctx.assert('historical-lanes-not-revived', HISTORY.every(([key, status]) => historical.some((row) => row.key === key && row.status === status && row.omo_thread_id === null)), { historical });
    const learned = hub.count("SELECT COUNT(*) AS n FROM supervisor_memory_sources WHERE body LIKE ?", `%${transcriptMarker}%`);
    ctx.assert('old-transcript-not-learned', learned === 0, { learned });
    cronSnapshots.push({ step: 'adopted', rows: cronRows() });

    ctx.evidence.writeJson('legacy/cron.json', cronSnapshots);
    ctx.assert('cron-jobs-untouched', cronBefore.length === 2
      && cronSnapshots.every((snapshot) => JSON.stringify(snapshot.rows) === JSON.stringify(cronBefore)), { cronSnapshots });
  } finally {
    await stub.close();
    ctx.evidence.writeText('legacy/transcript.txt', `${transcriptLines.join('\n')}\n`);
  }
}
