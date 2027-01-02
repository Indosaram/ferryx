import { useCallback, useEffect, useLayoutEffect, useMemo, useReducer, useRef, useState, useSyncExternalStore } from "react";

import { ACCOUNT_SESSION_CHANGED_EVENT, getStoredAccount, type AccountSidebarDocument } from "../remote/accountSession";
import { remoteHostStore } from "../state/remoteHostStore";
import { updateListingFailures } from "../state/worktreeListingFailures";
import {
  accountProjectEntry,
  createAccountProjectIdentity,
  desktopAccountProjectIdentityDependencies,
  forgetSelfMachineId,
  isAccountProjectPlaceholder,
  selfMachineId,
  type AccountProjectEntry,
  type AccountProjectResolution,
  type AccountProjectUnavailable,
} from "./accountProjectIdentity";
import {
  ACCOUNT_SIDEBAR_SIGNED_OUT,
  createAccountSidebarSync,
  emptyAccountSidebarDocument,
  type AccountSidebarIntent,
  type AccountSidebarSnapshot,
  type AccountSidebarSync,
  type AccountSidebarSyncReason,
  type AccountSidebarSyncStatus,
} from "./accountSidebarSync";
import { releaseAccountSidebarView, setAccountSidebarView, type AccountSidebarView } from "./accountSidebarView";
import { ACCOUNT_PLACEHOLDER_PREFIX, isAccountPlaceholderWorkspaceId } from "./effectiveProjects";
import { getPairedHostReachability, subscribePairedHostReachability } from "./pairedHostReachability";
import { pairedDuplicateMatcher } from "./projectPromotion";
import { useSshHosts } from "./sshHosts";
import {
  parseSessionsKeptOnRemove,
  pruneSessionsKeptOnRemove,
  sessionsKeptOnRemoveSnapshot,
  subscribeSessionsKeptOnRemove,
  type SessionsKeptEntry,
} from "./sessionsKeptOnRemove";
import { getCachedSshHosts } from "./sshHosts";
import { accountSidebarSyncedKeysStorageKey, accountSidebarUnkeyedStorageKey } from "./storageKeys";
import { DEFAULT_WORKSPACE_ID, type RegisteredProject } from "./tauri";

/** The text a placeholder row shows through the sidebar's listing-failure slot. */
export const ACCOUNT_PLACEHOLDER_REASONS: Record<AccountProjectUnavailable, string> = {
  notOnThisMachine: "No longer registered on this machine",
  notRead: "This machine's project list could not be read",
  serviceTooOld: "This machine's background service needs an update",
  notPaired: "Its machine is not paired with this desktop",
  machineOffline: "Its machine is offline",
  pendingInventory: "Waiting for its machine's project list",
  notOnHost: "Its machine no longer lists this project",
};

const EMPTY_DOCUMENT: AccountSidebarDocument = emptyAccountSidebarDocument();
const NO_FAILURES: Readonly<Record<string, string>> = {};
const NO_PROJECTS: readonly RegisteredProject[] = [];
const noSubscription = () => () => undefined;
const signedOutSnapshot = (): AccountSidebarSnapshot => ACCOUNT_SIDEBAR_SIGNED_OUT;

function subscribeAccount(listener: () => void): () => void {
  window.addEventListener(ACCOUNT_SESSION_CHANGED_EVENT, listener);
  window.addEventListener("storage", listener);
  return () => {
    window.removeEventListener(ACCOUNT_SESSION_CHANGED_EVENT, listener);
    window.removeEventListener("storage", listener);
  };
}

const currentAccountId = () => getStoredAccount()?.accountId ?? null;

// Unkeyed projects and synced account keys are shared by every window of this desktop through
// `localStorage`; a write here tells this window's own subscribers, which `storage` events never do.
const unkeyedListeners = new Set<() => void>();
const syncedKeysListeners = new Set<() => void>();

function subscribeUnkeyed(listener: () => void): () => void {
  unkeyedListeners.add(listener);
  window.addEventListener("storage", listener);
  return () => {
    unkeyedListeners.delete(listener);
    window.removeEventListener("storage", listener);
  };
}

function subscribeSyncedKeys(listener: () => void): () => void {
  syncedKeysListeners.add(listener);
  window.addEventListener("storage", listener);
  return () => {
    syncedKeysListeners.delete(listener);
    window.removeEventListener("storage", listener);
  };
}

function parseStringList(raw: string | null): string[] {
  try {
    const parsed: unknown = JSON.parse(raw ?? "[]");
    return Array.isArray(parsed) ? parsed.filter((item): item is string => typeof item === "string") : [];
  } catch {
    return [];
  }
}

function writeUnkeyed(accountId: string, workspaceIds: readonly string[]): void {
  const key = accountSidebarUnkeyedStorageKey(accountId);
  try {
    if (workspaceIds.length > 0) localStorage.setItem(key, JSON.stringify([...new Set(workspaceIds)]));
    else localStorage.removeItem(key);
  } catch (error) {
    // The list stays as it was; an undecided project is offered again on the next pass.
    console.warn("Failed to save the account's undecided projects", error);
    return;
  }
  for (const listener of [...unkeyedListeners]) listener();
}

function recordSyncedKeys(accountId: string, keys: readonly string[]): void {
  if (keys.length === 0) return;
  const storageKey = accountSidebarSyncedKeysStorageKey(accountId);
  const existing = parseStringList(localStorage.getItem(storageKey));
  const merged = new Set(existing);
  let added = false;
  for (const key of keys) {
    if (!merged.has(key)) {
      merged.add(key);
      added = true;
    }
  }
  if (!added) return;
  try {
    localStorage.setItem(storageKey, JSON.stringify([...merged]));
  } catch (error) {
    console.warn("Failed to save the account's synced project keys", error);
    return;
  }
  for (const listener of [...syncedKeysListeners]) listener();
}

/** The startup placeholder and rows with no registrable root never reach the account document. */
function syncable(project: RegisteredProject): boolean {
  return project.repoRoot !== "" && project.repoRoot !== "." && project.workspaceId !== DEFAULT_WORKSPACE_ID &&
    !isAccountPlaceholderWorkspaceId(project.workspaceId);
}

function placeholderProject(entry: AccountProjectEntry): RegisteredProject {
  return {
    workspaceId: `${ACCOUNT_PLACEHOLDER_PREFIX}${entry.key}`,
    repoRoot: "",
    gitRoot: null,
    ...(entry.remoteHash ? { gitRemoteHash: entry.remoteHash } : {}),
  };
}

/** Returns the previous value while `value` serializes the same, so React effects see no change. */
function keepStable<T>(previous: { current: { json: string; value: T } | null }, value: T): T {
  const json = JSON.stringify(value);
  if (previous.current?.json === json) return previous.current.value;
  previous.current = { json, value };
  return value;
}

export interface AccountProjects {
  /** True while the account document, not `ferryx.projects`, is the project list. */
  readonly active: boolean;
  /** The list to show while `active`: document order, then this machine's unsynced projects. */
  readonly projects: RegisteredProject[] | null;
  /**
   * Self-owned and unsynced projects resolved on this machine, for daemon membership; null while
   * the document has not been resolved once, so membership is never sent from a partial list.
   */
  readonly ownProjects: RegisteredProject[] | null;
  readonly status: AccountSidebarSyncStatus;
  readonly reason: AccountSidebarSyncReason;
  /** Signed in, and this machine's daemon predates the account sidebar's requests. */
  readonly serviceTooOld: boolean;
  /**
   * The document key of a project; null for one that is not in the document: it stays local
   * (SSH-only, unsyncable id) or its key cannot be decided yet.
   */
  keyOf(project: RegisteredProject): string | null;
  /** The document entry a project would be added as; null when it has no key. */
  entryOf(project: RegisteredProject): AccountProjectEntry | null;
  /**
   * Adds this machine's new project to the document. Returns false when it has no key: it stays
   * local, or it is remembered and added once its key can be decided.
   */
  add(project: RegisteredProject): boolean;
  apply(intent: AccountSidebarIntent): boolean;
  /**
   * Removed projects of this account whose sessions this desktop's daemon could not end and that
   * are still out of the document; empty while the document is not the source.
   */
  readonly sessionsKept: readonly SessionsKeptEntry[];
}

type Resolved = {
  accountId: string;
  rows: ReadonlyMap<string, AccountProjectResolution>;
  /** False while an entry of this machine could not be read: its own list is not complete then. */
  ownResolved: boolean;
};

/**
 * Materializes the account sidebar document into this window's project list. Until the account's
 * document has been received or cached once (or while signed out, or against an account server
 * without the route) the local list stays the source, and `active` is false.
 */
export function useAccountProjects(
  localProjects: RegisteredProject[],
  addLocalProject: (project: RegisteredProject) => void,
  /** Ends this machine's sessions of one of its own projects that left the document. */
  closeSessions: (entry: SessionsKeptEntry) => void,
  /** Local SSH workspace IDs with live PTYs that must stay visible during holdover. */
  liveSshWorkspaceIds?: ReadonlySet<string>,
): AccountProjects {
  const { hosts: sshHosts } = useSshHosts();
  const localRef = useRef(localProjects);
  localRef.current = localProjects;
  const addRef = useRef(addLocalProject);
  addRef.current = addLocalProject;
  const closeRef = useRef(closeSessions);
  closeRef.current = closeSessions;
  // The identity reads and extends this window's local list through App state, never storage.
  const [identity] = useState(() => createAccountProjectIdentity({
    ...desktopAccountProjectIdentityDependencies,
    localProjects: () => localRef.current,
    addLocalProject: (project) => addRef.current(project),
  }));
  const accountId = useSyncExternalStore(subscribeAccount, currentAccountId);
  // This machine's id comes from the window's one cache, which the lane store reads too; it is read
  // again by the next App, so an App never inherits an id it did not ask for.
  const [self, setSelf] = useState<string | null>(null);
  useEffect(() => {
    if (!accountId || self) return;
    let cancelled = false;
    const read = () => {
      selfMachineId().then((machineId) => { if (!cancelled) setSelf(machineId); }, () => undefined);
    };
    read();
    // A daemon that could not say at start may say it now.
    window.addEventListener("focus", read);
    return () => {
      cancelled = true;
      window.removeEventListener("focus", read);
    };
  }, [accountId, self]);
  useEffect(() => forgetSelfMachineId, []);
  // Asked again whenever the account or machine changes: the daemon may have been replaced since.
  const [serviceTooOld, setServiceTooOld] = useState(false);
  useEffect(() => {
    setServiceTooOld(false);
    if (!accountId || !self) return;
    let cancelled = false;
    void identity.serviceTooOld().then((tooOld) => { if (!cancelled) setServiceTooOld(tooOld); });
    return () => { cancelled = true; };
  }, [accountId, identity, self]);

  const [sync, setSync] = useState<AccountSidebarSync | null>(null);
  useEffect(() => {
    if (!self) return;
    const store = createAccountSidebarSync({ currentAccount: getStoredAccount, self });
    setSync(store);
    return () => {
      store.dispose();
      setSync(null);
    };
  }, [self]);
  const snapshot = useSyncExternalStore(sync ? sync.subscribe : noSubscription, sync ? sync.getSnapshot : signedOutSnapshot);
  const remoteState = useSyncExternalStore(remoteHostStore.subscribe, remoteHostStore.getState);
  const [identityVersion, bumpIdentity] = useReducer((version: number) => version + 1, 0);
  useEffect(() => identity.subscribe(bumpIdentity), [identity]);
  useEffect(() => {
    identity.dropInventoryReads(accountId ? remoteState : null);
  }, [accountId, identity, remoteState]);
  useEffect(() => () => identity.dropInventoryReads(null), [identity]);
  // A host that was already marked online stays online in `remoteHostStore` while offline, so its
  // return arrives on reachability alone: wake any hung load, failure back-off, or exhausted retry.
  useEffect(() => {
    if (!accountId) return;
    const seen = new Map<string, string>();
    const currentKey = (hostId: string, generation: string | undefined): string => {
      if (!generation) return "";
      const entry = getPairedHostReachability(hostId).entry;
      return entry && entry.generation === generation ? `${generation}:${entry.state}` : "";
    };
    for (const host of Object.values(remoteHostStore.getState().hosts)) {
      seen.set(host.hostId, currentKey(host.hostId, host.generation));
    }
    return subscribePairedHostReachability(() => {
      for (const host of Object.values(remoteHostStore.getState().hosts)) {
        const next = currentKey(host.hostId, host.generation);
        const previous = seen.get(host.hostId) ?? "";
        seen.set(host.hostId, next);
        if (next === `${host.generation}:online` && previous !== next) {
          identity.noteHostReturned?.(host.hostId);
        }
      }
    });
  }, [accountId, identity]);

  const document = accountId && snapshot.received && snapshot.status !== "signedOut" && snapshot.status !== "unsupported"
    ? snapshot.document ?? EMPTY_DOCUMENT
    : null;
  const imported = document !== null && self !== null && document.importedMachines.includes(self);
  const unkeyedRaw = useSyncExternalStore(
    subscribeUnkeyed,
    () => (accountId ? localStorage.getItem(accountSidebarUnkeyedStorageKey(accountId)) : null),
  );
  const unkeyed = useMemo(() => parseStringList(unkeyedRaw), [unkeyedRaw]);
  const syncedKeysRaw = useSyncExternalStore(
    subscribeSyncedKeys,
    () => (accountId ? localStorage.getItem(accountSidebarSyncedKeysStorageKey(accountId)) : null),
  );
  const syncedKeys = useMemo(() => new Set(parseStringList(syncedKeysRaw)), [syncedKeysRaw]);

  /** undefined: the key cannot be decided yet (see `accountProjectKey`). */
  const localKeyOf = useCallback((project: RegisteredProject): string | null | undefined => {
    if (!self || !syncable(project)) return null;
    return identity.accountProjectKey(project, self, remoteHostStore.getState(), getCachedSshHosts());
  }, [identity, self]);

  // One-time union import: this machine's own list, never another account's entries, which are
  // never written to `ferryx.projects`. A project whose key is still undecided (its paired host
  // or SSH mapping not known yet) is remembered and added once it is decided, so the import never
  // drops it. An import the server refused is dead-lettered and never sent again; the local list
  // stays the source.
  const importRefused = snapshot.importRefused;
  useEffect(() => {
    if (!sync || !document || imported || importRefused || !accountId) return;
    const projects: AccountProjectEntry[] = [];
    const undecided: string[] = [];
    for (const project of localRef.current) {
      const key = localKeyOf(project);
      if (key) projects.push(accountProjectEntry(project, key));
      else if (key === undefined) undecided.push(project.workspaceId);
    }
    if (undecided.length > 0) writeUnkeyed(accountId, [...parseStringList(localStorage.getItem(accountSidebarUnkeyedStorageKey(accountId))), ...undecided]);
    sync.apply?.({ type: "importLocal", projects });
  }, [accountId, document, importRefused, imported, localKeyOf, sync]);

  useEffect(() => {
    if (!sync || !document || !imported || !accountId || unkeyed.length === 0) return;
    const present = new Set(document.projects.map((entry) => entry.key));
    const waiting: string[] = [];
    for (const workspaceId of unkeyed) {
      const project = localProjects.find((candidate) => candidate.workspaceId === workspaceId);
      if (!project) continue;
      const key = localKeyOf(project);
      if (key === undefined) waiting.push(workspaceId);
      else if (key && !present.has(key) && sync.apply?.({ type: "addProject", project: accountProjectEntry(project, key) })) {
        present.add(key);
      }
    }
    if (waiting.length !== unkeyed.length) writeUnkeyed(accountId, waiting);
    // identityVersion, remoteState and sshHosts decide keys that were undecided.
  }, [accountId, document, identityVersion, imported, localKeyOf, localProjects, remoteState, sshHosts, sync, unkeyed]);

  const readyForBackfill = document !== null && imported && !importRefused;
  const [remoteSshProjects, setRemoteSshProjects] = useState(NO_PROJECTS);
  useEffect(() => {
    if (!accountId || !readyForBackfill) {
      setRemoteSshProjects(NO_PROJECTS);
      return;
    }
    let cancelled = false;
    void (identity.remoteSshProjects?.() ?? Promise.resolve([])).then((rows) => {
      if (!cancelled) setRemoteSshProjects((previous) => JSON.stringify(previous) === JSON.stringify(rows) ? previous : rows);
    });
    return () => { cancelled = true; };
  }, [accountId, identity, readyForBackfill, sshHosts]);

  // A local `ssh:*` or `pairedDaemon` project (or a persisted `remote_projects.json` SSH entry
  // previously dropped from `ferryx.projects` by promotion) whose host was unpaired or forgotten
  // when `importLocal` ran never entered the account document. Once that host pairs or recovers
  // and lists the repo, `accountProjectKey` begins returning a real key; backfill it once so it
  // promotes into the document instead of vanishing from the sidebar. Durable `syncedKeys` only
  // records server-confirmed keys and explicit removals, never unconfirmed optimistic adds, so a
  // server refusal never hides the local row permanently; `attemptedBackfillRef` prevents retry
  // loops within the current session.
  const attemptedBackfillRef = useRef<{ accountId: string; keys: Set<string> } | null>(null);
  useEffect(() => {
    if (!accountId || !document || !imported) return;
    const confirmedKeys = (snapshot.confirmed?.projects ?? []).map((entry) => entry.key);
    const known = new Set(parseStringList(localStorage.getItem(accountSidebarSyncedKeysStorageKey(accountId))));
    const toRecord: string[] = [];
    for (const key of confirmedKeys) {
      if (!known.has(key)) {
        known.add(key);
        toRecord.push(key);
      }
    }
    if (toRecord.length > 0) recordSyncedKeys(accountId, toRecord);
    if (!sync || importRefused) return;
    if (attemptedBackfillRef.current?.accountId !== accountId) {
      attemptedBackfillRef.current = { accountId, keys: new Set() };
    }
    const attempted = attemptedBackfillRef.current.keys;
    const present = new Set(document.projects.map((entry) => entry.key));
    const waiting = new Set(unkeyed);
    const seenWorkspaceIds = new Set<string>();
    const candidates: RegisteredProject[] = [];
    for (const project of localProjects) {
      if (project.target?.kind !== "ssh" && project.target?.kind !== "pairedDaemon") continue;
      if (waiting.has(project.workspaceId)) continue;
      seenWorkspaceIds.add(project.workspaceId);
      candidates.push(project);
    }
    for (const project of remoteSshProjects) {
      if (project.target?.kind !== "ssh" || waiting.has(project.workspaceId) || seenWorkspaceIds.has(project.workspaceId)) continue;
      seenWorkspaceIds.add(project.workspaceId);
      candidates.push(project);
    }
    for (const project of candidates) {
      const key = localKeyOf(project);
      if (typeof key !== "string" || present.has(key) || known.has(key) || attempted.has(key)) continue;
      if (sync.apply?.({ type: "addProject", project: accountProjectEntry(project, key) })) {
        present.add(key);
        attempted.add(key);
      }
    }
    // identityVersion, remoteState and sshHosts determine when a remote project gains a paired key.
  }, [accountId, document, identityVersion, importRefused, imported, localKeyOf, localProjects, remoteSshProjects, remoteState, snapshot.confirmed, sshHosts, sync, unkeyed]);

  // A project of this machine that left the document was removed on some machine of the account;
  // its sessions here end with it (the daemon catalog row stays). Only the server's revisions
  // count, never pending intents: a key ends sessions only when a revision seen here had it and a
  // later revision lacks it, so an add the server refused (it never reached a revision) ends
  // nothing. The baseline restarts whenever the document is not the source, so signing in, out or
  // switching account never ends anything. A project re-keyed by an adopt had its old id refused
  // by this daemon (it adopted the registered id instead), so the old id has no session to end.
  const confirmed = document ? snapshot.confirmed : null;
  const confirmedRevision = snapshot.revision;
  const ownConfirmed = useRef<{ accountId: string; revision: number; keys: ReadonlyMap<string, string> } | null>(null);
  useEffect(() => {
    if (!accountId || !self || !confirmed || !imported) {
      ownConfirmed.current = null;
      return;
    }
    const own = confirmed.projects.filter((entry) => entry.machineId === self);
    const previous = ownConfirmed.current?.accountId === accountId ? ownConfirmed.current : null;
    if (previous && confirmedRevision <= previous.revision) return;
    ownConfirmed.current = { accountId, revision: confirmedRevision, keys: new Map(own.map((entry) => [entry.key, entry.workspaceId])) };
    if (!previous) return;
    const kept = new Set(own.map((entry) => entry.workspaceId));
    for (const [key, workspaceId] of previous.keys) {
      if (own.some((entry) => entry.key === key) || kept.has(workspaceId)) continue;
      if (localRef.current.some((project) => project.workspaceId === workspaceId)) closeRef.current({ accountId, key, workspaceId });
    }
  }, [accountId, confirmed, confirmedRevision, imported, self]);

  const [resolved, setResolved] = useState<Resolved | null>(null);
  useEffect(() => {
    if (!accountId || !self || !document || !imported) return;
    let cancelled = false;
    const entries = document.projects;
    // Every self entry missing from the local list reads the same catalog: one daemon call a pass.
    const catalog = identity.catalogOnce();
    let ownResolved = true;
    // This machine's own list could not be read: ask again when the window is next used.
    const readAgain = () => bumpIdentity();
    void Promise.all(entries.map((entry) =>
      identity.projectFromAccountEntry(entry, self, remoteState, snapshot.revision, catalog).catch((): AccountProjectResolution => {
        if (entry.machineId === self) ownResolved = false;
        return { key: entry.key, machineId: entry.machineId, workspaceId: entry.workspaceId, label: entry.label, unavailable: "machineOffline" };
      }),
    )).then((rows) => {
      if (cancelled) return;
      if (rows.some((row) => isAccountProjectPlaceholder(row) && (row.unavailable === "notRead" || row.unavailable === "serviceTooOld"))) ownResolved = false;
      if (!ownResolved) window.addEventListener("focus", readAgain);
      const next = new Map(entries.map((entry, index) => [entry.key, rows[index]] as const));
      setResolved((previous) => previous?.accountId === accountId && previous.ownResolved === ownResolved &&
        JSON.stringify([...previous.rows]) === JSON.stringify([...next]) ? previous : { accountId, rows: next, ownResolved });
    });
    return () => {
      cancelled = true;
      window.removeEventListener("focus", readAgain);
    };
  }, [accountId, document, identity, identityVersion, imported, localProjects, remoteState, self, snapshot.revision]);

  const stableProjects = useRef<{ json: string; value: RegisteredProject[] } | null>(null);
  const stableOwn = useRef<{ json: string; value: RegisteredProject[] | null } | null>(null);
  const source = useMemo(() => {
    if (!accountId || !self || !document || !imported) return null;
    const rows = resolved?.accountId === accountId ? resolved.rows : null;
    const keyByWorkspaceId = new Map<string, string>();
    const projects: RegisteredProject[] = [];
    const own: RegisteredProject[] = [];
    const failures: Record<string, string> = {};
    for (const entry of document.projects) {
      // Before the first resolution only rows this machine already has are shown, so a project
      // removed elsewhere never flashes back from the local list.
      const row = rows?.get(entry.key) ?? (entry.machineId === self
        ? localProjects.find((project) => project.workspaceId === entry.workspaceId &&
          (!project.target || project.target.kind === "local"))
        : undefined);
      if (!row) continue;
      const placeholder = isAccountProjectPlaceholder(row);
      // Grouping hashes a known remote itself; the document's hash stands in for a row without one.
      const project = placeholder
        ? placeholderProject(entry)
        : entry.remoteHash && !row.gitRemote ? { ...row, gitRemoteHash: entry.remoteHash } : row;
      if (keyByWorkspaceId.has(project.workspaceId)) continue;
      keyByWorkspaceId.set(project.workspaceId, entry.key);
      projects.push(project);
      if (placeholder) failures[project.workspaceId] = ACCOUNT_PLACEHOLDER_REASONS[row.unavailable];
      else if (entry.machineId === self && (!row.target || row.target.kind === "local")) own.push(row);
    }
    // This machine's projects outside the document: the ones that stay local, the ones waiting
    // for a key, and an SSH row whose mapping is not known yet. A paired row whose key is not
    // decided is not shown: its host is not listed, and it may have been removed elsewhere.
    const waiting = new Set(unkeyed);
    const duplicateOf = pairedDuplicateMatcher(projects, sshHosts, remoteState);
    // SSH rows kept beside their twin: they have no key of their own, so removing one is local.
    const heldOver = new Set<string>();
    for (const project of localProjects) {
      if (keyByWorkspaceId.has(project.workspaceId)) continue;
      // An SSH row of a paired machine whose project is listed above folds into it
      // (`useSshProjectPromotion`); only a live PTY keeps it shown until that session ends.
      const folding = duplicateOf(project) !== undefined;
      if (folding && !liveSshWorkspaceIds?.has(project.workspaceId)) continue;
      if (folding) heldOver.add(project.workspaceId);
      const key = localKeyOf(project);
      // The twin's key may be recorded as synced; that must not hide a row with running programs.
      const shown = folding || key === null || waiting.has(project.workspaceId) ||
        (key === undefined && project.target?.kind !== "pairedDaemon") ||
        (typeof key === "string" && project.target?.kind === "ssh" && !syncedKeys.has(key));
      if (!shown) continue;
      projects.push(project);
      own.push(project);
    }
    return {
      projects: keepStable(stableProjects, projects),
      ownProjects: keepStable(stableOwn, rows && resolved?.ownResolved ? own : null),
      keyByWorkspaceId,
      heldOver,
      failures,
    };
    // identityVersion and remoteState change what localKeyOf answers for SSH and paired rows.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [accountId, document, identityVersion, imported, liveSshWorkspaceIds, localKeyOf, localProjects, remoteState, resolved, self, sshHosts, syncedKeys, unkeyed]);

  const failures = source?.failures ?? NO_FAILURES;
  useEffect(() => {
    updateListingFailures((current) => {
      const next: Record<string, string> = {};
      for (const [workspaceId, message] of Object.entries(current)) {
        if (!isAccountPlaceholderWorkspaceId(workspaceId)) next[workspaceId] = message;
      }
      Object.assign(next, failures);
      const unchanged = Object.keys(next).length === Object.keys(current).length &&
        Object.entries(next).every(([workspaceId, message]) => current[workspaceId] === message);
      return unchanged ? current : next;
    });
  }, [failures]);
  useEffect(() => () => {
    updateListingFailures((current) => Object.keys(current).some(isAccountPlaceholderWorkspaceId)
      ? Object.fromEntries(Object.entries(current).filter(([workspaceId]) => !isAccountPlaceholderWorkspaceId(workspaceId)))
      : current);
  }, []);

  const keyOf = useCallback(
    (project: RegisteredProject) => source?.heldOver.has(project.workspaceId) ? null
      : source?.keyByWorkspaceId.get(project.workspaceId) ?? localKeyOf(project) ?? null,
    [localKeyOf, source],
  );
  const entryOf = useCallback((project: RegisteredProject) => {
    const key = keyOf(project);
    return key ? accountProjectEntry(project, key) : null;
  }, [keyOf]);
  // A kept entry stops counting once its key is back in the document (re-added here or on another
  // machine, or its removal refused), the account changes or the user signs out, so Retry never
  // ends sessions of a project in use again. Pending intents count: an SSH project's sessions are
  // closed while its removal is still on its way to the server.
  const keptRaw = useSyncExternalStore(subscribeSessionsKeptOnRemove, sessionsKeptOnRemoveSnapshot);
  const documentKeys = useMemo(() => new Set(document?.projects.map((entry) => entry.key) ?? []), [document]);
  useEffect(() => {
    pruneSessionsKeptOnRemove((entry) => entry.accountId === accountId && !documentKeys.has(entry.key));
  }, [accountId, documentKeys, keptRaw]);
  const sessionsKept = useMemo(() => source === null
    ? []
    : parseSessionsKeptOnRemove(keptRaw).filter((entry) => entry.accountId === accountId && !documentKeys.has(entry.key)),
  [accountId, documentKeys, keptRaw, source]);
  const apply = useCallback((intent: AccountSidebarIntent) => {
    if (!sync?.apply?.(intent)) return false;
    const readded = intent.type === "addProject" || intent.type === "renameProject" ? [intent.project.key]
      : intent.type === "importLocal" ? intent.projects.map((entry) => entry.key)
        : [];
    if (accountId) {
      // Only explicit removals and renamed-from keys are recorded before server confirmation:
      // adds wait for `snapshot.confirmed` so a refused add never hides the local row permanently.
      const removed = intent.type === "removeProject" ? [intent.key]
        : intent.type === "renameProject" ? [intent.from]
          : [];
      if (removed.length > 0) recordSyncedKeys(accountId, removed);
    }
    if (readded.length > 0) pruneSessionsKeptOnRemove((entry) => entry.accountId !== accountId || !readded.includes(entry.key));
    return true;
  }, [accountId, sync]);
  const add = useCallback((project: RegisteredProject) => {
    if (!sync || !accountId) return false;
    const key = localKeyOf(project);
    if (key === undefined) {
      writeUnkeyed(accountId, [...parseStringList(localStorage.getItem(accountSidebarUnkeyedStorageKey(accountId))), project.workspaceId]);
      return false;
    }
    if (!key) return false;
    apply({ type: "addProject", project: accountProjectEntry(project, key) });
    return true;
  }, [accountId, apply, localKeyOf, sync]);

  // The sidebar's collapsed groups and "Show worktrees" follow the document while it is the list.
  // Published before any passive effect of this commit runs, so the Sidebar's automatic collapse
  // changes for the projects this commit shows already go to the account.
  const active = source !== null;
  useLayoutEffect(() => {
    if (!active || !sync || !accountId) return;
    const view: AccountSidebarView = { accountId, sync, keyOf, apply };
    setAccountSidebarView(view);
    return () => releaseAccountSidebarView(view);
  }, [accountId, active, apply, keyOf, sync]);

  return {
    active,
    projects: source?.projects ?? null,
    ownProjects: source?.ownProjects ?? null,
    status: snapshot.status,
    reason: snapshot.reason,
    serviceTooOld,
    keyOf,
    entryOf,
    add,
    apply,
    sessionsKept,
  };
}
