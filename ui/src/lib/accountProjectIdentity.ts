import { createPairedDaemonProjectAdapter, type PairedDaemonProjectAdapter } from "./pairedDaemonProject";
import { getMigratedItem, PROJECTS_STORAGE_KEY } from "./storageKeys";
import { getRemoteStatus, listCatalogProjects, pairedDesktopWorkspaceId, type RegisteredProject } from "./tauri";
import { persistProjects } from "./appShellPersistence";
import { resolveSshHostToPairedHost } from "../components/sidebar/sidebarDedup";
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

export type AccountInventoryRow = Awaited<ReturnType<PairedDaemonProjectAdapter["projects"]>>["projects"][number];

export interface AccountProjectIdentityDependencies {
  remoteStatus(): Promise<{ machineId?: string | null }>;
  pairedDesktopWorkspaceId(hostId: string, remoteWorkspaceId: string): Promise<string>;
  catalogProjects(): Promise<readonly { workspaceId: string; repoRoot: string }[]>;
  hostProjects(host: HostEndpoint & { generation: string }): Promise<readonly AccountInventoryRow[]>;
  localProjects(): RegisteredProject[];
  addLocalProject(project: RegisteredProject): void;
}

/** Tries of a missing entry against its host's inventory, as offsets from the first try. */
export const INVENTORY_RETRY_OFFSETS_MS = [0, 1_000, 3_000, 10_000] as const;

/** How long one try may take before it counts as a miss and the retry schedule moves on. */
export const INVENTORY_ATTEMPT_TIMEOUT_MS = 10_000;

/** Resolves once `promise` settles, or after `timeoutMs` so a hung call counts as a miss. */
function withinTimeout(promise: Promise<unknown>, timeoutMs: number): Promise<void> {
  return new Promise<void>((resolve) => {
    const timer = setTimeout(resolve, timeoutMs);
    promise.then(
      () => { clearTimeout(timer); resolve(); },
      () => { clearTimeout(timer); resolve(); },
    );
  });
}

function storedProjects(): RegisteredProject[] {
  try {
    const stored: unknown = JSON.parse(getMigratedItem(PROJECTS_STORAGE_KEY) ?? "[]");
    return Array.isArray(stored) ? stored : [];
  } catch {
    return [];
  }
}

const defaultDependencies: AccountProjectIdentityDependencies = {
  remoteStatus: getRemoteStatus,
  pairedDesktopWorkspaceId,
  catalogProjects: listCatalogProjects,
  async hostProjects(host) {
    const adapter = createPairedDaemonProjectAdapter({ hostId: host.hostId, generation: host.generation });
    await adapter.capabilities();
    return (await adapter.projects()).projects;
  },
  localProjects: storedProjects,
  addLocalProject(project) {
    const current = storedProjects();
    if (current.some((row) => row?.workspaceId === project.workspaceId)) return;
    persistProjects([...current, project]);
  },
};

type RetryState = { revision: number; tries: number; running: boolean; timers: ReturnType<typeof setTimeout>[] };

export function createAccountProjectIdentity(deps: AccountProjectIdentityDependencies = defaultDependencies) {
  let selfMachine: Promise<string | null> | null = null;
  const inventories = new Map<string, { generation: string; rows: readonly AccountInventoryRow[] }>();
  const loading = new Map<string, Promise<void>>();
  const retries = new Map<string, RetryState>();
  const listeners = new Set<() => void>();
  const notify = () => { for (const listener of [...listeners]) listener(); };

  function cachedRows(host: HostEndpoint & { generation: string }) {
    const cached = inventories.get(host.hostId);
    return cached?.generation === host.generation ? cached.rows : null;
  }

  function loadInventory(host: HostEndpoint & { generation: string }, announce = true): Promise<void> {
    const running = loading.get(host.hostId);
    if (running) return running;
    const load = deps.hostProjects(host).then(
      (rows) => {
        loading.delete(host.hostId);
        inventories.set(host.hostId, { generation: host.generation, rows });
        if (announce) notify();
      },
      () => { loading.delete(host.hostId); },
    );
    loading.set(host.hostId, load);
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
      await withinTimeout(loadInventory(host, false), INVENTORY_ATTEMPT_TIMEOUT_MS);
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
        (status) => status.machineId ?? null,
        () => null,
      ).then((machineId) => {
        if (!machineId) selfMachine = null;
        return machineId;
      });
      return selfMachine;
    },

    /** Called whenever an entry may resolve differently: an inventory answered or its retries ran out. */
    subscribe(listener: () => void): () => void {
      listeners.add(listener);
      return () => { listeners.delete(listener); };
    },

    /**
     * The project's account key, or null when it has no account identity: an SSH project whose
     * host is not a paired machine, a host with no machine id, or an id the account server rejects.
     */
    accountProjectKey(
      project: RegisteredProject,
      self: string | null,
      remoteState: RemoteHostState,
      sshHosts: readonly SidebarHost[] = [],
    ): string | null {
      const target = project.target;
      if (!target || target.kind === "local") return identityKey(self, project.workspaceId);
      if (target.kind === "pairedDaemon") {
        return identityKey(remoteState.hosts[target.hostId]?.machineId, project.remoteWorkspaceId);
      }
      const pairedHostId = projectPairedHostId(project, resolveSshHostToPairedHost(sshHosts, remoteState));
      if (pairedHostId === undefined) return null;
      const host = readyPairedHost(remoteState, pairedHostId);
      if (!host) return null;
      const rows = cachedRows(host);
      if (!rows) {
        void loadInventory(host);
        return null;
      }
      const row = rows.find((candidate) => sameRoot(candidate.repoRoot, project.repoRoot));
      return row ? identityKey(host.machineId, row.remoteWorkspaceId) : null;
    },

    /**
     * What this desktop opens for one document entry. The root of a self-owned entry comes from
     * this machine (its own list, else its daemon catalog), and a peer's root from that peer's
     * inventory; the document itself never carries a path.
     */
    async projectFromAccountEntry(
      entry: AccountProjectEntry,
      self: string,
      remoteState: RemoteHostState,
      revision = 0,
    ): Promise<AccountProjectResolution> {
      const placeholder = (unavailable: AccountProjectUnavailable): AccountProjectPlaceholder => ({
        key: entry.key, machineId: entry.machineId, workspaceId: entry.workspaceId, label: entry.label, unavailable,
      });
      if (entry.machineId === self) {
        const local = deps.localProjects().find((project) =>
          project?.workspaceId === entry.workspaceId && (!project.target || project.target.kind === "local"));
        if (local) return local;
        let catalog: readonly { workspaceId: string; repoRoot: string }[];
        try {
          catalog = await deps.catalogProjects();
        } catch {
          // An older daemon does not know the request; the entry stays a placeholder.
          return placeholder("notOnThisMachine");
        }
        const row = catalog.find((candidate) => candidate.workspaceId === entry.workspaceId);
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

const desktopIdentity = createAccountProjectIdentity();
export const selfMachineId = desktopIdentity.selfMachineId;
export const accountProjectKey = desktopIdentity.accountProjectKey;
export const projectFromAccountEntry = desktopIdentity.projectFromAccountEntry;
export const subscribeAccountProjectIdentity = desktopIdentity.subscribe;
