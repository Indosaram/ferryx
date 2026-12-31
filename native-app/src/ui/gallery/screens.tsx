import { createNativeStackNavigator, type NativeStackScreenProps } from "@react-navigation/native-stack";

import { headerActions, largeTitle, Row, RowGroup, Screen, useSheetOptions, useTheme } from "..";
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

/** Every component in every state, as screens for the app's own stack. Internal builds only. */
export function useGalleryScreens() {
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
    <Stack.Group>
      <Stack.Screen name="Gallery" component={Home} options={{ title: "Gallery", ...largeTitle, ...mode }} />
      <Stack.Screen name="Page" component={Page} options={({ route }) => ({ title: pages[route.params.page].title, ...mode })} />
      <Stack.Screen name="FitSheet" component={FitSheet} options={sheet()} />
      <Stack.Screen name="DetentSheet" component={DetentSheet} options={sheet({ detents: [0.5, 1] })} />
      <Stack.Screen name="FieldSheet" component={FieldSheet} options={sheet()} />
    </Stack.Group>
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
