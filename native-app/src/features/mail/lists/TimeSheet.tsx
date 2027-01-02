import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { useState } from "react";
import { StyleSheet, View } from "react-native";

import { Button, ErrorNote, Row, RowGroup, Sheet, space, Text, TextField } from "../../../ui";
import { useMailStore } from "../data";
import { useNotices } from "../reader/Notices";
import type { MailParams } from "./params";
import { dayAndTime, QUICK, quickTime, typedTime } from "./times";
import { listWords } from "./words";

/** When a message comes back, or when the phone reminds of it. */
export function TimeSheet({ navigation, route: { params } }: NativeStackScreenProps<MailParams, "MailTime">) {
  const { kind, ids } = params;
  const store = useMailStore();
  const notices = useNotices();
  async function put(at: Date) {
    const time = at.toISOString();
    if (kind === "snooze") await store.change({ ids, gone: true }, () => Promise.all(ids.map((id) => store.source.backend("SnoozeEmail", { email_id: id, snooze_until: time }))));
    else await Promise.all(ids.map((id) => store.source.backend("SetReminder", { email_id: id, reminder_at: time })));
    notices.say(kind === "snooze" ? listWords.done.snoozed(dayAndTime(at)) : listWords.done.reminder(dayAndTime(at)));
    if (navigation.isFocused()) navigation.goBack();
  }
  return <TimeChoice title={listWords.time[kind]} failed={listWords.errors.time} onChoose={put} onClose={() => navigation.goBack()} />;
}

export type TimeChoiceProps = { title: string; note?: string; failed: string; /** Rejects when the time was not taken. */ onChoose: (at: Date) => Promise<void>; onClose: () => void };

/** Asks for a moment in the future. */
export function TimeChoice({ title, note, failed, onChoose, onClose }: TimeChoiceProps) {
  const [opened] = useState(() => new Date());
  const [day, setDay] = useState("");
  const [clock, setClock] = useState("09:00");
  const [problem, setProblem] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const say = listWords.time;

  async function choose(at: Date) {
    if (at <= new Date()) return setProblem(say.past);
    setBusy(true);
    setProblem(null);
    try {
      await onChoose(at);
    } catch {
      setProblem(failed);
      setBusy(false);
    }
  }
  const own = () => {
    const at = typedTime(day, clock);
    if (at) void choose(at);
    else setProblem(say.invalid);
  };

  return (
    <Sheet title={title} onClose={onClose}>
      <View testID="mail-time" style={styles.body}>
        {problem ? <ErrorNote message={problem} /> : null}
        {note ? (
          <Text variant="secondary" color="textSecondary" style={styles.note}>
            {note}
          </Text>
        ) : null}
        <RowGroup>
          {QUICK.map((option) => {
            const at = quickTime(option, opened);
            return <Row key={option} testID={`time-${option}`} title={say.quick[option]} value={dayAndTime(at)} disabled={busy} onPress={() => void choose(at)} />;
          })}
        </RowGroup>
        <View style={styles.own}>
          <TextField testID="time-day" label={say.day} help={say.dayHelp} value={day} onChangeText={setDay} keyboardType="numbers-and-punctuation" autoCorrect={false} />
          <TextField testID="time-clock" label={say.clock} help={say.clockHelp} value={clock} onChangeText={setClock} keyboardType="numbers-and-punctuation" autoCorrect={false} />
          <Button testID="time-set" kind="primary" wide label={say.set} busy={busy} disabled={!day.trim() || !clock.trim()} onPress={own} />
        </View>
      </View>
    </Sheet>
  );
}

const styles = StyleSheet.create({ note: { paddingHorizontal: space.l }, body: { gap: space.l, paddingBottom: space.l }, own: { gap: space.m, paddingHorizontal: space.l } });
