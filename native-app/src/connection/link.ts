import { faultOf } from "./faults";
import { initialState, step, type Effect, type LinkEvent, type LinkState } from "./machine";
import type { AccountSession, AppStatePort, Clock, Fault, LiveConnection, NetworkPort, PhoneAccess } from "./types";

export interface LinkPorts {
  clock: Clock;
  network: NetworkPort;
  app: AppStatePort;
  access: PhoneAccess;
  /** From 0 up to but not including 1, so that many links do not retry in step. */
  random(): number;
  warn(message: string): void;
}

/** Opens one connection; a rejection says why it could not. An abort closes what it had opened. */
export type Opener = (signal: AbortSignal) => Promise<LiveConnection>;

export interface Link {
  state(): LinkState;
  /** The open connection, or null while there is none. */
  connection(): LiveConnection | null;
  subscribe(listener: () => void): () => void;
  want(): void;
  release(): void;
  /** Starts again at once: the person asked. */
  restart(): void;
  /** Starts again even while an attempt runs: the route settings or the pairing changed. */
  reroute(): void;
  /** Something that uses the connection met an end it did not expect. */
  suspect(connection: LiveConnection): void;
  /** The computer refused in a way that ends this connection. */
  refuse(connection: LiveConnection, fault: Fault): void;
  dispose(): void;
}

const RETRY_JITTER = 0.2;
/** Attempts in a row whose handshake is not understood before the person is told. */
const MAX_HANDSHAKES = 3;

const sameSession = (a: AccountSession | null, b: AccountSession | null) => a?.token === b?.token && a?.origin === b?.origin;

/** Runs the state machine of one computer over the ports. `usesAccount` ties it to the session. */
export function createLink(open: Opener, usesAccount: boolean, ports: LinkPorts): Link {
  const { clock, network, app, access } = ports;
  const listeners = new Set<() => void>();
  let state = initialState({
    identity: access.attachIdentity() === "ready",
    online: network.online(),
    visible: app.visible(),
  });
  let session = access.session();
  let attempt: { generation: number; abort: AbortController; connection: LiveConnection | null } | null = null;
  let stopWaiting: () => void = () => {};
  let disposed = false;
  /** Attempts in a row that ended in the handshake. */
  let handshakes = 0;

  function dispatch(event: LinkEvent): void {
    if (disposed) return;
    const before = state;
    const next = step(state, event, clock.now());
    state = next.state;
    for (const effect of next.effects) run(effect);
    if (state.phase !== before.phase) for (const listener of [...listeners]) listener();
  }

  function run(effect: Effect): void {
    switch (effect.type) {
      case "open":
        return start(effect.generation);
      case "close":
        if (attempt?.generation !== effect.generation) return;
        attempt.abort.abort();
        attempt.connection?.close();
        attempt = null;
        return;
      case "probe": {
        const { generation } = effect;
        void attempt?.connection?.probe().then(
          (answer) => {
            // An account computer is paired again by the next attempt; a stored pairing cannot be.
            if (answer === "refused" && !usesAccount) dispatch({ type: "closed", generation, fault: { code: "REPAIR_REQUIRED" } });
            else dispatch({ type: "probed", generation, alive: answer === "alive" });
          },
          () => dispatch({ type: "probed", generation, alive: false }),
        );
        return;
      }
      case "wait":
        stopWaiting = clock.after(effect.ms * (1 + RETRY_JITTER * ports.random()), () => dispatch({ type: "retryDue", generation: effect.generation }));
        return;
      case "stopWaiting":
        stopWaiting();
    }
  }

  function start(generation: number): void {
    const mine = { generation, abort: new AbortController(), connection: null as LiveConnection | null };
    attempt = mine;
    const openedFor = session;
    open(mine.abort.signal).then(
      (connection) => {
        // A late connection belongs to nobody. The computer must not keep it either.
        if (attempt !== mine) return connection.close();
        mine.connection = connection;
        handshakes = 0;
        void connection.closed.then(() => dispatch({ type: "closed", generation }));
        dispatch({ type: "opened", generation });
      },
      (error: unknown) => {
        if (attempt !== mine) return;
        // Once may be a damaged answer. Again and again, the two do not understand each other.
        handshakes = (error as { code?: unknown } | null)?.code === "HANDSHAKE_FAILED" ? handshakes + 1 : 0;
        const fault = handshakes < MAX_HANDSHAKES ? faultOf(error) : ({ code: "UPDATE_REQUIRED" } as const);
        if (fault.code === "UPDATE_REQUIRED") handshakes = 0;
        ports.warn(`connection attempt ${generation} failed: ${describe(error)}`);
        dispatch({ type: "failed", generation, fault });
        if (usesAccount && fault.code === "UNAUTHORIZED" && openedFor) access.sessionEnded(openedFor);
      },
    );
  }

  const stops = [
    network.subscribe((change) => dispatch({ type: "network", ...change })),
    app.subscribe((visible) => dispatch({ type: "visible", visible })),
    access.subscribe(() => {
      const now = access.session();
      // Nothing opened for one account may serve another.
      if (usesAccount && !sameSession(session, now)) {
        session = now;
        const { phase } = state;
        // The link whose refusal ended the session has said so already.
        const told = !now && phase.name === "stopped" && phase.fault.code === "UNAUTHORIZED";
        if (state.wanted && !told) {
          dispatch({ type: "release" });
          dispatch({ type: "want" });
        }
      }
      session = now;
      const ready = access.attachIdentity() === "ready";
      if (ready !== state.identity) dispatch({ type: "identity", ready });
    }),
  ];

  const currentGeneration = (connection: LiveConnection) =>
    attempt?.connection === connection ? attempt.generation : -1;

  return {
    state: () => state,
    connection: () => (state.phase.name === "connected" || state.phase.name === "checking" ? (attempt?.connection ?? null) : null),
    subscribe(listener) {
      listeners.add(listener);
      return () => void listeners.delete(listener);
    },
    want: () => dispatch({ type: "want" }),
    release: () => dispatch({ type: "release" }),
    restart: () => dispatch({ type: "restart" }),
    reroute: () => dispatch({ type: "reroute" }),
    suspect: (connection) => dispatch({ type: "suspect", generation: currentGeneration(connection) }),
    refuse: (connection, fault) => dispatch({ type: "closed", generation: currentGeneration(connection), fault }),
    dispose() {
      dispatch({ type: "release" });
      disposed = true;
      for (const stop of stops) stop();
      listeners.clear();
    },
  };
}

/** The codes of an error for the log: never its message, which may name hosts or people. */
function describe(error: unknown): string {
  const { code, status } = (error ?? {}) as { code?: unknown; status?: unknown };
  return `${typeof code === "string" ? code : error instanceof Error ? error.name : "unknown"}${typeof status === "number" ? ` ${status}` : ""}`;
}
