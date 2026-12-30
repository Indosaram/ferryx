import { isTauri } from "@tauri-apps/api/core";
import {
  defaultTransportPreference,
  detectDirectRuntime,
  isTransportPreference,
  normalizeAuthenticatedDirectOrigin,
  normalizeDirectCandidateOrigin,
  sanitizePublishedOrigins,
  type CachedDirectRoute,
  type CandidateEndpoint,
  type DirectRuntime,
  type PublishedOriginRecord,
  type TransportPreference,
} from "../lib/directPathUpgrade";
import { homeRelayOf, nextHomeRelay, type HomeRelay, type HomeRelayFields, type HomeRelayRoute } from "../lib/homeRelay";
import {
  readRemoteDirectCandidatesItem,
  remoteDirectCandidatesStorageKey,
} from "../lib/storageKeys";

export type TransportType = "tailscale" | "mdns" | "sshTunnel" | "relay";
export type HostAuthStatus = "paired" | "unpaired" | "needsMachineGrant" | "revoked" | "unknown";

/** The home fields change only through {@link setHostHomeRelay}. */
export interface HostEndpoint extends HomeRelayFields {
  hostId: string;
  name: string;
  address: string;
  transport: TransportType;
  latencyMs?: number;
  authStatus: HostAuthStatus;
  online: boolean;
  machineId?: string;
  displayName?: string;
  relayOrigin?: string;
  /** Browser mirror only; never present in desktop state. */
  deviceToken?: string | null;
  generation?: string;
  grantScope?: "mirror" | "machine";
  lastSeenAt?: number | null;
  directHints?: CandidateEndpoint[];
  /** The machine's attach public key; with enrollmentEpoch, relay traffic can be end-to-end encrypted. */
  attachPublicKey?: string;
  enrollmentEpoch?: string;
  sshHostId?: string | null;
  sshAliasHostIds?: string[];
  publishedOrigins?: { kind: string; origin: string; observedAt: number }[];
  /** Explicit per-host transport mode; absent means the runtime default (see `getHostTransportPreference`). */
  transportPreference?: TransportPreference;
  /** The last route that passed the authenticated Noise IK race, tried first on the next connect. */
  cachedDirectRoute?: CachedDirectRoute;
}

export interface PairedRemoteHost {
  machineId: string;
  displayName: string;
  relayOrigin: string;
  deviceToken: string | null;
  lastSeenAt: number | null;
  directHints: CandidateEndpoint[];
  attachPublicKey?: string;
  enrollmentEpoch?: string;
}

export const REMOTE_HOST_STORAGE_KEY = "ferryx_remote_hosts";

export function remoteHostKey(relayOrigin: string, machineId: string): string {
  return `${new URL(relayOrigin).origin}/host/${encodeURIComponent(machineId)}`;
}

function normalizeHost(input: HostEndpoint | PairedRemoteHost, storage?: Storage): HostEndpoint {
  const legacy = "hostId" in input ? input : null;
  const relayOrigin = input.relayOrigin ? new URL(input.relayOrigin).origin : undefined;
  const hostId = relayOrigin && input.machineId
    ? remoteHostKey(relayOrigin, input.machineId) : legacy!.hostId;
  // Only migrate explicitly host-scoped credentials. An origin-wide token cannot
  // identify which machine on a shared relay it belongs to.
  const tokenKey = `ferryx_remote_token_${legacy?.hostId ?? hostId}`;
  const deviceToken = input.deviceToken !== undefined ? input.deviceToken : storage?.getItem(tokenKey) ?? null;
  const home = relayOrigin && legacy ? homeRelayOf(legacy, relayOrigin) : null;
  return {
    ...input,
    hostId,
    name: input.displayName ?? legacy!.name,
    address: relayOrigin ?? legacy!.address,
    transport: legacy?.transport ?? "relay",
    online: legacy?.online ?? false,
    authStatus: deviceToken ? "paired" : legacy?.authStatus ?? "unpaired",
    machineId: input.machineId ?? legacy!.hostId,
    displayName: input.displayName ?? legacy!.name,
    relayOrigin,
    deviceToken,
    lastSeenAt: input.lastSeenAt ?? null,
    directHints: input.directHints ?? [],
    attachPublicKey: input.attachPublicKey || undefined,
    enrollmentEpoch: input.enrollmentEpoch || undefined,
    homeOrigin: home?.homeOrigin,
    routeEpoch: home?.routeEpoch,
  };
}

function readInventory(storage?: Storage): RemoteHostState {
  if (!storage) return INITIAL_STATE;
  try {
    const raw = JSON.parse(storage.getItem(REMOTE_HOST_STORAGE_KEY) ?? "null");
    if (!raw) return INITIAL_STATE;
    const rows = raw.hosts ? Object.values(raw.hosts) : [raw];
    const hosts: Record<string, HostEndpoint> = {};
    let activeHostId: string | null = null;
    for (const row of rows) {
      if (!row || typeof row !== "object") continue;
      const host = row as HostEndpoint;
      if (!(typeof host.machineId === "string" && typeof host.relayOrigin === "string" && typeof host.displayName === "string")
        && !(typeof host.hostId === "string" && typeof host.name === "string" && typeof host.address === "string")) continue;
      const normalized = normalizeHost(host, storage);
      hosts[normalized.hostId] = normalized;
      if (raw.activeHostId === host.hostId || raw.activeHostId === normalized.hostId || !raw.hosts) activeHostId = normalized.hostId;
    }
    return { hosts, activeHostId, discovering: false };
  } catch (error) {
    console.warn("Unable to restore remote host inventory", error);
    return INITIAL_STATE;
  }
}

export interface RemoteHostState {
  readonly hosts: Readonly<Record<string, HostEndpoint>>;
  readonly activeHostId: string | null; // null represents local host
  readonly discovering: boolean;
  readonly migrationStatus?: "pending" | "complete";
  readonly nativeStatus?: "ready" | "unavailable";
  readonly machineFeaturesEnabled?: boolean;
}

export type RemoteHostActions = {
  setHosts: (hosts: (HostEndpoint | PairedRemoteHost)[]) => void;
  upsertHost: (host: HostEndpoint | PairedRemoteHost) => void;
  removeHost: (hostId: string) => void;
  setActiveHost: (hostId: string | null) => void;
  setDiscovering: (discovering: boolean) => void;
};

export type RemoteHostStore = RemoteHostActions & {
  getState: () => RemoteHostState;
  setState: (updater: (prev: RemoteHostState) => RemoteHostState) => void;
  subscribe: (listener: (state: RemoteHostState) => void) => () => void;
  reset: () => void;
};

const INITIAL_STATE: RemoteHostState = {
  hosts: {},
  activeHostId: null,
  discovering: false,
};

export function selectActiveHost(state: RemoteHostState): HostEndpoint | null {
  if (state.activeHostId === null) return null;
  return state.hosts[state.activeHostId] ?? null;
}

export function selectHostList(state: RemoteHostState): readonly HostEndpoint[] {
  return Object.values(state.hosts).sort((a, b) => a.name.localeCompare(b.name));
}

/**
 * Creates an isolated remote-host registry store. Switching `activeHostId` only ever changes
 * that single field — the `hosts` map (and therefore any local workspace/terminal session state
 * that lives outside this store) is left untouched, so local sessions are never dropped when the
 * user switches between hosts or back to local (`null`).
 */
export function createRemoteHostStore(
  initialState?: RemoteHostState,
  storage: Storage | undefined = typeof localStorage === "undefined" ? undefined : localStorage,
): RemoteHostStore {
  const desktop = isTauri();
  // Native inventory is the only authority. Do not even read legacy credentials here.
  let state = desktop ? INITIAL_STATE : initialState ?? readInventory(storage);
  const generations = new Map<string, bigint>();
  const forgotten = new Set<string>();

  function sanitize(host: HostEndpoint): HostEndpoint {
    return {
      hostId: host.hostId, name: host.displayName ?? host.name,
      displayName: host.displayName ?? host.name, address: host.address,
      transport: host.transport, machineId: host.machineId, relayOrigin: host.relayOrigin,
      generation: host.generation, grantScope: host.grantScope,
      authStatus: host.generation ? host.authStatus : "unknown", online: host.online,
      ...(host.sshHostId ? { sshHostId: host.sshHostId } : {}),
      ...(host.sshAliasHostIds?.length ? { sshAliasHostIds: host.sshAliasHostIds } : {}),
      ...(host.publishedOrigins?.length ? { publishedOrigins: host.publishedOrigins } : {}),
    };
  }
  const listeners = new Set<(s: RemoteHostState) => void>();

  function getState(): RemoteHostState {
    return state;
  }

  function setState(updater: (prev: RemoteHostState) => RemoteHostState): void {
    const nextState = updater(state);
    if (nextState === state) return;
    if (desktop) {
      const hosts: Record<string, HostEndpoint> = {};
      for (const input of Object.values(nextState.hosts)) {
        const host = sanitize(input);
        const generation = host.generation && /^(0|[1-9][0-9]*)$/.test(host.generation)
          ? BigInt(host.generation) : 0n;
        const previous = generations.get(host.hostId);
        if (previous !== undefined && (generation < previous || (forgotten.has(host.hostId) && generation <= previous))) {
          if (state.hosts[host.hostId]) hosts[host.hostId] = state.hosts[host.hostId];
          continue;
        }
        generations.set(host.hostId, generation);
        forgotten.delete(host.hostId);
        hosts[host.hostId] = host;
      }
      for (const id of Object.keys(state.hosts)) if (!nextState.hosts[id]) forgotten.add(id);
      state = { hosts, activeHostId: nextState.activeHostId, discovering: nextState.discovering,
        migrationStatus: nextState.migrationStatus, nativeStatus: nextState.nativeStatus,
        machineFeaturesEnabled: nextState.machineFeaturesEnabled };
    } else state = nextState;
    try {
      if (!desktop) storage?.setItem(REMOTE_HOST_STORAGE_KEY, JSON.stringify({ ...state, discovering: false }));
    } catch (error) {
      console.warn("Unable to persist remote host inventory", error);
    }
    for (const listener of listeners) {
      listener(state);
    }
  }

  function subscribe(listener: (s: RemoteHostState) => void): () => void {
    listeners.add(listener);
    return () => {
      listeners.delete(listener);
    };
  }

  function mergeHost(input: HostEndpoint | PairedRemoteHost, prev: RemoteHostState): HostEndpoint {
    if (desktop) {
      const legacy = "hostId" in input ? input : null;
      return sanitize({ hostId: "hostId" in input ? input.hostId : remoteHostKey(input.relayOrigin, input.machineId),
        name: input.displayName ?? legacy?.name ?? "", displayName: input.displayName,
        address: input.relayOrigin ?? legacy?.address ?? "", transport: legacy?.transport ?? "relay",
        machineId: input.machineId, relayOrigin: input.relayOrigin, online: legacy?.online ?? false,
        authStatus: legacy?.authStatus ?? "unknown", generation: legacy?.generation, grantScope: legacy?.grantScope,
        sshHostId: legacy?.sshHostId, sshAliasHostIds: legacy?.sshAliasHostIds, publishedOrigins: legacy?.publishedOrigins });
    }
    const host = normalizeHost(input, storage);
    const existing = prev.hosts[host.hostId];
    return normalizeHost({ ...existing, ...host,
      deviceToken: input.deviceToken === undefined ? existing?.deviceToken ?? host.deviceToken : input.deviceToken,
      directHints: input.directHints ?? existing?.directHints ?? host.directHints,
      attachPublicKey: host.attachPublicKey ?? existing?.attachPublicKey,
      enrollmentEpoch: host.enrollmentEpoch ?? existing?.enrollmentEpoch,
      homeOrigin: existing?.homeOrigin,
      routeEpoch: existing?.routeEpoch,
    });
  }

  function setHosts(hosts: (HostEndpoint | PairedRemoteHost)[]): void {
    setState((prev) => ({
      ...prev,
      // Discovery refreshes must not erase paired machines that are offline.
      hosts: {
        ...Object.fromEntries(Object.entries(prev.hosts).filter(([, host]) => desktop || host.deviceToken)),
        ...Object.fromEntries(hosts.map((input) => {
          const host = mergeHost(input, prev);
          return [host.hostId, host];
        })),
      },
    }));
  }

  function upsertHost(input: HostEndpoint | PairedRemoteHost): void {
    setState((prev) => {
      const host = mergeHost(input, prev);
      return { ...prev, hosts: { ...prev.hosts, [host.hostId]: host } };
    });
  }

  function removeHost(hostId: string): void {
    setState((prev) => {
      if (!(hostId in prev.hosts)) return prev;
      const { [hostId]: _removed, ...nextHosts } = prev.hosts;
      return {
        ...prev,
        hosts: nextHosts,
        // Dropping the currently-active remote host falls back to local rather than pointing at
        // a host that no longer exists.
        activeHostId: prev.activeHostId === hostId ? null : prev.activeHostId,
      };
    });
  }

  function setActiveHost(hostId: string | null): void {
    setState((prev) => {
      if (prev.activeHostId === hostId) return prev;
      return { ...prev, activeHostId: hostId };
    });
  }

  function setDiscovering(discovering: boolean): void {
    setState((prev) => {
      if (prev.discovering === discovering) return prev;
      return { ...prev, discovering };
    });
  }

  function reset(): void {
    setState(() => INITIAL_STATE);
  }

  return {
    getState,
    setState,
    subscribe,
    setHosts,
    upsertHost,
    removeHost,
    setActiveHost,
    setDiscovering,
    reset,
  };
}

export const remoteHostStore = createRemoteHostStore();

/** Applies the home a canonical answer named for a stored host, or its absence (see nextHomeRelay). */
export function setHostHomeRelay(hostId: string, answered: HomeRelay | null): void {
  remoteHostStore.setState((prev) => {
    const host = prev.hosts[hostId];
    if (!host?.relayOrigin) return prev;
    const home = nextHomeRelay(homeRelayOf(host, host.relayOrigin), answered);
    if (host.homeOrigin === home?.homeOrigin && host.routeEpoch === home?.routeEpoch) return prev;
    return {
      ...prev,
      hosts: { ...prev.hosts, [hostId]: { ...host, homeOrigin: home?.homeOrigin, routeEpoch: home?.routeEpoch } },
    };
  });
}

/** The saved home route of a stored host, read at every dial. */
export function hostHomeRelayRoute(hostId: string): HomeRelayRoute {
  return {
    current: () => {
      const host = remoteHostStore.getState().hosts[hostId];
      return host?.relayOrigin ? homeRelayOf(host, host.relayOrigin) : null;
    },
    answered: (home) => setHostHomeRelay(hostId, home),
  };
}

// ---------------------------------------------------------------------------------------------
// Per-host direct route record: candidates, transport preference and cached winner
// ---------------------------------------------------------------------------------------------

/** LAN beats Tailscale; the same ranking the remote app uses for its candidates. */
const DIRECT_CANDIDATE_PRIORITY = { lan: 30, tailscale: 20 } as const;

/** What `ferryx.remote.directCandidates.<hostId>` holds. A legacy value is a bare candidate array. */
export interface DirectRouteRecord {
  candidates: CandidateEndpoint[];
  transportPreference?: TransportPreference;
  cachedDirectRoute?: CachedDirectRoute;
}

type RecordStorage = Pick<Storage, "getItem" | "setItem">;

function defaultRecordStorage(): RecordStorage | null {
  return typeof localStorage === "undefined" ? null : localStorage;
}

function sanitizeCandidate(entry: unknown): CandidateEndpoint | null {
  if (!entry || typeof entry !== "object") return null;
  const { type, url } = entry as Record<string, unknown>;
  if (type !== "lan" && type !== "tailscale") return null;
  const origin = type === "lan" ? normalizeAuthenticatedDirectOrigin(url) : normalizeDirectCandidateOrigin(url);
  return origin ? { type, url: origin, priority: DIRECT_CANDIDATE_PRIORITY[type] } : null;
}

/** Drops a cached route whose origin is not a direct origin or whose numbers are not real. */
export function sanitizeCachedDirectRoute(value: unknown): CachedDirectRoute | null {
  if (!value || typeof value !== "object") return null;
  const { origin, kind, rttMs, observedAtMs } = value as Record<string, unknown>;
  const normalized = normalizeAuthenticatedDirectOrigin(origin);
  if (!normalized || typeof kind !== "string" || kind.length === 0) return null;
  if (typeof rttMs !== "number" || !Number.isFinite(rttMs) || rttMs < 0) return null;
  if (typeof observedAtMs !== "number" || !Number.isFinite(observedAtMs) || observedAtMs < 0) return null;
  return { origin: normalized, kind, rttMs, observedAtMs };
}

/** Reads a host's direct route record, falling back to the legacy per-host candidate key. */
export function readDirectRouteRecord(
  hostId: string,
  storage: RecordStorage | null = defaultRecordStorage(),
): DirectRouteRecord {
  let raw: unknown;
  try {
    raw = JSON.parse(readRemoteDirectCandidatesItem(hostId, storage) ?? "null");
  } catch {
    return { candidates: [] };
  }
  const rows = Array.isArray(raw) ? raw : (raw as { candidates?: unknown } | null)?.candidates;
  const candidates = Array.isArray(rows)
    ? rows.map(sanitizeCandidate).filter((candidate): candidate is CandidateEndpoint => candidate !== null)
    : [];
  if (Array.isArray(raw) || !raw || typeof raw !== "object") return { candidates };
  const record = raw as Record<string, unknown>;
  const transportPreference = isTransportPreference(record.transportPreference) ? record.transportPreference : undefined;
  const cachedDirectRoute = sanitizeCachedDirectRoute(record.cachedDirectRoute) ?? undefined;
  return { candidates, transportPreference, cachedDirectRoute };
}

function writeDirectRouteRecord(hostId: string, record: DirectRouteRecord, storage: RecordStorage | null): void {
  try {
    storage?.setItem(remoteDirectCandidatesStorageKey(hostId), JSON.stringify({ v: 1, ...record }));
  } catch (error) {
    console.warn("Unable to persist direct route record", error);
  }
}

export interface DirectRouteStoreOptions {
  storage?: RecordStorage | null;
  runtime?: DirectRuntime;
}

/** The host's transport mode: the stored choice in the native shell, always `relay` on the web. */
export function getHostTransportPreference(hostId: string, options: DirectRouteStoreOptions = {}): TransportPreference {
  const runtime = options.runtime ?? detectDirectRuntime();
  if (runtime !== "native-mobile") return "relay";
  const storage = options.storage === undefined ? defaultRecordStorage() : options.storage;
  return readDirectRouteRecord(hostId, storage).transportPreference ?? defaultTransportPreference(runtime);
}

/**
 * Stores the host's transport mode and returns the mode now in effect. The web/PWA runtime is
 * locked to `relay`: nothing is stored there and `relay` is returned.
 */
export function setHostTransportPreference(
  hostId: string,
  preference: TransportPreference,
  options: DirectRouteStoreOptions = {},
): TransportPreference {
  const runtime = options.runtime ?? detectDirectRuntime();
  if (runtime !== "native-mobile") return "relay";
  const storage = options.storage === undefined ? defaultRecordStorage() : options.storage;
  const record = readDirectRouteRecord(hostId, storage);
  writeDirectRouteRecord(hostId, { ...record, transportPreference: preference }, storage);
  return preference;
}

export function getCachedDirectRoute(
  hostId: string,
  storage: RecordStorage | null = defaultRecordStorage(),
): CachedDirectRoute | null {
  return readDirectRouteRecord(hostId, storage).cachedDirectRoute ?? null;
}

/** Caches the authenticated winner, or clears it with `null`. An unsafe origin clears it too. */
export function setCachedDirectRoute(
  hostId: string,
  route: CachedDirectRoute | null,
  storage: RecordStorage | null = defaultRecordStorage(),
): void {
  const record = readDirectRouteRecord(hostId, storage);
  const cachedDirectRoute = sanitizeCachedDirectRoute(route) ?? undefined;
  writeDirectRouteRecord(hostId, { ...record, cachedDirectRoute }, storage);
}

function candidatesFromPublished(origins: readonly PublishedOriginRecord[]): CandidateEndpoint[] {
  return origins.map((row) => {
    const type = row.kind === "tailscale" || row.kind === "tailnet" ? "tailscale" : "lan";
    return { type, url: row.origin, priority: DIRECT_CANDIDATE_PRIORITY[type] };
  });
}

/**
 * Atomically replaces a host's published route hints, in the store and in its stored record,
 * with a freshly read `publishedOrigins` list. Unsafe origins are dropped, and a cached winner
 * the host no longer publishes is forgotten. Returns false when the host is unknown.
 */
export function replaceHostPublishedOrigins(
  store: RemoteHostStore,
  hostId: string,
  origins: readonly PublishedOriginRecord[],
  storage: RecordStorage | null = defaultRecordStorage(),
): boolean {
  if (!store.getState().hosts[hostId]) return false;
  const publishedOrigins = sanitizePublishedOrigins(origins);
  const directHints = candidatesFromPublished(publishedOrigins);
  const published = new Set(publishedOrigins.map((row) => row.origin));
  const record = readDirectRouteRecord(hostId, storage);
  const cachedDirectRoute = record.cachedDirectRoute && published.has(record.cachedDirectRoute.origin)
    ? record.cachedDirectRoute : undefined;
  writeDirectRouteRecord(hostId, { ...record, candidates: directHints, cachedDirectRoute }, storage);
  store.setState((prev) => {
    const host = prev.hosts[hostId];
    if (!host) return prev;
    return {
      ...prev,
      hosts: { ...prev.hosts, [hostId]: { ...host, publishedOrigins, directHints, cachedDirectRoute } },
    };
  });
  return true;
}
