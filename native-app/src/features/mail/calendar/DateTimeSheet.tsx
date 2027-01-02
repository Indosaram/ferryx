import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { useMemo, useState } from "react";
import { StyleSheet, View } from "react-native";

import { Button, ErrorNote, IconButton, radius, Sheet, space, Text, TextField, Touch, TOUCH, useTheme } from "../../../ui";
import type { MailParams } from "../lists/params";
import { editWords as say } from "./editWords";
import { formatDateOnly, parseDateOnly, parseDateTimeLocal } from "./form";

type PickerHandler = (value: string) => void;
const handlers = new Map<string, PickerHandler>();
let nextToken = 0;

/** Registers a one-shot callback so the sheet can return a value without functions in route params. */
export function registerDateTimePicker(onPick: PickerHandler): { token: string; dispose: () => void } {
  const token = `dt-${++nextToken}`;
  handlers.set(token, onPick);
  return { token, dispose: () => void handlers.delete(token) };
}

type Props = NativeStackScreenProps<MailParams, "MailEventDateTime">;

const pad2 = (n: number) => String(n).padStart(2, "0");

function initialParts(value: string, allDay: boolean): { date: string; time: string; year: number; month: number } {
  const now = new Date();
  const fallback = { year: now.getFullYear(), month: now.getMonth() + 1, day: now.getDate() };
  if (allDay) {
    const d = parseDateOnly(value) ?? fallback;
    return { date: value || formatDateOnly(d), time: "09:00", year: d.year, month: d.month };
  }
  const dt = parseDateTimeLocal(value);
  if (dt) {
    return { date: formatDateOnly(dt), time: `${pad2(dt.hour)}:${pad2(dt.minute)}`, year: dt.year, month: dt.month };
  }
  return { date: formatDateOnly(fallback), time: "09:00", year: fallback.year, month: fallback.month };
}

type Cell = { key: string; day: number | null; iso: string | null };

/** The days of a month, in weeks of seven. */
function monthWeeks(year: number, month: number): readonly (readonly Cell[])[] {
  const firstWeekday = new Date(year, month - 1, 1).getDay();
  const daysInMonth = new Date(year, month, 0).getDate();
  const cells: Cell[] = [];
  for (let i = 0; i < firstWeekday; i++) cells.push({ key: `pad-${i}`, day: null, iso: null });
  for (let day = 1; day <= daysInMonth; day++) {
    const iso = formatDateOnly({ year, month, day });
    cells.push({ key: iso, day, iso });
  }
  while (cells.length % 7 !== 0) cells.push({ key: `tail-${cells.length}`, day: null, iso: null });
  return Array.from({ length: cells.length / 7 }, (_, at) => cells.slice(at * 7, at * 7 + 7));
}

function stepClock(time: string, deltaMinutes: number): string {
  const m = /^(\d{1,2}):(\d{2})$/.exec(time.trim());
  const base = m ? Number(m[1]) * 60 + Number(m[2]) : 9 * 60;
  const total = ((base + deltaMinutes) % 1440 + 1440) % 1440;
  return `${pad2(Math.floor(total / 60))}:${pad2(total % 60)}`;
}

export function DateTimeSheet({ navigation, route: { params } }: Props) {
  const { colors } = useTheme();
  const start = useMemo(() => initialParts(params.value, params.allDay), [params.value, params.allDay]);
  const [date, setDate] = useState(start.date);
  const [time, setTime] = useState(start.time);
  const [viewYear, setViewYear] = useState(start.year);
  const [viewMonth, setViewMonth] = useState(start.month);
  const [problem, setProblem] = useState<string | null>(null);

  const weeks = useMemo(() => monthWeeks(viewYear, viewMonth), [viewYear, viewMonth]);
  const monthLabel = useMemo(
    () => new Date(viewYear, viewMonth - 1, 1).toLocaleDateString(undefined, { month: "long", year: "numeric" }),
    [viewYear, viewMonth],
  );

  function shiftMonth(delta: number) {
    const next = new Date(viewYear, viewMonth - 1 + delta, 1);
    setViewYear(next.getFullYear());
    setViewMonth(next.getMonth() + 1);
  }

  function deliver(next: string) {
    const handler = handlers.get(params.token);
    handlers.delete(params.token);
    handler?.(next);
    navigation.goBack();
  }

  function apply() {
    const parsedDate = parseDateOnly(date);
    if (!parsedDate) return setProblem(say.dateTime.invalidDate);
    const cleanDate = formatDateOnly(parsedDate);
    if (params.allDay) {
      if (params.min && cleanDate < params.min) return setProblem(say.dateTime.beforeMin);
      return deliver(cleanDate);
    }
    const clock = /^(\d{1,2}):(\d{2})$/.exec(time.trim());
    if (!clock) return setProblem(say.dateTime.invalidTime);
    const h = Number(clock[1]);
    const min = Number(clock[2]);
    if (h > 23 || min > 59) return setProblem(say.dateTime.invalidTime);
    const combined = `${cleanDate}T${pad2(h)}:${pad2(min)}`;
    if (params.min && combined <= params.min) return setProblem(say.dateTime.beforeMin);
    deliver(combined);
  }

  return (
    <Sheet title={params.title} onClose={() => navigation.goBack()}>
      <View testID="event-datetime-sheet" style={styles.body}>
        {problem ? <ErrorNote message={problem} /> : null}

        <View style={styles.monthBar}>
          <IconButton testID="dt-prev-month" icon="back" label={say.dateTime.prevMonth} onPress={() => shiftMonth(-1)} />
          <Text variant="headline" style={styles.monthLabel}>
            {monthLabel}
          </Text>
          <IconButton testID="dt-next-month" icon="chevron" label={say.dateTime.nextMonth} onPress={() => shiftMonth(1)} />
        </View>

        <View style={styles.weekdays}>
          {say.dateTime.weekdays.map((w) => (
            <Text key={w} variant="caption" color="textSecondary" style={styles.weekday}>
              {w}
            </Text>
          ))}
        </View>

        <View style={styles.grid}>
          {weeks.map((week) => (
            <View key={week[0]!.key} style={styles.week}>
              {week.map((cell) => {
                const { iso } = cell;
                if (!iso || cell.day === null) return <View key={cell.key} style={styles.cell} />;
                const chosen = iso === date;
                return (
                  <Touch
                    key={cell.key}
                    testID={`dt-day-${iso}`}
                    accessibilityRole="radio"
                    accessibilityState={{ checked: chosen }}
                    accessibilityLabel={iso}
                    feedback="dim"
                    onPress={() => {
                      setDate(iso);
                      setProblem(null);
                    }}
                    style={[styles.cell, chosen && { backgroundColor: colors.primary, borderRadius: radius.control }]}
                  >
                    <Text variant="secondary" color={chosen ? "onPrimary" : "text"}>
                      {cell.day}
                    </Text>
                  </Touch>
                );
              })}
            </View>
          ))}
        </View>

        <TextField
          testID="dt-date-input"
          label={say.dateTime.date}
          help={say.dateTime.dateHelp}
          value={date}
          onChangeText={(next) => {
            setDate(next);
            setProblem(null);
            const parsed = parseDateOnly(next);
            if (parsed) {
              setViewYear(parsed.year);
              setViewMonth(parsed.month);
            }
          }}
          keyboardType="numbers-and-punctuation"
          autoCorrect={false}
        />

        {!params.allDay ? (
          <View style={styles.timeRow}>
            <View style={styles.timeField}>
              <TextField
                testID="dt-time-input"
                label={say.dateTime.time}
                help={say.dateTime.timeHelp}
                value={time}
                onChangeText={(next) => {
                  setTime(next);
                  setProblem(null);
                }}
                keyboardType="numbers-and-punctuation"
                autoCorrect={false}
              />
            </View>
            <View style={styles.steppers}>
              <IconButton testID="dt-time-minus" icon="arrowDown" label={say.dateTime.earlier} onPress={() => setTime((t) => stepClock(t, -15))} />
              <IconButton testID="dt-time-plus" icon="add" label={say.dateTime.later} onPress={() => setTime((t) => stepClock(t, 15))} />
            </View>
          </View>
        ) : null}

        <View style={styles.actions}>
          <Button testID="dt-apply" kind="primary" wide label={say.dateTime.apply} onPress={apply} />
          {params.allowClear ? <Button testID="dt-clear" wide label={say.dateTime.clear} onPress={() => deliver("")} /> : null}
        </View>
      </View>
    </Sheet>
  );
}

const styles = StyleSheet.create({
  body: { gap: space.m, paddingBottom: space.l },
  monthBar: { flexDirection: "row", alignItems: "center", justifyContent: "space-between", paddingHorizontal: space.s },
  monthLabel: { textAlign: "center", flex: 1 },
  weekdays: { flexDirection: "row", paddingHorizontal: space.l },
  weekday: { flex: 1, textAlign: "center" },
  grid: { paddingHorizontal: space.l },
  week: { flexDirection: "row" },
  cell: { flex: 1, minHeight: TOUCH, alignItems: "center", justifyContent: "center" },
  timeRow: { flexDirection: "row", alignItems: "center", paddingRight: space.m },
  timeField: { flex: 1 },
  steppers: { flexDirection: "row", alignItems: "center" },
  actions: { gap: space.s, paddingHorizontal: space.l, paddingTop: space.s },
});
