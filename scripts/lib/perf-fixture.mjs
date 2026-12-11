// Shared isolated-root fixture for the daemon/keeper harnesses (scripts/soak-pty-footprint.mjs,
// scripts/perf/perf-gate.mjs). Everything here either builds the private root a run uses, starts or
// talks to the processes the run spawned inside it, or reads those processes' OS identity. Nothing
// here resolves, connects to or signals anything outside the run root: the isolation contract and the
// fail-closed error types are documented once, here, and both harnesses inherit them.
//
// Runs on Bun (the repo rule); only node: modules Bun implements are used.

import { spawnSync } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { existsSync, mkdirSync, readFileSync } from 'node:fs';
import net from 'node:net';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

import { keeperPayloadDirFor, stageAppBundle } from './keeper-bundle.mjs';

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..');

export const KEEPER_SOCKET_NAME = 'keeper.sock';
export const DAEMON_SOCKET_NAME = 'daemon.sock';
export const CONTROL_SOCKET_NAME = 'control.sock'; // daemon::control::CONTROL_SOCKET_FILE
export const DAEMON_READY_MARKER = 'FERRYX_DAEMON_READY';
/** macOS caps `sun_path` at 104 bytes including the NUL; both sockets must fit. */
export const MAX_SOCKET_PATH_BYTES = 103;

/** Keeper framing constants (crates/ferryx-ptykeeper/src/protocol.rs). Pinned, never renumbered. */
const KEEPER_HEADER_BYTES = 60;
const KEEPER_MAGIC = Buffer.from('FXKP', 'ascii');
const KEEPER_FRAMING_VERSION = 1;
export const KEEPER_KIND = Object.freeze({
  hello: 0x0001,
  helloAck: 0x0002,
  ownershipQuery: 0x0070,
  ownershipList: 0x0071,
  shutdown: 0x00f1,
  error: 0x00f0,
});

/** A usage or guard error: the run cannot start safely. */
export class GuardError extends Error {}
/** The run cannot establish something the acceptance depends on. Fail closed, never pass. */
export class UnverifiedError extends Error {
  constructor(code, message) {
    super(`${code}: ${message}`);
    this.code = code;
  }
}
/** A recorded process left while the run was in progress. */
export class ProcessGoneError extends Error {}

/**
 * Child argv for each binary. `spawn(file, args)` puts `args` at argv[1..], so the executable path
 * must NOT be repeated in the array: the keeper parses its own argv strictly and would reject its
 * own path as `unknown argument`, exiting 2 before it binds a socket (crates/ferryx-ptykeeper/src/
 * main.rs). Kept as exported functions so the mistake stays provable by a test.
 */
export function keeperArgv(socketPath) {
  return ['--socket', socketPath];
}

export function daemonArgv() {
  return ['--daemon']; // parse_launch_mode scans every arg, so argv[1] is enough
}

/** Where the user's real daemon lives. Computed only so a run can refuse to equal it. */
export function productionRuntimeDir(env = process.env, platform = process.platform) {
  if (platform === 'win32') {
    const base = env.LOCALAPPDATA || env.TEMP || 'C:\\ProgramData';
    return path.join(base, 'Ferryx', 'runtime');
  }
  if (typeof process.getuid !== 'function') return null;
  return path.join('/tmp', `ferryx-${process.getuid()}`);
}

export function isInside(child, parent) {
  const sep = path.sep;
  const normalise = (value) => (value.endsWith(sep) ? value : value + sep);
  return child === parent || child.startsWith(normalise(parent));
}

/**
 * Stages `daemonBin` into a minimal app bundle inside `layout.root`, and returns the executable to run.
 *
 * `keeper_startup::ensure_keeper` -> `bundle_keeper_dir(current_exe())` reads the executable's own
 * path: the parent must be named `MacOS` and `../Resources/keeper/ferryx-ptykeeper` must exist, with
 * no environment override. A daemon started straight from `target/debug/ferryx` therefore answers
 * `PayloadAbsent`, `start_production` aborts, the new-session routing flag is never written, and
 * every pane in this soak stays daemon-owned -- which is exactly the `KEEPER_ROUTING_UNVERIFIED`
 * outcome this run used to report. Staging the real bytes into the shipped layout is what lets the
 * soak measure a keeper-owned footprint at all.
 *
 * `sourceDir` is the source tree the daemon and keeper were built from: the keeper generation is
 * named after its `src-tauri` version (what the daemon's CARGO_PKG_VERSION installs under) and the
 * protocol is read from its keeper library. Binaries built from another commit than this checkout
 * must name their own tree, or the staged generation disagrees with the daemon under test.
 *
 * Linux has no keeper to install (`daemon/mod.rs` gates the module to macOS), so the daemon is run as
 * given there; the argv and environment the soak passes are unchanged on both platforms.
 */
export function stageSoakDaemon(layout, daemonBin, keeperBin, platform = process.platform, sourceDir = REPO_ROOT) {
  if (platform !== 'darwin') return daemonBin;
  if (keeperPayloadDirFor(daemonBin) !== null) return daemonBin;
  const staged = stageAppBundle({
    appPath: path.join(layout.root, 'Ferryx.app'),
    daemonBinary: daemonBin,
    keeperBinary: keeperBin,
    sourceDir,
    triples: [],
  });
  return staged.daemon;
}

/** Every path the run will use. Pure: building the layout creates nothing. */
export function makeLayout(root) {
  return {
    root,
    runtime: path.join(root, 'run'),
    legacyRuntime: path.join(root, 'legacy-runtime'),
    data: path.join(root, 'data'),
    sessions: path.join(root, 'sessions'),
    home: path.join(root, 'home'),
    tmp: path.join(root, 'tmp'),
    logs: path.join(root, 'logs'),
    keeper: path.join(root, 'keeper'),
    project: path.join(root, 'project'),
    daemonSocket: path.join(root, 'run', DAEMON_SOCKET_NAME),
    controlSocket: path.join(root, 'run', CONTROL_SOCKET_NAME),
    keeperSocket: path.join(root, 'run', KEEPER_SOCKET_NAME),
  };
}

/** Refuses a layout that could point a process at the user's real daemon, or at a bad UDS path. */
export function assertIsolated(layout, env = process.env) {
  const production = productionRuntimeDir(env);
  for (const key of ['runtime', 'legacyRuntime', 'data', 'sessions', 'home', 'tmp', 'logs', 'project']) {
    if (!layout[key]) throw new GuardError(`layout.${key} is unset`);
    if (!isInside(layout[key], layout.root)) {
      throw new GuardError(`layout.${key}=${layout[key]} is outside the run root ${layout.root}`);
    }
  }
  if (production && (layout.root === production || layout.runtime === production)) {
    throw new GuardError(`run root ${layout.root} would reach the production runtime ${production}`);
  }
  for (const key of ['daemonSocket', 'controlSocket', 'keeperSocket']) {
    const length = Buffer.byteLength(layout[key], 'utf8');
    if (length > MAX_SOCKET_PATH_BYTES) {
      throw new GuardError(
        `${key} ${layout[key]} is ${length} bytes, longer than the ${MAX_SOCKET_PATH_BYTES} byte unix socket limit`,
      );
    }
  }
  return layout;
}

export function ensureLayout(layout) {
  for (const dir of [
    layout.runtime, layout.legacyRuntime, layout.data, layout.sessions,
    layout.home, layout.tmp, layout.logs, layout.keeper, layout.project,
  ]) {
    mkdirSync(dir, { recursive: true, mode: 0o700 });
  }
  return layout;
}

/**
 * The child env: every location key the daemon and keeper read points inside `layout`. The set is
 * the one scripts/qa/unified-supervisor/harness.mjs uses for the same reason - it is what makes
 * supervisor_windows.rs and launchd.rs refuse to install anything. `extra` is layered under the
 * location keys (so it can never move one of them out of the root), and `label` names the QA
 * supervisor (`ferryx-<label>-<runId>`).
 */
export function isolatedChildEnv(layout, runId, base = process.env, extra = {}, label = 'soak') {
  return {
    ...base,
    ...extra,
    HOME: layout.home,
    USERPROFILE: layout.home,
    XDG_CONFIG_HOME: path.join(layout.home, 'config'),
    XDG_DATA_HOME: path.join(layout.home, 'data'),
    XDG_CACHE_HOME: path.join(layout.home, 'cache'),
    XDG_STATE_HOME: path.join(layout.home, 'state'),
    TMPDIR: layout.tmp,
    FERRYX_RUNTIME_DIR: layout.runtime,
    FERRYX_LEGACY_RUNTIME_DIR: layout.legacyRuntime,
    FERRYX_DATA_DIR: layout.data,
    FERRYX_SESSION_DIR: layout.sessions,
    FERRYX_ACCOUNT_DATA_DIR: path.join(layout.data, 'account'),
    FERRYX_RELAY_DATA_DIR: path.join(layout.data, 'relay'),
    FERRYX_KEEPER_DIR: layout.keeper,
    FERRYX_PTY_KEEPER_PLIST_PATH: path.join(layout.home, 'com.ferryx.ptykeeper.plist'),
    // A QA supervisor name is what makes the supervisor refuse to install a real OS job.
    FERRYX_DAEMON_SUPERVISOR_NAME: `ferryx-${label}-${runId}`,
    FERRYX_QA_RUN_ID: runId,
  };
}

// ---------------------------------------------------------------------------------------------
// process identity: recorded at spawn, re-checked before every use
// ---------------------------------------------------------------------------------------------

/**
 * One `ps` row for `pid`: pid, ppid, resident bytes, the OS start stamp and the executable path.
 * `lstart` is the OS identity that survives pid reuse; `comm` (not `args`) is the executable, so a
 * reused pid running a different program can never look like ours. macOS and Linux both report rss
 * in KiB. Returns null when the process does not exist or ps failed.
 */
export function processIdentity(pid, run = spawnSync) {
  const probe = probeProcess(pid, run);
  return probe.state === 'alive' ? probe.identity : null;
}

/**
 * Liveness of one pid, in three states rather than two.
 *
 * `processIdentity` collapses "there is no such process" and "I could not read the process table" into
 * the same `null`. That is fine for teardown, where an unreadable process is simply not signalled, but
 * it is unsafe for the post-shutdown census: there, `null` was being read as proof that a pane had been
 * reaped, so a failed `ps` (missing binary, EAGAIN, an unparseable localised row, a permissions error)
 * fabricated "gone" for a shell that was still running, and the run then deleted the root underneath
 * it. This distinguishes the two:
 *
 *   - `alive`   - `ps` printed a row for the pid that parsed. `identity` is that row.
 *   - `gone`    - `ps` completed and printed nothing at all for the pid, with nothing on stderr. The
 *                 kernel had no matching process, which is the only real evidence of absence.
 *   - `unknown` - anything else: a non-empty stderr, a status that is neither 0 nor the no-match
 *                 status, non-string stdout, or output that did not parse. Not evidence of absence.
 *
 * The distinction rests on `ps`'s own behaviour: a missing pid yields exit 1 with empty stdout and
 * empty stderr, so silence is the signature of "no such process", while any diagnostic text means the
 * read itself failed. Guessing in the other direction here is what caused the defect.
 */
export function probeProcess(pid, run = spawnSync) {
  if (!Number.isInteger(pid) || pid <= 0) {
    return { state: 'unknown', reason: 'pid-not-a-positive-integer' };
  }
  let result;
  try {
    result = run('ps', ['-p', String(pid), '-o', 'pid=,ppid=,rss=,lstart=,comm='], {
      encoding: 'utf8',
      env: { ...process.env, ...PS_ENV_PIN },
    });
  } catch (error) {
    return { state: 'unknown', reason: `ps-threw: ${String(error?.message ?? error)}` };
  }
  if (!result || typeof result.stdout !== 'string') {
    return { state: 'unknown', reason: 'ps-returned-no-stdout-string' };
  }
  const stderr = typeof result.stderr === 'string' ? result.stderr.trim() : '';
  const stdout = result.stdout.trim();
  if (stdout) {
    const identity = parsePsRow(stdout);
    if (!identity) return { state: 'unknown', reason: 'ps-row-unparseable' };
    return { state: 'alive', identity };
  }
  // Empty stdout. Silence is the only acceptable evidence of absence: any stderr text, or a status
  // that is not a clean success or the documented no-match code, means the read failed rather than
  // the process being missing.
  if (stderr) return { state: 'unknown', reason: `ps-stderr: ${stderr.split('\n')[0]}` };
  if (result.status !== 0 && result.status !== 1) {
    return { state: 'unknown', reason: `ps-status-${String(result.status)}` };
  }
  if (result.error) return { state: 'unknown', reason: `ps-error: ${String(result.error?.message ?? result.error)}` };
  return { state: 'gone' };
}

/**
 * `lstart` and `comm` are localised: under a UTF-8 German or Japanese locale `ps` prints a translated
 * weekday/month and the parser below finds nothing, which turns every identity read into null and
 * disables teardown for the whole run. The child process owns its own locale, so the read is pinned
 * to C regardless of the operator's session. Without this the Darwin lane cannot pass on a
 * localised host - not a safety bug, but an unpassable run.
 */
export const PS_ENV_PIN = Object.freeze({ LC_ALL: 'C', LANG: 'C', LC_TIME: 'C' });

const PS_LSTART = /^(\d+)\s+(\d+)\s+(\d+)\s+([A-Z][a-z]{2}\s+[A-Z][a-z]{2}\s+\d{1,2}\s+\d{2}:\d{2}:\d{2}\s+\d{4})\s+(.*)$/;

export function parsePsRow(stdout) {
  const line = String(stdout ?? '').trim();
  if (!line) return null;
  const match = PS_LSTART.exec(line);
  if (!match) return null;
  const args = match[5].trim();
  return {
    pid: Number(match[1]),
    ppid: Number(match[2]),
    rssBytes: Number(match[3]) * 1024,
    startStamp: match[4].replace(/\s+/g, ' ').trim(),
    executable: args,
  };
}

/**
 * `footprint -p <pid>` header: "ferryx [123]: 64-bit    Footprint: 1616 KB (...)".
 *
 * This, not resident size, is the quantity the plan states its acceptance in: the "Measured facts"
 * row that motivated the 2.5 GiB target is a `footprint -p` reading, and phys_footprint is what the
 * process is actually charged for. `ps -o rss` counts shared clean file-backed pages and whatever
 * happens to be resident at that instant, which is why a footprint acceptance judged on RSS was
 * reading a different (and much noisier) number than the one the band was written against.
 */
export function parseMacFootprint(stdout) {
  const match = /Footprint:\s*([\d.]+)\s*(B|KB|MB|GB)\b/.exec(String(stdout ?? ''));
  if (!match) return null;
  const unit = { B: 1, KB: 1024, MB: 1024 ** 2, GB: 1024 ** 3 }[match[2]];
  const bytes = Math.round(Number(match[1]) * unit);
  return Number.isFinite(bytes) && bytes > 0 ? bytes : null;
}

/**
 * Bytes the process is charged for, on the plan's own basis. macOS answers with phys_footprint from
 * `/usr/bin/footprint`; every other platform keeps the resident size already read for identity, so
 * the Linux lane is unchanged. Returns null (never a fabricated number) when the tool is missing or
 * its output does not parse, and the caller then falls back to the resident sum and says so.
 */
export function measureFootprintBytes(pid, run = spawnSync, platform = process.platform) {
  if (platform !== 'darwin' || !Number.isInteger(pid) || pid <= 0) return null;
  let result;
  try {
    result = run('/usr/bin/footprint', ['-p', String(pid)], {
      encoding: 'utf8',
      maxBuffer: 8 * 1024 * 1024,
      env: { ...process.env, ...PS_ENV_PIN },
    });
  } catch {
    return null;
  }
  if (!result || typeof result.stdout !== 'string') return null;
  return parseMacFootprint(result.stdout);
}

/** True while `pid` is still the exact process that was recorded. */
export function identityMatches(recorded, current) {
  if (!recorded || !current) return false;
  return (
    current.pid === recorded.pid &&
    current.startStamp === recorded.startStamp &&
    current.executable === recorded.executable
  );
}

// ---------------------------------------------------------------------------------------------
// daemon wire: JSON lines on a unix socket (data protocol and the frozen control-v1 channel)
// ---------------------------------------------------------------------------------------------

/** Frames the daemon pushes to an attached connection; they never answer a call. */
const PUSH_TYPES = new Set(['output', 'replayChunk', 'replayGap', 'gap', 'agentState', 'event', 'exit']);

/** Binary attach-stream frames (src-tauri/src/daemon/protocol.rs, BINARY_STREAM_*). */
const BINARY_HEADER_BYTES = 20;
const BINARY_KIND_OUTPUT = 1;
const BINARY_KIND_JSON = 2;
const BINARY_FLAG_READ_MICROS = 1;

/**
 * Splits the complete binary frames off the front of `buffer`. Output frames become
 * `{ type: 'output', sequence, byteLength, payload }` (`payload` is a view into `buffer`, valid until
 * the caller drops it), JSON frames their parsed object.
 * Returns the frames and the unconsumed tail.
 */
export function takeBinaryFrames(buffer) {
  const frames = [];
  let offset = 0;
  while (buffer.length - offset >= BINARY_HEADER_BYTES) {
    const kind = buffer[offset];
    const extension = buffer[offset + 1] & BINARY_FLAG_READ_MICROS ? 8 : 0;
    const length = buffer.readUInt32LE(offset + 12);
    const end = offset + BINARY_HEADER_BYTES + extension + length;
    if (buffer.length < end) break;
    const payload = buffer.subarray(end - length, end);
    if (kind === BINARY_KIND_OUTPUT) {
      frames.push({ type: 'output', sequence: Number(buffer.readBigUInt64LE(offset + 4)), byteLength: length, payload });
    } else if (kind === BINARY_KIND_JSON) {
      try {
        frames.push(JSON.parse(payload.toString('utf8')));
      } catch {
        // a frame this harness cannot parse is skipped, as the daemon client does
      }
    }
    offset = end;
  }
  return { frames, rest: buffer.subarray(offset) };
}

/**
 * Where the daemon's data or control endpoint is reached. Unix: its socket in the run dir. Windows
 * has no unix sockets: the daemon binds 127.0.0.1:0 and publishes the port (`daemon.port`,
 * `control.port`, as found in a maho-win run dir) next to a per-boot token (`daemon.token`,
 * `control.token`) that the first frame of every connection must carry
 * (src-tauri/src/daemon/server.rs publish_transport_rendezvous, daemon/control.rs connect).
 * Returns `{ path }` or `{ host, port, token }`, or null while the Windows files are not all there.
 */
export function daemonEndpoint(layout, which, platform = process.platform) {
  if (which !== 'data' && which !== 'control') throw new Error(`unknown daemon endpoint ${which}`);
  if (platform !== 'win32') return { path: which === 'data' ? layout.daemonSocket : layout.controlSocket };
  const dir = path.dirname(layout.daemonSocket);
  const [portFile, tokenFile] = which === 'data'
    ? [path.join(dir, 'daemon.port'), path.join(dir, 'daemon.token')]
    : [path.join(dir, 'control.port'), path.join(dir, 'control.token')];
  let port;
  let token;
  try {
    port = Number(readFileSync(portFile, 'utf8').trim());
    token = readFileSync(tokenFile, 'utf8').trim();
  } catch {
    return null;
  }
  if (!Number.isInteger(port) || port <= 0 || port > 65_535 || token.length === 0) return null;
  return { host: '127.0.0.1', port, token };
}

/**
 * A JSON-lines client for the daemon data/control endpoints (`daemonEndpoint`, or a bare unix
 * socket path). Pushed frames (PUSH_TYPES) go to `onPush` (when given) and never resolve a call;
 * every other frame answers the oldest call. A Windows endpoint's token rides on the first frame.
 * An `attachOk` carrying `binaryOutput: true` switches the rest of the connection to binary
 * frames, exactly as the daemon does after acknowledging `attach { binaryOutput: true }`.
 */
export function connectJsonLines(endpoint, timeoutMs = 15_000, callTimeoutMs = 30_000, onPush = null) {
  const target = typeof endpoint === 'string' ? { path: endpoint } : endpoint;
  const socketPath = target.path ?? `127.0.0.1:${target.port}`;
  let token = target.token ?? null;
  return new Promise((resolve, reject) => {
    const socket = net.connect(target.path ? { path: target.path } : { host: target.host, port: target.port });
    let buffer = Buffer.alloc(0);
    let binary = false;
    let settled = false;
    const pending = [];
    socket.setNoDelay(true);

    const failAll = (error) => {
      while (pending.length > 0) pending.shift().reject(error);
    };
    const timer = setTimeout(() => {
      if (settled) return;
      settled = true;
      socket.destroy();
      reject(new Error(`timed out connecting to ${socketPath}`));
    }, timeoutMs);

    const deliver = (value) => {
      // Streamed pane output is pushed, not answered. Every other frame is a reply and resolves
      // the oldest outstanding call.
      if (value && PUSH_TYPES.has(value.type)) {
        if (onPush) onPush(value);
        return;
      }
      // An acknowledged binary attach switches the rest of the connection to binary frames.
      if (value?.type === 'attachOk' && value.binaryOutput === true) binary = true;
      const waiter = pending.shift();
      if (waiter) {
        clearTimeout(waiter.watchdog);
        waiter.resolve(value);
      }
    };
    socket.on('data', (chunk) => {
      buffer = buffer.length === 0 ? chunk : Buffer.concat([buffer, chunk]);
      while (!binary) {
        const index = buffer.indexOf(0x0a);
        if (index === -1) return;
        const line = buffer.subarray(0, index).toString('utf8').trim();
        buffer = buffer.subarray(index + 1);
        if (!line) continue;
        let value;
        try {
          value = JSON.parse(line);
        } catch {
          continue; // a partial or non-frame line is never a reply
        }
        deliver(value);
      }
      const { frames, rest } = takeBinaryFrames(buffer);
      buffer = rest;
      for (const frame of frames) deliver(frame);
    });
    socket.on('error', (error) => {
      if (!settled) {
        settled = true;
        clearTimeout(timer);
        reject(error);
        return;
      }
      failAll(error);
    });
    socket.on('close', () => {
      failAll(new Error(`connection to ${socketPath} closed`));
    });
    socket.once('connect', () => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      resolve({
        call: (request) => new Promise((resolveCall, rejectCall) => {
          if (socket.destroyed) {
            rejectCall(new Error(`connection to ${socketPath} is closed`));
            return;
          }
          // A daemon that stops answering must fail the run, not hang it: every call has a bound.
          const watchdog = setTimeout(() => {
            const index = pending.findIndex((entry) => entry.watchdog === watchdog);
            if (index !== -1) pending.splice(index, 1);
            rejectCall(new Error(`no reply to ${request?.type} within ${callTimeoutMs} ms`));
          }, callTimeoutMs);
          pending.push({ resolve: resolveCall, reject: rejectCall, watchdog });
          const frame = token === null ? request : { ...request, token };
          token = null;
          socket.write(`${JSON.stringify(frame)}\n`);
        }),
        close: () => socket.destroy(),
      });
    });
  });
}

/** The data protocol version this build speaks. Learned, never assumed: see handshakeWith. */
export async function handshakeWith(connection, pid) {
  let version = 6; // src-tauri/src/daemon/protocol.rs DAEMON_PROTOCOL_VERSION
  for (let attempt = 0; attempt < 3; attempt += 1) {
    const reply = await connection.call({ type: 'handshake', version });
    if (reply?.type === 'handshakeOk') {
      if (reply.pid !== pid) {
        throw new UnverifiedError(
          'DAEMON_NOT_ISOLATED',
          `data socket answered as pid ${reply.pid}, expected the daemon we started (${pid})`,
        );
      }
      return reply;
    }
    if (reply?.type === 'protocolMismatch' && Number.isInteger(reply.expectedVersion)) {
      version = reply.expectedVersion;
      continue;
    }
    throw new UnverifiedError('DAEMON_HANDSHAKE_FAILED', `handshake reply ${JSON.stringify(reply)}`);
  }
  throw new UnverifiedError('DAEMON_HANDSHAKE_FAILED', 'no handshakeOk after adopting expectedVersion');
}

/** control-v1 Hello. `pid` is the isolation proof: it must be the daemon we started. */
export async function controlHello(control, pid) {
  const reply = await control.call({ control: 1, op: 'Hello' });
  if (!reply || reply.ok !== true) {
    throw new UnverifiedError('DAEMON_CONTROL_UNAVAILABLE', `control Hello refused: ${JSON.stringify(reply)}`);
  }
  if (reply.pid !== pid) {
    throw new UnverifiedError(
      'DAEMON_NOT_ISOLATED',
      `control socket answered as pid ${reply.pid}, expected the daemon we started (${pid})`,
    );
  }
  return reply;
}

export async function controlInventory(control) {
  const reply = await control.call({ control: 1, op: 'Inventory' });
  if (!reply || reply.ok !== true) {
    throw new UnverifiedError('DAEMON_CONTROL_UNAVAILABLE', `control Inventory refused: ${JSON.stringify(reply)}`);
  }
  return { liveLocal: reply.live_local, liveRemote: reply.live_remote, livePaired: reply.live_paired };
}

// ---------------------------------------------------------------------------------------------
// keeper wire: 60-byte big-endian header + JSON payload (crates/ferryx-ptykeeper/src/protocol.rs)
// ---------------------------------------------------------------------------------------------

export function encodeKeeperFrame(kind, requestId, sequence, payload) {
  const id = Buffer.from(requestId, 'ascii');
  if (id.length !== 36) throw new GuardError(`keeper request id must be 36 bytes, got ${id.length}`);
  const body = Buffer.from(JSON.stringify(payload ?? {}), 'utf8');
  const header = Buffer.alloc(KEEPER_HEADER_BYTES);
  KEEPER_MAGIC.copy(header, 0);
  header.writeUInt16BE(KEEPER_FRAMING_VERSION, 4);
  header.writeUInt16BE(kind, 6);
  header.writeUInt32BE(body.length, 8);
  id.copy(header, 12);
  header.writeBigUInt64BE(BigInt(sequence), 48);
  header.writeUInt16BE(0, 56); // no attached descriptors
  header.writeUInt16BE(0, 58); // reserved flags must be 0
  return Buffer.concat([header, body]);
}

/** Decodes one frame from the front of `buffer`; returns null while more bytes are needed. */
export function decodeKeeperFrame(buffer) {
  if (buffer.length < KEEPER_HEADER_BYTES) return null;
  if (!buffer.subarray(0, 4).equals(KEEPER_MAGIC)) throw new Error('keeper frame magic is not FXKP');
  const framing = buffer.readUInt16BE(4);
  if (framing !== KEEPER_FRAMING_VERSION) throw new Error(`keeper framing version ${framing}`);
  const kind = buffer.readUInt16BE(6);
  const payloadLength = buffer.readUInt32BE(8);
  if (buffer.length < KEEPER_HEADER_BYTES + payloadLength) return null;
  const requestId = buffer.toString('ascii', 12, 48);
  const frameSequence = Number(buffer.readBigUInt64BE(48));
  const fdCount = buffer.readUInt16BE(56);
  if (fdCount !== 0) throw new Error(`keeper frame carried ${fdCount} descriptors; none expected`);
  const body = buffer.subarray(KEEPER_HEADER_BYTES, KEEPER_HEADER_BYTES + payloadLength).toString('utf8');
  let payload;
  try {
    payload = JSON.parse(body);
  } catch {
    payload = null;
  }
  return {
    frame: { kind, requestId, frameSequence, payload },
    rest: buffer.subarray(KEEPER_HEADER_BYTES + payloadLength),
  };
}

/**
 * One request/response against the keeper. Replies are correlated on `request_id`, never on "the
 * next frame": the keeper originates OUTPUT frames with a padding id, so position would be wrong.
 */
export function connectKeeper(socketPath, timeoutMs = 15_000) {
  return new Promise((resolve, reject) => {
    const socket = net.connect({ path: socketPath });
    let buffer = Buffer.alloc(0);
    let settled = false;
    const pending = new Map();
    socket.setNoDelay(true);

    const failAll = (error) => {
      for (const waiter of pending.values()) waiter.reject(error);
      pending.clear();
    };
    const timer = setTimeout(() => {
      if (settled) return;
      settled = true;
      socket.destroy();
      reject(new Error(`timed out connecting to the keeper at ${socketPath}`));
    }, timeoutMs);

    socket.on('data', (chunk) => {
      buffer = Buffer.concat([buffer, chunk]);
      for (;;) {
        const decoded = decodeKeeperFrame(buffer);
        if (!decoded) break;
        buffer = decoded.rest;
        const waiter = pending.get(decoded.frame.requestId);
        if (!waiter) continue; // a keeper-originated frame (padded id) is nobody's reply
        pending.delete(decoded.frame.requestId);
        waiter.resolve(decoded.frame);
      }
    });
    socket.on('error', (error) => {
      if (!settled) {
        settled = true;
        clearTimeout(timer);
        reject(error);
        return;
      }
      failAll(error);
    });
    socket.on('close', () => failAll(new Error(`keeper connection to ${socketPath} closed`)));
    socket.once('connect', () => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      let sequence = 0;
      resolve({
        call: (kind, payload, deadlineMs = 15_000) => new Promise((resolveCall, rejectCall) => {
          if (socket.destroyed) {
            rejectCall(new Error(`keeper connection to ${socketPath} is closed`));
            return;
          }
          const requestId = randomUUID();
          sequence += 1;
          const watchdog = setTimeout(() => {
            pending.delete(requestId);
            rejectCall(new Error(`keeper request ${kind} timed out after ${deadlineMs}ms`));
          }, deadlineMs);
          pending.set(requestId, {
            resolve: (frame) => { clearTimeout(watchdog); resolveCall(frame); },
            reject: (error) => { clearTimeout(watchdog); rejectCall(error); },
          });
          socket.write(encodeKeeperFrame(kind, requestId, sequence, payload));
        }),
        close: () => socket.destroy(),
      });
    });
  });
}

/** HELLO_ACK.pid is the keeper's own statement of identity; it must equal the pid we spawned. */
export async function keeperHello(keeper, pid) {
  const frame = await keeper.call(KEEPER_KIND.hello, { protocolMajor: 1 });
  if (frame.kind === KEEPER_KIND.error) {
    throw new UnverifiedError('KEEPER_HANDSHAKE_FAILED', `keeper Error ${JSON.stringify(frame.payload)}`);
  }
  if (frame.kind !== KEEPER_KIND.helloAck) {
    throw new UnverifiedError('KEEPER_HANDSHAKE_FAILED', `unexpected keeper frame kind ${frame.kind}`);
  }
  if (frame.payload?.pid !== pid) {
    throw new UnverifiedError(
      'KEEPER_IDENTITY_UNVERIFIED',
      `keeper socket answered as pid ${frame.payload?.pid}, expected the keeper we started (${pid})`,
    );
  }
  return frame.payload;
}

export async function keeperOwnership(keeper) {
  const frame = await keeper.call(KEEPER_KIND.ownershipQuery, {});
  if (frame.kind === KEEPER_KIND.error) {
    throw new UnverifiedError('KEEPER_OWNERSHIP_FAILED', `keeper Error ${JSON.stringify(frame.payload)}`);
  }
  if (frame.kind !== KEEPER_KIND.ownershipList) {
    throw new UnverifiedError('KEEPER_OWNERSHIP_FAILED', `unexpected keeper frame kind ${frame.kind}`);
  }
  const sessions = Array.isArray(frame.payload?.sessions) ? frame.payload.sessions : [];
  return sessions;
}

/**
 * Decides whether a Shutdown may be sent at all. `Kind::Shutdown` retires every session the keeper
 * owns, so sending it to the wrong keeper would be destructive to somebody else's terminals. The
 * keeper wire has no bearer token to present, so the proof is structural and is checked here:
 *
 * 1. `proof` exists, i.e. HELLO completed. No proof, no request.
 * 2. The pid in that HELLO reply is the pid this run spawned. A keeper that answers as a different
 *    process is not ours, even if it is listening on our socket path.
 * 3. The socket the request travels over is inside this run's private root. That is what rules out
 *    the production keeper and any other daemon's keeper: their sockets are elsewhere.
 * 4. That socket is not inside the production runtime dir, checked a second time so a mis-built
 *    layout cannot pass merely because `root` was also mis-built.
 *
 * Anything not proven is refused. Refusal is recorded in the summary and keeps the root; it is never
 * an exception, because this runs inside teardown.
 */
export function keeperShutdownGate({ proof, layout, env = process.env } = {}) {
  if (!proof) return { allowed: false, reason: 'keeper-identity-never-verified' };
  if (!Number.isInteger(proof.pid) || proof.pid !== proof.spawnedPid) {
    return { allowed: false, reason: 'keeper-hello-pid-does-not-match-the-pid-this-run-spawned' };
  }
  if (!proof.socketPath || !layout?.root || !isInside(proof.socketPath, layout.root)) {
    return { allowed: false, reason: 'keeper-socket-is-outside-the-run-root' };
  }
  const production = productionRuntimeDir(env);
  if (production && (proof.socketPath === production || isInside(proof.socketPath, production))) {
    return { allowed: false, reason: 'keeper-socket-is-inside-the-production-runtime' };
  }
  return { allowed: true };
}

/**
 * Asks the keeper to retire everything it owns, but only through `keeperShutdownGate`: the only
 * per-session shutdown seam that exists (`crates/ferryx-ptykeeper/src/server.rs`,
 * `Kind::Shutdown = 0x00f1` refuses later spawns and retires owned sessions). It does NOT replace
 * `stopRecorded` for the two children this run spawned - those are stopped by recorded identity - and
 * it never signals a pane pid: the 71 panes are keeper-owned, so the keeper is what releases them.
 */
export async function requestKeeperShutdown(keeperConnection, { proof, layout, env } = {}) {
  const gate = keeperShutdownGate({ proof, layout, env });
  if (!gate.allowed) return { requested: false, refused: true, reason: gate.reason };
  if (!keeperConnection) return { requested: false, reason: 'no-keeper-connection' };
  try {
    const frame = await keeperConnection.call(KEEPER_KIND.shutdown, {});
    if (frame?.kind === KEEPER_KIND.shutdown) return { requested: true, acknowledged: true };
    if (frame?.kind === KEEPER_KIND.error) {
      return { requested: true, acknowledged: false, reason: JSON.stringify(frame.payload ?? {}) };
    }
    return { requested: true, acknowledged: false, reason: `unexpected frame kind ${frame?.kind}` };
  } catch (error) {
    return { requested: true, acknowledged: false, reason: String(error?.message ?? error) };
  }
}

// ---------------------------------------------------------------------------------------------
// clocks and identity-gated teardown
// ---------------------------------------------------------------------------------------------

export function sleep(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

/**
 * Sleeps toward an absolute deadline in short steps, so a process that dies mid-run is noticed
 * within `stepMs` instead of after the whole interval. `onTick` may throw (e.g. ProcessGoneError).
 */
export async function sleepUntil(deadline, stepMs = 250, onTick = null) {
  while (Date.now() < deadline) {
    const remaining = deadline - Date.now();
    await sleep(Math.min(stepMs, remaining));
    if (onTick) onTick();
  }
}

/**
 * Signals `pid` only while it is still exactly the recorded process. Never a name match, and never
 * on a bare pid: a falsy `recorded` means the spawn-time identity was never captured, which is a
 * refusal rather than a licence to signal whatever now holds that pid.
 *
 * `identity` is an identity *reader* (`(pid) => identity | null`), the same seam
 * `survivedTeardown` takes, so both teardown predicates are injectable one way and a test cannot
 * accidentally hand a reader where a `spawnSync` result was expected. Production default is
 * `processIdentity`, which is the `ps` read; `stopRecorded` binds its own `run` into that reader.
 */
export function signalRecorded(recorded, signal, identity = processIdentity, kill = process.kill.bind(process)) {
  if (!recorded) return false;
  const current = identity(recorded.pid);
  if (!identityMatches(recorded, current)) return false;
  try {
    kill(recorded.pid, signal);
    return true;
  } catch {
    return false;
  }
}

/**
 * Graceful stop of recorded processes: SIGTERM, a bounded wait for the recorded identities to go,
 * then SIGKILL on whatever still matches. Nothing else is ever signalled, and nothing is signalled
 * twice: the SIGKILL pass re-checks identity, so a pid reused during the wait is left alone.
 *
 * Every side effect is injectable, because the escalation is the part of this file that must not be
 * taken on faith: `waitMs` bounds the wait, `now` and `sleep` make that bound testable without
 * spending five real seconds, and `run`/`kill` keep `ps` and the signal out of the test.
 */
export async function stopRecorded(
  recorded,
  { waitMs = 5_000, run = spawnSync, kill = process.kill.bind(process), sleep: nap = sleep, now = Date.now } = {},
) {
  const identityOf = (pid) => processIdentity(pid, run);
  const signalled = (recorded ?? []).filter((entry) => signalRecorded(entry, 'SIGTERM', identityOf, kill));
  if (signalled.length === 0) return { signalled: [], escalated: [] };
  const deadline = now() + waitMs;
  while (now() < deadline) {
    if (signalled.every((entry) => !identityMatches(entry, processIdentity(entry.pid, run)))) {
      return { signalled, escalated: [] };
    }
    await nap(100);
  }
  const escalated = signalled.filter((entry) => signalRecorded(entry, 'SIGKILL', identityOf, kill));
  return { signalled, escalated };
}

/**
 * The command this tick types into one pane: a line that makes the *child* print `bytes` bytes.
 *
 * Why not send the bytes themselves: run14d typed 12 KiB per pane per tick straight at the tty and
 * the line discipline made the harness pay for it twice - a canonical line is capped at MAX_CANON
 * (1024 B on macOS) and the tty echoes every byte back - so tick cost went from ~15 s to 139-366 s,
 * every 30 s sample was missed and the run could not be verified. Here the harness types ~38 B and
 * the child produces the volume, which is exactly what the OUTPUT ring, the keeper's replay log and
 * the checkpoint hold, so the footprint being measured is the product's.
 *
 * `tr` maps NUL to `x` and emits no newline, so ONLCR cannot turn one byte into two and the produced
 * count is exactly the number asked for; `head -c` is both BSD and GNU. Windows panes run PowerShell
 * (terminal/shell.rs and the remote helper both default to pwsh/powershell), where the same volume
 * comes from `[Console]::Out.Write`. Returns null for a zero budget, where the caller writes nothing.
 * The harness never trusts this to have worked: perf-gate counts the bytes a subscriber receives.
 */
export function outputCommand(bytes, platform = process.platform) {
  if (!(bytes > 0)) return null;
  const count = Math.floor(Number(bytes));
  if (platform === 'win32') return `[Console]::Out.Write('x' * ${count})`;
  return `head -c ${count} /dev/zero | tr '\\000' x`;
}

/**
 * A pane's cursor position query (DSR 6, `ESC [ 6 n`) and the report a terminal answers it with.
 * On Windows portable-pty starts `conhost --headless --inheritcursor`, which sends the query once
 * and prints nothing more until it is answered - a GUI pane's terminal answers, a harness that only
 * counts bytes never did. maho-win probe (base 229fbc47a, pwsh.exe panes from both the daemon and the
 * remote helper): the only bytes a pane produced in 19 s and three typed commands were `ESC[6n`.
 */
export const CURSOR_POSITION_QUERY = '\x1b[6n';
export const CURSOR_POSITION_REPORT = '\x1b[1;1R';

/**
 * Counts cursor position queries in one pane's output stream, chunk by chunk; a query split across
 * two chunks is counted once, when it completes.
 */
export function cursorQueryScanner() {
  let tail = '';
  return (bytes) => {
    const text = tail + Buffer.from(bytes).toString('latin1');
    let count = 0;
    for (let at = text.indexOf(CURSOR_POSITION_QUERY); at !== -1; at = text.indexOf(CURSOR_POSITION_QUERY, at + CURSOR_POSITION_QUERY.length)) count += 1;
    tail = text.slice(-(CURSOR_POSITION_QUERY.length - 1));
    return count;
  };
}

/**
 * Brings every daemon pane to its first prompt before a window that keeps no subscriber on it (idle,
 * the soak). Each session is attached once on its own connection; every cursor position query in its
 * output is answered through `data`, and the connection is dropped once the pane has printed anything
 * besides queries. Without it a Windows ConPTY pane stays blocked on its query for the whole window,
 * and the run measures a shell that never started. Where no shell asks, this only waits for the
 * prompt. Resolves the number of queries answered; a pane that prints nothing else within
 * `timeoutMs` is PANE_SILENT.
 */
export async function settlePanes({ endpoint, pid, data, sessionIds, timeoutMs = 30_000 }) {
  const report = Buffer.from(CURSOR_POSITION_REPORT, 'utf8').toString('base64');
  const settleOne = async (sessionId) => {
    const scan = cursorQueryScanner();
    let bytes = 0;
    let queries = 0;
    let failure = null;
    let answered = Promise.resolve();
    let markPrinted;
    const printed = new Promise((resolve) => { markPrinted = resolve; });
    const take = (chunk) => {
      bytes += chunk.length;
      const found = scan(chunk);
      queries += found;
      for (let query = 0; query < found; query += 1) {
        answered = answered
          .then(() => data.call({ type: 'write', sessionId, data: report }))
          .then((reply) => { if (reply?.type !== 'writeOk') failure ??= `write ${JSON.stringify(reply).slice(0, 200)}`; })
          .catch((error) => { failure ??= String(error?.message ?? error); });
      }
      if (bytes > queries * CURSOR_POSITION_QUERY.length) markPrinted();
    };
    const subscriber = await connectJsonLines(endpoint, 15_000, 30_000, (frame) => {
      if (frame.type === 'output' && (frame.sessionId === undefined || frame.sessionId === sessionId)) {
        take(Buffer.from(frame.data ?? '', 'base64'));
      }
    });
    let timer = null;
    try {
      await handshakeWith(subscriber, pid);
      const attached = await subscriber.call({ type: 'attach', sessionId, afterSequence: 0 });
      if (attached?.type !== 'attachOk') {
        throw new UnverifiedError('PANE_SETTLE_FAILED', `attach ${sessionId}: ${JSON.stringify(attached).slice(0, 300)}`);
      }
      // A query or prompt the pane printed before this attach is in the replayed history.
      take(Buffer.from(attached.history ?? '', 'base64'));
      const settled = await Promise.race([
        printed.then(() => true),
        new Promise((resolve) => { timer = setTimeout(() => resolve(false), timeoutMs); }),
      ]);
      await answered;
      if (failure) throw new UnverifiedError('PANE_SETTLE_FAILED', `answering ${sessionId}'s cursor query: ${failure}`);
      if (!settled) {
        throw new UnverifiedError(
          'PANE_SILENT',
          `session ${sessionId} printed ${bytes} B (${queries} cursor queries) and nothing else within ${timeoutMs} ms`,
        );
      }
      return queries;
    } finally {
      clearTimeout(timer);
      subscriber.close();
    }
  };
  const answers = await Promise.all(sessionIds.map(settleOne));
  return answers.reduce((sum, count) => sum + count, 0);
}

// ---------------------------------------------------------------------------------------------
// daemon startup and workload helpers shared by the harnesses
// ---------------------------------------------------------------------------------------------

/** True once the daemon's data and control endpoints are on disk (see daemonEndpoint). */
function daemonEndpointsPublished(layout, platform) {
  if (platform !== 'win32') return existsSync(layout.daemonSocket);
  return daemonEndpoint(layout, 'data', platform) !== null && daemonEndpoint(layout, 'control', platform) !== null;
}

/**
 * Waits for the daemon this run spawned to announce readiness, then proves both of its sockets are
 * that process: control-v1 Hello and the data handshake must each answer with `pid`. `readStdout`
 * returns the daemon's stdout seen so far and `isGone` reports whether it exited. On failure every
 * connection opened here is closed before the error propagates, so the caller owns nothing partial.
 * Throws ProcessGoneError (the daemon exited) or UnverifiedError (not ready / not ours).
 */
export async function connectDaemon({ layout, pid, readStdout, isGone, readyTimeoutMs = 30_000, platform = process.platform }) {
  let control = null;
  let data = null;
  try {
    const readyDeadline = Date.now() + readyTimeoutMs;
    while (Date.now() < readyDeadline) {
      if (isGone()) throw new ProcessGoneError('the daemon exited before announcing readiness');
      if (readStdout().includes(DAEMON_READY_MARKER) && daemonEndpointsPublished(layout, platform)) break;
      await sleep(100);
    }
    if (!readStdout().includes(DAEMON_READY_MARKER)) {
      throw new UnverifiedError(
        'DAEMON_NOT_READY',
        `no ${DAEMON_READY_MARKER} on stdout within ${Math.round(readyTimeoutMs / 1000)} s (tail: ${readStdout().slice(-800).trim()})`,
      );
    }
    if (!daemonEndpointsPublished(layout, platform)) {
      throw new UnverifiedError('DAEMON_NOT_READY', `the daemon announced readiness but did not publish its data and control endpoints in ${path.dirname(layout.daemonSocket)}`);
    }
    control = await connectJsonLines(daemonEndpoint(layout, 'control', platform));
    await controlHello(control, pid);
    data = await connectJsonLines(daemonEndpoint(layout, 'data', platform));
    const handshake = await handshakeWith(data, pid);
    return { control, data, handshake };
  } catch (error) {
    if (control) control.close();
    if (data) data.close();
    throw error;
  }
}

export async function registerWorkspace(data, workspaceId, repoRoot) {
  const reply = await data.call({ type: 'registerWorkspace', workspaceId, repoRoot });
  if (reply?.type !== 'registerWorkspaceOk') {
    throw new UnverifiedError('DAEMON_WORKLOAD_FAILED', `registerWorkspace: ${JSON.stringify(reply)}`);
  }
  return reply;
}

/**
 * One local PTY session through the daemon data socket; resolves to its backend session id and,
 * given an `incarnations` map, records the session's incarnation there.
 */
export async function spawnSession(data, { clientRequestId, workspaceId, cwd, cols = 120, rows = 40, label = '', incarnations = null }) {
  const reply = await data.call({ type: 'spawn', clientRequestId, workspaceId, cwd, cols, rows });
  if (reply?.type !== 'spawnOk') {
    throw new UnverifiedError('DAEMON_WORKLOAD_FAILED', `spawn ${label}: ${JSON.stringify(reply)}`);
  }
  incarnations?.set(reply.sessionId, reply.session?.incarnation ?? null);
  return reply.sessionId;
}

/**
 * Types `outputCommand(bytes)` plus CR into one session, so the child (not the tty) produces the
 * volume. Resolves true on writeOk and false on any other reply; a zero budget writes nothing and
 * resolves null.
 */
export async function writeOutputCommand(data, sessionId, bytes) {
  const command = outputCommand(bytes);
  if (command === null) return null;
  const encoded = Buffer.from(`${command}\r`, 'utf8').toString('base64');
  const reply = await data.call({ type: 'write', sessionId, data: encoded });
  return reply?.type === 'writeOk';
}
