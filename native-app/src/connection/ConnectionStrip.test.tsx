import { act, fireEvent, render, screen } from "@testing-library/react-native";
import { Alert } from "react-native";

import { createMemoryThemeStorage, ThemeProvider } from "../ui";
import { ConnectionProvider, useConnection } from "./ConnectionProvider";
import { ConnectionStrip } from "./ConnectionStrip";
import type { Engine } from "./engine";
import type { Link } from "./link";
import { initialState, type Phase } from "./machine";
import { fakeAccess, fakeHosts } from "./testing/fakes";
import type { RoutePreferences, Target } from "./types";

const TARGET: Target = { kind: "account", machineId: "m", name: "Mac" };

function fakeEngine(phase: Phase) {
  let state = { ...initialState({ identity: true, online: true, visible: true }), phase };
  let preferences: RoutePreferences = { transport: "direct", directPath: true };
  const listeners = new Set<() => void>();
  const subscribe = (listener: () => void) => {
    listeners.add(listener);
    return () => void listeners.delete(listener);
  };
  const restart = jest.fn();
  const release = jest.fn();
  const update = jest.fn();
  const link = { state: () => state, connection: () => null, subscribe, restart } as unknown as Link;
  const engine = {
    take: () => ({ link, update, release }),
    preferences: () => preferences,
    setPreferences: (_target: Target, next: RoutePreferences) => void (preferences = next),
    subscribe,
    dispose: () => {},
  } as unknown as Engine;
  return {
    engine,
    restart,
    release,
    update,
    preferences: () => preferences,
    enter(next: Phase) {
      state = { ...state, phase: next };
      for (const listener of [...listeners]) listener();
    },
  };
}

function Computer({ target, onSignIn }: { target: Target; onSignIn: () => void }) {
  return <ConnectionStrip link={useConnection(target)} target={target} onSignIn={onSignIn} />;
}

async function show(phase: Phase, target: Target = TARGET) {
  const fake = fakeEngine(phase);
  const onSignIn = jest.fn();
  const access = fakeAccess().port;
  const hosts = fakeHosts().port;
  const themes = createMemoryThemeStorage();
  const screenOf = (target: Target) => (
    <ThemeProvider storage={themes}>
      <ConnectionProvider access={access} hosts={hosts} engine={fake.engine}>
        <Computer target={target} onSignIn={onSignIn} />
      </ConnectionProvider>
    </ThemeProvider>
  );
  const view = await render(screenOf(target));
  return { ...fake, onSignIn, view, screenOf };
}

beforeEach(() => jest.useFakeTimers());
afterEach(() => jest.useRealTimers());

test("a short break is silent, a longer one is a spinner, a lasting one a sentence; each can be retried", async () => {
  const t = await show({ name: "connecting" });
  expect(screen.queryByLabelText("Reconnecting to Mac")).toBeNull();
  await act(async () => jest.advanceTimersByTime(2_500));
  expect(screen.getByLabelText("Reconnecting to Mac")).toBeOnTheScreen();
  expect(screen.queryByText("Try again")).toBeNull();
  // The next attempt is the same trouble, so the time goes on.
  await act(async () => t.enter({ name: "retrying", fault: { code: "TRANSPORT_ERROR" } }));
  await act(async () => jest.advanceTimersByTime(7_500));
  expect(screen.queryByLabelText("Reconnecting to Mac")).toBeNull();
  expect(screen.getByText(/keeps trying/)).toBeOnTheScreen();
  await fireEvent.press(screen.getByText("Try again"));
  expect(t.restart).toHaveBeenCalledTimes(1);
  await act(async () => t.enter({ name: "connected" }));
  expect(screen.queryByLabelText("Reconnecting to Mac")).toBeNull();
});

test("a changed key is explained, with signing in again as the way out", async () => {
  const t = await show({ name: "stopped", fault: { code: "MACHINE_KEY_CHANGED" } });
  expect(screen.getByRole("alert")).toHaveTextContent("Mac's security key changed. Sign in again to pair this phone with it.");
  await fireEvent.press(screen.getByText("Sign in again"));
  expect(t.onSignIn).toHaveBeenCalledTimes(1);
});

test("without a direct route the person chooses between trying again and the relay", async () => {
  const t = await show({ name: "stopped", fault: { code: "DIRECT_ROUTE_UNAVAILABLE" } });
  await fireEvent.press(screen.getByText("Retry direct"));
  expect(t.restart).toHaveBeenCalledTimes(1);
  await fireEvent.press(screen.getByText("Use relay"));
  expect(t.preferences().transport).toBe("relay");
});

test("replacing a stored pairing is confirmed first", async () => {
  const alert = jest.spyOn(Alert, "alert").mockImplementation(() => {});
  const computer = { hostId: "h", machineId: "m", deviceToken: "d", hints: [] };
  const t = await show({ name: "stopped", fault: { code: "REPAIR_REQUIRED" } }, { kind: "paired", computer, name: "Mac" });
  await fireEvent.press(screen.getByText("Sign in again"));
  expect(t.onSignIn).not.toHaveBeenCalled();
  const buttons = alert.mock.calls[0]![2]!;
  buttons.find(({ style }) => style === "destructive")!.onPress!();
  expect(t.onSignIn).toHaveBeenCalledTimes(1);
});

test("leaving the screen releases the computer", async () => {
  const t = await show({ name: "connected" });
  await t.view.unmount();
  expect(t.release).toHaveBeenCalledTimes(1);
});

test("a record that changed while the screen is open reaches the connection", async () => {
  const computer = { hostId: "h", machineId: "m", deviceToken: "old", hints: [] };
  const t = await show({ name: "connected" }, { kind: "paired", computer, name: "Mac" });
  const next: Target = { kind: "paired", computer: { ...computer, deviceToken: "new" }, name: "Mac" };
  await t.view.rerender(t.screenOf(next));
  expect(t.update).toHaveBeenLastCalledWith(next);
  expect(t.release).not.toHaveBeenCalled();
});
