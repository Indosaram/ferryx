// surfaces (plan task 14): one isolated daemon enrolled in a real self-hosted account and joined
// to its relay runs the unified supervisor; what it tells its clients (supervisorSnapshot, the
// desktop app's IPC request) must match the hub database's goal and revision at every step:
// running, waiting for an external event, paused and resumed by the owner. A second goal on a
// second project completes live: its requirement names a verifier Ferryx runs (verify.sh, as in
// autonomy), the hub's retained mhc engine on a loopback provider stub grades each settled run,
// the fixture worker's first turn fails the check and its corrective turn passes it.
//
// Every product effect goes through product surfaces: `ferryx-cli supervisor setup|request`,
// `ferryx-cli account login` (device authorization), the daemon socket the GUI uses (workspace,
// remote relay mode, pane write, snapshot) and the relay with its embedded account service (the
// file mailer's magic link is approved like a person would). The hub database is only read,
// read-only. No client window is rendered (see notCovered).
import { existsSync, mkdirSync, readdirSync, readFileSync, realpathSync, writeFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { HarnessError, isInside, POSIX } from './harness.mjs';
import { awaitEngine, prepareEngineEnv, startProviderStub } from './mhc.mjs';
// Live bindings of a module that imports this one: read inside functions only, never at load.
import {
  AUTONOMY_CONVERGED, AUTONOMY_VERIFY, CONVERGENCE_MARKER, DAEMON_PROTOCOL_VERSION, GATEWAY_PORT, HELD_STATES, WORKER, daemonExchange, freeLoopbackPort, onPath,
  openHubReader, portIsFree, promptTextOf, readWorkerLogs, shellQuote, waitForChange,
} from './scenarios.mjs';

const WORKSPACE_ID = 'qa-surfaces';
const PROJECT = 'qa-supervisor';
const REPO_IDENTITY = 'qa:qa-surfaces';
const FIXTURE_TEXT = 'Create result.txt containing READY. Run the verifier. Correct failures until it passes.';
const EVENT_KEY = 'qa-surfaces-release';
const STATE_DEADLINE_MS = 60_000;
// The completion leg: its own project and checkout, so the pane shell can start the
// multi-turn fixture worker for its lanes only (selected by the pane's working directory).
const COMPLETE_PROJECT = 'qa-complete';
const COMPLETE_WORK = Object.freeze({
  title: 'Write result.txt',
  instruction: 'Create result.txt containing READY. Run verify.sh. Correct failures until it passes.',
  requirements: [{ id: 'r1', text: 'result.txt contains exactly READY', verifier: 'verify.sh exits 0' }],
  operations: ['edit', 'test'],
});

// The loopback provider stub the hub's mhc engine grades with: it claims completion and cites
// the check Ferryx ran, so only that check decides (see autonomy in scenarios.mjs).
async function runSurfaces(ctx) {
  const stub = await startProviderStub(ctx, { answer: (json) => (promptTextOf(json).includes(CONVERGENCE_MARKER) ? AUTONOMY_CONVERGED : null) });
  try {
    return await runSurfacesWith(ctx, stub);
  } finally {
    await stub.close();
  }
}

async function runSurfacesWith(ctx, stub) {
  if (!POSIX) throw new HarnessError('SCENARIO_PLATFORM_UNSUPPORTED', 'surfaces runs the POSIX fixture worker pane; run it on Linux or macOS');
  const { config } = ctx;
  if (!config.ferryxRelay) throw new HarnessError('CONFIG_INVALID', 'surfaces needs ferryxRelay: the relay hosts the account service');
  const git = onPath('git');
  if (!git) throw new HarnessError('PREREQUISITE_MISSING', 'git is not on PATH; the fixture project is a git repository');
  if (!(await portIsFree(GATEWAY_PORT))) throw new HarnessError('PREREQUISITE_MISSING', `127.0.0.1:${GATEWAY_PORT} is in use; the isolated daemon's gateway must bind it`);

  const data = realpathSync(ctx.paths.data);
  const dbPath = join(data, 'hub', 'hub.sqlite');
  const socket = join(data, 'runtime', 'daemon.sock');
  for (const path of [dbPath, socket]) if (!isInside(path, data)) throw new HarnessError('PRODUCTION_PATH_REFUSED', `${path} is outside the run root`);
  const transcript = (line) => ctx.evidence.appendText('surfaces.log', `${new Date().toISOString()} ${line}\n`);
  const exchange = async (label, request, deadlineMs = 30_000) => {
    const frames = [{ type: 'handshake', version: DAEMON_PROTOCOL_VERSION }, request];
    const replies = await daemonExchange(socket, frames, deadlineMs);
    ctx.evidence.appendJsonl('socket.jsonl', { label, request, replies, at: new Date().toISOString() });
    return replies.at(-1) ?? null;
  };

  // 1. Fixture project, worker shell and workspace (as in admission).
  const workspaceRoot = join(data, 'ws');
  const repo = join(workspaceRoot, PROJECT);
  mkdirSync(repo, { recursive: true });
  // The completion project's checkout commits verify.sh, so every lane worktree has it.
  const completeRepo = join(workspaceRoot, COMPLETE_PROJECT);
  mkdirSync(completeRepo, { recursive: true });
  writeFileSync(join(completeRepo, 'verify.sh'), AUTONOMY_VERIFY, { mode: 0o755 });
  const gitArgs = ['-c', 'init.defaultBranch=main', '-c', 'user.name=qa', '-c', 'user.email=qa@example.invalid'];
  for (const [label, args] of [
    ['git-init', [...gitArgs, 'init', '-q', repo]], ['git-commit', [...gitArgs, '-C', repo, 'commit', '-q', '--allow-empty', '-m', 'qa fixture']],
    ['git-init-complete', [...gitArgs, 'init', '-q', completeRepo]], ['git-add-complete', [...gitArgs, '-C', completeRepo, 'add', 'verify.sh']],
    ['git-commit-complete', [...gitArgs, '-C', completeRepo, 'commit', '-q', '-m', 'qa fixture verifier']],
  ]) {
    const result = await ctx.run(label, git, args, { deadlineMs: 30_000 });
    if (result.code !== 0) throw new HarnessError('FIXTURE_FAILED', `${label} exited ${result.code}: ${result.stderr}`);
  }
  const workerLogs = join(data, 'workers');
  mkdirSync(workerLogs, { recursive: true });
  const shell = join(data, 'bin', 'qa-surfaces-shell');
  mkdirSync(dirname(shell), { recursive: true });
  // A pane in the completion project's checkout (or its lane worktree <repo>-lanes/<key>) runs
  // the multi-turn worker (autonomy's); every other pane the single-turn one.
  const node = shellQuote(process.execPath);
  writeFileSync(shell, `#!/bin/sh\ncase "$1" in\n  -*c*) shift; exec /bin/sh -c "$1" ;;\nesac\ncase "$(pwd -P)" in\n  */${COMPLETE_PROJECT}|*/${COMPLETE_PROJECT}/*|*/${COMPLETE_PROJECT}-lanes/*) exec ${node} ${shellQuote(WORKER)} ${shellQuote(workerLogs)} --multi-turn ;;\nesac\nexec ${node} ${shellQuote(WORKER)} ${shellQuote(workerLogs)}\n`, { mode: 0o755 });

  // 2. Relay with its embedded account service.
  const relayPort = await freeLoopbackPort();
  const origin = `http://127.0.0.1:${relayPort}`;
  const accountData = join(data, 'account');
  const mailDir = join(accountData, 'mail');
  mkdirSync(mailDir, { recursive: true, mode: 0o700 });
  const machineToken = `qa-${ctx.runId}-${relayPort}`;
  const relayEnv = ctx.productEnv({
    FERRYX_DEPLOYMENT_MODE: 'selfhost', FERRYX_RELAY_MACHINE_TOKENS: machineToken, FERRYX_ACCOUNT_DATA_DIR: accountData,
    FERRYX_ACCOUNT_ORIGIN: origin, FERRYX_ACCOUNT_RELAY_ORIGIN: origin, RUST_LOG: 'info',
  });
  const relayCursor = ctx.journal.cursor();
  const relay = await ctx.spawn('relay', config.ferryxRelay, ['--port', String(relayPort)], { env: relayEnv, cwd: data, graceMs: 5_000 });
  await ctx.waitFor('relay listening', (e) => e.source === 'relay' && (e.kind === 'stdout' || e.kind === 'stderr') && String(e.line ?? '').includes('ferryx-relay listening'), { after: relayCursor, deadlineMs: 30_000 });
  transcript(`relay pid=${relay.pid} origin=${origin}`);

  const mailFiles = () => (existsSync(mailDir) ? readdirSync(mailDir).filter((name) => name.startsWith('magic-link-')).sort() : []);
  // Subscribes to the mail directory before `trigger` runs, then returns the one new link.
  const nextMail = async (label, trigger) => {
    const before = new Set(mailFiles());
    const arrived = waitForChange(ctx, `${label} mail`, mailDir, () => {
      // A mail file appears before its link is written: wait for the link itself.
      const fresh = mailFiles().filter((name) => !before.has(name));
      const url = fresh.length > 0 ? readFileSync(join(mailDir, fresh[0]), 'utf8').trim() : '';
      return { done: url.length > 0, fresh, url };
    }, 60_000);
    arrived.catch(() => {});
    const triggered = await trigger();
    const { fresh, url } = await arrived;
    ctx.evidence.appendJsonl('mail.jsonl', { label, file: fresh[0], kind: url.includes('/device/approve') ? 'device-approve' : 'login', at: new Date().toISOString() });
    return { url, triggered };
  };

  // 3. Owner set-up, then the machine joins the account through device authorization.
  const email = `${config.ownerPrincipal.replace(/[^A-Za-z0-9._-]/g, '-')}@example.invalid`;
  // The hub's retained mhc engine on the loopback stub (it grades the completion leg's runs);
  // prepareEngineEnv also gives the hub HTTP listener a run-local port.
  const env = await prepareEngineEnv(ctx, { baseUrl: stub.baseUrl, mhcBin: config.mhcBin, label: 'surfaces', extra: {
    SHELL: shell, FERRYX_HUB_WORKSPACE: WORKSPACE_ID, OMON_LANE_AUTO_WORKTREE: '1',
    FERRYX_ALLOW_INSECURE_RELAY: '1', FERRYX_MACHINE_TOKEN: machineToken, FERRYX_RELAY_URL: origin, FERRYX_ACCOUNT_ORIGIN: origin,
  } });
  const setup = await ctx.cli(['supervisor', 'setup', '--owner', config.ownerPrincipal, '--project', PROJECT, '--repo-identity', REPO_IDENTITY,
    '--host', 'local', '--git-common-dir', realpathSync(join(repo, '.git')), '--json'], { label: 'supervisor-setup', env });
  if (setup.code !== 0 || !setup.json?.projectId) throw new HarnessError('SETUP_FAILED', `supervisor setup failed: ${setup.stdout} ${setup.stderr}`);
  const projectId = setup.json.projectId;
  const completeSetup = await ctx.cli(['supervisor', 'setup', '--owner', config.ownerPrincipal, '--project', COMPLETE_PROJECT, '--repo-identity', `qa:${COMPLETE_PROJECT}`,
    '--host', 'local', '--git-common-dir', realpathSync(join(completeRepo, '.git')), '--json'], { label: 'supervisor-setup-complete', env });
  if (completeSetup.code !== 0 || !completeSetup.json?.projectId) throw new HarnessError('SETUP_FAILED', `supervisor setup (completion project) failed: ${completeSetup.stdout} ${completeSetup.stderr}`);
  const completeProjectId = completeSetup.json.projectId;
  const loginCursor = ctx.journal.cursor();
  const { url: approveUrl } = await nextMail('device-login', async () => ctx.spawn('account-login', config.ferryxCli, ['account', 'login', '--email', email, '--origin', origin], { env, cwd: data, graceMs: 3_000 }));
  // Opening the emailed link only renders the confirmation page; approval is its form's POST.
  const approveTarget = new URL(approveUrl);
  const approved = await fetch(approveTarget.origin + approveTarget.pathname, {
    method: 'POST',
    headers: { 'content-type': 'application/x-www-form-urlencoded', accept: 'text/html' },
    body: approveTarget.searchParams.toString(),
    signal: ctx.signal,
  });
  const loginExit = await ctx.waitFor('account login exit', (e) => e.source === 'account-login' && e.kind === 'exit', { after: loginCursor, deadlineMs: 120_000 });
  ctx.assert('machine-enrolled-in-account', approved.status === 200 && loginExit.code === 0, { approveStatus: approved.status, exit: loginExit.code });

  // 4. The isolated daemon in relay mode with agent control on; the hub runs the dispatcher.
  const daemon = await ctx.startDaemon({ env, deadlineMs: 60_000 });
  const engine = await awaitEngine(ctx, env, 'surfaces-ready', (json) => json?.engine?.state === 'ready' && json?.hubOpen === true, 120_000);
  ctx.assert('engine-ready', engine?.engine?.state === 'ready', { engine });
  const registered = await exchange('register-workspace', { type: 'registerWorkspace', workspaceId: WORKSPACE_ID, repoRoot: realpathSync(workspaceRoot) });
  const control = await exchange('agent-control-on', { type: 'agentControlSettingsSet', enabled: true, excludedDeviceIds: [] });
  const daemonLog = join(env.FERRYX_DATA_DIR, 'logs', 'daemon.log');
  const connectedLines = () => (existsSync(daemonLog) ? readFileSync(daemonLog, 'utf8').split('\n').filter((line) => line.includes('relay control channel connected')).length : 0);
  const configured = await exchange('relay-mode', { type: 'remoteConfigure', config: { mode: 'relay', port: GATEWAY_PORT, allowControl: true, relayUrl: origin } });
  mkdirSync(dirname(daemonLog), { recursive: true });
  await waitForChange(ctx, 'relay control channel', dirname(daemonLog), () => ({ done: connectedLines() >= 1 }), 60_000);
  ctx.assert('daemon-reachable-through-relay', registered?.type === 'registerWorkspaceOk' && control?.type === 'agentControlSettingsOk' && configured?.type === 'remoteConfigureOk',
    { registered, control, configured });

  const hub = await openHubReader(dbPath);
  const goalRow = (goalId) => hub.one('SELECT run_state, revision FROM supervisor_goals WHERE goal_id = ?', goalId);
  const daemonGoal = async (label, goalId) => {
    const reply = await exchange(label, { type: 'supervisorSnapshot' });
    return reply?.snapshot?.supervisor?.goals?.find?.((goal) => goal.goalId === goalId) ?? null;
  };

  // One request of the owner, as the desktop app and the CLI send it.
  const request = async (label, envelope) => {
    const file = join(data, `${label}.json`);
    writeFileSync(file, JSON.stringify(envelope));
    return ctx.cli(['supervisor', 'request', '--json', file], { label, env });
  };
  const reached = (goalId, state) => waitForChange(ctx, `goal ${state}`, dirname(dbPath), () => {
    const row = goalRow(goalId);
    return { done: row?.run_state === state, row };
  }, STATE_DEADLINE_MS);
  const viewOf = async (goalId, state) => ({ hub: goalRow(goalId), daemon: await daemonGoal(`snapshot-${state}`, goalId) });
  const same = (view, state) => view.hub?.run_state === state && view.daemon?.runState === state && view.daemon.revision === view.hub.revision;

  try {
    // 5. Submit.
    const submitted = await request('submit', { requestId: `qa-surfaces-${ctx.runId}`, projectId, action: 'submit', payload: { request: FIXTURE_TEXT } });
    const goalId = submitted.json?.receipt?.receipt?.goal_id ?? null;
    const requestRow = goalId ? hub.one('SELECT goal_id, body FROM supervisor_requests WHERE goal_id = ?', goalId) : null;
    ctx.assert('submit-receipt-names-the-backend-goal', submitted.code === 0 && submitted.json?.receipt?.outcome === 'admitted' && typeof goalId === 'string'
      && requestRow?.goal_id === goalId && requestRow?.body === FIXTURE_TEXT, { code: submitted.code, json: submitted.json, requestRow });
    if (!goalId) throw new HarnessError('ADMISSION_FAILED', 'the submit returned no goal');
    transcript(`goal=${goalId}`);

    // 6. The dispatcher starts the fixture worker; the daemon shows running at the hub revision.
    await reached(goalId, 'running');
    const running = await viewOf(goalId, 'running');
    ctx.assert('running-same-goal-and-revision-in-the-snapshot', same(running, 'running'), running);

    // 7. Waiting: the owner adds an external-event dependency, the worker's turn ends (its pane
    //    reports idle), and the scheduler moves the goal to waiting_event by itself.
    const depended = await request('depend', { requestId: `qa-depend-${ctx.runId}`, projectId, goalId, expectedRevision: running.hub.revision, action: 'depend', payload: { eventKey: EVENT_KEY } });
    const session = hub.one('SELECT provider_session_id FROM supervisor_execution_bindings WHERE goal_id = ?', goalId)?.provider_session_id ?? null;
    if (depended.code !== 0 || !session) throw new HarnessError('FIXTURE_FAILED', `depend or binding failed: ${JSON.stringify({ code: depended.code, json: depended.json, session })}`);
    await exchange('pane-settle', { type: 'write', sessionId: session, data: Buffer.from('QA-SETTLE\n').toString('base64') });
    await reached(goalId, 'waiting_event');
    const waiting = await viewOf(goalId, 'waiting');
    ctx.assert('waiting-reached-the-snapshot-without-an-owner-action', same(waiting, 'waiting_event') && JSON.stringify(waiting.daemon).includes(EVENT_KEY), waiting);

    // 8. Pause, then resume: the goal returns to the state the pause interrupted. Only an owner
    //    hold bumps the revision (transition_goal_in), so the resumed revision is the paused one.
    const pauseReply = await request('pause', { requestId: `qa-pause-${ctx.runId}`, projectId, goalId, expectedRevision: waiting.hub.revision, action: 'pause', payload: { reason: 'qa pause' } });
    const paused = await viewOf(goalId, 'paused');
    ctx.assert('pause-in-the-snapshot-at-the-next-revision', pauseReply.code === 0 && same(paused, 'paused') && paused.hub.revision === waiting.hub.revision + 1, { json: pauseReply.json, paused });
    const resumeReply = await request('resume', { requestId: `qa-resume-${ctx.runId}`, projectId, goalId, expectedRevision: paused.hub.revision, action: 'resume', payload: {} });
    const resumed = await viewOf(goalId, 'resumed');
    ctx.assert('resume-returns-to-waiting-at-the-same-revision', resumeReply.code === 0 && same(resumed, 'waiting_event') && resumed.hub.revision === paused.hub.revision, { json: resumeReply.json, resumed });

    // 9. Completed, live: the owner submits a goal whose requirement names verify.sh to the
    //    completion project. Nobody acts again: the hub grades each settled run on mhc and runs
    //    verify.sh itself; the worker's first turn fails it, its corrective turn passes it and
    //    the goal completes.
    const completeEnvelope = { requestId: `qa-surfaces-complete-${ctx.runId}`, projectId: completeProjectId, action: 'submit', payload: { request: COMPLETE_WORK.instruction, work: COMPLETE_WORK } };
    const completeSubmit = await request('submit-complete', completeEnvelope);
    const completeGoalId = completeSubmit.json?.receipt?.receipt?.goal_id ?? null;
    ctx.assert('completion-goal-admitted', completeSubmit.code === 0 && completeSubmit.json?.receipt?.outcome === 'admitted' && typeof completeGoalId === 'string',
      { code: completeSubmit.code, json: completeSubmit.json });
    if (!completeGoalId) throw new HarnessError('ADMISSION_FAILED', 'the completion submit returned no goal');
    transcript(`completion goal=${completeGoalId}`);
    const completeEnded = await waitForChange(ctx, 'completion goal to complete or hold', dirname(dbPath), () => {
      const row = hub.one('SELECT run_state, state_detail, revision FROM supervisor_goals WHERE goal_id = ?', completeGoalId);
      return { done: HELD_STATES.has(row?.run_state), row };
    }, 6 * 60_000);
    const completeTurns = readWorkerLogs(workerLogs).flatMap((entry) => entry.entries.filter((line) => line.kind === 'turn'));
    ctx.assert('completion-goal-completed-by-the-verifier-ferryx-ran', completeEnded.row?.run_state === 'completed' && completeEnded.row.state_detail?.startsWith('VERIFIED: ')
      && completeTurns.map((line) => line.verifyExit).join(',') === '1,0', { goal: completeEnded.row, turns: completeTurns });
    const completed = await viewOf(completeGoalId, 'completed');
    ctx.assert('completed-same-goal-and-revision-in-the-snapshot', same(completed, 'completed'), completed);

    ctx.evidence.writeJson('surfaces.json', {
      goalId, projectId, origin, email, request: requestRow, states: { running, waiting, paused, resumed, completed },
      completion: { goalId: completeGoalId, projectId: completeProjectId, envelope: completeEnvelope, goal: completeEnded.row, turns: completeTurns, providerRequests: stub.requests.length },
      worker: { kind: 'fixture', note: 'The first project\'s pane runs fixture-worker.mjs single-turn: it reports working on its first line and idle on QA-SETTLE. The completion project\'s pane runs it --multi-turn: wrong bytes on turn 1, READY after, runs verify.sh, reports working then idle. Not a real provider worker.' },
      model: { kind: 'loopback stub', note: 'The stub always answers complete and cites sig:req:r1; the check Ferryx ran decides.' },
    });
    for (const entry of readWorkerLogs(workerLogs)) ctx.evidence.writeText(`workers/${entry.name}`, entry.text);
  } catch (error) {
    // The run directory is removed at teardown: keep the hub's own view and the worker logs.
    try {
      ctx.evidence.writeJson('failure-hub.json', hub.read((all) => ({
        goals: all('SELECT goal_id, run_state, state_detail, revision, lane_key, updated_at FROM supervisor_goals'),
        dispatches: all('SELECT request_id, goal_id, state, run_id, provider_session_id, uncertain_code, generation FROM supervisor_dispatches ORDER BY id'),
        bindings: all('SELECT goal_id, kind, host_id, provider_session_id, run_id, generation FROM supervisor_execution_bindings'),
      })));
    } catch (hubError) {
      ctx.log(`surfaces failure: hub state unreadable: ${hubError?.message ?? hubError}`);
    }
    for (const entry of readWorkerLogs(workerLogs)) ctx.evidence.writeText(`workers/${entry.name}`, entry.text);
    throw error;
  }
}

export const SURFACES_SCENARIO = Object.freeze({
  implemented: true,
  task: '14',
  summary: 'One daemon enrolled in a self-hosted account and joined to its relay: a submitted goal is running, waiting for an event, paused and resumed at the same revision in the hub and in the snapshot the desktop app reads, and a second goal completes through the verifier Ferryx runs',
  deadlineMs: 20 * 60_000,
  requiredAssertions: [
    'machine-enrolled-in-account', 'engine-ready', 'daemon-reachable-through-relay', 'submit-receipt-names-the-backend-goal',
    'running-same-goal-and-revision-in-the-snapshot', 'waiting-reached-the-snapshot-without-an-owner-action',
    'pause-in-the-snapshot-at-the-next-revision', 'resume-returns-to-waiting-at-the-same-revision',
    'completion-goal-admitted', 'completion-goal-completed-by-the-verifier-ferryx-ran', 'completed-same-goal-and-revision-in-the-snapshot',
  ],
  notCovered: [
    { clause: 'native desktop window', reason: 'the native Ferryx window is captured with MahoRD, outside this runner', coveredBy: 'unrun: MahoRD native capture' },
    { clause: 'phone and wide web layout', reason: 'the relay serves no web client; the client build is driven by the per-supervisor-lease rig', coveredBy: 'scripts/qa/per-supervisor-lease/run.py (bot switcher and chat)' },
  ],
  run: runSurfaces,
});
