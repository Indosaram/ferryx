import { act, fireEvent, render, waitFor } from "@testing-library/react-native";
import type { ReactNode } from "react";
import { Text as RNText, View } from "react-native";

import { MultiTargetVoiceSheet } from "./MultiTargetVoiceSheet";
import type {
  DictationController,
  DispatchResult,
  MultiTargetVoiceSheetProps,
  VoiceTargetSession,
} from "./types";

// Mock native/unshown UI internals so the real shared components (Sheet, Button, Row, Status, etc.) render cleanly.
jest.mock("../../ui/theme/ThemeProvider", () => ({
  useTheme: () => ({
    scheme: "light",
    colors: {
      primary: "#007AFF",
      onPrimary: "#FFFFFF",
      control: "#E5E5EA",
      text: "#111111",
      textSecondary: "#555555",
      textTertiary: "#888888",
      link: "#007AFF",
      danger: "#D70015",
      onDanger: "#FFFFFF",
      surface: "#F5F5F7",
      border: "#D1D1D6",
      raised: "#FFFFFF",
      inputBorder: "#C7C7CC",
      working: "#007AFF",
      warning: "#FF9500",
      success: "#34C759",
      ripple: "#00000022",
    },
  }),
}));

jest.mock("../../ui/tokens", () => ({
  space: { xs: 4, s: 8, m: 12, l: 16, xl: 20, xxl: 24 },
  radius: { control: 10, card: 14 },
  TOUCH: 44,
  LARGE_TEXT: 1.35,
  CONTENT_WIDTH: 680,
}));

jest.mock("../../ui/Text", () => ({
  Text: ({ children, ...rest }: { children?: ReactNode; accessibilityRole?: string }) => (
    <RNText {...rest}>{children}</RNText>
  ),
}));

jest.mock("../../ui/Icon", () => ({
  Icon: ({ name }: { name: string }) => <View testID={`icon-${name}`} />,
}));

jest.mock("../../ui/haptics", () => ({
  haptic: jest.fn(),
}));

jest.mock("react-native-safe-area-context", () => ({
  useSafeAreaInsets: () => ({ top: 0, right: 0, bottom: 0, left: 0 }),
}));

jest.mock("react-native-reanimated", () => {
  const AnimatedView = ({ children, ...rest }: { children?: ReactNode }) => <View {...rest}>{children}</View>;
  return {
    __esModule: true,
    default: { View: AnimatedView },
    FadeIn: {
      duration: () => ({}),
      delay: () => ({ duration: () => ({}) }),
    },
  };
});

const SESSIONS: readonly VoiceTargetSession[] = [
  { sessionId: "s1", label: "Backend API" },
  { sessionId: "s2", label: "Mobile App" },
  { sessionId: "s3" },
];

interface MockDictationHandle {
  readonly controller: DictationController;
  readonly emitPartial: (text: string) => void;
  readonly emitFinal: (text: string) => void;
  readonly startMock: jest.Mock<void, []>;
  readonly stopMock: jest.Mock<void, []>;
  readonly toggleMock: jest.Mock<void, []>;
}

function createMockDictation(overrides?: Partial<DictationController>): MockDictationHandle {
  let listener: { onPartial: (t: string) => void; onFinal: (t: string) => void } | null = null;
  const startMock = jest.fn<void, []>();
  const stopMock = jest.fn<void, []>();
  const toggleMock = jest.fn<void, []>();

  const controller: DictationController = {
    available: true,
    dictating: false,
    error: null,
    requiresNetwork: false,
    start: startMock,
    stop: stopMock,
    toggle: toggleMock,
    subscribe: (next) => {
      listener = next;
      return () => {
        if (listener === next) listener = null;
      };
    },
    ...overrides,
  };

  return {
    controller,
    emitPartial: (t) => listener?.onPartial(t),
    emitFinal: (t) => listener?.onFinal(t),
    startMock,
    stopMock,
    toggleMock,
  };
}

function makeProps(overrides?: Partial<MultiTargetVoiceSheetProps>): MultiTargetVoiceSheetProps {
  const dictation = createMockDictation().controller;
  return {
    open: true,
    onClose: jest.fn(),
    sessions: SESSIONS,
    initialSessionIds: ["s1"],
    dictation,
    onDispatch: jest.fn<Promise<DispatchResult>, [Parameters<MultiTargetVoiceSheetProps["onDispatch"]>[0]]>().mockResolvedValue({
      outcomes: [{ sessionId: "s1", sessionLabel: "Backend API", state: { state: "sent", label: "Sent" } }],
      retryableSessionIds: [],
    }),
    onRetry: jest.fn<Promise<DispatchResult>, [DispatchResult]>().mockResolvedValue({
      outcomes: [{ sessionId: "s1", sessionLabel: "Backend API", state: { state: "sent", label: "Sent" } }],
      retryableSessionIds: [],
    }),
    dictionaryHints: ["ferryx -> FerryX"],
    onSaveDictionary: jest.fn<Promise<boolean>, [readonly string[]]>().mockResolvedValue(true),
    ...overrides,
  };
}

describe("MultiTargetVoiceSheet", () => {
  afterEach(() => {
    jest.restoreAllMocks();
  });

  it("mounts nothing when open is false", () => {
    const { queryByTestId } = render(<MultiTargetVoiceSheet {...makeProps({ open: false })} />);
    expect(queryByTestId("voice-sheet-body")).toBeNull();
  });

  it("renders loading, empty, load error, and offline states", () => {
    const onRetryLoad = jest.fn();
    const loadingView = render(
      <MultiTargetVoiceSheet
        {...makeProps({
          loading: true,
          slowLoading: { message: "Still loading…", onRetry: onRetryLoad },
        })}
      />,
    );
    expect(loadingView.getByLabelText("Loading sessions")).toBeTruthy();
    fireEvent.press(loadingView.getByText("Try again"));
    expect(onRetryLoad).toHaveBeenCalledTimes(1);
    loadingView.unmount();

    const emptyView = render(
      <MultiTargetVoiceSheet {...makeProps({ sessions: [], initialSessionIds: [], onRetryLoad })} />,
    );
    expect(emptyView.getByText("No sessions available")).toBeTruthy();
    emptyView.unmount();

    const errorView = render(
      <MultiTargetVoiceSheet {...makeProps({ loadError: "Could not load sessions.", onRetryLoad })} />,
    );
    expect(errorView.getByText("Could not load sessions.")).toBeTruthy();
    errorView.unmount();

    const offlineView = render(<MultiTargetVoiceSheet {...makeProps({ offline: true })} />);
    expect(offlineView.getByTestId("offline-banner")).toBeTruthy();
    fireEvent.changeText(offlineView.getByTestId("voice-transcript-input"), "Hello");
    expect(offlineView.getByTestId("voice-send-button").props.accessibilityState.disabled).toBe(true);
  });

  it("filters invalid initialSessionIds, toggles chips, and auto-starts dictation once", () => {
    const handle = createMockDictation();
    const { getByTestId } = render(
      <MultiTargetVoiceSheet
        {...makeProps({
          initialSessionIds: ["s1", "nonexistent"],
          autoStart: true,
          dictation: handle.controller,
        })}
      />,
    );

    expect(handle.startMock).toHaveBeenCalledTimes(1);
    expect(getByTestId("session-chip-s1").props.accessibilityState.checked).toBe(true);
    expect(getByTestId("session-chip-s2").props.accessibilityState.checked).toBe(false);

    fireEvent.press(getByTestId("session-chip-s2"));
    expect(getByTestId("session-chip-s2").props.accessibilityState.checked).toBe(true);
    expect(getByTestId("voice-send-button").props.accessibilityLabel).toBe("Send to 2 sessions");
  });

  it("joins partial utterances onto committed text and commits finals; manual edits overwrite committed text", () => {
    const handle = createMockDictation();
    const { getByTestId } = render(<MultiTargetVoiceSheet {...makeProps({ dictation: handle.controller })} />);
    const input = getByTestId("voice-transcript-input");

    act(() => {
      handle.emitPartial("hello");
    });
    expect(input.props.value).toBe("hello");

    act(() => {
      handle.emitPartial("hello world");
    });
    expect(input.props.value).toBe("hello world");

    act(() => {
      handle.emitFinal("hello world");
    });
    expect(input.props.value).toBe("hello world");

    act(() => {
      handle.emitPartial("again");
    });
    expect(input.props.value).toBe("hello world again");

    fireEvent.changeText(input, "manual edit ");
    act(() => {
      handle.emitFinal("next");
    });
    expect(input.props.value).toBe("manual edit next");
  });

  it("prevents duplicate dispatches on synchronous double-tap and clears text only when all succeed", async () => {
    let resolveDispatch: ((value: DispatchResult) => void) | null = null;
    const onDispatch = jest.fn<Promise<DispatchResult>, [Parameters<MultiTargetVoiceSheetProps["onDispatch"]>[0]]>(
      () =>
        new Promise<DispatchResult>((resolve) => {
          resolveDispatch = resolve;
        }),
    );

    const handle = createMockDictation({ dictating: true });
    const { getByTestId } = render(
      <MultiTargetVoiceSheet {...makeProps({ dictation: handle.controller, onDispatch })} />,
    );

    fireEvent.changeText(getByTestId("voice-transcript-input"), "Ship it");
    const sendButton = getByTestId("voice-send-button");
    fireEvent.press(sendButton);
    fireEvent.press(sendButton);

    expect(onDispatch).toHaveBeenCalledTimes(1);
    expect(handle.stopMock).toHaveBeenCalledTimes(1);

    await act(async () => {
      resolveDispatch?.({
        outcomes: [{ sessionId: "s1", sessionLabel: "Backend API", state: { state: "sent", label: "Sent" } }],
        retryableSessionIds: [],
      });
    });

    await waitFor(() => {
      expect(getByTestId("voice-transcript-input").props.value).toBe("");
      expect(getByTestId("outcomes-section")).toBeTruthy();
    });

    // Controls are locked while outcomes exist.
    expect(getByTestId("session-chip-s1").props.accessibilityState.disabled).toBe(true);
    expect(getByTestId("send-mode-afterTurn").props.accessibilityState.disabled).toBe(true);
    expect(getByTestId("voice-transcript-input").props.editable).toBe(false);
  });

  it("keeps transcript on partial failure, allows Retry failed, and resets on New message or mic tap", async () => {
    const failedResult: DispatchResult = {
      outcomes: [
        { sessionId: "s1", sessionLabel: "Backend API", state: { state: "sent", label: "Sent" } },
        { sessionId: "s3", state: { state: "failed", label: "Failed" } },
      ],
      retryableSessionIds: ["s3"],
    };
    const recoveredResult: DispatchResult = {
      outcomes: [
        { sessionId: "s1", sessionLabel: "Backend API", state: { state: "sent", label: "Sent" } },
        { sessionId: "s3", state: { state: "sent", label: "Sent" } },
      ],
      retryableSessionIds: [],
    };
    const onDispatch = jest.fn().mockResolvedValue(failedResult);
    const onRetry = jest.fn().mockResolvedValue(recoveredResult);
    const handle = createMockDictation();

    const { getByTestId, getByText } = render(
      <MultiTargetVoiceSheet
        {...makeProps({
          initialSessionIds: ["s1", "s3"],
          dictation: handle.controller,
          onDispatch,
          onRetry,
        })}
      />,
    );

    fireEvent.changeText(getByTestId("voice-transcript-input"), "Run tests");
    fireEvent.press(getByTestId("voice-send-button"));

    await waitFor(() => {
      expect(getByTestId("voice-retry-failed-button")).toBeTruthy();
    });
    // Fallback label "Session" used for s3, transcript preserved because one target failed.
    expect(getByText("Session")).toBeTruthy();
    expect(getByTestId("voice-transcript-input").props.value).toBe("Run tests");

    fireEvent.press(getByTestId("voice-retry-failed-button"));
    await waitFor(() => {
      expect(onRetry).toHaveBeenCalledWith(failedResult);
      expect(getByTestId("voice-transcript-input").props.value).toBe("");
    });

    // Tapping mic while resultLocked and not dictating clears outcomes and toggles dictation.
    fireEvent.press(getByTestId("voice-mic-button"));
    expect(handle.toggleMock).toHaveBeenCalledTimes(1);
    expect(getByTestId("voice-transcript-input").props.editable).toBe(true);
  });

  it("displays dictation error message and detail", () => {
    const handle = createMockDictation({
      error: { code: "mic_denied", message: "Microphone blocked.", detail: "Enable access in Settings." },
    });
    const { getByText, getByTestId } = render(
      <MultiTargetVoiceSheet {...makeProps({ dictation: handle.controller })} />,
    );
    expect(getByTestId("dictation-error")).toBeTruthy();
    expect(getByText("Microphone blocked. Enable access in Settings.")).toBeTruthy();
  });

  it("syncs dictionary draft when hints prop updates, validates limits, and shows save notices", async () => {
    const onSaveDictionary = jest.fn<Promise<boolean>, [readonly string[]]>()
      .mockResolvedValueOnce(true)
      .mockResolvedValueOnce(false);

    const props = makeProps({
      dictionaryHints: ["alpha"],
      dictionaryConfig: { maxEntries: 2, maxLength: 6, mapArrow: "=>" },
      onSaveDictionary,
    });
    const { getByTestId, rerender } = render(<MultiTargetVoiceSheet {...props} />);

    fireEvent.press(getByTestId("dictionary-toggle"));
    expect(getByTestId("dictionary-input").props.value).toBe("alpha");

    // Prop update while clean syncs draft (fixes stale draft defect).
    rerender(<MultiTargetVoiceSheet {...props} dictionaryHints={["alpha", "beta"]} />);
    expect(getByTestId("dictionary-input").props.value).toBe("alpha\nbeta");

    fireEvent.changeText(getByTestId("dictionary-input"), " one \n\ntoolongentry\ntwo\nthree");
    expect(getByTestId("dictionary-overlong-warning")).toBeTruthy();
    expect(getByTestId("dictionary-extra-warning")).toBeTruthy();

    fireEvent.press(getByTestId("dictionary-save-button"));
    await waitFor(() => {
      expect(onSaveDictionary).toHaveBeenCalledWith(["one", "two"]);
      expect(getByTestId("dictionary-notice").props.children).toBe("Saved.");
    });

    fireEvent.press(getByTestId("dictionary-save-button"));
    await waitFor(() => {
      expect(getByTestId("dictionary-notice").props.children).toContain("Could not save the dictionary");
    });
  });

  it("confirms before closing when unsent text exists", () => {
    const onClose = jest.fn();
    const { getByTestId, getByLabelText } = render(<MultiTargetVoiceSheet {...makeProps({ onClose })} />);

    fireEvent.changeText(getByTestId("voice-transcript-input"), "Unsent note");
    fireEvent.press(getByLabelText("Close"));
    expect(onClose).not.toHaveBeenCalled();
    expect(getByTestId("close-confirmation")).toBeTruthy();

    fireEvent.press(getByTestId("confirm-discard-close"));
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("stacks action rows under largest text and renders Korean localization", () => {
    const reactNative = require("react-native") as typeof import("react-native");
    jest.spyOn(reactNative, "useWindowDimensions").mockReturnValue({
      width: 390,
      height: 844,
      scale: 3,
      fontScale: 1.8,
    });

    const { getByTestId, getByText } = render(
      <MultiTargetVoiceSheet
        {...makeProps({
          language: "ko",
          scheduledSendMinutes: 15,
        })}
      />,
    );

    expect(getByText("세션에 받아쓰기")).toBeTruthy();
    expect(getByText("15분 후")).toBeTruthy();
    expect(getByTestId("primary-actions").props.style).toEqual(
      expect.arrayContaining([expect.objectContaining({ flexDirection: "column" })]),
    );
  });
});
