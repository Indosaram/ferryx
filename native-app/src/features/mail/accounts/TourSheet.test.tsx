import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { render, screen } from "@testing-library/react-native";
import type { ReactNode } from "react";
import { initialWindowMetrics, SafeAreaProvider } from "react-native-safe-area-context";

import { createMemoryThemeStorage, ThemeProvider } from "../../../ui";
import type { MailAccountParams } from "./screens";
import { TourSheet } from "./TourSheet";

const mockSetPreference = jest.fn<Promise<void>, [string, boolean]>();

jest.mock("../../account/AccountProvider", () => {
  const account = { data: { setPreference: (key: string, value: boolean) => mockSetPreference(key, value) } };
  return { useAccount: () => account };
});

const metrics = initialWindowMetrics ?? { frame: { x: 0, y: 0, width: 390, height: 844 }, insets: { top: 0, left: 0, right: 0, bottom: 0 } };
const Wrapper = ({ children }: { children: ReactNode }) => (
  <SafeAreaProvider initialMetrics={metrics}>
    <ThemeProvider storage={createMemoryThemeStorage()}>{children}</ThemeProvider>
  </SafeAreaProvider>
);

describe("TourSheet", () => {
  beforeEach(() => {
    mockSetPreference.mockReset();
    mockSetPreference.mockResolvedValue();
  });

  it("marks mailTourDone on mount before the sheet is dismissed", async () => {
    const props = {
      navigation: { goBack: jest.fn() },
      route: { key: "MailTour-1", name: "MailTour", params: undefined },
    } as unknown as NativeStackScreenProps<MailAccountParams, "MailTour">;

    const { unmount } = await render(<TourSheet {...props} />, { wrapper: Wrapper });

    expect(screen.getByTestId("mail-tour")).toBeOnTheScreen();
    expect(mockSetPreference).toHaveBeenCalledWith("mailTourDone", true);

    await unmount();
  });
});
