import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { useCallback, useEffect, useRef, useState } from "react";
import { StyleSheet, View } from "react-native";

import { isCalendarReadOnly } from "../../../../../ui/src/mail/app/components/calendar/eventReadOnly";
import { ErrorNote, Loading, RowGroup, Sheet, space, SwitchRow, Text } from "../../../ui";
import { mailError } from "../data/errors";
import { useAccounts, useMailStore } from "../data/MailProvider";
import type * as Wire from "../data/wire";
import type { MailParams } from "../lists/params";
import { useNotices } from "../reader/Notices";
import { notifyCalendarChange } from "./model";
import { calendarWords as say } from "./words";

type Props = NativeStackScreenProps<MailParams, "MailCalendars">;

export function CalendarsSheet({ navigation }: Props) {
  const { source } = useMailStore();
  const { value: accounts } = useAccounts();
  const notices = useNotices();

  const [calendars, setCalendars] = useState<readonly Wire.GoogleCalendarEntry[] | null>(null);
  const [failed, setFailed] = useState(false);
  const [busyIds, setBusyIds] = useState<ReadonlySet<string>>(() => new Set());
  const seqRef = useRef(0);
  const mountedRef = useRef(true);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const read = useCallback(async () => {
    const seq = ++seqRef.current;
    const list = accounts ?? [];
    if (list.length === 0) {
      setCalendars([]);
      setFailed(false);
      return;
    }
    setFailed(false);
    const settled = await Promise.allSettled(list.map((acc) => source.call("ListAccountCalendars", acc.id)));
    if (!mountedRef.current || seq !== seqRef.current) return;

    const loaded: Wire.GoogleCalendarEntry[] = [];
    let anyFailed = false;
    for (const item of settled) {
      if (item.status === "fulfilled") loaded.push(...item.value);
      else {
        console.warn("[mail] calendars were not read", mailError(item.reason).code);
        anyFailed = true;
      }
    }
    setCalendars(loaded);
    setFailed(anyFailed);
  }, [accounts, source]);

  useEffect(() => {
    void read();
  }, [read]);

  async function toggle(cal: Wire.GoogleCalendarEntry) {
    if (busyIds.has(cal.id)) return;
    const next = !cal.visible;
    setBusyIds((prev) => new Set(prev).add(cal.id));
    setCalendars((prev) => prev?.map((c) => (c.id === cal.id ? { ...c, visible: next } : c)) ?? null);
    try {
      await source.call("SetCalendarVisibility", cal.id, next);
      notifyCalendarChange();
    } catch (error) {
      console.warn("[mail] calendar visibility was not changed", mailError(error).code);
      if (mountedRef.current) {
        setCalendars((prev) => prev?.map((c) => (c.id === cal.id ? { ...c, visible: cal.visible } : c)) ?? null);
      }
      notices.fail(say.errors.visibility);
    } finally {
      if (mountedRef.current) {
        setBusyIds((prev) => {
          const copy = new Set(prev);
          copy.delete(cal.id);
          return copy;
        });
      }
    }
  }

  const accountList = accounts ?? [];

  return (
    <Sheet title={say.calendars} onClose={() => navigation.goBack()}>
      <View testID="mail-calendars-sheet" style={styles.body}>
        {failed ? <ErrorNote message={say.errors.calendars} action={{ label: say.retry, onPress: () => void read() }} /> : null}
        {calendars === null ? (
          <Loading label={say.loading.calendars} />
        ) : calendars.length === 0 && !failed ? (
          <Text color="textSecondary" style={styles.empty}>
            {say.empty.noCalendars}
          </Text>
        ) : (
          accountList.map((acc) => {
            const accCalendars = calendars.filter((c) => c.account_id === acc.id);
            if (accCalendars.length === 0) return null;
            return (
              <RowGroup key={acc.id} title={acc.email}>
                {accCalendars.map((cal) => {
                  const readOnly = isCalendarReadOnly(cal.calendar_id, calendars);
                  return (
                    <SwitchRow
                      key={cal.id}
                      testID={`cal-toggle-${cal.id}`}
                      title={cal.summary}
                      detail={readOnly ? say.readOnly : undefined}
                      icon={readOnly ? "lock" : "calendar"}
                      on={cal.visible}
                      disabled={busyIds.has(cal.id)}
                      onChange={() => void toggle(cal)}
                    />
                  );
                })}
              </RowGroup>
            );
          })
        )}
      </View>
    </Sheet>
  );
}

const styles = StyleSheet.create({
  body: { gap: space.m, paddingBottom: space.l },
  empty: { paddingHorizontal: space.l },
});
