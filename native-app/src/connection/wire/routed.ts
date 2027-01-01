// One computer behind a relay path and a direct path: which of the two carries a request, and the
// move between them. Requests and sockets are never replayed; a socket that ends is opened again
// by its owner, who knows where to continue.
import { createDirectUpgradeController, DIRECT_RELAY_STANDBY_MS, type DirectLink, type DirectWebRtcCapabilities } from "../../../../packages/remote-core/src/directPathUpgrade";
import type { ClockPort } from "../../../../packages/remote-core/src/ports";
import type { RelayE2EConnection } from "../../../../packages/remote-core/src/relayE2E";
import type { TunnelTransport, TunnelWebSocket } from "../../../../packages/remote-core/src/tunnel";

import { ConnectionError } from "../faults";
import type { LiveConnection, RequestOptions, Route } from "../types";

/** Like the current app: a terminal moves to the new path by opening its socket again. */
export const ROUTE_SWITCH_CODE = 1012;
export const ROUTE_SWITCH_REASON = "ROUTE_SWITCH";
export const PROBE_TIMEOUT_MS = 5_000;
const TERMINAL_PREFIX = "/api/v1/terminal/";
const PROBE_PATH = "/api/v1/capabilities";

/** A direct path that is open and has proven the pinned key. */
export interface DirectRoute extends DirectLink {
  readonly route: Exclude<Route, "relay">;
}

export interface RoutedParams {
  machineId: string;
  deviceToken: string;
  /** Opens the encrypted relay path; null when this computer must not use a relay. */
  openRelay: (() => RelayE2EConnection) | null;
  /** A relay path that is open already. */
  relay?: RelayE2EConnection;
  direct?: {
    enabled(): boolean;
    readCapabilities(relay: RelayE2EConnection): Promise<DirectWebRtcCapabilities>;
    /** `relay` carries the offer, and the relay keeps the traffic until this resolves. */
    open(stunServers: readonly string[], relay: RelayE2EConnection): Promise<DirectRoute>;
  };
  /** A direct path that is already open; it is used before the relay is dialed. */
  initial?: DirectRoute;
  clock: ClockPort;
  warn(message: string): void;
}

export function createRoutedConnection(params: RoutedParams): LiveConnection {
  const { clock, openRelay } = params;
  const sockets = new Map<TunnelWebSocket, { path: string; direct: boolean }>();
  const listeners = new Set<(route: Route) => void>();
  const authorization = { Authorization: `Bearer ${params.deviceToken}` };
  let relay: RelayE2EConnection | null = params.relay ?? null;
  let link: DirectRoute | null = params.initial ?? null;
  let cancelStandby: () => void = () => {};
  let inFlight = 0;
  let over = false;
  let markClosed!: () => void;
  const closed = new Promise<void>((resolve) => {
    markClosed = resolve;
  });

  const closedError = () => new ConnectionError("CONNECTION_CLOSED", "the connection was closed");
  const currentRelay = (): RelayE2EConnection => {
    if (over || !openRelay) throw closedError();
    relay ??= openRelay();
    return relay;
  };
  const carrier = (): Pick<TunnelTransport, "fetchLike"> => {
    if (over) throw closedError();
    return link ? link.transport : currentRelay();
  };
  const routeNow = (): Route => link?.route ?? "relay";

  function onSwitch(next: DirectLink | null): void {
    cancelStandby();
    link = next as DirectRoute | null;
    if (!link && !openRelay) return close();
    for (const listener of [...listeners]) listener(routeNow());
    if (!link) return;
    const held = link;
    cancelStandby = clock.after(DIRECT_RELAY_STANDBY_MS, () => {
      if (link !== held) return;
      relay?.close();
      relay = null;
    });
    for (const [socket, { path, direct }] of [...sockets]) {
      if (!direct && path.startsWith(TERMINAL_PREFIX)) socket.close(ROUTE_SWITCH_CODE, ROUTE_SWITCH_REASON);
    }
  }

  const direct = params.direct;
  const controller = direct && createDirectUpgradeController(
    {
      machineId: params.machineId,
      enabled: () => direct.enabled(),
      readCapabilities: async () => direct.readCapabilities(currentRelay()),
      openDirect: async (stunServers) => direct.open(stunServers, currentRelay()),
      onSwitch,
    },
    { clock, warn: (message) => params.warn(message) },
  );

  function close(): void {
    if (over) return;
    over = true;
    cancelStandby();
    controller?.dispose();
    for (const socket of sockets.keys()) socket.close();
    sockets.clear();
    relay?.close();
    relay = null;
    params.initial?.close();
    link = null;
    listeners.clear();
    markClosed();
  }

  async function ask(path: Pick<TunnelTransport, "fetchLike">): Promise<"alive" | "dead" | "refused"> {
    const waiting = inFlight > 0;
    try {
      const { status } = await path.fetchLike(PROBE_PATH, { headers: authorization, timeoutMs: PROBE_TIMEOUT_MS });
      return status === 401 || status === 403 ? "refused" : "alive";
    } catch (error) {
      // Requests of one path go one after the other. A check that only stood behind a long one
      // proves nothing, and ending the connection would break that transfer.
      return waiting && (error as { code?: unknown }).code === "HTTP_TIMEOUT" ? "alive" : "dead";
    }
  }

  async function request(path: string, init: RequestOptions = {}) {
    const answer = carrier().fetchLike(path, { ...init, headers: { ...init.headers, ...authorization } });
    inFlight += 1;
    try {
      return await answer;
    } finally {
      inFlight -= 1;
    }
  }

  if (link) {
    // The controller starts once this path is gone.
    const first = link;
    void first.closed.then(() => {
      if (over || link !== first) return;
      onSwitch(null);
      if (!over) controller?.start();
    });
  } else {
    controller?.start();
  }
  return {
    get route() {
      return routeNow();
    },
    fetch: request,
    async openSocket(path) {
      if (over) throw closedError();
      const through = link;
      const socket = through
        ? await through.openWebSocket(path, authorization)
        : await currentRelay().openWebSocket(path, authorization);
      if (over) {
        socket.close();
        throw closedError();
      }
      for (const known of sockets.keys()) if (known.readyState === 3) sockets.delete(known);
      // The path changed while the socket was opening: its owner asks again and gets the new one.
      if (!through && link && path.startsWith(TERMINAL_PREFIX)) {
        socket.close(ROUTE_SWITCH_CODE, ROUTE_SWITCH_REASON);
        throw new ConnectionError(ROUTE_SWITCH_REASON, "the path changed while the socket was opening");
      }
      sockets.set(socket, { path, direct: through !== null });
      return socket;
    },
    async probe() {
      const through = link;
      if (!through) return ask(currentRelay());
      const answer = await ask(through.transport);
      // A dead direct path alone is no reason to start over while the relay can carry on.
      if (answer !== "dead" || over || !openRelay) return answer;
      through.close();
      return ask(currentRelay());
    },
    onRoute(listener) {
      listeners.add(listener);
      return () => void listeners.delete(listener);
    },
    closed,
    close,
  };
}
