import { act, render } from "@testing-library/react-native";
import { AppState, type AppStateStatus } from "react-native";

import { WebBlock } from "./WebBlock";

type MockWebViewProps = {
  testID?: string;
  onContentProcessDidTerminate?: () => void;
  onRenderProcessGone?: () => void;
};

const mockWebView: { mounts: number; props: MockWebViewProps } = { mounts: 0, props: {} };

jest.mock("expo-crypto", () => ({ randomUUID: () => "nonce-1" }));
jest.mock("../../../files/pageHtml", () => ({ pageHtml: () => "<html></html>" }));
jest.mock("../../../../ui", () => ({
  type: { body: { fontSize: 16 } },
  useTheme: () => ({ scheme: "light", colors: {} }),
}));
jest.mock("react-native-webview", () => {
  const React = require("react") as typeof import("react");
  const { View } = require("react-native") as typeof import("react-native");
  return {
    WebView: function MockWebView(props: MockWebViewProps) {
      mockWebView.props = props;
      React.useEffect(() => {
        mockWebView.mounts += 1;
      }, []);
      return React.createElement(View, { testID: props.testID });
    },
  };
});

beforeEach(() => {
  mockWebView.mounts = 0;
  mockWebView.props = {};
});

it("waits until the app is active before restarting a terminated web view", async () => {
  let onAppState: ((state: AppStateStatus) => void) | null = null;
  const sub = jest.spyOn(AppState, "addEventListener").mockImplementation((_type, listener) => {
    onAppState = listener;
    return { remove: jest.fn() };
  });
  const initialState = AppState.currentState;
  Object.defineProperty(AppState, "currentState", { configurable: true, value: "background" });
  try {
    await render(
      <WebBlock
        testID="wb"
        content={{ kind: "text", text: "a", name: "a", language: "mermaid", line: null }}
        page=""
        guess={100}
      />,
    );
    expect(mockWebView.mounts).toBe(1);
    await act(async () => {
      mockWebView.props.onContentProcessDidTerminate?.();
    });
    expect(mockWebView.mounts).toBe(1);
    Object.defineProperty(AppState, "currentState", { configurable: true, value: "active" });
    await act(async () => {
      onAppState?.("active");
    });
    expect(mockWebView.mounts).toBe(2);
  } finally {
    Object.defineProperty(AppState, "currentState", { configurable: true, value: initialState });
    sub.mockRestore();
  }
});
