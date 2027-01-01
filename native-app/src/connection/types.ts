// What the connection layer needs from the rest of the app. Nothing here names packages/remote-core,
// so screens can use these types under the app's stricter tsconfig.

/** Whether the phone has a network, and when the path under open connections changed. */
export interface NetworkPort {
  online(): boolean;
  /** `moved` is true when the phone is on another network now, such as cellular after Wi-Fi. */
  subscribe(listener: (change: { online: boolean; moved: boolean }) => void): () => void;
}

/** Whether the app is on screen. */
export interface AppStatePort {
  visible(): boolean;
  subscribe(listener: (visible: boolean) => void): () => void;
}

export interface Clock {
  now(): number;
  after(ms: number, callback: () => void): () => void;
  every(ms: number, callback: () => void): () => void;
}

export interface AccountSession {
  /** The https origin of the account service, which is also the canonical relay. */
  origin: string;
  token: string;
  /** Names this phone in the computer's list of devices. */
  deviceName: string;
  installationId: string;
}

/**
 * Everything this layer takes from the stored state of the phone (plan todo 5). It reads and writes
 * no storage itself.
 *
 * `attachIdentity` guards every call into the Rust core: a core without an imported identity
 * makes a new one, and then every computer that is already paired refuses this phone. So no call
 * is made before it says "ready".
 *
 * Machine pins are not here: the pin file of the Rust core is the only place that decides. Before
 * "ready" the import also adds the pins of the old app to that file.
 */
export interface PhoneAccess {
  session(): AccountSession | null;
  attachIdentity(): "importing" | "ready";
  /** The account service no longer accepts this session: sign out and say so. */
  sessionEnded(session: AccountSession): void;
  /** Called after any of the answers above changed. */
  subscribe(listener: () => void): () => void;
}

export type TransportPreference = "auto" | "relay" | "direct";

export interface RoutePreferences {
  transport: TransportPreference;
  /** The "Direct connection" setting, for the WebRTC path of account computers. */
  directPath: boolean;
}

export interface RouteHint {
  type: "lan" | "tailscale" | "relay";
  url: string;
  priority: number;
}

/** The stored record of a computer paired without the account. A copy, never written here. */
export interface PairedComputer {
  hostId: string;
  machineId: string;
  deviceToken: string;
  relayOrigin?: string;
  /** The home relay and its epoch, as the canonical relay named them last. */
  homeOrigin?: string;
  routeEpoch?: number;
  attachPublicKey?: string;
  enrollmentEpoch?: string;
  hints: readonly RouteHint[];
  /** The address that worked last. */
  lastRoute?: ProvenAddress;
}

export interface ProvenAddress {
  kind: "lan" | "tailscale";
  url: string;
  rttMs: number;
  /** When it proved the key, in milliseconds since 1970. */
  at: number;
}

/**
 * What is kept about single computers between runs (plan todo 5). `hostId` is the record of a
 * paired computer; an account computer is named by its machine id.
 */
export interface HostMemory {
  replaceHints(hostId: string, hints: RouteHint[]): void;
  rememberRoute(hostId: string, route: ProvenAddress): void;
  /** Null clears it: the canonical relay no longer names a home. */
  rememberHome(hostId: string, home: { homeOrigin: string; routeEpoch: number } | null): void;
  /** Resolves once `fresh` is stored in place of `previous`; it rejects when it is not. */
  replaceToken(hostId: string, previous: string, fresh: string): Promise<void>;
  transport(hostId: string): TransportPreference;
  setTransport(hostId: string, next: TransportPreference): void;
  directPath(): boolean;
  setDirectPath(next: boolean): void;
}

/** The last session of the account. All names are null after it was cleared. */
export interface ContinuityPointer {
  machineId: string | null;
  workspaceId: string | null;
  worktreeSlug: string | null;
  sessionId: string | null;
  revision: number;
}

export interface SessionTarget {
  machineId: string;
  workspaceId: string;
  worktreeSlug: string | null;
  sessionId: string;
}

/** The computer a connection is for. `name` is what people call it. */
export type Target =
  | { kind: "account"; machineId: string; name: string }
  | { kind: "paired"; computer: PairedComputer; name: string };

export type Route = "relay" | "lan" | "tailscale" | "webrtc";

/** One reason a computer cannot be reached. Raw errors stay in the code that caught them. */
export type FaultCode =
  | "UNAUTHORIZED"
  | "MACHINE_KEY_CHANGED"
  | "ACCOUNT_MISMATCH"
  | "REPAIR_REQUIRED"
  /** The phone could not read its own key or its pins. The pairing is as good as before. */
  | "ATTACH_STORE_FAILED"
  | "UPDATE_REQUIRED"
  | "RATE_LIMITED"
  | "DIRECT_ROUTE_UNAVAILABLE"
  | "PLAN_LIMIT"
  | "MISSING_MACHINE"
  | "TRANSPORT_ERROR"
  | "MACHINE_OFFLINE";

export interface Fault {
  code: FaultCode;
  /** The server's `Retry-After`. */
  retryAfterSeconds?: number;
  /** With PLAN_LIMIT, as far as the service said it. */
  plan?: PlanLimit;
}

/** Why the plan of an account stops its connections. Times are seconds since 1970. */
export interface PlanLimit {
  /** The service stopped the account, which is more than having too many computers. */
  suspended: boolean;
  plan?: string;
  limit?: number;
  used?: number;
  graceEndsAt?: number;
  stoppedAt?: number;
}

export interface ResponseLike {
  status: number;
  headers: Record<string, string>;
  body: Uint8Array;
}

export interface RequestOptions {
  method?: string;
  headers?: Record<string, string>;
  body?: Uint8Array | string;
  signal?: AbortSignal;
  timeoutMs?: number;
}

export interface SocketLike {
  send(data: Uint8Array | string): void;
  close(code?: number, reason?: string): void;
  readonly readyState: number;
  onmessage: ((event: { data: Uint8Array | string }) => void) | null;
  onclose: ((event: { code: number; reason: string; wasClean: boolean }) => void) | null;
}

/** An open connection to one computer. Which path carries it may change while it lives. */
export interface LiveConnection {
  readonly route: Route;
  /**
   * One request with this phone's credential. It is sent at most once: a request that fails may
   * have reached the computer, and only its caller knows whether to ask again.
   */
  fetch(path: string, init?: RequestOptions): Promise<ResponseLike>;
  openSocket(path: string): Promise<SocketLike>;
  /** Asks the computer something small. "refused" means it no longer accepts this phone's token. */
  probe(): Promise<"alive" | "dead" | "refused">;
  onRoute(listener: (route: Route) => void): () => void;
  /** Resolves when no path is left, and when `close` was called. */
  readonly closed: Promise<void>;
  close(): void;
}
