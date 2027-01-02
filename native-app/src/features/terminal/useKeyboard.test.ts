import { renderHook } from "@testing-library/react-native";
import { KeyboardController } from "react-native-keyboard-controller";

import { useKeyboard } from "./useKeyboard";

afterEach(() => jest.restoreAllMocks());

it("knows a keyboard that was there before the screen", async () => {
  jest.spyOn(KeyboardController, "isVisible").mockReturnValue(true);
  jest.spyOn(KeyboardController, "state").mockReturnValue({ ...KeyboardController.state(), height: 290 });
  const { result } = await renderHook(() => useKeyboard());
  expect(result.current).toEqual({ open: true, height: 290 });
});
