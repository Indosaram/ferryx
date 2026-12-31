import type { ProjectGroup } from "./projectGrouping";
import {
  laneLifecycleKey,
  LaneLifecycleError,
  worktreeLifecycleIdentity,
  type LaneLifecycleState,
  type LaneOwnerOf,
} from "./sidebarPersistence";
import {
  SIDEBAR_WORKTREE_ORDER_OUTBOX_PREFIX,
  worktreeOrderOutboxStorageKey,
} from "./storageKeys";
import type { Worktree } from "./types";
import { safeRandomUUID } from "./uuid";
import { TimeoutError } from "./withTimeout";
import { groupSectionId } from "./accountProjectIdentity";

/**
 * Format-independent descriptor for one dragged row so an offline outbox entry can be
 * dynamically re-projected onto key format 2 (`<machineId>~<workspaceId>`) or a newly formed
 * mixed-machine group section whenever the holder reconnects.
 */
export type PendingWorktreeRowRef = {
  readonly worktreePath: string;
  readonly rowWorkspaceId?: string;
  readonly worktreeSlug?: string | null;
  readonly branch?: string | null;
  readonly fallbackKey: string;
};

export type PendingWorktreeOrderStatus = "pending" | "retrying" | "rejected";

export type PendingWorktreeOrderEntry = {
  /** Per-drag UUID (`safeRandomUUID`); prevents multi-window CAS collisions. */
  readonly writeId: string;
  /** Sidebar group id that owns this outbox storage key. */
  readonly groupId: string;
  /** Section id at drag time (fallback when the group is not currently resolved). */
  readonly sectionId: string;
  /** Format-independent ordered row descriptors for dynamic key-format re-projection. */
  readonly rows: readonly PendingWorktreeRowRef[];
  /** Lifecycle keys at drag time (fallback when `rows` is empty or group not resolved). */
  readonly keys: readonly string[];
  /** Sortable ids for localStorage fallback persistence. */
  readonly sortableIds: readonly string[];
  readonly updatedAtMs: number;
  readonly status: PendingWorktreeOrderStatus;
  readonly lastError?: string;
};

export type WorktreeOrderOutboxMap = Readonly<Record<string, PendingWorktreeOrderEntry>>;

export type WorktreeReorderIntent = {
  readonly groupId: string;
  readonly sectionId: string;
  readonly rows: readonly PendingWorktreeRowRef[];
  readonly keys: readonly string[];
  readonly sortableIds: readonly string[];
};

export type WorktreeOrderErrorKind = "unsupported" | "retrying" | "rejected";

export const WORKTREE_ORDER_FLUSH_LOCK = "ferryx.lanes.order-flush";

const UNSUPPORTED_CODES = new Set([
  "DAEMON_UPGRADE_REQUIRED",
  "HUB_FEATURE_NOT_COMPILED",
  "LANE_LIFECYCLE_UNSUPPORTED",
]);

const RETRYABLE_CODES = new Set([
  "SUPERVISOR_STANDBY",
  "SUPERVISOR_UNAVAILABLE",
  "SUPERVISOR_HOLDER_UNREACHABLE",
  "SUPERVISOR_NOT_HOSTED",
  "SUPERVISOR_HOLDER_OUTDATED",
  "SUPERVISOR_HOLDER_REPAIR_REQUIRED",
  "DAEMON_BUSY",
  "DAEMON_RETIRING",
  "RATE_LIMITED",
  "TIMEOUT",
  "IO_ERROR",
  "NETWORK_ERROR",
  "BUSY",
  "SQLITE_BUSY",
  "INTERNAL_ERROR",
]);

/** Classifies a lane-order save failure into local-fallback, retryable-outbox, or permanent rejection. */
export function classifyWorktreeOrderError(error: unknown): WorktreeOrderErrorKind {
  if (error instanceof TimeoutError) return "retrying";
  if (error instanceof TypeError) return "retrying";
  if (error instanceof LaneLifecycleError) {
    if (error.fromHttpFallback && error.status === 404) return "unsupported";
    if (error.code && UNSUPPORTED_CODES.has(error.code)) return "unsupported";
    if (error.code && RETRYABLE_CODES.has(error.code)) return "retrying";
    if (error.status !== undefined && (error.status === 408 || error.status === 429 || error.status >= 500)) {
      return "retrying";
    }
    return "rejected";
  }
  if (error && typeof error === "object") {
    const code = typeof (error as { code?: unknown }).code === "string"
      ? (error as { code: string }).code
      : undefined;
    if (code && UNSUPPORTED_CODES.has(code)) return "unsupported";
    if (code && RETRYABLE_CODES.has(code)) return "retrying";
    const name = typeof (error as { name?: unknown }).name === "string"
      ? (error as { name: string }).name
      : undefined;
    if (name === "TimeoutError") return "retrying";
  }
  return "rejected";
}

function defaultStorage(): Storage | null {
  try {
    return typeof window !== "undefined" ? window.localStorage : null;
  } catch {
    return null;
  }
}

// Used ONLY when `storage` is null or throws (Safari private mode / quota exceeded),
// scoped per `Storage` instance so normal `localStorage.clear()` between tests never leaks state
// and quota-exceeded writes remain readable even when `storage.length`/`getItem` do not throw.
const nullStorageFallback = new Map<string, PendingWorktreeOrderEntry>();
const storageFallbacks = new WeakMap<Storage, Map<string, PendingWorktreeOrderEntry>>();
const outboxListeners = new Set<() => void>();

function fallbackMapFor(storage: Storage | null, create = false): Map<string, PendingWorktreeOrderEntry> | undefined {
  if (!storage) return nullStorageFallback;
  let map = storageFallbacks.get(storage);
  if (!map && create) {
    map = new Map<string, PendingWorktreeOrderEntry>();
    storageFallbacks.set(storage, map);
  }
  return map;
}

function notifyOutboxListeners(): void {
  for (const listener of [...outboxListeners]) listener();
}

export function subscribeWorktreeOrderOutbox(listener: () => void): () => void {
  outboxListeners.add(listener);
  const onStorage = (event: StorageEvent) => {
    if (event.key === null || event.key.startsWith(SIDEBAR_WORKTREE_ORDER_OUTBOX_PREFIX)) {
      listener();
    }
  };
  if (typeof window !== "undefined") {
    window.addEventListener("storage", onStorage);
  }
  return () => {
    outboxListeners.delete(listener);
    if (typeof window !== "undefined") {
      window.removeEventListener("storage", onStorage);
    }
  };
}

function parseRowRef(value: unknown): PendingWorktreeRowRef | null {
  if (!value || typeof value !== "object") return null;
  const raw = value as Record<string, unknown>;
  if (typeof raw.worktreePath !== "string" || typeof raw.fallbackKey !== "string") return null;
  return {
    worktreePath: raw.worktreePath,
    ...(typeof raw.rowWorkspaceId === "string" ? { rowWorkspaceId: raw.rowWorkspaceId } : {}),
    ...(typeof raw.worktreeSlug === "string" || raw.worktreeSlug === null ? { worktreeSlug: raw.worktreeSlug } : {}),
    ...(typeof raw.branch === "string" || raw.branch === null ? { branch: raw.branch } : {}),
    fallbackKey: raw.fallbackKey,
  };
}

function parseOutboxEntry(raw: string | null): PendingWorktreeOrderEntry | null {
  if (!raw) return null;
  try {
    const parsed: unknown = JSON.parse(raw);
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) return null;
    const obj = parsed as Record<string, unknown>;
    if (
      typeof obj.writeId !== "string" ||
      typeof obj.groupId !== "string" ||
      typeof obj.sectionId !== "string" ||
      !Array.isArray(obj.keys) || !obj.keys.every((k) => typeof k === "string") ||
      !Array.isArray(obj.sortableIds) || !obj.sortableIds.every((id) => typeof id === "string") ||
      typeof obj.updatedAtMs !== "number" || !Number.isFinite(obj.updatedAtMs) ||
      (obj.status !== "pending" && obj.status !== "retrying" && obj.status !== "rejected")
    ) {
      return null;
    }
    const rows = Array.isArray(obj.rows)
      ? obj.rows.map(parseRowRef).filter((item): item is PendingWorktreeRowRef => item !== null)
      : [];
    return {
      writeId: obj.writeId,
      groupId: obj.groupId,
      sectionId: obj.sectionId,
      rows,
      keys: obj.keys,
      sortableIds: obj.sortableIds,
      updatedAtMs: obj.updatedAtMs,
      status: obj.status,
      ...(typeof obj.lastError === "string" ? { lastError: obj.lastError } : {}),
    };
  } catch {
    return null;
  }
}

export function createOutboxEntry(
  intent: WorktreeReorderIntent,
  status: PendingWorktreeOrderStatus = "pending",
  nowMs = Date.now(),
): PendingWorktreeOrderEntry {
  return {
    writeId: safeRandomUUID(),
    groupId: intent.groupId,
    sectionId: intent.sectionId,
    rows: [...intent.rows],
    keys: deduplicateStrings(intent.keys),
    sortableIds: deduplicateStrings(intent.sortableIds),
    updatedAtMs: nowMs,
    status,
  };
}

export function readWorktreeOrderOutboxEntry(
  groupId: string,
  storage: Storage | null = defaultStorage(),
): PendingWorktreeOrderEntry | null {
  const fallback = fallbackMapFor(storage);
  if (!storage) return fallback?.get(groupId) ?? null;
  if (fallback?.has(groupId)) return fallback.get(groupId) ?? null;
  try {
    return parseOutboxEntry(storage.getItem(worktreeOrderOutboxStorageKey(groupId)));
  } catch {
    return fallback?.get(groupId) ?? null;
  }
}

export function loadWorktreeOrderOutbox(
  storage: Storage | null = defaultStorage(),
): Record<string, PendingWorktreeOrderEntry> {
  const entries: Record<string, PendingWorktreeOrderEntry> = {};
  const fallback = fallbackMapFor(storage);
  if (!storage) {
    if (fallback) {
      for (const [groupId, entry] of fallback) entries[groupId] = entry;
    }
    return entries;
  }
  try {
    for (let i = 0; i < storage.length; i += 1) {
      const key = storage.key(i);
      if (!key || !key.startsWith(SIDEBAR_WORKTREE_ORDER_OUTBOX_PREFIX)) continue;
      const entry = parseOutboxEntry(storage.getItem(key));
      if (entry) entries[entry.groupId] = entry;
    }
  } catch {
    // Fall through to merge any quota/private-mode fallback entries for this storage instance.
  }
  if (fallback) {
    for (const [groupId, entry] of fallback) entries[groupId] = entry;
  }
  return entries;
}

export function writeWorktreeOrderOutboxEntry(
  entry: PendingWorktreeOrderEntry,
  storage: Storage | null = defaultStorage(),
): void {
  if (!storage) {
    fallbackMapFor(null, true)!.set(entry.groupId, entry);
    notifyOutboxListeners();
    return;
  }
  try {
    storage.setItem(worktreeOrderOutboxStorageKey(entry.groupId), JSON.stringify(entry));
    fallbackMapFor(storage)?.delete(entry.groupId);
  } catch {
    fallbackMapFor(storage, true)!.set(entry.groupId, entry);
  }
  notifyOutboxListeners();
}

/**
 * Compare-and-swap delete: removes the stored entry ONLY when its `writeId` still matches,
 * preventing an older flush completion from erasing a newer drag from this or another window.
 */
export function removeWorktreeOrderOutboxEntryIfMatches(
  groupId: string,
  writeId: string,
  storage: Storage | null = defaultStorage(),
): boolean {
  const current = readWorktreeOrderOutboxEntry(groupId, storage);
  if (!current || current.writeId !== writeId) return false;
  if (!storage) {
    fallbackMapFor(null)?.delete(groupId);
    notifyOutboxListeners();
    return true;
  }
  try {
    storage.removeItem(worktreeOrderOutboxStorageKey(groupId));
    fallbackMapFor(storage)?.delete(groupId);
  } catch {
    fallbackMapFor(storage)?.delete(groupId);
  }
  notifyOutboxListeners();
  return true;
}

/** Compare-and-swap status update: updates ONLY when `writeId` still matches. */
export function updateWorktreeOrderOutboxEntryIfMatches(
  groupId: string,
  writeId: string,
  patch: Partial<Pick<PendingWorktreeOrderEntry, "status" | "lastError" | "sectionId" | "keys">>,
  storage: Storage | null = defaultStorage(),
): PendingWorktreeOrderEntry | null {
  const current = readWorktreeOrderOutboxEntry(groupId, storage);
  if (!current || current.writeId !== writeId) return null;
  const next: PendingWorktreeOrderEntry = { ...current, ...patch };
  writeWorktreeOrderOutboxEntry(next, storage);
  return next;
}

/** Removes an outbox entry only if its current status is `"rejected"`. */
export function clearRejectedWorktreeOrderOutboxEntry(
  groupId: string,
  storage: Storage | null = defaultStorage(),
): boolean {
  const current = readWorktreeOrderOutboxEntry(groupId, storage);
  if (!current || current.status !== "rejected") return false;
  return removeWorktreeOrderOutboxEntryIfMatches(groupId, current.writeId, storage);
}

function deduplicateStrings(values: readonly string[]): string[] {
  const seen = new Set<string>();
  const out: string[] = [];
  for (const value of values) {
    if (!value || seen.has(value)) continue;
    seen.add(value);
    out.push(value);
  }
  return out;
}

function projectRowKey(
  row: PendingWorktreeRowRef,
  groupId: string,
  ownerOf?: LaneOwnerOf,
): string {
  const synthetic: Worktree = {
    path: row.worktreePath,
    head: "",
    branch: row.branch ?? null,
    bare: false,
    detached: false,
    locked: null,
    prunable: null,
    ...(row.rowWorkspaceId ? { workspaceId: row.rowWorkspaceId } : {}),
  };
  try {
    const computed = worktreeLifecycleIdentity(synthetic, groupId, ownerOf);
    // If `worktreeSlug` was known from backend identity (custom branch prefix) while `branch`
    // alone didn't carry a default prefix, preserve the managed slug under the resolved owner.
    if (row.worktreeSlug && !computed.worktreeKey.startsWith("w:")) {
      const viewerWs = row.rowWorkspaceId ?? groupId;
      const owner = viewerWs ? ownerOf?.(viewerWs) ?? null : null;
      return laneLifecycleKey({
        workspaceId: owner ? owner.workspaceId : viewerWs,
        path: row.worktreePath,
        worktreeSlug: row.worktreeSlug,
        machineId: owner?.machineId ?? null,
      });
    }
    return computed.worktreeKey;
  } catch {
    return row.fallbackKey;
  }
}

/**
 * Re-projects one outbox entry onto the live `(sectionId, keys)` for the current `projectGroups`
 * and `ownerOf`, filtering out any currently archived keys and deduplicating while preserving
 * first occurrence.
 */
export function projectOutboxEntry(
  entry: PendingWorktreeOrderEntry,
  groups: readonly Pick<ProjectGroup, "groupId" | "primaryProject" | "memberProjects">[],
  ownerOf?: LaneOwnerOf,
  lifecycleByKey?: Readonly<Record<string, LaneLifecycleState | undefined>>,
): { readonly sectionId: string; readonly keys: string[] } {
  const group = groups.find(
    (candidate) =>
      candidate.groupId === entry.groupId ||
      candidate.primaryProject.workspaceId === entry.groupId ||
      candidate.memberProjects.some((member) => member.workspaceId === entry.groupId),
  );
  const sectionId = group ? groupSectionId(group, ownerOf) : entry.sectionId;
  const rawKeys = entry.rows.length > 0
    ? entry.rows.map((row) => projectRowKey(row, group?.groupId ?? entry.groupId, ownerOf))
    : [...entry.keys];
  const filtered = lifecycleByKey
    ? rawKeys.filter((key) => lifecycleByKey[key] !== "archived")
    : rawKeys;
  return { sectionId, keys: deduplicateStrings(filtered) };
}

/**
 * Produces the effective `laneOrder` map by overlaying every outbox entry (dynamically
 * re-projected onto the current `sectionId` and key format) on top of confirmed server `laneOrder`.
 */
export function overlayOutboxOnLaneOrder(
  laneOrder: Readonly<Record<string, readonly string[]>> | undefined,
  outbox: WorktreeOrderOutboxMap | undefined,
  groups: readonly Pick<ProjectGroup, "groupId" | "primaryProject" | "memberProjects">[],
  ownerOf?: LaneOwnerOf,
  lifecycleByKey?: Readonly<Record<string, LaneLifecycleState | undefined>>,
): Readonly<Record<string, readonly string[]>> | undefined {
  const entries = outbox ? Object.values(outbox) : [];
  if (entries.length === 0) return laneOrder;
  // Apply entries oldest-to-newest so if two offline entries later merge onto the same
  // `projected.sectionId`, the most recent drag deterministically wins.
  const orderedEntries = entries.length > 1
    ? [...entries].sort((left, right) => left.updatedAtMs - right.updatedAtMs)
    : entries;
  const merged: Record<string, readonly string[]> = laneOrder ? { ...laneOrder } : {};
  for (const entry of orderedEntries) {
    const projected = projectOutboxEntry(entry, groups, ownerOf, lifecycleByKey);
    if (projected.keys.length > 0) {
      merged[projected.sectionId] = projected.keys;
    }
  }
  return merged;
}

export function worktreeOrderAlertText(outbox: WorktreeOrderOutboxMap | undefined): string | null {
  if (!outbox) return null;
  const entries = Object.values(outbox);
  if (entries.some((entry) => entry.status === "rejected")) {
    return "Could not save worktree order. The displayed order is temporary.";
  }
  if (entries.some((entry) => entry.status === "retrying")) {
    return "Could not save worktree order right now. Your order is saved locally and will sync automatically.";
  }
  return null;
}

/** Runs `work` under the cross-window order-flush Web Lock when available (only during active flush). */
export async function withWorktreeOrderFlushLock<T>(
  work: () => Promise<T>,
  locks: Pick<LockManager, "request"> | null = typeof navigator !== "undefined" ? navigator.locks ?? null : null,
): Promise<T> {
  if (!locks) return work();
  let entered = false;
  try {
    return await locks.request(WORKTREE_ORDER_FLUSH_LOCK, async () => {
      entered = true;
      return work();
    });
  } catch (error) {
    if (entered) throw error;
    return work();
  }
}
