#!/usr/bin/env bun
// Old/new relay compatibility, over HTTP and on one account store.
//
//   bun scripts/relay/mail-compat.mjs --old <ferryx-relay from origin/main> --new <ferryx-relay from the branch>
//
// Both binaries run on loopback in self-host mode with no mail alert settings, on throwaway data
// directories. Exit 0 only when every check passes. Run it on a build host, never against a
// deployed relay.

import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { parseArgs } from "node:util";

const { values } = parseArgs({ options: { old: { type: "string" }, new: { type: "string" } } });
if (!values.old || !values.new) {
  console.error("usage: mail-compat.mjs --old <ferryx-relay> --new <ferryx-relay>");
  process.exit(2);
}

const START_TIMEOUT_MS = 30_000;
const failures = [];

function check(name, ok, detail = "") {
  console.log(`${ok ? "PASS" : "FAIL"} ${name}${detail ? ` (${detail})` : ""}`);
  if (!ok) failures.push(name);
}

function freePort() {
  const probe = Bun.serve({ port: 0, hostname: "127.0.0.1", fetch: () => new Response() });
  const { port } = probe;
  probe.stop(true);
  return port;
}

/** Reads `stream` until a line matches; then keeps draining so the relay never blocks. */
function watchOutput(stream, pattern, seen) {
  return (async () => {
    const decoder = new TextDecoder();
    let text = "";
    for await (const chunk of stream) {
      text = (text + decoder.decode(chunk, { stream: true })).slice(-8192);
      if (pattern.test(text)) seen();
    }
    return text;
  })();
}

/** Starts a relay; resolves with its origin once it listens, or with its exit code and output. */
async function start(binary, dir) {
  const port = freePort();
  // No FERRYX_MAIL_* or provider variable is inherited.
  const child = Bun.spawn([binary, "--port", String(port)], {
    env: {
      PATH: process.env.PATH,
      HOME: dir,
      USERPROFILE: dir,
      RUST_LOG: "info",
      FERRYX_DEPLOYMENT_MODE: "selfhost",
      FERRYX_ACCOUNT_DATA_DIR: join(dir, "account-data"),
      FERRYX_ACCOUNT_ORIGIN: `http://127.0.0.1:${port}`,
    },
    stdout: "pipe",
    stderr: "pipe",
  });
  const listening = Promise.withResolvers();
  const output = Promise.all(
    [child.stdout, child.stderr].map((stream) =>
      watchOutput(stream, /listening on/, () => listening.resolve(true)),
    ),
  );
  // A relay that neither listens nor exits is killed; the timer ends with the start.
  const deadline = setTimeout(() => child.kill(), START_TIMEOUT_MS);
  const started = await Promise.race([listening.promise, child.exited.then(() => false)]);
  clearTimeout(deadline);
  if (!started) {
    return { code: await child.exited, output: (await output).join("\n") };
  }
  return {
    origin: `http://127.0.0.1:${port}`,
    async stop() {
      child.kill();
      await child.exited;
    },
  };
}

async function call(relay, method, path, body) {
  const response = await fetch(relay.origin + path, {
    method,
    headers: body ? { "content-type": "application/json" } : {},
    body: body ? JSON.stringify(body) : undefined,
    redirect: "manual",
    signal: AbortSignal.timeout(START_TIMEOUT_MS),
  });
  const text = await response.text();
  let json;
  try {
    json = JSON.parse(text);
  } catch {
    json = undefined;
  }
  return { status: response.status, json };
}

// Requests that phones and computers released before mail alerts already make.
const OLD_CLIENT_REQUESTS = [
  ["GET", "/healthz"],
  ["GET", "/download/version"],
  ["GET", "/api/account/v1/me"],
  ["POST", "/api/account/v1/login/request", { email: "compat@example.test" }],
];
// What a new phone sends first when the user turns alerts on.
const REGISTER = ["POST", "/api/account/v1/mail-alerts/register", {
  publicKey: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
  pushPlatform: "fcm",
  pushToken: "compat-token",
}];

const root = await mkdtemp(join(tmpdir(), "ferryx-mail-compat-"));
const running = [];
async function mustStart(binary, dir, label) {
  const relay = await start(binary, dir);
  if (!relay.origin) throw new Error(`${label} did not start (exit ${relay.code}):\n${relay.output}`);
  running.push(relay);
  return relay;
}

try {
  const oldRelay = await mustStart(values.old, join(root, "old"), "old relay");
  const newRelay = await mustStart(values.new, join(root, "new"), "new relay");
  for (const [method, path, body] of OLD_CLIENT_REQUESTS) {
    const before = await call(oldRelay, method, path, body);
    const after = await call(newRelay, method, path, body);
    check(`old client, new relay: ${method} ${path}`, before.status === after.status, `old ${before.status}, new ${after.status}`);
  }
  const absent = await call(oldRelay, ...REGISTER);
  check("new phone, old relay: registration is not accepted", !absent.json?.deviceId, `status ${absent.status}`);
  const unconfigured = await call(newRelay, ...REGISTER);
  check(
    "new phone, new relay without alert settings: typed unavailable",
    unconfigured.status === 503 && unconfigured.json?.code === "MAIL_ALERT_UNAVAILABLE",
    `status ${unconfigured.status}, code ${unconfigured.json?.code}`,
  );
  await oldRelay.stop();
  await newRelay.stop();

  // One store: old writes it, new migrates and restarts on it, old then refuses it.
  const shared = join(root, "shared");
  const [, loginPath, login] = OLD_CLIENT_REQUESTS[3];
  const first = await mustStart(values.old, shared, "old relay");
  const written = await call(first, "POST", loginPath, login);
  await first.stop();
  for (const label of ["new relay migrates the old store", "new relay restarts on it"]) {
    const relay = await mustStart(values.new, shared, label);
    const answer = await call(relay, "POST", loginPath, login);
    check(label, answer.status === written.status, `status ${answer.status}`);
    await relay.stop();
  }
  const rollback = await start(values.old, shared);
  if (rollback.origin) running.push(rollback);
  check(
    "old relay refuses the migrated store",
    !rollback.origin && rollback.code !== 0 && /newer than/.test(rollback.output),
  );
} finally {
  for (const relay of running) await relay.stop();
  await rm(root, { recursive: true, force: true });
}

if (failures.length) {
  console.error(`${failures.length} check(s) failed`);
  process.exit(1);
}
console.log("all checks passed");
