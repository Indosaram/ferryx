import type { ReactElement, ReactNode } from "react";
import { Platform, StyleSheet, useWindowDimensions, View } from "react-native";

import { Icon } from "./Icon";
import type { IconName } from "./icons";
import { Menu } from "./Menu";
import type { MenuAction } from "./menuTypes";
import { Status, type StatusProps } from "./Status";
import { Switch } from "./Switch";
import { Text } from "./Text";
import { useTheme } from "./theme/ThemeProvider";
import { LARGE_TEXT, radius, space } from "./tokens";
import { Touch } from "./Touch";

export type RowProps = {
  title: string;
  /** One quiet line above the title, such as the project of a session. */
  overline?: string;
  /** Up to two quiet lines below it. */
  detail?: string;
  icon?: IconName;
  /** In place of the icon, such as the mark of an agent. */
  leading?: ReactElement;
  /** Short text at the trailing edge: a time or a current setting. */
  value?: string;
  status?: StatusProps;
  onPress?: () => void;
  /** Pressing opens another screen: iOS marks that with a chevron. */
  opens?: boolean;
  /** Set on every row of a choice: the chosen one gets a check mark. */
  selected?: boolean;
  destructive?: boolean;
  disabled?: boolean;
  /** Looks disabled but still says on a press why it cannot be used. */
  dimmed?: boolean;
  /** Opens on a long press. Offer the same actions somewhere visible too. */
  menu?: readonly MenuAction[];
  /** Opens on a press, in place of `onPress`. */
  choices?: readonly MenuAction[];
  testID?: string;
};

/** One line of a list. With large text its trailing part moves below the title instead of squeezing it. */
export function Row({ menu, choices, ...props }: RowProps) {
  if (props.disabled) return <RowBody {...props} />;
  if (choices) return <Menu actions={choices}>{open => <RowBody {...props} onPress={open ?? undefined} inMenu={!open} />}</Menu>;
  if (!menu) return <RowBody {...props} />;
  return (
    <Menu actions={menu} onLongPress>
      {open => <RowBody {...props} onLongPress={open ?? undefined} />}
    </Menu>
  );
}

function RowBody({
  title,
  overline,
  detail,
  icon,
  leading,
  value,
  status,
  onPress,
  onLongPress,
  opens = false,
  selected,
  destructive = false,
  disabled = false,
  dimmed = false,
  inMenu = false,
  testID,
}: Omit<RowProps, "menu" | "choices"> & { onLongPress?: () => void; inMenu?: boolean }) {
  const ink = destructive ? "danger" : "text";
  const trailing =
    value !== undefined || status ? (
      <>
        {value !== undefined ? (
          <Text variant="secondary" color="textSecondary" style={styles.value}>
            {value}
          </Text>
        ) : null}
        {status ? <Status {...status} /> : null}
      </>
    ) : null;
  const content = (
    <>
      <RowContent icon={icon} leading={leading} ink={ink} trailing={trailing}>
        {overline !== undefined ? (
          <Text variant="caption" color="textSecondary" numberOfLines={1}>
            {overline}
          </Text>
        ) : null}
        <Text color={ink}>{title}</Text>
        {detail !== undefined ? (
          <Text variant="secondary" color="textSecondary">
            {detail}
          </Text>
        ) : null}
      </RowContent>
      {selected ? <Icon name="check" size={20} color="link" /> : null}
      {opens && Platform.OS === "ios" ? <Icon name="chevron" size={14} color="textTertiary" /> : null}
    </>
  );
  const look = [styles.row, (disabled || dimmed) && styles.disabled];
  // The system opens the menu: the row must leave it the press.
  if (inMenu) return <View testID={testID} accessible accessibilityRole="button" accessibilityState={{ disabled }} style={look}>{content}</View>;
  return (
    <Touch
      testID={testID}
      accessibilityRole={onPress ? (selected === undefined ? "button" : "radio") : "none"}
      accessibilityState={{ disabled, ...(selected === undefined ? {} : { checked: selected }) }}
      disabled={disabled || (!onPress && !onLongPress)}
      onPress={onPress}
      onLongPress={onLongPress}
      style={look}
    >
      {content}
    </Touch>
  );
}

export type SwitchRowProps = Pick<RowProps, "title" | "detail" | "icon" | "disabled" | "testID"> & {
  on: boolean;
  onChange: (on: boolean) => void;
};

/** A setting that is on or off. The whole row is one switch to a screen reader. */
export function SwitchRow({ title, detail, icon, disabled = false, on, onChange, testID }: SwitchRowProps) {
  return (
    <Touch
      testID={testID}
      accessibilityRole="switch"
      accessibilityLabel={detail === undefined ? title : `${title}, ${detail}`}
      accessibilityState={{ checked: on, disabled }}
      disabled={disabled}
      onPress={() => onChange(!on)}
      style={[styles.row, disabled && styles.disabled]}
    >
      <RowContent icon={icon} ink="text">
        <Text>{title}</Text>
        {detail !== undefined ? (
          <Text variant="secondary" color="textSecondary">
            {detail}
          </Text>
        ) : null}
      </RowContent>
      <Switch on={on} onChange={onChange} disabled={disabled} />
    </Touch>
  );
}

function RowContent({ icon, leading, ink, trailing, children }: { icon?: IconName; leading?: ReactElement; ink: "text" | "danger"; trailing?: ReactNode; children: ReactNode }) {
  const stacked = useWindowDimensions().fontScale >= LARGE_TEXT;
  return (
    <>
      {leading ?? (icon ? <Icon name={icon} color={ink === "text" ? "textSecondary" : ink} /> : null)}
      <View style={[styles.content, stacked ? styles.stacked : styles.beside]}>
        <View style={[styles.words, !stacked && styles.fill]}>{children}</View>
        {trailing ? <View style={[styles.trailing, !stacked && styles.end]}>{trailing}</View> : null}
      </View>
    </>
  );
}

export type RowGroupProps = { title?: string; footer?: string; children: ReactNode[] | ReactNode };

/** Rows that belong together: an inset card on iOS, a flat run of full-width rows on Android. */
export function RowGroup({ title, footer, children }: RowGroupProps) {
  const { colors } = useTheme();
  const rows = (Array.isArray(children) ? children.flat() : [children]).filter(row => row !== null && row !== false && row !== undefined);
  return (
    <View style={styles.group}>
      {title !== undefined ? (
        <Text variant="caption" color="textSecondary" accessibilityRole="header" style={styles.groupTitle}>
          {title}
        </Text>
      ) : null}
      <View style={Platform.OS === "ios" && [styles.card, { backgroundColor: colors.surface }]}>
        {rows.map((row, index) => (
          <View key={index}>
            {index > 0 && Platform.OS === "ios" ? <View style={[styles.separator, { backgroundColor: colors.border }]} /> : null}
            {row}
          </View>
        ))}
      </View>
      {footer !== undefined ? (
        <Text variant="caption" color="textSecondary" style={styles.groupFooter}>
          {footer}
        </Text>
      ) : null}
    </View>
  );
}

const styles = StyleSheet.create({
  row: {
    minHeight: Platform.OS === "ios" ? 48 : 56,
    paddingHorizontal: space.l,
    paddingVertical: Platform.OS === "ios" ? 11 : space.m,
    flexDirection: "row",
    alignItems: "center",
    gap: space.m,
  },
  disabled: { opacity: 0.45 },
  content: { flex: 1, gap: space.xs },
  beside: { flexDirection: "row", alignItems: "center", gap: space.m },
  stacked: { flexDirection: "column" },
  words: { gap: 2 },
  fill: { flex: 1 },
  trailing: { gap: 2 },
  end: { alignItems: "flex-end", maxWidth: "45%" },
  value: { fontVariant: ["tabular-nums"] },
  group: { marginBottom: space.xl },
  groupTitle: { paddingHorizontal: Platform.OS === "ios" ? space.xl + space.s : space.l, paddingBottom: space.s, fontWeight: "600" },
  groupFooter: { paddingHorizontal: Platform.OS === "ios" ? space.xl + space.s : space.l, paddingTop: space.s },
  card: { marginHorizontal: space.l, borderRadius: radius.card, overflow: "hidden" },
  separator: { height: StyleSheet.hairlineWidth, marginLeft: space.l },
});
