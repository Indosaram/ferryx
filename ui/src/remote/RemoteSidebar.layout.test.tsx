// Phone widths stack one section per machine; an offline machine must not take an equal share of
// the height from the machine the user can open.
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { RemoteSidebar } from "./RemoteSidebar";
import { sidebarModelFixture } from "./remoteSidebarTestUtils";
import type { RemoteSidebarSection } from "./useRemoteSidebarModel";
import { userFacingError } from "./userFacingError";

const ROWS = [{ workspaceId: "ws-ferryx", slug: "main", label: "main", projectLabel: "ferryx" }];

function section(machineId: string, state: RemoteSidebarSection["state"], withModel: boolean): RemoteSidebarSection {
  return {
    machineId,
    platform: "unknown",
    label: machineId,
    state,
    model: withModel ? sidebarModelFixture(ROWS) : null,
    signals: withModel ? {} : null,
    error: state === "offline" ? { code: "OFFLINE", message: "This computer is not reachable" } : null,
  };
}

function renderSections(sections: readonly RemoteSidebarSection[], density: "compact" | "touch" = "compact") {
  render(<RemoteSidebar sections={sections} density={density} pending={null} onSelect={() => undefined} view="worktrees" />);
  return Object.fromEntries(screen.getAllByTestId("remote-sidebar-section").map((el) => [el.dataset.machineId, el.className.split(/\s+/)]));
}

afterEach(cleanup);

describe("remote sidebar failure rows", () => {
  const failedSummary = {
    workingCount: 0, waitingCount: 0, doneCount: 0, runningCount: 0, hasWorking: false, hasWaiting: false,
    hasDone: false, hasUnread: false, failedCount: 1, hasFailed: true, outcome: "error" as const,
  };

  it.each([
    { density: "compact", expected: "failed" },
    { density: "touch", expected: "Failed" },
  ] as const)("renders the failure label once for a failed row ($density)", ({ density, expected }) => {
    const model = sidebarModelFixture(ROWS);
    const node = model.projects[0]?.worktrees[0];
    if (!node) throw new Error("expected worktree fixture");
    const section: RemoteSidebarSection = {
      machineId: "this-mac",
      platform: "unknown",
      label: "this-mac",
      state: "ok",
      model,
      signals: { activityByWorktreeKey: { [`${node.workspaceId}\u0000${node.path}`]: failedSummary } },
      error: null,
    };
    render(<RemoteSidebar sections={[section]} density={density} groupedTouch={density === "touch"} pending={null} onSelect={() => undefined} view="worktrees" />);

    const slot = screen.getByTestId("worktree-status-dot");
    expect(slot).toHaveTextContent(new RegExp(`^${expected}$`));
    expect(slot).toHaveClass("text-destructive");
    expect(screen.queryByTestId("worktree-outcome-mark")).toBeNull();
  });

  it("treats a legacy summary without failedCount as a plain completion", () => {
    const model = sidebarModelFixture(ROWS);
    const node = model.projects[0]?.worktrees[0];
    if (!node) throw new Error("expected worktree fixture");
    const legacy = { workingCount: 0, waitingCount: 0, doneCount: 1, runningCount: 0, hasWorking: false, hasWaiting: false, hasDone: true, hasUnread: false };
    const section: RemoteSidebarSection = {
      machineId: "this-mac",
      platform: "unknown",
      label: "this-mac",
      state: "ok",
      model,
      signals: { activityByWorktreeKey: { [`${node.workspaceId}\u0000${node.path}`]: legacy } },
      error: null,
    };
    render(<RemoteSidebar sections={[section]} density="touch" groupedTouch pending={null} onSelect={() => undefined} view="worktrees" />);

    const slot = screen.getByTestId("worktree-status-dot");
    expect(slot).toHaveTextContent(/^Done$/);
    expect(slot).toHaveAttribute("data-slot-state", "done");
  });
});

describe("remote sidebar section height", () => {
  it("lets the online machine fill the drawer while an offline machine with its last list sizes to content", () => {
    const classes = renderSections([section("offline-mac", "offline", true), section("online-mac", "ok", true)]);

    expect(classes["online-mac"]).toContain("flex-1");
    expect(classes["offline-mac"]).not.toContain("flex-1");
    expect(classes["offline-mac"]).toContain("flex-none");
  });

  it("keeps a still-loading machine to its status line", () => {
    const classes = renderSections([section("loading-mac", "loading", false), section("online-mac", "ok", true)]);

    expect(classes["loading-mac"]).not.toContain("flex-1");
    expect(classes["online-mac"]).toContain("flex-1");
  });
});

describe("remote sidebar section retry", () => {
  it.each([
    { density: "compact", state: "error" },
    { density: "compact", state: "offline" },
    { density: "touch", state: "error" },
    { density: "touch", state: "offline" },
  ] as const)("retries only the affected machine when a $density section is $state", ({ density, state }) => {
    // Given a failing section next to a healthy machine.
    const failing = {
      ...section("retry-machine", state, false),
      error: { code: state === "offline" ? "MACHINE_OFFLINE" : "UNAUTHORIZED", message: "raw relay diagnostics" },
    };
    const onRetrySection = vi.fn();
    render(<RemoteSidebar sections={[failing, section("healthy-machine", "ok", true)]} density={density}
      pending={null} onSelect={() => undefined} view="worktrees" onRetrySection={onRetrySection} />);
    // The copy follows the state: offline is a presence fact with fixed wording, an error is
    // worded from its code.
    const expected = state === "offline"
      ? "Can't reach this computer right now."
      : userFacingError(failing.error, { action: "load the worktrees" });
    expect(screen.getByRole("status").textContent).toBe(expected);

    // When Retry is activated.
    fireEvent.click(screen.getByRole("button", { name: "Retry" }));

    // Then only that machine's callback is invoked.
    expect(onRetrySection).toHaveBeenCalledExactlyOnceWith("retry-machine");
  });
});

describe("remote sidebar on a phone", () => {
  it("names each unreachable computer in the grouped list, whose project headings it never draws", () => {
    const offline = { ...section("Studio Mac", "offline", false), machineId: "studio" };
    render(<RemoteSidebar sections={[offline, section("Laptop", "ok", true)]} density="touch" groupedTouch
      pending={null} onSelect={() => undefined} view="worktrees" />);

    const failed = screen.getAllByTestId("remote-sidebar-section").find((el) => el.dataset.machineId === "studio");
    if (!failed) throw new Error("expected the offline section");
    expect(failed.querySelector('[data-testid="remote-sidebar-section-machine"]')).toHaveTextContent("Studio Mac");
    expect(failed.querySelector('[role="status"]')).toHaveTextContent("Can't reach this computer right now.");
  });
  it.each(["macos", "windows", "linux", "unknown"] as const)("shows the %s glyph in the grouped touch host subtitle alongside a PR", (platform) => {
    const machine = section("remote-host", "ok", true);
    const row = machine.model?.projects[0]?.worktrees[0];
    if (!row) throw new Error("expected worktree fixture");
    row.hostLabel = "remote-host";
    row.hostPlatform = platform;
    row.pullRequest = {
      laneKey: "lane-1",
      repo: "Indosaram/ferryx",
      prNumber: 42,
      state: "open",
      url: "",
      title: "Fix platform badge",
      headBranch: "main",
      observedAt: "2026-12-03T00:00:00Z",
    };
    render(<RemoteSidebar sections={[machine]} density="touch" groupedTouch pending={null} onSelect={() => undefined} view="worktrees" />);
    const button = screen.getByRole("button", { name: /main remote-host/ });
    expect(button).toHaveClass("min-h-[44px]");
    expect(button.querySelector("[data-platform]")).toHaveAttribute("data-platform", platform);
    expect(button).toHaveTextContent("#42 open");
  });

  it("does not select an out-of-date worktree in grouped touch mode", () => {
    const machine = section("this-mac", "ok", true);
    const model = machine.model;
    if (!model) throw new Error("expected sidebar fixture");
    const row = model.projects[0]?.worktrees[0];
    if (!row) throw new Error("expected worktree fixture");
    row.stale = true;
    const onSelect = vi.fn();
    render(<RemoteSidebar sections={[machine]} density="touch" groupedTouch pending={null} onSelect={onSelect} view="worktrees" />);

    fireEvent.click(screen.getByRole("button", { name: /main/ }));

    expect(onSelect).not.toHaveBeenCalled();
  });

  it("scrolls the whole page once, with one filter for every machine", () => {
    const classes = renderSections([section("offline-mac", "offline", true), section("online-mac", "ok", true)], "touch");
    expect(screen.getAllByRole("searchbox", { name: "Filter worktrees" })).toHaveLength(1);
    expect(screen.getAllByTestId("remote-sidebar-scroller")).toHaveLength(1);
    expect(classes["offline-mac"]).not.toContain("max-h-[40%]");
    for (const section of screen.getAllByTestId("remote-sidebar-section")) {
      expect(section.querySelector(".overflow-y-auto")).toBeNull();
    }
  });

  it("shows computer filter chips on multi-machine touch worktrees and filters sections", () => {
    render(
      <RemoteSidebar
        sections={[section("this-mac", "ok", true), section("maho-win", "ok", true)]}
        density="touch"
        pending={null}
        onSelect={() => undefined}
        view="worktrees"
      />,
    );
    const filter = screen.getByTestId("remote-worktrees-host-filter");
    expect(filter).toHaveTextContent("All · 2");
    expect(screen.getAllByTestId("remote-sidebar-section")).toHaveLength(2);

    fireEvent.click(screen.getByRole("tab", { name: "maho-win" }));
    const filtered = screen.getAllByTestId("remote-sidebar-section");
    expect(filtered).toHaveLength(1);
    expect(filtered[0].dataset.machineId).toBe("maho-win");

    fireEvent.click(screen.getByRole("tab", { name: "All · 2" }));
    expect(screen.getAllByTestId("remote-sidebar-section")).toHaveLength(2);
  });

  it("folds project groups and exposes clickable PR links in grouped touch mode", () => {
    const machine = section("this-mac", "ok", true);
    const row = machine.model?.projects[0]?.worktrees[0];
    if (!row) throw new Error("expected worktree fixture");
    row.pullRequest = {
      laneKey: "lane-1",
      repo: "Indosaram/ferryx",
      prNumber: 42,
      state: "open",
      url: "https://github.com/Indosaram/ferryx/pull/42",
      title: "Fix PR link",
      headBranch: "main",
      observedAt: "2026-12-03T00:00:00Z",
    };
    render(<RemoteSidebar sections={[machine]} density="touch" groupedTouch pending={null} onSelect={() => undefined} view="worktrees" />);

    const link = screen.getByRole("link", { name: "#42" });
    expect(link).toHaveAttribute("href", "https://github.com/Indosaram/ferryx/pull/42");

    const toggle = screen.getByTestId("remote-sidebar-group-toggle");
    expect(toggle).toHaveAttribute("aria-expanded", "true");
    fireEvent.click(toggle);
    expect(toggle).toHaveAttribute("aria-expanded", "false");
    expect(screen.queryByRole("button", { name: /main/ })).toBeNull();
  });

  it("renders selectable child sessions under a worktree and exposes one-tap new chat", () => {
    const model = sidebarModelFixture(ROWS);
    const machine: RemoteSidebarSection = {
      machineId: "sessions-mac",
      platform: "macos",
      label: "Indo MacBook Air",
      state: "ok",
      model,
      signals: {},
      sessions: [
        {
          machineId: "sessions-mac",
          workspaceId: "ws-ferryx",
          worktreeSlug: "main",
          worktreeLabel: "main",
          cwd: "/fixture/ws-ferryx/main",
          sessionId: "sess-claude-1",
          daemonEpoch: "epoch-1",
          title: "Refactor mobile UI",
          running: true,
          agentType: "claude",
          providerSessionId: null,
          activityState: "working",
        },
      ],
      error: null,
    };
    const onSelectSession = vi.fn();
    const onNewChat = vi.fn();
    render(
      <RemoteSidebar
        sections={[machine]}
        density="touch"
        groupedTouch
        pending={null}
        onSelect={() => undefined}
        onSelectSession={onSelectSession}
        onNewChat={onNewChat}
        view="worktrees"
      />,
    );

    const sessionBtn = screen.getByTestId("remote-sidebar-session-row");
    expect(sessionBtn).toHaveTextContent("Refactor mobile UI");
    expect(sessionBtn).toHaveTextContent("Working");
    fireEvent.click(sessionBtn);
    expect(onSelectSession).toHaveBeenCalledTimes(1);
    expect(onSelectSession.mock.calls[0]?.[0]?.session.sessionId).toBe("sess-claude-1");

    const newChatBtn = screen.getByTestId("remote-sidebar-worktree-new-chat");
    fireEvent.click(newChatBtn);
    expect(onNewChat).toHaveBeenCalledTimes(1);
    expect(onNewChat.mock.calls[0]?.[0]?.node.workspaceId).toBe("ws-ferryx");
  });
});
