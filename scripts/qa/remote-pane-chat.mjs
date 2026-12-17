#!/usr/bin/env bun
/**
 * Live two-machine remote-pane chat harness (plan remote-pane-chat-view, todo 5).
 *
 * An owner daemon O and a viewer daemon V, each isolated (its own FERRYX_DATA_DIR,
 * FERRYX_RUNTIME_DIR, session dir and HOME under `$HOME/.cache/vtmp/remote-pane-chat-<run>` on its
 * own machine), are linked through a run-owned self-hosted `ferryx-relay` on O behind an HTTPS
 * front, the way scripts/qa/supervisor-f3/session.mjs starts its session host (`shared.start`)
 * and tears it down (`shared.stop`). Both daemons enroll against that relay with the magic-link
 * mail flow; V obtains O with `pairedHostRedeemGrant` and its inventory row is checked on disk
 * (machine scope, non-null attach) before anything else runs. A fixture agent that writes a
 * claude-format transcript runs in a pane spawned through O's own socket; V attaches it as a
 * `daemon-session:` proxy and drives reference chat, chat files and Structured Chat through V's
 * own socket. Every result is checked against O, read through O's own socket and filesystem.
 *
 *   controller (this file, no flag)       one run; talks to every host over SSH JSONL RPC
 *   agent (`--agent`, on O and on V)       isolated daemons, daemon requests, files, pid checks
 *   host-helper.mjs (`--rpc`, O and V)     relay, `tailscale serve`, account login, mail dir
 *   fixture agent (`--fixture-agent`)      runs inside O's pane as the `claude` process
 *
 * Daemon requests go through herdr-reference-fixtures `connectDaemonControl` (unix socket, or
 * the Windows daemon.port/daemon.token pair). Every wire shape this harness sends or reads is in
 * the WIRE block below and nowhere else.
 *
 * Teardown is one function, registered before step 1 and run from `finally` and from
 * SIGINT/SIGTERM: daemons by exact identity, the helpers' children (relay, account login), the
 * serve port this run added, then a bounded wait until every recorded PID answers
 * `process.kill(pid, 0)` with ESRCH on its own host, then the run roots, proven absent. A
 * teardown failure makes the run exit non-zero.
 *
 * USAGE
 *   bun scripts/qa/remote-pane-chat.mjs --config <hosts.json> --owner <O> --viewer <V> \
 *     --evidence .omo/evidence/remote-pane-chat-view/live
 *
 * EXIT CODES  0 every scenario PASS (SSH may be PENDING)  1 a scenario or teardown failed
 *             2 usage or config error  130/143 interrupted (teardown still ran)
 */
import { execFile, execFileSync, spawn } from 'node:child_process';
import { createHash, randomBytes, randomUUID } from 'node:crypto';
import { chmodSync, closeSync, copyFileSync, existsSync, mkdirSync, openSync, readFileSync, readdirSync, readlinkSync, realpathSync, rmSync, statSync, writeFileSync, writeSync } from 'node:fs';
import { homedir, hostname } from 'node:os';
import { delimiter, dirname, isAbsolute, join, posix, relative, resolve, win32 } from 'node:path';
import { createInterface } from 'node:readline';
import { fileURLToPath } from 'node:url';
import {
  DAEMON_READY_LINE,
  REFERENCE_OUTCOME_UNKNOWN_CODE,
  connectDaemonControl,
  countOccurrences,
  daemonControlTransport,
  deadline,
  executablePathMatches,
  killExactPid,
  probeProcessIdentity,
} from './herdr-reference-fixtures.mjs';
import { rpcProcess } from './fixtures/native-configured-adapters.mjs';
import { acceptedReply, configureGateway, gatewayPortFor, relayListenPort, remotePath, rpcCommand, sameServeConfig, serveAddedProblems } from './supervisor-f3/seams.mjs';
import { StepFailed, mutex, until } from './supervisor-f3/steps.mjs';
import { gitEnv } from './unified-supervisor/git-env.mjs';

const HERE = dirname(fileURLToPath(import.meta.url));
const CHECKOUT = resolve(HERE, '..', '..');
// Loaded where a live run uses it: its import chain reaches ui/src (transport-ssh-driver ->
// ui/src/lib/sshRecovery.ts), which needs ui/node_modules, so the pure helpers stay importable
// without the UI tree.
const pairedProvider = () => import('./fixtures/paired-isolated-provider.mjs');

/* ==========================================================================
 * WIRE: every daemon, account, inventory and route shape this harness uses.
 * Align here, and only here, when a lane changes its wire.
 * ========================================================================== */

export const WIRE = Object.freeze({
  /** The default arm of `pub const DAEMON_PROTOCOL_VERSION` is read from this file at run time. */
  protocolSource: ['src-tauri', 'src', 'daemon', 'protocol.rs'],
  proxyPrefix: 'daemon-session:',
  request: Object.freeze({
    registerWorkspace: (workspaceId, repoRoot) => ({ type: 'registerWorkspace', workspaceId, repoRoot }),
    agentControlOn: () => ({ type: 'agentControlSettingsSet', enabled: true, excludedDeviceIds: [] }),
    spawn: ({ workspaceId, cwd, shell, cols = 120, rows = 32 }) => ({ type: 'spawn', clientRequestId: randomUUID(), workspaceId, worktree: null, cwd, cols, rows, shell }),
    attach: (sessionId) => ({ type: 'attach', sessionId, afterSequence: 0 }),
    referenceChatIdentity: () => ({ type: 'referenceChatIdentity' }),
    pairedHostClientAttachKey: () => ({ type: 'pairedHostClientAttachKey' }),
    pairedHostList: () => ({ type: 'pairedHostList' }),
    // daemon/protocol.rs PairedHostRedeemGrant { request: paired_host::service::RedeemGrantRequest }
    pairedHostRedeemGrant: (request) => ({ type: 'pairedHostRedeemGrant', request }),
    pairedHostOperation: (hostId, generation, operation) => ({ type: 'pairedHostOperation', request: { hostId, generation, operation } }),
    pairedTerminalReattach: (descriptor) => ({ type: 'pairedTerminalReattach', descriptor }),
    // DesktopReferenceChatRequest, target in the desktop's nested `{ target, providerSessionId }` form.
    referenceChat: ({ kind, target, providerSessionId, registryId, params }) => ({
      type: 'referenceChat',
      request: { kind, requestId: randomUUID(), target: { target, providerSessionId }, registryId, params: params ?? null },
    }),
    referenceChatFile: (sessionId, op) => ({ type: 'referenceChatFile', sessionId, op }),
    // rpcv/w2-t3 daemon/protocol.rs StructuredChatForward { route, request: StructuredChatRequest }
    structuredChatForward: (route, request) => ({ type: 'structuredChatForward', route, request }),
  }),
  reply: Object.freeze({
    registerWorkspace: 'registerWorkspaceOk',
    agentControl: 'agentControlSettingsOk',
    spawn: 'spawnOk',
    attach: 'attachOk',
    referenceChatIdentity: 'referenceChatIdentityOk',
    attachKey: 'pairedHostClientAttachKeyOk',
    hostList: 'pairedHostListOk',
    redeemGrant: 'pairedHostPairOk',
    operation: 'pairedHostOperationOk',
    reattach: 'pairedTerminalReattachOk',
    referenceChat: 'referenceChatOk',
    referenceChatFile: 'referenceChatFileOk',
    structuredChatForward: 'structuredChatForwardOk',
  }),
  operation: Object.freeze({ sessions: () => ({ kind: 'sessions', workspaceId: null }) }),
  referenceKind: Object.freeze({ history: 'history', prompt: 'prompt', submit: 'submit', stop: 'stop', answer: 'answer' }),
  referenceParams: Object.freeze({
    submit: (text) => ({ text, origin: 'chat' }),
    stop: () => ({ capability: 'providerInterrupt' }),
    answer: (promptId, screenRevision) => ({ promptId, screenRevision, answer: { optionIndex: 0 } }),
  }),
  fileOp: Object.freeze({
    // ReferenceFileStagePayload
    stage: ({ name, bytes }) => ({ kind: 'stage', params: { name, mediaType: 'text/plain', sizeBytes: bytes.length, contentBase64: Buffer.from(bytes).toString('base64') } }),
    remove: (attachmentId) => ({ kind: 'remove', attachmentId }),
  }),
  structuredRoute: Object.freeze({
    pane: (backendSessionId) => ({ pane: { backendSessionId } }),
    host: (hostId) => ({ host: { hostId } }),
  }),
  structuredOp: Object.freeze({
    openForPane: (provider) => ({ op: 'openForPane', body: { provider } }),
    turn: (sessionId, text) => ({ op: 'turn', sessionId, body: { text } }),
    events: (sessionId, after) => ({ op: 'events', sessionId, body: { after } }),
    closeSession: (sessionId) => ({ op: 'closeSession', sessionId }),
  }),
  account: Object.freeze({
    machinesPath: '/api/account/v1/machines',
    grantsPath: (recordId) => `/api/account/v1/machines/${encodeURIComponent(recordId)}/grants`,
    // AccountGrantRequest; requesterMachine is omitted on purpose, as account_reconcile does.
    grantRequest: ({ machineRecordId, enrollmentEpoch, deviceLabel, installationId, attachPublicKey }) => ({ machineRecordId, enrollmentEpoch, deviceLabel, installationId, grantScope: 'machine', attachPublicKey }),
    // RedeemGrantRequest built from an AccountGrantResponse, as account_reconcile.rs redeem_machine does.
    redeemRequest: ({ grant, displayLabel, enrollmentEpoch, accountSessionToken }) => ({
      relayOrigin: grant.relayOrigin, machineId: grant.machineId, displayLabel, pairingToken: grant.pairingToken,
      machineAttachPublicKey: grant.machineAttachPublicKey, enrollmentEpoch, accountSessionToken,
    }),
  }),
  files: Object.freeze({
    inventory: ['remote', 'paired-hosts.v1.json'],
    identity: ['remote', 'identity.json'],
    accountSession: ['remote', 'account-session.json'],
  }),
  inventory: Object.freeze({ machineScope: 'machine', paired: 'paired' }),
  // Todo 4's `details.cause` values, as `paired_forward.rs` (`RefusalCause::wire`) and
  // `structured_chat_forward.rs` emit them, and the codes the failure scenarios expect. A mutation
  // the link lost after dispatch is OPERATION_OUTCOME_UNKNOWN with no cause, never an expiry.
  cause: Object.freeze({ unreachable: 'unreachable', expired: 'expired', ownerTooOld: 'ownerTooOld', repairRequired: 'repairRequired' }),
  code: Object.freeze({ targetExpired: 'TARGET_EXPIRED', outcomeUnknown: REFERENCE_OUTCOME_UNKNOWN_CODE }),
  // The SSH-linked pane spawn of the remove-ssh-remote-helper work. Unknown until that work is on
  // main; a run where the precondition holds and this is still null fails SSH_LINK_WIRE_UNALIGNED.
  sshSpawn: null,
  sshPrecondition: Object.freeze({ commit: '353166e2d', ref: 'origin/main' }),
  registryId: 'claude',
});

/** The summary.json schema id. */
export const SUMMARY_SCHEMA = 'ferryx-remote-pane-chat.summary/1';

/**
 * `rpcCommand` (supervisor-f3/seams.mjs) with this file's own `--agent` flag in place of `--rpc`:
 * the agent imports fixtures/native-remote-agent.mjs (through paired-isolated-provider), which
 * starts its own RPC loop on stdin whenever `--rpc` is in argv.
 */
export function agentCommand(host, script) {
  const [executable, argv] = rpcCommand(host, script);
  const last = argv.at(-1).replace(/(^| )--rpc("?)$/, '$1--agent$2');
  if (last === argv.at(-1)) throw new Error(`no --rpc flag to replace in ${JSON.stringify(argv)}`);
  return [executable, [...argv.slice(0, -1), last]];
}

/** Every scenario a run reports, in order. SSH rows mirror the paired chat rows. */
export const CHAT_SCENARIOS = Object.freeze([
  'RC-HISTORY', 'RC-SUBMIT', 'RC-ANSWER', 'RC-STOP',
  'RCF-STAGE', 'RCF-REMOVE', 'RCF-REMOVE-UNKNOWN',
  'SC-OPEN', 'SC-TURN', 'SC-EVENTS', 'SC-REOPEN', 'SC-CLOSE',
]);
export const SCENARIOS = Object.freeze([
  'SETUP-RELAY', 'SETUP-DAEMONS', 'SETUP-ENROLL', 'PAIR-GRANT', 'PANE-REATTACH',
  ...CHAT_SCENARIOS,
  'FAIL-OWNER-STOPPED', 'FAIL-STALE-EPOCH-SUBMIT', 'FAIL-STALE-EPOCH-STAGE',
  'SSH-PANE-REATTACH', ...CHAT_SCENARIOS.map((id) => `SSH-${id}`),
]);

/* ==========================================================================
 * Pure helpers (covered by remote-pane-chat.test.mjs)
 * ========================================================================== */

export class UsageError extends Error {}

/** `--config`, `--owner`, `--viewer`, `--evidence` and an optional `--run-id`. */
export function parseArgs(argv) {
  const out = {};
  for (let i = 0; i < argv.length; i += 1) {
    const key = argv[i];
    if (!['--config', '--owner', '--viewer', '--evidence', '--run-id'].includes(key)) throw new UsageError(`unknown argument ${key}`);
    const value = argv[i + 1];
    if (value === undefined || value.startsWith('--')) throw new UsageError(`${key} needs a value`);
    out[key.slice(2).replace(/-(.)/g, (_, c) => c.toUpperCase())] = value;
    i += 1;
  }
  for (const key of ['config', 'owner', 'viewer', 'evidence']) if (!out[key]) throw new UsageError(`--${key} is required`);
  if (out.owner === out.viewer) throw new UsageError('--owner and --viewer must be two different machines');
  if (out.runId !== undefined && !/^[a-z0-9]{6,16}$/.test(out.runId)) throw new UsageError('--run-id must be 6-16 of [a-z0-9]');
  return out;
}

/** A short run id: it is part of every daemon socket path, which the OS caps near 104 bytes. */
export const newRunId = (now, hex) => `${now.toISOString().replace(/[^0-9]/g, '').slice(2, 10)}${hex.replace(/[^0-9a-f]/g, '').slice(0, 4)}`;

/** Problems of a hosts config for one owner/viewer pair, empty when it can run. */
export function configProblems(config, owner, viewer) {
  const problems = [];
  if (!config || typeof config !== 'object') return ['config is not an object'];
  let origin = null;
  try { origin = new URL(config.relayOrigin); } catch { problems.push('relayOrigin is not a URL'); }
  if (origin && origin.protocol !== 'https:') problems.push('relayOrigin must be https: a non-loopback http origin is refused by the product');
  const front = config.relayFront;
  if (front?.kind === 'tailscale-serve') {
    for (const key of ['publicPort', 'backendPort']) if (!Number.isSafeInteger(front[key])) problems.push(`relayFront.${key} must be an integer`);
    if (origin && Number(origin.port || 443) !== front.publicPort) problems.push('relayOrigin port must equal relayFront.publicPort');
  } else if (front?.kind === 'tls') {
    for (const key of ['cert', 'key']) if (typeof front[key] !== 'string' || !front[key]) problems.push(`relayFront.${key} is required`);
  } else problems.push('relayFront.kind must be tailscale-serve or tls');
  if (typeof config.ownerEmail !== 'string' || !config.ownerEmail.includes('@')) problems.push('ownerEmail is required');
  if (typeof config.structuredProvider !== 'string' || !config.structuredProvider) problems.push('structuredProvider is required');
  for (const [role, name] of [['owner', owner], ['viewer', viewer]]) {
    const host = config.hosts?.[name];
    if (!host) { problems.push(`hosts.${name} (${role}) is missing`); continue; }
    if (!['linux', 'darwin', 'win32'].includes(host.platform)) problems.push(`hosts.${name}.platform must be linux, darwin or win32`);
    for (const key of ['sshDestination', 'bun', 'checkout', 'binary', 'cli']) if (typeof host[key] !== 'string' || !host[key]) problems.push(`hosts.${name}.${key} is required`);
    if (role === 'owner') {
      // The fixture agent is a `claude` shell shim the owner's agent detection reads from argv.
      if (host.platform === 'win32') problems.push(`hosts.${name}: the owner must be linux or darwin (the claude fixture shim is a POSIX script)`);
      if (typeof host.relay !== 'string' || !host.relay) problems.push(`hosts.${name}.relay is required on the owner`);
    }
  }
  return problems;
}

/** `<home>/.cache/vtmp/remote-pane-chat-<runId>` on a host, never under a temp dir. */
export function vtmpRunRoot(home, runId, platform = process.platform) {
  const paths = platform === 'win32' ? win32 : posix;
  if (!paths.isAbsolute(home)) throw new Error(`home ${home} is not absolute`);
  const sep = platform === 'win32' ? '\\' : '/';
  return [home.replace(/[\\/]+$/, ''), '.cache', 'vtmp', `remote-pane-chat-${runId}`].join(sep);
}

/** Whether `path` is `root` or below it. */
export function insideRoot(root, path) {
  const delta = relative(resolve(root), resolve(path));
  return delta === '' || (!delta.startsWith('..') && !isAbsolute(delta));
}

/**
 * One daemon's isolated profile, in the shape herdr-reference-fixtures `daemonControlTransport`
 * reads (`root`, `paths.runtime`). Short names keep `<runtime>/daemon.sock` under sun_path.
 */
export function profileLayout(runRoot, role, platform = process.platform) {
  if (!['o', 'v'].includes(role)) throw new Error(`role ${role} is not o or v`);
  const join2 = (...parts) => parts.join(platform === 'win32' ? '\\' : '/');
  const root = join2(runRoot, role);
  const paths = Object.fromEntries(['data', 'runtime', 'session', 'home', 'logs'].map((name) => [name, join2(root, name)]));
  return { root, paths };
}

/** The daemon environment of a profile: every Ferryx dir and HOME are the profile's own. */
export function isolatedEnv(layout, base = {}, extra = {}) {
  return {
    ...base,
    FERRYX_QA_ISOLATED: '1',
    FERRYX_DATA_DIR: layout.paths.data,
    FERRYX_RUNTIME_DIR: layout.paths.runtime,
    FERRYX_SESSION_DIR: layout.paths.session,
    HOME: layout.paths.home,
    USERPROFILE: layout.paths.home,
    ...extra,
  };
}

/** The revision a normal build speaks: the first (default) arm of DAEMON_PROTOCOL_VERSION. */
export function daemonProtocolVersionFromSource(text) {
  const match = /pub const DAEMON_PROTOCOL_VERSION: u32 = (\d+);/.exec(String(text));
  if (!match) throw new Error('pub const DAEMON_PROTOCOL_VERSION not found');
  return Number(match[1]);
}

/** Rust's `text` in holder_link.rs: a string as is, anything else as its JSON. */
const asText = (value) => (typeof value === 'string' ? value : JSON.stringify(value));

/** O's row in the account's machine list, with the fields a grant request needs. */
export function accountMachine(machines, machineId) {
  const rows = (Array.isArray(machines) ? machines : []).filter((row) => row?.machineId === machineId);
  if (rows.length !== 1) throw new StepFailed('ACCOUNT_MACHINE', `${rows.length} account machines with machineId ${machineId}`);
  const row = rows[0];
  if (row.machineRecordId === undefined || row.enrollmentEpoch === undefined) throw new StepFailed('ACCOUNT_MACHINE', `machine ${machineId} has no machineRecordId or enrollmentEpoch`);
  return { machineRecordId: asText(row.machineRecordId), enrollmentEpoch: asText(row.enrollmentEpoch), displayName: typeof row.displayName === 'string' && row.displayName.trim() ? row.displayName : machineId };
}

/** Every credential-looking value replaced, for evidence. */
export function redact(value) {
  if (Array.isArray(value)) return value.map(redact);
  if (!value || typeof value !== 'object') return value;
  return Object.fromEntries(Object.entries(value).map(([key, inner]) => [key, /token|secret|private|password|bearer/i.test(key) ? '[REDACTED]' : redact(inner)]));
}

/**
 * V's on-disk inventory row for O (`paired-hosts.v1.json`, keyed by host id): exactly one row for
 * O's machine id, machine scope, paired, with an attach key. `HostView` omits `attach`, so only
 * the file proves it.
 */
export function pairedHostRow(inventory, machineId) {
  const hosts = inventory && typeof inventory.hosts === 'object' && inventory.hosts ? inventory.hosts : null;
  if (!hosts) return { hostId: null, row: null, problems: ['inventory has no hosts map'] };
  const rows = Object.entries(hosts).filter(([, row]) => row?.machineId === machineId);
  if (rows.length !== 1) return { hostId: null, row: null, problems: [`${rows.length} inventory rows for machine ${machineId}`] };
  const [hostId, row] = rows[0];
  const problems = [];
  if (row.grantScope !== WIRE.inventory.machineScope) problems.push(`grantScope is ${JSON.stringify(row.grantScope)}, not machine`);
  if (row.attach === null || row.attach === undefined) problems.push('attach is null');
  if (row.authStatus !== WIRE.inventory.paired) problems.push(`authStatus is ${JSON.stringify(row.authStatus)}`);
  return { hostId, row: redact(row), problems };
}

/** The owner-published target of `sessionId` from a `sessions` operation reply. */
export function sessionTargetFrom(reply, sessionId) {
  const result = reply?.type === WIRE.reply.operation ? reply.response?.result : null;
  if (result?.kind !== 'sessions') throw new StepFailed('SESSIONS_REPLY', JSON.stringify(reply).slice(0, 1500));
  const found = (result.data?.sessions ?? []).filter((session) => session?.target?.sessionId === sessionId);
  if (found.length !== 1) throw new StepFailed('SESSION_NOT_PUBLISHED', `${found.length} published sessions named ${sessionId}`);
  return found[0].target;
}

/** Claude's project directory name for a cwd (`~/.claude/projects/<slug>/<session>.jsonl`). */
export const claudeProjectSlug = (cwd) => String(cwd).replace(/[^A-Za-z0-9]/g, '-');

/** Claude-format transcript lines for `turns` ({ role, text }), chained by parentUuid. */
export function claudeTranscriptLines({ sessionId, cwd, turns, start = Date.UTC(2026, 11, 17, 0, 0, 0), parentUuid = null }) {
  let parent = parentUuid;
  return turns.map((turn, index) => {
    const uuid = randomUUID();
    const timestamp = new Date(start + index * 1000).toISOString();
    const base = { uuid, parentUuid: parent, isSidechain: false, userType: 'external', cwd, sessionId, version: '2.0.30', gitBranch: 'main', timestamp };
    parent = uuid;
    const line = turn.role === 'user'
      ? { type: 'user', ...base, message: { role: 'user', content: turn.text } }
      : { type: 'assistant', ...base, message: { id: `msg_${index}`, type: 'message', role: 'assistant', model: 'fixture', content: [{ type: 'text', text: turn.text }], stop_reason: 'end_turn' } };
    return JSON.stringify(line);
  });
}

const textOfContent = (content) => (typeof content === 'string' ? content
  : Array.isArray(content) ? content.filter((part) => part?.type === 'text' && typeof part.text === 'string').map((part) => part.text).join('') : '');

/** The user and assistant texts of a claude transcript, in order. */
export function transcriptTurns(jsonl) {
  return String(jsonl).split('\n').filter((line) => line.trim()).map((line) => JSON.parse(line))
    .filter((entry) => (entry.type === 'user' || entry.type === 'assistant') && entry.isSidechain !== true)
    .map((entry) => ({ role: entry.type, text: textOfContent(entry.message?.content) }))
    .filter((turn) => turn.text.length > 0);
}

function findArray(value, key, depth = 0) {
  if (!value || typeof value !== 'object' || depth > 6) return null;
  if (Array.isArray(value[key])) return value[key];
  for (const inner of Object.values(value)) {
    const found = findArray(inner, key, depth + 1);
    if (found) return found;
  }
  return null;
}

/** The user and assistant texts of a reference-chat history page, in order. */
export function historyTurns(body) {
  return (findArray(body, 'turns') ?? [])
    .filter((turn) => turn?.role === 'user' || turn?.role === 'assistant')
    .map((turn) => ({
      role: turn.role,
      text: Array.isArray(turn.parts) ? turn.parts.filter((part) => typeof part?.text === 'string' && (part.kind ?? part.type ?? 'text') === 'text').map((part) => part.text).join('') : String(turn.text ?? ''),
    }))
    .filter((turn) => turn.text.length > 0);
}

/**
 * The refusal a reply carries, or null for a success: a `{ status, body: { error } }` reply of
 * reference chat, chat files or Structured Chat, or a daemon-level `error`.
 */
export function refusalOf(reply) {
  if (!reply || typeof reply !== 'object') return { status: null, code: 'NO_REPLY', message: '', details: null };
  if (reply.type === 'error') return { status: null, code: reply.code ?? 'DAEMON_ERROR', message: reply.message ?? '', details: reply.details ?? null };
  const envelope = reply.reply ?? reply;
  const status = typeof envelope.status === 'number' ? envelope.status : null;
  const error = envelope.body?.error;
  if (status !== null && status >= 200 && status < 300 && !error) return null;
  return { status, code: error?.code ?? `HTTP_${status}`, message: error?.message ?? '', details: error?.details ?? null };
}

/** `details.cause` of a refusal, or null. */
export const causeOf = (refusal) => (refusal?.details && typeof refusal.details === 'object' ? refusal.details.cause ?? null : null);

/** The id and screen revision of the prompt a `prompt` read reports, or null. */
export function promptHandle(body) {
  const seen = [];
  const walk = (value, depth) => {
    if (!value || typeof value !== 'object' || depth > 6) return;
    seen.push(value);
    for (const inner of Object.values(value)) walk(inner, depth + 1);
  };
  walk(body, 0);
  const prompt = seen.find((node) => typeof node.id === 'string' && typeof node.kind === 'string' && typeof node.question === 'string');
  const revision = seen.find((node) => typeof node.screenRevision === 'string')?.screenRevision;
  return prompt && revision ? { promptId: prompt.id, screenRevision: revision } : null;
}

/** The path a staged file's `@path ` mention names. */
export function mentionPath(mentionText) {
  const match = /^@(\S+)\s*$/.exec(String(mentionText ?? ''));
  if (!match) throw new StepFailed('MENTION_SHAPE', `mention ${JSON.stringify(mentionText)} is not "@<path> "`);
  return match[1];
}

/** True once `pid` is gone (ESRCH), false while it exists (including EPERM). */
export function pidGone(pid, kill = process.kill) {
  try { kill(pid, 0); return false; } catch (error) {
    if (error?.code === 'ESRCH') return true;
    if (error?.code === 'EPERM') return false;
    throw error;
  }
}

/** `git merge-base --is-ancestor` outcome: 0 holds, anything else is PENDING with its output. */
export function sshPrecondition({ code, stdout = '', stderr = '' }) {
  const command = `git merge-base --is-ancestor ${WIRE.sshPrecondition.commit} ${WIRE.sshPrecondition.ref}`;
  return { holds: code === 0, command, exitCode: code, output: `${stdout}${stderr}`.trim() };
}

/**
 * The fixture agent's input reader, as a pure state machine over raw PTY chunks. Lines end at
 * CR or LF; a bracketed paste is unwrapped; a chunk that is exactly ESC is an interrupt; while
 * the confirm card shows, Enter or `1` answers yes and `2` answers no.
 */
export function createFixtureInput() {
  let state = 'idle';
  let line = '';
  return {
    get state() { return state; },
    showCard() { state = 'card'; },
    feed(chunk) {
      const events = [];
      const text = String(chunk);
      if (text === '\x1b') { line = ''; state = 'idle'; return [{ event: 'interrupt' }]; }
      const clean = text.replace(/\x1b\[20[01]~/g, '');
      for (const ch of clean) {
        if (state === 'card') {
          if (ch === '\r' || ch === '\n' || ch === '1') { state = 'idle'; events.push({ event: 'answer', choice: 'yes' }); }
          else if (ch === '2') { state = 'idle'; events.push({ event: 'answer', choice: 'no' }); }
          continue;
        }
        if (ch === '\r' || ch === '\n') {
          if (line.length > 0) events.push({ event: 'rx', text: line });
          line = '';
        } else if (ch === '\x7f') line = line.slice(0, -1);
        else if (ch >= ' ') line += ch;
      }
      return events;
    },
  };
}

/**
 * Claude Code 2.1's command approval card, drawn the way the claude prompt reader reads it
 * (prompt_claude.rs fixture approval-command.screen): the rule over the panel, the tool and its
 * command, the question, the numbered rows and the approval tail.
 */
export const FIXTURE_CARD = `${'\u2500'.repeat(40)}\r\n Bash command\r\n   echo rpc-fixture\r\n Do you want to proceed?\r\n \u276f 1. Yes\r\n   2. No\r\n Esc to cancel \u00b7 Tab to amend\r\n`;

/** The files, under HOME, that a structured provider reads its sign-in and settings from. */
export const PROVIDER_HOME_FILES = Object.freeze({ codex: Object.freeze(['.codex/auth.json', '.codex/config.toml']) });

/** summary.json; exit 0 only when every scenario passed (SSH ones may be PENDING) and teardown held. */
export function summarize({ runId, owner, viewer, scenarios, pids, teardown, sshCheck, startedAt, endedAt }) {
  const byId = new Map(scenarios.map((row) => [row.id, row]));
  const rows = SCENARIOS.map((id) => byId.get(id) ?? { id, status: 'NOT_RUN', code: 'NOT_REACHED', detail: 'the run stopped before this scenario' });
  const scenarioOk = rows.every((row) => row.status === 'PASS' || (row.status === 'PENDING' && row.id.startsWith('SSH-')));
  const pidsOk = pids.length > 0 && pids.every((entry) => entry.observedExit === 'ESRCH');
  const teardownOk = teardown.every((entry) => entry.ok === true);
  return {
    schema: SUMMARY_SCHEMA, runId, owner, viewer, startedAt, endedAt,
    sshPrecondition: sshCheck,
    scenarios: rows, pids, teardown,
    verdict: { scenarios: scenarioOk, pids: pidsOk, teardown: teardownOk },
    exitCode: scenarioOk && pidsOk && teardownOk ? 0 : 1,
  };
}

/* ==========================================================================
 * Fixture agent (`--fixture-agent`, inside O's pane as the `claude` process)
 * ========================================================================== */

function runFixtureAgent() {
  const sessionId = process.argv[process.argv.indexOf('--session-id') + 1];
  const transcript = process.env.RPC_FIXTURE_TRANSCRIPT;
  const log = process.env.RPC_FIXTURE_LOG;
  const cwd = process.cwd();
  const record = (entry) => writeFileSync(log, `${JSON.stringify({ at: new Date().toISOString(), pid: process.pid, ...entry })}\n`, { flag: 'a' });
  mkdirSync(dirname(transcript), { recursive: true });
  // Held open for the session's life, as claude holds its transcript (agent_detect discovery).
  const fd = openSync(transcript, 'a');
  let parent = null;
  const append = (turns) => {
    const lines = claudeTranscriptLines({ sessionId, cwd, turns, start: Date.now(), parentUuid: parent });
    parent = JSON.parse(lines.at(-1)).uuid;
    writeSync(fd, `${lines.join('\n')}\n`);
  };
  append([{ role: 'user', text: `seed question ${sessionId}` }, { role: 'assistant', text: `seed answer ${sessionId}` }]);
  // `ppid` is the `claude` shell shim: both are the fixture, never the structured provider.
  record({ event: 'ready', sessionId, ppid: process.ppid });
  const input = createFixtureInput();
  if (process.stdin.isTTY) process.stdin.setRawMode(true);
  process.stdout.write(`FIXTURE-READY ${sessionId}\r\n> `);
  process.stdin.on('data', (chunk) => {
    for (const event of input.feed(chunk.toString('utf8'))) {
      record(event);
      if (event.event === 'rx') {
        process.stdout.write(`\r\nFIXTURE-RX ${event.text}\r\n`);
        append([{ role: 'user', text: event.text }, { role: 'assistant', text: `ack ${event.text}` }]);
        process.stdout.write(FIXTURE_CARD);
        input.showCard();
      } else if (event.event === 'answer') process.stdout.write(`\r\nFIXTURE-ANSWER ${event.choice}\r\n> `);
      else if (event.event === 'interrupt') process.stdout.write('\r\nFIXTURE-INTERRUPT\r\n> ');
    }
  });
  const end = () => { record({ event: 'exit' }); closeSync(fd); process.exit(0); };
  process.stdin.on('end', end);
  process.on('SIGHUP', end);
}

/* ==========================================================================
 * Host agent (`--agent`, on O and V): isolated daemons and the checks against them
 * ========================================================================== */

const fail = (code, message) => Object.assign(new Error(message), { code });

function createAgent() {
  const runRootOf = (runId) => vtmpRunRoot(homedir(), runId);
  const state = { root: null, profiles: new Map(), daemons: new Map(), recorded: [] };
  const version = daemonProtocolVersionFromSource(readFileSync(join(CHECKOUT, ...WIRE.protocolSource), 'utf8'));
  const underRoot = (path) => {
    if (!state.root || !isAbsolute(path ?? '') || !insideRoot(state.root, path)) throw fail('PATH_REFUSED', `${path} is outside the run root`);
    return path;
  };
  const profile = (role) => {
    const found = state.profiles.get(role);
    if (!found) throw fail('NO_PROFILE', `profile ${role} was not prepared`);
    return found;
  };
  const sha = (bytes) => createHash('sha256').update(bytes).digest('hex');
  const record = (pid, role, executable) => { state.recorded.push({ pid, role, executable: executable ?? null, recordedAt: new Date().toISOString() }); };

  function waitReady(child, deadlineMs) {
    return new Promise((resolveReady, reject) => {
      let out = '';
      let err = '';
      const timer = setTimeout(() => reject(fail('DAEMON_BOOT_TIMEOUT', err.slice(-4000))), deadlineMs);
      child.stderr.on('data', (chunk) => { err = (err + chunk).slice(-64 * 1024); });
      child.stdout.on('data', (chunk) => {
        out += chunk;
        if (out.split('\n').some((line) => line.trim() === DAEMON_READY_LINE)) { clearTimeout(timer); resolveReady(); }
      });
      child.once('exit', (code, signal) => { clearTimeout(timer); reject(fail('DAEMON_PREMATURE_EXIT', `code ${code} signal ${signal}: ${err.slice(-4000)}`)); });
    });
  }

  async function processes({ needle, cwd = null, exclude = [] }) {
    const rows = [];
    if (process.platform === 'linux') {
      for (const entry of readdirSync('/proc').filter((name) => /^\d+$/.test(name))) {
        try {
          const argv = readFileSync(`/proc/${entry}/cmdline`, 'utf8').split('\0').filter(Boolean);
          let dir = null;
          try { dir = readlinkSync(`/proc/${entry}/cwd`); } catch { /* another user's process */ }
          rows.push({ pid: Number(entry), argv, cwd: dir });
        } catch { /* exited while listed */ }
      }
    } else if (process.platform === 'darwin') {
      const out = execFileSync('ps', ['-axww', '-o', 'pid=,command='], { encoding: 'utf8' });
      for (const line of out.split('\n')) {
        const match = /^\s*(\d+)\s+(.*)$/.exec(line);
        if (!match || !match[2].includes(needle)) continue;
        let dir = null;
        try { dir = /\nn(.*)/.exec(execFileSync('lsof', ['-a', '-d', 'cwd', '-p', match[1], '-Fn'], { encoding: 'utf8' }))?.[1] ?? null; } catch { /* gone */ }
        rows.push({ pid: Number(match[1]), argv: match[2].split(/\s+/), cwd: dir });
      }
    } else {
      const out = execFileSync('powershell.exe', ['-NoProfile', '-NonInteractive', '-Command', 'Get-CimInstance Win32_Process | Select-Object ProcessId,CommandLine | ConvertTo-Json -Compress'], { encoding: 'utf8', maxBuffer: 64 * 1024 * 1024 });
      for (const row of [].concat(JSON.parse(out || '[]'))) rows.push({ pid: row.ProcessId, argv: String(row.CommandLine ?? '').split(/\s+/), cwd: null });
    }
    return rows.filter((row) => row.pid !== process.pid && !exclude.includes(row.pid) && row.argv.some((arg) => arg.includes(needle)) && (cwd === null || row.cwd === cwd));
  }

  const methods = {
    identity: () => ({ hostname: hostname(), platform: process.platform, bun: process.execPath, checkout: CHECKOUT, protocolVersion: version }),
    prepare: ({ runId }) => {
      const root = runRootOf(runId);
      if (existsSync(root)) throw fail('ROOT_EXISTS', `${root} already exists; a run root is never reused`);
      mkdirSync(root, { recursive: true });
      state.root = root;
      return { root };
    },
    layout: ({ role }) => {
      if (state.profiles.has(role)) return state.profiles.get(role);
      const layout = profileLayout(state.root, role);
      for (const dir of Object.values(layout.paths)) mkdirSync(dir, { recursive: true });
      state.profiles.set(role, layout);
      return layout;
    },
    // A profile's HOME is its own, so the owner's daemon would see neither the user's login PATH
    // (where the provider is installed) nor the provider's sign-in. Both come from the real user:
    // the PATH their login shell prints, and copies of the provider's files under the profile HOME.
    'provider-env': ({ role, provider }) => {
      if (!/^[a-z][a-z0-9-]*$/.test(String(provider))) throw fail('PROVIDER_NAME', `${provider} is not a provider name`);
      const layout = profile(role);
      const shell = process.env.SHELL || '/bin/sh';
      const loginPath = execFileSync(shell, ['-lic', 'printf %s "$PATH"'], { encoding: 'utf8', timeout: 20_000, stdio: ['ignore', 'pipe', 'ignore'], env: { ...process.env, PROMPT_EOL_MARK: '' } });
      const PATH = [loginPath, process.env.PATH].filter(Boolean).join(delimiter);
      const binary = PATH.split(delimiter).map((dir) => join(dir, provider)).find((path) => { try { return statSync(path).isFile(); } catch { return false; } });
      if (!binary) throw fail('PROVIDER_NOT_FOUND', `${provider} is not on ${shell}'s login PATH`);
      const copied = [];
      for (const rel of PROVIDER_HOME_FILES[provider] ?? []) {
        const from = join(homedir(), rel);
        if (!existsSync(from)) continue;
        const to = join(layout.paths.home, rel);
        mkdirSync(dirname(to), { recursive: true });
        copyFileSync(from, to);
        copied.push(rel);
      }
      return { binary, copied, env: { PATH } };
    },
    'spawn-daemon': async ({ role, binary, env = {}, deadlineMs = 120_000 }) => {
      const layout = profile(role);
      const previous = state.daemons.get(role)?.child;
      if (previous && previous.exitCode === null && previous.signalCode === null) throw fail('DAEMON_RUNNING', `${role} daemon is already running`);
      const child = spawn(binary, ['--daemon'], { cwd: layout.root, env: isolatedEnv(layout, process.env, env), stdio: ['ignore', 'pipe', 'pipe'], windowsHide: true });
      const ready = waitReady(child, deadlineMs);
      // Observed here so an identity failure below cannot leave it rejecting unhandled.
      ready.catch(() => {});
      const logFile = join(layout.paths.logs, `daemon-${child.pid}.log`);
      child.stdout.on('data', (chunk) => writeFileSync(logFile, chunk, { flag: 'a' }));
      child.stderr.on('data', (chunk) => writeFileSync(logFile, chunk, { flag: 'a' }));
      record(child.pid, `${role}-daemon`, binary);
      const { probeOsProcessIdentity, recordExactChild } = await pairedProvider();
      const probe = (pid) => probeOsProcessIdentity(pid, binary);
      const recorded = await recordExactChild({ child, expectedBinary: binary, role: `${role}-daemon`, probe });
      await ready;
      state.daemons.set(role, { child, recorded, probe });
      return recorded;
    },
    'stop-daemon': async ({ role }) => {
      const entry = state.daemons.get(role);
      if (!entry) return { role, action: 'not-started' };
      const { terminateExactChild } = await pairedProvider();
      const result = await terminateExactChild({ child: entry.child, recorded: entry.recorded, probe: entry.probe, timeoutMs: 30_000 });
      return { role, pid: entry.recorded.pid, action: 'stopped', result };
    },
    daemon: async ({ role, frames, timeoutMs = 60_000 }) => {
      const control = await connectDaemonControl(daemonControlTransport(profile(role)), { timeoutMs: 30_000, version });
      try {
        const replies = [];
        for (const frame of frames) {
          const reply = await deadline(control.call(frame), `${role} ${frame.type}`, timeoutMs);
          replies.push(reply);
          if (reply?.type === 'error' || reply?.type === 'protocolMismatch') break;
        }
        return replies;
      } finally { control.close(); }
    },
    'read-text': ({ path }) => ({ path, text: readFileSync(underRoot(path), 'utf8') }),
    'profile-json': ({ role, rel }) => {
      const path = join(profile(role).paths.data, ...rel);
      return existsSync(path) ? JSON.parse(readFileSync(path, 'utf8')) : null;
    },
    fixture: ({ role, workspaceId }) => {
      const layout = profile(role);
      const repo = join(layout.root, 'repo');
      mkdirSync(repo, { recursive: true });
      execFileSync('git', ['init', '-q', repo], { env: gitEnv() });
      writeFileSync(join(repo, 'README.md'), 'remote-pane-chat fixture repository\n');
      execFileSync('git', ['-C', repo, '-c', 'user.name=RPC QA', '-c', 'user.email=rpc@localhost', 'add', '.'], { env: gitEnv() });
      execFileSync('git', ['-C', repo, '-c', 'user.name=RPC QA', '-c', 'user.email=rpc@localhost', 'commit', '-qm', 'fixture'], { env: gitEnv() });
      const providerSessionId = randomUUID();
      const cwd = join(repo, 'panes', 'chat');
      mkdirSync(cwd, { recursive: true });
      const realCwd = realpathSync(cwd);
      const bin = join(layout.root, 'bin');
      mkdirSync(bin, { recursive: true });
      const sh = (value) => `'${String(value).replaceAll("'", "'\\''")}'`;
      const transcript = join(layout.paths.home, '.claude', 'projects', claudeProjectSlug(realCwd), `${providerSessionId}.jsonl`);
      const log = join(layout.paths.logs, 'fixture-agent.jsonl');
      // `claude` stays a shell process (no exec), so the pane's agent is named claude and carries
      // --session-id in its argv while the bun child holds the transcript open.
      const shim = join(bin, 'claude');
      writeFileSync(shim, `#!/bin/sh\nRPC_FIXTURE_TRANSCRIPT=${sh(transcript)} RPC_FIXTURE_LOG=${sh(log)} ${sh(process.execPath)} ${sh(join(HERE, 'remote-pane-chat.mjs'))} --fixture-agent "$@"\n`);
      const pane = join(bin, 'pane.sh');
      writeFileSync(pane, `#!/bin/sh\nexec ${sh(shim)} --session-id ${sh(providerSessionId)}\n`);
      for (const file of [shim, pane]) chmodSync(file, 0o755);
      return { workspaceId, repo: realpathSync(repo), cwd: realCwd, shell: pane, transcript, log, providerSessionId };
    },
    'fixture-log': ({ path }) => (existsSync(underRoot(path)) ? readFileSync(path, 'utf8').split('\n').filter(Boolean).map((line) => JSON.parse(line)) : []),
    'file-sha': ({ path }) => (existsSync(underRoot(path)) ? { exists: true, sha256: sha(readFileSync(path)) } : { exists: false, sha256: null }),
    'find-sha': ({ sha256 }) => {
      const hits = [];
      const walk = (dir) => {
        for (const name of readdirSync(dir)) {
          const path = join(dir, name);
          let info;
          try { info = statSync(path); } catch { continue; }
          if (info.isDirectory()) walk(path);
          else if (info.isFile() && info.size <= 1024 * 1024 && sha(readFileSync(path)) === sha256) hits.push(path);
        }
      };
      walk(state.root);
      return hits;
    },
    processes,
    'record-pids': ({ entries }) => { for (const { pid, role } of entries) record(pid, role, null); return state.recorded.length; },
    // Bounded wait until every recorded pid answers ESRCH. A fixture agent orphaned by its
    // daemon's exit is ended only when it is still this agent's own bun executable.
    'pids-gone': async ({ deadlineMs = 60_000 }) => {
      const end = Date.now() + deadlineMs;
      const receipts = [];
      for (const entry of state.recorded) {
        let gone = pidGone(entry.pid);
        if (!gone && entry.role === 'fixture-agent') {
          const live = probeProcessIdentity(entry.pid);
          if (live.alive && executablePathMatches(live.executable, process.execPath, process.platform)) killExactPid(entry.pid);
        }
        while (!gone && Date.now() < end) {
          await new Promise((resolveTick) => { setTimeout(resolveTick, 250); });
          gone = pidGone(entry.pid);
        }
        receipts.push({ ...entry, observedExit: gone ? 'ESRCH' : 'alive' });
      }
      return receipts;
    },
    'remove-root': () => {
      if (!state.root) return { root: null, action: 'absent' };
      const alive = state.recorded.filter((entry) => !pidGone(entry.pid));
      if (alive.length) throw fail('ROOT_BUSY', `recorded pids still alive: ${alive.map((entry) => entry.pid).join(', ')}`);
      rmSync(state.root, { recursive: true, force: true });
      return { root: state.root, action: 'removed', absent: !existsSync(state.root) };
    },
  };
  return methods;
}

function serveAgent() {
  const methods = createAgent();
  const out = (value) => process.stdout.write(`${JSON.stringify(value)}\n`);
  createInterface({ input: process.stdin }).on('line', (line) => {
    let request;
    try { request = JSON.parse(line); } catch (error) { out({ error: { code: 'BAD_JSON', message: error.message } }); return; }
    if (request.method === 'cancel') return;
    const method = methods[request.method];
    if (!method) { out({ id: request.id, error: { code: 'UNKNOWN_METHOD', message: request.method } }); return; }
    Promise.resolve().then(() => method(request.args ?? {})).then(
      (result) => out({ id: request.id, result }),
      (error) => out({ id: request.id, error: { code: error.code ?? 'AGENT_ERROR', message: String(error.message ?? error) } }),
    );
  }).on('close', () => {
    // The controller's handle went away: end the daemons this agent started, as host-helper ends
    // its children, so a lost controller never leaves an isolated daemon behind.
    void Promise.allSettled(['o', 'v'].map((role) => methods['stop-daemon']({ role }))).finally(() => process.exit(0));
  });
}

/* ==========================================================================
 * Controller
 * ========================================================================== */

async function runController(args) {
  const config = JSON.parse(readFileSync(args.config, 'utf8'));
  const problems = configProblems(config, args.owner, args.viewer);
  if (problems.length) throw new UsageError(problems.join('\n'));
  const runId = args.runId ?? newRunId(new Date(), randomBytes(4).toString('hex'));
  const evidence = resolve(args.evidence);
  mkdirSync(evidence, { recursive: true });
  const startedAt = new Date().toISOString();
  const origin = new URL(config.relayOrigin).origin;
  const front = config.relayFront;
  const hosts = { o: { name: args.owner, ...config.hosts[args.owner] }, v: { name: args.viewer, ...config.hosts[args.viewer] } };
  const scenarios = [];
  const teardown = [];
  let pids = [];
  let seq = 0;
  const write = (name, value) => {
    const path = join(evidence, name);
    mkdirSync(dirname(path), { recursive: true });
    writeFileSync(path, typeof value === 'string' ? value : JSON.stringify(redact(value), null, 2));
  };
  const controller = new AbortController();
  const rpc = (host, script, command = rpcCommand) => rpcProcess(...command(host, remotePath(host, host.checkout, 'scripts', 'qa', ...script)), { signal: controller.signal });
  const session = { serveBefore: null, relay: null, enroll: {}, relayRoot: null, roots: {} };

  // One teardown, registered before anything starts; idempotent; every path runs it.
  let tornDown = null;
  const runTeardown = () => (tornDown ??= (async () => {
    const step = async (resource, body) => {
      try { const detail = await body(); teardown.push({ resource, ok: detail?.ok !== false, detail }); } catch (error) { teardown.push({ resource, ok: false, error: String(error?.message ?? error) }); }
    };
    for (const key of ['o', 'v']) {
      const host = hosts[key];
      if (!host.agent) continue;
      await step(`${key}-daemon`, () => host.agent.call('stop-daemon', { role: key }));
    }
    for (const key of ['o', 'v']) {
      const host = hosts[key];
      if (!host.helper) continue;
      await step(`${key}-helper-children`, async () => {
        const receipts = await host.helper.call('cleanup', {});
        return { ok: receipts.every((r) => ['killed', 'already-exited'].includes(r.action)), receipts };
      });
    }
    if (session.serveBefore) {
      await step('serve-endpoint', async () => {
        const { after } = await hosts.o.helper.call('serve-remove', { publicPort: front.publicPort });
        return { ok: sameServeConfig(session.serveBefore, after), port: front.publicPort };
      });
    }
    for (const key of ['o', 'v']) {
      const host = hosts[key];
      if (!host.agent) continue;
      await step(`${key}-pids-gone`, async () => {
        const receipts = (await host.agent.call('pids-gone', { deadlineMs: 60_000 })).map((entry) => ({ host: host.name, ...entry }));
        pids = pids.concat(receipts);
        return { ok: receipts.every((entry) => entry.observedExit === 'ESRCH'), receipts };
      });
    }
    for (const key of ['o', 'v']) {
      const host = hosts[key];
      const owned = [key === 'o' ? session.relayRoot : null, session.enroll[key]].filter(Boolean);
      for (const dir of owned) await step(`${key}-helper-dir`, async () => ({ ok: true, ...(await host.helper.call('remove-owned-dir', { profile: dir })) }));
      if (host.agent && session.roots[key]) {
        await step(`${key}-run-root`, async () => {
          const removed = await host.agent.call('remove-root', {});
          return { ok: removed.absent === true, ...removed };
        });
      }
    }
    for (const key of ['o', 'v']) { hosts[key].agent?.close?.(); hosts[key].helper?.close?.(); }
  })());
  const onSignal = (signal, code) => process.once(signal, () => { runTeardown().finally(() => { write('summary.json', summarize({ runId, owner: args.owner, viewer: args.viewer, scenarios, pids, teardown, sshCheck: null, startedAt, endedAt: new Date().toISOString() })); process.exit(code); }); });
  onSignal('SIGINT', 130);
  onSignal('SIGTERM', 143);

  const scenario = async (id, body) => {
    const row = { id, status: 'FAIL', code: null, detail: null, observed: null, startedAt: new Date().toISOString() };
    scenarios.push(row);
    try {
      row.observed = (await body()) ?? null;
      row.status = 'PASS';
    } catch (error) {
      row.code = error.code ?? 'UNEXPECTED_ERROR';
      row.detail = String(error.detail ?? error.message ?? error).slice(0, 4000);
    }
    row.endedAt = new Date().toISOString();
    write(`scenarios/${id}.json`, row);
    return row.status === 'PASS';
  };
  const check = (code, ok, observed) => { if (ok !== true) throw new StepFailed(code, JSON.stringify(redact(observed)).slice(0, 3000)); };
  const daemon = async (key, label, frames, timeoutMs) => {
    const replies = await hosts[key].agent.call('daemon', { role: key, frames, timeoutMs });
    write(`daemon/${String(++seq).padStart(3, '0')}-${key}-${label}.json`, { label, frames, replies });
    return replies;
  };
  const one = async (key, label, frame, expect, timeoutMs) => acceptedReply(`${key} ${label}`, await daemon(key, label, [frame], timeoutMs), expect);

  let sshCheck = null;
  try {
    // Step 1: one agent and one host helper per machine, a fresh run root, isolated daemons.
    for (const key of ['o', 'v']) {
      const host = hosts[key];
      host.agent = rpc(host, ['remote-pane-chat.mjs'], agentCommand);
      host.helper = rpc(host, ['supervisor-f3', 'host-helper.mjs']);
      host.identity = await host.agent.call('identity', {});
      session.roots[key] = (await host.agent.call('prepare', { runId })).root;
      host.layout = await host.agent.call('layout', { role: key });
    }
    write('hosts.json', { o: { name: hosts.o.name, ...hosts.o.identity }, v: { name: hosts.v.name, ...hosts.v.identity }, runRoots: session.roots });
    const machineToken = (key) => `rpc-${runId}-${key}`;
    // The owner's gateway gets a run-owned free port before its daemon starts: production on O may
    // own 43821, and only a local-split-qa daemon given a QA run id honours FERRYX_QA_GATEWAY_PORT.
    hosts.o.gatewayPort = gatewayPortFor('owner', await hosts.o.helper.call('free-port', {}));
    const daemonEnv = (key) => ({ FERRYX_ACCOUNT_ORIGIN: origin, FERRYX_MACHINE_TOKEN: machineToken(key), FERRYX_QA_RUN_ID: runId,
      ...(key === 'o' ? { FERRYX_RELAY_URL: origin, FERRYX_QA_GATEWAY_PORT: String(hosts.o.gatewayPort) } : {}) });

    // Step 2: run-owned relay on O behind its HTTPS front (session.mjs shared.start, 74-112).
    session.relayRoot = remotePath(hosts.o, session.roots.o, '.native-qa', 'relay');
    const relayUp = await scenario('SETUP-RELAY', async () => {
      if (front.kind === 'tailscale-serve') {
        const served = await hosts.o.helper.call('serve-add', { publicPort: front.publicPort, backendPort: front.backendPort });
        session.serveBefore = served.before;
        write('relay/serve.json', served);
        const serveProblems = serveAddedProblems(served.before, served.after, { hostName: new URL(origin).hostname, port: front.publicPort, backend: front.backendPort });
        check('SERVE_ENDPOINT', serveProblems.length === 0, serveProblems);
      }
      const tls = front.kind === 'tls' ? ['--tls-cert', front.cert, '--tls-key', front.key] : [];
      session.relay = await hosts.o.helper.call('spawn-owned', { profile: session.relayRoot, key: 'relay', executable: hosts.o.relay,
        args: ['--port', String(relayListenPort({ sessionHost: { relayFront: front }, relayOrigin: config.relayOrigin })), ...tls],
        env: { FERRYX_DEPLOYMENT_MODE: 'selfhost', FERRYX_RELAY_MACHINE_TOKENS: ['o', 'v'].map(machineToken).join(','), FERRYX_ACCOUNT_DATA_DIR: remotePath(hosts.o, session.relayRoot, 'account'),
          FERRYX_ACCOUNT_ORIGIN: origin, FERRYX_ACCOUNT_RELAY_ORIGIN: origin, ...(hosts.o.uiDist ? { FERRYX_UI_DIST_DIR: hosts.o.uiDist } : {}), RUST_LOG: 'info' },
        ready: 'ferryx-relay listening', deadlineMs: 60_000 });
      await hosts.o.agent.call('record-pids', { entries: [{ pid: session.relay.pid, role: 'relay' }] });
      const health = await until('relay health over the public origin', () => fetch(`${origin}/healthz`, { signal: AbortSignal.timeout(10_000) }).then((r) => r.status, (e) => String(e.message ?? e)),
        (status) => status === 200, { deadlineMs: 60_000, gapMs: 2_000 });
      return { origin, health, relayPid: session.relay.pid };
    });
    if (!relayUp) throw new StepFailed('SETUP', 'relay did not come up');
    const daemonsUp = await scenario('SETUP-DAEMONS', async () => {
      const providerEnv = await hosts.o.agent.call('provider-env', { role: 'o', provider: config.structuredProvider });
      write('daemon/provider-env.json', { binary: providerEnv.binary, copied: providerEnv.copied });
      const spawned = {};
      for (const key of ['o', 'v']) spawned[key] = await hosts[key].agent.call('spawn-daemon', { role: key, binary: hosts[key].binary, env: { ...daemonEnv(key), ...(key === 'o' ? providerEnv.env : {}) } });
      return spawned;
    });
    if (!daemonsUp) throw new StepFailed('SETUP', 'an isolated daemon did not start');

    // Enrollment: session.mjs shared.enroll (mail section per sign-in, link opened from here).
    const mailDir = remotePath(hosts.o, session.relayRoot, 'account', 'mail');
    const mailNames = async () => new Set((await hosts.o.helper.call('list-files', { profile: session.relayRoot, dir: mailDir })).map((f) => f.name));
    const nextLink = async (before) => {
      const isNew = (f) => !before.has(f.name) && f.bytes > 0;
      const files = await until('magic link mail', () => hosts.o.helper.call('list-files', { profile: session.relayRoot, dir: mailDir }), (list) => list.some(isNew), { deadlineMs: 60_000 });
      const fresh = files.filter(isNew);
      if (fresh.length !== 1) throw new StepFailed('MAIL_AMBIGUOUS', `${fresh.length} new mails for one sign-in`);
      return Buffer.from((await hosts.o.helper.call('read-b64', { profile: session.relayRoot, path: fresh[0].path })).base64, 'base64').toString('utf8').trim();
    };
    const mail = mutex();
    const enroll = (key) => mail(async () => {
      const host = hosts[key];
      session.enroll[key] = remotePath(host, session.roots[key], '.native-qa', 'enroll');
      const before = await mailNames();
      const login = await host.helper.call('spawn-owned', { profile: session.enroll[key], key: 'account-login', executable: host.cli,
        args: ['account', 'login', '--email', config.ownerEmail, '--origin', origin], env: isolatedEnv(host.layout, {}, daemonEnv(key)) });
      await host.agent.call('record-pids', { entries: [{ pid: login.pid, role: 'account-login' }] });
      const link = await nextLink(before);
      if (new URL(link).origin !== origin) throw new StepFailed('MAIL_ORIGIN', `the sign-in link is not on ${origin}`);
      const approved = await fetch(link, { signal: AbortSignal.timeout(30_000) });
      const exit = await host.helper.call('await-exit', { key: 'account-login' });
      if (approved.status !== 200 || exit.exit?.code !== 0) throw new StepFailed('ACCOUNT_LOGIN', JSON.stringify({ approved: approved.status, exit: exit.exit }));
      return { approved: approved.status, exit: exit.exit };
    });
    const enrolled = await scenario('SETUP-ENROLL', async () => {
      const result = { o: await enroll('o'), v: await enroll('v') };
      await one('o', 'agent-control', WIRE.request.agentControlOn(), WIRE.reply.agentControl);
      result.gateway = await configureGateway({ call: (label, frames) => daemon('o', label, frames), port: hosts.o.gatewayPort, relayOrigin: origin });
      return result;
    });
    if (!enrolled) throw new StepFailed('SETUP', 'enrollment failed');

    // V obtains O through an account machine grant and PairedHostRedeemGrant, never plain pairing.
    const owner = {};
    const paired = await scenario('PAIR-GRANT', async () => {
      const oIdentity = await hosts.o.agent.call('profile-json', { role: 'o', rel: WIRE.files.identity });
      const vIdentity = await hosts.v.agent.call('profile-json', { role: 'v', rel: WIRE.files.identity });
      const vSession = await hosts.v.agent.call('profile-json', { role: 'v', rel: WIRE.files.accountSession });
      const oMachineId = oIdentity?.machineId;
      check('IDENTITY', typeof oMachineId === 'string' && typeof vIdentity?.machineId === 'string' && typeof vSession?.sessionToken === 'string', { oIdentity: !!oIdentity, vIdentity: !!vIdentity, vSession: !!vSession });
      const token = vSession.sessionToken;
      const machinesResponse = await fetch(`${origin}${WIRE.account.machinesPath}`, { headers: { authorization: `Bearer ${token}` }, signal: AbortSignal.timeout(15_000) });
      check('ACCOUNT_MACHINES', machinesResponse.ok, { status: machinesResponse.status });
      const machine = accountMachine(await machinesResponse.json(), oMachineId);
      const { publicKey } = await one('v', 'attach-key', WIRE.request.pairedHostClientAttachKey(), WIRE.reply.attachKey);
      const grantResponse = await fetch(`${origin}${WIRE.account.grantsPath(machine.machineRecordId)}`, {
        method: 'POST', headers: { authorization: `Bearer ${token}`, 'content-type': 'application/json' }, signal: AbortSignal.timeout(15_000),
        body: JSON.stringify(WIRE.account.grantRequest({ machineRecordId: machine.machineRecordId, enrollmentEpoch: machine.enrollmentEpoch, deviceLabel: hosts.v.name, installationId: vIdentity.machineId, attachPublicKey: publicKey })),
      });
      check('ACCOUNT_GRANT', grantResponse.ok, { status: grantResponse.status });
      const grant = await grantResponse.json();
      const { host } = await one('v', 'redeem-grant', WIRE.request.pairedHostRedeemGrant(WIRE.account.redeemRequest({ grant, displayLabel: machine.displayName, enrollmentEpoch: machine.enrollmentEpoch, accountSessionToken: token })), WIRE.reply.redeemGrant);
      const inventory = await hosts.v.agent.call('profile-json', { role: 'v', rel: WIRE.files.inventory });
      const row = pairedHostRow(inventory, oMachineId);
      check('INVENTORY_ROW', row.problems.length === 0 && row.hostId === host.hostId, { row, hostView: host });
      Object.assign(owner, { machineId: oMachineId, hostId: host.hostId, generation: host.generation, label: host.displayLabel });
      return { hostView: host, inventoryRow: row };
    });
    if (!paired) throw new StepFailed('SETUP', 'pairing failed');

    // Step 3: the fixture pane on O through O's own socket, attached on V as a proxy.
    const pane = {};
    const vIdentity = (await one('v', 'reference-identity', WIRE.request.referenceChatIdentity(), WIRE.reply.referenceChatIdentity)).identity;
    const attached = await scenario('PANE-REATTACH', async () => {
      const fixture = await hosts.o.agent.call('fixture', { role: 'o', workspaceId: 'rpc' });
      await one('o', 'register', WIRE.request.registerWorkspace(fixture.workspaceId, fixture.repo), WIRE.reply.registerWorkspace);
      const spawned = await one('o', 'spawn', WIRE.request.spawn({ workspaceId: fixture.workspaceId, cwd: fixture.cwd, shell: fixture.shell }), WIRE.reply.spawn);
      const ready = (await until('fixture agent ready', () => hosts.o.agent.call('fixture-log', { path: fixture.log }), (log) => log.some((e) => e.event === 'ready'), { deadlineMs: 60_000 })).find((e) => e.event === 'ready');
      await hosts.o.agent.call('record-pids', { entries: [{ pid: ready.pid, role: 'fixture-agent' }] });
      fixture.pids = [ready.pid, ready.ppid];
      const sessions = await one('v', 'sessions', WIRE.request.pairedHostOperation(owner.hostId, owner.generation, WIRE.operation.sessions()), WIRE.reply.operation);
      const target = sessionTargetFrom(sessions, spawned.sessionId);
      const { buildDescriptor } = await pairedProvider();
      const reattach = await one('v', 'reattach', WIRE.request.pairedTerminalReattach(buildDescriptor({ hostId: owner.hostId, generation: owner.generation, target, afterSequence: null })), WIRE.reply.reattach);
      check('PROXY_ID', typeof reattach.session_id === 'string' && reattach.session_id.startsWith(WIRE.proxyPrefix), reattach);
      Object.assign(pane, { fixture, ownerSessionId: spawned.sessionId, target, backendSessionId: reattach.session_id });
      return { ownerSessionId: spawned.sessionId, target, backendSessionId: reattach.session_id };
    });

    // Steps 4-5: every chat lane through V's socket, each result checked against O.
    const refTarget = () => ({ hostId: vIdentity.hostId, ownerId: vIdentity.ownerId, epoch: vIdentity.epoch, backendSessionId: pane.backendSessionId });
    const reference = (kind, params, label = kind) => one('v', `rc-${label}`, WIRE.request.referenceChat({ kind, target: refTarget(), providerSessionId: pane.fixture.providerSessionId, registryId: WIRE.registryId, params }), WIRE.reply.referenceChat, 120_000);
    const ownerScreen = async () => Buffer.from((await one('o', 'attach', WIRE.request.attach(pane.ownerSessionId), WIRE.reply.attach)).history ?? '', 'base64').toString('utf8');
    const fixtureLog = () => hosts.o.agent.call('fixture-log', { path: pane.fixture.log });
    const ok = (reply, code) => { const refusal = refusalOf(reply); check(code, refusal === null, refusal); return reply.reply ?? reply; };

    const runChat = async (prefix) => {
      const id = (name) => `${prefix}${name}`;
      await scenario(id('RC-HISTORY'), async () => {
        const reply = ok(await reference(WIRE.referenceKind.history, { limit: 200 }), 'HISTORY_REFUSED');
        const transcript = transcriptTurns((await hosts.o.agent.call('read-text', { path: pane.fixture.transcript })).text);
        const history = historyTurns(reply.body);
        check('HISTORY_MISMATCH', JSON.stringify(history) === JSON.stringify(transcript) && history.length > 0, { history, transcript });
        return { turns: history.length };
      });
      const token = `rpc-${runId}-${randomBytes(3).toString('hex')}`;
      await scenario(id('RC-SUBMIT'), async () => {
        ok(await reference(WIRE.referenceKind.submit, WIRE.referenceParams.submit(token)), 'SUBMIT_REFUSED');
        const marker = `FIXTURE-RX ${token}`;
        const screen = await until('submitted text on the owner PTY', ownerScreen, (text) => text.includes(marker), { deadlineMs: 30_000 });
        const received = (await fixtureLog()).filter((e) => e.event === 'rx' && e.text === token).length;
        check('SUBMIT_NOT_ONCE', countOccurrences(screen, marker) === 1 && received === 1, { onScreen: countOccurrences(screen, marker), received });
        return { onScreen: 1, received };
      });
      await scenario(id('RC-ANSWER'), async () => {
        const read = await until('the confirm card as a prompt', async () => ok(await reference(WIRE.referenceKind.prompt, {}), 'PROMPT_REFUSED').body, (body) => promptHandle(body) !== null, { deadlineMs: 30_000 });
        const handle = promptHandle(read);
        ok(await reference(WIRE.referenceKind.answer, WIRE.referenceParams.answer(handle.promptId, handle.screenRevision)), 'ANSWER_REFUSED');
        const answers = await until('the answer on the owner', fixtureLog, (log) => log.some((e) => e.event === 'answer'), { deadlineMs: 30_000 });
        const count = answers.filter((e) => e.event === 'answer').length;
        check('ANSWER_NOT_ONCE', count === 1, answers.filter((e) => e.event === 'answer'));
        return { handle, answers: count };
      });
      await scenario(id('RC-STOP'), async () => {
        ok(await reference(WIRE.referenceKind.stop, WIRE.referenceParams.stop()), 'STOP_REFUSED');
        const log = await until('the interrupt on the owner', fixtureLog, (entries) => entries.some((e) => e.event === 'interrupt'), { deadlineMs: 30_000 });
        check('STOP_NOT_ONCE', log.filter((e) => e.event === 'interrupt').length === 1, log.filter((e) => e.event === 'interrupt'));
        return { interrupts: 1 };
      });

      const bytes = Buffer.from(`remote-pane-chat ${runId}\n`.padEnd(1024, '.'));
      const fileSha = createHash('sha256').update(bytes).digest('hex');
      const staged = {};
      await scenario(id('RCF-STAGE'), async () => {
        const reply = await one('v', 'file-stage', WIRE.request.referenceChatFile(pane.backendSessionId, WIRE.fileOp.stage({ name: `rpc-${runId}.txt`, bytes })), WIRE.reply.referenceChatFile);
        check('STAGE_NOT_FORWARDED', reply.reply !== null && reply.reply !== undefined, reply);
        ok(reply, 'STAGE_REFUSED');
        const { receipt, mentionText } = reply.reply.body;
        const mentioned = mentionPath(mentionText);
        const path = isAbsolute(mentioned) ? mentioned : join(pane.fixture.cwd, mentioned);
        const onOwner = await hosts.o.agent.call('file-sha', { path });
        check('STAGED_NOT_ON_OWNER', insideRoot(pane.fixture.cwd, path) && onOwner.exists && onOwner.sha256 === fileSha, { path, onOwner, fileSha });
        const onViewer = await hosts.v.agent.call('find-sha', { sha256: fileSha });
        check('STAGED_ON_VIEWER', onViewer.length === 0, onViewer);
        Object.assign(staged, { attachmentId: receipt.attachmentId, path });
        return { receipt: redact(receipt), path };
      });
      await scenario(id('RCF-REMOVE'), async () => {
        const reply = await one('v', 'file-remove', WIRE.request.referenceChatFile(pane.backendSessionId, WIRE.fileOp.remove(staged.attachmentId)), WIRE.reply.referenceChatFile);
        ok(reply, 'REMOVE_REFUSED');
        check('REMOVED_FILE_REMAINS', (await hosts.o.agent.call('file-sha', { path: staged.path })).exists === false, staged);
        return { status: reply.reply.status };
      });
      await scenario(id('RCF-REMOVE-UNKNOWN'), async () => {
        const reply = await one('v', 'file-remove-unknown', WIRE.request.referenceChatFile(pane.backendSessionId, WIRE.fileOp.remove(`unknown-${runId}`)), WIRE.reply.referenceChatFile);
        check('UNKNOWN_REMOVE_NOT_204', reply.reply?.status === 204 && reply.reply.body === null, reply.reply);
        return reply.reply;
      });

      const provider = config.structuredProvider;
      const structured = {};
      const forward = (label, route, request, timeoutMs) => one('v', `sc-${label}`, WIRE.request.structuredChatForward(route, request), WIRE.reply.structuredChatForward, timeoutMs);
      const ownerProviders = async () => (await hosts.o.agent.call('processes', { needle: provider, cwd: pane.fixture.cwd, exclude: pane.fixture.pids })).map((row) => row.pid);
      await scenario(id('SC-OPEN'), async () => {
        structured.viewerBefore = (await hosts.v.agent.call('processes', { needle: provider })).map((row) => row.pid);
        structured.ownerBefore = await ownerProviders();
        const reply = ok(await forward('open', WIRE.structuredRoute.pane(pane.backendSessionId), WIRE.structuredOp.openForPane(provider)), 'OPEN_REFUSED');
        check('OPEN_SHAPE', reply.body?.hostId === owner.hostId && typeof reply.body?.sessionId === 'string' && typeof reply.body?.cwdLabel === 'string', reply.body);
        structured.sessionId = reply.body.sessionId;
        return reply.body;
      });
      await scenario(id('SC-TURN'), async () => {
        ok(await forward('turn', WIRE.structuredRoute.host(owner.hostId), WIRE.structuredOp.turn(structured.sessionId, `Reply with ${token}`)), 'TURN_REFUSED');
        const started = (pids) => pids.filter((pid) => !structured.ownerBefore.includes(pid));
        const onOwner = await until('the provider on the owner', ownerProviders, (pids) => started(pids).length > 0, { deadlineMs: 60_000 });
        const viewerAfter = (await hosts.v.agent.call('processes', { needle: provider })).map((row) => row.pid).filter((pid) => !structured.viewerBefore.includes(pid));
        check('PROVIDER_ON_VIEWER', viewerAfter.length === 0, viewerAfter);
        structured.ownerProviders = onOwner;
        return { ownerProviders: started(onOwner), viewerNew: 0 };
      });
      await scenario(id('SC-EVENTS'), async () => {
        const body = await until('streamed parts', async () => ok(await forward('events', WIRE.structuredRoute.host(owner.hostId), WIRE.structuredOp.events(structured.sessionId, 0), 180_000), 'EVENTS_REFUSED').body,
          (value) => Array.isArray(value?.parts) && value.parts.length > 0, { deadlineMs: 300_000, gapMs: 0 });
        return { parts: body.parts.length };
      });
      await scenario(id('SC-REOPEN'), async () => {
        const reply = ok(await forward('reopen', WIRE.structuredRoute.pane(pane.backendSessionId), WIRE.structuredOp.openForPane(provider)), 'REOPEN_REFUSED');
        const onOwner = await ownerProviders();
        check('REOPEN_DUPLICATED', reply.body?.sessionId === structured.sessionId && onOwner.length === structured.ownerProviders.length, { reopened: reply.body, before: structured.ownerProviders, after: onOwner });
        return { sessionId: reply.body.sessionId };
      });
      await scenario(id('SC-CLOSE'), async () => {
        ok(await forward('close', WIRE.structuredRoute.host(owner.hostId), WIRE.structuredOp.closeSession(structured.sessionId)), 'CLOSE_REFUSED');
        return { closed: structured.sessionId };
      });
    };
    if (attached) await runChat('');

    // Step 6: the SSH-linked pane, only once the remove-ssh-remote-helper work is on main.
    const precondition = await new Promise((resolveGit) => {
      execFile('git', ['-C', CHECKOUT, 'merge-base', '--is-ancestor', WIRE.sshPrecondition.commit, WIRE.sshPrecondition.ref], { env: gitEnv() }, (error, stdout, stderr) => {
        resolveGit({ code: error ? (typeof error.code === 'number' ? error.code : -1) : 0, stdout, stderr });
      });
    });
    sshCheck = sshPrecondition(precondition);
    const sshIds = ['SSH-PANE-REATTACH', ...CHAT_SCENARIOS.map((name) => `SSH-${name}`)];
    if (!sshCheck.holds) {
      for (const sshId of sshIds) scenarios.push({ id: sshId, status: 'PENDING', code: 'SSH_PRECONDITION', detail: `${sshCheck.command} exited ${sshCheck.exitCode}: ${sshCheck.output}` });
    } else if (WIRE.sshSpawn === null) {
      for (const sshId of sshIds) scenarios.push({ id: sshId, status: 'FAIL', code: 'SSH_LINK_WIRE_UNALIGNED', detail: 'the precondition holds but WIRE.sshSpawn names no SSH spawn request' });
    }

    // Step 7: the owner stops, V names the host as unreachable; the owner restarts with a new
    // incarnation, and the proxy's recorded epoch is refused as expired by the owner itself.
    if (attached) {
      await scenario('FAIL-OWNER-STOPPED', async () => {
        await hosts.o.agent.call('stop-daemon', { role: 'o' });
        const refusal = await until('an unreachable refusal', async () => refusalOf(await reference(WIRE.referenceKind.history, { limit: 50 }, 'history-owner-stopped')),
          (value) => causeOf(value) === WIRE.cause.unreachable, { deadlineMs: 120_000, gapMs: 2_000 });
        check('HOST_NOT_NAMED', refusal.details?.hostId === owner.hostId && typeof refusal.details?.hostLabel === 'string', refusal);
        return refusal;
      });
      await hosts.o.agent.call('spawn-daemon', { role: 'o', binary: hosts.o.binary, env: daemonEnv('o') });
      await configureGateway({ call: (label, frames) => daemon('o', label, frames), port: hosts.o.gatewayPort, relayOrigin: origin });
      await scenario('FAIL-STALE-EPOCH-SUBMIT', async () => {
        // Only the restarted owner's own answer settles this: a link still coming back is
        // `unreachable`, and a submit it dropped after dispatch is OPERATION_OUTCOME_UNKNOWN.
        const refusal = await until('the owner refusing the old incarnation', async () => refusalOf(await reference(WIRE.referenceKind.submit, WIRE.referenceParams.submit(`stale-${runId}`), 'submit-stale')),
          (value) => value !== null && causeOf(value) !== WIRE.cause.unreachable && value.code !== WIRE.code.outcomeUnknown,
          { deadlineMs: 120_000, gapMs: 2_000 });
        check('NOT_TARGET_EXPIRED', refusal.code === WIRE.code.targetExpired && causeOf(refusal) === WIRE.cause.expired, refusal);
        return refusal;
      });
      await scenario('FAIL-STALE-EPOCH-STAGE', async () => {
        const bytes = Buffer.from(`stale stage ${runId}\n`);
        const sha256 = createHash('sha256').update(bytes).digest('hex');
        const reply = await one('v', 'file-stage-stale', WIRE.request.referenceChatFile(pane.backendSessionId, WIRE.fileOp.stage({ name: `stale-${runId}.txt`, bytes })), WIRE.reply.referenceChatFile);
        const refusal = refusalOf(reply);
        const written = { o: await hosts.o.agent.call('find-sha', { sha256 }), v: await hosts.v.agent.call('find-sha', { sha256 }) };
        check('STALE_STAGE', refusal?.code === WIRE.code.targetExpired && causeOf(refusal) === WIRE.cause.expired && written.o.length === 0 && written.v.length === 0, { refusal, written });
        return { refusal, written };
      });
    }
  } catch (error) {
    if (error instanceof UsageError) throw error;
    write('controller-error.json', { code: error.code ?? null, message: String(error.message ?? error) });
  } finally {
    await runTeardown();
  }
  const summary = summarize({ runId, owner: args.owner, viewer: args.viewer, scenarios, pids, teardown, sshCheck, startedAt, endedAt: new Date().toISOString() });
  write('summary.json', summary);
  return summary.exitCode;
}

const isMain = (() => {
  try { return realpathSync(process.argv[1] ?? '') === realpathSync(fileURLToPath(import.meta.url)); } catch { return false; }
})();

if (isMain) {
  if (process.argv.includes('--fixture-agent')) runFixtureAgent();
  else if (process.argv.includes('--agent')) serveAgent();
  else {
    let args;
    try { args = parseArgs(process.argv.slice(2)); } catch (error) { process.stderr.write(`${error.message}\n`); process.exit(2); }
    runController(args).then((code) => process.exit(code), (error) => {
      process.stderr.write(`${error.message}\n`);
      process.exit(error instanceof UsageError ? 2 : 1);
    });
  }
}
