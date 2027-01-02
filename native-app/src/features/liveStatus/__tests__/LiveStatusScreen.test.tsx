import { act, fireEvent, render } from "@testing-library/react-native";
import * as ReactNative from "react-native";

import {
  buildSidebarLiveSignals,
  formatDurationCompact,
  resetPaneClaimsForTests,
  sidebarAttentionByMachine,
  STOPWATCH_TICK_MS,
} from "../liveStatusLogic";
import { LiveStatusScreen } from "../LiveStatusScreen";
import type { LiveStatusScreenProps, SidebarLiveDeps } from "../types";

function makeDeps(overrides: Partial<SidebarLiveDeps> = {}): SidebarLiveDeps {
  return {
    worktreeActivityKey: (workspaceId, path) => `${workspaceId}::${path}`,
    isPathWithinWorktree: (candidate, root) =>
      candidate === root || candidate.startsWith(`${root}/`),
    entryMatchesWorktreeScope: () => true,
    summarizeActivities: (activities) => ({
      status: { kind: "working", label: `${activities.length} running` },
      startedAt: 1_000,
      running: true,
    }),
    attentionBySessionIdOf: () => ({}),
    supervisorTypingIn: (_snapshot, _now, path) => path === "/repo/app",
    now: () => 2_500,
    ...overrides,
  };
}

function makeProps(overrides: Partial<LiveStatusScreenProps> = {}): LiveStatusScreenProps {
  return {
    status: "ready",
    online: true,
    model: {
      projects: [
        {
          id: "p1",
          name: "Ferryx",
          repoRoot: "/repo",
          worktrees: [
            {
              workspaceId: "daemon:host-1",
              worktreeSlug: null,
              path: "/repo",
              label: "Root",
            },
            {
              workspaceId: "daemon:host-1",
              worktreeSlug: null,
              path: "/repo/app",
              label: "App",
            },
          ],
        },
      ],
      signals: {
        activeWorkspaceId: "desktop-ws",
        activePath: "/other",
      },
    },
    selection: {
      workspaceId: "daemon:host-1",
      worktreeSlug: null,
      worktreePath: "/repo/app/src",
    },
    inventory: [
      {
        sessionId: "s1",
        title: "Agent",
        agentType: "coder",
        activityState: "running",
      },
    ],
    pinnedHostId: "host-1",
    pinnedSessions: [],
    machineIds: ["host-2"],
    supervisor: { snapshot: {}, now: 2_500 },
    panes: [
      { id: "pane-1", title: "Supervisor", visible: true, startedAt: 1_000, running: true },
      { id: "pane-2", title: "Worker", visible: true, startedAt: 1_000, running: false },
    ],
    deps: makeDeps(),
    onRetry: jest.fn(),
    onSelectWorktree: jest.fn(),
    onSelectPane: jest.fn(),
    ...overrides,
  };
}

describe("liveStatusLogic", () => {
  it("formats compact durations accurately including 999.6ms boundary", () => {
    expect(formatDurationCompact(-50, false)).toBe("0ms");
    expect(formatDurationCompact(340, false)).toBe("340ms");
    expect(formatDurationCompact(999.6, false)).toBe("1.0s");
    expect(formatDurationCompact(400, true)).toBe("0.4s");
    expect(formatDurationCompact(12_340, true)).toBe("12.3s");
    expect(formatDurationCompact(125_000, false)).toBe("2m 05s");
  });

  it("prefers phone selection over desktop signals and picks deepest nested worktree", () => {
    const props = makeProps();
    const signals = buildSidebarLiveSignals(
      props.model,
      props.selection,
      props.inventory,
      undefined,
      props.supervisor,
      props.deps,
    );
    expect(signals.activeWorkspaceId).toBe("daemon:host-1");
    expect(signals.activePath).toBe("/repo/app");
    expect(signals.isSupervisorTyping?.("/repo/app")).toBe(true);
    expect(signals.isSupervisorTyping?.("/repo")).toBe(false);
  });

  it("maps fleet daemon attention across pinnedHostId and machineIds", () => {
    const map = sidebarAttentionByMachine(
      "host-1",
      [],
      ["host-2"],
      () => ({ s1: { level: "waiting" } }),
    );
    expect(map?.["host-1"]).toEqual({ s1: { level: "waiting" } });
    expect(map?.["host-2"]).toEqual({ s1: { level: "waiting" } });
    expect(sidebarAttentionByMachine(null, [], ["host-2"], () => ({}))).toBeUndefined();
  });
});

describe("LiveStatusScreen", () => {
  beforeEach(() => {
    jest.useFakeTimers();
    resetPaneClaimsForTests();
  });

  afterEach(() => {
    jest.useRealTimers();
    jest.restoreAllMocks();
  });

  it("renders loading state with accessible progressbar label", () => {
    const { getByLabelText } = render(
      <LiveStatusScreen
        {...makeProps({ status: "loading", model: { projects: [] }, panes: [] })}
      />,
    );
    expect(getByLabelText("Loading live status")).toBeTruthy();
  });

  it("renders empty state and triggers retry", () => {
    const onRetry = jest.fn();
    const { getByText, getByLabelText } = render(
      <LiveStatusScreen
        {...makeProps({ model: { projects: [] }, panes: [], onRetry })}
      />,
    );
    expect(getByText("No active worktrees")).toBeTruthy();
    fireEvent.press(getByLabelText("Refresh"));
    expect(onRetry).toHaveBeenCalledTimes(1);
  });

  it("renders error state with retry action", () => {
    const onRetry = jest.fn();
    const { getByText, getByLabelText } = render(
      <LiveStatusScreen
        {...makeProps({
          status: "error",
          errorMessage: "Daemon unreachable.",
          model: { projects: [] },
          panes: [],
          onRetry,
        })}
      />,
    );
    expect(getByText("Daemon unreachable.")).toBeTruthy();
    fireEvent.press(getByLabelText("Try again"));
    expect(onRetry).toHaveBeenCalledTimes(1);
  });

  it("renders offline state and marks worktrees offline", () => {
    const { getByText, getAllByText } = render(
      <LiveStatusScreen {...makeProps({ online: false })} />,
    );
    expect(getByText(/You are offline/)).toBeTruthy();
    expect(getAllByText("Offline").length).toBeGreaterThan(0);
  });

  it("renders cleanly at largest text fontScale", () => {
    jest.spyOn(ReactNative, "useWindowDimensions").mockReturnValue({
      width: 375,
      height: 812,
      scale: 2,
      fontScale: 2.5,
    });
    const { getByTestId } = render(<LiveStatusScreen {...makeProps()} />);
    expect(getByTestId("worktree-row-daemon:host-1-/repo/app")).toBeTruthy();
  });

  it("ticks live stopwatch every 100ms and updates LIFO active pane on press", () => {
    let clock = 2_000;
    const onSelectPane = jest.fn();
    const { getByTestId, getByText } = render(
      <LiveStatusScreen
        {...makeProps({
          deps: makeDeps({ now: () => clock }),
          onSelectPane,
        })}
      />,
    );

    expect(getByText("1.0s")).toBeTruthy();
    act(() => {
      clock = 2_300;
      jest.advanceTimersByTime(STOPWATCH_TICK_MS);
    });
    expect(getByText("1.3s")).toBeTruthy();

    // pane-2 mounted last so it starts active; pressing pane-1 promotes pane-1 to active.
    expect(getByTestId("pane-row-pane-2").props.accessibilityState?.checked).toBe(true);
    fireEvent.press(getByTestId("pane-row-pane-1"));
    expect(onSelectPane).toHaveBeenCalledWith("pane-1");
    expect(getByTestId("pane-row-pane-1").props.accessibilityState?.checked).toBe(true);
  });
});
