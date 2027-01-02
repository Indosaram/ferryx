import { useEffect, useRef, useState, useCallback } from "react";
import {
  allocateSession,
  isAutoScopeUnsupported,
  listMachines,
  markAutoScopeUnsupported,
  openTunnel,
  planLimitStateFromError,
  redeemInTunnel,
  requestGrant,
  AccountSessionError,
  type AccountMachineView,
  type PlanLimitState,
} from "./accountSession";
import { getOrCreateAttachKey, type AttachKeyPair } from "./accountAttach";
import { TunnelError, type TunnelResponse, type TunnelTransport } from "./attachTunnel";
import { suggestDeviceName } from "./deviceIdentity";
import { HOST_UNKNOWN, isHostUnknownError, userFacingCode, userFacingError } from "../lib/userFacingError";
import { getOrCreateInstallationId } from "../lib/storageKeys";
import { accountHomeRelayRoute, dialRelay } from "../lib/homeRelay";
import { isOpaqueMachineId, machineDisplayLabel } from "../lib/machineLabel";
import { withTimeout } from "../lib/withTimeout";
import { revokeDrafts } from "./chat/composer/draftStorage";
import { type RemoteContextOption } from "./RemoteSessionList";
import { hasOwnName } from "./sessionLabel";
import {
  applySessionActivity,
  acknowledgeSessionOutcome,
  isPathWithinWorktree,
  mergeSessionInventory,
  normalizeRemotePath,
  observationsFromContextTabs,
  parseInventoryEvent,
  parseSessionsPayload,
  workspaceLabelsFromCatalog,
  type InventoryEvent,
  type RemoteSessionInventory,
  type SessionActivityObservation,
} from "./remoteSessionInventory";

export { isAutoScopeUnsupported, markAutoScopeUnsupported };

/**
 * Requests `/api/v1/workspace/projects?scope=auto` so newer daemons return the desktop-local
 * catalog in one round trip. Older daemons reject unknown `scope` values with 400 (and legacy
 * test mocks return 404), in which case we remember that on the transport's `fetchLike` and fall
 * back to the unscoped route so callers can follow up with `?scope=desktopLocal` when advertised
 * without paying a wasted probe RTT on every subsequent workspace refresh.
 */
export async function fetchWorkspaceProjects(
  transport: Pick<TunnelTransport, "fetchLike">,
  headers: Record<string, string>,
): Promise<{ response: TunnelResponse; autoScoped: boolean }> {
  if (isAutoScopeUnsupported(transport)) {
    const fallbackRes = await transport.fetchLike("/api/v1/workspace/projects", { headers });
    return { response: fallbackRes, autoScoped: false };
  }
  const autoRes = await transport.fetchLike("/api/v1/workspace/projects?scope=auto", { headers });
  if (autoRes.status === 400 || autoRes.status === 404) {
    markAutoScopeUnsupported(transport);
    const fallbackRes = await transport.fetchLike("/api/v1/workspace/projects", { headers });
    return { response: fallbackRes, autoScoped: false };
  }
  return { response: autoRes, autoScoped: autoRes.status >= 200 && autoRes.status < 300 };
}

export interface AccountWorktreeOption extends RemoteContextOption {
  machineId: string;
  machineDisplayName: string;
  machinePlatform: string;
  machineOnline: boolean;
  /** Session rows carry the states that were actually observed, or null when unknown. */
  running?: boolean;
  agentType?: string | null;
  daemonEpoch?: string | null;
  projectLabel?: string | null;
  workspaceLabel?: string | null;
  /** True when the git worktree is checked out on a detached HEAD. */
  detached?: boolean;
  /** Null means no source has reported a state for this session yet. */
  inventoryActivityState?: "working" | "waiting" | "done" | null;
}

export interface ActiveMachineConnection {
  transport: TunnelTransport;
  close: () => void;
  machine: AccountMachineView;
  deviceToken: string;
}

/** Every reason a connection could not be acquired, in no particular order. */
export type ConnectionFailureCode =
  | "UNAUTHORIZED"
  | "MACHINE_KEY_CHANGED"
  | "RATE_LIMITED"
  | "DIRECT_ROUTE_UNAVAILABLE"
  | "PLAN_LIMIT"
  | "MISSING_MACHINE"
  | "TRANSPORT_ERROR"
  | "MACHINE_OFFLINE";

export type AcquireConnectionOutcome =
  | { readonly ok: true; readonly connection: ActiveMachineConnection }
  | {
      readonly ok: false;
      readonly code: ConnectionFailureCode;
      readonly message: string;
      /** Only on `RATE_LIMITED`: the server's `Retry-After`, when it named one. */
      readonly retryAfterSeconds?: number;
    };

/**
 * Strict precedence, highest first: a stale or changed credential, then a rate limit, then an
 * explicitly forced direct route that is unavailable, then account/plan facts, then a transport
 * error, then an unreachable machine.
 */
const CONNECTION_FAILURE_PRECEDENCE: readonly ConnectionFailureCode[] = [
  "UNAUTHORIZED",
  "MACHINE_KEY_CHANGED",
  "RATE_LIMITED",
  "DIRECT_ROUTE_UNAVAILABLE",
  "PLAN_LIMIT",
  "MISSING_MACHINE",
  "TRANSPORT_ERROR",
  "MACHINE_OFFLINE",
];

/** The one failure the user is shown when several were observed; `null` for none. */
export function rankConnectionFailure(codes: Iterable<ConnectionFailureCode>): ConnectionFailureCode | null {
  let best: ConnectionFailureCode | null = null;
  for (const code of codes) {
    if (best === null || CONNECTION_FAILURE_PRECEDENCE.indexOf(code) < CONNECTION_FAILURE_PRECEDENCE.indexOf(best)) {
      best = code;
    }
  }
  return best;
}

/** How long a transient failure stays quiet before it is shown; a brief blip never flashes. */
export const TRANSIENT_FAILURE_GRACE_MS = 2_500;

/** Credential failures show at once; transient ones wait out the grace; the rest show at once. */
export function connectionFailureGraceMs(code: ConnectionFailureCode): number {
  switch (code) {
    case "RATE_LIMITED":
    case "TRANSPORT_ERROR":
    case "MACHINE_OFFLINE":
      return TRANSIENT_FAILURE_GRACE_MS;
    case "UNAUTHORIZED":
    case "MACHINE_KEY_CHANGED":
    case "DIRECT_ROUTE_UNAVAILABLE":
    case "PLAN_LIMIT":
    case "MISSING_MACHINE":
      return 0;
    default: {
      const unreachable: never = code;
      return unreachable;
    }
  }
}

/** A rate limit is a 429 or the typed `RATE_LIMITED` code. */
export function isRateLimitedError(error: unknown): boolean {
  if (!error || typeof error !== "object") return false;
  const { code, status } = error as { code?: unknown; status?: unknown };
  return code === "RATE_LIMITED" || status === 429;
}

/** A positive whole number of seconds from `retryAfterSeconds` / `retryAfter` on the error or its details. */
export function retryAfterSecondsFrom(error: unknown): number | undefined {
  if (!error || typeof error !== "object") return undefined;
  const record = error as { retryAfterSeconds?: unknown; retryAfter?: unknown; details?: unknown };
  const details = record.details && typeof record.details === "object"
    ? record.details as { retryAfterSeconds?: unknown; retryAfter?: unknown }
    : null;
  for (const value of [record.retryAfterSeconds, record.retryAfter, details?.retryAfterSeconds, details?.retryAfter]) {
    const seconds = typeof value === "string" ? Number(value) : value;
    if (typeof seconds === "number" && Number.isFinite(seconds) && seconds > 0) return Math.ceil(seconds);
  }
  return undefined;
}

/** Backoff before the one automatic re-read of a retryable projects refusal. */
export const PROJECTS_RETRY_BACKOFF_MS = 400;
const RETRYABLE_PROJECTS_CODES = new Set(["CAPACITY_EXCEEDED", "TIMEOUT", "STALE_REVISION"]);

/** The structured `{ code, message, retryable }` body of a refused projects read, if it sent one. */
function projectsRefusalBody(res: { status: number; body: Uint8Array }): { code?: string; message?: string; retryable?: boolean } {
  try {
    const parsed: unknown = JSON.parse(new TextDecoder().decode(res.body));
    const source = parsed && typeof parsed === "object" && "error" in parsed && typeof (parsed as { error: unknown }).error === "object"
      ? (parsed as { error: unknown }).error
      : parsed;
    if (!source || typeof source !== "object") return {};
    const { code, message, retryable } = source as Record<string, unknown>;
    return {
      ...(typeof code === "string" ? { code } : {}),
      ...(typeof message === "string" ? { message } : {}),
      ...(typeof retryable === "boolean" ? { retryable } : {}),
    };
  } catch {
    return {};
  }
}

export function isRetryableProjectsRefusal(res: { status: number; body: Uint8Array }): boolean {
  if (res.status >= 200 && res.status < 300) return false;
  const body = projectsRefusalBody(res);
  if (body.code && RETRYABLE_PROJECTS_CODES.has(body.code)) return true;
  return res.status === 503 && body.retryable === true;
}

/** A refused projects read as an error carrying the computer's own code, never a bare status. */
export function projectsRefusal(res: { status: number; body: Uint8Array }): Error & { code?: string } {
  const body = projectsRefusalBody(res);
  const error: Error & { code?: string } = new Error(body.message ?? `Machine projects query failed (${res.status})`);
  if (body.code) error.code = body.code;
  return error;
}

export interface MachineDiscoveryStatus {
  machine: AccountMachineView;
  status: "idle" | "tunneling" | "ready" | "offline" | "error";
  error?: string;
  errorCode?: string;
  options: AccountWorktreeOption[];
  /** Repository basenames keyed by workspace id; never absolute paths. */
  projectLabels?: Record<string, string>;
  /** Repository root paths keyed by workspace id when reported by the machine catalog. */
  projectRepoRoots?: Record<string, string>;
  desktopLocalSnapshotExists?: boolean;
  memberWorkspaceIds?: string[];
}

/** How often links to the account's computers are checked while the app is on screen. */
const LINK_CHECK_MS = 60_000;
/** The first wait before a computer whose link failed is tried again; it doubles up to the check. */
const LINK_RETRY_MS = 5_000;
/** The first wait after the computers could not be loaded; each next one is twice as long, up to the last. */
const LOAD_RETRY_MS = 1_000;
const LOAD_RETRY_MAX_MS = 30_000;
/** A machine list whose answer breaks off may never end; it is given up and asked again. */
const LOAD_LIMIT_MS = 30_000;
const LINK_CHECK_TIMEOUT_MS = 5_000;

/** A computer the relay no longer knows (removed, or a stale name) is offline, never an error. */
function unknownHostStatus(machine: AccountMachineView): MachineDiscoveryStatus {
  return { machine, status: "offline", error: userFacingError({ code: HOST_UNKNOWN }), errorCode: HOST_UNKNOWN, options: [] };
}

export interface UseAccountWorktreesResult {
  loading: boolean;
  initialized: boolean;
  error: string | null;
  machines: AccountMachineView[];
  machineStatuses: Record<string, MachineDiscoveryStatus>;
  accountOptions: AccountWorktreeOption[];
  /**
   * Every session the machine has reported, keyed by machine id. This is the complete
   * inventory (all workspaces, worktrees, daemon epochs and session ids) and is not the
   * picker's selected session.
   */
  sessionInventories: Record<string, RemoteSessionInventory>;
  /**
   * Applies an `inventoryInvalidated` boundary pushed on the machine events socket: a
   * complete boundary replaces the machine's inventory, a partial one only adds.
   */
  applyInventoryEvent: (machineId: string, raw: unknown) => void;
  /** Same as `applyInventoryEvent`, for a frame the caller has already parsed. */
  applyParsedInventoryEvent: (machineId: string, event: InventoryEvent) => void;
  /** Merges a fetched `/api/v1/sessions` payload into the machine's inventory. */
  noteSessionsPayload: (machineId: string, raw: unknown) => void;
  /** Records observed agent activity for one session without inventing rows. */
  noteSessionActivity: (machineId: string, observation: SessionActivityObservation) => void;
  /** Drops one session's done/error mark locally: the user opened it. */
  acknowledgeOutcome: (machineId: string, sessionId: string) => void;
  /** Records published desktop context tabs as activity observations. */
  noteContextTabs: (machineId: string, tabs: unknown) => void;
  retryMachine: (machineId: string) => Promise<void>;
  /**
   * Transfers ownership of a tunnel to the caller: the returned connection is removed
   * from the discovery pool, so discovery cleanup (regeneration, unmount)
   * never closes it. The caller must close it when it is replaced.
   */
  acquireConnection: (machineId: string) => Promise<ActiveMachineConnection | null>;
  /** Same ownership transfer, preserving the reason when a connection cannot be acquired. */
  readonly acquireConnectionDetailed: (
    machineId: string,
    options?: { readonly force?: boolean },
  ) => Promise<AcquireConnectionOutcome>;
  /** Links every reachable computer that has no open connection; does nothing when all have one. */
  readonly relink: () => Promise<void>;
  /**
   * The pooled discovery tunnel to a machine without taking ownership, for read-only side
   * requests (the phone's supervisor feed). Null when none is pooled or it has closed.
   */
  peekConnection: (machineId: string) => { transport: TunnelTransport; deviceToken: string } | null;
}

interface StoredTunnelState {
  transport: TunnelTransport;
  close: () => void;
  deviceToken: string;
  machine: AccountMachineView;
}

interface MinimalMachineSessionTarget {
  machineId: string;
  sessionId: string;
  daemonEpoch?: string | number | null;
}

interface MinimalMachineSession {
  workspaceId: string;
  worktree: { wsId: string; slug: string } | null;
  target?: MinimalMachineSessionTarget | null;
  sessionId?: string | null;
  daemonEpoch?: string | number | null;
  running?: boolean;
  title?: string | null;
}

interface CachedDeviceLink {
  deviceToken: string;
  /** Relay origin and machine attach key from the grant that produced the token (the pinned pair). */
  relayOrigin: string;
  machineAttachPublicKey: string;
}

interface MachineTunnelLink {
  tunnel: { transport: TunnelTransport; close: () => void };
  deviceToken: string;
  /** True when the device token came from the per-session cache rather than a new pairing. */
  reused: boolean;
}

/** A daemon answer that means the device token is no longer accepted. */
function isDeviceAuthFailure(res: { status: number; body: Uint8Array }): boolean {
  if (res.status === 401 || res.status === 403) return true;
  try {
    const data = JSON.parse(new TextDecoder().decode(res.body));
    return data?.code === "UNAUTHORIZED";
  } catch {
    return false;
  }
}

/** A refusal to pair this device, as opposed to a computer that did not answer or a grant that ran out unused. */
function isPairingRefusal(err: unknown): boolean {
  return err instanceof AccountSessionError && err.code !== "GRANT_EXPIRED" && (err.status === 401 || err.status === 403 || err.code === "MACHINE_NOT_FOUND") && !planLimitStateFromError(err);
}

export function useAccountWorktrees(
  relayUrl: string,
  accountSessionToken: string | null,
  enabled: boolean,
  onUnauthorized?: () => void,
  onPlanLimit?: (state: PlanLimitState) => void,
): UseAccountWorktreesResult {
  const [machines, setMachines] = useState<AccountMachineView[]>([]);
  const [loading, setLoading] = useState(() => enabled && Boolean(accountSessionToken));
  const [initialized, setInitialized] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [machineStatuses, setMachineStatuses] = useState<Record<string, MachineDiscoveryStatus>>({});
  const [sessionInventories, setSessionInventories] = useState<Record<string, RemoteSessionInventory>>({});
  /** The last activity heard per machine and session: a row that is listed only later starts from it. */
  const heardActivityRef = useRef(new Map<string, Map<string, SessionActivityObservation>>());
  const mergeInventory = useCallback((machineId: string, incoming: RemoteSessionInventory) => {
    setSessionInventories((prev) => {
      const before = prev[machineId] ?? null;
      const merged = mergeSessionInventory(before, incoming);
      const listed = new Set(before?.entries.map((entry) => entry.sessionId));
      const heard = [...(heardActivityRef.current.get(machineId)?.values() ?? [])]
        .filter((observation) => !listed.has(observation.sessionId));
      return { ...prev, [machineId]: applySessionActivity(merged, heard) ?? merged };
    });
  }, []);

  const tunnelsRef = useRef<Map<string, StoredTunnelState>>(new Map());
  /** The last connection a caller took over per computer: while it is open, that computer is linked. */
  const handedOutRef = useRef<Map<string, TunnelTransport>>(new Map());
  /** Computers being linked again: one that takes long does not hold up the others. */
  const relinkingRef = useRef(new Set<string>());
  /**
   * Device tokens paired in this account session, keyed by machine id and enrollment
   * epoch. Reused across probes, retries and acquisitions; replaced only on auth failure.
   */
  const deviceTokensRef = useRef<Map<string, CachedDeviceLink>>(new Map());
  const deviceTokenScopeRef = useRef<string | null>(null);
  const deviceTokenScope = `${relayUrl}\u0000${accountSessionToken ?? ""}`;
  if (deviceTokenScopeRef.current !== deviceTokenScope) {
    deviceTokenScopeRef.current = deviceTokenScope;
    deviceTokensRef.current = new Map();
  }
  const activeGenerationRef = useRef(0);
  const machinesRef = useRef<AccountMachineView[]>([]);
  machinesRef.current = machines;
  const machineStatusesRef = useRef(machineStatuses);
  machineStatusesRef.current = machineStatuses;
  // The caller's callback identity changes with its connection state; keeping it out of
  // the discovery effect deps stops every connection change from restarting discovery.
  const onUnauthorizedRef = useRef(onUnauthorized);
  onUnauthorizedRef.current = onUnauthorized;
  const onPlanLimitRef = useRef(onPlanLimit);
  onPlanLimitRef.current = onPlanLimit;

  const closeAll = useCallback(() => {
    for (const tunnel of tunnelsRef.current.values()) {
      try {
        tunnel.close();
      } catch {}
    }
    tunnelsRef.current.clear();
  }, []);

  const noteSessionsPayload = useCallback((machineId: string, raw: unknown) => {
    const parsed = parseSessionsPayload(machineId, raw);
    if (!parsed.ok) return;
    mergeInventory(machineId, parsed.inventory);
  }, [mergeInventory]);

  /**
   * Opens a tunnel to the machine and returns a device token for it: the cached token when
   * one exists for this account session and enrollment epoch (unless forceRepair), otherwise
   * a fresh grant redeemed inside the tunnel. Returns null when the generation died.
   */
  const linkMachine = useCallback(
    async (
      machine: AccountMachineView,
      attachKey: AttachKeyPair,
      isAlive: () => boolean,
      forceRepair: boolean,
    ): Promise<MachineTunnelLink | null> => {
      const tokens = deviceTokensRef.current;
      const cacheKey = `${machine.machineId}\u0000${String(machine.enrollmentEpoch)}`;
      if (forceRepair) tokens.delete(cacheKey);
      const cached = tokens.get(cacheKey);
      const cachedToken = cached?.deviceToken;

      const grant = cachedToken
        ? null
        : await requestGrant(relayUrl, accountSessionToken!, machine, attachKey.publicKey, { grantScope: "machine" });
      if (!isAlive()) return null;

      const canonicalOrigin = (grant ? grant.relayOrigin : cached!.relayOrigin) || relayUrl;
      const tunnel = await dialRelay({
        relayOrigin: relayUrl,
        machineId: machine.machineId,
        route: accountHomeRelayRoute(relayUrl, machine.machineId),
        allocate: (origin, signal) => allocateSession(origin, accountSessionToken!, machine.machineId, signal),
        open: (origin, sessionId, signal, onSilent) => isAlive()
          ? openTunnel({
            relayOrigin: origin === relayUrl ? canonicalOrigin : origin,
            machineId: machine.machineId,
            enrollmentEpoch: machine.enrollmentEpoch,
            machineAttachPublicKey: grant ? grant.machineAttachPublicKey : cached!.machineAttachPublicKey,
            localKeyPair: attachKey,
            sessionId,
            signal,
            onSilent,
          })
          : null,
        close: (late) => late?.close(),
      });
      if (!tunnel) return null;
      if (!isAlive()) {
        try {
          tunnel.close();
        } catch {}
        return null;
      }
      if (cachedToken) return { tunnel, deviceToken: cachedToken, reused: true };

      try {
        const pair = await redeemInTunnel(
          tunnel.transport,
          grant!.pairingToken,
          suggestDeviceName(),
          getOrCreateInstallationId(),
        );
        // The cache map belongs to this account session even if the scope changed meanwhile.
        tokens.set(cacheKey, {
          deviceToken: pair.token,
          relayOrigin: grant!.relayOrigin,
          machineAttachPublicKey: grant!.machineAttachPublicKey,
        });
        if (!isAlive()) {
          try {
            tunnel.close();
          } catch {}
          return null;
        }
        return { tunnel, deviceToken: pair.token, reused: false };
      } catch (err) {
        try {
          tunnel.close();
        } catch {}
        throw err;
      }
    },
    [accountSessionToken, relayUrl],
  );

  /** `linkMachine`; when pairing is refused, access is gone and so is what was written for that computer. */
  const pairMachine = useCallback(
    async (...[machine, attachKey, isAlive, forceRepair]: Parameters<typeof linkMachine>) => {
      try {
        return await linkMachine(machine, attachKey, isAlive, forceRepair);
      } catch (err) {
        if (isPairingRefusal(err)) revokeDrafts(window.localStorage, machine.machineId);
        throw err;
      }
    },
    [linkMachine],
  );

  const probeMachine = useCallback(
    async (
      machine: AccountMachineView,
      attachKey: AttachKeyPair,
      isGenerationAlive: () => boolean,
      /** A background re-check: a computer that still does not answer keeps the row it had. */
      quiet = false,
    ) => {
      const isOnline = machine.online !== false;
      if (!isOnline) {
        if (isGenerationAlive()) {
          setMachineStatuses((prev) => ({
            ...prev,
            [machine.machineId]: { machine, status: "offline", options: [] },
          }));
        }
        return;
      }

      if (!quiet && isGenerationAlive()) {
        // A re-probe of a computer that is already up (pull to refresh) keeps its rows usable
        // while the tunnel round trip runs; only a computer that was not ready greys them out.
        setMachineStatuses((prev) => ({
          ...prev,
          [machine.machineId]: { ...prev[machine.machineId], machine, status: "tunneling",
            options: prev[machine.machineId]?.status === "ready"
              ? prev[machine.machineId].options
              : (prev[machine.machineId]?.options ?? []).map((option) => ({ ...option, unavailable: true })) },
        }));
      }

      let localTunnel: { transport: TunnelTransport; close: () => void } | null = null;
      let tunnelRetained = false;

      try {
        let link = await pairMachine(machine, attachKey, isGenerationAlive, false);
        if (!link) return;
        localTunnel = link.tunnel;

        let { response: projRes, autoScoped } = await fetchWorkspaceProjects(localTunnel.transport, {
          Authorization: `Bearer ${link.deviceToken}`,
        });
        if (link.reused && isDeviceAuthFailure(projRes)) {
          // The cached device token was revoked: pair once more on a fresh tunnel.
          try {
            localTunnel.close();
          } catch {}
          localTunnel = null;
          link = await pairMachine(machine, attachKey, isGenerationAlive, true);
          if (!link) return;
          localTunnel = link.tunnel;
          ({ response: projRes, autoScoped } = await fetchWorkspaceProjects(localTunnel.transport, {
            Authorization: `Bearer ${link.deviceToken}`,
          }));
        }
        // The computer can refuse a first read it has no slot for yet (a cold relay or a busy read
        // admission); a retryable refusal is asked once more after a short backoff before the
        // picker shows it, which is what the person's own Retry used to do.
        if (isRetryableProjectsRefusal(projRes)) {
          await new Promise<void>((done) => setTimeout(done, PROJECTS_RETRY_BACKOFF_MS));
          if (!isGenerationAlive()) return;
          ({ response: projRes, autoScoped } = await fetchWorkspaceProjects(link.tunnel.transport, {
            Authorization: `Bearer ${link.deviceToken}`,
          }));
        }
        if (!isGenerationAlive()) return;
        // The token of a pairing made just now is refused as well: this device has lost the computer.
        if (isDeviceAuthFailure(projRes)) revokeDrafts(window.localStorage, machine.machineId);
        const pair = { token: link.deviceToken };

        const state: StoredTunnelState = {
          transport: localTunnel.transport,
          close: localTunnel.close,
          deviceToken: pair.token,
          machine,
        };
        const previous = tunnelsRef.current.get(machine.machineId);
        if (previous && previous.transport !== state.transport) {
          // A retry replaces the pooled tunnel; the old one must not leak.
          try {
            previous.close();
          } catch {}
        }
        tunnelsRef.current.set(machine.machineId, state);
        tunnelRetained = true;

        if (projRes.status < 200 || projRes.status >= 300) {
          throw projectsRefusal(projRes);
        }

        const projsText = new TextDecoder().decode(projRes.body);
        let projsData: { desktopLocalSnapshotExists?: boolean; projects?: Array<{ workspaceId: string; availability: string; repoRoot?: string }> };
        try {
          projsData = JSON.parse(projsText);
        } catch {
          throw new Error("Machine projects query returned invalid JSON");
        }
        const desktopLocalSnapshotExists = projsData.desktopLocalSnapshotExists === true;
        if (!autoScoped && desktopLocalSnapshotExists) {
          let scoped = await localTunnel.transport.fetchLike("/api/v1/workspace/projects?scope=desktopLocal", {
            headers: { Authorization: `Bearer ${pair.token}` },
          });
          if (isRetryableProjectsRefusal(scoped)) {
            await new Promise<void>((done) => setTimeout(done, PROJECTS_RETRY_BACKOFF_MS));
            if (!isGenerationAlive()) return;
            scoped = await localTunnel.transport.fetchLike("/api/v1/workspace/projects?scope=desktopLocal", {
              headers: { Authorization: `Bearer ${pair.token}` },
            });
          }
          if (!isGenerationAlive()) return;
          if (scoped.status < 200 || scoped.status >= 300) throw projectsRefusal(scoped);
          projsData = JSON.parse(new TextDecoder().decode(scoped.body));
          if (!isGenerationAlive()) return;
        }
        const validProjects = (projsData.projects ?? []).filter(
          (p) => p.availability === "ready" && p.workspaceId && p.workspaceId.trim().length > 0,
        );

        const machineName = machineDisplayLabel(machine);
        const projectLabels = Object.fromEntries(workspaceLabelsFromCatalog(projsData));
        const projectRepoRoots: Record<string, string> = {};
        for (const project of projsData.projects ?? []) {
          if (typeof project.workspaceId === "string" && typeof project.repoRoot === "string" && project.repoRoot.trim()) {
            projectRepoRoots[project.workspaceId] = project.repoRoot.trim();
          }
        }
        const machineOpts: AccountWorktreeOption[] = [];
        for (const project of projsData.projects ?? []) {
          if (project.availability === "ready") continue;
          machineOpts.push({
            workspaceId: project.workspaceId, worktreeSlug: null, worktreeLabel: "Unavailable",
            unavailable: true, projectLabel: projectLabels[project.workspaceId] ?? project.workspaceId,
            machineId: machine.machineId, machineDisplayName: machineName,
            machinePlatform: machine.platform || "remote", machineOnline: machine.online !== false,
          });
        }
        const seen = new Set<string>();

        type WorktreeRows = Array<{
          workspaceId: string;
          path?: string | null;
          head?: string | null;
          bare?: boolean;
          detached?: boolean;
          identity: { wsId: string; slug: string } | null;
          branch: string | null;
        }>;
        const fetchWorktrees = async (wsId: string): Promise<WorktreeRows> => {
          const wtRes = await localTunnel!.transport.fetchLike(
            `/api/v1/workspace/worktrees?workspaceId=${encodeURIComponent(wsId)}`,
            { headers: { Authorization: `Bearer ${pair.token}` } },
          );
          if (wtRes.status < 200 || wtRes.status >= 300) {
            throw new Error(`Machine worktrees query failed for ${wsId} (${wtRes.status})`);
          }
          let wtData: { worktrees?: WorktreeRows };
          try {
            wtData = JSON.parse(new TextDecoder().decode(wtRes.body));
          } catch {
            throw new Error(`Machine worktrees query returned invalid JSON for ${wsId}`);
          }
          return wtData.worktrees ?? [];
        };
        // At most four worktree requests are in flight; the sessions request runs
        // alongside them. Results keep project order, and one project's failure
        // marks only that project unavailable.
        const worktreeResults: Array<{ ok: true; rows: WorktreeRows } | { ok: false }> = new Array(validProjects.length);
        let nextProject = 0;
        const worktreeWorker = async () => {
          while (nextProject < validProjects.length) {
            const index = nextProject++;
            try {
              worktreeResults[index] = { ok: true, rows: await fetchWorktrees(validProjects[index].workspaceId) };
            } catch {
              worktreeResults[index] = { ok: false };
            }
          }
        };
        const sessionsRequest = localTunnel.transport.fetchLike("/api/v1/sessions", {
          headers: { Authorization: `Bearer ${pair.token}` },
        });
        sessionsRequest.catch(() => undefined);
        /* The desktop snapshot lists local members only; SSH-host projects come from the
           gateway's workspace state. Its failure only hides SSH rows, never the machine. */
        const stateRequest = desktopLocalSnapshotExists
          ? localTunnel.transport.fetchLike("/api/v1/workspace/state", {
              headers: { Authorization: `Bearer ${pair.token}` },
            })
          : null;
        stateRequest?.catch(() => undefined);
        await Promise.all(Array.from({ length: Math.min(4, validProjects.length) }, worktreeWorker));

        for (const [index, proj] of validProjects.entries()) {
          const wsId = proj.workspaceId;
          const result = worktreeResults[index];
          if (!result.ok) {
            machineOpts.push({
              workspaceId: wsId, worktreeSlug: null, worktreeLabel: "Unavailable", unavailable: true,
              projectLabel: projectLabels[wsId] ?? wsId, machineId: machine.machineId,
              machineDisplayName: machineName, machinePlatform: machine.platform || "remote",
              machineOnline: machine.online !== false,
            });
            continue;
          }
          const worktrees = result.rows;
          const repoRoot = normalizeRemotePath(proj.repoRoot);

          for (const wt of worktrees) {
            if (wt.workspaceId !== wsId || wt.bare === true) continue;
            const slug = wt.identity?.slug ?? null;
            const wtPath = normalizeRemotePath(wt.path);
            const isUnmanagedNonRoot =
              slug === null &&
              wtPath !== null &&
              (repoRoot !== null ? wtPath !== repoRoot : seen.has(`${wsId}\u0000`));
            const branch = wt.branch ? wt.branch.replace(/^refs\/heads\//, "") : null;
            const folder = isUnmanagedNonRoot ? (wtPath.split("/").filter(Boolean).at(-1) ?? null) : null;
            const shortHead = typeof wt.head === "string" && wt.head.trim() ? wt.head.trim().slice(0, 7) : null;
            const label = branch ?? slug ?? folder ?? (wt.detached && shortHead ? `detached@${shortHead}` : "main");
            const dedupeKey = isUnmanagedNonRoot ? `${wsId}\u0000path:${wtPath}` : `${wsId}\u0000${slug ?? ""}`;
            if (!seen.has(dedupeKey)) {
              seen.add(dedupeKey);
              machineOpts.push({
                workspaceId: wsId,
                worktreeSlug: slug,
                worktreeLabel: label,
                ...(wt.detached ? { detached: true } : {}),
                ...(isUnmanagedNonRoot && typeof wt.path === "string" ? { worktreePath: wt.path.trim() } : {}),
                machineId: machine.machineId,
                machineDisplayName: machineName,
                machinePlatform: machine.platform || "remote",
                machineOnline: machine.online !== false,
              });
            }
          }
        }

        const memberWorkspaceIds = (projsData.projects ?? []).map((p) => p.workspaceId);
        if (stateRequest) {
          try {
            const stateRes = await stateRequest;
            if (stateRes.status >= 200 && stateRes.status < 300) {
              const stateData = JSON.parse(new TextDecoder().decode(stateRes.body)) as {
                projects?: Array<{
                  workspaceId?: unknown;
                  hostLabel?: unknown;
                  worktrees?: Array<{ worktreeSlug?: unknown; worktreeLabel?: unknown }>;
                }>;
              };
              for (const project of Array.isArray(stateData?.projects) ? stateData.projects : []) {
                const wsId = project.workspaceId;
                if (typeof wsId !== "string" || !wsId.startsWith("ssh:") || memberWorkspaceIds.includes(wsId)) continue;
                const rawWorktrees = Array.isArray(project.worktrees) ? project.worktrees : [];
                const rawLabel = rawWorktrees[0]?.worktreeLabel;
                // Only the final path segment is shown; absolute paths never reach the picker.
                const folder = (typeof rawLabel === "string" ? rawLabel : "")
                  .split(/[\\/]/).filter(Boolean).at(-1) ?? wsId;
                const hostLabel = typeof project.hostLabel === "string" && project.hostLabel.trim()
                  ? project.hostLabel.trim()
                  : null;
                const projectLabel = hostLabel ? `${folder} (${hostLabel})` : folder;
                memberWorkspaceIds.push(wsId);
                projectLabels[wsId] = projectLabel;
                if (rawWorktrees.length <= 1) {
                  machineOpts.push({
                    workspaceId: wsId, worktreeSlug: null, worktreeLabel: folder, projectLabel,
                    machineId: machine.machineId, machineDisplayName: machineName,
                    machinePlatform: machine.platform || "remote", machineOnline: machine.online !== false,
                  });
                } else {
                  const sshSeen = new Set<string>();
                  for (const sshWt of rawWorktrees) {
                    const sshSlug = typeof sshWt?.worktreeSlug === "string" && sshWt.worktreeSlug.trim()
                      ? sshWt.worktreeSlug.trim()
                      : null;
                    const wtLabelRaw = typeof sshWt?.worktreeLabel === "string" ? sshWt.worktreeLabel : "";
                    const wtLabel = wtLabelRaw.split(/[\\/]/).filter(Boolean).at(-1) ?? sshSlug ?? folder;
                    const sshKey = `${sshSlug ?? ""}\u0000${wtLabel}`;
                    if (sshSeen.has(sshKey)) continue;
                    sshSeen.add(sshKey);
                    machineOpts.push({
                      workspaceId: wsId, worktreeSlug: sshSlug, worktreeLabel: wtLabel, projectLabel,
                      machineId: machine.machineId, machineDisplayName: machineName,
                      machinePlatform: machine.platform || "remote", machineOnline: machine.online !== false,
                    });
                  }
                }
              }
            }
          } catch {
            // SSH projects stay hidden; local discovery is unaffected.
          }
          if (!isGenerationAlive()) return;
        }

        const sessRes = await sessionsRequest;

        if (sessRes.status < 200 || sessRes.status >= 300) {
          throw new Error(`Machine sessions query failed (${sessRes.status})`);
        }

        const sessText = new TextDecoder().decode(sessRes.body);
        let sessData: { revision?: string; completeness?: string; sessions?: MinimalMachineSession[] };
        try {
          sessData = JSON.parse(sessText);
        } catch {
          throw new Error("Machine sessions query returned invalid JSON");
        }
        if (!sessData || typeof sessData !== "object" || !Array.isArray(sessData.sessions)) {
          throw new Error("Machine sessions query returned invalid payload");
        }
        noteSessionsPayload(machine.machineId, sessData);

        if (isGenerationAlive()) {
          // The computer answered, so a presence the relay reported before is out of date.
          setMachines((prev) => prev.some((listed) => listed.machineId === machine.machineId && listed.online === false)
            ? prev.map((listed) => listed.machineId === machine.machineId ? machine : listed)
            : prev);
          setMachineStatuses((prev) => ({
            ...prev,
            [machine.machineId]: {
              machine,
              status: "ready",
              options: machineOpts,
              projectLabels,
              ...(Object.keys(projectRepoRoots).length > 0 ? { projectRepoRoots } : {}),
              desktopLocalSnapshotExists,
              memberWorkspaceIds,
            },
          }));
        }
      } catch (err) {
        if (tunnelRetained) {
          if (tunnelsRef.current.get(machine.machineId)?.transport === localTunnel?.transport) {
            tunnelsRef.current.delete(machine.machineId);
          }
          tunnelRetained = false;
        }
        if (isGenerationAlive()) {
          const errorCode = err instanceof AccountSessionError
            ? err.code
            : typeof err === "object" && err !== null && "code" in err && typeof (err as { code: unknown }).code === "string"
            ? (err as { code: string }).code
            : undefined;
          const limitState = planLimitStateFromError(err);
          if (limitState) onPlanLimitRef.current?.(limitState);
          if (!quiet) setMachineStatuses((prev) => ({
            ...prev,
            [machine.machineId]: isHostUnknownError(err) ? unknownHostStatus(machine) : {
              ...prev[machine.machineId],
              machine,
              status: "error",
              error: userFacingError(err, { action: "reach this computer" }),
              errorCode,
              options: (prev[machine.machineId]?.options ?? []).map((option) => ({ ...option, unavailable: true })),
            },
          }));
        }
      } finally {
        if (localTunnel && !tunnelRetained) {
          try {
            localTunnel.close();
          } catch {}
        }
      }
    },
    [noteSessionsPayload, pairMachine],
  );

  useEffect(() => {
    if (!enabled || !accountSessionToken) {
      // retryMachine checks only this counter, so disabling discovery must bump it too:
      // otherwise a retry probe started before the suspension can still land its tunnel.
      activeGenerationRef.current += 1;
      closeAll();
      setMachines([]);
      setMachineStatuses({});
      setSessionInventories({});
      heardActivityRef.current.clear();
      setLoading(false);
      setInitialized(false);
      setError(null);
      return;
    }

    activeGenerationRef.current += 1;
    const currentGeneration = activeGenerationRef.current;
    let cancelled = false;

    closeAll();
    setMachineStatuses({});
    setLoading(true);
    setInitialized(false);
    setError(null);

    const isGenerationAlive = () =>
      !cancelled && activeGenerationRef.current === currentGeneration;

    let retryTimer: number | undefined;
    const load = (retryMs: number) => void withTimeout(listMachines(relayUrl, accountSessionToken), LOAD_LIMIT_MS, "machine list")
      .then(async (data) => {
        if (!isGenerationAlive()) return;
        setMachines(data);
        setLoading(false);
        setInitialized(true);

        const attachKey = await getOrCreateAttachKey();
        if (!attachKey) throw new Error("Failed to prepare initiator attach key");
        if (!isGenerationAlive()) return;
        setError(null);

        const onlineMachines = data.filter((m) => m.online !== false);
        const offlineMachines = data.filter((m) => m.online === false);

        if (offlineMachines.length > 0 && isGenerationAlive()) {
          setMachineStatuses((prev) => {
            const next = { ...prev };
            for (const off of offlineMachines) {
              next[off.machineId] = { machine: off, status: "offline", options: [] };
            }
            return next;
          });
        }

        await Promise.allSettled(
          onlineMachines.map((m) => probeMachine(m, attachKey, isGenerationAlive)),
        );
      })
      .catch((err) => {
        if (!isGenerationAlive()) return;
        const limitState = planLimitStateFromError(err);
        if (limitState) onPlanLimitRef.current?.(limitState);
        if (err && typeof err === "object" && "code" in err && (err as { code: string }).code === "UNAUTHORIZED") {
          onUnauthorizedRef.current?.();
          return;
        }
        console.warn("Account machine list failed", err);
        setError(userFacingError(err, { action: "load your computers" }));
        setLoading(false);
        setInitialized(true);
        if (limitState) return;
        // Nothing was linked yet, so no later check of the links would try again.
        retryTimer = window.setTimeout(() => load(Math.min(retryMs * 2, LOAD_RETRY_MAX_MS)), retryMs);
      });
    load(LOAD_RETRY_MS);

    return () => {
      cancelled = true;
      window.clearTimeout(retryTimer);
      activeGenerationRef.current += 1;
      closeAll();
    };
  }, [accountSessionToken, closeAll, enabled, probeMachine, relayUrl]);

  // Every reachable computer keeps one link, whichever of them is open: the supervisor may run on
  // any, and the home lists them all. A computer that was off when the list loaded, or whose link
  // the relay dropped, is linked again here.
  const relink = useCallback(async () => {
    if (!enabled || !accountSessionToken || document.hidden) return;
    const isOpen = (transport: TunnelTransport | undefined) => transport !== undefined && transport.isClosed !== true;
    const needsLink = (machineId: string) => {
      if (relinkingRef.current.has(machineId)) return false;
      const status = machineStatusesRef.current[machineId]?.status;
      if (status === "offline" || status === "error") return true;
      return status === "ready" && !isOpen(tunnelsRef.current.get(machineId)?.transport) && !isOpen(handedOutRef.current.get(machineId));
    };
    if (!machinesRef.current.some((machine) => needsLink(machine.machineId))) return;
    const generation = activeGenerationRef.current;
    const isAlive = () => activeGenerationRef.current === generation;
    try {
      const listed = await listMachines(relayUrl, accountSessionToken);
      const attachKey = await getOrCreateAttachKey();
      if (!attachKey || !isAlive()) return;
      const reachable = listed.filter((machine) => machine.online !== false && needsLink(machine.machineId));
      if (reachable.length === 0) return;
      const byId = new Map(reachable.map((machine) => [machine.machineId, machine]));
      setMachines((prev) => prev.map((machine) => byId.get(machine.machineId) ?? machine));
      await Promise.allSettled(reachable.map(async (machine) => {
        relinkingRef.current.add(machine.machineId);
        try {
          await probeMachine(machine, attachKey, isAlive, true);
        } finally {
          relinkingRef.current.delete(machine.machineId);
        }
      }));
    } catch (err) {
      console.warn("Could not link the account's computers again", err);
    }
  }, [accountSessionToken, enabled, probeMachine, relayUrl]);

  // A link that failed, or a computer that was off, is tried again soon, not only at the next
  // check a minute away: a computer that just restarted is listed as offline for a few seconds.
  const failedLinks = machines
    .filter((machine) => ["error", "offline"].includes(machineStatuses[machine.machineId]?.status ?? ""))
    .map((machine) => machine.machineId)
    .join("\n");
  useEffect(() => {
    if (!failedLinks) return;
    let timer: number;
    const wait = (delay: number) => {
      if (delay >= LINK_CHECK_MS) return;
      timer = window.setTimeout(() => {
        void relink();
        wait(delay * 2);
      }, delay);
    };
    wait(LINK_RETRY_MS);
    return () => window.clearTimeout(timer);
  }, [failedLinks, relink]);

  useEffect(() => {
    if (!enabled || !accountSessionToken) return;
    // The relay drops a link after about two quiet minutes, so each open one is used once per
    // tick; a request that fails on the wire closes its transport, and relink replaces it.
    const tick = async () => {
      if (document.hidden) return;
      await Promise.allSettled(
        [...tunnelsRef.current.values()]
          .filter((tunnel) => tunnel.transport.isClosed !== true)
          .map((tunnel) => tunnel.transport.fetchLike("/api/v1/health", {
            headers: { Authorization: `Bearer ${tunnel.deviceToken}` },
            timeoutMs: LINK_CHECK_TIMEOUT_MS,
          })),
      );
      await relink();
    };
    const onTick = () => void tick();
    const timer = window.setInterval(onTick, LINK_CHECK_MS);
    document.addEventListener("visibilitychange", onTick);
    return () => {
      window.clearInterval(timer);
      document.removeEventListener("visibilitychange", onTick);
    };
  }, [accountSessionToken, enabled, relink]);

  const applyParsedInventoryEvent = useCallback((machineId: string, event: InventoryEvent) => {
    if (event.kind !== "inventory") return;
    mergeInventory(machineId, event.inventory);
  }, [mergeInventory]);

  const applyInventoryEvent = useCallback((machineId: string, raw: unknown) => {
    applyParsedInventoryEvent(machineId, parseInventoryEvent(machineId, raw));
  }, [applyParsedInventoryEvent]);

  const noteSessionActivity = useCallback((machineId: string, observation: SessionActivityObservation) => {
    const heard = heardActivityRef.current.get(machineId) ?? new Map<string, SessionActivityObservation>();
    heardActivityRef.current.set(machineId, heard.set(observation.sessionId, observation));
    setSessionInventories((prev) => {
      const current = prev[machineId];
      if (!current) return prev;
      const next = applySessionActivity(current, [observation]);
      return next && next !== current ? { ...prev, [machineId]: next } : prev;
    });
  }, []);

  const acknowledgeOutcome = useCallback((machineId: string, sessionId: string) => {
    setSessionInventories((prev) => {
      const current = prev[machineId];
      const next = acknowledgeSessionOutcome(current ?? null, sessionId);
      return next && next !== current ? { ...prev, [machineId]: next } : prev;
    });
  }, []);

  const noteContextTabs = useCallback((machineId: string, tabs: unknown) => {
    const observations = observationsFromContextTabs(tabs);
    if (observations.length === 0) return;
    setSessionInventories((prev) => {
      const current = prev[machineId];
      if (!current) return prev;
      const next = applySessionActivity(current, observations);
      return next && next !== current ? { ...prev, [machineId]: next } : prev;
    });
  }, []);

  const retryMachine = useCallback(
    async (machineId: string) => {
      const machine = machinesRef.current.find((m) => m.machineId === machineId);
      if (!machine || !accountSessionToken) return;

      const currentGen = activeGenerationRef.current;
      const isRetryAlive = () => activeGenerationRef.current === currentGen;

      try {
        const attachKey = await getOrCreateAttachKey();
        if (!attachKey || !isRetryAlive()) return;
        // The cached presence is what the person is retrying past: the computer itself is asked.
        await probeMachine({ ...machine, online: true }, attachKey, isRetryAlive);
      } catch (err) {
        if (isRetryAlive()) {
          setMachineStatuses((prev) => ({
            ...prev,
            [machine.machineId]: isHostUnknownError(err) ? unknownHostStatus(machine) : {
              ...prev[machine.machineId],
              machine,
              status: "error",
              error: userFacingError(err, { action: "reach this computer" }),
              options: (prev[machine.machineId]?.options ?? []).map((option) => ({ ...option, unavailable: true })),
            },
          }));
        }
      }
    },
    [accountSessionToken, probeMachine],
  );

  const acquireConnectionDetailed = useCallback(
    async (machineId: string, options?: { readonly force?: boolean }): Promise<AcquireConnectionOutcome> => {
      if (!accountSessionToken) {
        return { ok: false, code: "UNAUTHORIZED", message: userFacingError({ code: "UNAUTHORIZED" }) };
      }
      const existing = tunnelsRef.current.get(machineId);
      if (existing) {
        tunnelsRef.current.delete(machineId);
        // The relay drops an idle tunnel; a discovery tunnel it already closed is discarded,
        // not handed out, so the caller gets a fresh one below.
        if (existing.transport.isClosed !== true) {
          handedOutRef.current.set(machineId, existing.transport);
          return { ok: true, connection: existing };
        }
        try {
          existing.close();
        } catch {}
      }

      const machine = machinesRef.current.find((m) => m.machineId === machineId);
      if (!machine) {
        return { ok: false, code: "MISSING_MACHINE", message: userFacingError({ code: "NOT_FOUND" }) };
      }
      // A user-forced retry must attempt the connection even when the cached presence is stale.
      if (machine.online === false && options?.force !== true) {
        return { ok: false, code: "MACHINE_OFFLINE", message: userFacingError({ code: "MACHINE_OFFLINE" }) };
      }

      try {
        const attachKey = await getOrCreateAttachKey();
        const alwaysAlive = () => true;
        let link = await pairMachine(machine, attachKey, alwaysAlive, false);
        if (!link) {
          return { ok: false, code: "TRANSPORT_ERROR", message: userFacingError(null, { action: "connect to this computer" }) };
        }
        if (link.reused) {
          // Validate the cached device token before handing the tunnel out; re-pair only
          // when the daemon rejects it.
          const reusedTunnel = link.tunnel;
          const check = await reusedTunnel.transport.fetchLike("/api/v1/workspace/projects", {
            headers: { Authorization: `Bearer ${link.deviceToken}` },
          }).catch((err) => {
            try {
              reusedTunnel.close();
            } catch {}
            throw err;
          });
          if (isDeviceAuthFailure(check)) {
            try {
              reusedTunnel.close();
            } catch {}
            link = await pairMachine(machine, attachKey, alwaysAlive, true);
            if (!link) {
              return { ok: false, code: "TRANSPORT_ERROR", message: userFacingError(null, { action: "connect to this computer" }) };
            }
          }
        }

        handedOutRef.current.set(machineId, link.tunnel.transport);
        return {
          ok: true,
          connection: {
            transport: link.tunnel.transport,
            close: link.tunnel.close,
            machine,
            deviceToken: link.deviceToken,
          },
        };
      } catch (err) {
        const limitState = planLimitStateFromError(err);
        console.warn("Account tunnel acquisition failed", err);
        if (limitState) {
          onPlanLimitRef.current?.(limitState);
          return { ok: false, code: "PLAN_LIMIT", message: userFacingError({ code: "PLAN_LIMIT" }) };
        }
        const code = isHostUnknownError(err)
          ? HOST_UNKNOWN
          : err instanceof AccountSessionError || err instanceof TunnelError ? err.code : userFacingCode(err);
        const message = userFacingError(err, { action: "connect to this computer" });
        if (isRateLimitedError(err)) {
          const retryAfterSeconds = retryAfterSecondsFrom(err);
          return {
            ok: false,
            code: "RATE_LIMITED",
            message: userFacingError({ code: "RATE_LIMITED" }),
            ...(retryAfterSeconds === undefined ? {} : { retryAfterSeconds }),
          };
        }
        switch (code) {
          case "UNAUTHORIZED":
          case "MACHINE_KEY_CHANGED":
          case "MACHINE_OFFLINE":
          case "PLAN_LIMIT":
          case "MISSING_MACHINE":
          case "DIRECT_ROUTE_UNAVAILABLE":
            return { ok: false, code, message };
          case HOST_UNKNOWN:
            return { ok: false, code: "MISSING_MACHINE", message: userFacingError({ code: HOST_UNKNOWN }) };
          default:
            return { ok: false, code: "TRANSPORT_ERROR", message };
        }
      }
    },
    [accountSessionToken, pairMachine],
  );

  const acquireConnection = useCallback(
    async (machineId: string): Promise<ActiveMachineConnection | null> => {
      const outcome = await acquireConnectionDetailed(machineId);
      switch (outcome.ok) {
        case true: return outcome.connection;
        case false: return null;
        default: {
          const unreachable: never = outcome;
          return unreachable;
        }
      }
    },
    [acquireConnectionDetailed],
  );

  const peekConnection = useCallback((machineId: string) => {
    const pooled = tunnelsRef.current.get(machineId);
    if (!pooled || pooled.transport.isClosed === true) return null;
    return { transport: pooled.transport, deviceToken: pooled.deviceToken };
  }, []);

  const accountOptions: AccountWorktreeOption[] = [];
  for (const machine of machines) {
    const status = machineStatuses[machine.machineId];
    if (!status) continue;
    const machineName = machineDisplayLabel({
      machineId: machine.machineId,
      // The live status names the machine first; the account record stands in when it cannot.
      displayName: [status.machine.displayName, machine.displayName].find((name) => name && !isOpaqueMachineId(name)) ?? null,
      platform: status.machine.platform || machine.platform,
    });
    const machinePlatform = status.machine.platform || machine.platform || "remote";
    const machineOnline = status.machine.online !== false;
    /* Snapshot options describe worktrees; session rows are rebuilt from the live
       inventory on every render so activity, additions and authoritative removals reach
       the picker instead of the discovery-time snapshot. */
    for (const opt of status.options) {
      if (opt.sessionId) continue;
      accountOptions.push({
        ...opt,
        machineId: machine.machineId,
        machineDisplayName: machineName,
        machinePlatform,
        machineOnline,
      });
    }
    const inventory = sessionInventories[machine.machineId];
    const projectLabels = status.projectLabels ?? {};
    const worktreeLabels = new Map<string, string>();
    const externalWorktrees: AccountWorktreeOption[] = [];
    for (const opt of status.options) {
      if (opt.worktreePath) {
        externalWorktrees.push(opt);
        continue;
      }
      const label = opt.worktreeLabel ?? opt.worktreeSlug;
      if (label) worktreeLabels.set(`${opt.workspaceId}\u0000${opt.worktreeSlug ?? ""}`, label);
    }
    for (const entry of inventory?.entries ?? []) {
      /* Stopped sessions stay in `sessionInventories` for honest display, but they are not
         pickable attach targets. */
      if (!entry.running) continue;
      if (status.status !== "ready" || (status.desktopLocalSnapshotExists &&
          !status.memberWorkspaceIds?.includes(entry.workspaceId))) continue;
      if (status.options.some((option) => option.workspaceId === entry.workspaceId && option.unavailable)) continue;
      const name = entry.givenName ?? entry.title;
      const label = name
        ? `${name} (${entry.sessionId.slice(0, 8)})`
        : `Session ${entry.sessionId.slice(0, 8)}`;
      const workspaceLabel = projectLabels[entry.workspaceId] ?? null;
      const matchedExternal = entry.worktreeSlug === null && entry.cwd
        ? externalWorktrees.find(
            (opt) => opt.workspaceId === entry.workspaceId && isPathWithinWorktree(entry.cwd, opt.worktreePath),
          ) ?? null
        : null;
      const worktreeLabel = matchedExternal?.worktreeLabel
        ?? worktreeLabels.get(`${entry.workspaceId}\u0000${entry.worktreeSlug ?? ""}`)
        ?? entry.worktreeLabel
        ?? (entry.worktreeSlug === null ? "main" : entry.worktreeSlug);
      const option: RemoteContextOption = {
        workspaceId: entry.workspaceId,
        worktreeSlug: entry.worktreeSlug,
        worktreeLabel,
        ...(matchedExternal?.worktreePath ? { worktreePath: matchedExternal.worktreePath } : {}),
        sessionId: entry.sessionId,
        sessionLabel: label,
        ...(entry.givenName ? { givenName: entry.givenName } : {}),
        ...(hasOwnName(entry, worktreeLabel) ? {} : { unnamed: true as const }),
        ...(entry.activityState ? { attention: entry.activityState } : {}),
        machineId: machine.machineId,
      };
      accountOptions.push({
        ...option,
        machineId: machine.machineId,
        machineDisplayName: machineName,
        machinePlatform,
        machineOnline,
        ...(entry.activityState ? { activityState: entry.activityState } : {}),
        inventoryActivityState: entry.activityState,
        running: entry.running,
        agentType: entry.agentType,
        daemonEpoch: entry.daemonEpoch,
        projectLabel: workspaceLabel,
        workspaceLabel,
      });
    }
  }

  return {
    loading,
    initialized,
    error,
    machines,
    machineStatuses,
    accountOptions,
    sessionInventories,
    applyInventoryEvent,
    applyParsedInventoryEvent,
    noteSessionsPayload,
    noteSessionActivity,
    noteContextTabs,
    retryMachine,
    acknowledgeOutcome,
    acquireConnection,
    acquireConnectionDetailed,
    relink,
    peekConnection,
  };
}
