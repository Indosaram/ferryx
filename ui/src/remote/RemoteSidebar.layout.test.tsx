// Phone widths stack one section per machine; an offline machine must not take an equal share of
// the height from the machine the user can open.
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { useState } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { BotSwitcher } from "../components/supervisorBots/BotSwitcher";
import type { SidebarViewId } from "../components/sidebar/SidebarViewTabs";
import { resetSelectedBotForTest, selectBot } from "../lib/supervisorBots";
import { createSupervisorFrameBus } from "./home/machineSupervisorSources";
import type { SupervisorMachineView } from "./home/phoneHomeModel";
import type { SupervisorFetch } from "./remoteSupervisor";
import { usePhoneBots } from "./supervisorPanel/phoneBots";
import { assignSessionsToWorktrees, listedWorktreeSessions, RemoteSidebar } from "./RemoteSidebar";
import { sidebarModelFixture } from "./remoteSidebarTestUtils";
import type { RemoteSessionInventoryEntry } from "./remoteSessionInventory";
import type { RemoteSidebarSection } from "./useRemoteSidebarModel";
import { BOUNDED_READ_GRACE_MS } from "./useBoundedRead";
import { userFacingError } from "../lib/userFacingError";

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

afterEach(() => {
  cleanup();
  // Folds persist per machine id in session storage; never let one test's fold reach the next.
  sessionStorage.clear();
});

describe("supervisor view with a computer off (desktop width)", () => {
  type Phone = ReturnType<typeof usePhoneBots>;
  const bots = [
    { supervisorId: "default", name: "default", holder: null, hostedBy: [], hostedHere: false },
    { supervisorId: "work", name: "work", holder: { machineId: "box", label: "box" }, hostedBy: ["box"], hostedHere: true },
  ];
  const machine = (machineId: string, on: boolean): SupervisorMachineView =>
    ({ machineId, label: machineId, state: on ? "ok" : "offline", snapshot: null, error: null });
  const boxFetch: SupervisorFetch = async () => ({ status: 200, body: JSON.stringify({ machineId: "box", hostedBot: "work", bots }) });
  const bus = createSupervisorFrameBus();
  let phone: Phone;

  function Screen({ macOn, boxOn }: { readonly macOn: boolean; readonly boxOn: boolean }) {
    const [view, setView] = useState<SidebarViewId>("supervisor");
    phone = usePhoneBots({
      enabled: true,
      machines: [machine("mac", macOn), machine("box", boxOn)],
      holderId: boxOn ? "box" : null,
      fetchFor: (id) => (id === "box" && boxOn ? boxFetch : null),
      bus,
    });
    const content = (
      <>
        {phone.view && phone.bot && phone.directory ? (
          <BotSwitcher view={phone.view} shownId={phone.bot.id} directory={phone.directory} onChanged={phone.reload} here={phone.here} />
        ) : null}
        <input aria-label="Message" />
      </>
    );
    return (
      <RemoteSidebar
        sections={[section("mac", macOn ? "ok" : "offline", macOn), section("box", boxOn ? "ok" : "offline", boxOn)]}
        density="compact" pending={null} onSelect={() => undefined} onRetrySection={() => undefined}
        view={view} onViewChange={setView} supervisor={{ content }}
      />
    );
  }

  afterEach(resetSelectedBotForTest);

  it("keeps the tab, the bots and an open chat while the first computer is off and when it returns", async () => {
    act(() => selectBot("work"));
    const { rerender } = render(<Screen macOn={false} boxOn />);
    expect(screen.getByRole("tab", { name: /Supervisor/ })).toHaveAttribute("aria-selected", "true");
    expect(await screen.findByTestId("supervisor-bot-switcher")).toHaveTextContent("work");
    await waitFor(() => expect(phone.servingId).toBe("box"));

    const chat = screen.getByRole("textbox", { name: "Message" });
    fireEvent.change(chat, { target: { value: "half a sentence" } });
    rerender(<Screen macOn boxOn />);
    expect(screen.getByRole("textbox", { name: "Message" })).toBe(chat);
    expect(chat).toHaveValue("half a sentence");
    expect(phone.servingId).toBe("box");

    rerender(<Screen macOn={false} boxOn />);
    fireEvent.click(screen.getByRole("tab", { name: /Worktrees/ }));
    expect(screen.getByText("Can't reach this computer right now.")).toBeVisible();
    expect(screen.getByRole("button", { name: "Retry" })).toBeVisible();
    expect(screen.getAllByTestId("remote-sidebar-section")).toHaveLength(2);
  });

  it("says the computer cannot be reached when all are off", () => {
    render(<Screen macOn={false} boxOn={false} />);
    expect(screen.queryByRole("tab")).toBeNull();
    expect(screen.getByText("Can't reach this computer right now.")).toBeVisible();
  });
});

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
  it("folds every unreachable computer into one Offline row that expands to a Retry per machine", () => {
    const offline = (machineId: string, label: string, code: string): RemoteSidebarSection => ({
      ...section(label, "offline", false), machineId, error: { code, message: "raw relay diagnostics" },
    });
    const failed: RemoteSidebarSection = { ...section("Build box", "error", false), machineId: "build", error: { code: "UNAUTHORIZED", message: "raw" } };
    const onRetrySection = vi.fn();
    render(<RemoteSidebar sections={[offline("studio", "Studio Mac", "OFFLINE"), section("Laptop", "ok", true), offline("gone", "Old VM", "HOST_UNKNOWN"), failed]}
      density="touch" groupedTouch pending={null} onSelect={() => undefined} onRetrySection={onRetrySection} view="worktrees" />);

    const group = screen.getByTestId("remote-sidebar-offline-group");
    expect(group).toHaveTextContent("Offline · 3 computers");
    expect(group).toHaveAttribute("aria-expanded", "false");
    expect(screen.queryByRole("button", { name: "Retry" })).toBeNull();
    expect(screen.getAllByTestId("remote-sidebar-section").map((el) => el.dataset.machineId)).toEqual(["Laptop"]);

    fireEvent.click(group);
    expect(group).toHaveAttribute("aria-expanded", "true");
    const rows = screen.getAllByTestId("remote-sidebar-section").filter((el) => el.dataset.machineId !== "Laptop");
    expect(rows.map((el) => el.dataset.machineId)).toEqual(["studio", "gone", "build"]);
    expect(rows.map((el) => el.querySelector('[role="status"]')?.textContent)).toEqual([
      "Offline",
      "No longer on this account",
      userFacingError(failed.error, { action: "load the worktrees" }),
    ]);
    expect(screen.getAllByRole("button", { name: "Retry" })).toHaveLength(3);
    fireEvent.click(within(rows[1]!).getByRole("button", { name: "Retry" }));
    expect(onRetrySection).toHaveBeenCalledExactlyOnceWith("gone");
  });

  it("draws nothing for a reachable computer without projects, and one empty state when none has any", () => {
    const bare = (machineId: string): RemoteSidebarSection => ({ ...section(machineId, "ok", false), model: sidebarModelFixture([]), signals: {} });
    const { unmount } = render(<RemoteSidebar sections={[bare("empty-mac"), section("Laptop", "ok", true)]} density="touch" groupedTouch
      pending={null} onSelect={() => undefined} view="worktrees" />);
    expect(screen.queryByText("No projects registered yet.")).toBeNull();
    expect(screen.queryByTestId("remote-sidebar-empty")).toBeNull();
    expect(screen.getAllByTestId("remote-sidebar-section").map((el) => el.dataset.machineId)).toEqual(["Laptop"]);
    unmount();

    render(<RemoteSidebar sections={[bare("empty-mac")]} density="touch" groupedTouch pending={null} onSelect={() => undefined} view="worktrees" />);
    expect(screen.getByTestId("remote-sidebar-empty")).toHaveTextContent("No projects yet");
    expect(screen.queryByText("No projects registered yet.")).toBeNull();
  });

  it("shows one spinner for every loading computer, and one Retry for all once they stall", () => {
    vi.useFakeTimers();
    try {
      const onRetrySection = vi.fn();
      const props = { density: "touch", groupedTouch: true, pending: null, onSelect: () => undefined, onRetrySection, view: "worktrees" } as const;
      const { rerender } = render(<RemoteSidebar {...props} sections={["a", "b", "c"].map((id) => section(id, "loading", false))} />);
      expect(screen.getAllByRole("status", { name: "Loading worktrees" })).toHaveLength(1);
      expect(screen.queryByText(/Loading worktrees/)).toBeNull();

      act(() => { vi.advanceTimersByTime(BOUNDED_READ_GRACE_MS); });
      fireEvent.click(screen.getByRole("button", { name: "Retry" }));
      expect(onRetrySection.mock.calls).toEqual([["a"], ["b"], ["c"]]);
      expect(screen.queryByRole("button", { name: "Retry" })).toBeNull();

      rerender(<RemoteSidebar {...props} sections={[section("a", "ok", true), section("b", "loading", false)]} />);
      expect(screen.getAllByTestId("remote-sidebar-section").map((el) => el.dataset.machineId)).toEqual(["a"]);
      expect(screen.getAllByRole("status", { name: "Loading worktrees" })).toHaveLength(1);

      rerender(<RemoteSidebar {...props} sections={[section("a", "ok", true), section("b", "ok", true)]} />);
      expect(screen.queryByRole("status", { name: "Loading worktrees" })).toBeNull();
    } finally {
      vi.useRealTimers();
    }
  });

  it("names a hash-labeled project by its checkout folder and splits a desktop host suffix off its heading", () => {
    const model = sidebarModelFixture([
      { workspaceId: "ws-hash", slug: null, projectLabel: "project-e239249ef3784055a0d362aef583" },
      { workspaceId: "ws-pt", slug: "main", projectLabel: "piratetalk (omarchy)" },
      { workspaceId: "ws-toss", slug: "main", projectLabel: "apps-in-toss (https://relay.ferryx.dev/host/4fa4c0de)" },
      { workspaceId: "ws-long", slug: "main", projectLabel: "noveling (an-unusually-long-host-name-here)" },
    ]);
    model.projects[0]!.worktrees[0]!.path = "/srv/code/ferryx-site";
    render(<RemoteSidebar sections={[{ ...section("omarchy", "ok", true), model }]} density="touch" groupedTouch
      pending={null} onSelect={() => undefined} view="worktrees" />);
    const headings = screen.getAllByTestId("remote-sidebar-group-toggle")
      .map((el) => [...el.querySelectorAll(":scope > span > span")].map((span) => span.textContent));
    expect(headings).toEqual([["ferryx-site"], ["piratetalk", "omarchy"], ["apps-in-toss"], ["noveling"]]);
    expect(document.body).not.toHaveTextContent("project-e239249ef");
    expect(document.body).not.toHaveTextContent("relay.ferryx.dev");
    expect(screen.getByText("omarchy", { selector: "span" })).toHaveClass("text-xs", "text-chat-foreground-tertiary");
  });

  it("filters project headings by their full desktop label", () => {
    const model = sidebarModelFixture([
      { workspaceId: "ws-pt", slug: "main", projectLabel: "piratetalk (omarchy)" },
      { workspaceId: "ws-toss", slug: "main", projectLabel: "apps-in-toss (https://relay.ferryx.dev/host/4fa4c0de)" },
    ]);
    render(<RemoteSidebar sections={[{ ...section("omarchy", "ok", true), model }]} density="touch" groupedTouch
      externalFilter={{ query: "relay.ferryx", selectedMachineId: "all" }}
      pending={null} onSelect={() => undefined} view="worktrees" />);
    expect(screen.getAllByTestId("remote-sidebar-group-toggle").map((el) => el.textContent)).toEqual(["apps-in-toss"]);
  });

  it("never says no agent runs on a row that shows a live status", () => {
    const working = {
      workingCount: 1, waitingCount: 0, doneCount: 0, runningCount: 1, hasWorking: true, hasWaiting: false,
      hasDone: false, hasUnread: false, failedCount: 0, hasFailed: false,
    };
    const session = (sessionId: string): RemoteSessionInventoryEntry => ({
      machineId: "this-mac", workspaceId: "ws-ferryx", worktreeSlug: "main", worktreeLabel: "main",
      cwd: "/fixture/ws-ferryx/main", sessionId, daemonEpoch: "epoch-1", title: null, running: true,
      agentType: null, providerSessionId: null, activityState: null,
    });
    const statusRow = (sessions: RemoteSessionInventoryEntry[]) => {
      const model = sidebarModelFixture(ROWS);
      const node = model.projects[0]!.worktrees[0]!;
      const machine: RemoteSidebarSection = {
        ...section("this-mac", "ok", true), model, sessions,
        signals: { activityByWorktreeKey: { [`${node.workspaceId}\u0000${node.path}`]: working } },
      };
      render(<RemoteSidebar sections={[machine]} density="touch" groupedTouch pending={null} onSelect={() => undefined}
        onSelectSession={() => undefined} view="worktrees" />);
      const row = screen.getByTestId("remote-sidebar-row");
      expect(within(row).getByTestId("worktree-status-dot")).toHaveTextContent("Working");
      expect(row).not.toHaveTextContent("No agent running");
      return row;
    };

    expect(statusRow([]).textContent).toBe("mainWorking");
    cleanup();
    expect(statusRow([session("sess-shell-1"), session("sess-shell-2")])).toHaveTextContent("main2 terminalsWorking");
  });
  it("shows an unlinked PR on the worktree row's second line", () => {
    const machine = section("remote-host", "ok", true);
    const row = machine.model?.projects[0]?.worktrees[0];
    if (!row) throw new Error("expected worktree fixture");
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
    const button = screen.getByRole("button", { name: /main/ });
    expect(button).toHaveClass("min-h-12");
    expect(button).toHaveTextContent("#42 open");
    expect(button).not.toHaveTextContent("No agent running");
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
        {
          machineId: "sessions-mac",
          workspaceId: "ws-ferryx",
          worktreeSlug: "main",
          worktreeLabel: "main",
          cwd: "/fixture/ws-ferryx/main",
          sessionId: "sess-codex-1",
          daemonEpoch: "epoch-1",
          title: "Write release notes",
          running: true,
          agentType: "codex",
          providerSessionId: null,
          activityState: null,
          activityObservedAt: Date.now() - 5 * 60_000,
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

    const [sessionBtn, idleBtn] = screen.getAllByTestId("remote-sidebar-session-row");
    expect(sessionBtn).toHaveTextContent("Refactor mobile UI");
    expect(sessionBtn).toHaveTextContent("Working");
    expect(idleBtn).toHaveTextContent("Write release notes");
    expect(idleBtn).toHaveTextContent(/5m$/);
    expect(screen.getByTestId("remote-sidebar-row")).toContainElement(idleBtn!);
    fireEvent.click(sessionBtn!);
    expect(onSelectSession).toHaveBeenCalledTimes(1);
    expect(onSelectSession.mock.calls[0]?.[0]?.session.sessionId).toBe("sess-claude-1");

    const newChatBtn = screen.getByRole("button", { name: "New chat in ferryx" });
    fireEvent.click(newChatBtn);
    expect(onNewChat).toHaveBeenCalledTimes(1);
    expect(onNewChat.mock.calls[0]?.[0]?.node.workspaceId).toBe("ws-ferryx");
  });
  it("opens a plain shell from the footer row and keeps onSelect when branch-only", () => {
    const model = sidebarModelFixture(ROWS);
    const session = (sessionId: string, agentType: string | null): RemoteSessionInventoryEntry => ({
      machineId: "sessions-mac", workspaceId: "ws-ferryx", worktreeSlug: "main", worktreeLabel: "main",
      cwd: "/fixture/ws-ferryx/main", sessionId, daemonEpoch: "epoch-1", title: null, running: true,
      agentType, providerSessionId: null, activityState: null,
    });
    const machine: RemoteSidebarSection = {
      ...section("sessions-mac", "ok", true), model,
      sessions: [session("sess-agent", "claude"), session("sess-shell-1", null), session("sess-shell-2", null)],
    };
    const onSelect = vi.fn();
    const onSelectSession = vi.fn();
    const onNewChat = vi.fn();
    render(<RemoteSidebar sections={[machine]} density="touch" groupedTouch pending={null} onSelect={onSelect}
      onSelectSession={onSelectSession} onNewChat={onNewChat} view="worktrees" />);

    expect(screen.getAllByTestId("remote-sidebar-session-row")).toHaveLength(1);
    const footer = screen.getByTestId("remote-sidebar-worktree-footer");
    expect(footer).toHaveTextContent("main · 2 terminals");
    expect(screen.getByTestId("remote-sidebar-row")).toContainElement(footer);
    fireEvent.click(footer);
    expect(onSelect).not.toHaveBeenCalled();
    expect(onSelectSession).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({
      node: model.projects[0]!.worktrees[0],
      session: expect.objectContaining({ sessionId: "sess-shell-1", agentType: null }),
    }));

    // The project heading's pencil already starts chats in this worktree, so its row adds none.
    expect(screen.queryByTestId("remote-sidebar-worktree-new-chat")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "New chat in ferryx" }));
    expect(onNewChat).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({ node: model.projects[0]!.worktrees[0] }));

    cleanup();
    const branchOnlyMachine: RemoteSidebarSection = {
      ...section("sessions-mac", "ok", true), model,
      sessions: [session("sess-agent", "claude")],
    };
    const onBranchSelect = vi.fn();
    const onBranchSession = vi.fn();
    render(<RemoteSidebar sections={[branchOnlyMachine]} density="touch" groupedTouch pending={null} onSelect={onBranchSelect}
      onSelectSession={onBranchSession} view="worktrees" />);
    const branchFooter = screen.getByTestId("remote-sidebar-worktree-footer");
    fireEvent.click(branchFooter);
    expect(onBranchSession).not.toHaveBeenCalled();
    expect(onBranchSelect).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({ node: model.projects[0]!.worktrees[0] }));
  });

  it("never repeats machine name on agent rows and drops redundant worktree second lines", () => {
    const model = sidebarModelFixture([
      { workspaceId: "ws-indo", slug: null, label: "indo", projectLabel: "indo" },
      { workspaceId: "ws-app", slug: "feat", label: "feat", projectLabel: "app" },
      { workspaceId: "ws-app", slug: "fix", label: "fix", projectLabel: "app" },
    ]);
    const [indoNode, featNode, fixNode] = [
      model.projects[0]!.worktrees[0]!,
      model.projects[1]!.worktrees[0]!,
      model.projects[1]!.worktrees[1]!,
    ];
    indoNode.path = "/Users/indo";
    featNode.path = "/Users/indo/app/feat";
    fixNode.path = "/Users/indo/app/fix";

    const session = (sessionId: string, workspaceId: string, worktreeSlug: string | null, cwd: string, threadTitle?: string): RemoteSessionInventoryEntry => ({
      machineId: "air", workspaceId, worktreeSlug, worktreeLabel: worktreeSlug, cwd,
      sessionId, daemonEpoch: "e1", title: null, ...(threadTitle ? { threadTitle } : {}), running: true, agentType: "maho",
      providerSessionId: null, activityState: null,
    });

    const air: RemoteSidebarSection = {
      ...section("Indo MacBook Air", "ok", true),
      machineId: "air",
      model,
      sessions: [
        session("s-indo", "ws-indo", null, "/Users/indo", "Investigate model list"),
        session("s-feat", "ws-app", "feat", "/Users/indo/app/feat", "Add tests"),
        session("s-fix", "ws-app", "fix", "/Users/indo/app/fix", "fix"),
      ],
    };
    const loadingOther: RemoteSidebarSection = {
      ...section("Studio Mac", "loading", false),
      machineId: "studio",
      model: null,
    };

    render(
      <RemoteSidebar
        sections={[air, loadingOther]}
        density="touch"
        groupedTouch
        pending={null}
        onSelect={() => undefined}
        onSelectSession={() => undefined}
        view="worktrees"
      />,
    );

    // One listed computer needs no heading.
    expect(screen.queryAllByRole("heading", { level: 2 })).toHaveLength(0);
    const rows = screen.getAllByTestId("remote-sidebar-session-row");
    expect(rows).toHaveLength(3);
    for (const row of rows) {
      expect(row.textContent).not.toContain("Indo MacBook Air");
    }
    // Row 0: worktree label "indo" equals project heading "indo", so redundant second line is dropped.
    expect(rows[0]!.textContent).toBe("Investigate model list");
    // Row 1: worktree label "feat" differs from project "app" and title "Add tests", so it is kept.
    expect(rows[1]!.textContent).toContain("Add tests");
    expect(rows[1]!.textContent).toContain("feat");
    // Row 2: worktree label "fix" equals fallback title "fix", so redundant second line is dropped.
    expect(rows[2]!.textContent).toBe("fix");
  });

  it("starts new chats in the healthy worktree when the project's root is out of date", () => {
    const model = sidebarModelFixture([
      { workspaceId: "ws-ferryx", slug: null, label: "ferryx", projectLabel: "ferryx" },
      { workspaceId: "ws-ferryx", slug: "feat", label: "feat", projectLabel: "ferryx" },
      { workspaceId: "ws-ferryx", slug: "fix", label: "fix", projectLabel: "ferryx" },
    ]);
    const [root, feat, fix] = model.projects[0]!.worktrees;
    root!.stale = true;
    const onNewChat = vi.fn();
    render(<RemoteSidebar sections={[{ ...section("this-mac", "ok", true), model }]} density="touch" groupedTouch
      pending={null} onSelect={() => undefined} onNewChat={onNewChat} view="worktrees" />);

    const rowPencils = screen.getAllByTestId("remote-sidebar-worktree-new-chat");
    // feat is the project pencil's target, so only fix carries its own row pencil.
    expect(rowPencils.map((el) => el.getAttribute("aria-label"))).toEqual(["New chat in fix"]);
    fireEvent.click(screen.getByRole("button", { name: "New chat in ferryx" }));
    fireEvent.click(rowPencils[0]!);
    expect(onNewChat.mock.calls.map(([target]) => target.node)).toEqual([feat, fix]);
  });

  it("lists a failed computer whose cached list has no projects under Offline with its error and Retry", () => {
    const failed: RemoteSidebarSection = {
      ...section("Build box", "error", false), machineId: "build",
      model: sidebarModelFixture([]), signals: {}, error: { code: "UNAUTHORIZED", message: "raw" },
    };
    const onRetrySection = vi.fn();
    render(<RemoteSidebar sections={[failed, section("Laptop", "ok", true)]} density="touch" groupedTouch
      pending={null} onSelect={() => undefined} onRetrySection={onRetrySection} view="worktrees" />);

    fireEvent.click(screen.getByTestId("remote-sidebar-offline-group"));
    const row = screen.getAllByTestId("remote-sidebar-section").find((el) => el.dataset.machineId === "build");
    if (!row) throw new Error("expected the failed computer under Offline");
    expect(within(row).getByRole("status").textContent).toBe(userFacingError(failed.error, { action: "load the worktrees" }));
    fireEvent.click(within(row).getByRole("button", { name: "Retry" }));
    expect(onRetrySection).toHaveBeenCalledExactlyOnceWith("build");
  });
});

describe("phone home session ownership", () => {
  const entry = (sessionId: string, fields: Partial<RemoteSessionInventoryEntry>): RemoteSessionInventoryEntry => ({
    machineId: "home-mac", workspaceId: "ws-app", worktreeSlug: null, worktreeLabel: null, sessionId,
    daemonEpoch: "epoch-1", title: null, running: true, agentType: null, providerSessionId: null, activityState: null,
    ...fields,
  });
  const homeAndApp = () => {
    const model = sidebarModelFixture([
      { workspaceId: "ws-home", slug: null, label: "indo", projectLabel: "indo" },
      { workspaceId: "ws-app", slug: null, label: "app", projectLabel: "app" },
      { workspaceId: "ws-app", slug: "feat", label: "feat", projectLabel: "app" },
    ]);
    const [home] = model.projects[0]!.worktrees;
    const [app, feat] = model.projects[1]!.worktrees;
    home!.path = "/home/u";
    app!.path = "/home/u/code/app";
    feat!.path = "/home/u/code/app/.ferryx-worktrees/ws-app/feat";
    return { model, home: home!, app: app!, feat: feat! };
  };

  it("gives a session to the deepest worktree holding its cwd, never also to a project at the home folder", () => {
    const { model, home, app, feat } = homeAndApp();
    const owned = assignSessionsToWorktrees([
      entry("in-app", { cwd: "/home/u/code/app/src" }),
      entry("in-home", { workspaceId: "ws-home", cwd: "/home/u/notes" }),
      entry("in-feat", { worktreeSlug: "feat", cwd: "/home/u/code/app/.ferryx-worktrees/ws-app/feat/ui" }),
      // A host reports a pane's cwd relative to its worktree: only the workspace places it.
      entry("relative", { cwd: "." }),
      entry("exited", { cwd: "/home/u/code/app", running: false }),
    ], model.projects.flatMap((project) => project.worktrees));
    expect(owned.get(app.key)?.map((e) => e.sessionId)).toEqual(["in-app", "relative"]);
    expect(owned.get(home.key)?.map((e) => e.sessionId)).toEqual(["in-home"]);
    expect(owned.get(feat.key)?.map((e) => e.sessionId)).toEqual(["in-feat"]);
  });

  it("lists for the open worktree the sessions its home row counts, whichever workspace reported them", () => {
    const { model, home } = homeAndApp();
    const machine: RemoteSidebarSection = {
      ...section("home-mac", "ok", true), model,
      sessions: [entry("other-ws", { workspaceId: "ws-gone", cwd: "/home/u/notes" }), entry("in-app", { cwd: "/home/u/code/app" })],
    };
    const listed = listedWorktreeSessions(machine, { workspaceId: "ws-home", worktreeSlug: null });
    expect(listed?.targetOf(listed.sessions[0]!).node).toBe(home);
    expect(listed?.sessions.map((e) => e.sessionId)).toEqual(["other-ws"]);
    expect([...(listed?.elsewhere ?? [])]).toEqual(["in-app"]);
    expect(listedWorktreeSessions(machine, { workspaceId: "ws-gone", worktreeSlug: null })).toBeNull();
  });

  it("opens the main checkout, not a slugless external worktree above it, when no path is given", () => {
    const model = sidebarModelFixture([{ workspaceId: "ws-app", slug: null, label: "app", projectLabel: "app" }]);
    const main = { ...model.projects[0]!.worktrees[0]!, root: true };
    const external = { ...main, key: "external", path: "/elsewhere/app", root: false };
    model.projects[0]!.worktrees.splice(0, 1, external, main);
    const machine: RemoteSidebarSection = {
      ...section("home-mac", "ok", true), model, sessions: [entry("in-main", { workspaceId: "ws-app", cwd: main.path })],
    };

    const listed = listedWorktreeSessions(machine, { workspaceId: "ws-app", worktreeSlug: null });

    expect(listed?.targetOf(listed.sessions[0]!).node).toBe(main);
    expect(listed?.sessions.map((session) => session.sessionId)).toEqual(["in-main"]);
  });

  it("lists an agent thread under the name a person gave its tab", () => {
    const { model } = homeAndApp();
    const machine: RemoteSidebarSection = {
      ...section("home-mac", "ok", true), model,
      sessions: [entry("agent", { cwd: ".", agentType: "claude", title: "Fix the login bug", threadTitle: "add a retry", givenName: "release" })],
    };
    render(<RemoteSidebar sections={[machine]} density="touch" groupedTouch pending={null} onSelect={() => undefined}
      onSelectSession={() => undefined} view="worktrees" />);

    const row = screen.getByTestId("remote-sidebar-session-row");
    expect(row).toHaveTextContent("release");
    expect(row).not.toHaveTextContent("Fix the login bug");
  });

  it("lists an agent thread under its worktree by its first prompt and opens that session", () => {
    const { model, app } = homeAndApp();
    const machine: RemoteSidebarSection = {
      ...section("home-mac", "ok", true), model,
      sessions: [
        entry("agent", { cwd: ".", agentType: "claude", title: "✳ Claude Code", threadTitle: "add a retry to the uploader" }),
        entry("shell", { workspaceId: "ws-home", cwd: "/home/u", foreground: { name: "zsh", shell: true } }),
      ],
    };
    const onSelectSession = vi.fn();
    render(<RemoteSidebar sections={[machine]} density="touch" groupedTouch pending={null} onSelect={() => undefined}
      onSelectSession={onSelectSession} view="worktrees" />);

    const [thread] = screen.getAllByTestId("remote-sidebar-session-row");
    expect(screen.getAllByTestId("remote-sidebar-session-row")).toHaveLength(1);
    expect(thread).toHaveTextContent("add a retry to the uploader");
    expect(thread!.querySelector("img[data-agent-type='claude']")).not.toBeNull();
    const homeRow = screen.getAllByTestId("remote-sidebar-row").find((row) => row.dataset.workspaceId === "ws-home");
    expect(homeRow).toHaveTextContent(/1 terminal$/);
    fireEvent.click(thread!);
    expect(onSelectSession).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({ node: app, session: expect.objectContaining({ sessionId: "agent" }) }));
  });
});
