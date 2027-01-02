import { createPairedDaemonProjectAdapter, type PairedDaemonProjectAdapter } from "./pairedDaemonProject";
import { storedProjects } from "./effectiveProjects";
import { accountRemoteHash, repoFolderName } from "./projectGrouping";
import { listRemoteProjects, toRegisteredProject } from "./remoteProject";
import {
  getRemoteStatus,
  listCatalogProjects,
  pairedDesktopWorkspaceId,
  projectCloseSessionsSupported,
  toIpcError,
  type RegisteredProject,
} from "./tauri";
import { persistProjects } from "./appShellPersistence";
import { qualifiedLaneWorkspaceId, type LaneOwner, type LaneOwnerOf } from "./sidebarPersistence";
import { resolveSshHostToPairedHost } from "./machineGroups";
import type { SidebarHost } from "../components/sidebar/sidebarLabels";
import { projectPairedHostId, sameRoot } from "../components/sidebar/sidebarModel";
import { readyPairedHost } from "../state/pairedProjectWorktrees";
import type { HostEndpoint, RemoteHostState } from "../state/remoteHostStore";

/** One project of the account sidebar document. It never carries a path. */
export type AccountProjectEntry = {
  key: string;
  machineId: string;
  workspaceId: string;
  label: string;
  remoteHash?: string;
};

export type AccountProjectUnavailable =
  | "notOnThisMachine"
  /** This machine's own project list failed to load, so whether it holds the project is unknown. */
  | "notRead"
  | "serviceTooOld"
  | "notPaired"
  | "machineOffline"
  | "pendingInventory"
  | "notOnHost";

/** An entry this desktop cannot open right now; it is listed, never dropped. */
export type AccountProjectPlaceholder = {
  key: string;
  machineId: string;
  workspaceId: string;
  label: string;
  unavailable: AccountProjectUnavailable;
};

export type AccountProjectResolution = RegisteredProject | AccountProjectPlaceholder;

export function isAccountProjectPlaceholder(value: AccountProjectResolution): value is AccountProjectPlaceholder {
  return "unavailable" in value;
}

/** The account server's limit on a machine id or workspace id, in UTF-8 bytes. */
export const ACCOUNT_IDENTITY_MAX_BYTES = 1024;
// The workspace registry rule (no separator, whitespace or control character, no leading `-`) plus `~`.
const UNSAFE_IDENTITY_CHARACTER = /[/\\~\p{Cc}\p{White_Space}]/u;

/** Whether the account server accepts `value` as a machine id or workspace id. */
export function isAccountIdentitySegment(value: string | null | undefined): value is string {
  return typeof value === "string" && value.length > 0 && !value.startsWith("-")
    && !UNSAFE_IDENTITY_CHARACTER.test(value)
    && new TextEncoder().encode(value).length <= ACCOUNT_IDENTITY_MAX_BYTES;
}

function identityKey(machineId: string | null | undefined, workspaceId: string | null | undefined): string | null {
  return isAccountIdentitySegment(machineId) && isAccountIdentitySegment(workspaceId) ? `${machineId}/${workspaceId}` : null;
}

function pairedHostMachineIdFromKey(hostId: string): string | null {
  const marker = "/host/";
  const index = hostId.lastIndexOf(marker);
  if (index < 0) return null;
  const encoded = hostId.slice(index + marker.length);
  if (!encoded) return null;
  try {
    const decoded = decodeURIComponent(encoded);
    return isAccountIdentitySegment(decoded) ? decoded : null;
  } catch {
    return null;
  }
}

function findPairedHostForTarget(hostId: string, remoteState: RemoteHostState): HostEndpoint | undefined {
  const direct = remoteState.hosts[hostId];
  if (direct) return direct;
  const machineId = pairedHostMachineIdFromKey(hostId);
  if (!machineId) return undefined;
  const candidates = Object.values(remoteState.hosts).filter((candidate) => candidate.machineId === machineId);
  if (candidates.length === 0) return undefined;
  return candidates.find((candidate) => readyPairedHost(remoteState, candidate.hostId) !== null) ?? candidates[0];
}

/** The account server's limit on a project label, in UTF-8 bytes. */
export const ACCOUNT_LABEL_MAX_BYTES = 200;

function clampUtf8(value: string, maxBytes: number): string {
  const encoder = new TextEncoder();
  let bytes = 0;
  let clamped = "";
  for (const character of value) {
    bytes += encoder.encode(character).length;
    if (bytes > maxBytes) break;
    clamped += character;
  }
  return clamped;
}

/**
 * The document entry for a project whose account key is `key`. The label is the folder name,
 * never the path, clamped to what the server accepts.
 */
export function accountProjectEntry(project: RegisteredProject, key: string): AccountProjectEntry {
  const separator = key.indexOf("/");
  const folder = repoFolderName(project.repoRoot);
  const remoteHash = project.gitRemoteHash ?? accountRemoteHash(project.gitRemote);
  return {
    key,
    machineId: key.slice(0, separator),
    workspaceId: key.slice(separator + 1),
    label: clampUtf8(folder ?? key.slice(separator + 1), ACCOUNT_LABEL_MAX_BYTES),
    ...(remoteHash ? { remoteHash } : {}),
  };
}

export type AccountInventoryRow = Awaited<ReturnType<PairedDaemonProjectAdapter["projects"]>>["projects"][number];

export type AccountCatalogRow = { workspaceId: string; repoRoot: string };

export interface AccountProjectIdentityDependencies {
  remoteStatus(): Promise<{ machineId?: string | null }>;
  pairedDesktopWorkspaceId(hostId: string, remoteWorkspaceId: string): Promise<string>;
  catalogProjects(): Promise<readonly AccountCatalogRow[]>;
  /** Whether this machine's daemon serves the account sidebar's requests (`closeWorkspaceSessionsV1`). */
  closeSessionsSupported(): Promise<boolean>;
  hostProjects(host: HostEndpoint & { generation: string }): Promise<readonly AccountInventoryRow[]>;
  remoteSshProjects?(): Promise<readonly RegisteredProject[]>;
  localProjects(): RegisteredProject[];
  addLocalProject(project: RegisteredProject): void;
}

/** Tries of a missing entry against its host's inventory, as offsets from the first try. */
export const INVENTORY_RETRY_OFFSETS_MS = [0, 1_000, 3_000, 10_000] as const;

/** How long one try may take before it counts as a miss and the retry schedule moves on. */
export const INVENTORY_ATTEMPT_TIMEOUT_MS = 10_000;

/** The wait after the nth failed read of a machine's inventory; the last one repeats. */
const INVENTORY_FAILURE_DELAYS_MS = [1_000, 2_000, 5_000, 15_000, 30_000] as const;

/** True once `promise` settles; false after `timeoutMs`, so a hung call counts as a miss. */
function withinTimeout(promise: Promise<unknown>, timeoutMs: number): Promise<boolean> {
  return new Promise<boolean>((resolve) => {
    const timer = setTimeout(() => resolve(false), timeoutMs);
    promise.then(
      () => { clearTimeout(timer); resolve(true); },
      () => { clearTimeout(timer); resolve(true); },
    );
  });
}

// The IPC functions are read when called, not when this module loads, so a test double of
// `./tauri` that leaves them out can still import every module that reaches this one.
/** Production dependencies; App replaces the local-list pair with its own state. */
export const desktopAccountProjectIdentityDependencies: AccountProjectIdentityDependencies = {
  remoteStatus: async () => getRemoteStatus(),
  pairedDesktopWorkspaceId: (hostId, remoteWorkspaceId) => pairedDesktopWorkspaceId(hostId, remoteWorkspaceId),
  catalogProjects: () => listCatalogProjects(),
  closeSessionsSupported: () => projectCloseSessionsSupported(),
  async hostProjects(host) {
    const adapter = createPairedDaemonProjectAdapter({ hostId: host.hostId, generation: host.generation });
    return (await adapter.projects()).projects;
  },
  async remoteSshProjects() {
    return (await listRemoteProjects()).map(toRegisteredProject);
  },
  localProjects: storedProjects,
  addLocalProject(project) {
    const current = storedProjects();
    if (current.some((row) => row.workspaceId === project.workspaceId)) return;
    persistProjects([...current, project]);
  },
};

type RetryState = { revision: number; tries: number; running: boolean; timers: ReturnType<typeof setTimeout>[] };

export function createAccountProjectIdentity(deps: AccountProjectIdentityDependencies = desktopAccountProjectIdentityDependencies) {
  let selfMachine: Promise<string | null> | null = null;
  const inventories = new Map<string, { generation: string; rows: readonly AccountInventoryRow[] }>();
  const loading = new Map<string, Promise<void>>();
  const loadTimeouts = new Map<string, ReturnType<typeof setTimeout>>();
  // Bumped by every inventory call of a host, so an answer from a call that was dropped as hung and
  // replaced never overwrites the rows of the call that replaced it.
  const calls = new Map<string, number>();
  // Machines whose last read failed: how often in a row, and the one timer until the next read, which
  // is undefined while that read runs. An answer clears the entry.
  const failures = new Map<string, { generation: string; count: number; timer?: ReturnType<typeof setTimeout> }>();
  const retries = new Map<string, RetryState>();
  const listeners = new Set<() => void>();
  const notify = () => { for (const listener of [...listeners]) listener(); };

  function cachedRows(host: HostEndpoint & { generation: string }) {
    const cached = inventories.get(host.hostId);
    return cached?.generation === host.generation ? cached.rows : null;
  }

  function forgetFailures(hostId: string) {
    clearTimeout(failures.get(hostId)?.timer);
    failures.delete(hostId);
  }

  function clearLoadTimeout(hostId: string) {
    clearTimeout(loadTimeouts.get(hostId));
    loadTimeouts.delete(hostId);
  }

  function forgetRetries(hostId: string): boolean {
    const prefix = `${hostId}\0`;
    let removed = false;
    for (const [key, state] of retries) {
      if (!key.startsWith(prefix)) continue;
      for (const timer of state.timers) clearTimeout(timer);
      retries.delete(key);
      removed = true;
    }
    return removed;
  }

  function scheduleFailure(host: HostEndpoint & { generation: string }) {
    // Nothing else says that the machine can answer now: its entries are resolved again later,
    // which reads it again, for as long as one of them waits for it. Until then no pass reads it,
    // so the passes that other machines or the document cause add no reads and no timers.
    const count = failures.get(host.hostId)?.count ?? 0;
    const state: { generation: string; count: number; timer?: ReturnType<typeof setTimeout> } = { generation: host.generation, count: count + 1 };
    state.timer = setTimeout(() => {
      state.timer = undefined;
      notify();
    }, INVENTORY_FAILURE_DELAYS_MS[Math.min(count, INVENTORY_FAILURE_DELAYS_MS.length - 1)]);
    failures.set(host.hostId, state);
  }

  function loadInventory(host: HostEndpoint & { generation: string }, announce = true): Promise<void> {
    const running = loading.get(host.hostId);
    if (running) return running;
    const failed = failures.get(host.hostId);
    // A machine paired again is another connection: what failed before says nothing about it.
    if (failed && failed.generation !== host.generation) forgetFailures(host.hostId);
    else if (failed?.timer !== undefined) return Promise.resolve();
    // A call dropped as hung may still answer later; it must not clear the call that replaced it.
    let timeout: ReturnType<typeof setTimeout> | undefined;
    const release = () => {
      if (timeout !== undefined) {
        clearTimeout(timeout);
        if (loadTimeouts.get(host.hostId) === timeout) loadTimeouts.delete(host.hostId);
      }
      if (loading.get(host.hostId) === load) loading.delete(host.hostId);
    };
    const call = (calls.get(host.hostId) ?? 0) + 1;
    calls.set(host.hostId, call);
    let failedAttempt = false;
    const failOnce = () => {
      if (failedAttempt) return;
      failedAttempt = true;
      scheduleFailure(host);
    };
    const load: Promise<void> = deps.hostProjects(host).then(
      (rows) => {
        release();
        if (calls.get(host.hostId) !== call) return;
        forgetFailures(host.hostId);
        inventories.set(host.hostId, { generation: host.generation, rows });
        if (announce) notify();
      },
      () => {
        release();
        if (!announce || calls.get(host.hostId) !== call) return;
        failOnce();
      },
    );
    loading.set(host.hostId, load);
    if (announce) {
      timeout = setTimeout(() => {
        if (loadTimeouts.get(host.hostId) === timeout) loadTimeouts.delete(host.hostId);
        if (calls.get(host.hostId) !== call) return;
        release();
        failOnce();
      }, INVENTORY_ATTEMPT_TIMEOUT_MS);
      loadTimeouts.set(host.hostId, timeout);
    }
    return load;
  }

  function startRetries(host: HostEndpoint & { generation: string }, remoteWorkspaceId: string, key: string, revision: number) {
    const previous = retries.get(key);
    for (const timer of previous?.timers ?? []) clearTimeout(timer);
    const state: RetryState = { revision, tries: 0, running: true, timers: [] };
    retries.set(key, state);
    const attempt = async () => {
      if (retries.get(key) !== state || !state.running) return;
      state.tries += 1;
      // A retry announces once it has decided, so a listener never sees a half-finished try.
      // A hung inventory call is a miss, not a wait: otherwise the entry stays pending forever.
      // It is also dropped, so the next try and a new revision issue a fresh call instead of
      // waiting on the hung one again.
      const load = loadInventory(host, false);
      if (!await withinTimeout(load, INVENTORY_ATTEMPT_TIMEOUT_MS) && loading.get(host.hostId) === load) {
        loading.delete(host.hostId);
      }
      if (retries.get(key) !== state) return;
      const listed = cachedRows(host)?.some((row) => row.remoteWorkspaceId === remoteWorkspaceId) ?? false;
      if (listed || state.tries >= INVENTORY_RETRY_OFFSETS_MS.length) {
        state.running = false;
        for (const timer of state.timers) clearTimeout(timer);
        notify();
      }
    };
    for (const offset of INVENTORY_RETRY_OFFSETS_MS) {
      if (offset === 0) void attempt();
      else state.timers.push(setTimeout(() => { void attempt(); }, offset));
    }
  }

  return {
    /** This machine's account machine id, read once; null until the machine identity exists. */
    selfMachineId(): Promise<string | null> {
      selfMachine ??= deps.remoteStatus().then(
        (status) => status?.machineId ?? null,
        () => null,
      ).then((machineId) => {
        if (!machineId) selfMachine = null;
        return machineId;
      });
      return selfMachine;
    },

    /** Drops the cached machine id, so the next `selfMachineId` reads it again. */
    forgetSelfMachineId(): void {
      selfMachine = null;
    },

    /**
     * Whether this machine's daemon predates the account sidebar: it cannot list its catalog or
     * end a removed project's sessions. An unanswered question is not an older daemon.
     */
    async serviceTooOld(): Promise<boolean> {
      try {
        return !(await deps.closeSessionsSupported());
      } catch {
        return false;
      }
    },

    /** One catalog read shared by every entry of a resolve pass (`projectFromAccountEntry`). */
    catalogOnce(): () => Promise<readonly AccountCatalogRow[]> {
      let rows: Promise<readonly AccountCatalogRow[]> | null = null;
      return () => (rows ??= deps.catalogProjects());
    },

    /** Enabled SSH remote projects persisted in this desktop's `remote_projects.json`. */
    remoteSshProjects(): Promise<readonly RegisteredProject[]> {
      return deps.remoteSshProjects ? deps.remoteSshProjects().catch(() => []) : Promise.resolve([]);
    },

    /** Called whenever an entry may resolve differently: an inventory answered or its retries ran out. */
    subscribe(listener: () => void): () => void {
      listeners.add(listener);
      return () => { listeners.delete(listener); };
    },

    /**
     * Stops reading every machine that cannot be asked in `remoteState` (unpaired, offline), or
     * all of them when it is null (signed out). A machine that returns is read at once.
     */
    dropInventoryReads(remoteState: RemoteHostState | null): void {
      const hostIds = new Set([...failures.keys(), ...loading.keys(), ...loadTimeouts.keys()]);
      for (const key of retries.keys()) {
        const separator = key.indexOf("\0");
        if (separator > 0) hostIds.add(key.slice(0, separator));
      }
      for (const hostId of hostIds) {
        if (remoteState && readyPairedHost(remoteState, hostId)) continue;
        forgetFailures(hostId);
        clearLoadTimeout(hostId);
        loading.delete(hostId);
        forgetRetries(hostId);
        calls.set(hostId, (calls.get(hostId) ?? 0) + 1);
      }
    },

    /**
     * Wakes inventory reads for a machine that just became reachable again: drops any hung call,
     * clears failure back-off and exhausted retries, and prompts a fresh read at once.
     */
    noteHostReturned(hostId: string): void {
      const hadFailure = failures.has(hostId);
      const hadLoading = loading.has(hostId);
      forgetFailures(hostId);
      clearLoadTimeout(hostId);
      loading.delete(hostId);
      const hadRetries = forgetRetries(hostId);
      if (hadFailure || hadLoading || hadRetries) notify();
    },

    /**
     * The project's account key; null when it has no account identity (an SSH project whose host
     * is not a paired machine or does not list it, a host with no machine id, or an id the account
     * server rejects); undefined while that cannot be decided yet: a paired host this desktop does
     * not list (its inventory has not loaded, or the host was forgotten), or an SSH project before
     * the paired hosts, the SSH hosts or the matching host's inventory are known.
     */
    accountProjectKey(
      project: RegisteredProject,
      self: string | null,
      remoteState: RemoteHostState,
      sshHosts: readonly SidebarHost[] | null = [],
    ): string | null | undefined {
      const target = project.target;
      if (!target || target.kind === "local") return identityKey(self, project.workspaceId);
      if (target.kind === "pairedDaemon") {
        const host = findPairedHostForTarget(target.hostId, remoteState);
        return host ? identityKey(host.machineId, project.remoteWorkspaceId) : undefined;
      }
      if (remoteState.nativeStatus !== "ready" || sshHosts === null) return undefined;
      const pairedHostId = projectPairedHostId(project, resolveSshHostToPairedHost(sshHosts, remoteState));
      if (pairedHostId === undefined) return null;
      const host = readyPairedHost(remoteState, pairedHostId);
      if (!host) return undefined;
      const rows = cachedRows(host);
      if (!rows) {
        void loadInventory(host);
        return undefined;
      }
      const row = rows.find((candidate) => sameRoot(candidate.repoRoot, project.repoRoot));
      return row ? identityKey(host.machineId, row.remoteWorkspaceId) : null;
    },

    /**
     * What this desktop opens for one document entry. The root of a self-owned entry comes from
     * this machine (its own list, else its daemon catalog, read through `catalog`), and a peer's
     * root from that peer's inventory; the document itself never carries a path.
     */
    async projectFromAccountEntry(
      entry: AccountProjectEntry,
      self: string,
      remoteState: RemoteHostState,
      revision = 0,
      catalog: () => Promise<readonly AccountCatalogRow[]> = () => deps.catalogProjects(),
    ): Promise<AccountProjectResolution> {
      const placeholder = (unavailable: AccountProjectUnavailable): AccountProjectPlaceholder => ({
        key: entry.key, machineId: entry.machineId, workspaceId: entry.workspaceId, label: entry.label, unavailable,
      });
      if (entry.machineId === self) {
        const local = deps.localProjects().find((project) =>
          project.workspaceId === entry.workspaceId && (!project.target || project.target.kind === "local"));
        if (local) return local;
        let rows: readonly AccountCatalogRow[];
        try {
          rows = await catalog();
        } catch (error) {
          // The entry stays a placeholder that says why; a failed read never claims that the project
          // left this machine.
          return placeholder(toIpcError(error).code === "DAEMON_UPGRADE_REQUIRED" ? "serviceTooOld" : "notRead");
        }
        const row = rows.find((candidate) => candidate.workspaceId === entry.workspaceId);
        if (!row) return placeholder("notOnThisMachine");
        const project: RegisteredProject = { workspaceId: row.workspaceId, repoRoot: row.repoRoot, gitRoot: null };
        deps.addLocalProject(project);
        return project;
      }
      // One machine can be listed under two host ids (a re-pair leaves the old row behind), so
      // prefer a host that can actually be asked and keep the first match as the fallback.
      const candidates = Object.values(remoteState.hosts).filter((candidate) => candidate.machineId === entry.machineId);
      if (candidates.length === 0) return placeholder("notPaired");
      const preferred = candidates.find((candidate) => readyPairedHost(remoteState, candidate.hostId) !== null)
        ?? candidates[0];
      const host = readyPairedHost(remoteState, preferred.hostId);
      if (!host) return placeholder("machineOffline");
      const rows = cachedRows(host);
      if (!rows) {
        void loadInventory(host);
        return placeholder("machineOffline");
      }
      const row = rows.find((candidate) => candidate.remoteWorkspaceId === entry.workspaceId);
      const retryKey = `${host.hostId}\0${entry.workspaceId}`;
      if (row) {
        return {
          workspaceId: await deps.pairedDesktopWorkspaceId(host.hostId, entry.workspaceId),
          remoteWorkspaceId: entry.workspaceId,
          target: { kind: "pairedDaemon", hostId: host.hostId },
          repoRoot: row.repoRoot,
          gitRoot: row.gitRoot,
          gitRemote: row.gitRemote,
          gitCommonDir: row.gitCommonDir,
          gitBranch: row.gitBranch,
          gitHead: row.gitHead,
          hostLabel: host.displayName ?? host.name,
        };
      }
      const retry = retries.get(retryKey);
      if (retry?.revision === revision) return placeholder(retry.running ? "pendingInventory" : "notOnHost");
      startRetries(host, entry.workspaceId, retryKey, revision);
      return placeholder("pendingInventory");
    },
  };
}

export type AccountProjectIdentity = ReturnType<typeof createAccountProjectIdentity>;

// The one cache of this machine's id for every reader in this window.
const desktopIdentity = createAccountProjectIdentity();
export const selfMachineId = desktopIdentity.selfMachineId;
export const forgetSelfMachineId = desktopIdentity.forgetSelfMachineId;

/**
 * The owner a project's lane rows are keyed by: the machine and that machine's own workspace id,
 * from the same rule as `accountProjectKey`, so a row has one key on every viewer. Null keeps the
 * legacy key: an SSH project, or a machine id that is unknown or not a valid account id.
 */
export function projectLaneOwner(project: RegisteredProject, self: string | null, remoteState: RemoteHostState): LaneOwner | null {
  if (project.target?.kind === "ssh") return null;
  const key = desktopIdentity.accountProjectKey(project, self, remoteState);
  if (!key) return null;
  const [machineId, workspaceId] = key.split("/");
  return { machineId, workspaceId };
}

/** Every project's lane owner, by its viewer-side workspace id; projects with no owner are left out. */
export function laneOwnersOf(
  projects: readonly RegisteredProject[],
  self: string | null,
  remoteState: RemoteHostState,
): Record<string, LaneOwner> {
  const owners: Record<string, LaneOwner> = {};
  for (const project of projects) {
    const owner = projectLaneOwner(project, self, remoteState);
    if (owner) owners[project.workspaceId] = owner;
  }
  return owners;
}

/** A lookup over `laneOwnersOf`; absent owners keep every key legacy. */
export function laneOwnerLookup(owners: Readonly<Record<string, LaneOwner>> | undefined): LaneOwnerOf | undefined {
  return owners ? (workspaceId) => owners[workspaceId] ?? null : undefined;
}

/**
 * The section a sidebar group's lane order is read from and written to.
 *
 * A group can hold members of several machines and each viewer picks its own primary, so the
 * section is the lexicographically smallest qualified `<machineId>~<workspaceId>` among the
 * members that have an owner: the same on every viewer. With none (or no owners at all, an older
 * hub) it is the primary's plain workspace id, as before key format 2.
 */
export function groupSectionId(
  group: { readonly primaryProject: RegisteredProject; readonly memberProjects: readonly RegisteredProject[] },
  ownerOf?: LaneOwnerOf,
): string {
  return groupMemberSections(group, ownerOf)[0] ?? group.primaryProject.workspaceId;
}

/** The group members' qualified sections in id order, the first of which is `groupSectionId`. */
export function groupMemberSections(
  group: { readonly memberProjects: readonly RegisteredProject[] },
  ownerOf?: LaneOwnerOf,
): string[] {
  if (!ownerOf) return [];
  const sections = new Set<string>();
  for (const member of group.memberProjects) {
    const owner = ownerOf(member.workspaceId);
    if (owner) sections.add(qualifiedLaneWorkspaceId(owner.machineId, owner.workspaceId));
  }
  return [...sections].sort((left, right) => (left < right ? -1 : left > right ? 1 : 0));
}
