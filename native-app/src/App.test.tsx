import { fireEvent, render, screen } from "@testing-library/react-native";
import Constants from "expo-constants";

import { App } from "./App";

// The list renders rows once the native side has reported its size.
async function open(internal: boolean) {
  jest.replaceProperty(Constants, "expoConfig", { name: "Ferryx", slug: "ferryx", extra: { internal } });
  await render(<App />);
  const layout = { x: 0, y: 0, width: 390, height: 700 };
  await fireEvent(screen.getByTestId("facts"), "layout", { nativeEvent: { layout } });
}

afterEach(() => jest.restoreAllMocks());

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
