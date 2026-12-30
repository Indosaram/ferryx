import {
  ACCOUNT_SESSION_CHANGED_EVENT,
  AccountSessionError,
  getAccountSidebar,
  isAccountProjectEntry,
  isStringList,
  parseAccountSidebarState,
  putAccountSidebar,
  type AccountSidebarAnswer,
  type AccountSidebarDocument,
  type AccountSidebarState,
} from "../remote/accountSession";
import type { AccountProjectEntry } from "./accountProjectIdentity";
import {
  accountSidebarDocStorageKey,
  accountSidebarPendingKeyPrefix,
  accountSidebarRejectedStorageKey,
} from "./storageKeys";
import { safeRandomUUID } from "./uuid";
import { isPrimaryWindow } from "./windowIdentity";

/**
 * Keeps this desktop's copy of the account sidebar document in step with the account server.
 *
 * Every window may edit: an edit is an intent, stored under its own `localStorage` key before
 * anything is sent, so two windows never read-modify-write one array. Exactly one window, the
 * holder of a Web Lock, long-polls the server and flushes the queue; the others follow the cached
 * document and the queue through `storage` events. Each intent is a pure function of the current
 * document, so a compare-and-set conflict is resolved by re-applying the remaining intents to the
 * server's current document.
 */

export type AccountSidebarIntent =
  | { type: "addProject"; project: AccountProjectEntry }
  | { type: "removeProject"; key: string }
  /**
   * `from` takes the new key in its place. Nothing happens once `from` is gone, so a project
   * removed elsewhere does not come back under its new key.
   */
  | { type: "renameProject"; from: string; project: AccountProjectEntry }
  /** The listed keys that still exist, in this order, then every other key in its current order. */
  | { type: "reorderProjects"; keys: string[] }
  /** The listed keys that still exist trade places among themselves; every other project stays put. */
  | { type: "reorderWithin"; keys: string[] }
  | { type: "setCollapsed"; keys: string[]; collapsed: boolean }
  | { type: "setShowWorktrees"; value: boolean | null }
  | { type: "importLocal"; projects: AccountProjectEntry[] };

/**
 * `connecting`: started from a cached document and no answer yet this run. `unauthorized`: the
 * server refused this session's token (401); nothing is retried until the account session changes.
 */
export type AccountSidebarSyncStatus =
  | "synced" | "connecting" | "offline" | "unsupported" | "signedOut" | "unauthorized" | "conflictRetrying";
/**
 * Why the document may differ from what this desktop asked for: the server refused an intent. It
 * clears on the next flush whose writes all land.
 */
export type AccountSidebarSyncReason = "rejected" | null;

export interface AccountSidebarSnapshot {
  /** The last server document plus every pending intent; null before anything is known. */
  readonly document: AccountSidebarDocument | null;
  /** The server's document at `revision`, without pending intents; null before one is known. */
  readonly confirmed: AccountSidebarDocument | null;
  readonly revision: number;
  /** Whether the server's document (possibly none yet) has been read or cached at least once. */
  readonly received: boolean;
  readonly status: AccountSidebarSyncStatus;
  readonly reason: AccountSidebarSyncReason;
  readonly pending: readonly AccountSidebarIntent[];
  /** The server refused this machine's `importLocal`; it is dead-lettered and never sent again. */
  readonly importRefused: boolean;
}

export interface AccountSidebarAccount {
  accountOrigin: string;
  sessionToken: string;
  accountId: string;
}

export interface AccountSidebarSyncOptions {
  currentAccount(): AccountSidebarAccount | null;
  self: string;
  storage?: Storage;
  /** Receives `storage` and account session events; the window by default. */
  events?: EventTarget;
  /** `navigator.locks` by default; null falls back to the primary window holding the poller. */
  locks?: Pick<LockManager, "request"> | null;
  isPrimaryWindow?: () => boolean;
  random?: () => number;
}

export const ACCOUNT_SIDEBAR_LOCK_PREFIX = "ferryx.account.sidebar-poller.";
export const SIDEBAR_RECONNECT_BASE_MS = 1_000;
export const SIDEBAR_RECONNECT_MAX_MS = 30_000;
export const SIDEBAR_UNSUPPORTED_REPROBE_MS = 10 * 60_000;
/** An answer with nothing newer than the base, sooner than this after its request, waits this long before the next GET. */
export const SIDEBAR_MIN_POLL_INTERVAL_MS = 1_000;
const MAX_CONFLICT_ROUNDS = 4;
const REJECTED_KEEP = 20;
const PENDING_SUFFIX = /^\d{13,}-[0-9A-Za-z-]+$/;
const STATUSES: readonly AccountSidebarSyncStatus[] = ["synced", "connecting", "offline", "unsupported", "unauthorized", "conflictRetrying"];

export function emptyAccountSidebarDocument(): AccountSidebarDocument {
  return { schemaVersion: 1, projects: [], collapsedKeys: [], showWorktrees: null, importedMachines: [] };
}

/** Applies one intent to `document`; `self` is the machine an `importLocal` marks as imported. */
export function applySidebarIntent(
  document: AccountSidebarDocument,
  intent: AccountSidebarIntent,
  self: string,
): AccountSidebarDocument {
  const present = new Set(document.projects.map((project) => project.key));
  switch (intent.type) {
    case "addProject":
      return present.has(intent.project.key) ? document : { ...document, projects: [...document.projects, intent.project] };
    case "removeProject":
      return present.has(intent.key)
        ? {
            ...document,
            projects: document.projects.filter((project) => project.key !== intent.key),
            collapsedKeys: document.collapsedKeys.filter((key) => key !== intent.key),
          }
        : document;
    case "renameProject":
      if (!present.has(intent.from)) return document;
      if (present.has(intent.project.key)) return applySidebarIntent(document, { type: "removeProject", key: intent.from }, self);
      return {
        ...document,
        projects: document.projects.map((project) => project.key === intent.from ? intent.project : project),
        collapsedKeys: document.collapsedKeys.map((key) => key === intent.from ? intent.project.key : key),
      };
    case "reorderProjects": {
      const listed = [...new Set(intent.keys)].filter((key) => present.has(key));
      const placed = new Set(listed);
      const byKey = new Map(document.projects.map((project) => [project.key, project]));
      return {
        ...document,
        projects: [
          ...listed.map((key) => byKey.get(key)!),
          ...document.projects.filter((project) => !placed.has(project.key)),
        ],
      };
    }
    case "reorderWithin": {
      const byKey = new Map(document.projects.map((project) => [project.key, project]));
      const listed = [...new Set(intent.keys)].filter((key) => present.has(key));
      const slots = new Set(listed);
      let next = 0;
      return { ...document, projects: document.projects.map((project) => slots.has(project.key) ? byKey.get(listed[next++])! : project) };
    }
    case "setCollapsed": {
      const keys = new Set(intent.keys);
      if (!intent.collapsed) return { ...document, collapsedKeys: document.collapsedKeys.filter((key) => !keys.has(key)) };
      const collapsed = new Set(document.collapsedKeys);
      return {
        ...document,
        collapsedKeys: [...document.collapsedKeys, ...[...keys].filter((key) => present.has(key) && !collapsed.has(key))],
      };
    }
    case "setShowWorktrees":
      return { ...document, showWorktrees: intent.value };
    case "importLocal": {
      const added: AccountProjectEntry[] = [];
      for (const project of intent.projects) {
        if (present.has(project.key)) continue;
        present.add(project.key);
        added.push(project);
      }
      return {
        ...document,
        projects: [...document.projects, ...added],
        importedMachines: document.importedMachines.includes(self) ? document.importedMachines : [...document.importedMachines, self],
      };
    }
  }
}

function parseIntent(raw: string | null): AccountSidebarIntent | null {
  let parsed: unknown;
  try {
    parsed = JSON.parse(raw ?? "null");
  } catch {
    return null;
  }
  if (!parsed || typeof parsed !== "object") return null;
  const value = parsed as Record<string, unknown>;
  switch (value.type) {
    case "addProject":
      return isAccountProjectEntry(value.project) ? { type: "addProject", project: value.project } : null;
    case "removeProject":
      return typeof value.key === "string" ? { type: "removeProject", key: value.key } : null;
    case "renameProject":
      return typeof value.from === "string" && isAccountProjectEntry(value.project)
        ? { type: "renameProject", from: value.from, project: value.project }
        : null;
    case "reorderProjects":
      return isStringList(value.keys) ? { type: "reorderProjects", keys: value.keys } : null;
    case "reorderWithin":
      return isStringList(value.keys) ? { type: "reorderWithin", keys: value.keys } : null;
    case "setCollapsed":
      return isStringList(value.keys) && typeof value.collapsed === "boolean"
        ? { type: "setCollapsed", keys: value.keys, collapsed: value.collapsed }
        : null;
    case "setShowWorktrees":
      return value.value === null || typeof value.value === "boolean" ? { type: "setShowWorktrees", value: value.value } : null;
    case "importLocal":
      return Array.isArray(value.projects) && value.projects.every(isAccountProjectEntry)
        ? { type: "importLocal", projects: value.projects }
        : null;
    default:
      return null;
  }
}

interface CachedSidebar {
  base: AccountSidebarState | null;
  status: AccountSidebarSyncStatus;
  reason: AccountSidebarSyncReason;
  importRefused: boolean;
}

function readCache(storage: Storage, accountId: string): CachedSidebar {
  try {
    const parsed = JSON.parse(storage.getItem(accountSidebarDocStorageKey(accountId)) ?? "null");
    if (parsed && typeof parsed === "object") {
      return {
        base: parsed.base === null ? null : parseAccountSidebarState(parsed.base),
        status: STATUSES.includes(parsed.status) ? parsed.status : "offline",
        reason: parsed.reason === "rejected" ? "rejected" : null,
        importRefused: parsed.importRefused === true,
      };
    }
  } catch {
    // A corrupt cache is only a stale copy; the next answer from the server replaces it.
  }
  return { base: null, status: "offline", reason: null, importRefused: false };
}

/**
 * Whether this account's cached document can stand for the project list right now: it has been
 * received once and the server last answered with a sidebar at all.
 */
export function accountSidebarCacheIsSource(accountId: string, storage: Storage = window.localStorage): boolean {
  const cached = readCache(storage, accountId);
  return cached.base !== null && cached.status !== "unsupported" && !cached.importRefused;
}

function pendingEntries(storage: Storage, accountId: string): { key: string; intent: AccountSidebarIntent | null }[] {
  const prefix = accountSidebarPendingKeyPrefix(accountId);
  const keys: string[] = [];
  for (let index = 0; index < storage.length; index += 1) {
    const key = storage.key(index);
    if (key?.startsWith(prefix) && PENDING_SUFFIX.test(key.slice(prefix.length))) keys.push(key);
  }
  keys.sort();
  return keys.map((key) => ({ key, intent: parseIntent(storage.getItem(key)) }));
}

function sameAccount(left: AccountSidebarAccount | null, right: AccountSidebarAccount | null): boolean {
  return left === right || (left !== null && right !== null && left.accountId === right.accountId &&
    left.accountOrigin === right.accountOrigin && left.sessionToken === right.sessionToken);
}

/** A revoked or expired token: retrying cannot help until the account session changes. */
function isUnauthorized(error: unknown): boolean {
  return error instanceof AccountSessionError && error.status === 401;
}

/** Parks until the session stops; `restart` on an account session change starts a new one. */
function untilStopped(signal: AbortSignal): Promise<void> {
  return new Promise((resolve) => {
    if (signal.aborted) resolve();
    else signal.addEventListener("abort", () => resolve(), { once: true });
  });
}

function sleep(ms: number, signal: AbortSignal): Promise<void> {
  return new Promise((resolve) => {
    if (signal.aborted) {
      resolve();
      return;
    }
    const done = () => {
      clearTimeout(timer);
      signal.removeEventListener("abort", done);
      resolve();
    };
    const timer = setTimeout(done, ms);
    signal.addEventListener("abort", done, { once: true });
  });
}

type FlushOutcome = "ok" | "offline" | "conflict" | "unsupported" | "unauthorized" | "stopped";

interface Session {
  account: AccountSidebarAccount;
  controller: AbortController;
  holder: boolean;
  base: AccountSidebarState | null;
  status: AccountSidebarSyncStatus;
  reason: AccountSidebarSyncReason;
  importRefused: boolean;
  /** Set when an intent arrives; the holder flushes before its next GET. */
  woken: boolean;
  parkedGet: AbortController | null;
}

/** The snapshot of a store with no account session, and of a window that runs no store. */
export const ACCOUNT_SIDEBAR_SIGNED_OUT: AccountSidebarSnapshot = {
  document: null, confirmed: null, revision: 0, received: false, status: "signedOut", reason: null, pending: [], importRefused: false,
};

export function createAccountSidebarSync(options: AccountSidebarSyncOptions) {
  const storage = options.storage ?? window.localStorage;
  const events = options.events ?? window;
  const locks = options.locks !== undefined
    ? options.locks
    : (typeof navigator !== "undefined" ? navigator.locks ?? null : null);
  const primary = options.isPrimaryWindow ?? (() => isPrimaryWindow());
  const random = options.random ?? Math.random;
  const self = options.self;
  const listeners = new Set<() => void>();
  let session: Session | null = null;
  let snapshot = ACCOUNT_SIDEBAR_SIGNED_OUT;
  let snapshotJson = JSON.stringify(snapshot);
  let lastQueuedMs = 0;
  let disposed = false;

  function refresh() {
    const s = session;
    let next = ACCOUNT_SIDEBAR_SIGNED_OUT;
    if (s) {
      const pending = pendingEntries(storage, s.account.accountId).flatMap((entry) => entry.intent ? [entry.intent] : []);
      const document = s.base === null && pending.length === 0
        ? null
        : pending.reduce((doc, intent) => applySidebarIntent(doc, intent, self), s.base?.document ?? emptyAccountSidebarDocument());
      next = {
        document, confirmed: s.base?.document ?? null, revision: s.base?.revision ?? 0, received: s.base !== null,
        status: s.status, reason: s.reason, pending, importRefused: s.importRefused,
      };
    }
    const json = JSON.stringify(next);
    if (json === snapshotJson) return;
    snapshot = next;
    snapshotJson = json;
    for (const listener of [...listeners]) listener();
  }

  /** Only the holder publishes; the other windows read what it wrote. */
  function publish(s: Session) {
    if (s.controller.signal.aborted) return;
    try {
      storage.setItem(accountSidebarDocStorageKey(s.account.accountId),
        JSON.stringify({ base: s.base, status: s.status, reason: s.reason, importRefused: s.importRefused }));
    } catch (error) {
      console.warn("Failed to cache the account sidebar", error instanceof Error ? error.message : String(error));
    }
    refresh();
  }

  function setStatus(s: Session, status: AccountSidebarSyncStatus) {
    if (s.status === status) return;
    s.status = status;
    publish(s);
  }

  function setBase(s: Session, state: AccountSidebarState, status: AccountSidebarSyncStatus = s.status) {
    s.base = state;
    s.status = status;
    publish(s);
  }

  function removeKey(key: string): boolean {
    try {
      storage.removeItem(key);
      return true;
    } catch (error) {
      console.warn("Failed to drop a sidebar intent", error instanceof Error ? error.message : String(error));
      return false;
    }
  }

  /** A refused intent leaves the queue so it never blocks the ones behind it. */
  function reject(s: Session, key: string, intent: AccountSidebarIntent | null, code: string, status: number | null): boolean {
    const recordKey = accountSidebarRejectedStorageKey(s.account.accountId);
    try {
      const previous: unknown = JSON.parse(storage.getItem(recordKey) ?? "[]");
      const records = Array.isArray(previous) ? previous : [];
      storage.setItem(recordKey, JSON.stringify([...records, { intent, code, status, at: Date.now() }].slice(-REJECTED_KEEP)));
    } catch (error) {
      console.warn("Failed to record a refused sidebar intent", error instanceof Error ? error.message : String(error));
    }
    const removed = removeKey(key);
    s.reason = "rejected";
    if (intent?.type === "importLocal") s.importRefused = true;
    if (!removed) s.status = "offline";
    publish(s);
    return removed;
  }

  async function flush(s: Session): Promise<FlushOutcome> {
    const { signal } = s.controller;
    let conflicts = 0;
    let written = false;
    let refused = false;
    // A key that cannot be removed would be sent again at once; back off instead of spinning.
    const drop = (key: string): boolean => {
      if (removeKey(key)) return true;
      setStatus(s, "offline");
      return false;
    };
    for (;;) {
      if (signal.aborted) return "stopped";
      const [next] = pendingEntries(storage, s.account.accountId);
      if (!next) {
        // Every write of this flush landed: an earlier refusal no longer describes the document.
        if (written && !refused && s.reason !== null) {
          s.reason = null;
          publish(s);
        }
        return "ok";
      }
      if (!next.intent) {
        refused = true;
        if (!reject(s, next.key, null, "MALFORMED_INTENT", null)) return "offline";
        continue;
      }
      const base = s.base?.document ?? emptyAccountSidebarDocument();
      const document = applySidebarIntent(base, next.intent, self);
      // Against an unknown base even a no-op must reach the server, which answers with its state.
      if (s.base !== null && JSON.stringify(document) === JSON.stringify(base)) {
        if (!drop(next.key)) return "offline";
        refresh();
        continue;
      }
      try {
        const saved = await putAccountSidebar(s.account.accountOrigin, s.account.sessionToken,
          s.base?.revision ?? 0, self, document, signal);
        if (signal.aborted) return "stopped";
        // Cache first, then drop the intent, so no window ever shows the edit missing.
        setBase(s, saved, "synced");
        written = true;
        if (!drop(next.key)) return "offline";
        refresh();
      } catch (error) {
        if (signal.aborted) return "stopped";
        const failure = error instanceof AccountSessionError ? error : null;
        if (failure?.status === 409) {
          let current: AccountSidebarState;
          try {
            current = parseAccountSidebarState((failure.details as { current?: unknown } | undefined)?.current);
          } catch {
            setStatus(s, "offline");
            return "offline";
          }
          conflicts += 1;
          setBase(s, current);
          if (conflicts > MAX_CONFLICT_ROUNDS) {
            setStatus(s, "conflictRetrying");
            return "conflict";
          }
          continue;
        }
        if (failure?.status === 400 || failure?.status === 413) {
          refused = true;
          if (!reject(s, next.key, next.intent, failure.code, failure.status)) return "offline";
          continue;
        }
        if (failure?.status === 404) {
          setStatus(s, "unsupported");
          return "unsupported";
        }
        if (isUnauthorized(failure)) {
          setStatus(s, "unauthorized");
          return "unauthorized";
        }
        setStatus(s, "offline");
        return "offline";
      }
    }
  }

  async function poll(s: Session) {
    const { signal } = s.controller;
    let failures = 0;
    // The first GET of a session, and the first after a failure, answers at once so the status
    // is known without waiting out a 25 s park.
    let immediate = true;
    const backoff = () => {
      const cap = Math.min(SIDEBAR_RECONNECT_MAX_MS, SIDEBAR_RECONNECT_BASE_MS * 2 ** failures);
      failures += 1;
      immediate = true;
      return sleep(cap / 2 + (random() * cap) / 2, signal);
    };
    while (!signal.aborted) {
      s.woken = false;
      if (pendingEntries(storage, s.account.accountId).length > 0) {
        const outcome = await flush(s);
        if (outcome === "stopped") return;
        if (outcome === "unauthorized") {
          await untilStopped(signal);
          return;
        }
        if (outcome === "unsupported") {
          immediate = true;
          await sleep(SIDEBAR_UNSUPPORTED_REPROBE_MS, signal);
          continue;
        }
        if (outcome !== "ok") {
          await backoff();
          continue;
        }
        failures = 0;
      }
      if (s.woken) continue;
      const get = new AbortController();
      const stop = () => get.abort();
      signal.addEventListener("abort", stop, { once: true });
      s.parkedGet = get;
      const started = Date.now();
      const afterRevision = immediate ? null : s.base?.revision ?? 0;
      // The revision no answer may go below: the one this GET names, else the base it was sent
      // from (a GET without `afterRevision` after start from a cache, a backoff or a reprobe).
      const floor = afterRevision ?? s.base?.revision ?? null;
      let answer: AccountSidebarAnswer;
      try {
        answer = await getAccountSidebar(s.account.accountOrigin, s.account.sessionToken, afterRevision, get.signal);
      } catch (error) {
        if (signal.aborted) return;
        // Aborted by a new intent: flush it now rather than after the park.
        if (get.signal.aborted) continue;
        if (isUnauthorized(error)) {
          setStatus(s, "unauthorized");
          await untilStopped(signal);
          return;
        }
        setStatus(s, "offline");
        await backoff();
        continue;
      } finally {
        s.parkedGet = null;
        signal.removeEventListener("abort", stop);
      }
      if (signal.aborted) return;
      if (answer.kind === "unsupported") {
        setStatus(s, "unsupported");
        immediate = true;
        await sleep(SIDEBAR_UNSUPPORTED_REPROBE_MS, signal);
        continue;
      }
      failures = 0;
      immediate = false;
      // A lagging replica can answer with a revision older than the base: keep the newer base
      // rather than rewinding every window to the older document.
      const newer = floor === null || answer.revision >= floor;
      if (answer.kind === "state" && newer) setBase(s, { revision: answer.revision, document: answer.document }, "synced");
      else setStatus(s, "synced");
      // An answer at once with nothing newer (a server that does not park, or a lagging replica
      // answering an older revision) must not make this spin.
      const nothingNewer = answer.kind === "unchanged" ||
        (floor !== null && (answer.revision < floor || (afterRevision !== null && answer.revision === floor)));
      if (nothingNewer && Date.now() - started < SIDEBAR_MIN_POLL_INTERVAL_MS) {
        await sleep(SIDEBAR_MIN_POLL_INTERVAL_MS, signal);
      }
    }
  }

  function hold(s: Session) {
    const run = async () => {
      if (s.controller.signal.aborted) return;
      s.holder = true;
      // A cached `synced` (or a refusal of an older token) may be days old: nothing is confirmed
      // until this run's first answer.
      if (s.status === "synced" || s.status === "unauthorized") {
        s.status = "connecting";
        publish(s);
      }
      try {
        await poll(s);
      } catch (error) {
        console.error("Account sidebar sync stopped", error instanceof Error ? error.message : String(error));
      } finally {
        s.holder = false;
      }
    };
    if (!locks) {
      if (primary()) void run();
      return;
    }
    // A waiting request: when the holder window closes, the next window takes over.
    locks.request(`${ACCOUNT_SIDEBAR_LOCK_PREFIX}${s.account.accountId}`, { signal: s.controller.signal }, run)
      .catch((error: unknown) => {
        if (s.controller.signal.aborted) return;
        console.warn("Account sidebar lock unavailable", error instanceof Error ? error.message : String(error));
        if (primary()) void run();
      });
  }

  function wake(s: Session) {
    s.woken = true;
    s.parkedGet?.abort();
  }

  function start() {
    const account = disposed ? null : options.currentAccount();
    if (!account) {
      session = null;
      refresh();
      return;
    }
    const cached = readCache(storage, account.accountId);
    const s: Session = {
      account, controller: new AbortController(), holder: false,
      base: cached.base, status: cached.status, reason: cached.reason, importRefused: cached.importRefused,
      woken: false, parkedGet: null,
    };
    session = s;
    refresh();
    hold(s);
  }

  /** Sign-out or an account switch stops the loop; no account's cache or queue is touched. */
  function restart() {
    session?.controller.abort();
    session = null;
    start();
  }

  function onStorage(event: Event) {
    const { key, newValue } = event as StorageEvent;
    const s = session;
    if (s && key !== null) {
      const accountId = s.account.accountId;
      if (key === accountSidebarDocStorageKey(accountId)) {
        if (!s.holder) {
          const cached = readCache(storage, accountId);
          s.base = cached.base;
          s.status = cached.status;
          s.reason = cached.reason;
          s.importRefused = cached.importRefused;
        }
        refresh();
        return;
      }
      if (key.startsWith(accountSidebarPendingKeyPrefix(accountId))) {
        refresh();
        if (s.holder && newValue !== null) wake(s);
        return;
      }
    }
    if (!sameAccount(s?.account ?? null, options.currentAccount())) restart();
  }

  events.addEventListener(ACCOUNT_SESSION_CHANGED_EVENT, restart);
  events.addEventListener("storage", onStorage);
  start();

  return {
    get document() { return snapshot.document; },
    get revision() { return snapshot.revision; },
    get status() { return snapshot.status; },
    get reason() { return snapshot.reason; },
    get pending() { return snapshot.pending; },
    getSnapshot(): AccountSidebarSnapshot {
      return snapshot;
    },
    subscribe(listener: () => void): () => void {
      listeners.add(listener);
      return () => { listeners.delete(listener); };
    },
    /** Queues an edit durably; false when signed out or the queue cannot be written. */
    apply(intent: AccountSidebarIntent): boolean {
      const s = session;
      if (!s) return false;
      // Strictly increasing per window, so one window's intents keep their order in the key sort.
      lastQueuedMs = Math.max(Date.now(), lastQueuedMs + 1);
      const key = `${accountSidebarPendingKeyPrefix(s.account.accountId)}${String(lastQueuedMs).padStart(13, "0")}-${safeRandomUUID()}`;
      try {
        storage.setItem(key, JSON.stringify(intent));
      } catch (error) {
        console.warn("Failed to queue a sidebar edit", error instanceof Error ? error.message : String(error));
        return false;
      }
      refresh();
      if (s.holder) wake(s);
      return true;
    },
    dispose() {
      disposed = true;
      events.removeEventListener(ACCOUNT_SESSION_CHANGED_EVENT, restart);
      events.removeEventListener("storage", onStorage);
      session?.controller.abort();
      session = null;
      listeners.clear();
    },
  };
}

export type AccountSidebarSync = ReturnType<typeof createAccountSidebarSync>;
