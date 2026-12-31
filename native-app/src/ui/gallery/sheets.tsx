import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { StyleSheet, View } from "react-native";

import { Button, List, Row, Sheet, space, Text, TextField } from "..";
import type { GalleryParams } from "./GalleryApp";

export function FitSheet({ navigation }: NativeStackScreenProps<GalleryParams, "FitSheet">) {
  return (
    <Sheet title="세션을 닫을까요?" onClose={navigation.goBack}>
      <View style={styles.body}>
        <Text color="textSecondary">실행 중인 에이전트가 멈춥니다. 저장된 파일은 그대로 남습니다.</Text>
        <Button wide kind="destructive" label="Close session" onPress={navigation.goBack} />
        <Button wide label="Keep it open" onPress={navigation.goBack} />
      </View>
    </Sheet>
  );
}

const computers = Array.from({ length: 40 }, (_, index) => `Computer ${index + 1}`);

export function DetentSheet({ navigation }: NativeStackScreenProps<GalleryParams, "DetentSheet">) {
  return (
    <Sheet title="Choose a computer" scrolls onClose={navigation.goBack}>
      <List
        testID="sheet-list"
        data={computers}
        keyOf={name => name}
        estimatedItemSize={56}
        renderItem={name => <Row icon="computer" title={name} onPress={navigation.goBack} />}
      />
    </Sheet>
  );
}

export function FieldSheet({ navigation }: NativeStackScreenProps<GalleryParams, "FieldSheet">) {
  return (
    <Sheet title="Rename session" onClose={navigation.goBack}>
      <View style={styles.form}>
        <TextField testID="sheet-input" label="Name" defaultValue="모바일 화면 정리" autoFocus returnKeyType="done" onSubmitEditing={navigation.goBack} />
        <View style={styles.save}>
          <Button wide kind="primary" label="Save" onPress={navigation.goBack} />
        </View>
      </View>
    </Sheet>
  );
}

const styles = StyleSheet.create({
  body: { paddingHorizontal: space.l, gap: space.m },
  form: { gap: space.l },
  save: { paddingHorizontal: space.l },
});
