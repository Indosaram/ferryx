import { act, fireEvent, render, screen } from "@testing-library/react-native";
import { AppState, type AppStateStatus } from "react-native";

import { createMemoryThemeStorage, ThemeProvider } from "../../ui";
import { DockKey, type DockKeyProps } from "./DockKey";

const storage = createMemoryThemeStorage();
const touch = { nativeEvent: { pageX: 0, pageY: 0 } };
const Key = (props: Omit<DockKeyProps, "label">) => <ThemeProvider storage={storage}><DockKey label="Left" {...props} /></ThemeProvider>;
const key = () => screen.getByLabelText("Left");
const pass = (ms: number) => act(async () => jest.advanceTimersByTime(ms));

beforeEach(() => void jest.useFakeTimers({ doNotFake: ["setImmediate", "nextTick", "queueMicrotask"] }));
afterEach(() => {
  jest.useRealTimers();
  jest.restoreAllMocks();
});

it("a held key stops when the app goes away", async () => {
  const listeners = new Set<(state: AppStateStatus) => void>();
  jest.spyOn(AppState, "addEventListener").mockImplementation((_type, listener) => {
    listeners.add(listener as (state: AppStateStatus) => void);
    return { remove: () => void listeners.delete(listener as (state: AppStateStatus) => void) } as ReturnType<typeof AppState.addEventListener>;
  });
  const onPress = jest.fn();
  await render(<Key repeats onPress={onPress} />);
  await fireEvent(key(), "responderGrant", touch);
  await pass(380);
  await act(async () => listeners.forEach((listener) => listener("inactive")));
  await pass(1_000);
  expect(onPress).toHaveBeenCalledTimes(1);
});

it("a touch whose end was never told does not repeat beside the next one", async () => {
  const onPress = jest.fn();
  await render(<Key repeats onPress={onPress} />);
  await fireEvent(key(), "responderGrant", touch);
  await fireEvent(key(), "responderGrant", touch);
  await pass(380);
  await fireEvent(key(), "responderRelease", touch);
  await pass(1_000);
  expect(onPress).toHaveBeenCalledTimes(1);
});

it("holding does what it means when the time is up", async () => {
  const [before, now] = [jest.fn(), jest.fn()];
  await render(<Key onPress={() => undefined} onHold={{ afterMs: 300, run: before }} />);
  await fireEvent(key(), "responderGrant", touch);
  await screen.rerender(<Key onPress={() => undefined} onHold={{ afterMs: 300, run: now }} />);
  await pass(300);
  expect([before, now].map((run) => run.mock.calls.length)).toEqual([0, 1]);
});
