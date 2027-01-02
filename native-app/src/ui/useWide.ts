import { useWindowDimensions } from "react-native";

import { WIDE } from "./tokens";

/** Whether the window has room for a list beside its content. A phone on its side is wide but not high enough. */
export function useWide(): boolean {
  const { width, height } = useWindowDimensions();
  return width >= WIDE && height >= 500;
}
