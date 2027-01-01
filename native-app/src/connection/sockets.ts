// A WebSocket to one computer that is opened again after every end, whichever path carries it.
import type { Link } from "./link";
import { RETRY_AFTER_MAX_MS } from "./machine";
import type { AppStatePort, Clock, NetworkPort, SocketLike } from "./types";

export const HANDSHAKE_MS = 10_000;
/** After this long in the background the phone may hold a socket that is dead and looks open. */
export const HIDDEN_REPLACE_MS = 30_000;
const ROUTE_SWITCH = 1012;

export interface SocketPorts {
  clock: Clock;
  app: AppStatePort;
  network: NetworkPort;
  /** From 0 up to but not including 1. */
  random(): number;
}

export type SocketState =
  | { name: "waiting" }
  | { name: "opening" }
  | { name: "ready" }
  | { name: "retrying"; attempt: number }
  | { name: "stopped"; code: string };

/** Why a socket ended or was not opened. */
export interface SocketEnd {
  code?: string;
  status?: number;
  retryAfterSeconds?: number;
}

export interface SocketOptions {
  /** Asked before every dial. */
  path(): string;
  onOpen?(socket: SocketLike): void;
  /** `ready` says that the computer serves this socket now, which also ends the backoff. */
  onMessage(data: Uint8Array | string, ready: () => void): void;
  onState(state: SocketState): void;
  onEnd?(): void;
  /** The code to stop with, or null to try again. */
  stopsWith(end: SocketEnd): string | null;
  delayMs(attempt: number): number;
  readyOnOpen: boolean;
}

export interface ResumingSocket {
  state(): SocketState;
  /** The socket that is ready, or null. */
  socket(): SocketLike | null;
  /** Opens again at once, also after a stop. */
  restart(): void;
  close(): void;
}

/**
 * Keeps one socket open over `link`. Only its newest socket is heard: an answer or a close of an
 * older one changes nothing.
 */
export function createResumingSocket(link: Link, options: SocketOptions, ports: SocketPorts): ResumingSocket {
  const { clock, app, network } = ports;
  let state: SocketState = { name: "waiting" };
  let generation = 0;
  let attempt = 0;
  /** The computer or a relay asked for no attempt before this time. */
  let notBefore = 0;
  let current: SocketLike | null = null;
  let carrier = link.connection();
  let cancelTimer: () => void = () => {};
  let cancelHidden: () => void = () => {};
  let hiddenAt: number | null = app.visible() ? null : clock.now();
  let over = false;

  const enter = (next: SocketState) => {
    state = next;
    options.onState(next);
  };

  /** Ends the socket in use. What it still says is no longer heard. */
  function drop(): void {
    generation += 1;
    cancelTimer();
    const socket = current;
    current = null;
    if (!socket) return;
    socket.onmessage = null;
    socket.onclose = null;
    socket.close();
    options.onEnd?.();
  }

  function dial(): void {
    drop();
    if (over) return;
    carrier = link.connection();
    const connection = carrier;
    if (!connection || !app.visible()) return enter({ name: "waiting" });
    const early = notBefore - clock.now();
    if (early > 0) {
      enter({ name: "retrying", attempt });
      cancelTimer = clock.after(early, dial);
      return;
    }
    const mine = generation;
    enter({ name: "opening" });
    cancelTimer = clock.after(HANDSHAKE_MS, () => ended({ code: "HANDSHAKE_TIMEOUT" }));
    const ready = () => {
      if (mine !== generation || state.name === "ready") return;
      cancelTimer();
      attempt = 0;
      enter({ name: "ready" });
    };
    connection.openSocket(options.path()).then(
      (socket) => {
        if (mine !== generation) return socket.close();
        current = socket;
        options.onOpen?.(socket);
        if (options.readyOnOpen) ready();
        socket.onmessage = ({ data }) => {
          if (mine === generation) options.onMessage(data, ready);
        };
        socket.onclose = ({ code, reason }) => {
          if (mine !== generation) return;
          if (code === ROUTE_SWITCH) return dial();
          ended({ code: reason || undefined });
        };
      },
      (error: unknown) => {
        if (mine !== generation) return;
        const { code, status, retryAfterSeconds } = (error ?? {}) as Record<string, unknown>;
        ended({
          code: typeof code === "string" ? code : undefined,
          status: typeof status === "number" ? status : undefined,
          retryAfterSeconds: typeof retryAfterSeconds === "number" && retryAfterSeconds > 0 ? Math.min(retryAfterSeconds, RETRY_AFTER_MAX_MS / 1000) : undefined,
        });
      },
    );
  }

  function ended(end: SocketEnd): void {
    const connection = carrier;
    drop();
    if (end.code === "ROUTE_SWITCH") return dial();
    const stop = options.stopsWith(end);
    if (stop) {
      enter({ name: "stopped", code: stop });
    } else {
      const asked = (end.retryAfterSeconds ?? 0) * 1000;
      if (asked > 0) notBefore = clock.now() + asked;
      const wait = Math.max(options.delayMs(attempt), asked);
      attempt += 1;
      enter({ name: "retrying", attempt });
      cancelTimer = clock.after(wait, dial);
    }
    // The socket may have ended because the computer cannot be reached; the link finds out.
    if (connection) link.suspect(connection);
  }

  function again(): void {
    attempt = 0;
    if (state.name !== "stopped") dial();
  }

  const stops = [
    link.subscribe(() => {
      const next = link.connection();
      if (next && next !== carrier) {
        // A new connection may follow a new pairing, so an earlier refusal says nothing about it.
        attempt = 0;
        dial();
      } else if (next !== carrier || (next && state.name === "waiting")) again();
    }),
    app.subscribe((visible) => {
      if (!visible) {
        if (hiddenAt !== null) return;
        hiddenAt = clock.now();
        // A phone left in a pocket holds no sockets. A system that suspends the app skips this
        // timer, and the return below replaces the socket instead.
        cancelHidden = clock.after(HIDDEN_REPLACE_MS, () => {
          if (state.name === "stopped") return;
          drop();
          enter({ name: "waiting" });
        });
        return;
      }
      cancelHidden();
      const away = hiddenAt === null ? 0 : clock.now() - hiddenAt;
      hiddenAt = null;
      if (away >= HIDDEN_REPLACE_MS || state.name === "waiting" || state.name === "retrying") again();
    }),
    network.subscribe(({ online }) => {
      if (online) again();
    }),
  ];

  dial();
  return {
    state: () => state,
    socket: () => (state.name === "ready" && current?.readyState === 1 ? current : null),
    restart() {
      attempt = 0;
      notBefore = 0;
      dial();
    },
    close() {
      over = true;
      for (const stop of stops) stop();
      cancelHidden();
      drop();
    },
  };
}

/** Refusals of the events socket that asking again cannot change. */
const LASTING = new Set([
  "UNAUTHORIZED", "FORBIDDEN", "MACHINE_KEY_CHANGED", "REPAIR_REQUIRED", "DEVICE_REVOKED", "E2E_REQUIRED", "E2E_UNSUPPORTED",
  "DAEMON_UPDATE_REQUIRED", "DAEMON_UPGRADE_REQUIRED", "UPDATE_REQUIRED", "UNSUPPORTED", "HOST_UNKNOWN", "MISSING_MACHINE", "PLAN_LIMIT",
]);

/** The computer's event stream. `onMissed` runs after each opening: events may have been missed. */
export function createEventsSocket(
  link: Link,
  handlers: { onEvent(data: string): void; onMissed(): void; onState?(state: SocketState): void },
  ports: SocketPorts,
): ResumingSocket {
  return createResumingSocket(
    link,
    {
      path: () => "/api/v1/events",
      readyOnOpen: true,
      onOpen: () => handlers.onMissed(),
      onMessage: (data) => {
        if (typeof data === "string") handlers.onEvent(data);
      },
      onState: (state) => handlers.onState?.(state),
      stopsWith: ({ code, status }) => {
        if (status === 401 || status === 403) return "UNAUTHORIZED";
        return code && LASTING.has(code) ? code : null;
      },
      delayMs: (attempt) => Math.min(10_000, 1_000 * 2 ** Math.min(attempt, 4)) * (1 - 0.5 * ports.random()),
    },
    ports,
  );
}
