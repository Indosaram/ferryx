import { act, cleanup, render } from "@testing-library/react";
import { useCallback, useMemo, useState, useSyncExternalStore } from "react";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import type { RegisteredProject } from "./lib/tauri";
import type { SshHost } from "./lib/sshHosts";
import type { TerminalLifecycle, TerminalSession, Worktree } from "./lib/types";
import type { RemoteHostState } from "./state/remoteHostStore";
import type { WorkspaceState } from "./state/workspaceStore";
import {
  clearWorkspaceSnapshot,
  listWorkspaceSnapshots,
  setSavedSessionUnread,
  setWorkspaceSnapshot,
  subscribeWorkspaceSnapshots,
} from "./state/workspaceSnapshotCache";
import { liveSshWorkspaceKey, useSshProjectPromotion } from "./state/sshProjectPromotion";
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
 * Mounts the promotion hook App.tsx uses, fed by the same live-PTY key, without the native shell.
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
  const [localProjects, setLocalProjectsState] = useState(initialLocalProjects);
  const [activeProjectId, setActiveProjectId] = useState(initialActiveProjectId);
  const [promotionRuns, setPromotionRuns] = useState(0);
  const setLocalProjects = useCallback((next: RegisteredProject[]) => {
    setPromotionRuns((n) => n + 1);
    setLocalProjectsState(next);
  }, []);

  const liveSshKey = useSyncExternalStore(
    subscribeWorkspaceSnapshots,
    () => liveSshWorkspaceKey(localProjects, undefined, null, listWorkspaceSnapshots()),
  );
  const liveSshWorkspaceIds = useMemo<ReadonlySet<string>>(
    () => new Set(liveSshKey ? liveSshKey.split("\0") : []),
    [liveSshKey],
  );
  const effectiveProjects = accountProjectsOverride ?? localProjects;

  useSshProjectPromotion({
    localProjects,
    projects: effectiveProjects,
    sshHosts,
    remoteState,
    liveSshWorkspaceIds,
    activeProjectId,
    currentState: () => null,
    setLocalProjects,
    setActiveProjectId,
  });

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

  it("keeps an SSH project while the saved session could not be read", async () => {
    setSavedSessionUnread(true);
    let state!: Parameters<Parameters<typeof PromotionHarness>[0]["onState"]>[0];
    await act(async () => {
      render(<PromotionHarness initialLocalProjects={[daemonFerryx, sshFerryx]} initialActiveProjectId="daemon:5e8f" onState={(s) => { state = s; }} />);
    });
    expect(state.localProjects.map((project) => project.workspaceId)).toEqual(["daemon:5e8f", "ssh:a2e5"]);

    // Once it was read, a project that holds nothing is folded as before.
    await act(async () => { setSavedSessionUnread(false); });
    expect(state.localProjects.map((project) => project.workspaceId)).toEqual(["daemon:5e8f"]);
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
    const mainWorktree: Worktree = {
      path: "/Volumes/T9-Mac/project/ferryx",
      head: "abc123",
      branch: "main",
      bare: false,
      detached: false,
      locked: null,
      prunable: null,
      workspaceId: "daemon:5e8f",
    };
    const model = buildSidebarModel({
      source: "desktop",
      generatedAt: "",
      projects: state.effectiveProjects,
      activeProjectId: state.activeProjectId,
      worktrees: [mainWorktree],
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
      activeWorktrees: [mainWorktree],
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
