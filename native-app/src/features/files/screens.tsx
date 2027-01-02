import { createNativeStackNavigator, type NativeStackScreenProps } from "@react-navigation/native-stack";
import { useState } from "react";
import { ScrollView, StyleSheet, View } from "react-native";

import { strings } from "../../strings";
import { Button, List, Row, Sheet, space, Text, TextField, useSheetOptions } from "../../ui";
import { FileViewerScreen } from "./FileViewerScreen";
import type { Heading, PageCommand } from "./protocol";
import type { FileTarget } from "./useFile";

/** `FileViewer` is the way in for other features: navigation.navigate("FileViewer", { computer, place, path }). */
export type FilesParams = {
  /** `jump` is set by the sheets below; its number makes the same jump count twice. */
  FileViewer: FileTarget & { jump?: { to: PageCommand; at: number } };
  FileOutline: { headings: Heading[] };
  FilePage: { number: number; count: number };
  FileCell: { value: string; row: number; column: number };
};

const Stack = createNativeStackNavigator<FilesParams>();
const say = strings.files;

export function useFileScreens() {
  const sheet = useSheetOptions();
  return (
    <Stack.Group>
      <Stack.Screen name="FileViewer" component={FileViewerScreen} />
      <Stack.Screen name="FileOutline" component={FileOutline} options={sheet({ detents: [0.5, 1] })} />
      <Stack.Screen name="FilePage" component={FilePage} options={sheet()} />
      <Stack.Screen name="FileCell" component={FileCell} options={sheet({ detents: [0.5, 1] })} />
    </Stack.Group>
  );
}

let jumps = 0;
/** Goes back to the viewer below the sheet and moves it. */
const jumpTo = (navigation: Pick<NativeStackScreenProps<FilesParams>["navigation"], "popTo">, to: PageCommand) =>
  navigation.popTo("FileViewer", { jump: { to, at: (jumps += 1) } } as FilesParams["FileViewer"], { merge: true });

function FileOutline({ route, navigation }: NativeStackScreenProps<FilesParams, "FileOutline">) {
  return (
    <Sheet title={say.contents} scrolls onClose={navigation.goBack}>
      <List
        testID="outline"
        data={route.params.headings}
        keyOf={(heading) => heading.id}
        estimatedItemSize={52}
        renderItem={(heading) => (
          <View style={{ paddingLeft: Math.min(heading.level - 1, 4) * space.l }}>
            <Row title={heading.text} onPress={() => jumpTo(navigation, { do: "jump", id: heading.id })} />
          </View>
        )}
      />
    </Sheet>
  );
}

function FilePage({ route, navigation }: NativeStackScreenProps<FilesParams, "FilePage">) {
  const { number, count } = route.params;
  const [text, setText] = useState(String(number));
  const wanted = Number(text);
  const valid = Number.isInteger(wanted) && wanted >= 1 && wanted <= count;
  const go = () => valid && jumpTo(navigation, { do: "page", number: wanted });
  return (
    <Sheet title={say.goToPage} onClose={navigation.goBack}>
      <View style={styles.form}>
        <TextField testID="page-number" label={say.pageNumber(count)} keyboardType="number-pad" value={text} onChangeText={setText} selectTextOnFocus autoFocus returnKeyType="go" onSubmitEditing={go} />
        <View style={styles.button}>
          <Button testID="page-go" wide kind="primary" label={say.go} disabled={!valid} onPress={go} />
        </View>
      </View>
    </Sheet>
  );
}

function FileCell({ route, navigation }: NativeStackScreenProps<FilesParams, "FileCell">) {
  const { value, row, column } = route.params;
  return (
    <Sheet title={say.cell(row, column)} scrolls onClose={navigation.goBack}>
      <ScrollView contentContainerStyle={styles.cell}>
        <Text testID="cell-value" selectable>
          {value}
        </Text>
      </ScrollView>
    </Sheet>
  );
}

const styles = StyleSheet.create({
  form: { gap: space.l },
  button: { paddingHorizontal: space.l },
  cell: { padding: space.l },
});
