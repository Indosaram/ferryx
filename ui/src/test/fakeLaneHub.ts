// A test double of the hub's lane lifecycle surface (`crates/ferryx-hub/src/lanes/lifecycle.rs`
// and `lifecycle_api.rs`): keys are stored as sent, `identities` copies a legacy row onto its
// canonical key once (`fill_from_legacy`), an order moves rows into the section it names
// (`store_order_row`), and a read returns sections by workspace id with rows by state rank then
// position, archived rows left out. Several viewers share one instance, the way several desktops
// share one holder.
import type {
  LaneLifecycleModel,
  LaneLifecycleState,
  LaneLifecycleTransport,
  LaneLifecycleView,
  ListedLaneIdentity,
  SidebarLaneLifecycle,
} from "../lib/sidebarPersistence";

type StoredRow = {
  worktreeKey: string;
  workspaceId: string;
  worktreePath: string;
  state: LaneLifecycleState;
  pinnedTabs: string[];
  position: number;
  revision: number;
};

const KEY_SHAPE = /^[wp]:[^/]*\/[^/]+(\/[^/]+)*$/;
const STATE_RANK: Record<LaneLifecycleState, number> = { pinned: 0, active: 1, snoozed: 1, settled: 2, archived: 3 };

/** `keyFormat: null` is a hub that predates key format 2: no `keyFormat` field and no legacy fill. */
export function createFakeLaneHub(options: { keyFormat?: number | null } = {}) {
  let keyFormat = options.keyFormat === undefined ? 2 : options.keyFormat;
  const rows = new Map<string, StoredRow>();
  const filled = new Set<string>();
  const identityCalls: ListedLaneIdentity[][] = [];
  const reorderCalls: { workspaceId: string; identifiers: string[] }[] = [];

  const effective = (row: StoredRow): LaneLifecycleState =>
    row.pinnedTabs.length > 0 && row.state !== "archived" ? "pinned" : row.state;
  const view = (row: StoredRow): LaneLifecycleView => ({
    worktreeKey: row.worktreeKey, workspaceId: row.workspaceId, worktreePath: row.worktreePath,
    state: row.state, effectiveState: effective(row), pinnedTabs: [...row.pinnedTabs], snoozedUntil: null,
    position: row.position, revision: row.revision, updatedAt: "2026-12-16T00:00:00Z",
  });
  const model = (): LaneLifecycleModel => {
    const live = [...rows.values()]
      .filter((row) => row.state !== "archived")
      .sort((left, right) => left.workspaceId.localeCompare(right.workspaceId) || left.position - right.position
        || left.worktreeKey.localeCompare(right.worktreeKey));
    const sections = new Map<string, LaneLifecycleView[]>();
    for (const row of live) sections.set(row.workspaceId, [...(sections.get(row.workspaceId) ?? []), view(row)]);
    return {
      sections: [...sections].map(([workspaceId, sectionRows]) => ({
        workspaceId,
        rows: [...sectionRows].sort((left, right) => STATE_RANK[left.effectiveState] - STATE_RANK[right.effectiveState]),
      })),
      revision: live.reduce((total, row) => total + row.revision, 0),
      ...(keyFormat === null ? {} : { keyFormat }),
    };
  };
  const requireKey = (key: string) => {
    if (!KEY_SHAPE.test(key)) throw new Error(`not a lifecycle key: ${key}`);
  };
  const pathOf = (key: string) => {
    if (!key.startsWith("p:")) return "";
    const encoded = key.slice(key.indexOf("/") + 1);
    return /^[A-Za-z]:\//.test(encoded) ? encoded : `/${encoded}`;
  };

  const transport: LaneLifecycleTransport = {
    read: async () => model(),
    reconcileIdentities: async (listed) => {
      identityCalls.push(listed.map((identity) => ({ ...identity })));
      for (const identity of listed) {
        requireKey(identity.worktreeKey);
        const canonical = rows.get(identity.worktreeKey);
        if (canonical && identity.path) canonical.worktreePath = identity.path;
        const legacyKey = identity.legacyKey;
        if (keyFormat !== 2 || !legacyKey || legacyKey === identity.worktreeKey || filled.has(identity.worktreeKey)) continue;
        const legacy = rows.get(legacyKey);
        if (!legacy) continue;
        if (!canonical) {
          rows.set(identity.worktreeKey, {
            ...legacy, pinnedTabs: [...legacy.pinnedTabs], worktreeKey: identity.worktreeKey,
            workspaceId: identity.workspaceId, worktreePath: identity.path || legacy.worktreePath, revision: 0,
          });
        } else if (canonical.state === "active" && canonical.pinnedTabs.length === 0) {
          canonical.state = legacy.state;
          canonical.pinnedTabs = [...legacy.pinnedTabs];
          canonical.revision += 1;
        }
        filled.add(identity.worktreeKey);
      }
      return model();
    },
    write: async (request) => {
      requireKey(request.worktreeKey);
      const current = rows.get(request.worktreeKey);
      if (request.expectedRevision !== undefined && (current?.revision ?? 0) !== request.expectedRevision) {
        throw new Error(`stale revision for ${request.worktreeKey}`);
      }
      const state: LaneLifecycleState = request.action === "pin"
        ? (request.pinned ? "pinned" : "active")
        : request.action === "settle" ? "settled"
          : request.action === "snooze" ? "snoozed"
            : request.action === "archive" ? "archived" : "active";
      const row: StoredRow = current
        ? { ...current, state, revision: current.revision + 1 }
        : { worktreeKey: request.worktreeKey, workspaceId: request.workspaceId, worktreePath: request.path, state,
            pinnedTabs: [], position: rows.size, revision: 1 };
      rows.set(row.worktreeKey, row);
      return view(row);
    },
    writePinTabs: async (request) => {
      requireKey(request.worktreeKey);
      const current = rows.get(request.worktreeKey);
      const row: StoredRow = current
        ? { ...current, pinnedTabs: [...request.pinnedTabs], revision: current.revision + 1 }
        : { worktreeKey: request.worktreeKey, workspaceId: request.workspaceId, worktreePath: request.path, state: "active",
            pinnedTabs: [...request.pinnedTabs], position: rows.size, revision: 1 };
      rows.set(row.worktreeKey, row);
      return view(row);
    },
    importOrder: async () => false,
    reorder: async (workspaceId, identifiers) => {
      reorderCalls.push({ workspaceId, identifiers: [...identifiers] });
      identifiers.forEach((key, position) => {
        requireKey(key);
        const current = rows.get(key);
        if (current) {
          if (current.workspaceId !== workspaceId || current.position !== position) {
            rows.set(key, { ...current, workspaceId, position, revision: current.revision + 1 });
          }
        } else {
          rows.set(key, { worktreeKey: key, workspaceId, worktreePath: pathOf(key), state: "active", pinnedTabs: [], position, revision: 1 });
        }
      });
    },
  };

  return {
    transport,
    identityCalls,
    reorderCalls,
    row: (key: string) => rows.get(key),
    /** Stores one row directly, e.g. a legacy row written by an older desktop. */
    seed(row: Pick<StoredRow, "worktreeKey" | "workspaceId" | "worktreePath"> & Partial<StoredRow>) {
      rows.set(row.worktreeKey, { state: "active", pinnedTabs: [], position: rows.size, revision: 1, ...row });
    },
    setKeyFormat(next: number | null) {
      keyFormat = next;
    },
  };
}

/** A read model shaped the way App hands it to the sidebar (`useLaneLifecycleModel`). */
export function sidebarLaneState(model: LaneLifecycleModel): {
  laneOrder: Record<string, string[]>;
  laneLifecycles: Record<string, SidebarLaneLifecycle>;
} {
  const laneOrder: Record<string, string[]> = {};
  const laneLifecycles: Record<string, SidebarLaneLifecycle> = {};
  for (const section of model.sections) {
    laneOrder[section.workspaceId] = section.rows.map((row) => row.worktreeKey);
    for (const row of section.rows) {
      laneLifecycles[row.worktreeKey] = { state: row.effectiveState, ...(row.pinnedTabs.length > 0 ? { pinnedTabs: row.pinnedTabs } : {}), pullRequest: null };
    }
  }
  return { laneOrder, laneLifecycles };
}
