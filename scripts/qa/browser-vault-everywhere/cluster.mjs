// Isolated two-/three-machine cluster controller for the browser-vault-everywhere QA harness.
//
// Starts ONE local account/relay server (`ferryx-account` + `ferryx-relay`), daemon-only machine P
// (headless Pro), aware desktop-app machine A (Air), and on-demand machine C (for IS-12 removal /
// key rotation and IS-13 revoked-signer policy refusal), plus mock legacy daemon/app helpers for
// IS-15 rolling-upgrade verification.
//
// Isolation invariant: every machine gets fresh private HOME, FERRYX_DATA_DIR, FERRYX_RUNTIME_DIR,
// FERRYX_SESSION_DIR, and FERRYX_VAULT_HOME inside a run-owned temp root. Production daemon,
// vault, and browser profile directories are validated against a forbidden-root list and NEVER
// touched.
//
// Uses Bun native APIs (`Bun.spawn`, `Bun.listen`, `fetch`) — never node/npx/npm.

import { createHash, randomBytes, randomUUID } from 'node:crypto';
import {
  appendFileSync,
  chmodSync,
  existsSync,
  mkdirSync,
  readdirSync,
  readFileSync,
  rmSync,
  statSync,
  unlinkSync,
  watch,
  writeFileSync,
} from 'node:fs';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';

export const PRESENCE_FORMAT = 'ferryx-vault-qa-presence/v1';
export const DAEMON_READY_MARKER = 'FERRYX_DAEMON_READY';
export const ACCOUNT_READY_MARKER = 'FERRYX_ACCOUNT_READY';
export const RELAY_READY_MARKER = 'ferryx-relay listening';

export class IsolationError extends Error {
  constructor(message) {
    super(message);
    this.name = 'IsolationError';
  }
}

/** Generates a `yyyymmddthhmmssz` run ID required by `vault/qa_presence.rs`. */
export function makeQaRunId(date = new Date()) {
  const pad = (n) => String(n).padStart(2, '0');
  return [
    date.getUTCFullYear(),
    pad(date.getUTCMonth() + 1),
    pad(date.getUTCDate()),
    't',
    pad(date.getUTCHours()),
    pad(date.getUTCMinutes()),
    pad(date.getUTCSeconds()),
    'z',
  ].join('');
}

/**
 * Returns every production Ferryx path on this platform that a QA run MUST NEVER point at.
 */
export function forbiddenProductionRoots({
  platform = process.platform,
  home = os.homedir(),
  uid = typeof process.getuid === 'function' ? process.getuid() : null,
  localAppData = process.env.LOCALAPPDATA ?? null,
  appData = process.env.APPDATA ?? null,
  xdgDataHome = process.env.XDG_DATA_HOME ?? null,
} = {}) {
  const roots = [];
  if (home) {
    roots.push(path.resolve(home));
    if (platform === 'darwin') {
      roots.push(
        path.resolve(home, 'Library/Application Support/Ferryx'),
        path.resolve(home, 'Library/Application Support/com.ferryx.app'),
        path.resolve(home, '.ferryx'),
      );
    } else if (platform === 'linux') {
      roots.push(
        path.resolve(home, '.local/share/ferryx'),
        path.resolve(home, '.local/share/Ferryx'),
        path.resolve(home, '.ferryx'),
      );
      if (xdgDataHome) {
        roots.push(
          path.resolve(xdgDataHome, 'ferryx'),
          path.resolve(xdgDataHome, 'Ferryx'),
        );
      }
    } else if (platform === 'win32') {
      if (appData) roots.push(path.resolve(appData, 'Ferryx'));
      if (localAppData) roots.push(path.resolve(localAppData, 'Ferryx'));
    }
  }
  if (uid !== null && platform !== 'win32') {
    roots.push(`/tmp/ferryx-${uid}`, `/tmp/ferryx-${uid}-dev`);
  }
  return [...new Set(roots)];
}

/** True when `candidate` equals or lies inside `parent`. */
export function isPathInside(candidate, parent) {
  const resolvedCandidate = path.resolve(candidate);
  const resolvedParent = path.resolve(parent);
  if (resolvedCandidate === resolvedParent) return true;
  const rel = path.relative(resolvedParent, resolvedCandidate);
  return rel !== '' && !rel.startsWith('..') && !path.isAbsolute(rel);
}

/**
 * Validates that every isolation path for a machine lives strictly inside `allowedRoots` and
 * NEVER collides with any production Ferryx root or the user's real HOME.
 */
export function assertMachineIsolation(layout, allowedRoots, opts = {}) {
  const forbidden = forbiddenProductionRoots(opts);
  const checked = {
    home: layout.home,
    dataDir: layout.dataDir,
    runtimeDir: layout.runtimeDir,
    sessionDir: layout.sessionDir,
    vaultHome: layout.vaultHome,
    presenceScript: layout.presenceScript,
  };

  for (const [name, target] of Object.entries(checked)) {
    if (!target || typeof target !== 'string') {
      throw new IsolationError(`missing isolation path ${name}`);
    }
    const resolved = path.resolve(target);
    if (resolved === '/' || resolved === path.parse(resolved).root) {
      throw new IsolationError(`${name} cannot be filesystem root`);
    }
    for (const root of forbidden) {
      // Allow subdirectories of real HOME only if they are explicitly inside allowedRoots AND NOT
      // inside a production Ferryx subdir (e.g., repo `.omo/evidence/...` under HOME).
      const isBareHome = opts.home ? path.resolve(root) === path.resolve(opts.home) : root === path.resolve(os.homedir());
      if (isBareHome) {
        if (resolved === root) {
          throw new IsolationError(`${name}=${resolved} equals real HOME`);
        }
        continue;
      }
      if (isPathInside(resolved, root)) {
        throw new IsolationError(`${name}=${resolved} is inside production root ${root}`);
      }
    }
    if (!allowedRoots.some((allowed) => isPathInside(resolved, allowed))) {
      throw new IsolationError(`${name}=${resolved} is outside run-owned temp roots`);
    }
  }

  if (isPathInside(layout.presenceScript, layout.vaultHome)) {
    throw new IsolationError('presenceScript must live outside FERRYX_VAULT_HOME');
  }
}

const RESERVED_PORTS = new Set();

/** Reserves a unique free loopback port without colliding with earlier reservations in this run. */
export function reserveFreePort(hostname = '127.0.0.1') {
  const held = [];
  try {
    for (let attempt = 0; attempt < 64; attempt += 1) {
      const probe = Bun.listen({
        hostname,
        port: 0,
        socket: { data() {} },
      });
      const port = probe.port;
      if (!RESERVED_PORTS.has(port)) {
        RESERVED_PORTS.add(port);
        probe.stop(true);
        return port;
      }
      held.push(probe);
    }
    throw new Error('unable to reserve a unique free loopback port after 64 attempts');
  } finally {
    for (const probe of held) {
      probe.stop(true);
    }
  }
}

/** Auto-discovers binaries from explicit CLI args, `CARGO_TARGET_DIR`, `target`, or `src-tauri/target`. */
export function resolveBinaries(repoRoot, overrides = {}) {
  const targetDirs = [
    process.env.CARGO_TARGET_DIR,
    path.join(repoRoot, 'target'),
    path.join(repoRoot, 'src-tauri', 'target'),
  ].filter(Boolean);

  const candidatesFor = (name, explicit) => {
    if (explicit) return [path.resolve(explicit)];
    const out = [];
    for (const dir of targetDirs) {
      out.push(path.join(dir, 'debug', name));
      out.push(path.join(dir, 'release', name));
    }
    return out;
  };

  const pickFile = (paths) => {
    for (const p of paths) {
      try {
        if (statSync(p).isFile()) return p;
      } catch {
        // missing
      }
    }
    return null;
  };

  const exe = process.platform === 'win32' ? '.exe' : '';
  const cli = pickFile(candidatesFor(`ferryx-cli${exe}`, overrides.cliBin));
  const ferryx = pickFile(candidatesFor(`ferryx${exe}`, overrides.ferryxBin)) ?? cli;
  const account = pickFile(candidatesFor(`ferryx-account${exe}`, overrides.accountBin));
  const relay = pickFile(
    overrides.relayBin
      ? [path.resolve(overrides.relayBin)]
      : [
        ...(account ? [path.join(path.dirname(account), `ferryx-relay${exe}`)] : []),
        ...candidatesFor(`ferryx-relay${exe}`, null),
      ],
  );

  // Chromium engine directory: explicit `--engine-dir`, else `FERRYX_CEF_ENGINE_DIR`.
  // Matches `ENGINE_EXE` in `src-tauri/src/browser/cef_engine/{linux,macos,windows}.rs`.
  const engineCandidates =
    process.platform === 'win32'
      ? ['ferryx_engine.exe']
      : process.platform === 'darwin'
        ? [path.join('ferryx_engine.app', 'Contents', 'MacOS', 'ferryx_engine'), 'ferryx_engine']
        : ['ferryx_engine'];
  let engineDir = null;
  const rawEngineDir = overrides.engineDir || process.env.FERRYX_CEF_ENGINE_DIR || null;
  if (rawEngineDir) {
    const resolved = path.resolve(rawEngineDir);
    if (engineCandidates.some((rel) => existsSync(path.join(resolved, rel)))) {
      engineDir = resolved;
    }
  }

  return { cli, ferryx, account, relay, engineDir };
}

/** Writes the 0600 `qa-presence.json` script consumed by `vault-scripted-presence` builds. */
export function writePresenceScript(scriptPath, runId, outcomes = []) {
  if (!/^\d{8}t\d{6}z$/.test(runId)) {
    throw new Error(`invalid QA runId ${runId}; expected yyyymmddthhmmssz`);
  }
  mkdirSync(path.dirname(scriptPath), { recursive: true, mode: 0o700 });
  const payload = `${JSON.stringify({ format: PRESENCE_FORMAT, runId, outcomes }, null, 2)}\n`;
  writeFileSync(scriptPath, payload, { mode: 0o600 });
  if (process.platform !== 'win32') {
    chmodSync(scriptPath, 0o600);
  }
  return scriptPath;
}

/** Reads remaining outcomes from `qa-presence.json`. */
export function readPresenceScript(scriptPath) {
  const parsed = JSON.parse(readFileSync(scriptPath, 'utf8'));
  return Array.isArray(parsed.outcomes) ? parsed.outcomes : [];
}

/**
 * Waits for a file to contain `needle` (optionally after `afterCount` previous occurrences) using
 * `fs.watch` with a strict deadline — zero blind sleeps!
 */
export function waitForFileContains(filePath, needle, { timeoutMs = 60_000, afterCount = 0 } = {}) {
  const dir = path.dirname(filePath);
  mkdirSync(dir, { recursive: true });
  return new Promise((resolve, reject) => {
    let settled = false;
    let watcher = null;
    let fallbackCheck = null;
    let timer = null;

    const cleanup = () => {
      if (timer) clearTimeout(timer);
      if (fallbackCheck) clearInterval(fallbackCheck);
      if (watcher) {
        try {
          watcher.close();
        } catch {
          // ignore
        }
      }
    };

    const check = () => {
      if (settled) return;
      try {
        if (!existsSync(filePath)) return;
        const text = readFileSync(filePath, 'utf8');
        const count = text.split(needle).length - 1;
        if (count > afterCount) {
          settled = true;
          cleanup();
          resolve(text);
        }
      } catch {
        // file not readable yet
      }
    };

    timer = setTimeout(() => {
      if (settled) return;
      settled = true;
      cleanup();
      let tail = '';
      try {
        tail = readFileSync(filePath, 'utf8').split('\n').slice(-25).join('\n');
      } catch {
        tail = '(log unreadable)';
      }
      reject(new Error(`deadline ${timeoutMs}ms waiting for "${needle}" in ${path.basename(filePath)}\n${tail}`));
    }, timeoutMs);

    try {
      watcher = watch(dir, check);
    } catch {
      // fs.watch fallback only if directory watch unsupported
    }
    // Lightweight safety check in case fs.watch coalesces an append event on macOS/Linux.
    fallbackCheck = setInterval(check, 50);
    fallbackCheck.unref?.();
    check();
  });
}

/**
 * Waits for an async predicate to return a truthy result before `timeoutMs`, optionally triggered
 * immediately whenever `eventSource` fires. Never performs an unconditional sleep.
 */
export async function waitUntil(predicate, { timeoutMs = 10_000, label = 'condition', intervalMs = 50, subscribe = null } = {}) {
  const startedAt = Date.now();
  const deadline = startedAt + timeoutMs;
  for (;;) {
    const value = await predicate();
    if (value) return { value, elapsedMs: Date.now() - startedAt };
    const remaining = deadline - Date.now();
    if (remaining <= 0) {
      throw new Error(`deadline ${timeoutMs}ms: ${label}`);
    }
    await new Promise((resolve) => {
      let done = false;
      const finish = () => {
        if (done) return;
        done = true;
        clearTimeout(timer);
        unsubscribe?.();
        resolve();
      };
      const unsubscribe = subscribe ? subscribe(finish) : null;
      const timer = setTimeout(finish, Math.min(intervalMs, remaining));
    });
  }
}

/** Sends a single newline-delimited JSON request over a Unix socket (`daemon.sock` or `vault-agent.sock`). */
export function unixJsonRpc(socketPath, payload, { timeoutMs = 30_000 } = {}) {
  const line = `${JSON.stringify(payload)}\n`;
  return new Promise((resolve, reject) => {
    const socket = net.createConnection({ path: socketPath });
    let buffer = '';
    let settled = false;
    const finish = (fn, value) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      socket.destroy();
      fn(value);
    };
    const timer = setTimeout(
      () => finish(reject, new Error(`deadline ${timeoutMs}ms: socket ${payload?.type ?? payload?.method ?? 'rpc'}`)),
      timeoutMs,
    );
    socket.setEncoding('utf8');
    socket.once('connect', () => socket.write(line));
    socket.once('error', (error) => finish(reject, error));
    socket.once('close', () => finish(reject, new Error('socket closed before reply')));
    socket.on('data', (chunk) => {
      buffer += chunk;
      const nl = buffer.indexOf('\n');
      if (nl === -1) return;
      const raw = buffer.slice(0, nl);
      try {
        finish(resolve, JSON.parse(raw));
      } catch (error) {
        finish(reject, new Error(`invalid JSON reply: ${error.message}`));
      }
    });
  });
}

/**
 * Opens a persistent `SubscribeRemoteEvents` stream over a daemon Unix socket.
 *
 * When `clientCapabilities` is omitted/empty and `announceAware` is `false`, the connection acts
 * as an older desktop app without `browserSyncV1` or `SetAppSeen(Aware)` (IS-15 `old-app-new-daemon`).
 * When `announceAware` is `true`, it sends `BrowserRegistryApply(SetAppSeen::Aware)` first and
 * then `SubscribeRemoteEvents { clientCapabilities: ["browserSyncV1"] }` on the same socket.
 */
export async function openDaemonEventStream(socketPath, {
  announceAware = true,
  clientCapabilities = ['browserSyncV1'],
  timeoutMs = 15_000,
} = {}) {
  return new Promise((resolve, reject) => {
    const socket = net.createConnection({ path: socketPath });
    let buffer = '';
    let phase = announceAware ? 'setAppSeen' : 'subscribe';
    let settled = false;
    const events = [];
    const listeners = new Set();

    const timer = setTimeout(() => {
      if (!settled) {
        settled = true;
        socket.destroy();
        reject(new Error(`deadline ${timeoutMs}ms opening daemon event stream`));
      }
    }, timeoutMs);

    const handleFrame = (frame) => {
      if (!settled) {
        if (phase === 'setAppSeen') {
          if (frame?.type !== 'browserRegistryApplyOk') {
            settled = true;
            clearTimeout(timer);
            socket.destroy();
            reject(new Error(`SetAppSeen failed: ${JSON.stringify(frame)}`));
            return;
          }
          phase = 'subscribe';
          const req = clientCapabilities.length > 0
            ? { type: 'subscribeRemoteEvents', clientCapabilities }
            : { type: 'subscribeRemoteEvents' };
          socket.write(`${JSON.stringify(req)}\n`);
          return;
        }
        if (phase === 'subscribe') {
          if (frame?.type !== 'subscribeRemoteEventsOk') {
            settled = true;
            clearTimeout(timer);
            socket.destroy();
            reject(new Error(`SubscribeRemoteEvents failed: ${JSON.stringify(frame)}`));
            return;
          }
          settled = true;
          clearTimeout(timer);
          resolve({
            events,
            onEvent(fn) {
              listeners.add(fn);
              return () => listeners.delete(fn);
            },
            waitForEvent(predicate, { timeoutMs: waitMs = 10_000, label = 'daemon event' } = {}) {
              const existing = events.find(predicate);
              if (existing) return Promise.resolve(existing);
              return new Promise((res, rej) => {
                let done = false;
                const unsub = () => listeners.delete(handler);
                const t = setTimeout(() => {
                  if (done) return;
                  done = true;
                  unsub();
                  rej(new Error(`deadline ${waitMs}ms: ${label}`));
                }, waitMs);
                const handler = (ev) => {
                  if (done || !predicate(ev)) return;
                  done = true;
                  clearTimeout(t);
                  unsub();
                  res(ev);
                };
                listeners.add(handler);
              });
            },
            close() {
              return new Promise((res) => {
                if (socket.destroyed) {
                  res();
                  return;
                }
                socket.once('close', res);
                socket.end();
                socket.destroy();
              });
            },
          });
          return;
        }
      }
      events.push(frame);
      for (const fn of listeners) fn(frame);
    };

    socket.setEncoding('utf8');
    socket.once('connect', () => {
      if (announceAware) {
        socket.write(`${JSON.stringify({
          type: 'browserRegistryApply',
          ops: [{ op: 'setAppSeen', state: 'aware' }],
        })}\n`);
      } else {
        const req = clientCapabilities.length > 0
          ? { type: 'subscribeRemoteEvents', clientCapabilities }
          : { type: 'subscribeRemoteEvents' };
        socket.write(`${JSON.stringify(req)}\n`);
      }
    });
    socket.once('error', (error) => {
      if (!settled) {
        settled = true;
        clearTimeout(timer);
        reject(error);
      }
    });
    socket.on('data', (chunk) => {
      buffer += chunk;
      let nl = buffer.indexOf('\n');
      while (nl !== -1) {
        const line = buffer.slice(0, nl).trim();
        buffer = buffer.slice(nl + 1);
        if (line) {
          try {
            handleFrame(JSON.parse(line));
          } catch {
            // ignore malformed frame
          }
        }
        nl = buffer.indexOf('\n');
      }
    });
  });
}

/**
 * Starts a minimal mock legacy daemon Unix socket server speaking Protocol v6 WITHOUT
 * `browserSyncV1` or `browserRegistryV1` (used for IS-15 `new-app-old-daemon`).
 */
export async function startMockOldDaemon(runtimeDir) {
  mkdirSync(runtimeDir, { recursive: true, mode: 0o700 });
  const sockPath = path.join(runtimeDir, 'daemon.sock');
  if (existsSync(sockPath)) unlinkSync(sockPath);

  const observedRequests = [];
  const server = net.createServer((socket) => {
    let buffer = '';
    socket.setEncoding('utf8');
    socket.on('data', (chunk) => {
      buffer += chunk;
      let nl = buffer.indexOf('\n');
      while (nl !== -1) {
        const raw = buffer.slice(0, nl).trim();
        buffer = buffer.slice(nl + 1);
        if (raw) {
          let req = null;
          try {
            req = JSON.parse(raw);
          } catch {
            req = { type: 'invalid' };
          }
          observedRequests.push(req?.type ?? 'unknown');
          if (req?.type === 'handshake') {
            socket.write(`${JSON.stringify({
              type: 'handshakeOk',
              version: 6,
              pid: process.pid,
              epoch: 1,
              capabilities: ['sshPasswordV1', 'dagStreamingV1'],
            })}\n`);
          } else if (req?.type === 'getCapabilities') {
            socket.write(`${JSON.stringify({
              type: 'capabilitiesOk',
              capabilities: ['sshPasswordV1', 'dagStreamingV1'],
            })}\n`);
          } else if (req?.type === 'ping') {
            socket.write(`${JSON.stringify({ type: 'pong' })}\n`);
          } else {
            socket.write(`${JSON.stringify({
              type: 'error',
              code: 'UNSUPPORTED',
              message: `legacy daemon does not understand ${req?.type}`,
            })}\n`);
          }
        }
        nl = buffer.indexOf('\n');
      }
    });
  });

  await new Promise((resolve, reject) => {
    server.once('error', reject);
    server.listen(sockPath, resolve);
  });

  return {
    sockPath,
    observedRequests,
    async stop() {
      await new Promise((resolve) => server.close(resolve));
      try {
        if (existsSync(sockPath)) unlinkSync(sockPath);
      } catch {
        // ignore
      }
    },
  };
}

/** Runs `ferryx-cli` via `Bun.spawn` with bounded deadline and returns `{ code, stdout, stderr, json }`. */
export async function runCli(cliBin, args, { env, cwd = null, stdin = null, timeoutMs = 30_000 } = {}) {
  const proc = Bun.spawn([cliBin, ...args], {
    env,
    cwd: cwd ?? undefined,
    stdin: stdin === null ? 'ignore' : 'pipe',
    stdout: 'pipe',
    stderr: 'pipe',
  });
  if (stdin !== null) {
    proc.stdin.write(stdin);
    proc.stdin.end();
  }
  let timedOut = false;
  let timer = null;
  const timeoutPromise = new Promise((resolve) => {
    timer = setTimeout(() => {
      timedOut = true;
      try {
        proc.kill('SIGKILL');
      } catch {
        // ignore
      }
      resolve(null);
    }, timeoutMs);
  });
  const [exitCode, stdout, stderr] = await Promise.all([
    Promise.race([proc.exited, timeoutPromise]),
    new Response(proc.stdout).text(),
    new Response(proc.stderr).text(),
  ]);
  if (timer) clearTimeout(timer);
  let json = null;
  try {
    const trimmed = stdout.trim();
    if (trimmed) json = JSON.parse(trimmed);
  } catch {
    // non-JSON stdout
  }
  return { code: timedOut ? null : exitCode, timedOut, stdout, stderr, json, args };
}

/**
 * Spawns `ferryx-cli browser mcp` over stdio via `Bun.spawn` and speaks JSON-RPC 2.0.
 */
export function spawnBrowserMcp({ cliBin, env, extraArgs = [], timeoutMs = 15_000 }) {
  const proc = Bun.spawn([cliBin, 'browser', 'mcp', ...extraArgs], {
    env,
    stdin: 'pipe',
    stdout: 'pipe',
    stderr: 'pipe',
  });
  let nextId = 1;
  let buffer = '';
  let stderrText = '';
  const pending = new Map();

  (async () => {
    for await (const chunk of proc.stderr) {
      stderrText += new TextDecoder().decode(chunk);
    }
  })();

  (async () => {
    const decoder = new TextDecoder();
    for await (const chunk of proc.stdout) {
      buffer += decoder.decode(chunk, { stream: true });
      let nl = buffer.indexOf('\n');
      while (nl !== -1) {
        const line = buffer.slice(0, nl).trim();
        buffer = buffer.slice(nl + 1);
        if (line) {
          try {
            const frame = JSON.parse(line);
            const entry = pending.get(frame.id);
            if (entry) {
              pending.delete(frame.id);
              entry.resolve(frame);
            }
          } catch {
            // ignore non-JSON line
          }
        }
        nl = buffer.indexOf('\n');
      }
    }
    for (const entry of pending.values()) {
      entry.reject(new Error(`mcp process exited: ${stderrText.slice(-200)}`));
    }
    pending.clear();
  })();

  const send = (method, params) => {
    const id = nextId++;
    const frame = { jsonrpc: '2.0', id, method, ...(params === undefined ? {} : { params }) };
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        if (pending.delete(id)) reject(new Error(`mcp ${method} timed out after ${timeoutMs}ms`));
      }, timeoutMs);
      pending.set(id, {
        resolve: (value) => {
          clearTimeout(timer);
          resolve(value);
        },
        reject: (err) => {
          clearTimeout(timer);
          reject(err);
        },
      });
      proc.stdin.write(`${JSON.stringify(frame)}\n`);
      proc.stdin.flush?.();
    });
  };

  return {
    send,
    callTool: (name, args = {}) => send('tools/call', { name, arguments: args }),
    stderr: () => stderrText,
    async close() {
      try {
        proc.stdin.end();
      } catch {
        // ignore
      }
      await Promise.race([proc.exited, new Promise((r) => setTimeout(r, 3_000))]);
      try {
        proc.kill('SIGKILL');
      } catch {
        // ignore
      }
    },
  };
}

/** Waits for the next `magic-link-*` file written by `FileMailer` under `accountDataDir/mail`. */
function watchNextMagicLink(mailDir, seenNames, timeoutMs = 30_000) {
  mkdirSync(mailDir, { recursive: true, mode: 0o700 });
  let cancelFn = null;
  const promise = new Promise((resolve, reject) => {
    let settled = false;
    let watcher = null;
    let fallback = null;
    let timer = null;

    const cleanup = () => {
      if (timer) clearTimeout(timer);
      if (fallback) clearInterval(fallback);
      if (watcher) {
        try {
          watcher.close();
        } catch {
          // ignore
        }
      }
    };

    const check = () => {
      if (settled) return;
      try {
        const fresh = readdirSync(mailDir).find(
          (name) => name.startsWith('magic-link-') && !seenNames.has(name),
        );
        if (!fresh) return;
        const url = readFileSync(path.join(mailDir, fresh), 'utf8').trim();
        if (url) {
          let complete = false;
          try {
            const parsed = new URL(url);
            const token = parsed.searchParams.get('token') ?? '';
            const code = parsed.searchParams.get('code') ?? '';
            complete = token.length >= 32 || code.length >= 32;
          } catch {
            // file still being written
          }
          if (complete) {
            settled = true;
            cleanup();
            resolve(url);
          }
        }
      } catch {
        // file still being written
      }
    };

    cancelFn = (err) => {
      if (settled) return;
      settled = true;
      cleanup();
      reject(err);
    };

    timer = setTimeout(() => cancelFn(new Error(`deadline ${timeoutMs}ms waiting for sign-in magic link`)), timeoutMs);
    try {
      watcher = watch(mailDir, check);
    } catch {
      // ignore
    }
    fallback = setInterval(check, 50);
    fallback.unref?.();
    check();
  });
  return { promise, cancel: cancelFn };
}

async function approveMagicLink(linkUrl) {
  const parsed = new URL(linkUrl);
  // `FileMailer::send_magic_link` writes the file just before `ferryx-account` commits the
  // `login_codes` row to SQLite, so retry HTTP 401 briefly until the commit becomes visible.
  let lastStatus = 0;
  await waitUntil(
    async () => {
      const res = await fetch(`${parsed.origin}${parsed.pathname}`, {
        method: 'POST',
        headers: {
          'content-type': 'application/x-www-form-urlencoded',
          accept: 'text/html',
        },
        body: parsed.searchParams.toString(),
        signal: AbortSignal.timeout(20_000),
      });
      lastStatus = res.status;
      if (res.status === 200) return true;
      if (res.status === 401) return null;
      throw new Error(`magic link confirmation failed with HTTP ${res.status}`);
    },
    { timeoutMs: 5_000, intervalMs: 50, label: `magic link confirmation (last HTTP ${lastStatus})` },
  ).catch((err) => {
    if (lastStatus && !String(err.message).includes('HTTP ')) {
      throw new Error(`magic link confirmation failed with HTTP ${lastStatus}`);
    }
    throw err;
  });
}

/**
 * Manages the full isolated QA cluster:
 * - local `ferryx-account` / `ferryx-relay` server (can be stopped and restarted cleanly!)
 * - isolated daemon machines (`P`, `A`, `C`, `signedOut`, etc.)
 * - signal-safe cleanup of ALL child processes and temp runtime dirs
 */
export class IsolatedCluster {
  constructor({ runId, runDir, runtimeBaseDir, binaries, skipEngine = false }) {
    this.runId = runId;
    this.runDir = runDir;
    this.runtimeBaseDir = runtimeBaseDir;
    this.binaries = binaries;
    this.skipEngine = skipEngine;
    this.accountDataDir = path.join(runDir, 'account-data');
    this.accountPort = reserveFreePort();
    this.accountOrigin = `http://127.0.0.1:${this.accountPort}`;
    this.machineToken = `bve-qa-${runId}-${randomBytes(8).toString('hex')}`;
    this.accountServer = null;
    this.accountGen = 0;
    this.machines = new Map();
    this.extraCleanups = [];
    this.cleanedUp = false;

    mkdirSync(this.runDir, { recursive: true, mode: 0o700 });
    mkdirSync(this.runtimeBaseDir, { recursive: true, mode: 0o700 });
    mkdirSync(this.accountDataDir, { recursive: true, mode: 0o700 });
    mkdirSync(path.join(this.runDir, 'logs'), { recursive: true, mode: 0o700 });
  }

  accountSqlitePath() {
    return path.join(this.accountDataDir, 'account-store.sqlite3');
  }

  /**
   * Starts the local account server:
   * - Uses `ferryx-relay` (in selfhost mode with embedded `AccountState` on `accountDataDir`)
   *   when available so both `/api/account/v1/sync/*` AND Noise-IK E2E paired-host channels run
   *   against the same account store.
   * - Falls back to standalone `ferryx-account` when `ferryx-relay` is absent.
   */
  async startAccountService({ preferStandaloneAccount = false } = {}) {
    if (this.accountServer) return this.accountServer;

    const useRelay = !preferStandaloneAccount && Boolean(this.binaries.relay);
    const bin = useRelay ? this.binaries.relay : this.binaries.account;
    if (!bin) {
      throw new Error('neither ferryx-relay nor ferryx-account binary was found');
    }

    this.accountGen += 1;
    const logFile = path.join(
      this.runDir,
      'logs',
      `${useRelay ? 'relay-account' : 'account'}-gen-${this.accountGen}.log`,
    );

    const args = useRelay ? ['--port', String(this.accountPort)] : [];
    const env = {
      ...process.env,
      FERRYX_DEPLOYMENT_MODE: 'selfhost',
      FERRYX_ACCOUNT_DATA_DIR: this.accountDataDir,
      FERRYX_ACCOUNT_ORIGIN: this.accountOrigin,
      FERRYX_ACCOUNT_RELAY_ORIGIN: this.accountOrigin,
      FERRYX_ACCOUNT_BIND: `127.0.0.1:${this.accountPort}`,
      FERRYX_RELAY_MACHINE_TOKENS: this.machineToken,
      RUST_LOG: 'info',
    };

    const marker = useRelay ? RELAY_READY_MARKER : ACCOUNT_READY_MARKER;
    const spawned = spawnAndWaitForMarker([bin, ...args], {
      cwd: this.runDir,
      env,
      logFile,
      marker,
      timeoutMs: 45_000,
      label: useRelay ? 'relay-account' : 'account',
    });

    const handle = {
      kind: useRelay ? 'relay-account' : 'account',
      pid: spawned.proc.pid,
      proc: spawned.proc,
      logFile,
      origin: this.accountOrigin,
      port: this.accountPort,
    };
    this.accountServer = handle;

    try {
      await spawned.ready;
    } catch (error) {
      this.accountServer = null;
      await stopChildProcess(spawned.proc, 5_000);
      throw error;
    }

    return handle;
  }

  /** Stops the running account/relay server cleanly (used for IS-4, IS-10, IS-15 offline tests). */
  async stopAccountService() {
    const server = this.accountServer;
    if (!server) return;
    this.accountServer = null;
    await stopChildProcess(server.proc, 10_000);
  }

  /** Creates an isolated machine layout & environment without starting its daemon yet. */
  createMachine(role, { extraEnv = {} } = {}) {
    const root = path.join(this.runDir, `machine-${role}`);
    const runtimeDir = path.join(this.runtimeBaseDir, role);
    const layout = {
      role,
      root,
      home: path.join(root, 'home'),
      dataDir: path.join(root, 'data'),
      runtimeDir,
      sessionDir: path.join(root, 'sessions'),
      vaultHome: path.join(root, 'data', 'vault'),
      presenceScript: path.join(root, 'qa-presence.json'),
      logsDir: path.join(root, 'logs'),
      daemonLog: path.join(root, 'logs', 'daemon.log'),
      gatewayPort: reserveFreePort(),
    };

    assertMachineIsolation(layout, [this.runDir, this.runtimeBaseDir]);

    for (const dir of [layout.root, layout.home, layout.dataDir, layout.runtimeDir, layout.sessionDir, layout.vaultHome, layout.logsDir]) {
      mkdirSync(dir, { recursive: true, mode: 0o700 });
    }
    writePresenceScript(layout.presenceScript, this.runId, []);

    // Seed a real paired browser controller (SHA-256 secret digest + `*` grants) so local and
    // cross-machine `ferryx-cli browser` / MCP calls authenticate cleanly under `requirePairing: true`.
    const controllerId = randomUUID();
    const controllerSecret = randomBytes(32).toString('hex');
    const controllerDigest = Array.from(createHash('sha256').update(controllerSecret, 'utf8').digest());
    const browserDir = path.join(layout.dataDir, 'browser');
    const controllersClientDir = path.join(browserDir, 'controllers', 'client');
    mkdirSync(controllersClientDir, { recursive: true, mode: 0o700 });
    writeFileSync(
      path.join(browserDir, 'agent-authority.json'),
      `${JSON.stringify({
        settings: { requirePairing: true },
        registry: {
          controllers: [[controllerId, { label: `qa-${role}`, digest: controllerDigest, epoch: 1, revoked: false }]],
          grants: [[controllerId, { origin: '*', scopes: ['read', 'interact', 'eval'], persistent: true, persistentScopes: ['read', 'interact', 'eval'] }]],
        },
      }, null, 2)}\n`,
      { mode: 0o600 },
    );
    writeFileSync(
      path.join(browserDir, 'controllers', 'default.json'),
      `${JSON.stringify({ id: controllerId }, null, 2)}\n`,
      { mode: 0o600 },
    );
    writeFileSync(
      path.join(controllersClientDir, `${controllerId}.json`),
      `${JSON.stringify({ id: controllerId, label: `qa-${role}`, secret: controllerSecret }, null, 2)}\n`,
      { mode: 0o600 },
    );

    const env = {
      PATH: process.env.PATH ?? '/usr/local/bin:/usr/bin:/bin',
      ...(process.env.SystemRoot ? { SystemRoot: process.env.SystemRoot } : {}),
      ...(process.env.DBUS_SESSION_BUS_ADDRESS ? { DBUS_SESSION_BUS_ADDRESS: process.env.DBUS_SESSION_BUS_ADDRESS } : {}),
      HOME: layout.home,
      TMPDIR: layout.root,
      TEMP: layout.root,
      TMP: layout.root,
      FERRYX_DATA_DIR: layout.dataDir,
      FERRYX_RUNTIME_DIR: layout.runtimeDir,
      FERRYX_SESSION_DIR: layout.sessionDir,
      FERRYX_VAULT_HOME: layout.vaultHome,
      FERRYX_QA_RUN_ID: this.runId,
      FERRYX_VAULT_QA_PRESENCE_SCRIPT: layout.presenceScript,
      FERRYX_QA_GATEWAY_PORT: String(layout.gatewayPort),
      FERRYX_ALLOW_INSECURE_RELAY: '1',
      FERRYX_ALLOW_INSECURE_LAN: '1',
      FERRYX_ALLOW_INSECURE_DIRECT: '1',
      FERRYX_ENROLL_DEVICE_KEY: '0',
      FERRYX_ACCOUNT_ORIGIN: this.accountOrigin,
      FERRYX_RELAY_URL: this.accountOrigin,
      KEYFERRYX_SOCKET: path.join(layout.runtimeDir, 'vault-agent.sock'),
      // Keep each simulated QA machine's vault identity strictly isolated inside its own private
      // `FERRYX_VAULT_HOME` file store so multiple QA daemons under one CI UID never fight over
      // Linux Secret Service or macOS `securityd` Keychain ACLs.
      ...(process.platform === 'linux' || process.platform === 'darwin'
        ? { KEYFERRYX_ALLOW_FILE_IDENTITY: '1' }
        : {}),
      ...(!this.skipEngine && this.binaries.engineDir
        ? {
            FERRYX_CEF_ENGINE_DIR: this.binaries.engineDir,
            // Resolve isolated `.test` fixture domains (`site-a.test`, `site-b.test`, `bound.test`)
            // to loopback inside Chromium so IS-6 exercises real end-to-end single-site login handoff.
            FERRYX_ENGINE_EXTRA_ARGS: '--host-resolver-rules="MAP *.test 127.0.0.1"',
          }
        : {}),
      ...extraEnv,
    };

    const machine = {
      role,
      layout,
      env,
      controllerId,
      controllerSecret,
      proc: null,
      pid: null,
      eventStream: null,
      daemonSocket: path.join(layout.runtimeDir, 'daemon.sock'),
      agentSocket: path.join(layout.runtimeDir, 'vault-agent.sock'),
      daemonRpc: (request, opts) => unixJsonRpc(path.join(layout.runtimeDir, 'daemon.sock'), request, opts),
      agentRpc: (method, params = {}, opts) =>
        unixJsonRpc(path.join(layout.runtimeDir, 'vault-agent.sock'), { id: randomUUID(), method, params }, opts),
      ownerRpc: (method, params = {}, opts) =>
        unixJsonRpc(path.join(layout.runtimeDir, 'daemon.sock'), { type: 'vaultOwnerV1', op: { method, params } }, opts),
      approvedOwnerRpc: async (method, params = {}, opts) => {
        writePresenceScript(layout.presenceScript, this.runId, ['approve']);
        try {
          return await unixJsonRpc(
            path.join(layout.runtimeDir, 'daemon.sock'),
            { type: 'vaultOwnerV1', op: { method, params } },
            opts,
          );
        } finally {
          writePresenceScript(layout.presenceScript, this.runId, []);
        }
      },
      withOneApproval: async (fn) => {
        writePresenceScript(layout.presenceScript, this.runId, ['approve']);
        try {
          return await fn();
        } finally {
          writePresenceScript(layout.presenceScript, this.runId, []);
        }
      },
      cli: (args, opts = {}) => runCli(this.binaries.cli, args, { env, cwd: layout.root, ...opts }),
      readMachineId: () => {
        const identityPath = path.join(layout.dataDir, 'remote', 'identity.json');
        if (!existsSync(identityPath)) return null;
        return JSON.parse(readFileSync(identityPath, 'utf8')).machineId ?? null;
      },
      readAccountSession: () => {
        const sessionPath = path.join(layout.dataDir, 'remote', 'account-session.json');
        if (!existsSync(sessionPath)) return null;
        return JSON.parse(readFileSync(sessionPath, 'utf8'));
      },
    };

    this.machines.set(role, machine);
    return machine;
  }

  /**
   * On macOS, initializes an isolated unlocked default keychain inside the machine's private
   * `HOME` so neither the vault broker nor browser sync key slots ever touch the real user keychain.
   */
  ensureMacMachineKeychain(machine) {
    if (process.platform !== 'darwin') return;
    if (!isPathInside(machine.layout.home, this.runDir)) {
      throw new IsolationError(`keychain home ${machine.layout.home} is outside run root`);
    }
    const keychainFile = path.join(machine.layout.home, 'Library', 'Keychains', 'login.keychain-db');
    if (existsSync(keychainFile)) return;
    mkdirSync(path.dirname(keychainFile), { recursive: true, mode: 0o700 });
    mkdirSync(path.join(machine.layout.home, 'Library', 'Preferences'), { recursive: true, mode: 0o700 });
    const pass = 'bve-qa';
    for (const args of [
      ['create-keychain', '-p', pass, keychainFile],
      ['list-keychains', '-d', 'user', '-s', keychainFile],
      ['default-keychain', '-d', 'user', '-s', keychainFile],
      ['unlock-keychain', '-p', pass, keychainFile],
      ['set-keychain-settings', keychainFile],
    ]) {
      const res = Bun.spawnSync(['/usr/bin/security', ...args], {
        env: { ...machine.env, HOME: machine.layout.home },
        stdout: 'pipe',
        stderr: 'pipe',
      });
      if (res.exitCode !== 0) {
        const stderr = new TextDecoder().decode(res.stderr).trim();
        throw new Error(`security ${args[0]} failed on ${machine.role} (exit ${res.exitCode}): ${stderr}`);
      }
    }
  }

  /** Starts a machine's isolated daemon (`ferryx --daemon`) and waits for `FERRYX_DAEMON_READY`. */
  async startDaemon(role, { extraArgs = [], readyTimeoutMs = 90_000 } = {}) {
    const machine = this.machines.get(role);
    if (!machine) throw new Error(`unknown machine ${role}`);
    if (machine.proc) return machine;
    this.ensureMacMachineKeychain(machine);

    const daemonBin = this.binaries.ferryx || this.binaries.cli;
    if (!daemonBin) throw new Error('missing ferryx / ferryx-cli binary');

    machine.gen = (machine.gen ?? 0) + 1;
    const logFile = path.join(machine.layout.logsDir, `daemon-gen-${machine.gen}.log`);
    machine.layout.daemonLog = logFile;

    const spawned = spawnAndWaitForMarker([daemonBin, '--daemon', ...extraArgs], {
      cwd: machine.layout.root,
      env: machine.env,
      logFile,
      marker: DAEMON_READY_MARKER,
      timeoutMs: readyTimeoutMs,
      label: `daemon ${role}`,
    });

    machine.proc = spawned.proc;
    machine.pid = spawned.proc.pid;

    try {
      await spawned.ready;
    } catch (error) {
      machine.proc = null;
      machine.pid = null;
      await stopChildProcess(spawned.proc, 5_000);
      throw error;
    }

    return machine;
  }

  /** Stops a machine's daemon cleanly (closing any attached event stream first). */
  async stopDaemon(role) {
    const machine = this.machines.get(role);
    if (!machine) return;
    if (machine.eventStream) {
      await machine.eventStream.close().catch(() => {});
      machine.eventStream = null;
    }
    if (!machine.proc) return;
    const proc = machine.proc;
    machine.proc = null;
    machine.pid = null;
    await stopChildProcess(proc, 15_000);
  }

  /** Signs `role` into the local account service via `ferryx-cli account login` + `FileMailer`. */
  async signInMachine(role, { email = `bve-${this.runId}@qa.invalid`, origin = this.accountOrigin } = {}) {
    const machine = this.machines.get(role);
    if (!machine) throw new Error(`unknown machine ${role}`);
    const mailDir = path.join(this.accountDataDir, 'mail');
    mkdirSync(mailDir, { recursive: true, mode: 0o700 });
    const seen = new Set(readdirSync(mailDir).filter((n) => n.startsWith('magic-link-')));
    const mailWait = watchNextMagicLink(mailDir, seen, 30_000);
    mailWait.promise.catch(() => {});

    const loginPromise = machine.cli(['account', 'login', '--email', email, '--origin', origin], {
      timeoutMs: 45_000,
    });
    loginPromise.then((res) => {
      if (res.code !== 0) {
        mailWait.cancel(new Error(`account login exited ${res.code} before mail arrived`));
      }
    });

    const link = await mailWait.promise;
    await approveMagicLink(link);
    const loginRes = await loginPromise;
    if (loginRes.code !== 0) {
      throw new Error(`account login on ${role} failed (exit ${loginRes.code})`);
    }
    return machine.readAccountSession();
  }

  /** Configures a machine's gateway in relay mode and waits for its relay control channel. */
  async connectRelayGateway(role, { timeoutMs = 45_000 } = {}) {
    const machine = this.machines.get(role);
    if (!machine) throw new Error(`unknown machine ${role}`);
    const tracingLog = path.join(machine.layout.dataDir, 'logs', 'daemon.log');
    const prev = existsSync(tracingLog)
      ? readFileSync(tracingLog, 'utf8').split('relay control channel connected').length - 1
      : 0;
    const reply = await machine.daemonRpc({
      type: 'remoteConfigure',
      config: {
        mode: 'relay',
        port: machine.layout.gatewayPort,
        allowControl: true,
        relayUrl: this.accountOrigin,
      },
    });
    if (reply?.type !== 'remoteConfigureOk') {
      throw new Error(`remoteConfigure on ${role} failed: ${JSON.stringify(reply)}`);
    }
    await waitForFileContains(tracingLog, 'relay control channel connected', {
      timeoutMs,
      afterCount: prev,
    });
    return reply;
  }

  /** Reconciles paired hosts on `clientRole` until `targetRole` appears online. */
  async pairMachines(clientRole, targetRole, { timeoutMs = 30_000 } = {}) {
    const client = this.machines.get(clientRole);
    const target = this.machines.get(targetRole);
    if (!client || !target) throw new Error(`unknown pair ${clientRole} -> ${targetRole}`);
    const targetMachineId = target.readMachineId();
    if (!targetMachineId) throw new Error(`target ${targetRole} has no machine identity`);

    let lastDiag = 'no reconcile reply';
    try {
      const { value: host } = await waitUntil(
        async () => {
          const rec = await client.daemonRpc({ type: 'pairedHostReconcile' });
          const listed = await client.daemonRpc({ type: 'pairedHostList' });
          const hosts = listed?.hosts ?? [];
          const candidate = hosts.find((row) => row.machineId === targetMachineId);
          lastDiag = JSON.stringify({
            blocked: rec?.report?.blocked ?? null,
            skipped: (rec?.report?.skipped ?? []).map((s) => s.code),
            pairedCount: (rec?.report?.paired ?? []).length,
            listedCount: hosts.length,
            candidateAuth: candidate?.authStatus ?? null,
            candidateOnline: candidate?.online ?? null,
          });
          if (candidate && candidate.authStatus === 'paired' && candidate.online !== false) {
            return candidate;
          }
          if (candidate && candidate.authStatus === 'paired' && candidate.online === false) {
            // Wake the daemon's reachability probe loop (idle cadence is 5m) after a startup relay reconnect.
            await client.daemonRpc({ type: 'pairedHostReachabilityList' }).catch(() => {});
          }
          return null;
        },
        { timeoutMs, intervalMs: 250, label: `pair ${clientRole} -> ${targetRole}` },
      );
      return host;
    } catch (error) {
      throw new Error(`${error.message} (${lastDiag})`);
    }
  }

  registerCleanup(fn) {
    this.extraCleanups.push(fn);
  }

  /** Stops all daemons, servers, and auxiliary helpers, then deletes temporary socket dirs. */
  async cleanup({ keepRunDir = false } = {}) {
    if (this.cleanedUp) return;
    this.cleanedUp = true;

    for (const fn of [...this.extraCleanups].reverse()) {
      await Promise.resolve(fn()).catch(() => {});
    }
    for (const role of [...this.machines.keys()].reverse()) {
      await this.stopDaemon(role).catch(() => {});
    }
    await this.stopAccountService().catch(() => {});

    try {
      rmSync(this.runtimeBaseDir, { recursive: true, force: true });
    } catch {
      // ignore
    }
    if (!keepRunDir) {
      try {
        rmSync(this.runDir, { recursive: true, force: true });
      } catch {
        // ignore
      }
    }
  }
}

function spawnAndWaitForMarker(argv, { cwd, env, logFile, marker, timeoutMs, label }) {
  mkdirSync(path.dirname(logFile), { recursive: true });
  writeFileSync(logFile, '', { mode: 0o600 });

  const proc = Bun.spawn(argv, {
    cwd,
    env,
    stdin: 'ignore',
    stdout: 'pipe',
    stderr: 'pipe',
  });

  let readyResolve;
  let readyReject;
  let settled = false;
  let combinedTail = '';

  const ready = new Promise((resolve, reject) => {
    readyResolve = resolve;
    readyReject = reject;
  });
  ready.catch(() => {});

  const timer = setTimeout(() => {
    if (settled) return;
    settled = true;
    readyReject(new Error(`deadline ${timeoutMs}ms waiting for ${label} readiness (${marker})`));
  }, timeoutMs);

  const pump = async (stream) => {
    const decoder = new TextDecoder();
    for await (const chunk of stream) {
      const text = decoder.decode(chunk, { stream: true });
      try {
        appendFileSync(logFile, text);
      } catch {
        // ignore log write errors during teardown
      }
      combinedTail = `${combinedTail}${text}`.slice(-8192);
      if (!settled && combinedTail.includes(marker)) {
        settled = true;
        clearTimeout(timer);
        readyResolve({ pid: proc.pid, logFile });
      }
    }
  };

  pump(proc.stdout).catch(() => {});
  pump(proc.stderr).catch(() => {});

  proc.exited.then((code) => {
    if (!settled) {
      settled = true;
      clearTimeout(timer);
      readyReject(new Error(`${label} exited with code ${code} before readiness`));
    }
  });

  return { proc, ready };
}

async function stopChildProcess(proc, graceMs = 10_000) {
  if (!proc) return;
  try {
    proc.kill('SIGTERM');
  } catch {
    return;
  }
  const exited = await Promise.race([
    proc.exited.then(() => true),
    new Promise((resolve) => setTimeout(() => resolve(false), graceMs)),
  ]);
  if (!exited) {
    try {
      proc.kill('SIGKILL');
    } catch {
      // ignore
    }
    await Promise.race([proc.exited, new Promise((resolve) => setTimeout(resolve, 3_000))]);
  }
}
