// What waits above the message box: messages without an answer, messages held on this phone, and
// messages that the computer sends after the turn.
import { type ReactNode, useState } from "react";
import { Alert, StyleSheet, View } from "react-native";

import { strings } from "../../../strings";
import { Button, IconButton, Loading, type MenuAction, MenuButton, space, Text, TextField, Touch, useTheme } from "../../../ui";
import type { CheckResult } from "./delivery";
import type { Outgoing } from "./outbox";
import { type HeldMessage, type QueuedRow, referenceSentWords } from "./shared";

const say = strings.chatWriting;

type UnconfirmedProps = { message: Outgoing; onCheck: () => Promise<CheckResult>; onAgain: () => void; onEdit: () => void; onDiscard: () => void };

/** A message whose answer got lost. Nothing here sends it again but the press that says so. */
export function Unconfirmed({ message, onCheck, onAgain, onEdit, onDiscard }: UnconfirmedProps) {
  const [checking, setChecking] = useState(false);
  const [found, setFound] = useState<CheckResult | null>(null);
  const check = async () => {
    setChecking(true);
    try {
      setFound(await onCheck());
    } catch {
      return;
    } finally {
      setChecking(false);
    }
  };
  const askAgain = () =>
    Alert.alert(say.unknown.againQuestion, say.unknown.againDetail, [
      { text: say.unknown.cancel, style: "cancel" },
      { text: say.unknown.again, onPress: onAgain },
    ]);
  return (
    <View testID="unconfirmed" style={styles.card}>
      <Text variant="headline" color="warning" accessibilityRole="alert">{say.unknown.title}</Text>
      <Text numberOfLines={3}>{referenceSentWords(message.text)}</Text>
      <Text variant="secondary" color="textSecondary" accessibilityLiveRegion="polite">
        {found === null || found === "arrived" ? say.unknown.detail : say.unknown[found]}
      </Text>
      <View style={styles.actions}>
        <Button testID="unconfirmed-check" label={say.unknown.check} kind="primary" busy={checking} onPress={() => void check()} />
        <Button testID="unconfirmed-edit" label={say.unknown.edit} disabled={checking} onPress={onEdit} />
        <MenuButton testID="unconfirmed-more" label={say.queue.more} actions={[
          { label: say.unknown.again, icon: "send", disabled: checking, onSelect: askAgain },
          { label: say.unknown.discard, icon: "delete", destructive: true, disabled: checking, onSelect: onDiscard },
        ]} />
      </View>
    </View>
  );
}

function Message({ text, note, children }: { text: string; note?: string; children: ReactNode }) {
  return (
    <View style={styles.row}>
      <View style={styles.words}>
        <Text variant="secondary" numberOfLines={2}>{referenceSentWords(text) || text}</Text>
        {note ? <Text variant="caption" color="textSecondary">{note}</Text> : null}
      </View>
      {children}
    </View>
  );
}

type HeldProps = { rows: readonly HeldMessage[]; onSend: (row: HeldMessage) => void; onEdit: (row: HeldMessage) => void; onRemove: (row: HeldMessage) => void };

export function Held({ rows, onSend, onEdit, onRemove }: HeldProps) {
  const [open, setOpen] = useState(false);
  const { colors } = useTheme();
  if (rows.length === 0) return null;
  return (
    <View testID="held" style={[styles.list, { borderColor: colors.border }]}>
      <Touch testID="held-toggle" accessibilityLabel={`${say.held.title(rows.length)}. ${open ? say.held.hide : say.held.show}`} accessibilityState={{ expanded: open }} onPress={() => setOpen(!open)} style={styles.head}>
        <Text variant="secondary" style={styles.words}>{say.held.title(rows.length)}</Text>
        <Text variant="secondary" color="link">{open ? say.held.hide : say.held.show}</Text>
      </Touch>
      {open ? (
        <>
          <Text variant="caption" color="textSecondary" style={styles.note}>{say.held.detail}</Text>
          {rows.map((row) => (
            <Message key={row.id} text={row.text}>
              <IconButton testID={`held-send:${row.id}`} icon="send" label={say.held.send} onPress={() => onSend(row)} />
              <MenuButton testID={`held-more:${row.id}`} label={say.queue.more} actions={[
                { label: say.held.edit, icon: "edit", onSelect: () => onEdit(row) },
                { label: say.held.remove, icon: "delete", destructive: true, onSelect: () => onRemove(row) },
              ]} />
            </Message>
          ))}
        </>
      ) : null}
    </View>
  );
}

type QueueProps = { rows: readonly QueuedRow[]; running: boolean; asking: boolean; editing: string | null; onEditing: (id: string | null) => void; onSendNow: (row: QueuedRow) => void; onInterrupt: (row: QueuedRow) => void; onRetry: (row: QueuedRow) => void; onEdit: (row: QueuedRow, text: string) => Promise<boolean>; onRemove: (row: QueuedRow) => void };

const NOTES = { queued: say.queue.waiting, sending: say.queue.sending, unknown: say.queue.unknown, failed: say.queue.failed } as const;

export function Queue({ rows, running, asking, editing, onEditing, onSendNow, onInterrupt, onRetry, onEdit, onRemove }: QueueProps) {
  const { colors } = useTheme();
  if (rows.length === 0) return null;
  const actionsOf = (row: QueuedRow): readonly MenuAction[] => [
    ...(row.state === "queued" ? [
      { label: say.queue.sendNow, icon: "send", disabled: asking, onSelect: () => onSendNow(row) } as const,
      ...(running ? [{ label: say.queue.interrupt, icon: "stop", disabled: asking, onSelect: () => onInterrupt(row) } as const] : []),
      { label: say.queue.edit, icon: "edit", onSelect: () => onEditing(row.id) } as const,
    ] : [{ label: say.queue.retry, icon: "refresh", onSelect: () => onRetry(row) } as const]),
    { label: say.queue.remove, icon: "delete", destructive: true, onSelect: () => onRemove(row) },
  ];
  return (
    <View testID="queue" style={[styles.list, { borderColor: colors.border }]}>
      <Text variant="secondary" accessibilityRole="header" style={styles.note}>{say.queue.title(rows.length)}</Text>
      {rows.map((row) =>
        editing === row.id ? (
          <Edit key={row.id} row={row} onSave={(text) => onEdit(row, text)} onDone={() => onEditing(null)} />
        ) : (
          <Message key={row.id} text={row.text} note={row.reason || NOTES[row.state]}>
            {row.state === "sending" ? <Loading label={say.queue.sending} inline /> : <MenuButton testID={`queue-more:${row.id}`} label={say.queue.more} actions={actionsOf(row)} />}
          </Message>
        ),
      )}
    </View>
  );
}

function Edit({ row, onSave, onDone }: { row: QueuedRow; onSave: (text: string) => Promise<boolean>; onDone: () => void }) {
  const [text, setText] = useState(row.text);
  const [saving, setSaving] = useState(false);
  const save = async () => {
    setSaving(true);
    // A change that was refused stays in the field.
    let saved = false;
    try {
      saved = await onSave(text.trim());
    } catch {
      return;
    } finally {
      if (!saved) setSaving(false);
    }
    if (saved) onDone();
  };
  return (
    <View style={styles.edit}>
      <View style={styles.field}><TextField testID="queue-edit" label={say.queue.edit} multiline autoFocus value={text} onChangeText={setText} /></View>
      <View style={styles.actions}>
        <Button testID="queue-save" label={say.queue.save} kind="primary" busy={saving} disabled={text.trim() === ""} onPress={() => void save()} />
        <Button label={say.queue.cancel} disabled={saving} onPress={onDone} />
      </View>
    </View>
  );
}

const styles = StyleSheet.create({
  card: { padding: space.l, gap: space.s },
  actions: { flexDirection: "row", flexWrap: "wrap", alignItems: "center", gap: space.s },
  list: { borderTopWidth: StyleSheet.hairlineWidth, paddingVertical: space.xs },
  head: { minHeight: 48, flexDirection: "row", alignItems: "center", gap: space.s, paddingHorizontal: space.l },
  note: { paddingHorizontal: space.l, paddingVertical: space.xs },
  row: { minHeight: 48, flexDirection: "row", alignItems: "center", gap: space.s, paddingLeft: space.l, paddingRight: space.s },
  words: { flex: 1 },
  edit: { paddingHorizontal: space.l, paddingVertical: space.s, gap: space.s },
  field: { marginHorizontal: -space.l },
});
