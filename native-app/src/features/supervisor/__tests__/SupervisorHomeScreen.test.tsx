import { fireEvent, render, waitFor } from "@testing-library/react-native";
import type { ReactNode } from "react";
import * as RN from "react-native";
import { Text, View } from "react-native";

import { SupervisorHomeScreen } from "../SupervisorHomeScreen";
import { SupervisorSessionsScreen } from "../SupervisorSessionsScreen";
import {
  copyForLocale,
  panelMissingText,
  SUPERVISOR_COPY_EN,
  SUPERVISOR_COPY_KO,
  type SupervisorActions,
  type SupervisorControls,
  type SupervisorDecision,
  type SupervisorHomeScreenProps,
  type SupervisorSession,
  type SupervisorSnapshot,
  type SupervisorTriageActions,
  type SupervisorView,
} from "../types";

// Minimal ThemeProvider mock so shown src/ui/* components render without external theme setup.
jest.mock("../../../ui/theme/ThemeProvider", () => ({
  useTheme: () => ({
    scheme: "light",
    colors: {
      primary: "#1a73e8",
      onPrimary: "#ffffff",
      control: "#eeeeee",
      text: "#111111",
      textSecondary: "#555555",
      textTertiary: "#888888",
      link: "#1a73e8",
      danger: "#d93025",
      onDanger: "#ffffff",
      surface: "#ffffff",
      raised: "#f7f7f7",
      border: "#dddddd",
      inputBorder: "#cccccc",
      ripple: "#dddddd",
      working: "#1a73e8",
      warning: "#f9ab00",
      success: "#188038",
    },
  }),
}));

jest.mock("../../../ui/haptics", () => ({
  haptic: jest.fn(),
}));

jest.mock("../../../ui/Icon", () => ({
  Icon: ({ label }: { label?: string }) => (label ? <Text>{label}</Text> : null),
}));

jest.mock("../../../ui/Menu", () => ({
  Menu: ({ children }: { children: (open: (() => void) | null) => ReactNode }) => <>{children(null)}</>,
}));

function makeControls(overrides: Partial<SupervisorControls> = {}): SupervisorControls {
  return {
    turnOn: jest.fn().mockResolvedValue(undefined),
    setupPending: false,
    setupError: null,
    togglePause: jest.fn().mockResolvedValue(undefined),
    pausing: false,
    ...overrides,
  };
}

function makeActions(overrides: Partial<SupervisorActions> = {}): SupervisorActions {
  return {
    openSession: jest.fn(),
    converse: jest.fn().mockResolvedValue({ ok: true }),
    stop: jest.fn().mockResolvedValue(undefined),
    undo: jest.fn().mockResolvedValue(undefined),
    ...overrides,
  };
}

function makeTriage(overrides: Partial<SupervisorTriageActions> = {}): SupervisorTriageActions {
  return {
    pending: new Set<string>(),
    mark: jest.fn().mockResolvedValue(undefined),
    answerInbox: jest.fn().mockResolvedValue(undefined),
    shareSecret: jest.fn().mockResolvedValue(undefined),
    denySecret: jest.fn().mockResolvedValue(undefined),
    deniedSecretIds: new Set<string>(),
    clearUnknownDraft: jest.fn().mockResolvedValue(undefined),
    ...overrides,
  };
}

function makeSession(overrides: Partial<SupervisorSession> = {}): SupervisorSession {
  return {
    sessionRef: "sess-1",
    title: "Refactor auth",
    projectName: "ferryx",
    bucket: "running",
    statusKind: "working",
    statusLabel: "Running",
    ...overrides,
  };
}

function makeSnapshot(overrides: Partial<SupervisorSnapshot> = {}): SupervisorSnapshot {
  return {
    setupRequired: false,
    paused: false,
    sessions: [],
    rulesOnCount: 2,
    ...overrides,
  };
}

function makeView(overrides: Partial<SupervisorView> = {}): SupervisorView {
  return {
    setupRequired: false,
    paused: false,
    decisions: [],
    waitingRows: [],
    handling: [],
    log: { all: [] },
    unsupervisedHosts: [],
    rulesOnCount: 2,
    ...overrides,
  };
}

function makeBaseProps(overrides: Partial<SupervisorHomeScreenProps> = {}): SupervisorHomeScreenProps {
  return {
    state: { kind: "ready", snapshot: makeSnapshot(), view: makeView() },
    controls: makeControls(),
    actions: makeActions(),
    triage: makeTriage(),
    ...overrides,
  };
}

describe("panelMissingText", () => {
  it("returns message for unhosted and localized message for unsupported", () => {
    expect(panelMissingText({ kind: "unhosted", message: "No host" }, SUPERVISOR_COPY_EN)).toBe("No host");
    expect(panelMissingText({ kind: "unsupported" }, SUPERVISOR_COPY_EN)).toBe(
      "The supervisor is not available on your computer yet.",
    );
    expect(panelMissingText({ kind: "unsupported" }, SUPERVISOR_COPY_KO)).toBe(
      "아직 내 컴퓨터에서 수퍼바이저를 쓸 수 없습니다.",
    );
    expect(panelMissingText({ kind: "loading" }, SUPERVISOR_COPY_EN)).toBeNull();
  });
});

describe("SupervisorHomeScreen states", () => {
  it("renders accessible loading progressbar", () => {
    const { getByLabelText } = render(
      <SupervisorHomeScreen {...makeBaseProps({ state: { kind: "loading" } })} />,
    );
    expect(getByLabelText(SUPERVISOR_COPY_EN.loading)).toBeTruthy();
  });

  it("renders empty needs-you state when ready with zero decisions and waiting rows", () => {
    const { getByText } = render(<SupervisorHomeScreen {...makeBaseProps()} />);
    expect(getByText(SUPERVISOR_COPY_EN.nothingNeedsYou)).toBeTruthy();
    expect(getByText(SUPERVISOR_COPY_EN.questionsShowHere)).toBeTruthy();
  });

  it("renders offline empty state with retry when no cached snapshot exists", () => {
    const onRefresh = jest.fn();
    const { getByText } = render(
      <SupervisorHomeScreen
        {...makeBaseProps({
          state: { kind: "offline", message: "No network" },
          onRefresh,
        })}
      />,
    );
    expect(getByText(SUPERVISOR_COPY_EN.offlineTitle)).toBeTruthy();
    fireEvent.press(getByText(SUPERVISOR_COPY_EN.tryAgain));
    expect(onRefresh).toHaveBeenCalledTimes(1);
  });

  it("preserves cached snapshot alongside error note when offline", () => {
    const session = makeSession({ sessionRef: "s-cached", title: "Cached task" });
    const { getByText } = render(
      <SupervisorHomeScreen
        {...makeBaseProps({
          state: {
            kind: "offline",
            cachedSnapshot: makeSnapshot({ sessions: [session] }),
            cachedView: makeView(),
          },
        })}
      />,
    );
    expect(getByText(SUPERVISOR_COPY_EN.offlineBanner)).toBeTruthy();
    expect(getByText("Cached task")).toBeTruthy();
  });

  it("renders error state with retry action", () => {
    const onRefresh = jest.fn();
    const { getByText } = render(
      <SupervisorHomeScreen
        {...makeBaseProps({
          state: { kind: "error", message: "Server unavailable" },
          onRefresh,
        })}
      />,
    );
    expect(getByText("Server unavailable")).toBeTruthy();
    fireEvent.press(getByText(SUPERVISOR_COPY_EN.tryAgain));
    expect(onRefresh).toHaveBeenCalledTimes(1);
  });

  it("renders Korean localized strings when locale is ko", () => {
    const { getByText } = render(
      <SupervisorHomeScreen
        {...makeBaseProps({
          locale: "ko",
          state: { kind: "unsupported" },
        })}
      />,
    );
    expect(getByText(SUPERVISOR_COPY_KO.unsupported)).toBeTruthy();
  });
});

describe("SupervisorHomeScreen decisions & secret requests", () => {
  it("sorts inboxAsk options by option.index and calls triage.answerInbox", async () => {
    const triage = makeTriage();
    const decision: SupervisorDecision = {
      promptId: "p-1",
      sessionRef: "s-1",
      sessionTitle: "Build",
      origin: "inboxAsk",
      blocking: true,
      question: "Deploy now?",
      options: [
        { index: 2, label: "Later" },
        { index: 0, label: "Yes, deploy", recommended: true },
        { index: 1, label: "Dry run" },
      ],
    };

    const { getByLabelText } = render(
      <SupervisorHomeScreen
        {...makeBaseProps({
          triage,
          state: {
            kind: "ready",
            snapshot: makeSnapshot(),
            view: makeView({ decisions: [decision] }),
          },
        })}
      />,
    );

    fireEvent.press(getByLabelText("Yes, deploy, recommended"));
    await waitFor(() => {
      expect(triage.answerInbox).toHaveBeenCalledWith("p-1", "Yes, deploy", 0);
    });
  });

  it("does not fall through to LiveDecision when inboxSecret metadata is missing (Defect #12)", () => {
    const renderLiveDecision = jest.fn(() => <Text>LIVE_FALLBACK</Text>);
    const decision: SupervisorDecision = {
      promptId: "sec-1",
      sessionRef: "s-1",
      origin: "inboxSecret",
      blocking: true,
      secretMeta: null,
    };

    const { queryByText, getByText } = render(
      <SupervisorHomeScreen
        {...makeBaseProps({
          machineId: "m-1",
          components: { renderLiveDecision },
          state: {
            kind: "ready",
            snapshot: makeSnapshot(),
            view: makeView({ decisions: [decision] }),
          },
        })}
      />,
    );

    expect(renderLiveDecision).not.toHaveBeenCalled();
    expect(queryByText("LIVE_FALLBACK")).toBeNull();
    expect(getByText(SUPERVISOR_COPY_EN.secretUnavailable)).toBeTruthy();
  });

  it("navigates decision pager with Prev/Next and disables bounds", () => {
    const decisions: readonly SupervisorDecision[] = [
      { promptId: "p-1", sessionRef: "s-1", origin: "inboxAsk", blocking: false, question: "First?", options: [] },
      { promptId: "p-2", sessionRef: "s-1", origin: "inboxAsk", blocking: false, question: "Second?", options: [] },
    ];

    const { getByTestId, getByText } = render(
      <SupervisorHomeScreen
        {...makeBaseProps({
          state: {
            kind: "ready",
            snapshot: makeSnapshot(),
            view: makeView({ decisions }),
          },
        })}
      />,
    );

    expect(getByText("First?")).toBeTruthy();
    expect(getByTestId("decision-prev").props.accessibilityState.disabled).toBe(true);
    expect(getByTestId("decision-next").props.accessibilityState.disabled).toBe(false);

    fireEvent.press(getByTestId("decision-next"));
    expect(getByText("Second?")).toBeTruthy();
    expect(getByTestId("decision-next").props.accessibilityState.disabled).toBe(true);
  });
});

describe("SupervisorHomeScreen chat-first, notices, running cap & largest text", () => {
  it("hides header when inside a specific chat thread in chat-first mode", () => {
    const renderChatPanel = jest.fn(() => <View testID="mock-chat-panel" />);
    const { queryByTestId } = render(
      <SupervisorHomeScreen
        {...makeBaseProps({
          chat: true,
          chatThreadId: "thread-42",
          components: { renderChatPanel },
        })}
      />,
    );
    expect(queryByTestId("supervisor-header")).toBeNull();
    expect(renderChatPanel).toHaveBeenCalledWith(
      expect.objectContaining({ threadId: "thread-42" }),
    );
  });

  it("caps running preview at 3 and shows See all button", () => {
    const sessions = [1, 2, 3, 4].map((n) =>
      makeSession({ sessionRef: `s-${n}`, title: `Run ${n}`, bucket: "running" }),
    );
    const { getByText, queryByText } = render(
      <SupervisorHomeScreen
        {...makeBaseProps({
          state: {
            kind: "ready",
            snapshot: makeSnapshot({ sessions }),
            view: makeView(),
          },
        })}
      />,
    );
    expect(getByText("Run 1")).toBeTruthy();
    expect(getByText("Run 3")).toBeTruthy();
    expect(queryByText("Run 4")).toBeNull();
    expect(getByText("See all 4")).toBeTruthy();
  });

  it("adapts header and pager controls at largest text scale", () => {
    const spy = jest.spyOn(RN, "useWindowDimensions").mockReturnValue({
      width: 390,
      height: 844,
      scale: 3,
      fontScale: 2.0,
    });
    const { getByTestId } = render(
      <SupervisorHomeScreen
        {...makeBaseProps({
          state: {
            kind: "ready",
            snapshot: makeSnapshot(),
            view: makeView({ paused: true }),
          },
        })}
      />,
    );
    expect(getByTestId("supervisor-header")).toBeTruthy();
    expect(getByTestId("supervisor-resume-button")).toBeTruthy();
    spy.mockRestore();
  });
});

describe("SupervisorSessionsScreen", () => {
  it("shows per-tab empty states when filtered tab has zero sessions (Defect #15)", () => {
    const runningOnly = [makeSession({ sessionRef: "s-run", title: "Active", bucket: "running" })];
    const { getByTestId, getByText } = render(
      <SupervisorSessionsScreen
        state={{ kind: "ready", snapshot: makeSnapshot({ sessions: runningOnly }), view: makeView() }}
        sessions={runningOnly}
        copy={copyForLocale("en")}
        onOpenSession={jest.fn()}
      />,
    );

    expect(getByText("Active")).toBeTruthy();
    fireEvent.press(getByTestId("sessions-tab-waiting"));
    expect(getByText(SUPERVISOR_COPY_EN.noWaitingSessions)).toBeTruthy();
  });
});
