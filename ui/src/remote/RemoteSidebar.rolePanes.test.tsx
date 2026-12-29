// The phone home pins the supervisor's pane on top and names the role panes the hub launched.
import { cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { RolePane } from "../lib/rolePanes";
import { pinnedSupervisor, RemoteSidebar } from "./RemoteSidebar";
import { sidebarModelFixture } from "./remoteSidebarTestUtils";
import type { RemoteSessionInventoryEntry } from "./remoteSessionInventory";
import type { RemoteSidebarSection } from "./useRemoteSidebarModel";
import type { RemoteWorktreeRowActions } from "./useRemoteWorktreeActions";

const ROWS = [{ workspaceId: "ws-ferryx", slug: "main", label: "main", projectLabel: "ferryx" }];

function session(machineId: string, sessionId: string, rolePane?: RolePane, running = true): RemoteSessionInventoryEntry {
  return {
    machineId, workspaceId: "ws-ferryx", worktreeSlug: "main", worktreeLabel: "main",
    cwd: "/fixture/ws-ferryx/main", sessionId, daemonEpoch: "epoch-1", title: null, running,
    agentType: "claude", providerSessionId: null, activityState: null,
    ...(rolePane ? { rolePane } : {}),
  };
}

function machine(machineId: string, sessions: RemoteSessionInventoryEntry[]): RemoteSidebarSection {
  return {
    machineId, platform: "unknown", label: machineId, state: "ok",
    model: sidebarModelFixture(ROWS), signals: {}, error: null, sessions,
  };
}

afterEach(() => cleanup());

describe("pinnedSupervisor", () => {
  it("pins the running supervisor of the hub's computer under its worktree", () => {
    const hub = machine("hub-mac", [session("hub-mac", "sup", { role: "supervisor" })]);
    const other = machine("other-pc", [session("other-pc", "sup-2", { role: "supervisor" })]);
    const pinned = pinnedSupervisor([other, hub], "hub-mac");
    expect(pinned?.session.sessionId).toBe("sup");
    expect(pinned?.machineId).toBe("hub-mac");
    expect(pinned?.node.worktreeSlug).toBe("main");
  });

  it("pins nothing for a stopped supervisor or while two computers are candidates", () => {
    expect(pinnedSupervisor([machine("hub-mac", [session("hub-mac", "sup", { role: "supervisor" }, false)])], "hub-mac")).toBeNull();
    const two = [
      machine("a", [session("a", "s-a", { role: "supervisor" })]),
      machine("b", [session("b", "s-b", { role: "supervisor" })]),
    ];
    expect(pinnedSupervisor(two, null)).toBeNull();
    expect(pinnedSupervisor(two, "b")?.session.sessionId).toBe("s-b");
  });
});

describe("phone home role panes", () => {
  it("shows the supervisor once, pinned on top, and offers the owner's Stop", () => {
    const onSelectSession = vi.fn();
    const onStopSupervisor = vi.fn();
    const hub = machine("hub-mac", [
      session("hub-mac", "sup", { role: "supervisor" }),
      session("hub-mac", "chan", { role: "channel", name: "slack:#ops" }),
    ]);
    render(<RemoteSidebar sections={[hub]} density="touch" groupedTouch pending={null} onSelect={() => undefined}
      onSelectSession={onSelectSession} view="worktrees" rolePanes={{ supervisorMachineId: "hub-mac", onStopSupervisor }} />);

    const pinned = screen.getByTestId("remote-sidebar-pinned-supervisor");
    expect(pinned).toHaveTextContent("Supervisor");
    const rows = screen.getAllByTestId("remote-sidebar-session-row");
    expect(rows.map((row) => row.dataset.sessionId)).toEqual(["chan"]);
    expect(rows[0]).toHaveTextContent("slack:#ops");

    fireEvent.click(screen.getByTestId("remote-sidebar-stop-supervisor"));
    expect(onStopSupervisor).toHaveBeenCalledOnce();
    fireEvent.click(pinned.querySelector("button")!);
    expect(onSelectSession).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({ session: expect.objectContaining({ sessionId: "sup" }) }));
  });

  it("names the computer of a role pane another computer runs and hides Stop without the owner action", () => {
    const hub = machine("hub-mac", []);
    const other = machine("other-pc", [session("other-pc", "job", { role: "job", name: "nightly digest" })]);
    render(<RemoteSidebar sections={[hub, other]} density="touch" groupedTouch pending={null} onSelect={() => undefined}
      onSelectSession={() => undefined} view="worktrees" rolePanes={{ supervisorMachineId: "hub-mac" }} />);
    expect(screen.getByTestId("remote-sidebar-session-row")).toHaveTextContent("nightly digest · other-pc");
    expect(screen.queryByTestId("remote-sidebar-stop-supervisor")).toBeNull();
  });

  it("keeps the worktree and project actions beside the pinned supervisor, and a worktree reset leaves the supervisor alone", () => {
    const onResetAgentState = vi.fn();
    const actions: RemoteWorktreeRowActions = {
      capabilitiesOf: () => ["agentStateResetV1", "machineWorkspaceV1"],
      onLaneAction: vi.fn(),
      onResetAgentState,
      onProjectMenuAction: vi.fn(),
    };
    const hub = machine("hub-mac", [
      session("hub-mac", "sup", { role: "supervisor" }),
      session("hub-mac", "chan", { role: "channel", name: "slack:#ops" }),
    ]);
    render(<RemoteSidebar sections={[hub]} density="touch" groupedTouch pending={null} onSelect={() => undefined}
      onSelectSession={() => undefined} view="worktrees" worktreeActions={actions}
      rolePanes={{ supervisorMachineId: "hub-mac", onStopSupervisor: vi.fn() }} />);

    expect(screen.getByTestId("remote-sidebar-pinned-supervisor")).toHaveTextContent("Supervisor");
    expect(screen.getByRole("button", { name: "Project actions for ferryx" })).toBeInTheDocument();

    const row = screen.getAllByTestId("remote-sidebar-row").find((candidate) => candidate.textContent?.includes("slack:#ops"))!;
    fireEvent.contextMenu(row);
    const sheet = screen.getByTestId("remote-worktree-actions-sheet");
    fireEvent.click(within(sheet).getByTestId("remote-worktree-action-reset-agent-state"));
    expect(onResetAgentState).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({ machineId: "hub-mac" }), ["chan"]);
  });
});
