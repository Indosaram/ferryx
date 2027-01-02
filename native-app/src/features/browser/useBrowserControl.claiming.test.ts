import { act, renderHook, waitFor } from "@testing-library/react-native";

import type { StreamState } from "./browserStream";
import type { Driver, DriverState } from "./reference";
import { useBrowserControl } from "./useBrowserControl";

const mockDriverState: { current: DriverState } = { current: "viewing" };
const mockClaim = jest.fn<Promise<void>, []>();
const mockInput = jest.fn<Promise<void>, [unknown]>();
const mockDriverHook = jest.fn((): Driver => ({
  driverState: mockDriverState.current,
  claim: mockClaim,
  release: jest.fn(async () => {}),
  input: mockInput,
  navigate: jest.fn(async () => {}),
  back: jest.fn(async () => {}),
  forward: jest.fn(async () => {}),
  reload: jest.fn(async () => {}),
  show: jest.fn(async () => {}),
  click: jest.fn(async () => {}),
  keypress: jest.fn(async () => {}),
  fill: jest.fn(async () => {}),
}) as unknown as Driver);

jest.mock("./reference", () => {
  const actual = jest.requireActual<typeof import("./reference")>("./reference");
  return { ...actual, useRemoteBrowserDriver: () => mockDriverHook() };
});

const STATE = {
  status: "open",
  client: null,
  frame: null,
  hello: { supportedCommands: ["insertText", "keypress", "click", "scroll"] },
  page: null,
  subscriptionId: "s1",
} as unknown as StreamState;

test("input sent while control is being claimed waits for the claim instead of being dropped", async () => {
  let finishClaim!: () => void;
  mockClaim.mockImplementation(() => new Promise<void>((resolve) => (finishClaim = resolve)));
  mockInput.mockResolvedValue(undefined);
  mockDriverState.current = "viewing";

  const { result, rerender } = await renderHook(() => useBrowserControl(STATE, "headless-1"));
  await act(async () => result.current.claim());
  mockDriverState.current = "claiming";
  await rerender({});

  await act(async () => result.current.type("hello"));
  expect(mockInput).not.toHaveBeenCalled();

  await act(async () => {
    finishClaim();
  });
  mockDriverState.current = "driving";
  await rerender({});

  await waitFor(() => expect(mockInput).toHaveBeenCalledWith({ command: "insertText", text: "hello" }));
});
