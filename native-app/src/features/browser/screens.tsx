import { createNativeStackNavigator } from "@react-navigation/native-stack";

import type { Target } from "../../connection/types";
import { strings } from "../../strings";
import { BrowserScreen } from "./BrowserScreen";
import type { BrowserPlace } from "./useBrowserTabs";

/**
 * The way in for other features: navigation.navigate("Browser", { computer, place }). Offer it
 * only while `useBrowserTabs(...).offered`.
 */
export type BrowserParams = {
  Browser: { computer: Target; place?: BrowserPlace; /** The tab to open first. */ browserId?: string };
};

const Stack = createNativeStackNavigator<BrowserParams>();

export const useBrowserScreens = () => <Stack.Screen name="Browser" component={BrowserScreen} options={{ title: strings.browser.title }} />;
