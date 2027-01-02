import { fireEvent, render, waitFor } from "@testing-library/react-native";
import { SafeAreaProvider } from "react-native-safe-area-context";

import { createMemoryThemeStorage, ThemeProvider } from "../../../ui";
import { UndoSendToast } from "../UndoSendToast";

const SAFE_AREA_METRICS = {
  frame: { x: 0, y: 0, width: 390, height: 844 },
  insets: { top: 0, left: 0, right: 0, bottom: 0 },
};

describe("UndoSendToast", () => {
  afterEach(() => {
    jest.useRealTimers();
  });

  it("keeps toast visible and shows error status when onUndo rejects", async () => {
    jest.useFakeTimers();
    const storage = createMemoryThemeStorage();
    const onUndo = jest.fn(async () => {
      throw new Error("network error");
    });

    const { getByTestId, getByText } = await render(
      <SafeAreaProvider initialMetrics={SAFE_AREA_METRICS}>
        <ThemeProvider storage={storage}>
          <UndoSendToast
            delaySeconds={10}
            onUndo={onUndo}
            onComplete={jest.fn()}
          />
        </ThemeProvider>
      </SafeAreaProvider>,
    );

    await fireEvent.press(getByTestId("undo-send-toast-undo"));

    await waitFor(() => {
      expect(getByText("Couldn't cancel send.")).toBeTruthy();
    });
    expect(getByTestId("undo-send-toast")).toBeTruthy();
  });

  it("keeps toast visible and reports error when onUndo returns tooLate", async () => {
    jest.useFakeTimers();
    const storage = createMemoryThemeStorage();
    const onUndo = jest.fn(async () => "tooLate" as const);

    const { getByTestId, getByText } = await render(
      <SafeAreaProvider initialMetrics={SAFE_AREA_METRICS}>
        <ThemeProvider storage={storage}>
          <UndoSendToast
            delaySeconds={10}
            onUndo={onUndo}
            onComplete={jest.fn()}
          />
        </ThemeProvider>
      </SafeAreaProvider>,
    );

    await fireEvent.press(getByTestId("undo-send-toast-undo"));

    await waitFor(() => {
      expect(getByText("Too late to cancel.")).toBeTruthy();
    });
    expect(getByTestId("undo-send-toast")).toBeTruthy();
  });
});
