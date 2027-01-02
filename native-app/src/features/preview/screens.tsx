import { createNativeStackNavigator } from "@react-navigation/native-stack";

import type { Target } from "../../connection/types";
import { strings } from "../../strings";
import { DevPreviewScreen } from "./DevPreviewScreen";

/** The way in for other features: navigation.navigate("DevPreview", { computer, port }). */
export type PreviewParams = {
  DevPreview: { computer: Target; /** Filled in for the person; 5173 without it. */ port?: number };
};

const Stack = createNativeStackNavigator<PreviewParams>();

export const usePreviewScreens = () => (
  <Stack.Screen name="DevPreview" options={{ title: strings.preview.title }}>
    {(props) => <DevPreviewScreen {...props} />}
  </Stack.Screen>
);
