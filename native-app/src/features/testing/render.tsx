import { render as renderAlone } from "@testing-library/react-native";
import type { ReactElement, ReactNode } from "react";
import { initialWindowMetrics, SafeAreaProvider } from "react-native-safe-area-context";

const SafeArea = ({ children }: { children: ReactNode }) => <SafeAreaProvider initialMetrics={initialWindowMetrics}>{children}</SafeAreaProvider>;

/** Lists and screens ask for the room around them, which the app gives at its root. */
export const render = (ui: ReactElement) => renderAlone(ui, { wrapper: SafeArea });
