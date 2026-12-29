// The phone home pins the supervisor's pane on top and names the role panes the hub launched.
import { cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { rememberRolePaneTitles, resetRolePaneTitlesForTest, type RolePane } from "../lib/rolePanes";
import { phoneRolePaneKey } from "./phoneRolePanes";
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

afterEach(() => {
  cleanup();
  resetRolePaneTitlesForTest();
});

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

  it("keeps the worktree and project actions beside the pinned supervisor, and a worktree reset leaves every role pane alone", () => {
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
      session("hub-mac", "plain"),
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
    expect(onResetAgentState).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({ machineId: "hub-mac" }), ["plain"]);
  });
});

describe("channel names on the phone", () => {
  it("names a channel row by the title the hub's session list gives it", () => {
    rememberRolePaneTitles([{ session: "ops", address: "slack:#ops", title: "#ops · Operations" }]);
    const hub = machine("hub-mac", [
      session("hub-mac", "sup", { role: "supervisor" }),
      session("hub-mac", "chan", { role: "channel", name: "slack:#ops" }),
    ]);
    render(<RemoteSidebar sections={[hub]} density="touch" groupedTouch pending={null} onSelect={() => undefined}
      onSelectSession={() => undefined} view="worktrees"
      rolePanes={{ supervisorMachineId: "hub-mac", onStopSupervisor: vi.fn() }} />);

    const rows = screen.getAllByTestId("remote-sidebar-row").map((row) => row.textContent ?? "");
    expect(rows.some((text) => text.includes("#ops · Operations"))).toBe(true);
    expect(rows.some((text) => text.includes("slack:#ops"))).toBe(false);
  });
});

describe("a stopped supervisor on the phone", () => {
  it("stays where its pinned row was, with why it stopped and the owner's Start", () => {
    const onStartSupervisor = vi.fn();
    const hub = machine("hub-mac", [session("hub-mac", "sup", { role: "supervisor" }, false)]);
    render(<RemoteSidebar sections={[hub]} density="touch" groupedTouch pending={null} onSelect={() => undefined}
      onSelectSession={() => undefined} view="worktrees"
      rolePanes={{ supervisorMachineId: "hub-mac", stoppedSupervisor: { reason: "Stopped" }, onStartSupervisor }} />);

    expect(screen.queryByTestId("remote-sidebar-pinned-supervisor")).toBeNull();
    const row = screen.getByTestId("remote-sidebar-stopped-supervisor");
    expect(row).toHaveTextContent("Supervisor");
    expect(row).toHaveTextContent("Stopped");
    fireEvent.click(within(row).getByTestId("remote-sidebar-start-supervisor"));
    expect(onStartSupervisor).toHaveBeenCalledOnce();
  });

  it("opens to the whole start error and the next try of a failing supervisor", () => {
    const failing = { reason: "Failed to start, will retry: maho exited", detail: "maho exited with status 1: the model is not available", retryAt: "2026-12-29T10:05:00Z" };
    render(<RemoteSidebar sections={[machine("hub-mac", [])]} density="touch" groupedTouch pending={null} onSelect={() => undefined}
      onSelectSession={() => undefined} view="worktrees" rolePanes={{ supervisorMachineId: "hub-mac", stoppedSupervisor: failing }} />);
    expect(screen.queryByTestId("remote-sidebar-stopped-supervisor-detail")).toBeNull();
    fireEvent.click(screen.getByTestId("remote-sidebar-stopped-supervisor-toggle"));
    const detail = screen.getByTestId("remote-sidebar-stopped-supervisor-detail");
    expect(detail).toHaveTextContent("the model is not available");
    expect(detail).toHaveTextContent("Next try at");
  });

  it("offers no Start without the owner's action, and shows nothing once its pane runs again", () => {
    const stopped = machine("hub-mac", []);
    const { rerender } = render(<RemoteSidebar sections={[stopped]} density="touch" groupedTouch pending={null} onSelect={() => undefined}
      onSelectSession={() => undefined} view="worktrees" rolePanes={{ supervisorMachineId: "hub-mac", stoppedSupervisor: { reason: "Stopped" } }} />);
    expect(screen.getByTestId("remote-sidebar-stopped-supervisor")).toBeInTheDocument();
    expect(screen.queryByTestId("remote-sidebar-start-supervisor")).toBeNull();

    // The read lags the inventory: a running pane wins over a stale stopped answer.
    rerender(<RemoteSidebar sections={[machine("hub-mac", [session("hub-mac", "sup", { role: "supervisor" })])]} density="touch" groupedTouch
      pending={null} onSelect={() => undefined} onSelectSession={() => undefined} view="worktrees"
      rolePanes={{ supervisorMachineId: "hub-mac", stoppedSupervisor: { reason: "Stopped" } }} />);
    expect(screen.queryByTestId("remote-sidebar-stopped-supervisor")).toBeNull();
    expect(screen.getByTestId("remote-sidebar-pinned-supervisor")).toBeInTheDocument();
  });
});

describe("hiding a role pane on the phone", () => {
  const chanKey = phoneRolePaneKey("hub-mac", { role: "channel", name: "slack:#ops" });

  it("hides from the row's sheet, like closing its desktop tab, and never stops it", () => {
    const onHide = vi.fn();
    const onStopSupervisor = vi.fn();
    const hub = machine("hub-mac", [session("hub-mac", "chan", { role: "channel", name: "slack:#ops" })]);
    render(<RemoteSidebar sections={[hub]} density="touch" groupedTouch pending={null} onSelect={() => undefined}
      onSelectSession={() => undefined} view="worktrees" rolePanes={{ supervisorMachineId: "hub-mac", onHide, onStopSupervisor }} />);

    fireEvent.contextMenu(screen.getAllByTestId("remote-sidebar-row")[0]!);
    const sheet = screen.getByTestId("remote-worktree-actions-sheet");
    fireEvent.click(within(sheet).getByTestId("remote-role-pane-hide"));
    expect(onHide).toHaveBeenCalledExactlyOnceWith(chanKey);
    expect(onStopSupervisor).not.toHaveBeenCalled();
  });

  it("drops a hidden pane from the list and shows it again from the Hidden row", () => {
    const onShow = vi.fn();
    const hub = machine("hub-mac", [
      session("hub-mac", "chan", { role: "channel", name: "slack:#ops" }),
      session("hub-mac", "plain"),
    ]);
    render(<RemoteSidebar sections={[hub]} density="touch" groupedTouch pending={null} onSelect={() => undefined}
      onSelectSession={() => undefined} view="worktrees"
      rolePanes={{ supervisorMachineId: "hub-mac", hidden: new Set([chanKey]), onShow }} />);

    expect(screen.queryByText("slack:#ops")).toBeNull();
    const hidden = screen.getByTestId("remote-sidebar-hidden-role-panes");
    fireEvent.click(within(hidden).getByRole("button", { expanded: false }));
    expect(hidden).toHaveTextContent("slack:#ops");
    fireEvent.click(within(hidden).getByTestId("remote-role-pane-show"));
    expect(onShow).toHaveBeenCalledExactlyOnceWith(chanKey);
  });

  it("keeps a hidden stopped supervisor reachable from the Hidden row", () => {
    const supKey = phoneRolePaneKey("hub-mac", { role: "supervisor" });
    render(<RemoteSidebar sections={[machine("hub-mac", [])]} density="touch" groupedTouch pending={null} onSelect={() => undefined}
      onSelectSession={() => undefined} view="worktrees"
      rolePanes={{ supervisorMachineId: "hub-mac", stoppedSupervisor: { reason: "Stopped" }, hidden: new Set([supKey]), onShow: vi.fn() }} />);
    expect(screen.queryByTestId("remote-sidebar-stopped-supervisor")).toBeNull();
    expect(screen.getByTestId("remote-sidebar-hidden-role-panes")).toHaveTextContent("1 pane");
  });
});

describe("role panes in the wide phone sidebar", () => {
  it("offers the owner's Stop on the supervisor's row, which has no pinned row here", () => {
    const onStopSupervisor = vi.fn();
    const hub = machine("hub-mac", [session("hub-mac", "sup", { role: "supervisor" }), session("hub-mac", "chan", { role: "channel", name: "slack:#ops" })]);
    render(<RemoteSidebar sections={[hub]} density="touch" pending={null} onSelect={() => undefined}
      onSelectSession={() => undefined} view="worktrees" rolePanes={{ supervisorMachineId: "hub-mac", onStopSupervisor }} />);
    const stops = screen.getAllByTestId("remote-sidebar-stop-supervisor");
    expect(stops).toHaveLength(1);
    // A full 44 px touch target.
    expect(stops[0]!.className).toMatch(/min-h-11/);
    expect(stops[0]!.className).toMatch(/min-w-11/);
    fireEvent.click(stops[0]!);
    expect(onStopSupervisor).toHaveBeenCalledOnce();
  });

  it("lists each running role pane under its worktree with the home rows' names", () => {
    const onSelectSession = vi.fn();
    const hub = machine("hub-mac", [
      session("hub-mac", "chan", { role: "channel", name: "slack:#ops" }),
      session("hub-mac", "done-job", { role: "job", name: "old" }, false),
    ]);
    const other = machine("other-pc", [session("other-pc", "job", { role: "job", name: "nightly digest" })]);
    render(<RemoteSidebar sections={[hub, other]} density="compact" pending={null} onSelect={() => undefined}
      onSelectSession={onSelectSession} view="worktrees" rolePanes={{ supervisorMachineId: "hub-mac" }} />);

    const rows = screen.getAllByTestId("remote-sidebar-role-pane-row");
    expect(rows.map((row) => row.textContent)).toEqual([
      expect.stringContaining("slack:#ops"),
      expect.stringContaining("nightly digest · other-pc"),
    ]);
    fireEvent.click(rows[0]!);
    expect(onSelectSession).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({ machineId: "hub-mac", session: expect.objectContaining({ sessionId: "chan" }) }));
  });
});
