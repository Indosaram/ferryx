import { useNavigation } from "@react-navigation/native";
import { type ReactElement, useEffect, useMemo, useState } from "react";
import { ActivityIndicator, BackHandler, StyleSheet, View } from "react-native";
import { useSafeAreaInsets } from "react-native-safe-area-context";

import { Button, haptic, IconButton, List, type MenuAction, space, SwipeRow, Text, Touch, Icon, useTheme } from "../../../ui";
import { type Mailbox, useAccounts, type Wire } from "../data";
import { usePorts } from "../reader/ports";
import { MailRow } from "./MailRow";
import type { MailNavigation } from "./params";
import { useListActions } from "./useListActions";
import { listWords as say } from "./words";

type Message = Wire.EmailSummary;
export const SECTIONS = ["pinned", "personal", "notification", "newsletter", "promotion"] as const;
export type Section = (typeof SECTIONS)[number];

/** Pinned mail stands above its own section, and what has no known category is for the person. */
export function sectionOf(message: Pick<Message, "is_pinned" | "smart_category">): Section {
  if (message.is_pinned) return "pinned";
  const category = message.smart_category?.toLowerCase();
  return SECTIONS.find((name) => name !== "pinned" && name === category) ?? "personal";
}

type Item = { kind: "message"; id: string; message: Message } | { kind: "section"; id: Section; messages: readonly Message[]; open: boolean };

export type MessagesProps = {
  messages: readonly Message[];
  mailbox: Mailbox;
  /** Sorts the messages into sections that fold. */
  sections?: boolean;
  header?: ReactElement;
  empty: ReactElement;
  refreshing: boolean;
  onRefresh?: () => void;
  onEnd?: () => void;
  loadingMore?: boolean;
  /** For what the store does not show by itself: pins and reminders. */
  reread: () => Promise<void>;
  testID: string;
};

/** The messages of a mailbox or of a search, with everything that can be done to them. */
export function Messages({ messages, mailbox, sections = false, header, empty, refreshing, onRefresh, onEnd, loadingMore = false, reread, testID }: MessagesProps) {
  const navigation = useNavigation<MailNavigation>();
  const accounts = useAccounts().value;
  const actions = useListActions();
  const { openDraft } = usePorts();
  const [chosen, setChosen] = useState<ReadonlySet<string> | null>(null);
  const [folded, setFolded] = useState<ReadonlySet<Section>>(new Set<Section>(["newsletter", "promotion"]));
  const mixed = new Set(messages.map((message) => message.account_id)).size > 1;
  const emails = useMemo(() => new Map(accounts?.map(({ id, email }) => [id, email])), [accounts]);
  const selection = chosen && messages.filter(({ id }) => chosen.has(id));
  const selecting = chosen !== null;

  useEffect(() => {
    if (!selecting) return;
    const back = BackHandler.addEventListener("hardwareBackPress", () => {
      setChosen(null);
      return true;
    });
    return () => back.remove();
  }, [selecting]);

  const items = useMemo((): Item[] => {
    const rows = (of: readonly Message[]) => of.map((message): Item => ({ kind: "message", id: message.id, message }));
    if (!sections) return rows(messages);
    return SECTIONS.flatMap((id) => {
      const mine = messages.filter((message) => sectionOf(message) === id);
      const open = !folded.has(id);
      return mine.length === 0 ? [] : [{ kind: "section", id, messages: mine, open } satisfies Item, ...(open ? rows(mine) : [])];
    });
  }, [messages, sections, folded]);

  const toggle = (id: string) => {
    const next = new Set(chosen);
    if (!next.delete(id)) next.add(id);
    setChosen(next.size > 0 ? next : null);
  };
  const time = (kind: "snooze" | "remind", ids: string[]) => navigation.navigate("MailTime", { kind, ids });

  function menuOf(message: Message): MenuAction[] {
    const { actions: names } = say;
    const answer = actions.answer;
    return [
      ...(answer
        ? [
            { label: names.reply, icon: "reply", onSelect: () => void answer(message, "reply") } as const,
            { label: names.forward, icon: "forwardMail", onSelect: () => void answer(message, "forward") } as const,
          ]
        : []),
      { label: message.is_read ? names.unread : names.read, icon: "mail", onSelect: () => actions.read([message], !message.is_read) },
      { label: message.is_starred ? names.unstar : names.star, icon: "star", onSelect: () => actions.star([message]) },
      { label: message.is_pinned ? names.unpin : names.pin, icon: "pin", onSelect: () => void actions.pin(message, !message.is_pinned).then(reread, () => undefined) },
      message.snoozed_until
        ? { label: names.unsnooze, icon: "snooze", onSelect: () => void actions.unsnooze(message) }
        : { label: names.snooze, icon: "snooze", onSelect: () => time("snooze", [message.id]) },
      message.reminder_at
        ? { label: names.clearReminder, icon: "alarm", onSelect: () => void actions.clearReminder(message).then(reread) }
        : { label: names.remind, icon: "alarm", onSelect: () => time("remind", [message.id]) },
      { label: names.archive, icon: "archive", onSelect: () => void actions.archive([message]) },
      { label: names.move, icon: "folder", onSelect: () => navigation.navigate("MailMove", { ids: [message.id], accountId: message.account_id }) },
      { label: names.select, icon: "check", onSelect: () => setChosen(new Set([message.id])) },
      { label: names.block(message.from_address), icon: "alert", destructive: true, onSelect: () => actions.block(message, () => void reread()) },
      { label: names.delete, icon: "delete", destructive: true, onSelect: () => actions.remove([message]) },
    ];
  }

  const row = (message: Message) => {
    const line = (
      <MailRow
        message={message}
        account={mixed ? emails.get(message.account_id) : undefined}
        selected={chosen ? chosen.has(message.id) : undefined}
        actions={menuOf(message)}
        onPress={() => {
          if (chosen) toggle(message.id);
          else if (message.is_draft && openDraft) openDraft(message.id);
          else navigation.navigate("MailMessage", { emailId: message.id });
        }}
        onLongPress={
          chosen
            ? undefined
            : () => {
                haptic("select");
                setChosen(new Set([message.id]));
              }
        }
      />
    );
    if (chosen) return line;
    const away = mailbox.kind === "unified" && mailbox.folderType === "Archive";
    return (
      <SwipeRow
        id={message.id}
        leading={[{ label: message.is_read ? say.row.unread : say.row.read, icon: "mail", onPress: () => actions.read([message], !message.is_read) }]}
        trailing={[
          ...(away ? [] : [{ label: say.actions.archive, icon: "archive", onPress: () => void actions.archive([message]) } as const]),
          { label: say.actions.delete, icon: "delete", destructive: true, onPress: () => actions.remove([message]) },
        ]}
      >
        {line}
      </SwipeRow>
    );
  };

  return (
    <View style={styles.page}>
      <List
        testID={testID}
        data={items}
        keyOf={({ id }) => id}
        typeOf={({ kind }) => kind}
        estimatedItemSize={84}
        header={header}
        empty={empty}
        footer={loadingMore ? <ActivityIndicator accessibilityLabel={say.loadingMore} style={styles.more} /> : undefined}
        refreshing={refreshing}
        onRefresh={onRefresh}
        onEnd={onEnd}
        renderItem={(item) =>
          item.kind === "message" ? (
            row(item.message)
          ) : (
            <SectionHead
              {...item}
              onToggle={() =>
                setFolded((now) => {
                  const next = new Set(now);
                  if (!next.delete(item.id)) next.add(item.id);
                  return next;
                })
              }
              onDone={item.id === "pinned" ? undefined : () => void actions.archive(item.messages)}
            />
          )
        }
      />
      {selection ? (
        <SelectionBar
          selection={selection}
          onAll={selection.length < messages.length ? () => setChosen(new Set(messages.map(({ id }) => id))) : undefined}
          onSnooze={() => time("snooze", selection.map(({ id }) => id))}
          onDone={() => setChosen(null)}
          actions={actions}
        />
      ) : null}
    </View>
  );
}

function SectionHead({ id, messages, open, onToggle, onDone }: Extract<Item, { kind: "section" }> & { onToggle: () => void; onDone?: () => void }) {
  const { colors } = useTheme();
  const name = say.sections[id];
  const count = say.sectionCount(messages.length, messages.filter((message) => !message.is_read).length);
  return (
    <View style={[styles.section, { backgroundColor: colors.screen }]}>
      <Touch testID={`mail-section-${id}`} accessibilityLabel={`${name}, ${count}`} accessibilityState={{ expanded: open }} onPress={onToggle} style={styles.sectionName}>
        <Icon name={open ? "expand" : "chevron"} size={18} color="textSecondary" />
        <Text variant="headline">{name}</Text>
        <Text variant="caption" color="textSecondary" style={styles.fill}>
          {count}
        </Text>
      </Touch>
      {onDone ? <IconButton icon="archive" label={say.archiveSection(name)} color="textSecondary" onPress={onDone} /> : null}
    </View>
  );
}

type BarProps = { selection: readonly Message[]; onAll?: () => void; onSnooze: () => void; onDone: () => void; actions: ReturnType<typeof useListActions> };

/** Stands at the bottom, where the thumb is, while messages are being selected. */
function SelectionBar({ selection, onAll, onSnooze, onDone, actions }: BarProps) {
  const { colors } = useTheme();
  const insets = useSafeAreaInsets();
  const then = (work: () => void) => () => {
    work();
    onDone();
  };
  const unread = selection.some((message) => !message.is_read);
  const unstarred = selection.some((message) => !message.is_starred);
  const { actions: names } = say;
  return (
    <View testID="mail-selection" style={[styles.bar, { backgroundColor: colors.raised, borderTopColor: colors.border, paddingBottom: insets.bottom + space.s }]}>
      <View style={styles.barLine}>
        <Text variant="headline" accessibilityLiveRegion="polite" style={styles.fill}>
          {say.selection.count(selection.length)}
        </Text>
        {onAll ? <Button kind="plain" label={say.selection.all} onPress={onAll} /> : null}
        <Button kind="plain" label={say.selection.cancel} onPress={onDone} />
      </View>
      <View style={styles.barButtons}>
        <IconButton icon="mail" label={unread ? names.read : names.unread} onPress={then(() => actions.read(selection, unread))} />
        <IconButton icon={unstarred ? "star" : "starred"} label={unstarred ? names.star : names.unstar} onPress={then(() => actions.star(selection))} />
        <IconButton icon="snooze" label={names.snooze} onPress={then(onSnooze)} />
        <IconButton icon="archive" label={names.archive} onPress={() => void actions.archive(selection).then((done) => done && onDone())} />
        <IconButton icon="delete" label={names.delete} color="danger" onPress={then(() => actions.remove(selection))} />
      </View>
    </View>
  );
}

const styles = StyleSheet.create({
  page: { flex: 1 },
  fill: { flex: 1 },
  more: { paddingVertical: space.l },
  section: { flexDirection: "row", alignItems: "center", paddingRight: space.s },
  sectionName: { flex: 1, minHeight: 48, flexDirection: "row", alignItems: "center", gap: space.s, paddingHorizontal: space.m },
  bar: { borderTopWidth: StyleSheet.hairlineWidth, paddingHorizontal: space.l, paddingTop: space.s },
  barLine: { flexDirection: "row", alignItems: "center" },
  barButtons: { flexDirection: "row", justifyContent: "space-between" },
});
