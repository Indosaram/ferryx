import { createNativeStackNavigator } from "@react-navigation/native-stack";
import { View } from "react-native";

import { useStackOptions } from "../../ui";
import { type BrowserParams, useBrowserScreens } from "../browser/screens";
import { type FilesParams, useFileScreens } from "../files/screens";
import { type PreviewParams, usePreviewScreens } from "../preview/screens";

const Stack = createNativeStackNavigator<FilesParams & PreviewParams & BrowserParams & { Home: undefined }>();

/** The screens that only need a computer, without the account around them. */
export function ComputerStack() {
  const files = useFileScreens();
  const preview = usePreviewScreens();
  const browser = useBrowserScreens();
  return (
    <Stack.Navigator screenOptions={useStackOptions()}>
      <Stack.Screen name="Home" component={View} />
      {files}
      {preview}
      {browser}
    </Stack.Navigator>
  );
}
