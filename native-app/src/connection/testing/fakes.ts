import { setImmediate } from "node:timers";

import { manualClock } from "../../../../packages/remote-core/test/manualClock";
import type { AccountSession, AppStatePort, HostMemory, LiveConnection, NetworkPort, PhoneAccess, ResponseLike, Route, SocketLike, TransportPreference } from "../types";

export { manualClock };

/** Runs everything that waits on promises alone. Time stands still: only `clock.advance` moves it. */
export const settle = () => new Promise<void>((resolve) => setImmediate(resolve));

export function fakeNetwork() {
  const listeners = new Set<(change: { online: boolean; moved: boolean }) => void>();
  let online = true;
  const port: NetworkPort = {
    online: () => online,
    subscribe(listener) {
      listeners.add(listener);
      return () => void listeners.delete(listener);
    },
  };
  return {
    port,
    change(next: boolean, moved = false) {
      online = next;
      for (const listener of [...listeners]) listener({ online, moved });
    },
  };
}

export function fakeApp() {
  const listeners = new Set<(visible: boolean) => void>();
  let visible = true;
  const port: AppStatePort = {
    visible: () => visible,
    subscribe(listener) {
      listeners.add(listener);
      return () => void listeners.delete(listener);
    },
  };
  return {
    port,
    show(next: boolean) {
      visible = next;
      for (const listener of [...listeners]) listener(next);
    },
  };
}

export const SESSION: AccountSession = { origin: "https://relay.test", token: "account-1", deviceName: "Phone", installationId: "install-1" };

/** The seam of plan todo 5, in memory. */
export function fakeAccess(start: { session?: AccountSession | null; identity?: "importing" | "ready" } = {}) {
  const listeners = new Set<() => void>();
  let session = start.session === undefined ? SESSION : start.session;
  let identity = start.identity ?? "ready";
  const ended: AccountSession[] = [];
  const tell = () => {
    for (const listener of [...listeners]) listener();
  };
  const port: PhoneAccess = {
    session: () => session,
    attachIdentity: () => identity,
    sessionEnded(over) {
      ended.push(over);
      if (session?.token !== over.token) return;
      session = null;
      tell();
    },
    subscribe(listener) {
      listeners.add(listener);
      return () => void listeners.delete(listener);
    },
  };
  return {
    port,
    ended,
    signIn(next: AccountSession | null) {
      session = next;
      tell();
    },
    identityReady(ready = true) {
      identity = ready ? "ready" : "importing";
      tell();
    },
  };
}

/** What the phone keeps about its computers, in memory, with every call it got. */
export function fakeHosts() {
  const transports = new Map<string, TransportPreference>();
  const calls: unknown[][] = [];
  let directPath = true;
  let storing: Promise<void> = Promise.resolve();
  const note = (...call: unknown[]) => void calls.push(call);
  const port: HostMemory = {
    replaceHints: (...call) => note("hints", ...call),
    rememberRoute: (...call) => note("route", ...call),
    rememberHome: (...call) => note("home", ...call),
    replaceToken(...call) {
      note("token", ...call);
      return storing;
    },
    transport: (hostId) => transports.get(hostId) ?? "auto",
    setTransport: (hostId, next) => void transports.set(hostId, next),
    directPath: () => directPath,
    setDirectPath: (next) => void (directPath = next),
  };
  return { port, of: (kind: string) => calls.filter(([name]) => name === kind).map((call) => call.slice(1)), storeTokens: (next: Promise<void>) => void (storing = next) };
}

export class FakeSocket implements SocketLike {
  readyState = 1;
  readonly sent: string[] = [];
  onmessage: SocketLike["onmessage"] = null;
  onclose: SocketLike["onclose"] = null;
  constructor(readonly path: string) {}
  /** As a computer does, it takes keys as bytes and control messages as JSON text. */
  send(data: Uint8Array | string) {
    if (typeof data === "string") JSON.parse(data);
    this.sent.push(typeof data === "string" ? data : new TextDecoder().decode(data));
  }
  close(code = 1000, reason = "") {
    this.end(code, reason);
  }
  end(code = 1006, reason = "") {
    if (this.readyState === 3) return;
    this.readyState = 3;
    this.onclose?.({ code, reason, wasClean: code === 1000 });
  }
  say(message: object | string) {
    this.onmessage?.({ data: typeof message === "string" ? message : JSON.stringify(message) });
  }
}

/** One open connection whose answers the test decides. */
export function fakeConnection() {
  const sockets: FakeSocket[] = [];
  const probes: ((answer: "alive" | "dead" | "refused") => void)[] = [];
  const routeListeners = new Set<(route: Route) => void>();
  let end!: () => void;
  let refuse: unknown = null;
  const closed = new Promise<void>((resolve) => {
    end = resolve;
  });
  const connection = {
    route: "relay" as Route,
    closes: 0,
    fetch: async (): Promise<ResponseLike> => ({ status: 200, headers: {}, body: new Uint8Array() }),
    async openSocket(path: string) {
      if (refuse) throw refuse;
      const socket = new FakeSocket(path);
      sockets.push(socket);
      return socket;
    },
    probe: () => new Promise<"alive" | "dead" | "refused">((resolve) => void probes.push(resolve)),
    onRoute(listener: (route: Route) => void) {
      routeListeners.add(listener);
      return () => void routeListeners.delete(listener);
    },
    closed,
    close() {
      connection.closes += 1;
      end();
    },
  } satisfies LiveConnection & { closes: number };
  return {
    connection,
    sockets,
    probes,
    /** The connection ends without anyone here asking for it. */
    drop: () => end(),
    refuseSockets: (error: unknown) => void (refuse = error),
  };
}

export function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (error: unknown) => void;
  const promise = new Promise<T>((yes, no) => {
    resolve = yes;
    reject = no;
  });
  return { promise, resolve, reject };
}
