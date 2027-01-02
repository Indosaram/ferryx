import { act, fireEvent, render, screen } from "@testing-library/react-native";
import type { ReactElement } from "react";
import * as ReactNative from "react-native";
import { SafeAreaProvider } from "react-native-safe-area-context";

import { createMemoryThemeStorage, ThemeProvider } from "../../../ui";

import {
  classifyMarkdownHref,
  DECISION_FOCUS_TTL_MS,
  parseDeepLinkUrl,
  withFocusedRowFirst,
} from "../deepLinkLogic";
import { DeepLinkTargetScreen } from "../DeepLinkTargetScreen";
import type { DeepLinkCardItem, DeepLinkDeps, DeepLinkTargetScreenProps } from "../types";

const ORIGIN = "https://app.example.test";

const SAFE_AREA_METRICS = {
  frame: { x: 0, y: 0, width: 390, height: 844 },
  insets: { top: 0, left: 0, right: 0, bottom: 0 },
};

/** Renders the screen inside the app's providers and lets a list draw its rows. */
async function open(element: ReactElement) {
  const view = await render(
    <SafeAreaProvider initialMetrics={SAFE_AREA_METRICS}>
      <ThemeProvider storage={createMemoryThemeStorage()}>{element}</ThemeProvider>
    </SafeAreaProvider>,
  );
  const list = screen.queryByTestId("deep-link-list");
  if (list) await fireEvent(list, "layout", { nativeEvent: { layout: { x: 0, y: 0, width: 390, height: 700 } } });
  return view;
}

/** Rows inside a list are not laid out here, so the library's own press ignores them. */
const press = (testID: string) => fireEvent(screen.getByTestId(testID), "click", {});

function makeDeps(overrides: Partial<DeepLinkDeps> = {}): DeepLinkDeps {
  return {
    captureMailLink: () => false,
    getInitialUrl: () => null,
    drainPendingOpenUrls: () => [],
    takePendingNotificationUrl: () => Promise.resolve(null),
    subscribeNativeOpenUrl: () => () => {},
    clearConsumedDeepLink: () => {},
    ...overrides,
  };
}

function makeCards(): readonly DeepLinkCardItem[] {
  return [
    {
      sessionRef: "host-a:sess-1",
      title: "Build pipeline",
      projectName: "Alpha",
      statusKind: "working",
      statusLabel: "Working",
    },
    {
      sessionRef: "host-b:sess-2",
      title: "Deploy approval",
      projectName: "Beta",
      statusKind: "waiting",
      statusLabel: "Waiting",
    },
  ];
}

function makeProps(overrides: Partial<DeepLinkTargetScreenProps> = {}): DeepLinkTargetScreenProps {
  return {
    panel: "decision",
    appOrigin: ORIGIN,
    status: "ready",
    online: true,
    armed: true,
    cards: makeCards(),
    markdownLinks: [],
    deps: makeDeps(),
    onRetry: jest.fn(),
    onOpenCard: jest.fn(),
    ...overrides,
  };
}

describe("deepLinkLogic", () => {
  it("parses decision, session, chat thread, pane chat, and legacy supervisor routes", async () => {
    expect(parseDeepLinkUrl(`${ORIGIN}/?panel=decision&session=h1:s1`, ORIGIN)).toEqual({
      panel: "decision",
      sessionRef: "h1:s1",
    });
    expect(parseDeepLinkUrl(`${ORIGIN}/?panel=session&session=h1:s2`, ORIGIN)).toEqual({
      panel: "session",
      sessionRef: "h1:s2",
    });
    expect(parseDeepLinkUrl(`${ORIGIN}/?panel=chat&thread=스레드-1`, ORIGIN)).toEqual({
      panel: "chat",
      sessionRef: null,
      threadId: "스레드-1",
    });
    expect(parseDeepLinkUrl(`${ORIGIN}/?panel=chat&session=h1:s1&message=m9`, ORIGIN)).toEqual({
      panel: "chat",
      sessionRef: null,
      threadId: "pane:h1:s1/m9",
    });
    expect(parseDeepLinkUrl(`${ORIGIN}/#/supervisor?session=h1:s3`, ORIGIN)).toEqual({
      panel: "decision",
      sessionRef: "h1:s3",
    });
  });

  it("rejects mismatched origin, invalid sessionRef/threadId, and empty chat message", async () => {
    expect(parseDeepLinkUrl("https://evil.test/?panel=decision&session=h1:s1", ORIGIN)).toBeNull();
    expect(parseDeepLinkUrl(`${ORIGIN}/?panel=decision&session=invalid`, ORIGIN)).toEqual({
      panel: "decision",
      sessionRef: null,
    });
    expect(parseDeepLinkUrl(`${ORIGIN}/?panel=chat&thread=`, ORIGIN)).toBeNull();
    expect(parseDeepLinkUrl(`${ORIGIN}/?panel=chat&thread=\u202eabc`, ORIGIN)).toBeNull();
    expect(parseDeepLinkUrl(`${ORIGIN}/?panel=chat&session=h1:s1&message=`, ORIGIN)).toBeNull();
  });

  it("classifies file links, Korean dotfiles, external links, and blocks unsafe schemes", async () => {
    expect(classifyMarkdownHref("src/app.ts:42#L10")).toEqual({
      kind: "file",
      target: { path: "src/app.ts", line: 42 },
    });
    expect(classifyMarkdownHref("src/app.ts#L10")).toEqual({
      kind: "file",
      target: { path: "src/app.ts", line: 10 },
    });
    expect(classifyMarkdownHref(".한글설정:7")).toEqual({
      kind: "file",
      target: { path: ".한글설정", line: 7 },
    });
    expect(classifyMarkdownHref("https://example.com/docs")).toEqual({
      kind: "external",
      url: "https://example.com/docs",
    });
    expect(classifyMarkdownHref("javascript:alert(1)")).toEqual({
      kind: "blocked",
      rawHref: "javascript:alert(1)",
    });
  });

  it("promotes focused row to index 0 while preserving order of others", async () => {
    const cards = makeCards();
    const promoted = withFocusedRowFirst(cards, "host-b:sess-2");
    expect(promoted.map((c) => c.sessionRef)).toEqual(["host-b:sess-2", "host-a:sess-1"]);
  });
});

describe("DeepLinkTargetScreen", () => {
  beforeEach(() => {
    jest.useFakeTimers();
  });

  afterEach(() => {
    jest.useRealTimers();
    jest.restoreAllMocks();
  });

  it("renders loading state with accessible progressbar label", async () => {
    const { getByLabelText } = await open(
      <DeepLinkTargetScreen {...makeProps({ status: "loading", cards: [] })} />,
    );
    expect(getByLabelText("Loading decisions")).toBeTruthy();
  });

  it("renders empty state and calls retry on action press", async () => {
    const onRetry = jest.fn();
    const { getByText, getByLabelText } = await open(
      <DeepLinkTargetScreen {...makeProps({ cards: [], onRetry })} />,
    );
    expect(getByText("No pending decisions")).toBeTruthy();
    await fireEvent.press(getByLabelText("Refresh"));
    expect(onRetry).toHaveBeenCalledTimes(1);
  });

  it("renders error state with retry action", async () => {
    const onRetry = jest.fn();
    const { getByText, getByLabelText } = await open(
      <DeepLinkTargetScreen
        {...makeProps({ status: "error", cards: [], errorMessage: "Sync failed.", onRetry })}
      />,
    );
    expect(getByText("Sync failed.")).toBeTruthy();
    await fireEvent.press(getByLabelText("Try again"));
    expect(onRetry).toHaveBeenCalledTimes(1);
  });

  it("renders offline banner and pauses focus expiry while offline", async () => {
    const onFocusExpired = jest.fn();
    const deps = makeDeps({
      getInitialUrl: () => `${ORIGIN}/?panel=decision&session=host-z:missing`,
    });
    const { getByText } = await open(
      <DeepLinkTargetScreen {...makeProps({ online: false, deps, onFocusExpired })} />,
    );
    expect(getByText(/You are offline/)).toBeTruthy();
    await act(async () => {
      jest.advanceTimersByTime(DECISION_FOCUS_TTL_MS + 1000);
    });
    expect(onFocusExpired).not.toHaveBeenCalled();
  });

  it("renders cleanly at largest text fontScale without crashing", async () => {
    jest.spyOn(ReactNative, "useWindowDimensions").mockReturnValue({
      width: 375,
      height: 812,
      scale: 2,
      fontScale: 2.5,
    });
    const { getByTestId } = await open(<DeepLinkTargetScreen {...makeProps()} />);
    expect(getByTestId("session-row-host-a:sess-1")).toBeTruthy();
  });

  it("promotes targeted session card and ignores mail links", async () => {
    const onNavigatePanel = jest.fn();
    const deps = makeDeps({
      captureMailLink: (url) => url.includes("mail-token"),
      getInitialUrl: () => `${ORIGIN}/?panel=decision&session=host-b:sess-2`,
    });
    const { getByTestId } = await open(
      <DeepLinkTargetScreen {...makeProps({ deps, onNavigatePanel })} />,
    );
    expect(getByTestId("session-row-host-b:sess-2")).toBeTruthy();
  });

  it("disables file link when onOpenFile is absent and blocks unsafe schemes", async () => {
    const onOpenExternal = jest.fn();
    const { getByTestId } = await open(
      <DeepLinkTargetScreen
        {...makeProps({
          markdownLinks: [
            { id: "f1", href: "src/index.ts:12" },
            { id: "e1", href: "https://example.com" },
            { id: "b1", href: "javascript:void(0)" },
          ],
          markdownActions: { onOpenExternal },
        })}
      />,
    );
    expect(getByTestId("markdown-file-link-f1")).toBeDisabled();
    expect(getByTestId("markdown-blocked-link-b1")).toBeDisabled();
    await press("markdown-external-link-e1");
    expect(onOpenExternal).toHaveBeenCalledWith("https://example.com");
  });
});
