// One computer behind a relay path and a direct path: which of the two carries a request, and the
// move between them. Requests and sockets are never replayed; a socket that ends is opened again
// by its owner, who knows where to continue.
import { createDirectUpgradeController, DIRECT_RELAY_STANDBY_MS, type DirectLink, type DirectWebRtcCapabilities } from "../../../../packages/remote-core/src/directPathUpgrade";
import type { ClockPort } from "../../../../packages/remote-core/src/ports";
import type { RelayE2EConnection } from "../../../../packages/remote-core/src/relayE2E";
import type { TunnelTransport, TunnelWebSocket } from "../../../../packages/remote-core/src/tunnel";

import { ConnectionError } from "../faults";
import type { RelayPath } from "./ports";
import type { LiveConnection, RequestOptions, Route } from "../types";

/** Like the current app: a terminal moves to the new path by opening its socket again. */
export const ROUTE_SWITCH_CODE = 1012;
export const ROUTE_SWITCH_REASON = "ROUTE_SWITCH";
const ROTATED_TOKEN_HEADER = "x-ferryx-rotated-token";
export const PROBE_TIMEOUT_MS = 5_000;
const TERMINAL_PREFIX = "/api/v1/terminal/";
/** Open to paired phones only, so its answer also says whether this phone is still one. */
export const PROBE_PATH = "/api/v1/capabilities";

/** A direct path that is open and has proven the pinned key. */
export interface DirectRoute extends DirectLink {
  readonly route: Exclude<Route, "relay">;
}

export interface RoutedParams {
  machineId: string;
  deviceToken: string;
  /** Keeps the token that replaces `previous`. The old one is used until this resolves. */
  replaceToken(previous: string, fresh: string): Promise<void>;
  visible(): boolean;
  /** Opens the encrypted relay path; null when this computer must not use a relay. */
  openRelay: (() => RelayPath) | null;
  /** A relay path that is open already. */
  relay?: RelayPath;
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
  let deviceToken = params.deviceToken;
  const authorization = () => ({ Authorization: `Bearer ${deviceToken}` });
  let relay: RelayPath | null = null;
  let link: DirectRoute | null = params.initial ?? null;
  let cancelStandby: () => void = () => {};
  let inFlight = 0;
  let over = false;
  let markClosed!: () => void;
  const closed = new Promise<void>((resolve) => {
    markClosed = resolve;
  });

  const closedError = () => new ConnectionError("CONNECTION_CLOSED", "the connection was closed");
  const use = (path: RelayPath): RelayPath => {
    path.onBroken = () => void checkRelay();
    relay = path;
    return path;
  };
  const currentRelay = (): RelayPath => {
    if (over || !openRelay) throw closedError();
    return relay ?? use(openRelay());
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

  let checking = false;
  /**
   * A relay also ends single tunnels, and the next request gets a new one. Only when that does not
   * work either is the connection gone. A hidden app checks when it returns.
   */
  async function checkRelay(): Promise<void> {
    if (over || link || checking || !params.visible()) return;
    checking = true;
    const answer = await ask(currentRelay());
    checking = false;
    if (answer !== "alive" && !over && !link) close();
  }

  let replacing = false;
  /** A computer hands out a new token before the old one expires. */
  function noteToken(path: string, headers: Readonly<Record<string, string>>): void {
    if (path !== PROBE_PATH || replacing) return;
    const name = Object.keys(headers).find((key) => key.toLowerCase() === ROTATED_TOKEN_HEADER);
    const fresh = name && headers[name]?.trim();
    const previous = deviceToken;
    if (!fresh || fresh === previous) return;
    replacing = true;
    params.replaceToken(previous, fresh).then(
      () => {
        replacing = false;
        deviceToken = fresh;
      },
      () => {
        replacing = false;
        params.warn("the new device token could not be stored; the old one stays in use");
      },
    );
  }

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
      const { status, headers } = await path.fetchLike(PROBE_PATH, { headers: authorization(), timeoutMs: PROBE_TIMEOUT_MS });
      noteToken(PROBE_PATH, headers);
      return status === 401 || status === 403 ? "refused" : "alive";
    } catch (error) {
      // Requests of one path go one after the other. A check that only stood behind a long one
      // proves nothing, and ending the connection would break that transfer.
      return waiting && (error as { code?: unknown }).code === "HTTP_TIMEOUT" ? "alive" : "dead";
    }
  }

  async function request(path: string, init: RequestOptions = {}) {
    const answer = carrier().fetchLike(path, { ...init, headers: { ...init.headers, ...authorization() } });
    inFlight += 1;
    try {
      const response = await answer;
      noteToken(path, response.headers);
      return response;
    } finally {
      inFlight -= 1;
    }
  }

  if (params.relay) use(params.relay);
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
        ? await through.openWebSocket(path, authorization())
        : await currentRelay().openWebSocket(path, authorization());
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
