// Two desktops of one account, Air and Pro, each with its own checkout of the ferryx repo and the
// other machine's checkout paired in. Both checkouts share a git remote, so each viewer merges
// them into one sidebar group, with its own local checkout as the primary.
import type { RegisteredProject } from "../lib/tauri";
import type { Worktree } from "../lib/types";
import type { HostEndpoint, RemoteHostState } from "../state/remoteHostStore";

export const FERRYX_REMOTE = "git@github.com:indo/ferryx.git";
export const AIR_MACHINE = "mach-air";
export const PRO_MACHINE = "mach-pro";

const worktree = (path: string, branch: string): Worktree => ({
  path, head: "abc", branch, bare: false, detached: false, locked: null, prunable: null,
});

export const AIR_ROOT = worktree("/Users/air/ferryx", "main");
export const AIR_LANE = worktree("/Users/air/ferryx/.ferryx-worktrees/ferryx/air-lane", "ferryx/ferryx/air-lane");
export const PRO_ROOT = worktree("/Users/pro/ferryx", "main");
export const PRO_LANE = worktree("/Users/pro/ferryx/.ferryx-worktrees/ferryx-pro/pro-lane", "ferryx/ferryx-pro/pro-lane");

export type MachineViewer = {
  readonly self: string;
  readonly projects: RegisteredProject[];
  readonly remoteState: RemoteHostState;
  readonly hosts: HostEndpoint[];
  readonly activeProjectId: string;
  readonly worktrees: Worktree[];
  readonly inactiveProjectWorktrees: Record<string, Worktree[]>;
  /** The viewer-side workspace id of the other machine's checkout. */
  readonly pairedWorkspaceId: string;
};

function host(hostId: string, machineId: string | undefined, name: string): HostEndpoint {
  return { hostId, name, address: "", transport: "relay", online: true, authStatus: "paired", grantScope: "machine", ...(machineId ? { machineId } : {}) };
}

function viewer(options: {
  self: string;
  local: RegisteredProject;
  paired: RegisteredProject & { target: { kind: "pairedDaemon"; hostId: string } };
  pairedMachine: string | undefined;
  localRows: Worktree[];
  pairedRows: Worktree[];
}): MachineViewer {
  const hosts = [host(options.paired.target.hostId, options.pairedMachine, "Peer")];
  return {
    self: options.self,
    projects: [options.local, options.paired],
    hosts,
    remoteState: {
      hosts: Object.fromEntries(hosts.map((entry) => [entry.hostId, entry])),
      activeHostId: null, discovering: false, nativeStatus: "ready", machineFeaturesEnabled: true,
    },
    activeProjectId: options.local.workspaceId,
    worktrees: options.localRows,
    inactiveProjectWorktrees: { [options.paired.workspaceId]: options.pairedRows },
    pairedWorkspaceId: options.paired.workspaceId,
  };
}

/** Air's desktop: Air's checkout is local (`ferryx`), Pro's is paired as `daemon:pro-ferryx`. */
export function airViewer(options: { pairedMachine?: string | undefined } = { pairedMachine: PRO_MACHINE }): MachineViewer {
  return viewer({
    self: AIR_MACHINE,
    local: { workspaceId: "ferryx", repoRoot: AIR_ROOT.path, gitRoot: AIR_ROOT.path, gitRemote: FERRYX_REMOTE },
    paired: {
      workspaceId: "daemon:pro-ferryx", repoRoot: PRO_ROOT.path, gitRoot: PRO_ROOT.path, gitRemote: FERRYX_REMOTE,
      target: { kind: "pairedDaemon", hostId: "host-pro" }, remoteWorkspaceId: "ferryx-pro",
    },
    pairedMachine: options.pairedMachine,
    localRows: [AIR_ROOT, AIR_LANE],
    pairedRows: [PRO_ROOT, PRO_LANE],
  });
}

/** Pro's desktop: Pro's checkout is local (`ferryx-pro`), Air's is paired as `daemon:air-ferryx`. */
export function proViewer(): MachineViewer {
  return viewer({
    self: PRO_MACHINE,
    local: { workspaceId: "ferryx-pro", repoRoot: PRO_ROOT.path, gitRoot: PRO_ROOT.path, gitRemote: FERRYX_REMOTE },
    paired: {
      workspaceId: "daemon:air-ferryx", repoRoot: AIR_ROOT.path, gitRoot: AIR_ROOT.path, gitRemote: FERRYX_REMOTE,
      target: { kind: "pairedDaemon", hostId: "host-air" }, remoteWorkspaceId: "ferryx",
    },
    pairedMachine: AIR_MACHINE,
    localRows: [PRO_ROOT, PRO_LANE],
    pairedRows: [AIR_ROOT, AIR_LANE],
  });
}

/** Each row's key once qualified: the same on both viewers. */
export const QUALIFIED_KEYS = {
  airRoot: "p:mach-air~ferryx/Users/air/ferryx",
  airLane: "w:mach-air~ferryx/air-lane",
  proRoot: "p:mach-pro~ferryx-pro/Users/pro/ferryx",
  proLane: "w:mach-pro~ferryx-pro/pro-lane",
} as const;

/** The section both viewers order the merged group under: the smaller qualified member id. */
export const GROUP_SECTION = "mach-air~ferryx";
