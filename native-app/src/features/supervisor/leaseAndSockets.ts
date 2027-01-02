import { decodeBody, parseJsonSafe } from "./parsing";
import {
  MACHINE_EVENTS_HIDDEN_GRACE_MS,
  MACHINE_EVENTS_RETRY_BASE_MS,
  MACHINE_EVENTS_RETRY_MAX_ATTEMPT,
  MACHINE_EVENTS_RETRY_MAX_MS,
  SUPERVISOR_OFFLINE,
  SUPERVISOR_UNAVAILABLE,
  type AppStateSource,
  type Clock,
  type EventSocketDeps,
  type HostConnection,
  type HttpRequestInitLike,
  type HttpResponseLike,
  type MachineInfo,
  type MachineSupervisorRecord,
  type PlanLimitState,
  type RemoteSupervisorResult,
  type SupervisorFetch,
  type SupervisorLeaseDeps,
  type TimerHandle,
  type TunnelTransport,
  type UnifiedSupervisorView,
  type VoicePort,
  type WebSocketFactory,
  type WebSocketLike,
} from "./types";

// ---------------------------------------------------------------------------
// Tunnel HTTP & Active Connection Override
// ---------------------------------------------------------------------------

export function createTunnelSupervisorFetch(
  transport: TunnelTransport,
  deviceToken: string,
): SupervisorFetch {
  return async (path: string, init?: HttpRequestInitLike): Promise<HttpResponseLike> => {
    // Fixed Defect #11: Authorization is applied AFTER init.headers so callers cannot overwrite it.
    const headers: Record<string, string> = {
      ...(init?.headers ?? {}),
      Authorization: `Bearer ${deviceToken}`,
    };
    const res = await transport.request(path, {
      ...init,
      headers,
    });
    if (!res || typeof res.status !== "number") {
      throw new Error("Machine returned no response");
    }
    return res;
  };
}

export function resolveTransportForMachine(params: {
  readonly machineId: string;
  readonly active?: { readonly machineId: string; readonly transport: TunnelTransport } | null;
  readonly pooled: ReadonlyMap<string, TunnelTransport>;
}): TunnelTransport | null {
  const { machineId, active, pooled } = params;
  if (active && !active.transport.isClosed && active.machineId === machineId) {
    return active.transport;
  }
  return pooled.get(machineId) ?? null;
}

// ---------------------------------------------------------------------------
// Frame Bus (Fixed Defect #12: cleanup empty sets & isolate throwing handlers)
// ---------------------------------------------------------------------------

export type FrameHandler = (frame: unknown) => void;

export class MachineFrameBus {
  private readonly handlers = new Map<string, Set<FrameHandler>>();
  private readonly globalHandlers = new Set<(machineId: string, frame: unknown) => void>();

  constructor(private readonly onHandlerError?: (error: unknown) => void) {}

  subscribe(machineId: string, handler: FrameHandler): () => void {
    let set = this.handlers.get(machineId);
    if (!set) {
      set = new Set<FrameHandler>();
      this.handlers.set(machineId, set);
    }
    set.add(handler);
    return () => {
      const current = this.handlers.get(machineId);
      if (!current) {
        return;
      }
      current.delete(handler);
      if (current.size === 0) {
        this.handlers.delete(machineId);
      }
    };
  }

  subscribeAll(handler: (machineId: string, frame: unknown) => void): () => void {
    this.globalHandlers.add(handler);
    return () => {
      this.globalHandlers.delete(handler);
    };
  }

  emit(machineId: string, frame: unknown): void {
    const set = this.handlers.get(machineId);
    if (set) {
      for (const handler of [...set]) {
        try {
          handler(frame);
        } catch (error) {
          this.onHandlerError?.(error);
        }
      }
    }
    for (const handler of [...this.globalHandlers]) {
      try {
        handler(machineId, frame);
      } catch (error) {
        this.onHandlerError?.(error);
      }
    }
  }

  trackedMachineCount(): number {
    return this.handlers.size;
  }
}

// ---------------------------------------------------------------------------
// Account Supervisor Lease & Host Precedence
// ---------------------------------------------------------------------------

export interface HostMemory {
  readonly lastSeen: Map<string, UnifiedSupervisorView>;
  lastHolder: string | null;
}

export function createHostMemory(): HostMemory {
  return {
    lastSeen: new Map<string, UnifiedSupervisorView>(),
    lastHolder: null,
  };
}

export function holdsLease(snapshot: UnifiedSupervisorView | null | undefined): boolean {
  const role = snapshot?.hub?.role;
  return role === "holder" || role === "provisional";
}

export interface AccountHostResolution {
  readonly holderId: string | null;
  readonly view: UnifiedSupervisorView | null;
  readonly leaseAware: boolean;
  readonly clearStandbyHint: boolean;
  readonly panelClaimants: readonly string[];
}

export function resolveAccountHost(params: {
  readonly records: readonly MachineSupervisorRecord[];
  readonly standbyHint: string | null;
  readonly memory: HostMemory;
}): AccountHostResolution {
  const { records, standbyHint, memory } = params;

  // Update lastSeen ONLY for non-standby machines with a snapshot.
  for (const record of records) {
    if (record.snapshot && record.snapshot.hub?.role !== "standby") {
      memory.lastSeen.set(record.machineId, record.snapshot);
    }
  }

  const leaseAware = records.some((r) => r.snapshot?.hub?.role != null);

  // 1. Snapshot with hub.role === "holder" or "provisional"
  const leaseHolder = records.find((r) => holdsLease(r.snapshot));
  if (leaseHolder) {
    memory.lastHolder = leaseHolder.machineId;
    return {
      holderId: leaseHolder.machineId,
      view: leaseHolder.snapshot,
      leaseAware: true,
      clearStandbyHint: true,
      panelClaimants: [leaseHolder.machineId],
    };
  }

  // 2. hub.holderMachineId named by a standby machine
  const namedByStandby = records.find(
    (r) => r.snapshot?.hub?.role === "standby" && typeof r.snapshot.hub.holderMachineId === "string",
  );
  if (namedByStandby?.snapshot?.hub?.holderMachineId) {
    const holderId = namedByStandby.snapshot.hub.holderMachineId;
    memory.lastHolder = holderId;
    // Fixed Defect #10: preserve holderId even if memory.lastSeen does not yet have a snapshot.
    const view =
      records.find((r) => r.machineId === holderId)?.snapshot ??
      memory.lastSeen.get(holderId) ??
      null;
    return {
      holderId,
      view,
      leaseAware: true,
      clearStandbyHint: false,
      panelClaimants: [holderId],
    };
  }

  // 3. standbyHint captured from 409 SUPERVISOR_STANDBY refusal
  if (standbyHint) {
    memory.lastHolder = standbyHint;
    const view =
      records.find((r) => r.machineId === standbyHint)?.snapshot ??
      memory.lastSeen.get(standbyHint) ??
      null;
    return {
      holderId: standbyHint,
      view,
      leaseAware,
      clearStandbyHint: false,
      panelClaimants: [standbyHint],
    };
  }

  // 4. Legacy fallback (only if NO machine reports hub.role != null)
  if (!leaseAware) {
    const legacyHolders = records.filter((r) => r.snapshot?.supervisor?.identity != null);
    const first = legacyHolders[0];
    if (first) {
      memory.lastHolder = first.machineId;
      return {
        holderId: first.machineId,
        view: first.snapshot,
        leaseAware: false,
        clearStandbyHint: false,
        panelClaimants: legacyHolders.map((r) => r.machineId),
      };
    }
  }

  // 5. memory.lastHolder
  if (memory.lastHolder) {
    const holderId = memory.lastHolder;
    const view =
      records.find((r) => r.machineId === holderId)?.snapshot ??
      memory.lastSeen.get(holderId) ??
      null;
    return {
      holderId,
      view,
      leaseAware,
      clearStandbyHint: false,
      panelClaimants: [holderId],
    };
  }

  return {
    holderId: null,
    view: null,
    leaseAware,
    clearStandbyHint: false,
    panelClaimants: [],
  };
}

export function computeHostConnection(params: {
  readonly record: MachineSupervisorRecord | null;
  readonly fetchLike: SupervisorFetch | null;
}): HostConnection {
  const { record, fetchLike } = params;
  if (!record) {
    return { kind: "disconnected", client: null, error: SUPERVISOR_OFFLINE };
  }
  if (
    record.state === "ok" &&
    record.snapshot?.supervisor?.identity != null &&
    fetchLike !== null
  ) {
    return { kind: "live", client: fetchLike, error: null };
  }
  if (record.state === "ok" || record.state === "loading") {
    return { kind: "unavailable", client: null, error: SUPERVISOR_UNAVAILABLE };
  }
  return { kind: "disconnected", client: null, error: SUPERVISOR_OFFLINE };
}

export interface SupervisorLeaseActionsOptions {
  readonly deps: SupervisorLeaseDeps;
  readonly fetchFor: (machineId: string) => SupervisorFetch | null;
  readonly getRecords: () => readonly MachineSupervisorRecord[];
  readonly getHolderId: () => string | null;
  readonly onStandbyHint: (holderId: string) => void;
  readonly resync: (machineId?: string) => Promise<void> | void;
}

export class SupervisorLeaseActions {
  constructor(private readonly options: SupervisorLeaseActionsOptions) {}

  watchStandby(fetchLike: SupervisorFetch): SupervisorFetch {
    return async (path, init) => {
      const res = await fetchLike(path, init);
      const holder = this.options.deps.standbyHolderOf(res);
      if (holder) {
        this.options.onStandbyHint(holder);
      }
      return res;
    };
  }

  async setPaused(
    machineId: string,
    laneKey: string,
    paused: boolean,
  ): Promise<RemoteSupervisorResult> {
    const records = this.options.getRecords();
    const record = records.find((r) => r.machineId === machineId);
    const standby = record?.snapshot?.hub?.role === "standby";
    const holderId = this.options.getHolderId();
    const target = standby && holderId ? holderId : machineId;

    const fetchLike = this.options.fetchFor(target);
    if (!fetchLike) {
      return { kind: "error", code: SUPERVISOR_OFFLINE };
    }

    const result = await this.options.deps.setRemoteLanePaused(
      this.watchStandby(fetchLike),
      laneKey,
      paused,
    );
    if (result.kind === "ok") {
      await this.options.resync(target);
    }
    return result;
  }

  async adoptArchived(
    machineId: string,
    goalIds: readonly string[],
  ): Promise<RemoteSupervisorResult> {
    const fetchLike = this.options.fetchFor(machineId);
    if (!fetchLike) {
      return { kind: "error", code: SUPERVISOR_OFFLINE };
    }

    // Fixed Defect #9: wrap fetchLike with watchStandby to capture 409 SUPERVISOR_STANDBY redirects.
    const result = await this.options.deps.adoptRemoteArchivedGoals(
      this.watchStandby(fetchLike),
      goalIds,
    );
    if (result.kind === "ok") {
      await this.options.resync();
    }
    return result;
  }

  async startHub(machineId: string): Promise<RemoteSupervisorResult> {
    const fetchLike = this.options.fetchFor(machineId);
    if (!fetchLike) {
      return { kind: "error", code: SUPERVISOR_OFFLINE };
    }

    const result = await this.options.deps.startRemoteSupervisor(
      this.watchStandby(fetchLike),
    );
    if (result.kind === "ok") {
      await this.options.resync(machineId);
    }
    return result;
  }

  voicePortFor(machineId: string): VoicePort | null {
    const fetchLike = this.options.fetchFor(machineId);
    return fetchLike ? this.options.deps.remoteVoicePort(fetchLike) : null;
  }
}

// ---------------------------------------------------------------------------
// Per-Machine /api/v1/events WebSocket Manager
// ---------------------------------------------------------------------------

export interface MachineEventSocketManagerOptions {
  readonly clock: Clock;
  readonly socketFactory: WebSocketFactory;
  readonly appState: AppStateSource;
  readonly bus: MachineFrameBus;
  readonly deps: EventSocketDeps;
  readonly linkFor: (machine: MachineInfo) => string | null;
  readonly onPlanLimit: (limit: PlanLimitState) => void;
  readonly onSocketError?: (machineId: string, error: unknown) => void;
}

interface ManagedSocketEntry {
  readonly key: string;
  readonly machine: MachineInfo;
  readonly url: string;
  socket: WebSocketLike | null;
  retryTimer: TimerHandle | null;
  attempt: number;
  stopped: boolean;
}

export class MachineEventSocketManager {
  private readonly entries = new Map<string, ManagedSocketEntry>();
  private machines: readonly MachineInfo[] = [];
  private deviceToken = "";
  private skipMachineId: string | null = null;
  private suspended = false;
  private hiddenGraceTimer: TimerHandle | null = null;
  private planLimited = false;
  private readonly unsubscribeAppState: () => void;

  constructor(private readonly options: MachineEventSocketManagerOptions) {
    this.suspended = options.appState.getState() !== "active";
    this.unsubscribeAppState = options.appState.subscribe((state) => {
      this.onAppStateChange(state);
    });
  }

  sync(params: {
    readonly machines: readonly MachineInfo[];
    readonly deviceToken: string;
    readonly skipMachineId?: string | null;
  }): void {
    this.machines = params.machines;
    this.deviceToken = params.deviceToken;
    this.skipMachineId = params.skipMachineId ?? null;
    this.reconcile();
  }

  dispose(): void {
    this.clearHiddenGraceTimer();
    this.unsubscribeAppState();
    this.closeAllSockets();
  }

  private onAppStateChange(state: "active" | "background" | "inactive"): void {
    if (state === "active") {
      this.clearHiddenGraceTimer();
      if (this.suspended) {
        this.suspended = false;
        this.reconcile();
      }
      return;
    }

    if (this.hiddenGraceTimer === null && !this.suspended) {
      this.hiddenGraceTimer = this.options.clock.setTimeout(() => {
        this.hiddenGraceTimer = null;
        this.suspended = true;
        this.closeAllSockets();
      }, MACHINE_EVENTS_HIDDEN_GRACE_MS);
    }
  }

  private reconcile(): void {
    if (this.suspended || this.planLimited) {
      this.closeAllSockets();
      return;
    }

    const desired = new Map<string, { readonly machine: MachineInfo; readonly url: string }>();
    for (const machine of this.machines) {
      if (machine.online === false || machine.machineId === this.skipMachineId) {
        continue;
      }
      const url = this.options.linkFor(machine);
      if (!url) {
        continue;
      }
      const key = `${machine.machineId}:${machine.enrollmentEpoch}:${this.deviceToken}`;
      desired.set(key, { machine, url });
    }

    // Close entries no longer desired
    for (const [key, entry] of this.entries) {
      if (!desired.has(key)) {
        this.stopEntry(entry);
        this.entries.delete(key);
      }
    }

    // Open newly desired entries
    for (const [key, { machine, url }] of desired) {
      if (!this.entries.has(key)) {
        const entry: ManagedSocketEntry = {
          key,
          machine,
          url,
          socket: null,
          retryTimer: null,
          attempt: 0,
          stopped: false,
        };
        this.entries.set(key, entry);
        this.openSocket(entry);
      }
    }
  }

  private openSocket(entry: ManagedSocketEntry): void {
    if (entry.stopped || this.suspended || this.planLimited) {
      return;
    }

    let socket: WebSocketLike;
    try {
      socket = this.options.socketFactory.create(entry.url);
    } catch (error) {
      const limit = this.options.deps.planLimitStateFromError(error);
      if (limit) {
        this.triggerPlanLimit(limit);
        return;
      }
      this.options.onSocketError?.(entry.machine.machineId, error);
      this.scheduleReconnect(entry);
      return;
    }

    entry.socket = socket;

    socket.onmessage = (event) => {
      if (entry.socket !== socket || entry.stopped) {
        return;
      }
      entry.attempt = 0;
      const text =
        typeof event.data === "string"
          ? event.data
          : event.data instanceof Uint8Array
            ? decodeBody(event.data)
            : decodeBody(new Uint8Array(event.data));
      const parsed = parseJsonSafe(text);
      if (parsed.ok) {
        this.options.bus.emit(entry.machine.machineId, parsed.value);
      }
    };

    // Fixed Defect #14: forward socket errors to diagnostic callback instead of silent no-op.
    socket.onerror = (error) => {
      const limit = this.options.deps.planLimitStateFromError(error);
      if (limit) {
        this.triggerPlanLimit(limit);
        return;
      }
      this.options.onSocketError?.(entry.machine.machineId, error);
    };

    socket.onclose = (event) => {
      // Contract: check planLimitStateFromCloseEvent even on already-replaced sockets.
      const limit = this.options.deps.planLimitStateFromCloseEvent(event);
      if (limit) {
        this.triggerPlanLimit(limit);
        return;
      }
      if (entry.socket !== socket || entry.stopped || this.suspended || this.planLimited) {
        return;
      }
      entry.socket = null;
      this.scheduleReconnect(entry);
    };
  }

  private scheduleReconnect(entry: ManagedSocketEntry): void {
    if (entry.stopped || this.suspended || this.planLimited || entry.retryTimer !== null) {
      return;
    }
    const delayMs = Math.min(
      MACHINE_EVENTS_RETRY_MAX_MS,
      MACHINE_EVENTS_RETRY_BASE_MS * 2 ** entry.attempt,
    );
    entry.attempt = Math.min(entry.attempt + 1, MACHINE_EVENTS_RETRY_MAX_ATTEMPT);
    entry.retryTimer = this.options.clock.setTimeout(() => {
      entry.retryTimer = null;
      this.openSocket(entry);
    }, delayMs);
  }

  private triggerPlanLimit(limit: PlanLimitState): void {
    if (this.planLimited) {
      return;
    }
    this.planLimited = true;
    this.closeAllSockets();
    this.options.onPlanLimit(limit);
  }

  private closeAllSockets(): void {
    for (const entry of this.entries.values()) {
      this.stopEntry(entry);
    }
    this.entries.clear();
  }

  private stopEntry(entry: ManagedSocketEntry): void {
    entry.stopped = true;
    if (entry.retryTimer !== null) {
      this.options.clock.clearTimeout(entry.retryTimer);
      entry.retryTimer = null;
    }
    if (entry.socket) {
      const sock = entry.socket;
      entry.socket = null;
      // Preserve onclose so planLimitStateFromCloseEvent still fires on replaced sockets.
      sock.onmessage = null;
      sock.onerror = null;
      sock.close();
    }
  }

  private clearHiddenGraceTimer(): void {
    if (this.hiddenGraceTimer !== null) {
      this.options.clock.clearTimeout(this.hiddenGraceTimer);
      this.hiddenGraceTimer = null;
    }
  }
}
