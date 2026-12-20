import { act, cleanup, render } from "@testing-library/react";
import { useEffect, useMemo, useState, useSyncExternalStore } from "react";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import type { RegisteredProject } from "./lib/tauri";
import type { SshHost } from "./lib/sshHosts";
import type { TerminalLifecycle, TerminalSession } from "./lib/types";
import type { RemoteHostState } from "./state/remoteHostStore";
import type { WorkspaceState } from "./state/workspaceStore";
import {
  clearWorkspaceSnapshot,
  getWorkspaceSnapshot,
  listWorkspaceSnapshots,
  setWorkspaceSnapshot,
  subscribeWorkspaceSnapshots,
} from "./state/workspaceSnapshotCache";
import {
  applyProjectPromotion,
  findPromotableSshProjects,
  hasLiveWorkspaceSessions,
} from "./lib/projectPromotion";
import { buildSidebarModel } from "./components/sidebar/sidebarModel";
import { listShortcutWorktrees } from "./state/shortcutLadder";
import {
  loadCollapsedProjects,
  loadWorktreeOrder,
  persistCollapsedProjects,
  persistWorktreeOrder,
} from "./lib/sidebarPersistence";
import { persistActiveProjectId, persistProjects } from "./lib/appShellPersistence";
import { ACTIVE_PROJECT_STORAGE_KEY, PROJECTS_STORAGE_KEY } from "./lib/storageKeys";

const proHostId = "79b83fa8-1111-2222-3333-444455556666";

const remoteState: RemoteHostState = {
  hosts: {
    [proHostId]: {
      hostId: proHostId,
      name: "Indoui-MacBookPro-3",
      displayName: "Indoui-MacBookPro-3",
      address: "https://relay.ferryx.dev",
      relayOrigin: "https://relay.ferryx.dev",
      machineId: "machine-pro",
      transport: "relay",
      authStatus: "paired",
      grantScope: "machine",
      generation: "1",
      online: true,
      sshHostId: "ssh-macbook-pro",
    },
  },
  activeHostId: proHostId,
  discovering: false,
  nativeStatus: "ready",
  machineFeaturesEnabled: true,
};

const sshHosts: SshHost[] = [
  { id: "ssh-macbook-pro", label: "macbook-pro", hostname: "100.110.225.110", username: "indo", source: "manual", authMethod: "agent" },
];

const daemonFerryx: RegisteredProject = {
  workspaceId: "daemon:5e8f",
  repoRoot: "/Volumes/T9-Mac/project/ferryx",
  gitRoot: "/Volumes/T9-Mac/project/ferryx",
  gitCommonDir: "/Volumes/T9-Mac/project/ferryx/.git",
  gitRemote: "git@github.com:Indosaram/ferryx.git",
  target: { kind: "pairedDaemon", hostId: proHostId },
  remoteWorkspaceId: "remote-ferryx",
};

const sshFerryx: RegisteredProject = {
  workspaceId: "ssh:a2e5",
  repoRoot: "/Volumes/T9-Mac/project/ferryx",
  gitRoot: "/Volumes/T9-Mac/project/ferryx",
  gitCommonDir: "/Volumes/T9-Mac/project/ferryx/.git",
  gitRemote: "git@github.com:Indosaram/ferryx.git",
  target: { kind: "ssh", hostId: "ssh-macbook-pro" },
};

function makeSnapshot(workspaceId: string, lifecycle?: TerminalLifecycle): WorkspaceState {
  const sessions: Record<string, TerminalSession> = lifecycle
    ? {
        "sess-1": {
          id: "sess-1",
          cwd: "/Volumes/T9-Mac/project/ferryx",
          workspaceId,
          worktree: null,
          backendSessionId: null,
          lifecycle,
        },
      }
    : {};
  return { workspaceId, sessions } as unknown as WorkspaceState;
}

/**
 * Exercises the exact reactive promotion + snapshot-subscription + stable-key memoization
 * contract wired in App.tsx without mounting full native Tauri shells.
 */
function PromotionHarness({
  initialLocalProjects,
  accountProjectsOverride,
  initialActiveProjectId,
  onState,
}: {
  initialLocalProjects: RegisteredProject[];
  accountProjectsOverride?: RegisteredProject[];
  initialActiveProjectId: string;
  onState: (out: {
    localProjects: RegisteredProject[];
    effectiveProjects: RegisteredProject[];
    activeProjectId: string;
    liveSshWorkspaceIds: ReadonlySet<string>;
    promotionRuns: number;
  }) => void;
}) {
  const [localProjects, setLocalProjects] = useState(initialLocalProjects);
  const [activeProjectId, setActiveProjectId] = useState(initialActiveProjectId);
  const [promotionRuns, setPromotionRuns] = useState(0);

  const liveSshKey = useSyncExternalStore(
    subscribeWorkspaceSnapshots,
    () => {
      const ids: string[] = [];
      for (const project of localProjects) {
        if (project.target?.kind !== "ssh") continue;
        const snap = getWorkspaceSnapshot(project.workspaceId);
        if (hasLiveWorkspaceSessions(snap?.sessions)) {
          ids.push(project.workspaceId);
        }
      }
      ids.sort();
      return ids.join("\0");
    },
  );
  const liveSshWorkspaceIds = useMemo<ReadonlySet<string>>(
    () => new Set(liveSshKey ? liveSshKey.split("\0") : []),
    [liveSshKey],
  );
  const effectiveProjects = accountProjectsOverride ?? localProjects;

  useEffect(() => {
    const { remaps } = findPromotableSshProjects(
      localProjects,
      effectiveProjects,
      sshHosts,
      remoteState,
      liveSshWorkspaceIds,
    );
    if (remaps.size === 0) return;
    const currentCollapsed = loadCollapsedProjects() ?? new Set<string>();
    const currentWorktreeOrder = loadWorktreeOrder();
    const promoted = applyProjectPromotion(
      {
        localProjects,
        activeProjectId,
        worktreeOrder: currentWorktreeOrder,
        collapsedGroupIds: currentCollapsed,
      },
      remaps,
    );
    if (!promoted.changed) return;
    setPromotionRuns((n) => n + 1);
    if (promoted.localProjects.length !== localProjects.length) {
      setLocalProjects(promoted.localProjects);
      persistProjects(promoted.localProjects);
    }
    if (promoted.activeProjectId !== activeProjectId) {
      setActiveProjectId(promoted.activeProjectId);
      persistActiveProjectId(promoted.activeProjectId);
    }
    if (promoted.worktreeOrder !== currentWorktreeOrder) {
      persistWorktreeOrder(promoted.worktreeOrder);
    }
    const collapsedChanged =
      promoted.collapsedGroupIds.size !== currentCollapsed.size ||
      [...promoted.collapsedGroupIds].some((id) => !currentCollapsed.has(id));
    if (collapsedChanged) {
      persistCollapsedProjects(promoted.collapsedGroupIds);
    }
    for (const sshId of remaps.keys()) {
      clearWorkspaceSnapshot(sshId);
    }
  }, [localProjects, effectiveProjects, liveSshWorkspaceIds, activeProjectId]);

  onState({ localProjects, effectiveProjects, activeProjectId, liveSshWorkspaceIds, promotionRuns });
  return null;
}

describe("App reactive SSH-to-paired promotion & Air/Pro end-to-end parity", () => {
  beforeEach(() => {
    window.localStorage.clear();
    clearWorkspaceSnapshot();
  });

  afterEach(() => {
    cleanup();
    clearWorkspaceSnapshot();
  });

  it("auto-promotes idle Air/Pro duplicate ssh:* -> daemon:* and aligns sidebar model with Cmd+1", async () => {
    persistProjects([daemonFerryx, sshFerryx]);
    persistActiveProjectId("ssh:a2e5");
    persistWorktreeOrder({
      "ssh:a2e5": ["ssh:a2e5:/Volumes/T9-Mac/project/ferryx"],
    });
    persistCollapsedProjects(new Set(["ssh:a2e5"]));

    let state!: Parameters<Parameters<typeof PromotionHarness>[0]["onState"]>[0];
    await act(async () => {
      render(
        <PromotionHarness
          initialLocalProjects={[daemonFerryx, sshFerryx]}
          initialActiveProjectId="ssh:a2e5"
          onState={(s) => { state = s; }}
        />,
      );
    });

    expect(state.localProjects.map((p) => p.workspaceId)).toEqual(["daemon:5e8f"]);
    expect(state.activeProjectId).toBe("daemon:5e8f");
    expect(state.promotionRuns).toBe(1);
    expect(JSON.parse(window.localStorage.getItem(PROJECTS_STORAGE_KEY) ?? "[]").map((p: RegisteredProject) => p.workspaceId)).toEqual(["daemon:5e8f"]);
    expect(window.localStorage.getItem(ACTIVE_PROJECT_STORAGE_KEY)).toBe("daemon:5e8f");
    expect(loadWorktreeOrder()).toEqual({
      "daemon:5e8f": ["daemon:5e8f:/Volumes/T9-Mac/project/ferryx"],
    });
    expect([...(loadCollapsedProjects() ?? new Set())]).toEqual(["daemon:5e8f"]);

    // Verify 1:1 parity between buildSidebarModel and Cmd+1 (listShortcutWorktrees)
    const model = buildSidebarModel({
      source: "desktop",
      generatedAt: "",
      projects: state.effectiveProjects,
      activeProjectId: state.activeProjectId,
      worktrees: [{ path: "/Volumes/T9-Mac/project/ferryx", branch: "main", isMain: true, workspaceId: "daemon:5e8f" }],
      inactiveProjectWorktrees: {},
      hosts: sshHosts,
      remoteState,
      reachability: () => ({ supported: true, entry: { hostId: proHostId, generation: "1", state: "online", checkedAtMs: 1, lastError: null } }),
      worktreeOrder: loadWorktreeOrder(),
      collapsedGroupIds: new Set(),
      advancedFeatures: false,
      listingFailures: {},
      protectedWorkspaceIds: state.liveSshWorkspaceIds,
    });
    const ladder = listShortcutWorktrees({
      projects: state.effectiveProjects,
      activeProjectId: state.activeProjectId,
      activeWorktrees: [{ path: "/Volumes/T9-Mac/project/ferryx", branch: "main", isMain: true, workspaceId: "daemon:5e8f" }],
      worktreeOrder: loadWorktreeOrder(),
      hosts: sshHosts,
      remoteState,
      protectedWorkspaceIds: state.liveSshWorkspaceIds,
    });
    expect(model.projects).toHaveLength(1);
    expect(model.projects[0].primaryWorkspaceId).toBe("daemon:5e8f");
    expect(ladder[0]?.workspaceId).toBe("daemon:5e8f");
  });

  it("holds over an inactive ssh:* workspace with a live PTY and promotes automatically on exited or failed without thrashing", async () => {
    setWorkspaceSnapshot("ssh:a2e5", makeSnapshot("ssh:a2e5", "running"));
    let state!: Parameters<Parameters<typeof PromotionHarness>[0]["onState"]>[0];

    await act(async () => {
      render(
        <PromotionHarness
          initialLocalProjects={[daemonFerryx, sshFerryx]}
          initialActiveProjectId="daemon:5e8f"
          onState={(s) => { state = s; }}
        />,
      );
    });

    // Held over while inactive ssh:a2e5 has a live running PTY
    expect(state.localProjects.map((p) => p.workspaceId)).toEqual(["daemon:5e8f", "ssh:a2e5"]);
    expect([...state.liveSshWorkspaceIds]).toEqual(["ssh:a2e5"]);
    expect(state.promotionRuns).toBe(0);

    // Transition inactive ssh:a2e5 session to terminal "failed" -> must auto-promote immediately
    await act(async () => {
      setWorkspaceSnapshot("ssh:a2e5", makeSnapshot("ssh:a2e5", "failed"));
    });

    expect(state.localProjects.map((p) => p.workspaceId)).toEqual(["daemon:5e8f"]);
    expect(state.liveSshWorkspaceIds.size).toBe(0);
    expect(state.promotionRuns).toBe(1);
    expect(listWorkspaceSnapshots().some(([id]) => id === "ssh:a2e5")).toBe(false);
  });

  it("promotes local ssh:* when daemon:* exists only in accountProjects.projects", async () => {
    let state!: Parameters<Parameters<typeof PromotionHarness>[0]["onState"]>[0];
    await act(async () => {
      render(
        <PromotionHarness
          initialLocalProjects={[sshFerryx]}
          accountProjectsOverride={[daemonFerryx, sshFerryx]}
          initialActiveProjectId="ssh:a2e5"
          onState={(s) => { state = s; }}
        />,
      );
    });

    expect(state.localProjects).toEqual([]);
    expect(state.activeProjectId).toBe("daemon:5e8f");
    expect(state.promotionRuns).toBe(1);
  });
});
