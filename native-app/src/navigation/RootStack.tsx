import { createNativeStackNavigator } from "@react-navigation/native-stack";

import { internalBuild } from "../internalBuild";
import { HomeScreen } from "../screens/HomeScreen";
import { useStackOptions } from "../ui";
import { type GalleryParams, useGalleryScreens } from "../ui/gallery/screens";

export type RootStackParamList = GalleryParams & {
  Home: undefined;
};

const Stack = createNativeStackNavigator<RootStackParamList>();

export function RootStack() {
  const gallery = useGalleryScreens();
  return (
    <Stack.Navigator screenOptions={useStackOptions()}>
      <Stack.Screen name="Home" component={HomeScreen} options={{ title: "Ferryx" }} />
      {internalBuild() ? gallery : null}
    </Stack.Navigator>
  );
}
