import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { createHash, randomBytes } from "node:crypto";
import {
  closeSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  openSync,
  readdirSync,
  readFileSync,
  renameSync,
  rmSync,
  statSync,
  watch,
  writeFileSync,
  writeSync,
} from "node:fs";
import net from "node:net";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import test from "node:test";

import { ProcessExecutionError, ProcessTimeoutError, runHostScript } from "./lib/release-hosts.mjs";
import {
  DEFAULT_TRANSFER_PARALLELISM,
  downloadRelayFile,
  FILE_READ_CHUNK_BYTES,
  FILE_WRITE_CHUNK_BYTES,
  MAX_ATTEMPTS,
  runRelayScript,
  uploadRelayFile,
} from "./lib/release-relay.mjs";

const HOST = { ssh: "bb0c-test", platform: "linux", transport: "relay" };

/**
 * A local stand-in for the Ferryx daemon socket. Paired-host file operations act on this
 * machine's filesystem and `agentControl send` runs the typed line with `sh -c`, so the
 * client's run directory, wrapper and exit file go through real processes.
 */
async function startFakeDaemon(
  t,
  {
    online = true,
    authStatus = "paired",
    projects = [],
    closeSessionRefusal = null,
    busyUnregisters = 0,
    unregisterRefusal = "PROJECT_BUSY",
    capacityRefusals = 0,
    keepRunDirs = false,
  } = {},
) {
  const dir = mkdtempSync(join(tmpdir(), "ferryx-relay-test-"));
  const state = {
    dir,
    socketPath: join(dir, "d.sock"),
    runDirBase: join(dir, "run"),
    remoteDir: join(dir, "remote"),
    projects: [...projects],
    revision: 1,
    sessions: new Set(),
    kinds: [],
    corruptWrite: false,
    corruptRead: false,
    busyUnregisters,
    capacityRefusals,
  };
  mkdirSync(state.runDirBase);
  mkdirSync(state.remoteDir);
  const host = { hostId: "host-1", generation: 4, displayLabel: "bb0c-test", machineId: "machine-1", authStatus, online };

  const ok = (data) => ({ type: "pairedHostOperationOk", response: { result: { data } } });
  const refuse = (code, message = code) => ({
    type: "pairedHostOperationError",
    error: { code: "HOST_ERROR", message, machineError: { code, message } },
  });
  const run = (line) =>
    new Promise((resolveRun) => {
      const child = spawn("sh", ["-c", line], { stdio: "ignore" });
      child.on("close", resolveRun);
    });

  async function operate(operation) {
    state.kinds.push(operation.kind);
    switch (operation.kind) {
      case "projects":
        return ok({ projects: state.projects, revision: String(state.revision) });
      case "registerProject": {
        const project = { repoRoot: operation.request.repoPath, remoteWorkspaceId: "ws-tmp" };
        state.projects.push(project);
        state.revision += 1;
        return ok(project);
      }
      case "unregisterProject":
        if (state.busyUnregisters > 0) {
          state.busyUnregisters -= 1;
          return refuse(unregisterRefusal);
        }
        assert.equal(operation.request.expectedRevision, String(state.revision));
        state.projects = state.projects.filter((p) => p.remoteWorkspaceId !== operation.workspaceId);
        state.revision += 1;
        return ok({});
      case "createSession": {
        const sessionId = `session-${state.sessions.size + 1}`;
        state.sessions.add(sessionId);
        return ok({ target: { sessionId, daemonEpoch: "epoch-1" } });
      }
      case "closeSession":
        if (closeSessionRefusal) return refuse(closeSessionRefusal);
        state.sessions.delete(operation.sessionId);
        return ok({});
      case "agentControl":
        // A shell told to exit ends its session.
        if (operation.op.op === "send" && operation.op.text.trim() === "exit") {
          state.sessions.delete(operation.op.sessionId);
          return ok({});
        }
        // A host that keeps the run directory: its removal is accepted and never happens.
        if (keepRunDirs && operation.op.op === "send" && operation.op.text.includes("rm -rf")) return ok({});
        if (operation.op.op === "send") await run(operation.op.text);
        return ok({});
      case "fileWrite": {
        const { path, uploadId, offset, totalBytes, data } = operation.request;
        if (offset === 0 && state.capacityRefusals > 0) {
          state.capacityRefusals -= 1;
          return refuse("CAPACITY_EXCEEDED");
        }
        const bytes = Buffer.from(data, "base64");
        if (bytes.length > FILE_WRITE_CHUNK_BYTES) return refuse("TOO_LARGE");
        if (!existsSync(dirname(path))) return refuse("NOT_FOUND");
        if (state.corruptWrite && offset > 0) {
          state.corruptWrite = false;
          bytes[0] ^= 0xff;
        }
        const partial = join(dirname(path), `.${uploadId}.partial`);
        const fd = openSync(partial, offset === 0 ? "w" : "r+");
        writeSync(fd, bytes, 0, bytes.length, offset);
        closeSync(fd);
        const complete = offset + bytes.length === totalBytes;
        if (complete) renameSync(partial, path);
        return ok({ path, offset, complete });
      }
      case "fileRead": {
        const { path, offset, length } = operation.request;
        if (!existsSync(path)) return refuse("NOT_FOUND");
        const all = readFileSync(path);
        const page = Buffer.from(all.subarray(offset, offset + Math.min(length, FILE_READ_CHUNK_BYTES)));
        if (state.corruptRead && offset > 0 && page.length > 0) {
          state.corruptRead = false;
          page[0] ^= 0xff;
        }
        const { mtimeMs } = statSync(path);
        return ok({
          resolvedPath: path,
          totalBytes: all.length,
          offset,
          data: page.toString("base64"),
          eof: offset + page.length >= all.length,
          version: `${all.length}-${mtimeMs}`,
        });
      }
      default:
        return refuse("UNSUPPORTED");
    }
  }

  async function reply(message) {
    switch (message.type) {
      case "handshake":
        return { type: "handshakeOk" };
      case "pairedHostList":
        return { type: "pairedHostListOk", hosts: [host] };
      case "pairedHostOperation":
        assert.equal(message.request.hostId, host.hostId);
        assert.equal(message.request.generation, host.generation);
        return operate(message.request.operation);
      default:
        return { type: "error", message: `unexpected ${message.type}` };
    }
  }

  const server = net.createServer((socket) => {
    let buffer = "";
    let queue = Promise.resolve();
    socket.setEncoding("utf8");
    socket.on("error", () => {});
    socket.on("data", (chunk) => {
      buffer += chunk;
      let newline;
      while ((newline = buffer.indexOf("\n")) >= 0) {
        const message = JSON.parse(buffer.slice(0, newline));
        buffer = buffer.slice(newline + 1);
        queue = queue.then(async () => {
          const response = await reply(message);
          if (!socket.destroyed) socket.write(`${JSON.stringify(response)}\n`);
        });
      }
    });
  });
  await new Promise((resolveListen) => server.listen(state.socketPath, resolveListen));
  t.after(async () => {
    await new Promise((resolveClose) => server.close(resolveClose));
    rmSync(dir, { recursive: true, force: true });
  });
  return state;
}

const relayOptions = (daemon, extra = {}) => ({
  socketPath: daemon.socketPath,
  runDirBase: daemon.runDirBase,
  pollIntervalMs: 5,
  ...extra,
});

function assertCleanedUp(daemon) {
  assert.deepEqual(readdirSync(daemon.runDirBase), [], "run directory left behind");
  assert.equal(daemon.sessions.size, 0, "session left open");
}

const sha256 = (bytes) => createHash("sha256").update(bytes).digest("hex");

/** Runs `work` with console.error captured; returns its result and the captured lines. */
async function captureStderr(work) {
  const lines = [];
  const saved = console.error;
  console.error = (...args) => lines.push(args.join(" "));
  try {
    return { result: await work(), lines };
  } finally {
    console.error = saved;
  }
}

test("runRelayScript: returns output and propagates the remote exit code", async (t) => {
  const daemon = await startFakeDaemon(t);
  const logFile = join(daemon.dir, "logs", "run.log");

  const success = await runRelayScript(HOST, "echo out\necho err >&2\n", relayOptions(daemon));
  assert.deepEqual(success, { stdout: "out\n", stderr: "err\n", exitCode: 0 });

  await assert.rejects(
    runRelayScript(HOST, "echo partial\necho broke >&2\nexit 7\n", relayOptions(daemon, { logFile })),
    (error) => {
      assert.ok(error instanceof ProcessExecutionError);
      assert.equal(error.exitCode, 7);
      assert.equal(error.stdout, "partial\n");
      assert.equal(error.stderr, "broke\n");
      assert.match(error.message, /exit code 7: relay bb0c-test bash/);
      return true;
    },
  );
  assert.match(readFileSync(logFile, "utf8"), /broke/);

  // The host had no /tmp project, so each run registered one and removed it again.
  assert.deepEqual(daemon.projects, []);
  assert.equal(daemon.kinds.filter((kind) => kind === "registerProject").length, 2);
  assert.equal(daemon.kinds.filter((kind) => kind === "unregisterProject").length, 2);
  assertCleanedUp(daemon);
});

test("runRelayScript: reuses an existing /tmp project without unregistering it", async (t) => {
  const project = { repoRoot: "/tmp", remoteWorkspaceId: "ws-existing" };
  const daemon = await startFakeDaemon(t, { projects: [project] });

  await runRelayScript(HOST, "true\n", relayOptions(daemon));

  assert.deepEqual(daemon.projects, [project]);
  assert.equal(daemon.kinds.includes("registerProject"), false);
  assert.equal(daemon.kinds.includes("unregisterProject"), false);
  assertCleanedUp(daemon);
});

test("runRelayScript: reuses a macOS host's /private/tmp project as its /tmp project", async (t) => {
  // A macOS daemon reports the real path of /tmp; matching only "/tmp" re-registered and then
  // unregistered the host's own project on every run.
  for (const repoRoot of ["/private/tmp", "/private/tmp/"]) {
    const project = { repoRoot, remoteWorkspaceId: "ws-existing" };
    const daemon = await startFakeDaemon(t, { projects: [project] });

    await runRelayScript(HOST, "true\n", relayOptions(daemon));

    assert.deepEqual(daemon.projects, [project], repoRoot);
    assert.equal(daemon.kinds.includes("registerProject"), false, repoRoot);
    assert.equal(daemon.kinds.includes("unregisterProject"), false, repoRoot);
    assertCleanedUp(daemon);
  }
});

test("runRelayScript: a timeout stops the remote run and reports ProcessTimeoutError", async (t) => {
  const daemon = await startFakeDaemon(t);

  await assert.rejects(
    runRelayScript(HOST, "echo started\nsleep 30\n", relayOptions(daemon, { timeoutMs: 300 })),
    (error) => {
      assert.ok(error instanceof ProcessTimeoutError);
      assert.equal(error.timeoutMs, 300);
      return true;
    },
  );
  assertCleanedUp(daemon);
});

/** Resolves once `path` exists; the watch is set up before the first check, so a file that appears in between is not missed. */
function waitForFile(path, ms = 15000) {
  return new Promise((resolveWait, rejectWait) => {
    const watcher = watch(dirname(path), () => {
      if (existsSync(path)) done();
    });
    const timer = setTimeout(() => {
      watcher.close();
      rejectWait(new Error(`timed out waiting for ${path}`));
    }, ms);
    function done() {
      clearTimeout(timer);
      watcher.close();
      resolveWait();
    }
    if (existsSync(path)) done();
  });
}

test("runRelayScript: a signal stops the remote run before its run directory is removed", async (t) => {
  const daemon = await startFakeDaemon(t);
  const marks = join(daemon.dir, "marks");
  mkdirSync(marks);
  const started = join(marks, "started");
  const stopped = join(marks, "stopped");
  // The remote run records that it began, then waits until it is signalled.
  const script = [
    `trap 'echo stopped > ${marks}/stopped.tmp && mv ${marks}/stopped.tmp ${stopped}; exit 143' TERM`,
    `echo $$ > ${marks}/started.tmp && mv ${marks}/started.tmp ${started}`,
    "sleep 600 &",
    "wait $!",
    "",
  ].join("\n");
  const driver = join(daemon.dir, "driver.mjs");
  writeFileSync(
    driver,
    [
      `import { runRelayScript } from ${JSON.stringify(new URL("./lib/release-relay.mjs", import.meta.url).href)};`,
      "const [socketPath, runDirBase, script] = process.argv.slice(2);",
      `await runRelayScript(${JSON.stringify(HOST)}, script, { socketPath, runDirBase, pollIntervalMs: 5, timeoutMs: 600000 });`,
      "",
    ].join("\n"),
  );
  const child = spawn(process.execPath, [driver, daemon.socketPath, daemon.runDirBase, script], {
    stdio: ["ignore", "ignore", "pipe"],
  });
  let stderr = "";
  child.stderr.on("data", (chunk) => (stderr += chunk));
  const exited = new Promise((resolveExit) => child.on("close", (code) => resolveExit(code)));
  t.after(() => {
    child.kill("SIGKILL");
    if (existsSync(started) && !existsSync(stopped)) {
      try {
        process.kill(Number(readFileSync(started, "utf8")), "SIGKILL");
      } catch {}
    }
  });

  await waitForFile(started);
  child.kill("SIGTERM");
  assert.equal(await exited, 143, stderr);
  await waitForFile(stopped);
  assertCleanedUp(daemon);
});

test("runRelayScript: a refused closeSession and a busy project keep the run's result", async (t) => {
  const daemon = await startFakeDaemon(t, { closeSessionRefusal: "OPERATION_OUTCOME_UNKNOWN", busyUnregisters: 2 });

  const { result, lines } = await captureStderr(() => runRelayScript(HOST, "echo built\n", relayOptions(daemon)));

  assert.deepEqual(result, { stdout: "built\n", stderr: "", exitCode: 0 });
  assert.ok(lines.some((line) => /closeSession .*OPERATION_OUTCOME_UNKNOWN.*sending exit/.test(line)), lines.join("\n"));
  assert.equal(lines.some((line) => /Warning: relay cleanup/.test(line)), false, "cleanup recovered, so no warning");
  // The shell was told to exit and the project registration was removed once it was no longer busy.
  assert.deepEqual(daemon.projects, []);
  assert.equal(daemon.kinds.filter((kind) => kind === "unregisterProject").length, 3);
  assertCleanedUp(daemon);

  // A failing script still fails under the same cleanup trouble.
  await captureStderr(() =>
    assert.rejects(
      runRelayScript(HOST, "exit 5\n", relayOptions(daemon)),
      (error) => error instanceof ProcessExecutionError && error.exitCode === 5,
    ),
  );
});

test("runRelayScript: cleanup that keeps failing is a warning, not a lost result", async (t) => {
  const daemon = await startFakeDaemon(t, { busyUnregisters: Number.POSITIVE_INFINITY });

  // A cleanup deadline that has passed by the first answer, whatever the runner's speed: every
  // step still makes its one attempt, and nothing is retried.
  const { result, lines } = await captureStderr(() =>
    runRelayScript(HOST, "echo built\n", relayOptions(daemon, { cleanupTimeoutMs: 0 })),
  );

  assert.deepEqual(result, { stdout: "built\n", stderr: "", exitCode: 0 });
  assert.ok(lines.some((line) => /Warning: relay cleanup on 'bb0c-test' failed.*PROJECT_BUSY/.test(line)), lines.join("\n"));
  assert.equal(daemon.kinds.filter((kind) => kind === "unregisterProject").length, 1, "the deadline ends the retries");
  assertCleanedUp(daemon);
});

test("runRelayScript: only a busy project or a moved revision is retried by cleanup", async (t) => {
  const daemon = await startFakeDaemon(t, { busyUnregisters: Number.POSITIVE_INFINITY, unregisterRefusal: "UNAUTHORIZED" });

  const { result, lines } = await captureStderr(() => runRelayScript(HOST, "echo built\n", relayOptions(daemon)));

  assert.deepEqual(result, { stdout: "built\n", stderr: "", exitCode: 0 });
  assert.ok(lines.some((line) => /Warning: relay cleanup on 'bb0c-test' failed.*UNAUTHORIZED/.test(line)), lines.join("\n"));
  assert.equal(daemon.kinds.filter((kind) => kind === "unregisterProject").length, 1, "a final refusal is not retried");
});

test("runRelayScript: exit is typed only when closeSession's outcome is unknown", async (t) => {
  const daemon = await startFakeDaemon(t, { closeSessionRefusal: "CONTROL_CONFLICT" });

  const { result, lines } = await captureStderr(() => runRelayScript(HOST, "echo built\n", relayOptions(daemon)));

  assert.deepEqual(result, { stdout: "built\n", stderr: "", exitCode: 0 });
  assert.equal(lines.some((line) => /sending exit/.test(line)), false, lines.join("\n"));
  assert.ok(lines.some((line) => /Warning: relay cleanup on 'bb0c-test' failed.*CONTROL_CONFLICT/.test(line)), lines.join("\n"));
  assert.equal(daemon.sessions.size, 1, "no exit was typed into a shell this device does not control");
  assert.deepEqual(readdirSync(daemon.runDirBase), []);
});

test("runRelayScript: a run directory the host keeps is a warning, not a lost result", async (t) => {
  const daemon = await startFakeDaemon(t, { keepRunDirs: true });

  const { result, lines } = await captureStderr(() =>
    runRelayScript(HOST, "echo built\n", relayOptions(daemon, { cleanupTimeoutMs: 0 })),
  );

  assert.deepEqual(result, { stdout: "built\n", stderr: "", exitCode: 0 });
  assert.ok(lines.some((line) => /Warning: relay cleanup on 'bb0c-test' failed.*kept its run directory/.test(line)), lines.join("\n"));
  assert.equal(readdirSync(daemon.runDirBase).length, 1);
  assert.equal(daemon.sessions.size, 0, "the later cleanup steps still ran");
  assert.deepEqual(daemon.projects, []);
});

test("uploadRelayFile: rides out CAPACITY_EXCEEDED refusals with 6-way transfers", async (t) => {
  assert.equal(DEFAULT_TRANSFER_PARALLELISM, 6);
  assert.equal(MAX_ATTEMPTS, 30);
  // Eight refusals of the first chunk: more than the six attempts that failed v2026.1214.2.
  const daemon = await startFakeDaemon(t, { capacityRefusals: 8 });
  const content = randomBytes(FILE_WRITE_CHUNK_BYTES * 3 + 9);
  const local = join(daemon.dir, "bundle.bin");
  writeFileSync(local, content);
  const remote = join(daemon.remoteDir, "bundle.bin");

  const uploaded = await uploadRelayFile(HOST, local, remote, relayOptions(daemon, { retryDelayMs: 1 }));

  assert.deepEqual(uploaded, { bytes: content.length, sha256: sha256(content) });
  assert.ok(readFileSync(remote).equals(content));
  assert.equal(daemon.capacityRefusals, 0);
  assertCleanedUp(daemon);
});

test("runHostScript: a linux host with relay transport runs through the relay", async (t) => {
  const daemon = await startFakeDaemon(t);

  await assert.rejects(
    runHostScript(HOST, { posix: "exit 3\n" }, { timeoutMs: 30000, relay: relayOptions(daemon) }),
    (error) => error instanceof ProcessExecutionError && error.exitCode === 3,
  );
  assertCleanedUp(daemon);
});

test("uploadRelayFile/downloadRelayFile: chunked round trip keeps every byte", async (t) => {
  const daemon = await startFakeDaemon(t);
  const content = randomBytes(FILE_READ_CHUNK_BYTES * 3 + FILE_WRITE_CHUNK_BYTES * 2 + 123);
  const local = join(daemon.dir, "bundle.bin");
  writeFileSync(local, content);
  const remote = join(daemon.remoteDir, "bundle.bin");

  const uploaded = await uploadRelayFile(HOST, local, remote, relayOptions(daemon, { parallel: 3 }));
  assert.deepEqual(uploaded, { bytes: content.length, sha256: sha256(content) });
  assert.ok(readFileSync(remote).equals(content));

  const back = join(daemon.dir, "back.bin");
  const downloaded = await downloadRelayFile(HOST, remote, back, relayOptions(daemon, { parallel: 3 }));
  assert.deepEqual(downloaded, { bytes: content.length, sha256: sha256(content) });
  assert.ok(readFileSync(back).equals(content));

  const empty = join(daemon.dir, "empty.bin");
  writeFileSync(empty, "");
  await uploadRelayFile(HOST, empty, join(daemon.remoteDir, "empty.bin"), relayOptions(daemon));
  assert.equal(readFileSync(join(daemon.remoteDir, "empty.bin")).length, 0);
  assertCleanedUp(daemon);
});

test("uploadRelayFile/downloadRelayFile: a sha256 mismatch fails and publishes nothing locally", async (t) => {
  const daemon = await startFakeDaemon(t);
  const content = randomBytes(FILE_READ_CHUNK_BYTES * 2 + 77);
  const local = join(daemon.dir, "artifact.bin");
  writeFileSync(local, content);

  daemon.corruptWrite = true;
  await assert.rejects(
    uploadRelayFile(HOST, local, join(daemon.remoteDir, "artifact.bin"), relayOptions(daemon)),
    /Relay upload to 'bb0c-test' is corrupt/,
  );

  const remote = join(daemon.remoteDir, "good.bin");
  writeFileSync(remote, content);
  const outDir = join(daemon.dir, "out");
  mkdirSync(outDir);
  daemon.corruptRead = true;
  await assert.rejects(
    downloadRelayFile(HOST, remote, join(outDir, "good.bin"), relayOptions(daemon)),
    /Relay download from 'bb0c-test' is corrupt/,
  );
  assert.deepEqual(readdirSync(outDir), [], "a corrupt download must leave no file or partial behind");
  assertCleanedUp(daemon);
});

test("relay transport: an offline or unknown host is an error naming it", async (t) => {
  const offline = await startFakeDaemon(t, { online: false });
  await assert.rejects(
    runRelayScript(HOST, "true\n", relayOptions(offline)),
    (error) => error instanceof ProcessExecutionError && /Relay host 'bb0c-test' is offline/.test(error.message),
  );
  const local = join(offline.dir, "x.bin");
  writeFileSync(local, "x");
  await assert.rejects(
    uploadRelayFile(HOST, local, join(offline.remoteDir, "x.bin"), relayOptions(offline)),
    /Relay host 'bb0c-test' is offline/,
  );
  await assert.rejects(
    runRelayScript({ ...HOST, ssh: "someone-else" }, "true\n", relayOptions(offline)),
    /Relay host 'someone-else' is not paired with the local Ferryx daemon/,
  );
  assert.equal(offline.kinds.length, 0, "no operation may reach a host that is not usable");

  const unpaired = await startFakeDaemon(t, { authStatus: "revoked" });
  await assert.rejects(
    runRelayScript(HOST, "true\n", relayOptions(unpaired)),
    /Relay host 'bb0c-test' is not paired \(authStatus revoked\)/,
  );

  await assert.rejects(
    runRelayScript(HOST, "true\n", relayOptions(offline, { socketPath: join(offline.dir, "missing.sock") })),
    /Cannot reach the local Ferryx daemon/,
  );
});
