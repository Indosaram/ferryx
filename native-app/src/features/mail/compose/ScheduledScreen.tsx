import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { useCallback, useEffect, useState } from "react";
import { Alert, StyleSheet, View } from "react-native";

import { EmptyState, ErrorNote, Loading, type MenuAction, Row, RowGroup, Screen, space, Text } from "../../../ui";
import {
  cancelHandoff,
  copyHandoffToDraft,
  dropHandoff,
  handoffAccounts,
  handOffSchedule,
  mailError,
  refreshHandoff,
  rescheduleHandoff,
  useDueMail,
  useHandoffComputers,
  useMailStore,
  usePhoneMail,
  type Wire,
} from "../data";
import type { MailParams } from "../lists/params";
import { dayAndTime } from "../lists/times";
import { TimeChoice } from "../lists/TimeSheet";
import { useNotices } from "../reader/Notices";
import { parseAddressList, recipientLabel } from "./recipients";
import { scheduledWords as say } from "./words";

type Item = Wire.SendLaterItem;
type Props = NativeStackScreenProps<MailParams, "MailScheduled">;

const given = (item: Item) => item.status === "handed_off" || item.status === "handing_off";

/** Mail that goes out later, or did not go out: what is due on this phone stands first. */
export function ScheduledScreen({ navigation, route }: Props) {
  const store = useMailStore();
  const { source } = store;
  const notices = useNotices();
  const { due } = usePhoneMail();
  const dueNow = useDueMail();
  const computers = useHandoffComputers();
  const [items, setItems] = useState<readonly Item[] | null>(null);
  const [failed, setFailed] = useState(false);
  const [busy, setBusy] = useState<string | null>(null);
  const [now, setNow] = useState(() => Date.now());

  const read = useCallback(async () => {
    try {
      setItems(await source.call("ListScheduledSends", ""));
      setNow(Date.now());
      setFailed(false);
    } catch (error) {
      console.warn("[mail] the scheduled mail was not read", mailError(error).code);
      setFailed(true);
    }
  }, [source]);
  useEffect(() => {
    void read();
    return store.onEvent((event) => {
      if (event.kind === "scheduler") void read();
    });
    // What becomes due while the screen is open moves up.
  }, [read, store, dueNow.due.length]);

  async function run(item: Item, work: () => Promise<string | null>) {
    if (busy) return;
    setBusy(item.id);
    try {
      const done = await work();
      if (done) notices.say(done);
    } catch (error) {
      console.warn("[mail] a scheduled mail was not changed", mailError(error).code);
      notices.fail(say.failed);
    }
    await Promise.all([read(), due.refresh()]);
    setBusy(null);
  }
  const holder = (item: Item) => computers.find(({ source: { id } }) => id === item.handoff_host);

  const sendNow = (item: Item) => run(item, async () => {
    const { changed } = await source.call("SendScheduledNow", item.id);
    return changed ? say.sending : say.late;
  });
  const retry = (item: Item) =>
    Alert.alert(item.status === "uncertain" || item.stuck ? say.uncertain.title : say.retry, item.status === "uncertain" || item.stuck ? say.uncertain.message : undefined, [
      { text: say.keep, style: "cancel" },
      { text: say.retry, onPress: () => void run(item, async () => ((await source.call("RetryScheduledSend", item.id)).changed ? say.sending : say.late)) },
    ]);
  const cancel = (item: Item) =>
    Alert.alert(say.cancel.title, say.cancel.message, [
      { text: say.keep, style: "cancel" },
      {
        text: say.cancel.action,
        style: "destructive",
        onPress: () =>
          void run(item, async () => {
            if (!given(item)) return (await source.call("CancelScheduledSend", item.id)).cancelled === false ? say.late : say.cancelled;
            const computer = holder(item);
            if (!computer) return say.away;
            return (await cancelHandoff(source, computer, item, "dropped")).kind === "dropped" ? say.cancelled : say.late;
          }),
      },
    ]);
  const hand = (item: Item, computer: (typeof computers)[number]) =>
    run(item, async () => {
      if (!(await handoffAccounts(source, computer.source)).has(item.account_id)) return say.noAccount(computer.label);
      const outcome = await handOffSchedule(source, computer, item.id);
      return outcome.kind === "owned" ? say.given(computer.label) : outcome.kind === "checking" ? say.checking(computer.label) : say.refused(computer.label);
    });

  function actionsOf(item: Item): MenuAction[] {
    const time: MenuAction = { label: say.change, icon: "clock", onSelect: () => navigation.navigate("MailScheduledTime", { id: item.id }) };
    const stop: MenuAction = { label: say.cancel.action, icon: "delete", destructive: true, onSelect: () => cancel(item) };
    if (given(item)) {
      const computer = holder(item);
      return [
        ...(computer
          ? [
              { label: say.ask(computer.label), icon: "refresh", onSelect: () => void run(item, async () => ((await refreshHandoff(source, computer, item)).kind === "checking" ? say.checking(computer.label) : null)) } as const,
              time,
              { label: say.takeBack, icon: "undo", onSelect: () => void run(item, async () => ((await cancelHandoff(source, computer, item, "released")).kind === "released" ? say.back : say.late)) } as const,
            ]
          : []),
        { label: say.copy, icon: "copy", onSelect: () => void run(item, async () => ((await copyHandoffToDraft(source, computer ?? null, item)) === "copied" ? say.copied : say.late)) },
        computer ? stop : { label: say.forget, icon: "delete", destructive: true, onSelect: () => void run(item, async () => (await dropHandoff(source, item), say.cancelled)) },
      ];
    }
    if (item.status === "sending" && !item.stuck) return [];
    if (item.status !== "pending") return [{ label: say.retry, icon: "refresh", onSelect: () => retry(item) }, stop];
    return [
      { label: say.now, icon: "sendMail", onSelect: () => void sendNow(item) },
      time,
      ...(source.kind === "phone" ? computers.map((computer) => ({ label: say.hand(computer.label), icon: "computer", onSelect: () => void hand(item, computer) }) as const) : []),
      stop,
    ];
  }
  const state = (item: Item): string => {
    if (given(item)) return item.status === "handed_off" ? say.states.given(item.handoff_label ?? "") : say.states.checking(item.handoff_label ?? "");
    if (item.stuck) return say.states.uncertain;
    if (item.status === "pending" && item.mode === "confirm" && new Date(item.scheduled_at).getTime() <= now) return say.states.due;
    return say.states[item.status as "pending" | "sending" | "failed" | "uncertain"] ?? "";
  };

  if (!items) return failed ? <EmptyState title={say.unread} action={{ label: say.again, onPress: () => void read() }} /> : <Loading label={say.title} />;
  const isDue = (item: Item) => item.id === route.params?.id || (item.status === "pending" && item.mode === "confirm" && new Date(item.scheduled_at).getTime() <= now);
  const groups = [
    { title: say.due, items: items.filter(isDue) },
    { title: say.waiting, items: items.filter((item) => !isDue(item)) },
  ];
  return (
    <Screen testID="mail-scheduled">
      <View style={styles.list}>
        {failed ? <ErrorNote message={say.unread} action={{ label: say.again, onPress: () => void read() }} /> : null}
        {!dueNow.allowed && source.kind === "phone" ? <ErrorNote message={say.noNotices} /> : null}
        {items.length === 0 ? (
          <Text color="textSecondary" style={styles.none}>
            {say.empty}
          </Text>
        ) : null}
        {groups.map((group) =>
          group.items.length === 0 ? null : (
            <RowGroup key={group.title} title={group.title}>
              {group.items.map((item) => (
                <Row
                  key={item.id}
                  testID={`scheduled-${item.id}`}
                  title={item.subject || say.noSubject}
                  overline={parseAddressList(item.to_addresses).map(recipientLabel).join(", ")}
                  detail={`${dayAndTime(new Date(item.scheduled_at))}. ${state(item)}`}
                  disabled={busy === item.id}
                  choices={actionsOf(item)}
                />
              ))}
            </RowGroup>
          ),
        )}
      </View>
    </Screen>
  );
}

export function ScheduledTimeSheet({ navigation, route: { params } }: NativeStackScreenProps<MailParams, "MailScheduledTime">) {
  const { source } = useMailStore();
  const { due } = usePhoneMail();
  const notices = useNotices();
  const computers = useHandoffComputers();
  return (
    <TimeChoice
      title={say.change}
      failed={say.failed}
      onClose={() => navigation.goBack()}
      onChoose={async (at) => {
        const item = (await source.call("ListScheduledSends", "")).find(({ id }) => id === params.id);
        const computer = item && given(item) ? computers.find(({ source: { id } }) => id === item.handoff_host) : null;
        const time = at.toISOString();
        const moved = item && (given(item) ? computer !== undefined && computer !== null && (await rescheduleHandoff(source, computer, item, time)) : (await source.call("RescheduleScheduledSend", item.id, time)).changed);
        if (moved) notices.say(say.moved(dayAndTime(at)));
        else notices.fail(say.late);
        await due.refresh();
        navigation.goBack();
      }}
    />
  );
}

const styles = StyleSheet.create({ list: { gap: space.l }, none: { paddingHorizontal: space.l } });
