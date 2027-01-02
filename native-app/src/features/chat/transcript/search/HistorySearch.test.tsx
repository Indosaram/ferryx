import { fireEvent, render, screen } from "@testing-library/react-native";

import type { Requests } from "../../../worktrees/requests";
import { HistorySearch } from "./HistorySearch";

const mockSearchHistory = jest.fn();
const mockReadConversation = jest.fn();
const mockSessionOf = jest.fn();

jest.mock("react-native-safe-area-context", () => ({
  useSafeAreaInsets: () => ({ top: 0, bottom: 0, left: 0, right: 0 }),
}));
jest.mock("../Overlay", () => {
  const React = require("react") as typeof import("react");
  const { View } = require("react-native") as typeof import("react-native");
  return {
    Overlay: ({ testID, actions, children }: { testID?: string; actions?: React.ReactNode; children?: React.ReactNode }) =>
      React.createElement(View, { testID }, actions, children),
  };
});
jest.mock("../markdown/Markdown", () => {
  const React = require("react") as typeof import("react");
  const { Text } = require("react-native") as typeof import("react-native");
  return { Markdown: ({ text }: { text: string }) => React.createElement(Text, null, text) };
});
jest.mock("./requests", () => ({
  isTag: () => true,
  PROVIDERS: ["claude"],
  searchHistory: (...args: unknown[]) => mockSearchHistory(...args),
  readConversation: (...args: unknown[]) => mockReadConversation(...args),
  sessionOf: (...args: unknown[]) => mockSessionOf(...args),
}));
jest.mock("../../../../ui", () => {
  const React = require("react") as typeof import("react");
  const { Pressable, Text, TextInput, View } = require("react-native") as typeof import("react-native");
  return {
    Button: ({ testID, label, disabled, busy, onPress }: { testID?: string; label: string; disabled?: boolean; busy?: boolean; onPress?: () => void }) =>
      React.createElement(Pressable, { testID, disabled: disabled || busy, onPress }, React.createElement(Text, null, label)),
    EmptyState: ({ title }: { title: string }) => React.createElement(Text, null, title),
    ErrorNote: ({ message }: { message: string }) => React.createElement(Text, null, message),
    IconButton: ({ testID, onPress }: { testID?: string; onPress?: () => void }) => React.createElement(Pressable, { testID, onPress }),
    List: ({
      testID,
      data,
      renderItem,
      header,
      empty,
      footer,
    }: {
      testID?: string;
      data: readonly unknown[];
      renderItem: (item: unknown) => React.ReactNode;
      header?: React.ReactNode;
      empty?: React.ReactNode;
      footer?: React.ReactNode;
    }) =>
      React.createElement(
        View,
        { testID },
        header,
        data.length > 0 ? data.map((item, index) => React.createElement(View, { key: index }, renderItem(item))) : empty,
        footer,
      ),
    Loading: ({ label }: { label: string }) => React.createElement(Text, null, label),
    Menu: ({ children }: { children: (open: null) => React.ReactNode }) => children(null),
    Row: ({ testID, title }: { testID?: string; title: string }) => React.createElement(Text, { testID }, title),
    SwitchRow: ({ testID, title }: { testID?: string; title: string }) => React.createElement(Text, { testID }, title),
    Text,
    TextField: ({ testID, value, onChangeText, onSubmitEditing }: { testID?: string; value: string; onChangeText: (text: string) => void; onSubmitEditing?: () => void }) =>
      React.createElement(TextInput, { testID, value, onChangeText, onSubmitEditing }),
    Touch: ({ testID, disabled, onPress, children }: { testID?: string; disabled?: boolean; onPress?: () => void; children?: React.ReactNode }) =>
      React.createElement(Pressable, { testID, disabled, onPress }, children),
    useTheme: () => ({ colors: { warning: "#ff0", screen: "#fff", surface: "#eee", border: "#ccc" } }),
    radius: { control: 8 },
    space: { xs: 4, m: 8, l: 12 },
  };
});

const requests = {} as unknown as Requests;

beforeEach(() => {
  mockSearchHistory.mockReset();
  mockReadConversation.mockReset();
  mockSessionOf.mockReset();
});

async function openHit(message: string) {
  mockSearchHistory.mockResolvedValue({
    hits: [{ key: "h1", entryKey: "e1", conversation: "c1", message, provider: "claude", role: "user", at: null, snippet: [{ text: "needle", match: true }] }],
    next: null,
    coverage: { searched: 1, full: true, left: 0 },
  });
  const rendered = await render(<HistorySearch requests={requests} canRead={true} onSession={() => false} onClose={() => {}} />);
  await fireEvent.changeText(screen.getByTestId("history-query"), "needle");
  await fireEvent.press(screen.getByTestId("history-run"));
  await fireEvent.press(screen.getByTestId("history-hit"));
  return rendered;
}

it("stops automatic paging at the page cap when the target message is missing", async () => {
  let page = 0;
  mockReadConversation.mockImplementation(async () => {
    page += 1;
    return { messages: [{ id: `m${page}`, role: "user", text: `line ${page}` }], next: `c${page}` };
  });
  await openHit("missing");
  expect(mockReadConversation).toHaveBeenCalledTimes(20);
  expect(screen.getByTestId("history-read-more")).toBeTruthy();
});

it("starts from a fresh page instead of duplicating messages when canRead toggles back on", async () => {
  mockReadConversation.mockResolvedValue({
    messages: [{ id: "m1", role: "user", text: "unique-body" }],
    next: null,
  });
  const { rerender } = await openHit("m1");
  expect(screen.getAllByText("unique-body")).toHaveLength(1);
  await rerender(<HistorySearch requests={requests} canRead={false} onSession={() => false} onClose={() => {}} />);
  await rerender(<HistorySearch requests={requests} canRead={true} onSession={() => false} onClose={() => {}} />);
  expect(screen.getAllByText("unique-body")).toHaveLength(1);
});
