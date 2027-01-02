import { act, render, screen } from "@testing-library/react-native";

import { MermaidBlock } from "./MermaidBlock";

const mockWebBlock: { onFailed?: () => void } = {};

jest.mock("../generated/mermaidPage", () => ({ packed: "" }));
jest.mock("../Overlay", () => {
  const React = require("react") as typeof import("react");
  const { View } = require("react-native") as typeof import("react-native");
  return { Overlay: ({ children }: { children?: React.ReactNode }) => React.createElement(View, { testID: "overlay" }, children) };
});
jest.mock("../markdown/CodeBlock", () => {
  const React = require("react") as typeof import("react");
  const { Text } = require("react-native") as typeof import("react-native");
  return { CodeBlock: ({ code }: { code: string }) => React.createElement(Text, { testID: "code-block" }, code) };
});
jest.mock("../parts/IconAction", () => {
  const React = require("react") as typeof import("react");
  const { Pressable } = require("react-native") as typeof import("react-native");
  return { IconAction: ({ testID, onPress }: { testID?: string; onPress?: () => void }) => React.createElement(Pressable, { testID, onPress }) };
});
jest.mock("../../../../ui", () => {
  const React = require("react") as typeof import("react");
  const { Text } = require("react-native") as typeof import("react-native");
  return {
    radius: { control: 8 },
    space: { s: 4, m: 8 },
    Text,
    useTheme: () => ({ colors: { border: "#ccc" } }),
  };
});
jest.mock("./WebBlock", () => {
  const React = require("react") as typeof import("react");
  const { View } = require("react-native") as typeof import("react-native");
  return {
    WebBlock: ({ testID, onFailed }: { testID: string; onFailed?: () => void }) => {
      mockWebBlock.onFailed = onFailed;
      return React.createElement(View, { testID });
    },
  };
});

beforeEach(() => {
  mockWebBlock.onFailed = undefined;
});

it("retries drawing when streamed mermaid source updates after a failure", async () => {
  const { rerender } = await render(<MermaidBlock source={"graph TD\nA -->"} />);
  expect(screen.getByTestId("mermaid-block")).toBeTruthy();
  await act(async () => {
    mockWebBlock.onFailed?.();
  });
  expect(screen.queryByTestId("mermaid-block")).toBeNull();
  expect(screen.queryByTestId("mermaid-toggle")).toBeNull();
  await rerender(<MermaidBlock source={"graph TD\nA --> B"} />);
  expect(screen.getByTestId("mermaid-block")).toBeTruthy();
  expect(screen.getByTestId("mermaid-toggle")).toBeTruthy();
});
