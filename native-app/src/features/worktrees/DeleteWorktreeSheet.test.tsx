import { act, fireEvent, render } from "@testing-library/react-native";
import type { ComponentProps } from "react";

import { settle } from "../../connection/testing/fakes";
import { strings } from "../../strings";
import type { Computer } from "./computer";
import { DeleteWorktreeSheet } from "./DeleteWorktreeSheet";

let mockComputer: Computer | null = null;
const mockSay = jest.fn<void, [string, { label: string; onPress: () => void }?]>();
const mockRestoreWorktree = jest.fn<Promise<boolean>, [Computer, string, string]>();
const mockReadPreview = jest.fn<Promise<{ dirty: number; open: readonly string[]; supervisorWork: boolean; branchMerged: boolean } | null>, unknown[]>();
const mockDeleteWorktree = jest.fn<Promise<{ kind: string; receipt: string | null; note?: string }>, unknown[]>();

jest.mock("../../ui", () => {
  const React = require("react") as typeof import("react");
  const { Pressable, Text: RNText, View } = require("react-native") as typeof import("react-native");
  return {
    Button: ({ testID, label, disabled, onPress }: { testID?: string; label: string; disabled?: boolean; onPress?: () => void }) =>
      React.createElement(Pressable, { testID, disabled, onPress }, React.createElement(RNText, null, label)),
    EmptyState: ({ title }: { title: string }) => React.createElement(RNText, null, title),
    ErrorNote: ({ message }: { message: string }) => React.createElement(RNText, null, message),
    Loading: ({ label }: { label: string }) => React.createElement(RNText, null, label),
    Sheet: ({ children }: { children?: React.ReactNode }) => React.createElement(View, null, children),
    SwitchRow: ({ testID, title }: { testID?: string; title: string }) => React.createElement(RNText, { testID }, title),
    Text: ({ children }: { children?: React.ReactNode }) => React.createElement(RNText, null, children),
    haptic: jest.fn(),
    space: { s: 4, m: 8, l: 16 },
  };
});

// One object each: a new one per render would start the effects of the sheet over and over.
const mockSection = { key: "account:studio", name: "studio", capabilities: [] };
const mockFleetState = { sections: [mockSection] };
const mockWorktrees = { fleet: { computer: () => mockComputer }, messages: { say: mockSay } };
const mockPlace = { section: mockSection, node: { key: "w:app/feature", workspaceId: "ws-1", worktreeSlug: "feature" }, label: "feature" };

jest.mock("./WorktreesProvider", () => ({ useFleetState: () => mockFleetState, useWorktrees: () => mockWorktrees }));

jest.mock("./places", () => ({
  placeOf: () => mockPlace,
}));

jest.mock("./deletion", () => ({
  asksTwice: () => false,
  blockerOf: () => null,
  readPreview: (...args: unknown[]) => mockReadPreview(...args),
  deleteWorktree: (...args: unknown[]) => mockDeleteWorktree(...args),
}));

jest.mock("./worktreeActions", () => ({
  restoreWorktree: (...args: [Computer, string, string]) => mockRestoreWorktree(...args),
}));

type Props = ComponentProps<typeof DeleteWorktreeSheet>;

beforeEach(() => {
  mockSay.mockReset();
  mockRestoreWorktree.mockReset().mockResolvedValue(true);
  mockReadPreview.mockReset().mockResolvedValue({ dirty: 0, open: [], supervisorWork: false, branchMerged: true });
  mockDeleteWorktree.mockReset().mockResolvedValue({ kind: "ok", receipt: "rcpt-1" });
});

test("restore looks up the current computer from fleet instead of using the stale instance", async () => {
  const firstComputer = { machineId: "studio-1" } as unknown as Computer;
  const secondComputer = { machineId: "studio-2" } as unknown as Computer;
  mockComputer = firstComputer;

  const navigation = {
    goBack: jest.fn(),
    setOptions: jest.fn(),
    addListener: jest.fn(() => () => undefined),
  } as unknown as Props["navigation"];
  const route = {
    key: "DeleteWorktree-1",
    name: "DeleteWorktree",
    params: { machine: "account:studio", worktree: "w:app/feature" },
  } as unknown as Props["route"];

  const { getByTestId } = await render(<DeleteWorktreeSheet navigation={navigation} route={route} />);
  await act(async () => {
    await settle();
  });

  await act(async () => {
    await fireEvent.press(getByTestId("confirm-delete"));
    await settle();
  });

  const action = mockSay.mock.calls[0]?.[1];
  expect(action).toBeDefined();

  mockComputer = secondComputer;
  await act(async () => {
    action?.onPress();
    await settle();
  });
  expect(mockRestoreWorktree).toHaveBeenCalledWith(secondComputer, "ws-1", "rcpt-1");

  mockRestoreWorktree.mockClear();
  mockComputer = null;
  await act(async () => {
    action?.onPress();
    await settle();
  });
  expect(mockRestoreWorktree).not.toHaveBeenCalled();
  expect(mockSay).toHaveBeenLastCalledWith(strings.worktrees.remove.restoreFailed("feature"));
});
