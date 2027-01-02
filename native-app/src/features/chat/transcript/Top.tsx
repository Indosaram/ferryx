import { ScrollView, StyleSheet, View } from "react-native";

import { strings } from "../../../strings";
import { Icon, IconButton, type IconName, radius, space, Text, TOUCH, Touch, useTheme } from "../../../ui";

export type TopProps = {
  branch: string | null;
  pullRequest: { readonly prNumber: number; readonly state: string; readonly url: string } | null;
  onPullRequest: (url: string) => void;
  onOptions: () => void;
};

/** Where the chat works, and its options. */
export function Top({ branch, pullRequest, onPullRequest, onOptions }: TopProps) {
  return (
    <View style={styles.top}>
      <ScrollView horizontal showsHorizontalScrollIndicator={false} style={styles.fill} contentContainerStyle={styles.chips}>
        {branch ? <Chip testID="branch-chip" icon="branch" label={branch} /> : null}
        {pullRequest ? <Chip testID="pull-request-chip" icon="link" label={strings.chat.pullRequest(pullRequest.prNumber)} onPress={() => onPullRequest(pullRequest.url)} /> : null}
      </ScrollView>
      <IconButton testID="chat-more" icon="filter" label={strings.chat.menu.title} onPress={onOptions} />
    </View>
  );
}

function Chip({ icon, label, onPress, testID }: { icon: IconName; label: string; onPress?: () => void; testID: string }) {
  const { colors } = useTheme();
  const inside = (
    <View style={[styles.chip, { backgroundColor: colors.surface }]}>
      <Icon name={icon} size={14} color="textSecondary" />
      <Text variant="caption" color={onPress ? "link" : "textSecondary"} numberOfLines={1}>{label}</Text>
    </View>
  );
  return onPress ? <Touch testID={testID} accessibilityRole="link" accessibilityLabel={label} feedback="dim" onPress={onPress} style={styles.touch}>{inside}</Touch> : <View testID={testID} style={styles.touch}>{inside}</View>;
}

const styles = StyleSheet.create({
  top: { flexDirection: "row", alignItems: "center" },
  fill: { flex: 1 },
  chips: { alignItems: "center", gap: space.s, paddingLeft: space.l },
  touch: { minHeight: TOUCH, justifyContent: "center" },
  chip: { flexDirection: "row", alignItems: "center", gap: space.xs, borderRadius: radius.control, paddingHorizontal: space.s, paddingVertical: space.xs, maxWidth: 240 },
});
