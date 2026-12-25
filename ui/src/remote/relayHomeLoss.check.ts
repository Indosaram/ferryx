/**
 * This build's web client while a machine loses its home node. src-tauri/tests/relay_two_node.rs
 * starts it, takes the node away once this has written OPEN, and wants RECOVERED within its limit.
 * With CHECK_WITHOUT_CONTROL it takes the canonical relay away instead. The terminal then stays
 * open, so this ends it itself and has to dial.
 * The terminal is a port forward that counts up from 1, so a lost or repeated byte shows.
 */
import { accountHomeRelayRoute, homeRelayOf } from "../lib/homeRelay";
import type { HostEndpoint } from "../state/remoteHostStore";
import { getOrCreateAttachKey } from "./accountAttach";
import type { TunnelWebSocket } from "./attachTunnel";
import { openRelayE2ETransport, relayE2EState } from "./relayE2E";

/** A terminal gives a dial this long. */
const DIAL_MS = 10_000;
/** The least time between two dials, as a terminal waits between its own. */
const REDIAL_MS = 2_000;
/** The caller stops waiting earlier, so this only ends a check that nobody reads any more. */
const LIMIT_MS = 300_000;

function setting(name: string): string {
  const value = process.env[name];
  if (!value) throw new Error(`${name} is not set`);
  return value;
}

function fail(reason: string): never {
  console.error(`FAIL: ${reason}`);
  process.exit(1);
}

const relayOrigin = setting("CHECK_RELAY_ORIGIN");
const homeOrigin = setting("CHECK_HOME_ORIGIN");
const machineId = setting("CHECK_MACHINE_ID");
const machineAttachPublicKey = setting("CHECK_MACHINE_KEY");
const enrollmentEpoch = setting("CHECK_ENROLLMENT_EPOCH");
const numbersPath = `/api/v1/tunnel/tcp?host=127.0.0.1&port=${setting("CHECK_NUMBERS_PORT")}`;

setTimeout(() => fail(`not done after ${LIMIT_MS} ms`), LIMIT_MS);

const attachKey = await getOrCreateAttachKey();
const pairing = await fetch(`${setting("CHECK_GATEWAY_ORIGIN")}/api/v1/pair/exchange`, {
  method: "POST",
  headers: { "Content-Type": "application/json" },
  body: JSON.stringify({ code: setting("CHECK_GRANT"), deviceName: "web", attachPublicKey: attachKey.publicKey }),
});
if (!pairing.ok) fail(`pairing answered ${pairing.status}`);
const paired = (await pairing.json()) as { token: string };
const listing = await fetch(`${relayOrigin}/api/account/v1/machines`, {
  headers: { Authorization: `Bearer ${setting("CHECK_LOGIN")}` },
});
if (!listing.ok) fail(`the machine list answered ${listing.status}`);
const machines = (await listing.json()) as { machineId: string }[];
const home = homeRelayOf(machines.find((machine) => machine.machineId === machineId), relayOrigin);
if (home?.homeOrigin !== homeOrigin) fail(`the machine list named the home ${home?.homeOrigin}`);

const host: HostEndpoint = {
  hostId: machineId,
  name: "machine",
  address: relayOrigin,
  transport: "relay",
  authStatus: "paired",
  online: true,
  machineId,
  relayOrigin,
  attachPublicKey: machineAttachPublicKey,
  enrollmentEpoch,
  ...home,
};
for (const origin of [relayOrigin, homeOrigin]) {
  const state = relayE2EState(host, origin);
  if (state !== "e2e") fail(`${origin} is a relay of the machine, but its state is ${state}`);
}
let refusal: unknown;
try {
  relayE2EState(host, "http://127.0.0.1:9");
} catch (error) {
  refusal = (error as { code?: unknown }).code;
}
if (refusal !== "RELAY_ORIGIN_REFUSED") fail(`an unknown origin was not refused: ${String(refusal)}`);

const route = accountHomeRelayRoute(relayOrigin, machineId);
route.answered(home);
const transport = openRelayE2ETransport({
  relayOrigin,
  route,
  machineId,
  enrollmentEpoch,
  machineAttachPublicKey,
  attachKey,
  bearer: paired.token,
});

interface Terminal {
  /** Resolves once the first numbers came. */
  readonly live: Promise<void>;
  /** Resolves with the reason once the socket has closed. */
  readonly ended: Promise<string>;
  close(): void;
}

function terminal(socket: TunnelWebSocket): Terminal {
  const decoder = new TextDecoder();
  let unread = "";
  let last = 0;
  let opened = () => {};
  const live = new Promise<void>((resolve) => {
    opened = resolve;
  });
  const ended = new Promise<string>((resolve) => {
    socket.onclose = (event) => resolve(`${event.code} ${event.reason}`);
  });
  socket.onmessage = ({ data }) => {
    unread += typeof data === "string" ? data : decoder.decode(data, { stream: true });
    const lines = unread.split("\n");
    unread = lines.pop() ?? "";
    for (const line of lines) {
      if (line !== String(last + 1)) fail(`${line} came after ${last}`);
      last += 1;
    }
    if (last >= 10) opened();
  };
  return { live, ended, close: () => socket.close() };
}

/** One dial of a terminal. A socket that opens after its time is closed. */
async function dial(): Promise<Terminal> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  let given = true;
  const late = new Promise<never>((_, reject) => {
    timer = setTimeout(() => {
      given = false;
      reject(new Error(`no terminal within ${DIAL_MS} ms`));
    }, DIAL_MS);
  });
  const opening = (async () => {
    const socket = await transport.openWebSocket(numbersPath, { Authorization: `Bearer ${paired.token}` });
    if (!given) socket.close();
    const opened = terminal(socket);
    await Promise.race([
      opened.live,
      opened.ended.then((reason) => Promise.reject(new Error(`closed before its first bytes: ${reason}`))),
    ]);
    return opened;
  })();
  // Its failure after the time is over is nobody's concern.
  opening.catch(() => {});
  try {
    return await Promise.race([opening, late]);
  } finally {
    clearTimeout(timer);
  }
}

const first = await dial();
console.log("OPEN");
if (process.env.CHECK_WITHOUT_CONTROL) {
  while (await fetch(`${relayOrigin}/healthz`).then(() => true, () => false)) {
    await new Promise((resolve) => setTimeout(resolve, REDIAL_MS));
  }
  first.close();
}
console.log(`the terminal closed: ${await first.ended}`);
for (let attempt = 1; ; attempt += 1) {
  const pause = new Promise((resolve) => setTimeout(resolve, REDIAL_MS));
  try {
    await dial();
    console.log(`RECOVERED with dial ${attempt}`);
    process.exit(0);
  } catch (error) {
    console.log(`dial ${attempt}: ${String(error)}`);
  }
  await pause;
}
