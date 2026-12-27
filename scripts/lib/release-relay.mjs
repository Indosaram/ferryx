// Relay transport for the linux release host: reaches a host paired with the local Ferryx
// daemon (no SSH) over the daemon's Unix socket, the way scripts/build-remote.sh does.
//
// Only the paired-host file and terminal operations are used, because older host daemons do
// not advertise execV1: a script is uploaded into a private run directory with fileWrite, started
// in a terminal session with agentControl send, and its exit status, stdout and stderr are read
// back with fileRead once the wrapper publishes the exit file. This path stays even for hosts that
// do advertise execV1: it owns the run's process group, so a timeout or an interrupted release ends
// the script and every compiler it started, which execV1 on hosts already deployed does not
// guarantee.
import { createHash, randomUUID } from "node:crypto";
import { createReadStream } from "node:fs";
import { open, rename, rm, stat } from "node:fs/promises";
import net from "node:net";
import { basename, dirname, join } from "node:path";

import {
  ProcessExecutionError,
  ProcessTimeoutError,
  quoteSh,
  redactProcessOutput,
  settleProcess,
} from "./release-hosts.mjs";

// Per-request ceilings of the paired-host file protocol
// (crates/ferryx-daemon-client/src/remote/machine_protocol.rs:
// FILE_WRITE_CHUNK_MAX_BYTES keeps a base64 write under the relay's 64 KiB body cap,
// FILE_READ_CHUNK_MAX_BYTES bounds one read page). The host refuses anything larger.
export const FILE_WRITE_CHUNK_BYTES = 32 * 1024;
export const FILE_READ_CHUNK_BYTES = 256 * 1024;
// One daemon connection serves its requests one at a time, so transfers run this many
// connections side by side. Throughput rises with it up to about 32 on bb0cbcf0d1d3
// (20 MiB upload: 8 -> 0.8 MiB/s, 16 -> 1.3, 32 -> 1.7), but the host admits only 8 file
// mutations at once: v2026.1214.2 saw 32-way uploads refused with CAPACITY_EXCEEDED even
// after retries, while 6-way uploads with 30 attempts went through.
export const DEFAULT_TRANSFER_PARALLELISM = 6;
// The revision the local daemon's handshake must name: DAEMON_PROTOCOL_VERSION in
// crates/ferryx-daemon-client/src/daemon/protocol.rs. Change both together.
const DAEMON_PROTOCOL_VERSION = 6;
const DEFAULT_POLL_INTERVAL_MS = 1000;
const LOST_AFTER_FAILURES = 10;
const BOOTSTRAP_TIMEOUT_MS = 30000;
const CLEANUP_POLLS = 30;
// How long a run's cleanup (run directory, session, project registration) may take in all,
// retries included. Only unregisterProject's PROJECT_BUSY (the closed session takes a moment to
// go away) and STALE_REVISION (another registration moved the revision) are retried for it.
const DEFAULT_CLEANUP_TIMEOUT_MS = 30000;
const UNREGISTER_RETRYABLE_CODES = new Set(["PROJECT_BUSY", "STALE_REVISION"]);
const SAFE_REMOTE_DIR = /^\/[A-Za-z0-9._/-]*$/;
// The host refuses a request it has no slot or rate budget for before doing any work, so
// those refusals are retried; every other refusal is final.
const RETRYABLE_CODES = new Set(["CAPACITY_EXCEEDED", "RATE_LIMITED"]);
export const MAX_ATTEMPTS = 30;
const DEFAULT_RETRY_DELAY_MS = 250;
// A transfer's deadline grows with its size: `timeoutMs`, or the time this rate needs,
// whichever is longer (measured on bb0cbcf0d1d3: ~1-1.7 MiB/s up, ~3 MiB/s down).
export const MIN_TRANSFER_BYTES_PER_SECOND = 512 * 1024;

export class RelayOperationError extends Error {
  constructor(message, code) {
    super(message);
    this.name = "RelayOperationError";
    this.code = code;
  }
}

export function defaultDaemonSocket(env = process.env) {
  const runtimeDir = env.FERRYX_RUNTIME_DIR || `/tmp/ferryx-${process.getuid()}`;
  return join(runtimeDir, "daemon.sock");
}

const delay = (ms) => new Promise((resolveDelay) => setTimeout(resolveDelay, ms));

class DaemonConnection {
  constructor(socket) {
    this.socket = socket;
    this.buffer = "";
    this.waiters = [];
    this.failure = null;
    socket.setEncoding("utf8");
    socket.on("data", (chunk) => {
      this.buffer += chunk;
      let newline;
      while ((newline = this.buffer.indexOf("\n")) >= 0) {
        const line = this.buffer.slice(0, newline);
        this.buffer = this.buffer.slice(newline + 1);
        const waiter = this.waiters.shift();
        if (!waiter) continue;
        try {
          waiter.resolve(JSON.parse(line));
        } catch (error) {
          waiter.reject(new Error(`Ferryx daemon sent invalid JSON: ${error.message}`));
        }
      }
    });
    const fail = (error) => {
      this.failure ??= error;
      for (const waiter of this.waiters.splice(0)) waiter.reject(this.failure);
    };
    socket.on("error", fail);
    socket.on("close", () => fail(new Error("Ferryx daemon closed the connection")));
  }

  static open(socketPath) {
    return new Promise((resolveOpen, rejectOpen) => {
      const socket = net.createConnection(socketPath);
      socket.once("error", rejectOpen);
      socket.once("connect", () => {
        socket.removeListener("error", rejectOpen);
        resolveOpen(new DaemonConnection(socket));
      });
    });
  }

  request(message) {
    if (this.failure) return Promise.reject(this.failure);
    return new Promise((resolveRequest, rejectRequest) => {
      this.waiters.push({ resolve: resolveRequest, reject: rejectRequest });
      this.socket.write(`${JSON.stringify(message)}\n`);
    });
  }

  close() {
    this.socket.destroy();
  }
}

async function connect(socketPath) {
  let connection;
  try {
    connection = await DaemonConnection.open(socketPath);
  } catch (error) {
    throw new Error(`Cannot reach the local Ferryx daemon at ${socketPath}: ${error.message}`);
  }
  const hello = await connection.request({ type: "handshake", version: DAEMON_PROTOCOL_VERSION, token: null });
  if (hello?.type !== "handshakeOk") {
    connection.close();
    throw new Error(`The local Ferryx daemon refused the handshake (${hello?.type ?? "no reply"})`);
  }
  return connection;
}

async function resolvePairedHost(connection, name) {
  const reply = await connection.request({ type: "pairedHostList" });
  if (reply?.type !== "pairedHostListOk") {
    throw new Error(`The local Ferryx daemon could not list paired hosts (${reply?.type ?? "no reply"})`);
  }
  const matches = (reply.hosts ?? []).filter((host) =>
    [host.hostId, host.displayLabel, host.machineId].includes(name),
  );
  if (matches.length === 0) {
    throw new Error(`Relay host '${name}' is not paired with the local Ferryx daemon`);
  }
  if (matches.length > 1) {
    throw new Error(`Relay host '${name}' matches ${matches.length} paired hosts; use its machineId`);
  }
  const [host] = matches;
  if (host.authStatus !== "paired") {
    throw new Error(`Relay host '${name}' is not paired (authStatus ${host.authStatus})`);
  }
  if (!host.online) {
    throw new Error(`Relay host '${name}' is offline`);
  }
  return host;
}

class RelayChannel {
  constructor(connection, host, name, retryDelayMs) {
    this.connection = connection;
    this.host = host;
    this.name = name;
    this.retryDelayMs = retryDelayMs;
  }

  /** Sends one operation; `deadline` (epoch ms) ends the retries of a refused request. */
  async op(operation, { deadline = Infinity } = {}) {
    for (let attempt = 1; ; attempt++) {
      const reply = await this.connection.request({
        type: "pairedHostOperation",
        request: { hostId: this.host.hostId, generation: this.host.generation, operation },
      });
      if (reply?.type === "pairedHostOperationOk") return reply.response.result.data;
      const error = reply?.error ?? {};
      const code = error.machineError?.code ?? error.code ?? reply?.type ?? "NO_REPLY";
      const wait = this.retryDelayMs * attempt;
      if (RETRYABLE_CODES.has(code) && attempt < MAX_ATTEMPTS && Date.now() + wait < deadline) {
        await delay(wait);
        continue;
      }
      const detail = error.machineError?.message ?? error.message;
      throw new RelayOperationError(
        `Relay host '${this.name}' refused ${operation.kind}: ${code}${detail ? ` (${detail})` : ""}`,
        code,
      );
    }
  }
}

/** Opens `count` daemon connections to the paired host `name`; fails closed if it is not usable. */
async function openChannels(name, count, socketPath, retryDelayMs = DEFAULT_RETRY_DELAY_MS) {
  const first = await connect(socketPath);
  const connections = [first];
  try {
    const host = await resolvePairedHost(first, name);
    for (const connection of await Promise.all(
      Array.from({ length: count - 1 }, () => connect(socketPath)),
    )) {
      connections.push(connection);
    }
    return connections.map((connection) => new RelayChannel(connection, host, name, retryDelayMs));
  } catch (error) {
    for (const connection of connections) connection.close();
    throw error;
  }
}

/**
 * `path` as the host would canonicalize it, for comparison only: a macOS daemon reports the real
 * path of `/tmp`, `/var` and `/etc`, which live under `/private`, so `/private/tmp` is `/tmp`.
 */
function canonicalHostPath(path) {
  if (typeof path !== "string") return path;
  const trimmed = path.length > 1 ? path.replace(/\/+$/, "") : path;
  return trimmed.replace(/^\/private(?=\/(?:tmp|var|etc)(?:\/|$))/, "");
}

function closeChannels(channels) {
  for (const channel of channels) channel.connection.close();
}

/**
 * Runs `body` with a terminal session in the host's `/tmp` project, registering that project only
 * when the host has none and unregistering only what it registered. The session is always closed.
 *
 * `body(send, deferCleanup)` types commands into the shell; `deferCleanup(step)` runs `step` first
 * among the cleanups, while the shell is still open.
 *
 * Cleanup never decides the run's outcome: a host can refuse closeSession with
 * OPERATION_OUTCOME_UNKNOWN after a run that finished (maho-mac, v2026.1214.3), so the shell is
 * then told to exit, unregisterProject is retried while the project is still busy, all of it
 * within `cleanupTimeoutMs`, and whatever cleanup still fails is reported on stderr as a warning
 * instead of discarding the result.
 */
async function withShell(channel, body, { pollIntervalMs, cleanupTimeoutMs }) {
  const { projects = [] } = await channel.op({ kind: "projects" });
  let project = projects.find((entry) => canonicalHostPath(entry.repoRoot) === "/tmp");
  let registered = false;
  if (!project) {
    project = await channel.op({ kind: "registerProject", request: { requestId: randomUUID(), repoPath: "/tmp" } });
    registered = true;
  }
  const cleanups = [];
  if (registered) {
    cleanups.push(async (deadline) => {
      for (;;) {
        try {
          const latest = await channel.op({ kind: "projects" }, { deadline });
          await channel.op(
            {
              kind: "unregisterProject",
              workspaceId: project.remoteWorkspaceId,
              request: { requestId: randomUUID(), expectedRevision: latest.revision },
            },
            { deadline },
          );
          return;
        } catch (error) {
          if (!UNREGISTER_RETRYABLE_CODES.has(error.code) || Date.now() + pollIntervalMs >= deadline) throw error;
          await delay(pollIntervalMs);
        }
      }
    });
  }

  let cleanupPromise = null;
  const runCleanups = () => {
    if (!cleanupPromise) {
      cleanupPromise = (async () => {
        const errors = [];
        const deadline = Date.now() + cleanupTimeoutMs;
        for (const cleanup of cleanups) {
          try {
            await cleanup(deadline);
          } catch (error) {
            errors.push(error.message);
          }
        }
        return errors;
      })();
    }
    return cleanupPromise;
  };

  const signalCodes = { SIGHUP: 129, SIGINT: 130, SIGTERM: 143 };
  let signalHandled = false;
  const onSignal = (sig) => {
    if (signalHandled) return;
    signalHandled = true;
    runCleanups().finally(() => {
      process.exit(signalCodes[sig] || 1);
    });
  };
  for (const sig of Object.keys(signalCodes)) process.on(sig, onSignal);

  let failure = null;
  let outcome;
  try {
    const session = await channel.op({
      kind: "createSession",
      request: {
        requestId: randomUUID(),
        workspaceId: project.remoteWorkspaceId,
        worktree: null,
        cols: 120,
        rows: 40,
        inheritFromSessionId: null,
        cwdRelative: null,
        startup: { kind: "shell" },
      },
    });
    const { sessionId, daemonEpoch } = session.target;
    cleanups.unshift(async (deadline) => {
      try {
        await channel.op(
          { kind: "closeSession", sessionId, request: { requestId: randomUUID(), daemonEpoch } },
          { deadline },
        );
      } catch (error) {
        // Only a host that may not know whether it closed the session is answered by typing
        // `exit`, which ends the shell from inside; any other refusal is final.
        if (error.code !== "OPERATION_OUTCOME_UNKNOWN") throw error;
        console.error(`Relay closeSession on '${channel.name}' failed (${error.message}); sending exit to the shell`);
        await channel.op(
          { kind: "agentControl", op: { op: "send", sessionId, text: " exit", requestId: randomUUID() } },
          { deadline },
        );
      }
    });
    // Let the shell finish starting before typing into it, as build-remote.sh does. A host that
    // cannot wait still queues the input, and the run directory handshake below catches a loss.
    await channel
      .op({ kind: "agentControl", op: { op: "wait", sessionId, until: "idle", after: 0, timeoutMs: 5000 } })
      .catch(() => {});
    // A leading space keeps the line out of an interactive shell's history, and `sh -c` keeps
    // the command independent of the account's login shell.
    const send = (command, options) =>
      channel.op(
        {
          kind: "agentControl",
          op: { op: "send", sessionId, text: ` sh -c ${quoteSh(command)}`, requestId: randomUUID() },
        },
        options,
      );
    outcome = await body(send, (step) => cleanups.unshift(step));
  } catch (error) {
    failure = error;
  }

  const cleanupErrors = await runCleanups();
  for (const sig of Object.keys(signalCodes)) process.off(sig, onSignal);
  if (failure) {
    if (cleanupErrors.length > 0) failure.message += `\nRelay cleanup also failed: ${cleanupErrors.join("; ")}`;
    throw failure;
  }
  if (cleanupErrors.length > 0) {
    console.error(`Warning: relay cleanup on '${channel.name}' failed; the run's result is kept: ${cleanupErrors.join("; ")}`);
  }
  return outcome;
}

/**
 * Polls `path` until it exists (`want: "present"`, resolving its first bytes) or is gone
 * (`want: "absent"`, resolving null). Resolves undefined at `deadline`. Ten consecutive
 * failures other than NOT_FOUND mean the host is lost.
 */
async function pollFile(channel, path, { want, deadline, pollIntervalMs }) {
  let failures = 0;
  for (;;) {
    try {
      const page = await channel.op(
        {
          kind: "fileRead",
          request: { requestId: randomUUID(), path, offset: 0, length: 64, copy: true },
        },
        { deadline },
      );
      if (want === "present") return Buffer.from(page.data, "base64");
      failures = 0;
    } catch (error) {
      if (error.code === "NOT_FOUND") {
        if (want === "absent") return null;
        failures = 0;
      } else if (++failures >= LOST_AFTER_FAILURES) {
        throw new Error(`Lost relay host '${channel.name}' while waiting for ${path}: ${error.message}`);
      }
    }
    if (Date.now() >= deadline) return undefined;
    await delay(pollIntervalMs);
  }
}

/**
 * Writes `size` bytes produced by `readChunk(offset, length)` to `remotePath` on the host.
 * `uploadId` names the host's staging files next to `remotePath`.
 */
async function writeRemote(channels, remotePath, size, uploadId, readChunk) {
  const offsets = [];
  for (let offset = 0; offset < size; offset += FILE_WRITE_CHUNK_BYTES) offsets.push(offset);
  if (offsets.length === 0) offsets.push(0);
  const put = async (channel, offset) => {
    const data = await readChunk(offset, Math.min(FILE_WRITE_CHUNK_BYTES, size - offset));
    return channel.op({
      kind: "fileWrite",
      request: {
        requestId: randomUUID(),
        path: remotePath,
        uploadId,
        offset,
        totalBytes: size,
        data: data.toString("base64"),
      },
    });
  };
  // The first chunk starts the staging file and the last one publishes it, so only the
  // chunks in between may run concurrently.
  let result = await put(channels[0], offsets[0]);
  if (offsets.length > 1) {
    const middle = offsets.slice(1, -1);
    let next = 0;
    let failed = false;
    await Promise.all(
      channels.map(async (channel) => {
        while (!failed && next < middle.length) {
          const offset = middle[next++];
          try {
            await put(channel, offset);
          } catch (error) {
            failed = true;
            throw error;
          }
        }
      }),
    );
    result = await put(channels[0], offsets.at(-1));
  }
  if (!result?.complete) {
    throw new Error(`Relay host '${channels[0].name}' did not publish ${remotePath}`);
  }
}

/** Reads all of `remotePath` into `sink(offset, bytes)`; refuses a file that changes meanwhile. */
async function readRemote(channels, remotePath, sink) {
  const fetch = async (channel, offset) => {
    const page = await channel.op({
      kind: "fileRead",
      request: { requestId: randomUUID(), path: remotePath, offset, length: FILE_READ_CHUNK_BYTES, copy: true },
    });
    return { page, bytes: Buffer.from(page.data, "base64") };
  };
  const { page: first, bytes: firstBytes } = await fetch(channels[0], 0);
  const total = first.totalBytes;
  const expectLength = (offset) => Math.min(FILE_READ_CHUNK_BYTES, total - offset);
  if (firstBytes.length !== expectLength(0)) {
    throw new Error(`Relay read of ${remotePath} returned ${firstBytes.length} bytes at offset 0`);
  }
  await sink(0, firstBytes);
  const offsets = [];
  for (let offset = FILE_READ_CHUNK_BYTES; offset < total; offset += FILE_READ_CHUNK_BYTES) offsets.push(offset);
  let next = 0;
  let failed = false;
  await Promise.all(
    channels.map(async (channel) => {
      while (!failed && next < offsets.length) {
        const offset = offsets[next++];
        try {
          const { page, bytes } = await fetch(channel, offset);
          if (page.totalBytes !== total || (first.version && page.version !== first.version)) {
            throw new Error(`Remote file ${remotePath} changed during the relay copy`);
          }
          if (page.offset !== offset || bytes.length !== expectLength(offset)) {
            throw new Error(`Relay read of ${remotePath} returned ${bytes.length} bytes at offset ${page.offset}, expected ${offset}`);
          }
          await sink(offset, bytes);
        } catch (error) {
          failed = true;
          throw error;
        }
      }
    }),
  );
  return total;
}

async function readRemoteText(channel, remotePath) {
  const parts = [];
  await readRemote([channel], remotePath, (offset, bytes) => {
    parts.push(bytes);
  });
  return Buffer.concat(parts).toString("utf8");
}

function wrapperScript(dir) {
  // `cd "$HOME"` matches `ssh host bash -s`, which starts in the account's home.
  return [
    "#!/bin/sh",
    `D=${dir}`,
    'echo $$ > "$D/pid"',
    'cd "$HOME" || exit 1',
    'bash "$D/script.sh" </dev/null >"$D/stdout" 2>"$D/stderr"',
    "s=$?",
    'echo "$s" > "$D/exit.partial" && mv "$D/exit.partial" "$D/exit"',
    "",
  ].join("\n");
}

/**
 * Runs a POSIX script on the paired host `host.ssh` with the runProcess contract: resolves
 * `{ stdout, stderr, exitCode: 0 }`, rejects with ProcessExecutionError carrying the remote exit
 * code, or with ProcessTimeoutError after `timeoutMs` (the remote process group is sent SIGTERM).
 * The script travels in a 0700 run directory under `runDirBase` that is removed afterwards.
 */
export async function runRelayScript(host, script, options = {}) {
  const {
    timeoutMs = 60000,
    logFile,
    socketPath = defaultDaemonSocket(),
    pollIntervalMs = DEFAULT_POLL_INTERVAL_MS,
    runDirBase = "/tmp",
    cleanupTimeoutMs = DEFAULT_CLEANUP_TIMEOUT_MS,
    retryDelayMs,
  } = options;
  const name = host.ssh;
  const command = `relay ${name} bash`;
  if (!SAFE_REMOTE_DIR.test(runDirBase)) {
    throw new Error(`Relay run directory base must be a plain absolute path: '${runDirBase}'`);
  }
  const dir = `${runDirBase.replace(/\/+$/, "")}/ferryx-relay-${randomUUID()}`;
  const redact = (text) => redactProcessOutput(text, process.env);
  const started = Date.now();

  let channels;
  try {
    channels = await openChannels(name, 1, socketPath, retryDelayMs);
  } catch (error) {
    throw new ProcessExecutionError(`Relay transport to '${name}' failed: ${redact(error.message)}`, { command });
  }
  const [channel] = channels;
  let run;
  try {
    run = await withShell(channel, async (send, deferCleanup) => {
      await send(`umask 077 && mkdir -m 700 ${dir} && : > ${dir}/ready`);
      const ready = await pollFile(channel, `${dir}/ready`, {
        want: "present",
        deadline: Date.now() + BOOTSTRAP_TIMEOUT_MS,
        pollIntervalMs,
      });
      if (ready === undefined) {
        throw new Error(`Relay host '${name}' did not create its run directory within ${BOOTSTRAP_TIMEOUT_MS}ms`);
      }
      // A cleanup step, so a run directory the host keeps is a warning that leaves the result alone.
      deferCleanup(async (cleanupDeadline) => {
        await send(`rm -rf ${dir}`, { deadline: cleanupDeadline });
        const gone = await pollFile(channel, `${dir}/ready`, {
          want: "absent",
          deadline: Math.min(cleanupDeadline, Date.now() + CLEANUP_POLLS * Math.max(pollIntervalMs, 100)),
          pollIntervalMs,
        });
        if (gone === undefined) throw new Error(`Relay host '${name}' kept its run directory ${dir}`);
      });
      for (const [file, text] of [["script.sh", script], ["run.sh", wrapperScript(dir)]]) {
        const bytes = Buffer.from(text, "utf8");
        await writeRemote([channel], `${dir}/${file}`, bytes.length, randomUUID(), async (offset, length) =>
          bytes.subarray(offset, offset + length),
        );
      }
      // The run gets its own process group, so a timeout can end the script and every compiler it
      // started. A background job of the non-interactive `sh -c` stays in sh's group, and macOS has
      // no setsid(1), so perl (shipped with macOS) makes the group there. The wrapper writes the
      // group's pid first thing, so stopping waits a few seconds for it.
      const stopRun = (options) =>
        send(
          `i=0; while [ ! -s ${dir}/pid ] && [ $i -lt 5 ]; do sleep 1; i=$((i + 1)); done; ` +
            `p=$(cat ${dir}/pid) && { kill -s TERM -- "-$p" 2>/dev/null || kill -s TERM "$p"; }`,
          options,
        );
      // A run cut short (a signal, a lost host) is stopped before the cleanup removes its
      // directory; otherwise it would go on compiling with nobody left to read it.
      let runEnded = false;
      deferCleanup(async (cleanupDeadline) => {
        if (!runEnded) await stopRun({ deadline: cleanupDeadline });
      });
      await send(
        `if command -v setsid >/dev/null 2>&1; then setsid bash ${dir}/run.sh; else perl -e 'setpgrp(0, 0); exec @ARGV or exit 127' nohup bash ${dir}/run.sh; fi </dev/null >/dev/null 2>&1 &`,
      );
      const deadline = typeof timeoutMs === "number" && timeoutMs > 0 ? started + timeoutMs : Infinity;
      const exitBytes = await pollFile(channel, `${dir}/exit`, { want: "present", deadline, pollIntervalMs });
      const timedOut = exitBytes === undefined;
      if (timedOut) await stopRun();
      runEnded = true;
      const exitCode = timedOut ? null : Number.parseInt(exitBytes.toString("utf8").trim(), 10);
      if (!timedOut && !Number.isInteger(exitCode)) {
        throw new Error(`Relay host '${name}' wrote an unreadable exit status`);
      }
      const readOutput = async (file) => {
        try {
          return await readRemoteText(channel, `${dir}/${file}`);
        } catch (error) {
          if (timedOut && error.code === "NOT_FOUND") return "";
          throw error;
        }
      };
      return { exitCode, timedOut, stdout: await readOutput("stdout"), stderr: await readOutput("stderr") };
    }, { pollIntervalMs, cleanupTimeoutMs });
  } catch (error) {
    throw new ProcessExecutionError(`Relay transport to '${name}' failed: ${redact(error.message)}`, { command });
  } finally {
    closeChannels(channels);
  }

  return settleProcess({
    command,
    exitCode: run.exitCode,
    signal: run.timedOut ? "SIGTERM" : null,
    timedOut: run.timedOut,
    timeoutMs,
    stdout: redact(run.stdout),
    stderr: redact(run.stderr),
    logFile,
    redact,
  });
}

async function localDigest(path) {
  const hash = createHash("sha256");
  for await (const chunk of createReadStream(path)) hash.update(chunk);
  return hash.digest("hex");
}

/**
 * The host's staging file for one upload (crates/ferryx-paired-host-runtime/src/file_write.rs). Its
 * completion receipt lives in the host daemon's runtime dir, which the daemon sweeps itself.
 */
function stagingPaths(remotePath, uploadId) {
  return [`${dirname(remotePath)}/.${uploadId}.ferryx-partial`];
}

/**
 * Size and sha256 of `remotePath`, computed on the host through the run path; `removeAfter`
 * paths are deleted in the same run.
 */
async function remoteDigest(host, remotePath, options, removeAfter = []) {
  const path = quoteSh(remotePath);
  const { stdout } = await runRelayScript(
    host,
    [
      "set -eu",
      `wc -c < ${path}`,
      `if command -v sha256sum >/dev/null 2>&1; then sha256sum < ${path}; else shasum -a 256 < ${path}; fi`,
      ...(removeAfter.length > 0 ? [`rm -f ${removeAfter.map(quoteSh).join(" ")}`] : []),
      "",
    ].join("\n"),
    options,
  );
  const [sizeLine = "", shaLine = ""] = stdout.trim().split(/\r?\n/);
  const size = Number.parseInt(sizeLine.trim(), 10);
  const sha256 = shaLine.trim().split(/\s+/)[0];
  if (!Number.isInteger(size) || !/^[0-9a-f]{64}$/.test(sha256 ?? "")) {
    throw new Error(`Relay host '${host.ssh}' returned no digest for ${remotePath}`);
  }
  return { size, sha256 };
}

async function withTransferDeadline(what, timeoutMs, bytes, channels, work) {
  if (!(typeof timeoutMs === "number" && timeoutMs > 0)) return work();
  const budgetMs = Math.max(timeoutMs, Math.ceil((bytes / MIN_TRANSFER_BYTES_PER_SECOND) * 1000));
  let timer;
  const expired = new Promise((_, rejectExpired) => {
    timer = setTimeout(() => {
      closeChannels(channels);
      rejectExpired(
        new ProcessTimeoutError(`Command timed out after ${budgetMs}ms: relay ${what}`, {
          timeoutMs: budgetMs,
          command: `relay ${what}`,
        }),
      );
    }, budgetMs);
  });
  try {
    return await Promise.race([work(), expired]);
  } finally {
    clearTimeout(timer);
  }
}

/**
 * Uploads `localPath` to the absolute `remotePath` on the paired host, then checks the host's
 * size and sha256 against the local file. The destination directory must already exist.
 */
export async function uploadRelayFile(host, localPath, remotePath, options = {}) {
  const {
    timeoutMs = 5 * 60 * 1000,
    parallel = DEFAULT_TRANSFER_PARALLELISM,
    socketPath = defaultDaemonSocket(),
    retryDelayMs,
  } = options;
  const name = host.ssh;
  const { size } = await stat(localPath);
  const digestOptions = { ...options, timeoutMs: 120000, logFile: undefined };
  const channels = await openChannels(name, parallel, socketPath, retryDelayMs);
  const file = await open(localPath, "r");
  const uploadId = randomUUID();
  try {
    await withTransferDeadline(`upload ${localPath} -> ${name}:${remotePath}`, timeoutMs, size, channels, () =>
      writeRemote(channels, remotePath, size, uploadId, async (offset, length) => {
        const buffer = Buffer.alloc(length);
        const { bytesRead } = await file.read(buffer, 0, length, offset);
        if (bytesRead !== length) throw new Error(`${localPath} ended before its declared length`);
        return buffer;
      }),
    );
  } catch (error) {
    // Do not leave a half-written staging file behind in the host's directory.
    await runRelayScript(host, `rm -f ${stagingPaths(remotePath, uploadId).map(quoteSh).join(" ")}\n`, digestOptions).catch(
      (cleanupError) => {
        error.message += `\nRelay cleanup also failed: ${cleanupError.message}`;
      },
    );
    throw error;
  } finally {
    await file.close();
    closeChannels(channels);
  }
  const [sha256, remote] = await Promise.all([
    localDigest(localPath),
    remoteDigest(host, remotePath, digestOptions, stagingPaths(remotePath, uploadId)),
  ]);
  if (remote.size !== size || remote.sha256 !== sha256) {
    throw new Error(
      `Relay upload to '${name}' is corrupt: ${remotePath} has ${remote.size} bytes sha256 ${remote.sha256}, local ${localPath} has ${size} bytes sha256 ${sha256}`,
    );
  }
  return { bytes: size, sha256 };
}

/**
 * Downloads the absolute `remotePath` from the paired host to `localPath`, publishing it only
 * after its size and sha256 match what the host computed for the same file.
 */
export async function downloadRelayFile(host, remotePath, localPath, options = {}) {
  const {
    timeoutMs = 5 * 60 * 1000,
    parallel = DEFAULT_TRANSFER_PARALLELISM,
    socketPath = defaultDaemonSocket(),
    retryDelayMs,
  } = options;
  const name = host.ssh;
  const expected = await remoteDigest(host, remotePath, { ...options, timeoutMs: 120000, logFile: undefined });
  const partial = join(dirname(localPath), `.${basename(localPath)}.${randomUUID()}.partial`);
  const channels = await openChannels(name, parallel, socketPath, retryDelayMs);
  const file = await open(partial, "wx", 0o600);
  let closed = false;
  let published = false;
  try {
    const total = await withTransferDeadline(`download ${name}:${remotePath} -> ${localPath}`, timeoutMs, expected.size, channels, () =>
      readRemote(channels, remotePath, async (offset, bytes) => {
        await file.write(bytes, 0, bytes.length, offset);
      }),
    );
    await file.sync();
    closed = true;
    await file.close();
    const sha256 = await localDigest(partial);
    if (total !== expected.size || sha256 !== expected.sha256) {
      throw new Error(
        `Relay download from '${name}' is corrupt: ${remotePath} has ${expected.size} bytes sha256 ${expected.sha256}, received ${total} bytes sha256 ${sha256}`,
      );
    }
    await rename(partial, localPath);
    published = true;
    return { bytes: total, sha256 };
  } finally {
    closeChannels(channels);
    if (!closed) await file.close();
    if (!published) await rm(partial, { force: true });
  }
}
