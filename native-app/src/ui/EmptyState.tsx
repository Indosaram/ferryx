import { StyleSheet, View } from "react-native";

import { Button } from "./Button";
import { Text } from "./Text";
import { space } from "./tokens";

export type EmptyStateProps = {
  title: string;
  message?: string;
  /** What to do next. */
  action?: { label: string; onPress: () => void };
};

export function EmptyState({ title, message, action }: EmptyStateProps) {
  return (
    <View style={styles.empty}>
      <Text variant="headline" accessibilityRole="header" style={styles.centered}>
        {title}
      </Text>
      {message !== undefined ? (
        <Text variant="secondary" color="textSecondary" style={styles.centered}>
          {message}
        </Text>
      ) : null}
      {action ? (
        <View style={styles.action}>
          <Button kind="primary" label={action.label} onPress={action.onPress} />
        </View>
      ) : null}
    </View>
  );
}

const styles = StyleSheet.create({
  empty: { flexGrow: 1, alignItems: "center", justifyContent: "center", gap: space.s, paddingHorizontal: space.xxl, paddingVertical: space.xxl * 2 },
  centered: { textAlign: "center" },
  action: { paddingTop: space.m },
});
