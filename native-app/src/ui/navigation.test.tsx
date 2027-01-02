import { renderHook } from "@testing-library/react-native";
import type { ReactNode } from "react";
import { Platform, StyleSheet } from "react-native";

import { useStackOptions } from "./navigation";
import { createMemoryThemeStorage } from "./theme/storage";
import { ThemeProvider } from "./theme/ThemeProvider";

jest.mock("react-native/Libraries/Utilities/useWindowDimensions", () => ({ __esModule: true, default: jest.fn() }));
const dimensions = jest.requireMock<{ default: jest.Mock }>("react-native/Libraries/Utilities/useWindowDimensions").default;

const wrapper = ({ children }: { children: ReactNode }) => <ThemeProvider storage={createMemoryThemeStorage()}>{children}</ThemeProvider>;

async function drawnTitle(fontScale: number): Promise<number | undefined> {
  dimensions.mockReturnValue({ width: 400, height: 800, scale: 2, fontScale });
  const { result } = await renderHook(useStackOptions, { wrapper });
  const style = StyleSheet.flatten(result.current.headerTitleStyle);
  return typeof style?.fontSize === "number" ? style.fontSize * fontScale : undefined;
}

it("stops Android's header title from growing into the buttons at the largest text", async () => {
  const platform = jest.replaceProperty(Platform, "OS", "android");
  expect(await drawnTitle(1)).toBeUndefined();
  expect(await drawnTitle(2)).toBeCloseTo(26);
  platform.restore();
});

it("leaves the header title to iOS, which sizes it itself", async () => {
  const platform = jest.replaceProperty(Platform, "OS", "ios");
  expect(await drawnTitle(2)).toBeUndefined();
  platform.restore();
});
