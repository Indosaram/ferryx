import { memo } from "react";
import { StyleSheet, View } from "react-native";

import { Icon, type IconName, MenuButton, type MenuAction, radius, space, Text, TOUCH, Touch, useTheme } from "../../../ui";
import type { Wire } from "../data";
import { dayAndTime, listDate } from "./times";
import { listWords as say } from "./words";

export type MailRowProps = {
  message: Wire.EmailSummary;
  /** The address the message belongs to, where the list mixes accounts. */
  account?: string;
  /** Undefined outside the selection. */
  selected?: boolean;
  actions: readonly MenuAction[];
  onPress: () => void;
  onLongPress?: () => void;
};

/** One message of a list. */
export const MailRow = memo(function MailRow({ message, account, selected, actions, onPress, onLongPress }: MailRowProps) {
  const { colors } = useTheme();
  const unread = !message.is_read;
  const sender = message.from_name?.trim() || message.from_address;
  const subject = message.subject.trim() || say.noSubject;
  const date = listDate(message.date, new Date());
  const marks: { icon: IconName; label: string }[] = [
    ...(message.is_pinned ? [{ icon: "pin", label: say.row.pinned } as const] : []),
    ...(message.is_starred ? [{ icon: "starred", label: say.row.starred } as const] : []),
    ...(message.has_attachments ? [{ icon: "attach", label: say.row.attachment } as const] : []),
  ];
  const until = message.snoozed_until ? say.row.snoozed(dayAndTime(new Date(message.snoozed_until))) : message.reminder_at ? say.row.reminder(dayAndTime(new Date(message.reminder_at))) : null;
  const spoken = [unread && say.row.unread, sender, account, subject, date, ...marks.map(({ label }) => label), message.is_draft && say.row.draft, until, message.snippet];
  return (
    <View style={[styles.row, { borderBottomColor: colors.border }, selected && { backgroundColor: colors.control }]}>
      <Touch
        testID={`mail-row-${message.id}`}
        accessibilityLabel={spoken.filter(Boolean).join(", ")}
        accessibilityState={selected === undefined ? undefined : { checked: selected }}
        accessibilityRole={selected === undefined ? "button" : "checkbox"}
        onPress={onPress}
        onLongPress={onLongPress}
        style={styles.main}
      >
        <View style={styles.leading}>
          {selected === undefined ? (
            <View style={[styles.dot, unread && { backgroundColor: colors.link }]} />
          ) : (
            <Icon name={selected ? "taskDone" : "taskOpen"} color={selected ? "link" : "textSecondary"} />
          )}
        </View>
        <View style={styles.texts}>
          <View style={styles.line}>
            <Text variant={unread ? "headline" : "body"} numberOfLines={1} style={styles.fill}>
              {sender}
            </Text>
            {marks.map(({ icon }) => (
              <Icon key={icon} name={icon} size={14} color="textSecondary" />
            ))}
            <Text variant="caption" color={unread ? "link" : "textSecondary"}>
              {date}
            </Text>
          </View>
          <Text variant="secondary" numberOfLines={1} style={unread && styles.strong}>
            {message.is_draft ? `${say.row.draft}: ${subject}` : subject}
          </Text>
          {message.snippet ? (
            <Text variant="secondary" color="textSecondary" numberOfLines={1}>
              {message.snippet}
            </Text>
          ) : null}
          {account || until ? (
            <Text variant="caption" color="textSecondary" numberOfLines={1}>
              {[until, account].filter(Boolean).join(" · ")}
            </Text>
          ) : null}
        </View>
      </Touch>
      {selected === undefined ? <MenuButton testID={`mail-row-menu-${message.id}`} label={say.row.more(subject)} actions={actions} /> : null}
    </View>
  );
});

const styles = StyleSheet.create({
  row: { flexDirection: "row", alignItems: "center", borderBottomWidth: StyleSheet.hairlineWidth },
  main: { flex: 1, minHeight: TOUCH, flexDirection: "row", paddingVertical: space.m },
  leading: { width: 36, alignItems: "center", paddingTop: 2 },
  dot: { width: 10, height: 10, marginTop: 5, borderRadius: radius.control },
  texts: { flex: 1, gap: 2 },
  line: { flexDirection: "row", alignItems: "center", gap: space.s },
  fill: { flex: 1 },
  strong: { fontWeight: "600" },
});
