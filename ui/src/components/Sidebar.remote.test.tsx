import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { Sidebar } from "./Sidebar";
import type { RegisteredProject } from "../lib/types";
import { remoteHostStore } from "../state/remoteHostStore";

const native = vi.hoisted(() => ({ openNativePopupMenu: vi.fn(), revealPath: vi.fn() }));
const toastMocks = vi.hoisted(() => ({ info: vi.fn(), success: vi.fn(), error: vi.fn() }));
vi.mock("sonner", () => ({ toast: toastMocks }));
vi.mock("../lib/nativeMenu", () => ({ openNativePopupMenu: native.openNativePopupMenu }));
vi.mock("../lib/tauri", () => ({ revealPath: native.revealPath }));
vi.mock("../lib/sshHosts", async (importOriginal) => ({
  ...await importOriginal<typeof import("../lib/sshHosts")>(),
  useSshHosts: () => ({ hosts: [{ id: "build", label: "Build machine", os: "linux" }] }),
  getCachedSshHosts: () => [{ id: "build", label: "Build machine", os: "linux" }],
  subscribeSshHosts: () => () => undefined,
}));
const project: RegisteredProject = { workspaceId: "ssh:opaque-hash", repoRoot: "/srv/repo", gitRoot: "/srv/repo", target: { kind: "ssh", hostId: "build" } };
beforeEach(() => { localStorage.clear(); vi.clearAllMocks(); native.openNativePopupMenu.mockResolvedValue(() => undefined); });
afterEach(cleanup);

it("renders a host-labelled remote root and selects its explicit backend workspace identity", () => {
  const onSelectWorktree = vi.fn();
  render(<Sidebar projects={[project]} activeProjectId={project.workspaceId} worktrees={[]} agents={[]} activePath="" onSelectWorktree={onSelectWorktree} onCreateWorktree={vi.fn()} />);
  expect(screen.getByRole("button", { name: "repo (Build machine)" })).toBeInTheDocument();
  expect(screen.queryByText(project.workspaceId)).not.toBeInTheDocument();
  fireEvent.click(screen.getByRole("button", { name: "repo Build machine" }));
  expect(onSelectWorktree).toHaveBeenCalledWith(expect.objectContaining({ workspaceId: project.workspaceId, path: project.repoRoot, branch: null }));
});

it("keeps the SSH platform badge beside a working dot", () => {
  render(<Sidebar projects={[project]} activeProjectId={project.workspaceId} worktrees={[]} agents={[]} activePath=""
    activityByWorktreePath={{ [project.repoRoot]: {
      workingCount: 1, waitingCount: 0, doneCount: 0, runningCount: 1,
      hasWorking: true, hasWaiting: false, hasDone: false, hasUnread: false,
    } }}
    onSelectWorktree={vi.fn()} onCreateWorktree={vi.fn()} />);
  expect(screen.getByTestId("worktree-status-dot").querySelector('[data-status-state="working"]')).toBeInTheDocument();
  expect(screen.getByTestId("remote-machine-badge").querySelector("svg")).toHaveAttribute("data-platform", "linux");
});

it("renders remote worktree branch name on the left and machine badge on the right", () => {
  const branchProject: RegisteredProject = {
    workspaceId: "ssh:branch-hash",
    repoRoot: "/srv/backend-app",
    gitRoot: "/srv/backend-app",
    gitBranch: "feature/auth-flow",
    target: { kind: "ssh", hostId: "build" },
  };
  render(
    <Sidebar
      projects={[branchProject]}
      activeProjectId={branchProject.workspaceId}
      worktrees={[]}
      agents={[]}
      activePath=""
      onSelectWorktree={vi.fn()}
      onCreateWorktree={vi.fn()}
    />,
  );
  expect(screen.getByRole("button", { name: "feature/auth-flow Build machine" })).toBeInTheDocument();
  const badge = screen.getByTestId("remote-machine-badge");
  expect(badge).toHaveTextContent("Build machine");
  expect(badge.querySelector("span")).toHaveClass("truncate");
  expect(badge.querySelector("svg")).toHaveAttribute("data-platform", "linux");
});

it("renders a host-labelled remote root for a Windows path with backslashes", () => {
  const winProject: RegisteredProject = {
    workspaceId: "ssh:win-hash",
    repoRoot: "C:\\Users\\sook\\work\\coinbase-scalper",
    gitRoot: "C:\\Users\\sook\\work\\coinbase-scalper",
    target: { kind: "ssh", hostId: "build" },
  };
  render(
    <Sidebar
      projects={[winProject]}
      activeProjectId={winProject.workspaceId}
      worktrees={[]}
      agents={[]}
      activePath=""
      onSelectWorktree={vi.fn()}
      onCreateWorktree={vi.fn()}
    />,
  );
  expect(screen.getByRole("button", { name: "coinbase-scalper (Build machine)" })).toBeInTheDocument();
  expect(screen.queryByRole("button", { name: "C:\\Users\\sook\\work\\coinbase-scalper (Build machine)" })).not.toBeInTheDocument();
});

it("renders clean project name without host label for multi-machine remote project group", () => {
  const winProject: RegisteredProject = {
    workspaceId: "ssh:win-hash",
    repoRoot: "C:\\Users\\sook\\work\\PirateTalk",
    gitRoot: "C:\\Users\\sook\\work\\PirateTalk",
    gitRemote: "https://github.com/Indosaram/PirateTalk.git",
    target: { kind: "ssh", hostId: "build" },
  };
  const linuxProject: RegisteredProject = {
    workspaceId: "ssh:linux-hash",
    repoRoot: "/home/indo/projects/PirateTalk",
    gitRoot: "/home/indo/projects/PirateTalk",
    gitRemote: "https://github.com/Indosaram/PirateTalk.git",
    target: { kind: "ssh", hostId: "build" },
  };
  render(
    <Sidebar
      projects={[winProject, linuxProject]}
      activeProjectId={winProject.workspaceId}
      worktrees={[]}
      agents={[]}
      activePath=""
      onSelectWorktree={vi.fn()}
      onCreateWorktree={vi.fn()}
    />,
  );
  expect(screen.getByRole("button", { name: "PirateTalk" })).toBeInTheDocument();
  expect(screen.queryByRole("button", { name: "PirateTalk (Build machine)" })).not.toBeInTheDocument();
});

it("shows an enabled Add Worktree menu item for an SSH project with gitRoot and triggers creation", async () => {
  const onCreateWorktree = vi.fn();
  render(<Sidebar projects={[project]} activeProjectId={project.workspaceId} worktrees={[]} agents={[]} activePath="" onSelectWorktree={vi.fn()} onCreateWorktree={onCreateWorktree} />);
  await act(async () => { fireEvent.contextMenu(screen.getByRole("button", { name: "repo (Build machine)" })); });
  const [, entries, , onAction] = native.openNativePopupMenu.mock.calls[0];
  expect(entries).toEqual(expect.arrayContaining([
    expect.objectContaining({ id: "add-worktree", label: "Add Worktree", enabled: true }),
    expect.objectContaining({ id: "reveal", label: "Local reveal unavailable over SSH", enabled: false }),
  ]));
  act(() => { onAction("reveal"); onAction("add-worktree"); });
  expect(native.revealPath).not.toHaveBeenCalled();
  expect(onCreateWorktree).toHaveBeenCalledOnce();
  native.openNativePopupMenu.mockClear();
  fireEvent.contextMenu(screen.getByRole("button", { name: "repo Build machine" }));
  expect(native.openNativePopupMenu).not.toHaveBeenCalled();
});

it("disables Add Worktree for a remote project without gitRoot", async () => {
  const noGitProject: RegisteredProject = { ...project, gitRoot: null };
  render(<Sidebar projects={[noGitProject]} activeProjectId={noGitProject.workspaceId} worktrees={[]} agents={[]} activePath="" onSelectWorktree={vi.fn()} onCreateWorktree={vi.fn()} />);
  await act(async () => { fireEvent.contextMenu(screen.getByRole("button", { name: "repo (Build machine)" })); });
  const [, entries] = native.openNativePopupMenu.mock.calls[0];
  expect(entries).toEqual(expect.arrayContaining([
    expect.objectContaining({ id: "add-worktree", enabled: false }),
  ]));
});

it("falls back to the configured host ID rather than a workspace hash when the host is missing", () => {
  render(<Sidebar projects={[{ ...project, target: { kind: "ssh", hostId: "removed" } }]} activeProjectId={project.workspaceId} worktrees={[]} agents={[]} activePath="" onSelectWorktree={vi.fn()} onCreateWorktree={vi.fn()} />);
  expect(screen.getByRole("button", { name: "repo (removed)" })).toBeInTheDocument();
});

it("groups matching remote project under existing local project as a remote worktree", () => {
  const localProject: RegisteredProject = {
    workspaceId: "my-app",
    repoRoot: "/Users/dev/my-app",
    gitRoot: "/Users/dev/my-app",
    gitRemote: "https://github.com/org/my-app.git",
  };
  const remoteProject: RegisteredProject = {
    workspaceId: "ssh:remote-app",
    repoRoot: "/srv/my-app",
    gitRoot: "/srv/my-app",
    gitRemote: "https://github.com/org/my-app.git",
    target: { kind: "ssh", hostId: "build" },
  };
  const localWorktree = {
    path: "/Users/dev/my-app",
    branch: "main",
    head: "111",
    bare: false,
    detached: false,
    locked: null,
    prunable: null,
  };
  const onSelectWorktree = vi.fn();

  render(
    <Sidebar
      projects={[localProject, remoteProject]}
      activeProjectId={localProject.workspaceId}
      worktrees={[localWorktree]}
      agents={[]}
      activePath={localWorktree.path}
      onSelectWorktree={onSelectWorktree}
      onCreateWorktree={vi.fn()}
    />,
  );

  expect(screen.getByRole("button", { name: "my-app" })).toBeInTheDocument();
  expect(screen.queryByRole("button", { name: "my-app (Build machine)" })).not.toBeInTheDocument();

  expect(screen.getByText("main")).toBeInTheDocument();
  expect(screen.getByText("Build machine")).toBeInTheDocument();
  // Rows carry no path line: prove grouping by the remote checkout's row living in the local project's list.
  const remoteRow = within(screen.getByRole("list", { name: "my-app worktrees" })).getByRole("button", { name: /Build machine/ });
  expect(remoteRow).toHaveAttribute("data-shortcut-workspace-id", remoteProject.workspaceId);
  expect(remoteRow).toHaveAttribute("data-shortcut-worktree-path", remoteProject.repoRoot);

  fireEvent.click(screen.getByText("Build machine"));
  expect(onSelectWorktree).toHaveBeenCalledWith(
    expect.objectContaining({
      workspaceId: remoteProject.workspaceId,
      path: remoteProject.repoRoot,
    }),
  );
});

it("groups remote project under local project when git remote matches even if folder names differ", () => {
  const localProject: RegisteredProject = {
    workspaceId: "frontend-local",
    repoRoot: "/Users/dev/frontend-local",
    gitRoot: "/Users/dev/frontend-local",
    gitRemote: "git@github.com:org/frontend.git",
  };
  const remoteProject: RegisteredProject = {
    workspaceId: "ssh:frontend-remote",
    repoRoot: "/var/www/frontend-prod",
    gitRoot: "/var/www/frontend-prod",
    gitRemote: "https://github.com/org/frontend",
    target: { kind: "ssh", hostId: "build" },
  };
  const onSelectWorktree = vi.fn();

  render(
    <Sidebar
      projects={[localProject, remoteProject]}
      activeProjectId={localProject.workspaceId}
      worktrees={[]}
      agents={[]}
      activePath=""
      onSelectWorktree={onSelectWorktree}
      onCreateWorktree={vi.fn()}
    />,
  );

  expect(screen.getByRole("button", { name: "frontend-local" })).toBeInTheDocument();
  expect(screen.queryByRole("button", { name: "frontend-prod (Build machine)" })).not.toBeInTheDocument();

  expect(screen.getByText("Build machine")).toBeInTheDocument();
  // Rows carry no path line: prove grouping by the remote checkout's row living in the local project's list.
  const remoteRow = within(screen.getByRole("list", { name: "frontend-local worktrees" })).getByRole("button", { name: /Build machine/ });
  expect(remoteRow).toHaveAttribute("data-shortcut-workspace-id", remoteProject.workspaceId);
  expect(remoteRow).toHaveAttribute("data-shortcut-worktree-path", remoteProject.repoRoot);
});

it("preserves local worktrees in the sidebar and accurately highlights remote worktree when active", () => {
  const localProject: RegisteredProject = {
    workspaceId: "shared-app",
    repoRoot: "/srv/shared-app",
    gitRoot: "/srv/shared-app",
    gitRemote: "https://github.com/org/shared-app.git",
  };
  const remoteProject: RegisteredProject = {
    workspaceId: "ssh:shared-remote",
    repoRoot: "/srv/shared-app",
    gitRoot: "/srv/shared-app",
    gitRemote: "https://github.com/org/shared-app.git",
    target: { kind: "ssh", hostId: "build" },
  };
  const localWorktree = {
    path: "/srv/shared-app",
    branch: "main",
    head: "111",
    bare: false,
    detached: false,
    locked: null,
    prunable: null,
  };
  const remoteWorktree = {
    path: "/srv/shared-app",
    branch: null,
    head: "222",
    bare: false,
    detached: false,
    locked: null,
    prunable: null,
    workspaceId: remoteProject.workspaceId,
    hostLabel: "Build machine",
  };

  render(
    <Sidebar
      projects={[localProject, remoteProject]}
      activeProjectId={remoteProject.workspaceId}
      worktrees={[remoteWorktree]}
      inactiveProjectWorktrees={{ [localProject.workspaceId]: [localWorktree] }}
      agents={[]}
      activePath={remoteProject.repoRoot}
      onSelectWorktree={vi.fn()}
      onCreateWorktree={vi.fn()}
    />,
  );

  // Both local and remote worktrees must appear in the unified project group
  expect(screen.getByText("main")).toBeInTheDocument();
  expect(screen.getByText("Build machine")).toBeInTheDocument();

  // Remote worktree is active, local worktree is NOT active despite identical paths
  const localRow = screen.getByRole("button", { name: /main/ });
  expect(localRow).not.toHaveAttribute("aria-current");

  const remoteRow = screen.getByRole("button", { name: /Build machine/ });
  expect(remoteRow).toHaveAttribute("aria-current", "true");
});

it("preserves local worktrees in unified group when local project is active and active worktrees are loading", () => {
  const localProject: RegisteredProject = {
    workspaceId: "unified-app",
    repoRoot: "/srv/unified-app",
    gitRoot: "/srv/unified-app",
    gitRemote: "https://github.com/org/unified-app.git",
  };
  const remoteProject: RegisteredProject = {
    workspaceId: "ssh:unified-remote",
    repoRoot: "/srv/unified-app",
    gitRoot: "/srv/unified-app",
    gitRemote: "https://github.com/org/unified-app.git",
    target: { kind: "ssh", hostId: "build" },
  };
  const localWorktree = {
    path: "/srv/unified-app",
    branch: "main",
    head: "111",
    bare: false,
    detached: false,
    locked: null,
    prunable: null,
  };

  render(
    <Sidebar
      projects={[localProject, remoteProject]}
      activeProjectId={localProject.workspaceId}
      worktrees={[]}
      inactiveProjectWorktrees={{ [localProject.workspaceId]: [localWorktree] }}
      agents={[]}
      activePath={localWorktree.path}
      onSelectWorktree={vi.fn()}
      onCreateWorktree={vi.fn()}
    />,
  );

  // Both local worktree and synthesized/member remote worktree must be present immediately
  expect(screen.getByText("main")).toBeInTheDocument();
  expect(screen.getByText("Build machine")).toBeInTheDocument();

  // Local worktree is active
  const localRow = screen.getByRole("button", { name: /main/ });
  expect(localRow).toHaveAttribute("aria-current", "true");
});

it("preserves stale/offline hostSummary for pairedDaemon project through grouping", () => {
  const pairedProject: RegisteredProject = {
    workspaceId: "daemon:paired-group",
    repoRoot: "/srv/paired-repo",
    gitRoot: "/srv/paired-repo",
    target: { kind: "pairedDaemon", hostId: "host-alpha" },
    remoteWorkspaceId: "daemon:paired-group",
  };

  const staleRow = {
    workspaceId: "daemon:paired-group",
    path: "/srv/paired-repo",
    branch: "main",
    head: "abc",
    bare: false,
    detached: false,
    locked: null,
    prunable: null,
    hostLabel: "Alpha Machine",
    hostSummary: "Offline (stale)",
    stale: true,
    offline: true,
    disabled: true,
    freshness: {
      stale: true,
      offline: true,
    },
  };

  remoteHostStore.setState(s => ({
    ...s,
    nativeStatus: "ready",
    machineFeaturesEnabled: true,
    hosts: {
      "host-alpha": {
        hostId: "host-alpha",
        machineId: "mach-a",
        generation: "1",
        name: "Alpha Machine",
        address: "",
        transport: "relay",
        authStatus: "paired",
        grantScope: "machine",
        online: true,
      },
    },
  }));

  render(
    <Sidebar
      projects={[pairedProject]}
      activeProjectId={pairedProject.workspaceId}
      worktrees={[]}
      inactiveProjectWorktrees={{ [pairedProject.workspaceId]: [staleRow as any] }}
      agents={[]}
      activePath=""
      onSelectWorktree={vi.fn()}
      onCreateWorktree={vi.fn()}
    />,
  );

  expect(screen.getAllByText(/Offline \(stale\)/).length).toBeGreaterThanOrEqual(1);
  expect(screen.queryByText(/Online \(relay\)/)).not.toBeInTheDocument();
});

it("lets the header of an all-stale project open and close while its rows still refuse selection", () => {
  const pairedProject: RegisteredProject = {
    workspaceId: "paired:offline-group",
    repoRoot: "/srv/offline-repo",
    gitRoot: "/srv/offline-repo",
    target: { kind: "pairedDaemon", hostId: "host-offline" },
    remoteWorkspaceId: "daemon:offline-group",
  };
  const staleRow = {
    path: "/srv/offline-repo", branch: "main", head: "abc",
    bare: false, detached: false, locked: null, prunable: null, hostLabel: "Offline Machine",
    hostSummary: "Offline (stale)", stale: true, offline: true, disabled: true,
    freshness: { stale: true, offline: true },
  };
  const onSelectWorktree = vi.fn();
  const { container } = render(
    <Sidebar
      projects={[pairedProject]}
      activeProjectId={undefined}
      worktrees={[]}
      inactiveProjectWorktrees={{ [pairedProject.workspaceId]: [staleRow as any] }}
      agents={[]}
      activePath=""
      onSelectWorktree={onSelectWorktree}
      onCreateWorktree={vi.fn()}
    />,
  );

  const toggle = container.querySelector('button[aria-label^="Collapse "], button[aria-label^="Expand "]')!;
  const header = toggle.nextElementSibling as HTMLButtonElement;
  const expandedBefore = toggle.getAttribute("aria-expanded");
  fireEvent.click(header);
  expect(toggle.getAttribute("aria-expanded")).not.toBe(expandedBefore);
  expect(toastMocks.info).not.toHaveBeenCalled();
  if (toggle.getAttribute("aria-expanded") !== "true") fireEvent.click(header);

  fireEvent.click(container.querySelector("button[data-shortcut-worktree-path]")!);
  expect(onSelectWorktree).not.toHaveBeenCalled();
  expect(toastMocks.info).toHaveBeenCalledTimes(1);
  expect(toastMocks.info.mock.calls[0][0]).toContain("reconnects");
});
