// Daemon and CLI control for the agent-vault F3 run.
//
// Every launch is an isolated daemon or the built `ferryx-cli`, started with the run's own
// environment. Readiness is observed through the daemon's own `FERRYX_DAEMON_READY` line, never a
// sleep; exit is observed through the pid's own `exit` event, never a polling loop.
//
// This module never starts a daemon owned by the user, and refuses to signal a pid it did not
// spawn (that refusal lives in ProcessRegistry from the daemon-lifetime guards).

import { spawn } from 'node:child_process';
import { mkdirSync, openSync, closeSync, readFileSync, statSync } from 'node:fs';
import net from 'node:net';
import path from 'node:path';
import { withDeadline } from '../../daemon-lifetime/lib/proc.mjs';

/** The line the daemon prints once its runtime is ready. */
export const DAEMON_READY = 'FERRYX_DAEMON_READY';

/** The control socket's file name inside the runtime dir. */
export const DAEMON_SOCKET_FILE = 'daemon.sock';

/**
 * The broker's agent rendezvous, composed the way `crates/ferryx-vault/src/broker_host.rs` names it.
 *
 * The broker binds it at `get_runtime_dir()/vault-agent.sock` with mode 0600, which is the whole
 * rendezvous: the pane's `KEYFERRYX_SOCKET` points here and the file permission is what keeps a
 * different local user out.
 */
export const VAULT_AGENT_SOCKET_FILE = 'vault-agent.sock';

/**
 * The capability the daemon advertises only while it holds the broker's writer lock.
 *
 * Mirror of `crate::vault::VAULT_BROKER_CAPABILITY`; a client that sees it can act on the vault
 * instead of retrying, so its absence is the observable form of "this generation cannot serve".
 */
export const VAULT_BROKER_CAPABILITY = 'vaultBrokerV1';

/**
 * The daemon's control socket, composed the way `crates/ferryx-foundation/src/runtime_paths.rs` composes it.
 *
 * `get_runtime_dir()` returns `FERRYX_RUNTIME_DIR` verbatim when it is set, so the debug-only
 * `-dev` suffix (`is_dev_runtime()` is `cfg!(debug_assertions)`) only ever applies to the default
 * `/tmp/ferryx-<uid>` path. Every run this harness starts sets that override, so its socket is
 * always `<FERRYX_RUNTIME_DIR>/daemon.sock` even for a debug build.
 */
export function daemonSocketPath(runtimeDir) {
  return path.join(runtimeDir, DAEMON_SOCKET_FILE);
}

/** UTF-8 text as the base64 `DaemonRequest::Write` carries (`base64_serde` uses STANDARD). */
export function base64Utf8(text) {
  return Buffer.from(String(text), 'utf8').toString('base64');
}

/**
 * The control-wire requests this harness sends, built in one place so a receipt's report and the
 * bytes on the socket cannot drift apart.
 *
 * `DaemonRequest` is `#[serde(tag = "type", rename_all = "camelCase")]` with camelCase fields per
 * variant (protocol.rs), and the daemon reads one JSON object per line.
 */
export const DAEMON_WIRE = Object.freeze({
  registerWorkspace: (workspaceId, repoRoot) => ({ type: 'registerWorkspace', workspaceId, repoRoot }),
  spawn: ({ clientRequestId, workspaceId, cols = 80, rows = 24, shell = '/bin/sh' }) => ({
    type: 'spawn',
    clientRequestId,
    workspaceId,
    worktree: null,
    cwd: null,
    cols,
    rows,
    shell,
  }),
  write: (sessionId, text) => ({ type: 'write', sessionId, data: base64Utf8(text) }),
  close: (sessionId) => ({ type: 'close', sessionId }),
  /** `DaemonRequest::GetCapabilities` carries no fields; the reply lists the offered names. */
  getCapabilities: () => ({ type: 'getCapabilities' }),
  /** `DaemonRequest::VaultStatusV1`, the same read `vault status --json` falls back to. */
  vaultStatusV1: () => ({ type: 'vaultStatusV1' }),
});

/**
 * Sends one request over the daemon's unix socket and returns its parsed reply.
 *
 * One request per connection, like `DaemonClient::send_request_one_shot`: the daemon answers one
 * newline-terminated JSON object per line and closes nothing until the client does. Unix needs no
 * handshake frame — the transport token check in `handle_client` is `#[cfg(not(unix))]` only — so a
 * request that needs no negotiated capability can be the first frame.
 */
export function daemonRequest(socketPath, request, { deadlineMs = 30_000 } = {}) {
  const line = `${JSON.stringify(request)}\n`;
  return new Promise((resolve, reject) => {
    const socket = net.createConnection({ path: socketPath });
    let buffer = '';
    let settled = false;
    let timer = null;
    const finish = (settle, value) => {
      if (settled) return;
      settled = true;
      if (timer) clearTimeout(timer);
      socket.destroy();
      settle(value);
    };
    timer = setTimeout(
      () => finish(reject, new Error(`deadline ${deadlineMs}ms: daemon ${request?.type ?? 'request'}`)),
      deadlineMs,
    );
    socket.setEncoding('utf8');
    socket.once('connect', () => { socket.write(line); });
    socket.once('error', (error) => finish(reject, error));
    socket.once('close', () => finish(
      reject,
      new Error(`daemon closed the socket before replying to ${request?.type ?? 'request'}`),
    ));
    socket.on('data', (chunk) => {
      buffer += chunk;
      const end = buffer.indexOf('\n');
      if (end === -1) return;
      const text = buffer.slice(0, end);
      try {
        finish(resolve, JSON.parse(text));
      } catch {
        finish(reject, new Error(`daemon reply is not JSON: ${text.slice(0, 400)}`));
      }
    });
  });
}

/**
 * Sends one `keyferryx_core::service::protocol::Envelope` to the broker's agent socket.
 *
 * The agent surface is a line-delimited JSON socket (`service::transport::read_frame`): one
 * `{id, method, params}` object in, one `{id, result?, error?}` reply out. This runner speaks it
 * directly for the cases the CLI has no verb for, such as a forbidden method the CLI never sends.
 */
export function agentRequest(socketPath, envelope, { deadlineMs = 30_000 } = {}) {
  const line = `${JSON.stringify(envelope)}\n`;
  return new Promise((resolve, reject) => {
    const socket = net.createConnection({ path: socketPath });
    let buffer = '';
    let settled = false;
    let timer = null;
    const finish = (settle, value) => {
      if (settled) return;
      settled = true;
      if (timer) clearTimeout(timer);
      socket.destroy();
      settle(value);
    };
    timer = setTimeout(
      () => finish(reject, new Error(`deadline ${deadlineMs}ms: agent ${envelope?.method ?? 'request'}`)),
      deadlineMs,
    );
    socket.setEncoding('utf8');
    socket.once('connect', () => { socket.write(line); });
    socket.once('error', (error) => finish(reject, error));
    socket.once('close', () => finish(
      reject,
      new Error(`broker closed the agent socket before replying to ${envelope?.method ?? 'request'}`),
    ));
    socket.on('data', (chunk) => {
      buffer += chunk;
      const end = buffer.indexOf('\n');
      if (end === -1) return;
      const text = buffer.slice(0, end);
      try {
        finish(resolve, JSON.parse(text));
      } catch {
        finish(reject, new Error(`broker reply is not JSON: ${text.slice(0, 400)}`));
      }
    });
  });
}

/** Owner operations that exist as `ferryx-cli vault` verbs. */export const CLI_VERBS = Object.freeze([
  'status', 'whoami', 'list', 'request', 'exec', 'http', 'leases', 'add', 'edit', 'rm',
  'reveal', 'approvals', 'approve', 'reject', 'revoke', 'policy', 'audit', 'import', 'devices',
  'join', 'mcp',
]);

/**
 * Starts an isolated daemon.
 *
 * Returns the child, its pid and a promise for readiness. The caller must `stop()` it; the pid is
 * also handed to the caller for ProcessRegistry so teardown can verify identity before signalling.
 */
export async function startDaemon({
  cliPath,
  env,
  logFile,
  cwd = null,
  readyTimeoutMs = 90_000,
  extraArgs = [],
  readyProbe = null,
}) {
  mkdirSync(path.dirname(logFile), { recursive: true });
  // A restarted daemon appends to the same file, so only a ready line written after this spawn
  // counts; the size is taken before the child can write anything.
  let readyFrom = 0;
  try { readyFrom = statSync(logFile).size; } catch { /* first start: nothing to skip */ }
  const fd = openSync(logFile, 'a');
  const child = spawn(cliPath, ['--daemon', ...extraArgs], {
    env,
    cwd,
    stdio: ['ignore', fd, fd],
    windowsHide: true,
  });
  closeSync(fd);
  let output = '';
  const ready = new Promise((resolve, reject) => {
    let done = false;
    let poll = null;
    const finish = (settle, value) => {
      if (done) return;
      done = true;
      clearTimeout(timer);
      if (poll) clearInterval(poll);
      settle(value);
    };
    const timer = setTimeout(() => finish(reject, new Error(`daemon not ready in ${readyTimeoutMs}ms; see ${logFile}`)), readyTimeoutMs);
    child.once('error', (error) => finish(reject, error));
    child.once('exit', (status, signal) => {
      // The run root is removed on teardown, so the log path alone is lost evidence: carry the
      // tail in the error itself so the receipt and the console keep why the daemon exited.
      let tail = '';
      try {
        tail = readFileSync(logFile, 'utf8').split('\n').slice(-60).join('\n');
      } catch {
        tail = '(daemon log unreadable)';
      }
      finish(reject, new Error(
        `daemon exited before readiness (status ${status}, signal ${signal}); see ${logFile}\n--- daemon log tail ---\n${tail}`,
      ));
    });
    if (readyProbe) {
      // Handover successors intentionally print no ready line. A broker status round trip
      // observes the exact readiness state, without a polling delay or a stale log marker.
      child.once('spawn', async () => {
        try {
          while (!done) {
            if (await readyProbe()) { finish(resolve, { pid: child.pid, logFile }); return; }
          }
        } catch (error) { finish(reject, error); }
      });
      return;
    }
    // The daemon writes readiness to its own stdout, which is the appended log file here; read it
    // back so a slow init is observed rather than slept through. The interval is a re-read of a
    // file this run created, not a wait on wall-clock time.
    poll = setInterval(() => {
      try {
        output = readFileSync(logFile, 'utf8');
      } catch {
        return;
      }
      if (output.indexOf(DAEMON_READY, readyFrom) !== -1) {
        finish(resolve, { pid: child.pid, logFile });
      }
    }, 100);
    poll.unref?.();
  });
  return { child, pid: child.pid, logFile, ready };
}

/** Waits for a child to exit, bounded. Returns { status, signal } or throws on the deadline. */
export function waitExit(child, deadlineMs = 30_000) {
  return withDeadline(new Promise((resolve) => {
    child.once('exit', (status, signal) => resolve({ status, signal }));
  }), deadlineMs, 'daemon exit');
}

/**
 * Runs one `ferryx-cli vault ...` command to completion and returns its parsed result.
 *
 * `expectExit` documents the exit code the scenario requires; a mismatch is returned, not thrown,
 * so the assertion that fails names the code it saw.
 */
export async function vaultCli({
  cliPath, env, args, cwd = null, deadlineMs = 60_000, stdin = null, killAfterMs = null,
}) {
  if (!Array.isArray(args) || args[0] !== 'vault') {
    throw new Error(`vaultCli expects args starting with "vault", got ${JSON.stringify(args)}`);
  }
  const verb = args[1];
  if (verb && !CLI_VERBS.includes(verb)) {
    throw new Error(`unknown vault verb ${verb}`);
  }
  let child = null;
  return withDeadline(new Promise((resolve, reject) => {
    child = spawn(cliPath, args, { env, cwd, stdio: ['pipe', 'pipe', 'pipe'], windowsHide: true });
    let stdout = '';
    let stderr = '';
    // A broker `Ask` parks the CLI on the owner for its whole approval timeout. `killAfterMs`
    // bounds that wait and reports it as `killed`, so the caller can inspect what the broker did
    // with the request without leaving the child (and its connection) behind.
    let killed = false;
    const timer = killAfterMs === null ? null : setTimeout(() => {
      killed = true;
      child.kill('SIGKILL');
    }, killAfterMs);
    child.stdout.on('data', (chunk) => { stdout += String(chunk); });
    child.stderr.on('data', (chunk) => { stderr += String(chunk); });
    child.once('error', (error) => { if (timer) clearTimeout(timer); reject(error); });
    child.once('close', (status, signal) => {
      if (timer) clearTimeout(timer);
      resolve({ status, signal, stdout, stderr, args, killed });
    });
    if (stdin === null) child.stdin.end();
    else child.stdin.end(stdin);
  }), killAfterMs === null ? deadlineMs : Math.max(deadlineMs, killAfterMs + 10_000), `vault ${verb}`)
    // A command past its deadline would keep this runner's event loop, and the job, alive.
    .catch((error) => { child?.kill('SIGKILL'); throw error; });
}

/** Parses `--json` output, returning null instead of throwing so a failure is an assertion. */
export function parseJsonOutput(result) {
  const text = String(result?.stdout ?? '').trim();
  if (!text) return null;
  try {
    return JSON.parse(text);
  } catch {
    return null;
  }
}

/** The daemon's capability list, read over its socket via the CLI's own status verb. */
export async function readCapabilities({ cliPath, env, cwd = null }) {
  const status = await vaultCli({ cliPath, env, args: ['vault', 'status', '--json'], cwd });
  const json = parseJsonOutput(status);
  const capabilities = new Set();
  if (Array.isArray(json?.capabilities)) {
    for (const capability of json.capabilities) capabilities.add(String(capability));
  }
  return { result: status, json, capabilities };
}
