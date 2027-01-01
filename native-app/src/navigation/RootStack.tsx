import { createNativeStackNavigator } from "@react-navigation/native-stack";

import { type BrowserParams, useBrowserScreens } from "../features/browser/screens";
import { type FilesParams, useFileScreens } from "../features/files/screens";
import { type PreviewParams, usePreviewScreens } from "../features/preview/screens";
import { internalBuild } from "../internalBuild";
import { HomeScreen } from "../screens/HomeScreen";
import { useStackOptions } from "../ui";
import { type GalleryParams, useGalleryScreens } from "../ui/gallery/screens";

export type RootStackParamList = GalleryParams &
  FilesParams &
  PreviewParams &
  BrowserParams & {
    Home: undefined;
  };

const Stack = createNativeStackNavigator<RootStackParamList>();

export function RootStack() {
  const gallery = useGalleryScreens();
  const files = useFileScreens();
  const preview = usePreviewScreens();
  const browser = useBrowserScreens();
  return (
    <Stack.Navigator screenOptions={useStackOptions()}>
      <Stack.Screen name="Home" component={HomeScreen} options={{ title: "Ferryx" }} />
      {files}
      {preview}
      {browser}
      {internalBuild() ? gallery : null}
    </Stack.Navigator>
  );
}
