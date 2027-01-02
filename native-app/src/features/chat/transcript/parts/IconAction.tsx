import { StyleSheet } from "react-native";

import { Icon, type IconName, TOUCH, Touch } from "../../../../ui";

/** A quiet icon at the edge of a message part. Its touch area is larger than it looks. */
export function IconAction({ icon, label, onPress, disabled = false, selected, testID }: { icon: IconName; label: string; onPress: () => void; disabled?: boolean; selected?: boolean; testID?: string }) {
  return (
    <Touch testID={testID} accessibilityLabel={label} accessibilityState={{ disabled, selected }} disabled={disabled} feedback="dim" onPress={onPress} style={styles.action}>
      <Icon name={icon} size={18} color={disabled ? "textTertiary" : "textSecondary"} />
    </Touch>
  );
}

const styles = StyleSheet.create({ action: { minWidth: TOUCH, minHeight: TOUCH, alignItems: "center", justifyContent: "center" } });
