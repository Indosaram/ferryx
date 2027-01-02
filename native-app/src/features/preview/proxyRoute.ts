// Where the loopback proxies of the Rust core reach a computer. A proxy has a tunnel of its own, so it
// needs what the connection of the app keeps to itself: the computer's key and a session to dial.
import { ConnectionError } from "../../connection/faults";
import type { AccountSession, PairedComputer, Route, Target } from "../../connection/types";
import { accountHomeRelayRoute, dialRelay, homeRelayOf, type HomeRelay, normalizeAccountOrigin } from "./reference";

/** The parameters both proxies take; the names are those of the Rust core. */
export type ProxyRoute = Readonly<{
  machineId: string;
  sessionId: string;
  enrollmentEpoch: string;
  pinnedMachineAttachPublicKey: string;
  relayOrigin: string | undefined;
  directWsUrl: string | undefined;
}>;

export type ProxyPorts = Readonly<{
  fetch: typeof fetch;
  session: () => AccountSession | null;
}>;

const ALLOCATE = "/api/v1/attach/session";
const MACHINES = "/api/account/v1/machines";
const TIMEOUT_MS = 15_000;

const isRecord = (value: unknown): value is Record<string, unknown> => typeof value === "object" && value !== null && !Array.isArray(value);
const word = (value: unknown): string | undefined => (typeof value === "string" && value !== "" ? value : typeof value === "number" ? String(value) : undefined);
const unavailable = (why: string) => new ConnectionError("MEDIA_ROUTE_UNAVAILABLE", why);

async function json(ports: ProxyPorts, url: string, init: RequestInit, ...signals: (AbortSignal | undefined)[]): Promise<unknown> {
  const abort = new AbortController();
  const stop = () => abort.abort();
  const timer = setTimeout(stop, TIMEOUT_MS);
  const active = signals.filter((item): item is AbortSignal => item !== undefined);
  if (active.some((item) => item.aborted)) stop();
  for (const item of active) item.addEventListener("abort", stop, { once: true });
  try {
    // The bearer must never follow an answer to another address.
    const response = await ports.fetch(url, { ...init, redirect: "error", signal: abort.signal });
    const body: unknown = await response.json().catch(() => null);
    if (response.ok) return body;
    const error = isRecord(body) && isRecord(body.error) ? body.error : body;
    throw new ConnectionError((isRecord(error) && word(error.code)) || "ALLOCATE_SESSION_FAILED", `HTTP ${response.status}`, response.status);
  } finally {
    clearTimeout(timer);
    for (const item of active) item.removeEventListener("abort", stop);
  }
}

type Dial = {
  relayOrigin: string;
  machineId: string;
  bearer: string;
  path: string;
  route: Parameters<typeof dialRelay>[0]["route"];
  signal: AbortSignal;
};

const dial = (ports: ProxyPorts, { relayOrigin, machineId, bearer, path, route, signal }: Dial): Promise<{ origin: string; sessionId: string }> =>
  dialRelay({
    relayOrigin,
    machineId,
    route,
    async allocate(origin, attempt) {
      const answer = await json(
        ports,
        `${origin}${path}`,
        { method: "POST", headers: { "Content-Type": "application/json", Authorization: `Bearer ${bearer}` }, body: JSON.stringify({ machineId }) },
        attempt,
        signal,
      );
      const sessionId = isRecord(answer) ? word(answer.sessionId) : undefined;
      if (!sessionId) throw new ConnectionError("ALLOCATE_SESSION_FAILED", "the relay gave no session");
      // The rest of the answer names the home relay, which dialRelay reads.
      return { ...(answer as object), sessionId };
    },
    open: (origin, sessionId) => {
      signal.throwIfAborted();
      return { origin, sessionId };
    },
  });

async function toAccountComputer(ports: ProxyPorts, machineId: string, signal: AbortSignal): Promise<ProxyRoute> {
  const session = ports.session();
  const origin = session && normalizeAccountOrigin(session.origin);
  if (!session || !origin) throw new ConnectionError("UNAUTHORIZED", "no account session", 401);
  const list = await json(ports, `${origin}${MACHINES}`, { headers: { Authorization: `Bearer ${session.token}` } }, signal);
  const row = Array.isArray(list) ? list.filter(isRecord).find((machine) => machine.machineId === machineId) : undefined;
  const key = word(row?.attachPublicKey);
  const epoch = word(row?.enrollmentEpoch);
  if (!row || !key || !epoch) throw unavailable("the account service did not name the computer's key");
  const opened = await dial(ports, { relayOrigin: origin, machineId, bearer: session.token, path: ALLOCATE, route: accountHomeRelayRoute(origin, machineId), signal });
  // A computer's own relay serves the session unless its home relay gave it.
  const relayOrigin = opened.origin === origin ? (normalizeAccountOrigin(row.relayOrigin) ?? origin) : opened.origin;
  return { machineId, sessionId: opened.sessionId, enrollmentEpoch: epoch, pinnedMachineAttachPublicKey: key, relayOrigin, directWsUrl: undefined };
}

/** The address that worked last is stored only after the first direct connection, so a screen can hold a computer without one. */
function addressOn({ lastRoute, hints }: PairedComputer, route: "lan" | "tailscale"): string | undefined {
  if (lastRoute?.kind === route) return lastRoute.url;
  const [best] = hints.filter((hint) => hint.type === route).sort((a, b) => b.priority - a.priority);
  return best?.url;
}

async function toPairedComputer(ports: ProxyPorts, computer: PairedComputer, route: Route, signal: AbortSignal): Promise<ProxyRoute> {
  const { machineId, attachPublicKey, enrollmentEpoch } = computer;
  if (!attachPublicKey || !enrollmentEpoch) throw new ConnectionError("REPAIR_REQUIRED", "the stored pairing has no key for this computer");
  const pinned = { machineId, enrollmentEpoch, pinnedMachineAttachPublicKey: attachPublicKey };
  const relayOrigin = normalizeAccountOrigin(computer.relayOrigin) ?? undefined;
  const direct = route === "lan" || route === "tailscale" ? addressOn(computer, route) : undefined;
  if (direct) return { ...pinned, sessionId: "direct", relayOrigin, directWsUrl: direct.replace(/^http/, "ws") };
  if (!relayOrigin) throw unavailable("the computer has neither a direct address nor a relay");
  let home: HomeRelay | null = homeRelayOf(computer, relayOrigin);
  const opened = await dial(ports, {
    relayOrigin,
    machineId,
    bearer: computer.deviceToken,
    path: `${ALLOCATE}?e2e=1`,
    route: { current: () => home, answered: (next) => void (home = next) },
    signal,
  });
  return { ...pinned, sessionId: opened.sessionId, relayOrigin: opened.origin, directWsUrl: undefined };
}

/** Direct while the connection itself is direct, else over a new relay session. */
export const proxyRouteTo = (ports: ProxyPorts, target: Target, route: Route, signal: AbortSignal): Promise<ProxyRoute> =>
  target.kind === "account" ? toAccountComputer(ports, target.machineId, signal) : toPairedComputer(ports, target.computer, route, signal);
