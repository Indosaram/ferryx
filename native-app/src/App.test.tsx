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
  const layout = { x: 0, y: 0, width: 390, height: 700 };
  await fireEvent(screen.getByTestId("facts"), "layout", { nativeEvent: { layout } });
}

test("the app opens on the home screen", async () => {
  await open(false);
  expect(screen.getByText("JavaScript engine")).toBeOnTheScreen();
});

test("an internal build opens the component gallery from the home screen", async () => {
  await open(true);
  await fireEvent.press(screen.getByTestId("open-gallery"));
  expect(await screen.findByTestId("page-buttons")).toBeOnTheScreen();
});

test("a store build has no way to the component gallery", async () => {
  await open(false);
  expect(screen.queryByTestId("open-gallery")).toBeNull();
});

test("the home screen says when connections cannot work, and why", async () => {
  mockCoreFailure = "TypeError: Rust could not start";
  await open(false);
  expect(screen.getByRole("alert")).toHaveTextContent("Connections are unavailable in this app. (TypeError: Rust could not start)");
  mockCoreFailure = null;
});

test("the home screen shows no notice when Rust started", async () => {
  await open(false);
  expect(screen.queryByRole("alert")).toBeNull();
});
