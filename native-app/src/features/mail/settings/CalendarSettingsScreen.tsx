import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { useCallback, useEffect, useRef, useState } from "react";
import { StyleSheet, View } from "react-native";

import { Button, EmptyState, ErrorNote, Loading, Row, RowGroup, Screen, Sheet, space, SwitchRow, TextField } from "../../../ui";
import { notifyCalendarChange, subscribeCalendarChange } from "../calendar/model";
import { mailError, useAccounts, useMailStore } from "../data";
import type { MailParams } from "../lists/params";
import { useNotices } from "../reader/Notices";
import {
  type CalendarPrefs,
  readCalendarPrefs,
  REMINDER_OPTIONS,
  validateWorkingHours,
  writeCalendarPref,
} from "./calendarPrefs";
import { calendarSettingsWords as say } from "./words/calendar";

type Props = NativeStackScreenProps<MailParams, "MailCalendarSettings">;

function reminderLabel(minutes: number): string {
  return minutes === 60 ? say.preferences.hourBefore : say.preferences.minutesBefore(minutes);
}

/** How the calendar looks, its sync, and the ways to fill it. */
export function CalendarSettingsScreen({ navigation }: Props) {
  const { source } = useMailStore();
  const notices = useNotices();
  const accounts = useAccounts().value;
  const [prefs, setPrefs] = useState<CalendarPrefs | null>(null);
  const [failed, setFailed] = useState(false);
  const [syncing, setSyncing] = useState(false);
  const saving = useRef<Promise<void>>(Promise.resolve());

  const load = useCallback(async () => {
    setFailed(false);
    try {
      setPrefs(await readCalendarPrefs(source));
    } catch (error) {
      console.warn("[mail] calendar preferences were not read", mailError(error).code);
      setFailed(true);
    }
  }, [source]);
  useEffect(() => {
    void load();
    return subscribeCalendarChange(() => void load());
  }, [load]);

  const save = <Key extends keyof CalendarPrefs>(key: Key, value: CalendarPrefs[Key]) => {
    setPrefs((now) => now && { ...now, [key]: value });
    // One after the other, and what is stored is shown again after each.
    saving.current = saving.current.then(async () => {
      try {
        await writeCalendarPref(source, key, value);
      } catch (error) {
        console.warn("[mail] calendar preference was not saved", mailError(error).code);
        notices.fail(say.errors.save);
      }
      notifyCalendarChange();
    });
  };

  async function syncAll() {
    setSyncing(true);
    const results = await Promise.allSettled((accounts ?? []).map(({ id }) => source.call("SyncAccountCalendar", id)));
    setSyncing(false);
    notifyCalendarChange();
    const refused = results.find((result) => result.status === "rejected");
    if (!refused) return notices.say(say.calendars.synced);
    console.warn("[mail] calendar sync failed", mailError(refused.reason).code);
    notices.fail(say.errors.sync);
  }

  if (!prefs) {
    return failed ? <EmptyState title={say.errors.load} action={{ label: say.retry, onPress: () => void load() }} /> : <Loading label={say.loading} />;
  }
  const weekStart = (day: CalendarPrefs["week_start"], label: string) => ({ label, selected: prefs.week_start === day, onSelect: () => save("week_start", day) });
  return (
    <Screen testID="calendar-settings">
      <View style={{ gap: space.m }}>
        <RowGroup title={say.preferences.title}>
          <SwitchRow
            testID="calendar-hide-weekends"
            title={say.preferences.hideWeekends}
            detail={say.preferences.hideWeekendsDetail}
            on={prefs.hide_weekends}
            onChange={(on) => save("hide_weekends", on)}
          />
          <Row
            testID="calendar-week-start"
            title={say.preferences.weekStart}
            value={prefs.week_start === 1 ? say.preferences.monday : say.preferences.sunday}
            choices={[weekStart(0, say.preferences.sunday), weekStart(1, say.preferences.monday)]}
          />
          <Row
            testID="calendar-default-reminder"
            title={say.preferences.defaultReminder}
            value={reminderLabel(prefs.default_reminder_minutes)}
            choices={REMINDER_OPTIONS.map((minutes) => ({
              label: reminderLabel(minutes),
              selected: prefs.default_reminder_minutes === minutes,
              onSelect: () => save("default_reminder_minutes", minutes),
            }))}
          />
          <Row
            testID="calendar-working-hours"
            title={say.preferences.workingHours}
            value={say.preferences.workingHoursRange(prefs.working_hours_start, prefs.working_hours_end)}
            opens
            onPress={() => navigation.navigate("MailCalendarWorkingHours", { start: prefs.working_hours_start, end: prefs.working_hours_end })}
          />
        </RowGroup>
        {accounts?.length ? (
          <>
            <RowGroup title={say.calendars.title}>
              <Row testID="calendar-open-calendars" icon="calendar" title={say.calendars.shown} opens onPress={() => navigation.navigate("MailCalendars")} />
              <Row testID="calendar-sync-now" icon="refresh" title={syncing ? say.calendars.syncing : say.calendars.syncNow} disabled={syncing} onPress={() => void syncAll()} />
            </RowGroup>
            <RowGroup title={say.tools.title}>
              <Row testID="calendar-open-caldav" icon="globe" title={say.tools.caldav} detail={say.tools.caldavDetail} opens onPress={() => navigation.navigate("MailCalendarCaldav")} />
              <Row testID="calendar-open-categories" icon="label" title={say.tools.categories} detail={say.tools.categoriesDetail} opens onPress={() => navigation.navigate("MailCalendarCategories")} />
              <Row testID="calendar-open-holidays" icon="calendar" title={say.tools.holidays} detail={say.tools.holidaysDetail} opens onPress={() => navigation.navigate("MailCalendarHolidays")} />
              <Row testID="calendar-open-export" icon="share" title={say.tools.export} detail={say.tools.exportDetail} opens onPress={() => navigation.navigate("MailCalendarExport")} />
            </RowGroup>
          </>
        ) : null}
      </View>
    </Screen>
  );
}

/** Sheet for editing the start and end of working hours. */
export function CalendarWorkingHoursSheet({
  navigation,
  route: { params },
}: NativeStackScreenProps<MailParams, "MailCalendarWorkingHours">) {
  const { source } = useMailStore();
  const notices = useNotices();
  const [start, setStart] = useState(params.start);
  const [end, setEnd] = useState(params.end);
  const [problem, setProblem] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);
  const savingRef = useRef(false);

  async function save() {
    if (savingRef.current) return;
    const check = validateWorkingHours(start, end);
    if (check === "empty") return;
    if (check === "format") return setProblem(say.workingHours.formatError);
    if (check === "order") return setProblem(say.workingHours.orderError);
    savingRef.current = true;
    setSaving(true);
    setProblem(null);
    try {
      await Promise.all([
        writeCalendarPref(source, "working_hours_start", start.trim()),
        writeCalendarPref(source, "working_hours_end", end.trim()),
      ]);
      notifyCalendarChange();
      notices.say(say.workingHours.saved);
      navigation.goBack();
    } catch (error) {
      console.warn("[mail] working hours were not saved", mailError(error).code);
      setProblem(say.errors.save);
      savingRef.current = false;
      setSaving(false);
    }
  }

  return (
    <Sheet title={say.workingHours.title} onClose={() => navigation.goBack()}>
      <View testID="calendar-working-hours-sheet" style={styles.sheet}>
        {problem ? <ErrorNote message={problem} /> : null}
        <TextField
          testID="working-hours-start"
          label={say.workingHours.start}
          help={say.workingHours.help}
          value={start}
          onChangeText={(text) => {
            setStart(text);
            setProblem(null);
          }}
          keyboardType="numbers-and-punctuation"
          autoCorrect={false}
        />
        <TextField
          testID="working-hours-end"
          label={say.workingHours.end}
          help={say.workingHours.help}
          value={end}
          onChangeText={(text) => {
            setEnd(text);
            setProblem(null);
          }}
          keyboardType="numbers-and-punctuation"
          autoCorrect={false}
        />
        <View style={styles.sheetActions}>
          <Button
            testID="working-hours-save"
            kind="primary"
            wide
            label={say.save}
            busy={saving}
            disabled={saving || !start.trim() || !end.trim()}
            onPress={() => void save()}
          />
        </View>
      </View>
    </Sheet>
  );
}

const styles = StyleSheet.create({
  sheet: { gap: space.l, paddingBottom: space.l },
  sheetActions: { paddingHorizontal: space.l },
});
