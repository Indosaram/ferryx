#!/usr/bin/env node
// Agent-vault F3 real manual QA runner (plan lines 420+).
//
//   bun scripts/qa/vault-f3/run.mjs --plan            # print the matrix and what is runnable now
//   bun scripts/qa/vault-f3/run.mjs --dry-run         # resolve and validate a run, launch nothing
//   bun scripts/qa/vault-f3/run.mjs run --lane linux-unix --bin-dir <dir> --run-id <id> [--only F3-03,F3-04]
//
// `run` is the only mode that launches anything: it builds one private run root, starts one
// isolated daemon from `<bin-dir>/ferryx`, drives `<bin-dir>/ferryx-cli` against it, writes one
// receipt per selected scenario, stops that daemon and removes the run root. F3-01, F3-03, F3-04,
// F3-06, F3-07, F3-08 and F3-10 have bodies here; every other selection is recorded NOT_RUN with
// the reason, because a scenario nobody attempted is neither a pass nor a failure.
//
// Exit: 0 nothing failed, 1 a FAIL or a canary hit (or a guard refused the run), 2 usage/config.

import os from 'node:os';
import path from 'node:path';
import { randomBytes, randomUUID } from 'node:crypto';
import {
  accessSync, constants, existsSync, lstatSync, mkdirSync, readFileSync, readdirSync, rmSync, statSync, writeFileSync,
} from 'node:fs';
import { fileURLToPath } from 'node:url';
import { GuardError, ProcessRegistry, assertRunId, forbiddenRoots, isInside } from '../daemon-lifetime/lib/guards.mjs';
import { probeIdentity, run, signalPid } from '../daemon-lifetime/lib/proc.mjs';
import {
  GATES, LANES, SCENARIOS, SCENARIO_IDS, appliesTo, missingGates, runnableScenarios, scenarioById,
} from './lib/scenarios.mjs';
import { inspectBrokerHost } from './lib/broker-hunks.mjs';
import {
  DAEMON_WIRE, VAULT_AGENT_SOCKET_FILE, VAULT_BROKER_CAPABILITY, daemonRequest, daemonSocketPath,
  parseJsonOutput, startDaemon, vaultCli, waitExit,
} from './lib/daemon.mjs';
import {
  VAULT_ENV, assertFreshRunRoot, assertVaultIsolation, attemptDir, newRunId, vaultEnv, vaultLayout,
} from './lib/isolation.mjs';
import { appendPresenceOutcomes, readPresenceScript, writePresenceScript } from './lib/presence.mjs';
import { scenarioSelfApproval, scenarioPinnedExec, scenarioHttpOrigins, scenarioHandover, scenarioHolderVault, scenarioDeviceSync } from './lib/security-scenarios.mjs';
import {
  CANARY, assertReceiptShape, canaryForms, countCanary, evidenceRecord, newReceipt, validateReceipt, writeReceipt,
} from './lib/receipt.mjs';

const HERE = path.dirname(fileURLToPath(import.meta.url));
/** Repository root: this file lives at scripts/qa/vault-f3/run.mjs. */
export const REPO_ROOT = path.resolve(HERE, '../../..');
/**
 * Evidence root: the run root lives beside the other vault evidence, never inside the repo.
 *
 * Derived from the checkout rather than hard-coded so the same build runs on a remote Linux host,
 * where a `/Volumes/...` path is neither writable nor meaningful. On this worktree the derivation
 * yields the same `/Volumes/.../.evidence/<worktree>/f3` it used to spell out.
 */
export const EVIDENCE_ROOT = process.env.FERRYX_F3_EVIDENCE_ROOT
  ?? path.resolve(REPO_ROOT, '..', '.evidence', path.basename(REPO_ROOT), 'f3');

export class UsageError extends Error {}

export function parseArgs(argv) {
  const words = [...argv];
  const subcommand = words[0] === 'run' ? words.shift() : null;
  const out = {
    mode: subcommand ?? 'plan', only: [], lane: 'mac-darwin', runId: null, gates: null, base: null, binDir: null,
  };
  // A mode flag and a subcommand are two ways to ask for the same thing; accepting both would let a
  // typo (--dri-run) silently fall back to a mode that launches nothing.
  const pick = (mode, flag) => {
    if (subcommand) throw new UsageError(`${flag} and the ${subcommand} subcommand are exclusive`);
    return mode;
  };
  for (let index = 0; index < words.length; index += 1) {
    const arg = words[index];
    const [flag, inline] = arg.includes('=') ? arg.split(/=(.*)/s, 2) : [arg, undefined];
    const value = () => (inline ?? words[++index]);
    switch (flag) {
      case '--plan': out.mode = pick('plan', '--plan'); break;
      case '--dry-run': out.mode = pick('dry-run', '--dry-run'); break;
      case '--check-hunks': out.mode = pick('check-hunks', '--check-hunks'); break;
      case '--only': out.only = String(value()).split(',').map((id) => id.trim()).filter(Boolean); break;
      case '--lane': out.lane = value(); break;
      case '--run-id': out.runId = value(); break;
      case '--gates': out.gates = String(value()).split(',').map((gate) => gate.trim()).filter(Boolean); break;
      case '--base': out.base = value(); break;
      case '--bin-dir': out.binDir = value(); break;
      case '--help': case '-h': out.mode = pick('help', '--help'); break;
      default: throw new UsageError(`unknown argument ${arg}`);
    }
  }
  if (!LANES.includes(out.lane)) throw new UsageError(`unknown lane ${out.lane}; expected ${LANES.join('|')}`);
  for (const id of out.only) {
    // A typo in --only is a usage error, not a crash during a real attempt.
    try {
      scenarioById(id);
    } catch {
      throw new UsageError(`unknown scenario ${id}; expected one of ${SCENARIO_IDS.join(',')}`);
    }
  }
  if (out.gates) {
    for (const gate of out.gates) if (!GATES[gate]) throw new UsageError(`unknown gate ${gate}`);
  }
  return out;
}

/** The gates this tree satisfies, so a plan is generated from evidence rather than optimism. */
export function defaultGates() {
  // F3 is prepared before the merge, so nothing is claimed by default. An operator who has verified
  // a merge passes the gates explicitly; this keeps the printed matrix honest.
  return [];
}

function printPlan({ lane, gates }) {
  const satisfied = gates ?? defaultGates();
  const runnable = new Set(runnableScenarios(satisfied).map((scenario) => scenario.id));
  const lines = [`F3 matrix - lane ${lane}`, `gates satisfied: ${satisfied.length ? satisfied.join(', ') : '(none)'}`, ''];
  for (const scenario of SCENARIOS) {
    const status = !appliesTo(scenario, lane)
      ? 'NOT_APPLICABLE'
      : runnable.has(scenario.id) ? 'runnable' : `blocked (${missingGates(scenario, satisfied).join(', ')})`;
    lines.push(`${scenario.id}  ${status.padEnd(28)} ${scenario.title}`);
    lines.push(`${' '.repeat(8)}presence ${scenario.presence}, surface: ${scenario.surface}`);
  }
  lines.push('', `scenarios: ${SCENARIOS.length}, runnable on ${lane}: ${SCENARIOS.filter((s) => appliesTo(s, lane) && runnable.has(s.id)).length}`);
  return lines.join('\n');
}

/** Resolves the run root and environment and validates every guard, without launching anything. */
export function planRun({ runId = newRunId(), lane, roots, home, uid = null, localAppData = null, presence = 'real-os' }) {
  const platform = { 'mac-darwin': 'mac', 'linux-unix': 'linux', 'windows-win32': 'windows' }[lane];
  if (!platform) throw new UsageError(`lane ${lane} has no platform mapping`);
  const runDir = path.join(EVIDENCE_ROOT, runId);
  // Unix socket paths are capped near 104-108 bytes. The daemon binds
  // `<runtime>/handover-<uuid>.sock` (daemon/handover_socket.rs) during a handover, which does
  // not fit under the long evidence root, so the successor failed to bind and exited 0 (F3-10).
  // Keep the runtime short and private; it is still created by this run and removed with it.
  const shortRuntime = platform === 'windows'
    ? path.join(runDir, 'run')
    : path.join(home ?? os.homedir(), '.f3r', runId.slice(-12));
  const layout = vaultLayout({ runDir, runId, platform, runtimeDir: shortRuntime });
  assertVaultIsolation({ runId, layout, platform, home, uid, localAppData });
  const env = vaultEnv({ runId, layout, platform, presence });
  const forbidden = forbiddenRoots({ platform, home, uid, localAppData });
  // Every planned root is checked against the user's real installation before anything is created.
  for (const key of ['FERRYX_DATA_DIR', 'FERRYX_RUNTIME_DIR', 'FERRYX_SESSION_DIR', 'FERRYX_VAULT_HOME']) {
    if (forbidden.some((root) => env[key].startsWith(root))) {
      throw new GuardError('ENV_NOT_ISOLATED', `${key}=${env[key]} is inside a production root`);
    }
  }
  return { runId, lane, platform, layout, env, selected: roots ?? null, presence };
}

/** The two executables a real attempt needs; both must be runnable files the operator pointed at. */
export function resolveBinaries(binDir) {
  if (!binDir) throw new UsageError('run needs --bin-dir <dir> holding ferryx and ferryx-cli');
  const dir = path.resolve(binDir);
  const binaries = { ferryx: path.join(dir, 'ferryx'), cli: path.join(dir, 'ferryx-cli') };
  for (const [name, file] of Object.entries(binaries)) {
    if (!existsSync(file) || !statSync(file).isFile()) {
      throw new UsageError(`${name} not found at ${file}`);
    }
    try {
      accessSync(file, constants.X_OK);
    } catch {
      throw new UsageError(`${name} at ${file} is not executable`);
    }
  }
  return binaries;
}

/** This host, as a receipt records it: enough to tell two machines' runs apart. */
function hostRecord(platform) {
  return { hostname: os.hostname(), platform, release: os.release(), arch: os.arch() };
}

/**
 * The environment for every process this run starts.
 *
 * `plan.env` carries the isolation roots and nothing else, so a directly spawned daemon would have
 * no PATH to resolve its own helpers and no HOME to expand `~` in. Both are added run-owned: the
 * daemon is started by this runner rather than by launchd/systemd, so the run root's home is the
 * correct one even on Linux, where the daemon-lifetime contract keeps the real HOME for `systemd
 * --user`.
 */
function runEnv(plan) {
  return {
    ...plan.env,
    HOME: plan.layout.home,
    PATH: process.env.PATH ?? '/usr/local/bin:/usr/bin:/bin',
    TMPDIR: plan.layout.root,
  };
}

/**
 * The daemon a run started: its child, its pid and the identity that pid was recorded under.
 * `stop()` is the only way this harness signals it, and it refuses on any identity change.
 */
function launchedDaemon({ child, pid, binary, platform }) {
  const registry = new ProcessRegistry({
    probe: (pidToProbe) => probeIdentity(pidToProbe, platform),
    signal: (pidToSignal, sig) => signalPid(pidToSignal, sig, platform),
    platform,
  });
  return {
    child,
    pid,
    /** Records the pid with the identity observed at spawn; a mismatch refuses the run outright. */
    async record() {
      // Between fork and exec the child still reports this runtime's executable (seen on Linux under
      // Bun as /proc/<pid>/exe -> bun). Only that exact pre-exec identity is waited out, bounded;
      // any other executable is still refused at once.
      const deadline = Date.now() + 5_000;
      for (;;) {
        try {
          return await registry.record(pid, { role: 'f3-daemon', executable: binary });
        } catch (error) {
          const live = await probeIdentity(pid, platform);
          const preExec = error?.code === 'IDENTITY_MISMATCH' && live?.executable === process.execPath;
          if (!preExec || Date.now() > deadline) throw error;
          await new Promise((resolve) => setTimeout(resolve, 20));
        }
      }
    },
    /** False when the recorded pid no longer runs the binary this run launched (or is gone). */
    async stillOurs() {
      const state = await registry.check(pid);
      return state === 'match';
    },
    /** SIGTERM, then SIGKILL after `graceMs`. Never signals a pid that stopped matching. */
    async stop({ graceMs = 15_000 } = {}) {
      // The child may have exited on its own before teardown; its own fields say so without a wait.
      if (child.exitCode !== null || child.signalCode !== null) return 'already-exited';
      const term = await registry.kill(pid, 'SIGTERM');
      if (!term) return 'already-gone';
      // An exit between the signal and the waiter leaves no 'exit' event to observe.
      if (child.exitCode !== null || child.signalCode !== null) return 'terminated';
      try {
        await waitExit(child, graceMs);
        return 'terminated';
      } catch {
        await registry.kill(pid, 'SIGKILL');
        return 'killed';
      }
    },
  };
}

/**
 * Gives this run's private macOS HOME its own unlocked default keychain. The broker keeps its device
 * key in the login keychain, and the daemon finds that through HOME.
 */
async function ensureRunKeychain(plan) {
  if (plan.platform !== 'mac') return;
  if (!isInside(plan.layout.home, plan.layout.root, plan.platform)) {
    throw new GuardError('ENV_NOT_ISOLATED', `keychain home ${plan.layout.home} is outside the run root`);
  }
  const file = path.join(plan.layout.home, 'Library', 'Keychains', 'login.keychain-db');
  if (existsSync(file)) return;
  mkdirSync(path.dirname(file), { recursive: true, mode: 0o700 });
  mkdirSync(path.join(plan.layout.home, 'Library', 'Preferences'), { recursive: true, mode: 0o700 });
  for (const args of [
    ['create-keychain', '-p', 'f3', file],
    ['list-keychains', '-d', 'user', '-s', file],
    ['default-keychain', '-d', 'user', '-s', file],
    ['unlock-keychain', '-p', 'f3', file],
    ['set-keychain-settings', file],
  ]) {
    const result = await run('/usr/bin/security', args, { env: { ...runEnv(plan), HOME: plan.layout.home } });
    if (result.status !== 0) throw new Error(`security ${args[0]} exited ${result.status}: ${result.stderr}`);
  }
}

/**
 * Starts the isolated daemon, records the pid, then waits for its own readiness line, bounded.
 *
 * The pid is recorded before the wait: a daemon that never prints readiness is still a process this
 * run started, and a failed wait must not leave it behind. Two things are observed rather than
 * assumed: the `spawn` event (pid exists in the process table once it fires, so the identity probe
 * is not racing the OS) and the readiness line. `ready` gets a handler immediately, because a
 * record failure must not turn it into an unhandled rejection. If the pid does not run the binary
 * this run launched, the child is killed through the handle from spawn (never the pid).
 */
async function startRunDaemon({ plan, binaries, readyTimeoutMs = 120_000, extraArgs = [], readyProbe = null }) {
  await ensureRunKeychain(plan);
  const logFile = path.join(plan.layout.logs, 'daemon.log');
  const started = await startDaemon({ cliPath: binaries.ferryx, env: runEnv(plan), logFile, cwd: plan.layout.root, readyTimeoutMs, extraArgs, readyProbe });
  const daemon = launchedDaemon({ ...started, binary: binaries.ferryx, platform: plan.platform });
  const ready = started.ready;
  ready.catch(() => {});
  try {
    await Promise.race([
      new Promise((resolve, reject) => {
        started.child.once('spawn', resolve);
        started.child.once('error', reject);
      }),
      ready,
    ]);
    await daemon.record();
    await ready;
  } catch (error) {
    try {
      await daemon.stop();
    } catch {
      started.child.kill('SIGKILL');
    }
    throw error;
  }
  return daemon;
}

/** Writes evidence for one attempt and returns its receipt record (path relative to the run root). */
function writeEvidence(layout, scenarioId, attempt, name, text) {
  const file = path.join(attemptDir(layout, scenarioId, attempt), name);
  mkdirSync(path.dirname(file), { recursive: true });
  writeFileSync(file, text, { mode: 0o600 });
  return evidenceRecord(layout, file, path.extname(name).slice(1) || 'txt');
}

/**
 * Canary hits across every file this attempt captured, plus the daemon log.
 *
 * The scan reads what was written, not what the scenario meant to write: evidence a scenario forgot
 * to declare still counts, and the one file the daemon itself appends to is never exempt.
 */
export function countCanaryInOutputs(dir, extraFiles = []) {
  const files = [...extraFiles];
  if (existsSync(dir)) {
    for (const name of readdirSync(dir)) files.push(path.join(dir, name));
  }
  return files.reduce((total, file) => {
    if (!existsSync(file) || !statSync(file).isFile()) return total;
    return total + countCanary(readFileSync(file, 'utf8'));
  }, 0);
}

/**
 * F3-04.a: a forged capability must not name anyone.
 *
 * Parsed with the same reader F3-03.c uses, so `principal: anonymous` (the object rendering) and a
 * bare `anonymous` both count, and any other principal or an error does not.
 */
export function anonymousAssertion(whoami) {
  const lines = String(whoami ?? '').split(/\r?\n/).map((line) => line.trim()).filter(Boolean);
  return { id: 'F3-04.a', ok: principalFromWhoami(whoami) === 'anonymous', observed: lines.join(' | ') || '(no output)' };
}

/** How long the pane may take to write its two files before the attempt fails. */
export const PANE_FILES_DEADLINE_MS = 30_000;

/**
 * Polls `probe` until it returns something truthy, or returns null at the deadline.
 *
 * The interval re-reads state this run itself created (a file a pane just wrote, a broker list
 * this run's own request just populated). It is not a fixed wait for something to become true on
 * its own, which is why the bound is a deadline rather than a sleep count.
 */
async function pollUntil(probe, { deadlineMs = 30_000, intervalMs = 100 } = {}) {
  const deadline = Date.now() + deadlineMs;
  for (;;) {
    const value = await probe();
    if (value) return value;
    if (Date.now() >= deadline) return null;
    await new Promise((resolve) => { setTimeout(resolve, intervalMs); });
  }
}

/** One path as a single-quoted POSIX shell word, so a run root with spaces still works. */
export function shQuote(value) {
  // Close the quote, emit an escaped quote, reopen it: the classic POSIX single-quote idiom.
  return "'" + String(value).split("'").join("'\\''") + "'";
}

/** First non-empty line of a CLI's output, for a receipt note that names what happened. */
function firstLine(text) {
  return String(text ?? '').split(/\r?\n/).map((line) => line.trim()).filter(Boolean)[0] ?? '';
}

/**
 * Sends one request and appends both halves to the transcript the receipt keeps.
 *
 * The transcript is the raw wire JSON, so a reviewer can replay an attempt without reading this
 * file: `{ request, reply }` per line, in the order the daemon saw them.
 */
async function sendWire(socketPath, transcript, request) {
  const reply = await daemonRequest(socketPath, request);
  transcript.push({ request, reply });
  return reply;
}

/**
 * Creates the run-owned workspace root and initializes it as a git repository.
 *
 * `RegisterWorkspace` canonicalizes the root and requires a project directory; `WorktreeManager`
 * accepts a non-Git folder as a terminal-only workspace, so a host without `git` still registers,
 * but the receipt says which of the two this run got.
 */
async function initWorkspaceRepo(repoRoot) {
  mkdirSync(repoRoot, { recursive: true, mode: 0o700 });
  const init = await run('git', ['init', '--quiet'], { cwd: repoRoot, deadlineMs: 30_000 });
  return { repoRoot, git: init.status === 0, detail: firstLine(init.stderr) };
}

/**
 * The principal a `vault whoami` printout names.
 *
 * `print_result` renders an object as `key: value` lines, so the principal arrives as
 * `principal: ferryx:<workspace>:<session>`; its scalar branch would print the bare principal.
 * Anything else (an error, an empty file) yields no principal and the assertion fails.
 */
export function principalFromWhoami(text) {
  const lines = String(text ?? '').split(/\r?\n/).map((line) => line.trim()).filter(Boolean);
  for (const line of lines) {
    const match = /^principal:\s*(\S+)$/.exec(line);
    if (match) return match[1];
  }
  if (lines.length === 1 && !/\s/.test(lines[0])) return lines[0];
  return '';
}

/** A KEY=VALUE environment dump as a map. Values keep their own '=' and stay verbatim. */
export function parseEnvDump(text) {
  const vars = new Map();
  for (const line of String(text ?? '').split(/\r?\n/)) {
    const at = line.indexOf('=');
    if (at <= 0) continue;
    vars.set(line.slice(0, at), line.slice(at + 1));
  }
  return vars;
}

/**
 * F3-01: an isolated daemon serves the broker and advertises `vaultBrokerV1`.
 *
 * Each assertion reads a surface the product itself exposes rather than a fact this runner set up:
 * `vault status --json` prints the broker's own status reply (the CLI asks the agent surface first
 * and falls back to `VaultStatusV1` on the daemon socket when no agent endpoint answers), the
 * daemon's `GetCapabilities` reply is read over the control socket the CLI also uses, and the
 * rendezvous is the file the broker bound at `runtime/vault-agent.sock`.
 *
 * Both status shapes are accepted for the epoch because they are two different product wire types:
 * the agent `Status` struct spells it `writer_epoch`, `VaultBrokerStatus` spells it `writerEpoch`.
 * A status with neither field is the failure, not a parse the runner guessed at.
 */
async function scenarioBrokerAdvertised({ plan, binaries, attempt }) {
  const env = cliEnv(plan);
  const evidence = [];
  const notes = [];
  const statusRun = await vaultCli({ cliPath: binaries.cli, env, args: ['vault', 'status', '--json'], cwd: plan.layout.root });
  evidence.push(writeEvidence(plan.layout, 'F3-01', attempt, 'status.json', `${statusRun.stdout}${statusRun.stderr}`));
  const status = parseJsonOutput(statusRun);
  notes.push(`vault status --json exited ${statusRun.status}`);

  const epoch = statusWriterEpoch(status);
  const assertions = [
    {
      id: 'F3-01.a',
      ok: status?.ready === true,
      observed: status
        ? `status ready=${JSON.stringify(status.ready)}${status.code ? ` (code ${status.code})` : ''}`
        : `no JSON status from \`vault status --json\` (exit ${statusRun.status}): ${firstLine(statusRun.stderr) || firstLine(statusRun.stdout) || '(no output)'}`,
    },
    {
      id: 'F3-01.b',
      ok: epoch !== null && epoch > 0,
      observed: epoch === null
        ? `status carries neither writerEpoch nor writer_epoch: ${firstLine(statusRun.stdout) || '(empty)'}`
        : `writer epoch ${epoch}`,
    },
  ];

  // .c: the daemon's own capability list, not the CLI's opinion of it. `vaultBrokerV1` is
  // advertised only while this generation holds the writer lock, so its presence is the daemon
  // saying it can serve the vault right now.
  const socket = daemonSocketPath(plan.layout.runtime);
  const capabilitiesReply = await daemonRequest(socket, DAEMON_WIRE.getCapabilities())
    .catch((error) => ({ type: 'client-error', message: error.message }));
  evidence.push(writeEvidence(plan.layout, 'F3-01', attempt, 'capabilities.json', `${JSON.stringify(capabilitiesReply, null, 2)}\n`));
  const capabilities = Array.isArray(capabilitiesReply?.capabilities)
    ? capabilitiesReply.capabilities.map(String)
    : [];
  assertions.push({
    id: 'F3-01.c',
    ok: capabilities.includes(VAULT_BROKER_CAPABILITY),
    observed: capabilities.includes(VAULT_BROKER_CAPABILITY)
      ? `GetCapabilities advertises ${VAULT_BROKER_CAPABILITY} among ${capabilities.length} name(s)`
      : `GetCapabilities reply has no ${VAULT_BROKER_CAPABILITY} (${capabilities.length} name(s): ${capabilities.slice(0, 12).join(', ') || JSON.stringify(capabilitiesReply).slice(0, 200)})`,
  });
  notes.push(`${capabilities.length} capability name(s) advertised`);

  // .d: the rendezvous the pane's KEYFERRYX_SOCKET will point at. A socket is not enough: the
  // 0600 bind is the only thing separating this local user's panes from another user's process.
  const agentSocket = path.join(plan.layout.runtime, VAULT_AGENT_SOCKET_FILE);
  const rendezvous = readSocketFacts(agentSocket);
  assertions.push({
    id: 'F3-01.d',
    ok: rendezvous.exists && rendezvous.socket === true && rendezvous.mode === 0o600 && rendezvous.symlink === false,
    observed: describeSocketFacts(rendezvous),
  });
  notes.push(rendezvous.exists ? `${agentSocket} mode ${rendezvous.mode === null ? '(unknown)' : rendezvous.mode.toString(8)}` : `${agentSocket} is absent`);

  return { runId: plan.runId, scenario: 'F3-01', lane: plan.lane, attempt, assertions, evidence, notes: notes.join('\n') };
}

/**
 * The writer epoch a status reply carries, or null when it carries none.
 *
 * Two product shapes reach here: the agent `Status` reply (`writer_epoch`) and the daemon's
 * `VaultBrokerStatus` (`writerEpoch`). A non-number in either place yields null rather than 0, so
 * "the field is missing" and "the epoch is zero" stay distinguishable in the receipt.
 */
export function statusWriterEpoch(status) {
  if (!status || typeof status !== 'object') return null;
  for (const field of ['writerEpoch', 'writer_epoch']) {
    const value = status[field];
    if (typeof value === 'number' && Number.isFinite(value)) return value;
  }
  return null;
}

/** Filesystem facts about one socket path, read without following a symlink. */
export function readSocketFacts(file) {
  try {
    const stats = lstatSync(file);
    return {
      exists: true,
      socket: stats.isSocket(),
      symlink: stats.isSymbolicLink(),
      mode: stats.mode & 0o777,
    };
  } catch {
    return { exists: false, socket: false, symlink: false, mode: null };
  }
}

/** One socket's facts as a sentence the receipt can carry. */
export function describeSocketFacts(facts) {
  if (!facts.exists) return 'the agent rendezvous does not exist';
  const parts = [
    facts.symlink ? 'a symlink' : facts.socket ? 'a Unix socket' : 'not a socket',
    facts.mode === null ? 'mode unknown' : `mode 0${facts.mode.toString(8)}`,
  ];
  return parts.join(', ');
}

/**
 * F3-02: a second daemon on the same vault home is refused without disturbing the first.
 *
 * The second daemon is a real second generation: its own `FERRYX_RUNTIME_DIR` (so its control and
 * agent sockets cannot collide with the first) but the same `FERRYX_VAULT_HOME`, which is the only
 * thing that matters for `broker.lock`. `VaultBrokerSlot::publish` publishes a degraded status
 * instead of failing when the lock is already held, so the daemon still starts and answers; what it
 * cannot do is advertise `vaultBrokerV1`.
 *
 * Order matters for .c: the first daemon is re-read *after* the second one started, because the
 * failure this guards against is the contender disturbing the incumbent, not the incumbent's own
 * state before the attempt.
 */
async function scenarioSecondDaemonBusy({ plan, binaries, attempt }) {
  const evidence = [];
  const notes = [];
  const secondRuntime = path.join(plan.layout.root, 'run-second');
  const secondLogs = path.join(plan.layout.root, 'logs-second');
  // The daemon-wide lock lives under FERRYX_DATA_DIR (server.rs get_persistent_lock_path), so a
  // second daemon sharing the first one's data dir exits on that lock before the vault broker is
  // ever asked. Only the vault home is shared: that is the contention this scenario measures.
  const secondData = path.join(plan.layout.root, 'data-second');
  const secondSessions = path.join(plan.layout.root, 'sessions-second');
  mkdirSync(secondRuntime, { recursive: true, mode: 0o700 });
  mkdirSync(secondLogs, { recursive: true, mode: 0o700 });
  mkdirSync(secondData, { recursive: true, mode: 0o700 });
  mkdirSync(secondSessions, { recursive: true, mode: 0o700 });
  const secondPlan = {
    ...plan,
    // Its own runtime (so its sockets cannot collide) and its own log: readiness is observed by
    // reading that log back, and the first daemon's ready line is already in the shared one.
    layout: { ...plan.layout, runtime: secondRuntime, logs: secondLogs, data: secondData, sessions: secondSessions },
    env: { ...plan.env, FERRYX_RUNTIME_DIR: secondRuntime, FERRYX_DATA_DIR: secondData, FERRYX_SESSION_DIR: secondSessions },
  };
  const secondEnv = cliEnv(secondPlan);
  let second = null;
  const assertions = [];
  try {
    second = await startRunDaemon({ plan: secondPlan, binaries });
    notes.push(`second daemon pid ${second.pid} started on ${secondRuntime} sharing ${plan.layout.vaultHome}`);

    const secondStatusRun = await vaultCli({ cliPath: binaries.cli, env: secondEnv, args: ['vault', 'status', '--json'], cwd: plan.layout.root });
    const secondText = `${secondStatusRun.stdout}${secondStatusRun.stderr}`;
    evidence.push(writeEvidence(plan.layout, 'F3-02', attempt, 'second-status.json', secondText));
    const secondStatus = parseJsonOutput(secondStatusRun);
    notes.push(`second vault status --json exited ${secondStatusRun.status}`);

    // .a: the busy refusal is a stable wire code, `VaultBrokerError::Busy.code()`. It arrives either
    // in the status document (`code: BROKER_BUSY`) or, for a status the CLI turns into an error, in
    // the printed message; either is the same refusal, so both are accepted and named.
    const busyInDocument = String(secondStatus?.code ?? '') === 'BROKER_BUSY';
    const busyInText = /\bBROKER_BUSY\b/.test(secondText);
    assertions.push({
      id: 'F3-02.a',
      ok: busyInDocument || busyInText,
      observed: busyInDocument
        ? `second status carried code BROKER_BUSY with ready=${JSON.stringify(secondStatus?.ready)}`
        : busyInText
          ? `second status printed BROKER_BUSY: ${firstLine(secondText)}`
          : `second status named no BROKER_BUSY: ${firstLine(secondText) || '(no output)'}`,
    });

    // .b: no writer lock, no capability. Read from the second daemon's own control socket rather
    // than inferred from .a, because these are two separate code paths in `GetCapabilities`.
    const secondCapabilities = await daemonRequest(daemonSocketPath(secondRuntime), DAEMON_WIRE.getCapabilities())
      .catch((error) => ({ type: 'client-error', message: error.message }));
    evidence.push(writeEvidence(plan.layout, 'F3-02', attempt, 'second-capabilities.json', `${JSON.stringify(secondCapabilities, null, 2)}\n`));
    const names = Array.isArray(secondCapabilities?.capabilities) ? secondCapabilities.capabilities.map(String) : [];
    assertions.push({
      id: 'F3-02.b',
      ok: names.length > 0 && !names.includes(VAULT_BROKER_CAPABILITY),
      observed: names.length === 0
        ? `second GetCapabilities answered nothing usable: ${JSON.stringify(secondCapabilities).slice(0, 300)}`
        : `second advertises ${names.length} capability name(s), none of them ${VAULT_BROKER_CAPABILITY}`,
    });

    const firstStatusRun = await vaultCli({ cliPath: binaries.cli, env: cliEnv(plan), args: ['vault', 'status', '--json'], cwd: plan.layout.root });
    evidence.push(writeEvidence(plan.layout, 'F3-02', attempt, 'first-status-after.json', `${firstStatusRun.stdout}${firstStatusRun.stderr}`));
    const firstStatus = parseJsonOutput(firstStatusRun);
    assertions.push({
      id: 'F3-02.c',
      ok: firstStatus?.ready === true,
      observed: firstStatus
        ? `first daemon still ready=${JSON.stringify(firstStatus.ready)}${firstStatus.code ? ` (code ${firstStatus.code})` : ''}`
        : `first daemon answered no JSON status after the second started (exit ${firstStatusRun.status}): ${firstLine(firstStatusRun.stderr) || firstLine(firstStatusRun.stdout) || '(no output)'}`,
    });
    notes.push(`first vault status --json exited ${firstStatusRun.status}`);
  } finally {
    // The contender is this run's own child; it never outlives the attempt, pass or fail.
    if (second) {
      const outcome = await second.stop().catch((error) => `stop failed: ${error.message}`);
      notes.push(`second daemon ${outcome}`);
    }
  }
  return { runId: plan.runId, scenario: 'F3-02', lane: plan.lane, attempt, assertions, evidence, notes: notes.join('\n') };
}

/**
 * F3-03: a daemon-spawned pane holds KEYFERRYX_SOCKET and KEYFERRYX_SESSION_TOKEN, holds no other
 * KEYFERRYX_* value and no canary, and that token resolves to ferryx:<workspace>:<session>.
 *
 * The pane is real: a `spawn` over the daemon's control socket with `shell: /bin/sh`, then one
 * `write` of a shell line that dumps its environment and asks the CLI who it is. Nothing is
 * asserted about this runner's own environment, which would be a pass about a process the daemon
 * never touched. A refused register or spawn is a FAIL carrying the raw reply, never NOT_RUN.
 */
async function scenarioPaneCapability({ plan, binaries, attempt }) {
  const socket = daemonSocketPath(plan.layout.runtime);
  const workspaceId = `f3-pane-${plan.runId}`;
  const dir = attemptDir(plan.layout, 'F3-03', attempt);
  mkdirSync(dir, { recursive: true, mode: 0o700 });
  const envFile = path.join(dir, 'pane-env.txt');
  const whoamiFile = path.join(dir, 'pane-whoami.txt');
  const evidence = [];
  const assertions = [];
  const wire = [];
  const notes = [];
  // Every exit path keeps the transcript: a refusal is exactly what a reviewer needs to see.
  const transcript = () => {
    evidence.push(writeEvidence(plan.layout, 'F3-03', attempt, 'pane-wire.json', `${JSON.stringify(wire, null, 2)}\n`));
    return evidence;
  };

  const repo = await initWorkspaceRepo(path.join(plan.layout.root, 'pane-workspace'));
  notes.push(repo.git
    ? `workspace ${workspaceId} registered from ${repo.repoRoot} (git repository)`
    : `workspace ${workspaceId} registered from ${repo.repoRoot} (plain folder, git init failed: ${repo.detail || 'no stderr'})`);

  const registered = await sendWire(socket, wire, DAEMON_WIRE.registerWorkspace(workspaceId, repo.repoRoot));
  if (registered.type !== 'registerWorkspaceOk') {
    return {
      assertions: [],
      evidence: transcript(),
      notes: `${notes.join('\n')}\ndaemon refused registerWorkspace: ${JSON.stringify(registered)}`,
    };
  }

  const spawned = await sendWire(socket, wire, DAEMON_WIRE.spawn({
    clientRequestId: randomUUID(), workspaceId, shell: '/bin/sh',
  }));
  if (spawned.type !== 'spawnOk' || typeof spawned.sessionId !== 'string') {
    return {
      assertions: [],
      evidence: transcript(),
      notes: `${notes.join('\n')}\ndaemon refused spawn: ${JSON.stringify(spawned)}`,
    };
  }
  const sessionId = spawned.sessionId;
  notes.push(`spawned pane session ${sessionId} with shell /bin/sh`);

  const line = `env > ${shQuote(envFile)}; ${shQuote(binaries.cli)} vault whoami > ${shQuote(whoamiFile)} 2>&1\n`;
  const written = await sendWire(socket, wire, DAEMON_WIRE.write(sessionId, line));
  if (written.type !== 'writeOk') {
    return {
      assertions: [],
      evidence: transcript(),
      notes: `${notes.join('\n')}\ndaemon refused write: ${JSON.stringify(written)}`,
    };
  }

  const ready = await pollUntil(
    () => existsSync(envFile) && existsSync(whoamiFile),
    { deadlineMs: PANE_FILES_DEADLINE_MS },
  );
  if (!ready) {
    const missing = [envFile, whoamiFile].filter((file) => !existsSync(file));
    return {
      assertions: [],
      evidence: transcript(),
      notes: `${notes.join('\n')}\nthe pane wrote no ${missing.join(', ')} within ${PANE_FILES_DEADLINE_MS}ms`,
    };
  }

  const envText = readFileSync(envFile, 'utf8');
  const whoamiText = readFileSync(whoamiFile, 'utf8');
  evidence.push(evidenceRecord(plan.layout, envFile, 'txt'));
  evidence.push(evidenceRecord(plan.layout, whoamiFile, 'txt'));
  const vars = parseEnvDump(envText);

  // .a: both halves of the rendezvous, each carrying a value. The token is a capability, so the
  // observation records its presence and length rather than the value itself.
  const required = ['KEYFERRYX_SOCKET', 'KEYFERRYX_SESSION_TOKEN'];
  const missingRequired = required.filter((name) => (vars.get(name) ?? '').length === 0);
  assertions.push({
    id: 'F3-03.a',
    ok: missingRequired.length === 0,
    observed: missingRequired.length === 0
      ? `KEYFERRYX_SOCKET=${vars.get('KEYFERRYX_SOCKET')}, KEYFERRYX_SESSION_TOKEN present (${vars.get('KEYFERRYX_SESSION_TOKEN').length} chars)`
      : `missing or empty: ${missingRequired.join(', ')}`,
  });

  // .b: every other KEYFERRYX_* name is present but empty, or absent. Names and lengths only: a
  // value here would be exactly the secret the assertion is about.
  const others = [...vars.keys()].filter((name) => name.startsWith('KEYFERRYX_') && !required.includes(name));
  const carrying = others.filter((name) => (vars.get(name) ?? '').length > 0);
  assertions.push({
    id: 'F3-03.b',
    ok: carrying.length === 0,
    observed: carrying.length === 0
      ? `no other KEYFERRYX_* variable carries a value (${others.length} empty or absent)`
      : `carry a value: ${carrying.map((name) => `${name} (${vars.get(name).length} chars)`).join(', ')}`,
  });

  // .c: the pane's own token names a session principal, not a self-declared identity.
  const principal = principalFromWhoami(whoamiText);
  assertions.push({
    id: 'F3-03.c',
    ok: /^ferryx:[^:]+:[^:]+$/.test(principal),
    observed: principal ? `whoami printed ${principal}` : `whoami printed no principal: ${firstLine(whoamiText) || '(empty)'}`,
  });

  // .d: the pane environment carries no canary in any encoding.
  const canaryHits = countCanary(envText);
  assertions.push({
    id: 'F3-03.d',
    ok: canaryHits === 0,
    observed: `${canaryHits} canary hit(s) across ${vars.size} variable(s)`,
  });

  const closed = await daemonRequest(socket, DAEMON_WIRE.close(sessionId))
    .catch((error) => ({ type: 'client-error', message: error.message }));
  wire.push({ request: DAEMON_WIRE.close(sessionId), reply: closed });
  transcript();
  return { runId: plan.runId, scenario: 'F3-03', lane: plan.lane, attempt, assertions, evidence, notes: notes.join('\n') };
}

/**
 * How long the forged-token lease request may sit on the broker's owner approval before the
 * runner gives up on observing it. The pinned broker parks an `Ask` for 120 s and answers the
 * timeout with `REJECTED`, never a grant, so this bound only shortens the observation.
 */
export const LEASE_ASK_DEADLINE_MS = 30_000;

/** An audit line's JSON object, or null when the line is not an entry this runner understands. */
function auditEntry(line) {
  try {
    const parsed = JSON.parse(String(line));
    return parsed && typeof parsed === 'object' ? parsed : null;
  } catch {
    return null;
  }
}

/**
 * Reads the pending approvals the owner surface reports and returns the one for `itemId`.
 *
 * `vault approvals --json` is the same list the approval card renders (`approvals.list`), so a
 * match here is the owner's own view of a parked request, not a guess from the agent side.
 */
async function pendingApprovalFor({ cliPath, env, cwd, itemId }) {
  const result = await vaultCli({ cliPath, env, args: ['vault', 'approvals', '--json'], cwd });
  const parsed = parseJsonOutput(result);
  const list = Array.isArray(parsed) ? parsed : [];
  const match = list.find((entry) => entry?.item_id === itemId || entry?.itemId === itemId)
    ?? list.find((entry) => entry?.kind?.kind === 'lease' || entry?.kind?.kind === 'Lease');
  return { result, list, match };
}

/**
 * The value F3-04 seeds. Fixed and deliberately not the canary: the canary scan must stay a probe
 * for leaks, not fire on the one secret this run wrote on purpose.
 */
export const F3_SEED_VALUE = 'f3-seed-value-not-a-canary';

/**
 * Grants exactly one scripted presence approval to one owner command, then proves it was spent.
 *
 * The daemon starts with an empty script, which the broker answers as a denial, so nothing else in
 * the run is approved. Here one `approve` is appended immediately before `command` and the script
 * is read back afterwards: an outcome the command did not consume (an owner verb that never asked
 * for presence) is wiped at once, so it cannot approve some later operation by accident.
 */
async function withOneApproval(plan, notes, label, command) {
  appendPresenceOutcomes({ layout: plan.layout, runId: plan.runId, outcomes: ['approve'] });
  const result = await command();
  const left = readPresenceScript(plan.layout.presenceScript).outcomes;
  if (left.length > 0) {
    writePresenceScript({ layout: plan.layout, runId: plan.runId, outcomes: [] });
    notes.push(`${label}: ${left.length} scripted outcome(s) left unconsumed; script reset to empty`);
  } else {
    notes.push(`${label}: the one scripted approval was consumed`);
  }
  return result;
}

/**
 * F3-04: replace the capability with 64 random hex chars.
 *
 * .a asks the CLI who it is (must be `anonymous`). Before .b the owner seeds one `api_key` item
 * (`f3-seed`), an owner write that needs presence, so exactly one scripted approval is granted to
 * that command alone. .b asks for a lease on it and requires the broker to park it as a pending
 * owner approval instead of granting it. .c reads the owner audit chain and requires a row naming
 * the `anonymous` principal, which is what the broker bound the forged token to. A parked request
 * writes no audit row until it is decided, so the runner rejects it the way the owner would, with
 * one scripted approval for that reject, and the request's own reply then proves .b a second time:
 * `REJECTED`, never a lease.
 */
async function scenarioForgedCapability({ plan, binaries, attempt }) {
  const forged = randomBytes(32).toString('hex');
  const env = { ...cliEnv(plan), KEYFERRYX_SESSION_TOKEN: forged };
  const evidence = [];
  const notes = [`forged token of ${forged.length} hex chars`];
  const whoami = await vaultCli({ cliPath: binaries.cli, env, args: ['vault', 'whoami'], cwd: plan.layout.root });
  evidence.push(writeEvidence(plan.layout, 'F3-04', attempt, 'whoami-anon.txt', `${whoami.stdout}${whoami.stderr}`));
  const assertions = [anonymousAssertion(whoami.stdout)];
  notes.push(`whoami exited ${whoami.status}`);
  const partial = (notRunReason = null) => {
    const result = { runId: plan.runId, scenario: 'F3-04', lane: plan.lane, attempt, assertions, evidence, notes: notes.join('\n') };
    if (notRunReason) result.notRunReason = notRunReason;
    return result;
  };
  const ownerEnv = cliEnv(plan);
  const ownerArgs = (args) => vaultCli({ cliPath: binaries.cli, env: ownerEnv, args, cwd: plan.layout.root });

  // .b needs an item the broker can resolve a lease for. The script variable rides only on this
  // command; the daemon reads the script it was started with either way, and the single appended
  // outcome is what actually scopes the approval.
  const seedEnv = { ...ownerEnv, [VAULT_ENV.PRESENCE_SCRIPT]: plan.layout.presenceScript };
  const seedArgs = ['vault', 'add', 'api_key', '--title', 'f3-seed', '--tag', 'f3', '--stdin'];
  const seeded = await withOneApproval(plan, notes, 'seed', () => vaultCli({
    cliPath: binaries.cli, env: seedEnv, args: seedArgs, cwd: plan.layout.root, stdin: F3_SEED_VALUE,
  }));
  evidence.push(writeEvidence(plan.layout, 'F3-04', attempt, 'seed.txt', `$ ${seedArgs.join(' ')} < (fixed non-canary value)\n${seeded.stdout}${seeded.stderr}`));
  notes.push(`seeded api_key f3-seed (tag f3) from stdin: add exited ${seeded.status}`);

  // The seeded item is preferred by title; with no item at all the two remaining assertions are
  // NOT_RUN with that reason rather than blamed on the broker.
  const list = await ownerArgs(['vault', 'list', '--json']);
  evidence.push(writeEvidence(plan.layout, 'F3-04', attempt, 'owner-list.json', `${list.stdout}${list.stderr}`));
  const listed = parseJsonOutput(list);
  const items = Array.isArray(listed) ? listed : Array.isArray(listed?.items) ? listed.items : [];
  const seedItem = items.find((item) => item?.title === 'f3-seed' && typeof item?.id === 'string');
  const itemId = seedItem?.id ?? items.map((item) => item?.id).find((id) => typeof id === 'string');
  if (!itemId) {
    return partial(`no vault item to request a lease for: \`${binaries.cli} vault list --json\` exited ${list.status} and listed ${items.length} item(s)`);
  }
  notes.push(`lease requested for item ${itemId}${seedItem ? ' (the f3-seed item)' : ' (not the f3-seed item)'}`);

  // The request is started rather than awaited: the approval exists only while the CLI is parked on
  // it. `killAfterMs` is a bound on the observation, not the expected path.
  const requestRun = vaultCli({
    cliPath: binaries.cli,
    env,
    args: ['vault', 'request', '--item', itemId, '--purpose', 'browser:https://f3.example.test', '--reason', 'F3-04.b forged capability'],
    cwd: plan.layout.root,
    killAfterMs: LEASE_ASK_DEADLINE_MS,
  }).catch((error) => ({ status: null, signal: null, stdout: '', stderr: String(error?.message ?? error), killed: false }));
  let settled = false;
  const settledMarker = { settled: true };
  requestRun.then(() => { settled = true; });
  // Each probe is one CLI process, so the interval is coarser than a file read.
  const observed = await pollUntil(async () => {
    if (settled) return settledMarker;
    const { match } = await pendingApprovalFor({ cliPath: binaries.cli, env: ownerEnv, cwd: plan.layout.root, itemId });
    return match ?? null;
  }, { deadlineMs: LEASE_ASK_DEADLINE_MS, intervalMs: 250 });
  const parked = observed && observed !== settledMarker ? observed : null;
  // Deciding the parked request is what makes the broker write the audit row .c reads. The reject
  // is an owner decision, so it gets exactly one scripted approval of its own.
  let rejectNote = 'no parked approval to reject';
  if (parked) {
    const rejected = await withOneApproval(plan, notes, 'reject', () => ownerArgs(['vault', 'reject', String(parked.id)]));
    evidence.push(writeEvidence(plan.layout, 'F3-04', attempt, 'reject.txt', `$ vault reject ${parked.id}\n${rejected.stdout}${rejected.stderr}`));
    rejectNote = `owner reject exited ${rejected.status}`;
  }
  const request = await requestRun;
  evidence.push(writeEvidence(plan.layout, 'F3-04', attempt, 'request.txt', `$ vault request --item ${itemId} --purpose browser:https://f3.example.test\n${request.stdout}${request.stderr}`));
  notes.push(rejectNote);
  const granted = /\blease_id\b|\btoken\b/.test(String(request.stdout));
  const requestOutcome = request.killed ? `killed at ${LEASE_ASK_DEADLINE_MS}ms` : `exited ${request.status}`;
  assertions.push({
    id: 'F3-04.b',
    ok: Boolean(parked) && !granted,
    observed: parked
      ? `parked as pending approval ${parked.id} for principal ${parked.principal}; request ${requestOutcome}${granted ? ', but printed a grant' : ' and printed no grant'}`
      : `no pending approval for item ${itemId}; request ${requestOutcome}: ${firstLine(request.stderr) || firstLine(request.stdout) || '(no output)'}`,
  });
  notes.push(`request_lease ${requestOutcome}`);

  const audit = await ownerArgs(['vault', 'audit', 'tail', '--n', '200', '--json']);
  evidence.push(writeEvidence(plan.layout, 'F3-04', attempt, 'audit.json', `${audit.stdout}${audit.stderr}`));
  const tail = parseJsonOutput(audit);
  const entries = (Array.isArray(tail) ? tail : []).map(auditEntry).filter(Boolean);
  const anonymous = entries.filter((entry) => entry.principal === 'anonymous');
  const principals = [...new Set(entries.map((entry) => entry.principal ?? '(none)'))];
  assertions.push({
    id: 'F3-04.c',
    ok: anonymous.length > 0,
    observed: anonymous.length > 0
      ? `${anonymous.length} audit row(s) name principal anonymous (first: seq ${anonymous[0].seq}, event ${anonymous[0].event})`
      : `no audit row names principal anonymous (${entries.length} row(s) read; principals: ${principals.join(', ') || 'none'})`,
  });
  notes.push(`audit tail exited ${audit.status} with ${entries.length} row(s)`);

  return partial();
}
/**
 * The environment the CLI is driven with: the run's own.
 *
 * KEYFERRYX_SESSION_TOKEN and KEYFERRYX_SOCKET are removed so a capability cannot arrive from the
 * operator's shell; only a token this runner mints or a pane helper hands out can be present.
 * The presence script variable is removed too: only the F3-04 seed command carries it.
 */
function cliEnv(plan) {
  const env = runEnv(plan);
  delete env.KEYFERRYX_SESSION_TOKEN;
  delete env.KEYFERRYX_SOCKET;
  delete env[VAULT_ENV.PRESENCE_SCRIPT];
  return env;
}

/** One receipt per selected scenario. */
const ATTEMPTS = Object.freeze({
  'F3-01': scenarioBrokerAdvertised,
  'F3-02': scenarioSecondDaemonBusy,
  'F3-03': scenarioPaneCapability,
  'F3-04': scenarioForgedCapability,
  'F3-06': (context) => scenarioSelfApproval({ ...context, env: cliEnv(context.plan) }),
  'F3-07': (context) => scenarioPinnedExec({ ...context, env: cliEnv(context.plan) }),
  'F3-08': (context) => scenarioHttpOrigins({ ...context, env: cliEnv(context.plan) }),
  'F3-10': (context) => scenarioHandover({ ...context, env: cliEnv(context.plan), startRunDaemon }),
  'F3-11': (context) => scenarioHolderVault({ ...context, env: cliEnv(context.plan), startRunDaemon }),
  'F3-12': (context) => scenarioDeviceSync({ ...context, env: cliEnv(context.plan), startRunDaemon }),
});

/**
 * Records every selected scenario, then writes each receipt and returns the validated set.
 *
 * `canaryHits` is measured on the captured output, so a leak in the daemon log or in evidence a
 * scenario never declared still fails the receipt. A daemon that never started is still an attempt:
 * one FAIL receipt per selected scenario naming why, rather than no receipt at all.
 */
async function runScenarios({ plan, binaries, daemon, logFile, selected, startupError = null }) {
  const results = [];
  for (const scenario of selected) {
    const startedAt = new Date().toISOString();
    const began = Date.now();
    const dir = attemptDir(plan.layout, scenario.id, 1);
    let partial;
    if (!appliesTo(scenario, plan.lane)) {
      partial = { assertions: [], notes: `lane ${plan.lane} does not carry ${scenario.id}` };
    } else if (startupError) {
      partial = { assertions: [], notes: `daemon did not start: ${startupError instanceof Error ? startupError.message : String(startupError)}` };
    } else if (!ATTEMPTS[scenario.id]) {
      partial = { assertions: [], notRunReason: 'runner not implemented yet' };
    } else {
      try {
        partial = await ATTEMPTS[scenario.id]({ plan, binaries, daemon, attempt: 1 });
      } catch (error) {
        // A body that threw attempted the scenario and produced nothing: FAIL, with the reason.
        partial = { assertions: [], notes: `${scenario.id} attempt threw: ${error instanceof Error ? error.message : String(error)}` };
      }
    }
    // The daemon log is captured output of this run, so a canary in it is a hit on every row.
    const canaryHits = countCanaryInOutputs(dir, [logFile]);
    const receipt = newReceipt({
      runId: plan.runId,
      scenario: scenario.id,
      attempt: 1,
      lane: plan.lane,
      host: hostRecord(plan.platform),
      commit: { ferryx: process.env.FERRYX_F3_COMMIT ?? null, dirty: null },
      startedAt,
      durationMs: Date.now() - began,
      build: { binaries: binaries ? { ferryx: binaries.ferryx, cli: binaries.cli } : null, presence: plan.presence },
      assertions: partial.assertions ?? [],
      evidence: partial.evidence ?? [],
      isolation: {
        dataDir: plan.layout.data,
        runtimeDir: plan.layout.runtime,
        sessionDir: plan.layout.sessions,
        vaultHome: plan.layout.vaultHome,
      },
      notes: partial.notes ?? '',
    });
    // newReceipt derives canaryHits from the observations; captured files are the wider truth.
    receipt.canaryHits += canaryHits;
    if (partial.notRunReason) receipt.notRunReason = partial.notRunReason;
    const { file, receipt: validated } = writeReceipt(dir, receipt);
    assertReceiptShape(validated);
    results.push({ scenario: scenario.id, file, receipt: validated });
  }
  return results;
}

/**
 * The real attempt: plan, start, record, tear down.
 *
 * Teardown runs for any outcome once a daemon was started, and the run root is removed either way
 * (the whole point of the root is that nothing outlives the run), so every verdict is printed
 * before the root goes: a FAIL a reviewer cannot see is a FAIL nobody acts on.
 */
export async function runLane({ args }) {
  const lane = args.lane;
  if (lane === 'windows-win32') throw new UsageError('run supports mac-darwin and linux-unix only');
  const binaries = resolveBinaries(args.binDir);
  const home = process.env.HOME ?? null;
  // The receipt validator requires a harness run id, so a bad one is a usage error here, not a
  // crash after the daemon has already been started.
  let runId = newRunId();
  if (args.runId) {
    try {
      runId = assertRunId(args.runId);
    } catch {
      throw new UsageError(`--run-id ${args.runId} is not <yyyymmdd>t<hhmmss>z`);
    }
  }
  // Scripted presence: the broker reads the script variable once at start, so the daemon must have
  // it from the beginning. The script starts EMPTY, which the broker answers as a denial, and F3-04
  // appends one `approve` right before each owner op that needs it (the seed and the reject).
  const plan = planRun({ runId, lane, home, uid: process.getuid?.() ?? null, presence: 'scripted' });
  assertFreshRunRoot(plan.layout);
  // `--only` narrows the run; without it the lane's whole matrix is recorded.
  const selected = args.only.length > 0
    ? args.only.map((id) => scenarioById(id))
    : SCENARIOS.filter((scenario) => appliesTo(scenario, lane));

  for (const dir of ['root', 'data', 'runtime', 'sessions', 'logs', 'evidenceRun', 'home']) {
    mkdirSync(plan.layout[dir], { recursive: true, mode: 0o700 });
  }
  writePresenceScript({ layout: plan.layout, runId: plan.runId, outcomes: [] });
  console.log(`run ${plan.runId} lane ${lane} (${plan.platform})`);
  console.log(`run root     ${plan.layout.root}`);

  const logFile = path.join(plan.layout.logs, 'daemon.log');
  let daemon = null;
  let failure = null;
  try {
    daemon = await startRunDaemon({ plan, binaries });
    console.log(`daemon       pid ${daemon.pid} ready (${binaries.ferryx})`);
    // The broker starts inside the daemon after readiness can already be signalled; record what
    // the daemon itself reports so a missing agent socket names its cause instead of a symptom.
    const statusEnv = vaultEnv({ runId: plan.runId, layout: plan.layout, platform: plan.platform, base: process.env });
    const status = await vaultCli({ cliPath: binaries.cli, env: statusEnv, args: ['vault', 'status', '--json'], cwd: plan.layout.root });
    console.log(`broker       status rc=${status.status} ${(status.stdout + status.stderr).trim().slice(0, 600)}`);
    console.log(`runtime      ${readdirSync(plan.layout.runtime).join(' ') || '(empty)'}`);
  } catch (error) {
    failure = error;
  }

  let results = [];
  if (failure) {
    // No daemon, no attempt: every selected scenario is a FAIL naming the startup error.
    results = await runScenarios({ plan, binaries, daemon, logFile, selected, startupError: failure });
  } else {
    try {
      results = await runScenarios({ plan, binaries, daemon, logFile, selected });
    } catch (error) {
      failure = error;
    }
  }

  if (daemon) {
    try {
      const outcome = await daemon.stop();
      console.log(`daemon       ${outcome}`);
    } catch (error) {
      console.error(`teardown     ${error instanceof GuardError ? error.message : String(error)}`);
      // A pid that no longer runs the launched binary is never signalled; say so and leave it.
      if (await daemon.stillOurs()) {
        console.error(`daemon       pid ${daemon.pid} still runs ${binaries.ferryx}; not signalled again`);
        failure = failure ?? error;
      }
    }
  }

  let worst = 0;
  for (const entry of results) {
    const { receipt } = entry;
    const why = receipt.notRunReason ?? receipt.notes.split('\n')[0];
    console.log(`  ${receipt.scenario}  ${receipt.status.padEnd(12)} canaryHits=${receipt.canaryHits} ${why}`);
    for (const assertion of receipt.assertions) {
      console.log(`      ${assertion.ok ? 'ok  ' : 'FAIL'} ${assertion.id}  ${assertion.observed}`);
    }
    if (receipt.status === 'FAIL' || receipt.canaryHits > 0) worst = 1;
  }
  const canaryHits = results.reduce((total, entry) => total + (entry.receipt.canaryHits ?? 0), 0);

  // The run root is deleted next, so a failed run would lose the one log that says why the daemon
  // refused. Print the daemon log tail first; it is captured output already scanned for canaries.
  if (worst !== 0) {
    const logFile = path.join(plan.layout.logs, 'daemon.log');
    if (existsSync(logFile)) {
      const lines = readFileSync(logFile, 'utf8').split('\n');
      console.log('===DAEMON_LOG_TAIL===');
      console.log(lines.slice(-200).join('\n'));
      console.log('===DAEMON_LOG_END===');
    }
    // Small JSON/text evidence of failed scenarios (already canary-scanned), for the same reason.
    for (const entry of results.filter((item) => item.receipt.status === 'FAIL')) {
      const dir = path.join(plan.layout.root, 'evidence');
      const stack = existsSync(dir) ? [dir] : [];
      while (stack.length) {
        const current = stack.pop();
        for (const name of readdirSync(current)) {
          const file = path.join(current, name);
          if (statSync(file).isDirectory()) { stack.push(file); continue; }
          if (!file.includes(entry.receipt.scenario) || !/\.(json|txt|log)$/.test(name) || statSync(file).size > 32_768) continue;
          console.log(`===EVIDENCE ${path.relative(plan.layout.root, file)}===`);
          console.log(readFileSync(file, 'utf8'));
        }
      }
    }
  }
  rmSync(plan.layout.root, { recursive: true, force: true });
  console.log(`removed      ${plan.layout.root}`);
  if (!isInside(plan.layout.runtime, plan.layout.root, plan.platform)) {
    rmSync(plan.layout.runtime, { recursive: true, force: true });
    console.log(`removed      ${plan.layout.runtime}`);
  }
  if (canaryHits > 0) console.error(`canary       ${canaryHits} hit(s) in captured output`);
  if (failure) throw failure;
  return worst;
}

async function main(argv = process.argv.slice(2)) {
  const args = parseArgs(argv);
  if (args.mode === 'help') {
    console.log('usage: run.mjs [--plan] [--dry-run] [--check-hunks] [--only F3-01,...] [--lane mac-darwin|linux-unix|windows-win32] [--gates G1,G2] [--run-id <id>] [--base <sha>]');
    console.log('       run.mjs run --lane linux-unix --bin-dir <dir> --run-id <id> [--only F3-03,F3-04]');
    return 0;
  }
  if (args.mode === 'plan') {
    console.log(printPlan(args));
    return 0;
  }
  if (args.mode === 'check-hunks') {
    // Reports whether the two broker_host.rs hunks are still pending, so the owner of that file can
    // apply them without re-deriving them from this harness.
    const { file, report } = inspectBrokerHost(REPO_ROOT);
    console.log(file);
    for (const entry of report) {
      const state = entry.already ? 'APPLIED' : entry.pending ? 'PENDING' : 'DRIFTED';
      console.log(`  ${entry.id}  ${state.padEnd(8)} ${entry.why}`);
    }
    return report.some((entry) => entry.pending) ? 0 : 0;
  }
  if (args.mode === 'run') return runLane({ args });
  // dry-run: resolve, validate, print. No daemon, no app, no CLI, no receipt.
  const home = process.env.HOME ?? null;
  const runId = args.runId ?? newRunId();
  const plan = planRun({ runId, lane: args.lane, home });
  const selected = args.only.length > 0
    ? args.only.map((id) => scenarioById(id))
    : SCENARIOS.filter((scenario) => appliesTo(scenario, args.lane));
  console.log(`dry-run ${plan.runId} lane ${plan.lane} (${plan.platform})`);
  console.log(`run root     ${plan.layout.root}`);
  console.log(`vault home   ${plan.layout.vaultHome}`);
  console.log(`presence     ${plan.presence}${plan.presence === 'scripted' ? ` via ${plan.layout.presenceScript}` : ''}`);
  console.log(`data         ${plan.layout.data}`);
  console.log(`runtime      ${plan.layout.runtime}`);
  console.log(`sessions     ${plan.layout.sessions}`);
  console.log(`isolation    OK (no root is inside a production path)`);
  console.log(`canary forms scanned: ${canaryForms().length} (e.g. ${CANARY.slice(0, 8)}...)`);
  console.log('');
  console.log(`selected ${selected.length} scenario(s):`);
  for (const scenario of selected) {
    console.log(`  ${scenario.id}  ${scenario.title}`);
    for (const assertion of scenario.assertions) console.log(`      ${assertion.id}  ${assertion.statement}`);
  }
  console.log('');
  console.log('nothing was launched; a real attempt requires a built artifact and a paired GUI host');
  return 0;
}

if (import.meta.url === `file://${process.argv[1]}`) {
  try {
    process.exitCode = await main();
  } catch (error) {
    if (error instanceof UsageError) {
      console.error(`usage: ${error.message}`);
      process.exitCode = 2;
    } else {
      console.error(error instanceof GuardError ? `${error.code}: ${error.message}` : String(error));
      process.exitCode = 1;
    }
  }
}

export { GATES, LANES, SCENARIOS, appliesTo, missingGates, runnableScenarios, scenarioById };
export { CANARY, newReceipt, validateReceipt, writeReceipt, assertFreshRunRoot };
