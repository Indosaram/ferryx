import { isPrivateBrowserProfileId } from "./browserSettings";
import type { FilePreviewSource } from "./filePreviewTypes";
import { BROWSER_CLOSED_TABS_STORAGE_KEY } from "./storageKeys";

export type ClosedBrowserTab = {
  kind: "browser";
  url: string;
  profileId?: string;
  worktreePath?: string;
};

export type ClosedFileTab = {
  kind: "file";
  source: FilePreviewSource;
  request: {
    path: string;
    backendSessionId: string;
    line: number | null;
    col: number | null;
  };
};

export type ClosedTab = ClosedBrowserTab | ClosedFileTab;

export type ClosedTabStack = {
  /**
   * Records a closed tab. With `settled` (the close itself), the entry is pending until that
   * settles: the tab still exists, so reopening it then would duplicate it.
   */
  push(entry: ClosedTab, settled?: Promise<unknown>): void;
  /** The most recent entry, or null when there is none or its close has not settled yet. */
  pop(): ClosedTab | null;
  /** Withdraws an entry pushed for a close that did not happen (matched by identity). */
  remove(entry: ClosedTab): void;
  size(): number;
};

type ClosedTabStorage = Pick<Storage, "getItem" | "setItem">;

function isClosedBrowserTab(value: unknown): value is ClosedBrowserTab {
  if (!value || typeof value !== "object") return false;
  const entry = value as Record<string, unknown>;
  return entry.kind === "browser"
    && typeof entry.url === "string"
    && (entry.profileId === undefined || typeof entry.profileId === "string")
    && (entry.worktreePath === undefined || typeof entry.worktreePath === "string");
}

/** Only browser entries outlive a restart: a file entry names a backend session that is gone by
 * then. Private-profile tabs never reach disk. */
function isPersistable(entry: ClosedTab): entry is ClosedBrowserTab {
  return entry.kind === "browser" && Boolean(entry.url) && !isPrivateBrowserProfileId(entry.profileId);
}

function loadPersisted(storage: ClosedTabStorage, limit: number): ClosedTab[] {
  try {
    const raw = storage.getItem(BROWSER_CLOSED_TABS_STORAGE_KEY);
    if (!raw) return [];
    const parsed: unknown = JSON.parse(raw);
    if (!Array.isArray(parsed)) return [];
    return parsed.filter(isClosedBrowserTab).filter(isPersistable).slice(-limit);
  } catch (error) {
    console.warn("Ferryx could not read the closed-tab list", error);
    return [];
  }
}

/**
 * Most-recently-closed tabs for "reopen closed tab". With `storage`, browser entries (never
 * private ones) are written through so the list survives a restart.
 */
export function createClosedTabStack(limit = 50, storage: ClosedTabStorage | null = null): ClosedTabStack {
  const maxLimit = Math.max(0, limit);
  const entries: ClosedTab[] = storage && maxLimit > 0 ? loadPersisted(storage, maxLimit) : [];
  const pending = new Set<ClosedTab>();

  const persist = () => {
    if (!storage) return;
    try {
      storage.setItem(BROWSER_CLOSED_TABS_STORAGE_KEY, JSON.stringify(entries.filter(isPersistable)));
    } catch (error) {
      console.warn("Ferryx could not save the closed-tab list", error);
    }
  };

  return {
    push(entry: ClosedTab, settled?: Promise<unknown>): void {
      if (maxLimit === 0) return;
      if (settled) {
        pending.add(entry);
        const release = () => { pending.delete(entry); };
        void settled.then(release, release);
      }
      entries.push(entry);
      while (entries.length > maxLimit) {
        entries.shift();
      }
      persist();
    },
    pop(): ClosedTab | null {
      while (entries.length > 0) {
        if (pending.has(entries[entries.length - 1])) return null;
        const entry = entries.pop()!;
        if (entry.kind === "browser" && !entry.url) {
          continue;
        }
        persist();
        return entry;
      }
      return null;
    },
    remove(entry: ClosedTab): void {
      const index = entries.lastIndexOf(entry);
      pending.delete(entry);
      if (index < 0) return;
      entries.splice(index, 1);
      persist();
    },
    size(): number {
      return entries.length;
    },
  };
}

let shared: ClosedTabStack | null = null;

/** The one closed-tab stack every surface (worktree tabs, split panes, Browser mode) pushes to
 * and reopens from, backed by `localStorage`. */
export function sharedClosedTabStack(): ClosedTabStack {
  if (!shared) {
    let storage: ClosedTabStorage | null = null;
    try {
      storage = typeof window !== "undefined" ? window.localStorage : null;
    } catch {
      storage = null;
    }
    shared = createClosedTabStack(50, storage);
  }
  return shared;
}
