import { act, fireEvent, render, screen } from "@testing-library/react-native";

import { App } from "./App";
import { phoneData as mockData } from "./start/testing";
import { createMemoryThemeStorage as mockThemes } from "./ui";

const mockExtra = { internal: false };
let mockCoreFailure: string | null = null;
jest.mock("./start/startPhone", () => ({
  startPhone: async () => ({ state: "ready", phone: { data: mockData(), themes: mockThemes(), notices: [] } }),
}));
jest.mock("./coreStart", () => ({ get coreFailure() { return mockCoreFailure; } }));
jest.mock("expo-constants", () => ({ __esModule: true, default: { expoConfig: { get extra() { return mockExtra; } } } }));

// The list renders rows once the native side has reported its size.
async function open(internal: boolean) {
  mockExtra.internal = internal;
  await render(<App />);
  await act(async () => undefined);
}
async function layOutFacts() {
  await fireEvent(screen.getByTestId("facts"), "layout", { nativeEvent: { layout: { x: 0, y: 0, width: 390, height: 700 } } });
}

test("a phone without an account starts with the sign-in", async () => {
  await open(false);
  expect(screen.getByTestId("sign-in")).toBeOnTheScreen();
  expect(screen.queryByTestId("machines")).toBeNull();
});

test("an internal build leads to its version facts and the component gallery", async () => {
  await open(true);
  await fireEvent.press(screen.getByTestId("open-build-info"));
  await layOutFacts();
  expect(screen.getByText("JavaScript engine")).toBeOnTheScreen();
  await fireEvent.press(screen.getByTestId("open-gallery"));
  expect(await screen.findByTestId("page-buttons")).toBeOnTheScreen();
});

test("a store build has no way to them", async () => {
  await open(false);
  expect(screen.queryByTestId("open-build-info")).toBeNull();
});

test("a start without Rust says that connections cannot work, and why", async () => {
  mockCoreFailure = "TypeError: Rust could not start";
  await open(false);
  await layOutFacts();
  expect(screen.queryByText("JavaScript engine")).toBeNull();
  expect(screen.getByRole("alert")).toHaveTextContent("Connections are unavailable in this app. (TypeError: Rust could not start)");
  mockCoreFailure = null;
});

test("the sign-in shows no notice when nothing went wrong", async () => {
  await open(false);
  expect(screen.queryByRole("alert")).toBeNull();
});
