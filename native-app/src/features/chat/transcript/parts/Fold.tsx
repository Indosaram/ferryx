import type { ReactNode } from "react";
import { StyleSheet, View } from "react-native";

import { Icon, type IconName, space, Text, TOUCH, Touch } from "../../../../ui";
import { useFold } from "../context";

export type FoldProps = {
  /** Under which it is remembered whether it is open. */
  id: string;
  title: string;
  detail?: string;
  icon?: IconName;
  trailing?: ReactNode;
  automatic?: boolean;
  testID?: string;
  children: () => ReactNode;
};

/** One quiet line that opens what is behind it. */
export function Fold({ id, title, detail, icon, trailing, automatic = false, testID, children }: FoldProps) {
  const [open, toggle] = useFold(id, automatic);
  return (
    <View>
      <FoldLine {...{ title, detail, icon, trailing, testID, open }} onPress={toggle} />
      {open ? <View style={styles.body}>{children()}</View> : null}
    </View>
  );
}

export function FoldLine({ title, detail, icon, trailing, testID, open, onPress }: Omit<FoldProps, "id" | "children" | "automatic"> & { open: boolean; onPress: () => void }) {
  return (
    <Touch testID={testID} accessibilityLabel={[title, detail].filter(Boolean).join(" ")} accessibilityState={{ expanded: open }} onPress={onPress} style={styles.line}>
      {icon ? <Icon name={icon} size={16} color="textSecondary" /> : null}
      <Text variant="secondary" color="textSecondary" numberOfLines={1} style={styles.title}>
        {title}
        {detail ? <Text variant="mono" color="textTertiary">{`  ${detail}`}</Text> : null}
      </Text>
      {trailing}
      <Icon name={open ? "collapse" : "expand"} size={16} color="textTertiary" />
    </Touch>
  );
}

const styles = StyleSheet.create({
  line: { flexDirection: "row", alignItems: "center", gap: space.s, minHeight: TOUCH },
  title: { flex: 1 },
  body: { gap: space.s, paddingBottom: space.s },
});
