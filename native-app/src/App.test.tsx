import { fireEvent, render, screen } from "@testing-library/react-native";

import { App } from "./App";

test("the app opens on the home screen", async () => {
  await render(<App />);
  // The list renders rows once the native side has reported its size.
  const layout = { x: 0, y: 0, width: 390, height: 700 };
  await fireEvent(screen.getByTestId("facts"), "layout", { nativeEvent: { layout } });
  expect(screen.getByText("JavaScript engine")).toBeOnTheScreen();
});
