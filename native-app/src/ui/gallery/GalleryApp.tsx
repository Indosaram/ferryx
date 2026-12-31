import { NavigationContainer, type InitialState } from "@react-navigation/native";
import { createNativeStackNavigator, type NativeStackScreenProps } from "@react-navigation/native-stack";
import { StatusBar } from "expo-status-bar";
import { StyleSheet } from "react-native";
import { GestureHandlerRootView } from "react-native-gesture-handler";
import { KeyboardProvider } from "react-native-keyboard-controller";

import {
  createMemoryThemeStorage,
  headerActions,
  largeTitle,
  navigationTheme,
  Row,
  RowGroup,
  Screen,
  ThemeProvider,
  useSheetOptions,
  useStackOptions,
  useTheme,
} from "..";
import { DetentSheet, FieldSheet, FitSheet } from "./sheets";
import { type PageName, pages } from "./pages";

export type GalleryParams = {
  Gallery: undefined;
  Page: { page: PageName };
  FitSheet: undefined;
  DetentSheet: undefined;
  FieldSheet: undefined;
};

const Stack = createNativeStackNavigator<GalleryParams>();
const storage = createMemoryThemeStorage();

function openOn(page: PageName): InitialState {
  return { routes: [{ name: "Gallery" }, { name: "Page", params: { page } }] };
}

/** Every component in every state. Not part of the app: register it as the root component to look at it. */
export function GalleryApp({ page }: { page?: PageName }) {
  return (
    <GestureHandlerRootView style={styles.root}>
      <KeyboardProvider>
        <ThemeProvider storage={storage}>
          <GalleryNavigation page={page} />
        </ThemeProvider>
      </KeyboardProvider>
    </GestureHandlerRootView>
  );
}

function GalleryNavigation({ page }: { page?: PageName }) {
  const theme = useTheme();
  const sheet = useSheetOptions();
  const mode = headerActions([
    {
      icon: "palette",
      label: "Appearance",
      menu: (["system", "light", "dark"] as const).map(value => ({
        label: { system: "System", light: "Light", dark: "Dark" }[value],
        selected: theme.mode === value,
        onSelect: () => theme.setMode(value),
      })),
    },
  ]);
  return (
    <NavigationContainer theme={navigationTheme(theme)} initialState={page && openOn(page)}>
      <Stack.Navigator screenOptions={useStackOptions()}>
        <Stack.Screen name="Gallery" component={Home} options={{ ...largeTitle, ...mode }} />
        <Stack.Screen name="Page" component={Page} options={({ route }) => ({ title: pages[route.params.page].title, ...mode })} />
        <Stack.Screen name="FitSheet" component={FitSheet} options={sheet()} />
        <Stack.Screen name="DetentSheet" component={DetentSheet} options={sheet({ detents: [0.5, 1] })} />
        <Stack.Screen name="FieldSheet" component={FieldSheet} options={sheet()} />
      </Stack.Navigator>
      <StatusBar style={theme.scheme === "dark" ? "light" : "dark"} />
    </NavigationContainer>
  );
}

function Home({ navigation }: NativeStackScreenProps<GalleryParams, "Gallery">) {
  return (
    <Screen testID="gallery">
      <RowGroup>
        {(Object.keys(pages) as PageName[]).map(page => (
          <Row
            key={page}
            testID={`page-${page}`}
            icon={pages[page].icon}
            title={pages[page].title}
            opens
            onPress={() => navigation.navigate("Page", { page })}
          />
        ))}
      </RowGroup>
    </Screen>
  );
}

function Page({ route }: NativeStackScreenProps<GalleryParams, "Page">) {
  const { Content, scrolls } = pages[route.params.page];
  return scrolls ? (
    <Content />
  ) : (
    <Screen testID={`content-${route.params.page}`}>
      <Content />
    </Screen>
  );
}

const styles = StyleSheet.create({ root: { flex: 1 } });
