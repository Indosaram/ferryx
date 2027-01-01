import { act, fireEvent, render, screen } from "@testing-library/react-native";
import { Alert, AppState, type AppStateStatus } from "react-native";

import type { MigrationChoice, MigrationNotice } from "../../modules/ferryx-migration";
import { App } from "../App";
import { strings } from "../strings";
import { createMemoryThemeStorage } from "../ui";
import type { Started } from "./startPhone";
import { phoneData } from "./testing";

const mockStart = jest.fn<Promise<Started>, [MigrationChoice | undefined]>();
jest.mock("./startPhone", () => ({ startPhone: (choice?: MigrationChoice) => mockStart(choice) }));
jest.mock("../coreStart", () => ({ coreFailure: null }));

const ready = (notices: string[] = [], data = phoneData()): Started => ({
  state: "ready", phone: { data, themes: createMemoryThemeStorage(), notices },
});
const blocked = (notice: MigrationNotice, choices: MigrationChoice[] = []): Started => ({ state: "blocked", notice, choices });
const { notices, retry, choice: wordsOf, loading } = strings.migration;
const fresh: MigrationChoice = { kind: "fresh" };
const older: MigrationChoice = { kind: "older", missing: [], pictures: [] };
const without: MigrationChoice = { kind: "without", missing: [], pictures: ["dusk.png"] };

async function open() {
  await render(<App />);
  await act(async () => jest.advanceTimersByTimeAsync(0));
}
async function home() {
  const layout = { x: 0, y: 0, width: 390, height: 700 };
  await fireEvent(screen.getByTestId("facts"), "layout", { nativeEvent: { layout } });
}

beforeEach(() => {
  jest.useFakeTimers();
  mockStart.mockReset();
  AppState.currentState = "active";
});
afterEach(() => {
  jest.useRealTimers();
  jest.restoreAllMocks();
});

test("the first screen waits for the phone's data and shows after a second that it loads", async () => {
  let finish!: (started: Started) => void;
  mockStart.mockReturnValue(new Promise((resolve) => (finish = resolve)));
  await open();
  expect(screen.queryByTestId("facts")).toBeNull();
  await act(async () => jest.advanceTimersByTimeAsync(999));
  expect(screen.queryByLabelText(loading)).toBeNull();
  await act(async () => jest.advanceTimersByTimeAsync(1));
  expect(screen.getByLabelText(loading)).toBeOnTheScreen();
  await act(async () => finish(ready()));
  expect(screen.getByTestId("facts")).toBeOnTheScreen();
  expect(screen.queryByTestId("start")).toBeNull();
});

test("a start without an answer ends in a notice, and trying again waits for that same start", async () => {
  let finish!: (started: Started) => void;
  mockStart.mockReturnValue(new Promise((resolve) => (finish = resolve)));
  await open();
  await act(async () => jest.advanceTimersByTimeAsync(29_999));
  expect(screen.getByLabelText(loading)).toBeOnTheScreen();
  await act(async () => jest.advanceTimersByTimeAsync(1));
  expect(screen.getByRole("alert")).toHaveTextContent(notices.noAnswer);
  await fireEvent.press(screen.getByText(retry));
  expect(screen.getByLabelText(loading)).toBeOnTheScreen();
  await act(async () => jest.advanceTimersByTimeAsync(30_000));
  expect(screen.getByRole("alert")).toHaveTextContent(notices.noAnswer);
  expect(mockStart).toHaveBeenCalledTimes(1);
  await act(async () => finish(ready()));
  expect(screen.getByTestId("facts")).toBeOnTheScreen();
});

test("what could not be carried over is said on the first screen", async () => {
  mockStart.mockResolvedValue(ready([notices.signInAgain]));
  await open();
  await home();
  expect(screen.getByRole("alert")).toHaveTextContent(notices.signInAgain);
});

test("a key that cannot be used yet is said, tried again, and no longer said once it can", async () => {
  let identity: "importing" | "ready" = "importing";
  let tell = () => {};
  const retryIdentity = jest.fn(async () => {});
  const data = phoneData({
    attachIdentity: () => identity,
    retryIdentity,
    subscribe: (listener) => {
      const before = tell;
      tell = () => (before(), listener());
      return () => {};
    },
  });
  mockStart.mockResolvedValue(ready([], data));
  const back: ((state: AppStateStatus) => void)[] = [];
  jest.spyOn(AppState, "addEventListener").mockImplementation((_, listener) => {
    back.push(listener);
    return { remove: () => back.splice(back.indexOf(listener), 1) } as never;
  });
  await open();
  await home();
  expect(screen.getByRole("alert")).toHaveTextContent(strings.migration.keyMissing);
  await act(async () => jest.advanceTimersByTimeAsync(5_000));
  expect(retryIdentity).toHaveBeenCalledTimes(1);
  await act(async () => jest.advanceTimersByTimeAsync(10_000));
  expect(retryIdentity).toHaveBeenCalledTimes(2);
  retryIdentity.mockImplementation(async () => {
    identity = "ready";
    tell();
  });
  await act(async () => back.slice().forEach((listener) => listener("active")));
  expect(retryIdentity).toHaveBeenCalledTimes(3);
  expect(screen.queryByRole("alert")).toBeNull();
  await act(async () => jest.advanceTimersByTimeAsync(600_000));
  expect(retryIdentity).toHaveBeenCalledTimes(3);
});

test("a session that the service ended is said on the first screen", async () => {
  mockStart.mockResolvedValue(ready([], phoneData({ sessionExpired: () => true })));
  await open();
  await home();
  expect(screen.getByRole("alert")).toHaveTextContent(strings.connection.signedOut);
});

test.each<MigrationNotice>(["oldDataUnread", "newerVersion", "locked", "storageFailed"])("%s is explained, with a way to try again", async (notice) => {
  mockStart.mockResolvedValueOnce(blocked(notice)).mockResolvedValueOnce(ready());
  await open();
  expect(screen.getByRole("alert")).toHaveTextContent(notices[notice]);
  await fireEvent.press(screen.getByText(retry));
  expect(mockStart).toHaveBeenLastCalledWith(undefined);
  expect(screen.getByTestId("facts")).toBeOnTheScreen();
});

test.each([fresh, older])("a choice says what is lost and goes into the next try; $kind is asked for twice", async (final) => {
  mockStart.mockResolvedValue(blocked("oldDataUnread", [without, final]));
  const asked = jest.spyOn(Alert, "alert").mockImplementation(() => undefined);
  await open();
  expect(screen.getByText(wordsOf(without).loses)).toBeOnTheScreen();
  await fireEvent.press(screen.getByText(wordsOf(without).label));
  expect(mockStart).toHaveBeenLastCalledWith(without);
  await fireEvent.press(screen.getByText(wordsOf(final).label));
  expect(mockStart).toHaveBeenCalledTimes(2);
  await act(async () => asked.mock.calls[0]![2]!.find(({ style }) => style === "destructive")!.onPress!());
  expect(mockStart).toHaveBeenLastCalledWith(final);
});

test.each<MigrationNotice>(["background", "locked"])("after %s it goes on by itself when the app is in front", async (notice) => {
  const listeners = new Set<(state: AppStateStatus) => void>();
  jest.spyOn(AppState, "addEventListener").mockImplementation((_, listener) => {
    listeners.add(listener as (state: AppStateStatus) => void);
    return { remove: () => listeners.delete(listener as (state: AppStateStatus) => void) };
  });
  AppState.currentState = "background";
  let finish!: (started: Started) => void;
  mockStart.mockResolvedValueOnce(blocked(notice)).mockReturnValueOnce(new Promise((resolve) => (finish = resolve)));
  await open();
  await act(async () => jest.advanceTimersByTimeAsync(5_000));
  expect(mockStart).toHaveBeenCalledTimes(1);
  AppState.currentState = "active";
  await act(async () => [...listeners].forEach((listener) => listener("active")));
  // This start shows that it loads too.
  await act(async () => jest.advanceTimersByTimeAsync(1_000));
  expect(screen.getByLabelText(loading)).toBeOnTheScreen();
  await act(async () => finish(ready()));
  expect(screen.getByTestId("facts")).toBeOnTheScreen();
});
