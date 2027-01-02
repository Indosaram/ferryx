import {
  ApiCallOptions,
  fetchSupervisorSnapshot,
  hasSupervisorCapability,
} from "./remoteSupervisorApi";
import {
  Clock,
  HOST_UNKNOWN,
  MachineSettledState,
  RESYNC_BOUNDARY_REASONS,
  RemoteLaneEntry,
  RemoteMachineDescriptor,
  SUPERVISION_EXPIRY_BUFFER_MS,
  SUPERVISOR_OFFLINE,
  SnapshotFetchResult,
  SupervisorApiExternalDeps,
  SupervisorEventFrame,
  SupervisorEventStream,
  SupervisorSnapshot,
  SupervisorStoreExternalDeps,
  TimerHandle,
  Unsubscribe,
} from "./types";

const RESYNC_REASON_SET: ReadonlySet<string> = new Set(RESYNC_BOUNDARY_REASONS);

/**
 * Builds the deterministic subscription key across machines.
 */
export function buildSubscriptionKey(
  machines: readonly RemoteMachineDescriptor[],
): string {
  return machines
    .map(
      (m) =>
        `${m.machineId}\u0000${m.connectionId ?? ""}\u0000${
          m.capabilities == null ? "?" : String(hasSupervisorCapability(m.capabilities))
        }`,
    )
    .join("\u0001");
}

/**
 * Determines whether an `/api/v1/events` frame requires a snapshot refetch.
 * Ignores `inventoryInvalidated` with reasons such as registration, filesystem,
 * concurrentCommit, or ownerUnavailable.
 */
export function shouldRefetchForEventFrame(
  frame: SupervisorEventFrame,
): boolean {
  if (frame.type === "supervisorChanged") {
    return true;
  }
  if (
    frame.type === "inventoryInvalidated" &&
    typeof frame.reason === "string"
  ) {
    return RESYNC_REASON_SET.has(frame.reason);
  }
  return false;
}

/**
 * Pure state transition when a snapshot fetch settles.
 * Fixes Defect #2: preserves the last known cached `snapshot` on offline/error
 * instead of wiping it to `null`, marking `isStale: true`.
 */
export function settleMachineSnapshot<TSnapshot extends SupervisorSnapshot>(
  prev: MachineSettledState<TSnapshot> | undefined,
  result: SnapshotFetchResult<TSnapshot>,
): MachineSettledState<TSnapshot> {
  if (result.kind === "ok") {
    return {
      state: "ready",
      snapshot: result.snapshot,
      error: null,
      isStale: false,
      isResyncing: false,
    };
  }
  if (result.kind === "unsupported") {
    return {
      state: "unsupported",
      snapshot: null,
      error: null,
      isStale: false,
      isResyncing: false,
    };
  }

  const isOffline =
    result.error.code === SUPERVISOR_OFFLINE ||
    result.error.code === HOST_UNKNOWN;

  const retainedSnapshot = prev?.snapshot ?? null;
  return {
    state: isOffline ? "offline" : "error",
    snapshot: retainedSnapshot,
    error: result.error,
    isStale: retainedSnapshot !== null,
    isResyncing: false,
  };
}

/**
 * Pure state transition when a machine starts connecting or resyncing (e.g., connectionId changed).
 * Fixes Defect #1: retains cached `snapshot` while resyncing instead of wiping to `null`.
 */
export function beginMachineSync<TSnapshot extends SupervisorSnapshot>(
  prev: MachineSettledState<TSnapshot> | undefined,
): MachineSettledState<TSnapshot> {
  if (prev?.snapshot) {
    return {
      state: prev.state,
      snapshot: prev.snapshot,
      error: prev.error,
      isStale: true,
      isResyncing: true,
    };
  }
  return {
    state: "loading",
    snapshot: null,
    error: null,
    isStale: false,
    isResyncing: true,
  };
}

/**
 * Prunes removed machines from the settled map.
 * Fixes Defect #3: prevents unbounded memory leak as machines are removed.
 */
export function pruneSettledMachines<TSnapshot extends SupervisorSnapshot>(
  settled: Readonly<Record<string, MachineSettledState<TSnapshot>>>,
  activeMachineIds: ReadonlySet<string>,
): Readonly<Record<string, MachineSettledState<TSnapshot>>> {
  const next: Record<string, MachineSettledState<TSnapshot>> = {};
  let changed = false;
  for (const [id, value] of Object.entries(settled)) {
    if (activeMachineIds.has(id)) {
      next[id] = value;
    } else {
      changed = true;
    }
  }
  return changed ? next : settled;
}

/**
 * Flattens lanes in `machines` array order, preserving each snapshot's `lanes` order.
 */
export function selectRemoteLanes<TSnapshot extends SupervisorSnapshot>(
  machines: readonly RemoteMachineDescriptor[],
  settled: Readonly<Record<string, MachineSettledState<TSnapshot>>>,
): readonly RemoteLaneEntry[] {
  const result: RemoteLaneEntry[] = [];
  for (const machine of machines) {
    const entry = settled[machine.machineId];
    if (!entry?.snapshot) {
      continue;
    }
    for (const lane of entry.snapshot.lanes) {
      result.push({ machineId: machine.machineId, lane });
    }
  }
  return result;
}

/**
 * Computes the minimum supervision glow expiry timestamp across all machine snapshots.
 */
export function selectEarliestSupervisionExpiry<
  TSnapshot extends SupervisorSnapshot,
>(
  machines: readonly RemoteMachineDescriptor[],
  settled: Readonly<Record<string, MachineSettledState<TSnapshot>>>,
  nowMs: number,
  deps: SupervisorStoreExternalDeps<TSnapshot>,
): number | null {
  let earliest: number | null = null;
  for (const machine of machines) {
    const snap = settled[machine.machineId]?.snapshot;
    if (!snap) {
      continue;
    }
    const next = deps.nextSupervisionExpiry(snap, nowMs);
    if (next !== null && (earliest === null || next < earliest)) {
      earliest = next;
    }
  }
  return earliest;
}

/**
 * Computes the clamped timer delay for the supervision glow expiry timer.
 * Fixes Defect #6: clamps `expiry - now + 16` to `>= 0`.
 */
export function computeExpiryTimerDelayMs(
  expiryMs: number,
  nowMs: number,
): number {
  return Math.max(0, expiryMs - nowMs + SUPERVISION_EXPIRY_BUFFER_MS);
}

export interface RemoteSupervisorStoreState<
  TSnapshot extends SupervisorSnapshot = SupervisorSnapshot,
> {
  readonly settled: Readonly<Record<string, MachineSettledState<TSnapshot>>>;
  readonly lanes: readonly RemoteLaneEntry[];
  readonly nowMs: number;
}

export type StoreListener<TSnapshot extends SupervisorSnapshot> = (
  state: RemoteSupervisorStoreState<TSnapshot>,
) => void;

interface MachineRuntime {
  readonly subscriptionKey: string;
  readonly unsubscribe: Unsubscribe;
  inFlight: boolean;
  again: boolean;
  disposed: boolean;
}

/**
 * Pure TypeScript controller for multi-machine supervisor state:
 * - Subscribes to `/api/v1/events` BEFORE initial snapshot fetch (never polls).
 * - Coalesces concurrent refetches per machine (`inFlight` + `again` = max 1 concurrent, 1 follow-up).
 * - Retains cached snapshot across reconnects and offline/error transitions.
 * - Prunes removed machines from settled state.
 * - Schedules a single clamped supervision-glow expiry timer on the injected Clock.
 */
export class RemoteSupervisorStore<
  TSnapshot extends SupervisorSnapshot = SupervisorSnapshot,
  TSetup = unknown,
  TAdopt = unknown,
> {
  private machines: readonly RemoteMachineDescriptor[] = [];
  private settled: Readonly<Record<string, MachineSettledState<TSnapshot>>> = {};
  private runtimes = new Map<string, MachineRuntime>();
  private listeners = new Set<StoreListener<TSnapshot>>();
  private expiryTimer: TimerHandle | null = null;
  private nowMs: number;
  private disposed = false;

  constructor(
    private readonly eventStream: SupervisorEventStream,
    private readonly clock: Clock,
    private readonly apiDeps: SupervisorApiExternalDeps<TSnapshot, TSetup, TAdopt>,
    private readonly storeDeps: SupervisorStoreExternalDeps<TSnapshot>,
    private readonly apiOptions?: Omit<ApiCallOptions, "clock">,
  ) {
    this.nowMs = clock.now();
  }

  getState(): RemoteSupervisorStoreState<TSnapshot> {
    return {
      settled: this.settled,
      lanes: selectRemoteLanes(this.machines, this.settled),
      nowMs: this.nowMs,
    };
  }

  subscribe(listener: StoreListener<TSnapshot>): Unsubscribe {
    this.listeners.add(listener);
    return () => {
      this.listeners.delete(listener);
    };
  }

  /**
   * Updates the active machine list. Tears down removed machines, resubscribes
   * machines whose connectionId or supervisor capability changed, and retains
   * cached snapshots while resyncing.
   */
  setMachines(nextMachines: readonly RemoteMachineDescriptor[]): void {
    if (this.disposed) {
      return;
    }

    const prevKey = buildSubscriptionKey(this.machines);
    const nextKey = buildSubscriptionKey(nextMachines);
    this.machines = [...nextMachines];

    const activeIds = new Set(nextMachines.map((m) => m.machineId));

    // Tear down removed machines
    for (const [machineId, runtime] of this.runtimes.entries()) {
      if (!activeIds.has(machineId)) {
        runtime.disposed = true;
        runtime.unsubscribe();
        this.runtimes.delete(machineId);
      }
    }

    // Prune removed machines from settled state (Defect #3)
    const pruned = pruneSettledMachines(this.settled, activeIds);
    const nextSettled: Record<string, MachineSettledState<TSnapshot>> = {
      ...pruned,
    };

    if (prevKey === nextKey && pruned === this.settled) {
      return;
    }

    for (const machine of nextMachines) {
      const subKey = buildSubscriptionKey([machine]);
      const existing = this.runtimes.get(machine.machineId);

      if (existing && existing.subscriptionKey === subKey) {
        continue;
      }

      if (existing) {
        existing.disposed = true;
        existing.unsubscribe();
        this.runtimes.delete(machine.machineId);
      }

      // If capabilities are known and lack supervisorV1, mark unsupported without subscribing
      if (
        machine.capabilities !== null &&
        !hasSupervisorCapability(machine.capabilities)
      ) {
        nextSettled[machine.machineId] = {
          state: "unsupported",
          snapshot: null,
          error: null,
          isStale: false,
          isResyncing: false,
        };
        continue;
      }

      // Retain cached snapshot while resyncing (Defect #1)
      nextSettled[machine.machineId] = beginMachineSync(
        nextSettled[machine.machineId],
      );

      const runtime: MachineRuntime = {
        subscriptionKey: subKey,
        unsubscribe: () => {},
        inFlight: false,
        again: false,
        disposed: false,
      };

      // Subscribe BEFORE initial fetch
      const unsub = this.eventStream.subscribe(
        machine.machineId,
        machine.connectionId,
        (frame) => {
          if (runtime.disposed) return;
          if (shouldRefetchForEventFrame(frame)) {
            this.triggerFetch(machine, runtime);
          }
        },
      );

      const activeRuntime: MachineRuntime = {
        ...runtime,
        unsubscribe: unsub,
      };
      this.runtimes.set(machine.machineId, activeRuntime);

      // Kick off initial fetch after subscribing
      this.triggerFetch(machine, activeRuntime);
    }

    this.settled = nextSettled;
    this.rescheduleExpiryTimer();
    this.emit();
  }

  /**
   * Manual refresh for a specific machine (or all subscribed machines if omitted).
   */
  refresh(machineId?: string): void {
    if (this.disposed) return;
    for (const machine of this.machines) {
      if (machineId !== undefined && machine.machineId !== machineId) {
        continue;
      }
      const runtime = this.runtimes.get(machine.machineId);
      if (runtime && !runtime.disposed) {
        this.triggerFetch(machine, runtime);
      }
    }
  }

  dispose(): void {
    if (this.disposed) return;
    this.disposed = true;
    for (const runtime of this.runtimes.values()) {
      runtime.disposed = true;
      runtime.unsubscribe();
    }
    this.runtimes.clear();
    if (this.expiryTimer !== null) {
      this.clock.clearTimeout(this.expiryTimer);
      this.expiryTimer = null;
    }
    this.listeners.clear();
  }

  private triggerFetch(
    machine: RemoteMachineDescriptor,
    runtime: MachineRuntime,
  ): void {
    if (runtime.disposed || this.disposed) {
      return;
    }
    if (runtime.inFlight) {
      runtime.again = true;
      return;
    }
    runtime.inFlight = true;
    runtime.again = false;

    void fetchSupervisorSnapshot(machine.fetch, this.apiDeps, {
      clock: this.clock,
      timeoutMs: this.apiOptions?.timeoutMs,
    }).then((result) => {
      if (runtime.disposed || this.disposed) {
        return;
      }
      runtime.inFlight = false;

      const nextEntry = settleMachineSnapshot(
        this.settled[machine.machineId],
        result,
      );
      this.settled = {
        ...this.settled,
        [machine.machineId]: nextEntry,
      };
      this.nowMs = this.clock.now();
      this.rescheduleExpiryTimer();
      this.emit();

      if (runtime.again) {
        runtime.again = false;
        this.triggerFetch(machine, runtime);
      }
    });
  }

  private rescheduleExpiryTimer(): void {
    if (this.expiryTimer !== null) {
      this.clock.clearTimeout(this.expiryTimer);
      this.expiryTimer = null;
    }
    const now = this.clock.now();
    const earliest = selectEarliestSupervisionExpiry(
      this.machines,
      this.settled,
      now,
      this.storeDeps,
    );
    if (earliest === null) {
      return;
    }
    const delayMs = computeExpiryTimerDelayMs(earliest, now);
    this.expiryTimer = this.clock.setTimeout(() => {
      this.expiryTimer = null;
      if (this.disposed) return;
      this.nowMs = this.clock.now();
      this.rescheduleExpiryTimer();
      this.emit();
    }, delayMs);
  }

  private emit(): void {
    const snapshot = this.getState();
    for (const listener of this.listeners) {
      listener(snapshot);
    }
  }
}
