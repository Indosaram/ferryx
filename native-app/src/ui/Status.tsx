import { StyleSheet, View } from "react-native";

import { Icon } from "./Icon";
import type { IconName } from "./icons";
import { Text } from "./Text";
import type { ColorName } from "./theme/palette";
import { space } from "./tokens";

const KINDS = {
  working: { icon: "refresh", color: "working" },
  waiting: { icon: "question", color: "warning" },
  done: { icon: "check", color: "success" },
  failed: { icon: "error", color: "danger" },
  offline: { icon: "offline", color: "textSecondary" },
} as const satisfies Record<string, { icon: IconName; color: ColorName }>;

export type StatusProps = { kind: keyof typeof KINDS; label: string };

/** The state of a session or a computer: a glyph and a word, so color is never the only sign. */
export function Status({ kind, label }: StatusProps) {
  const { icon, color } = KINDS[kind];
  return (
    <View style={styles.row}>
      <Icon name={icon} size={14} color={color} />
      <Text variant="caption" color={color}>
        {label}
      </Text>
    </View>
  );
}

const styles = StyleSheet.create({ row: { flexDirection: "row", alignItems: "center", gap: space.xs } });
